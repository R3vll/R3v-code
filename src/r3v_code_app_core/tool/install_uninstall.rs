//! `install_uninstall` tool: install, uninstall, list and search OS packages.
//!
//! One tool with an `action` field, following the registry's single-tool
//! style (`cron`, `memory`, `gmail`, …). Windows first: `winget`; macOS:
//! `brew`; Linux: `apt-get`, falling back to `dnf`.
//!
//! Approval gate — this tool never installs or removes anything silently:
//!
//! * `install` / `uninstall` without `confirm: true` run **nothing**. They
//!   only return the exact plan: package, manager and the full command that
//!   would run, plus what the pre-flight check found. The agent must show
//!   that plan to the user and re-call with `confirm: true` only after the
//!   user approves that exact plan.
//! * The registry's own guard (`authorize_guarded_call`, run before every
//!   tool execution) is the outer gate; the `confirm` flag is the in-tool
//!   second step, so a single stray model call cannot trigger an install.
//! * `list` / `search` are read-only queries and need no confirmation.
//!
//! Safety properties, adapted from upstream's `bugbounty_install` installer
//! (which this tool deliberately does *not* reuse — that module installs a
//! fixed allow-list of recon tools, while this one installs whatever package
//! the user names):
//!
//! * Commands are built as argv arrays and run with `tokio::process`,
//!   never through a shell, so a package name cannot smuggle flags or
//!   metacharacters into the command line. Names are validated first:
//!   1–128 chars, alphanumerics plus `. _ + ~ -`, at most two `/`
//!   separators for brew taps, never a leading `-`.
//! * Every run has a timeout and `kill_on_drop`: a wedged package manager
//!   cannot pin the agent turn.
//! * No `sudo` and no privilege escalation. Upstream's installer ran
//!   `sudo apt-get install`; this tool runs the manager as the current user
//!   and reports the manager's own permission error with a hint, so an
//!   install can never silently gain root.
//! * Installs and uninstalls are serialised with a process-wide lock so
//!   parallel calls cannot race the package manager.
//! * After an install/uninstall the tool re-queries the manager to confirm
//!   the outcome, and reports the verification result honestly instead of
//!   trusting the exit code alone.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolExecutionClass, ToolOutput};

/// Upper bound on a single install command. Package installs pull from the
/// network and can legitimately take several minutes on a cold cache.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(900);

/// Upper bound on a single uninstall command.
const UNINSTALL_TIMEOUT: Duration = Duration::from_secs(300);

/// Upper bound on a read-only manager query (`list`, `search`, installed
/// checks, `--version` probes of the verification step).
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);

/// Upper bound on a prerequisite probe (`winget --version`, …).
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Cap on manager output quoted back in a tool result.
const MAX_REPORT_CHARS: usize = 2000;

/// Prevent concurrent tool calls from racing through package installation.
static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct InstallUninstallTool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Manager {
    Winget,
    Brew,
    Apt,
    Dnf,
}

impl Manager {
    fn name(self) -> &'static str {
        match self {
            Manager::Winget => "winget",
            Manager::Brew => "brew",
            Manager::Apt => "apt",
            Manager::Dnf => "dnf",
        }
    }

    fn program(self) -> &'static str {
        match self {
            Manager::Winget => "winget",
            Manager::Brew => "brew",
            Manager::Apt => "apt-get",
            Manager::Dnf => "dnf",
        }
    }
}

#[derive(Deserialize)]
struct InstallUninstallInput {
    action: String,
    #[serde(default)]
    package: Option<String>,
    #[serde(default = "default_manager")]
    manager: String,
    /// Explicit user approval for this exact install/uninstall. A missing
    /// or false value means "plan only, run nothing".
    #[serde(default)]
    confirm: bool,
}

fn default_manager() -> String {
    "auto".to_string()
}

/// One concrete manager invocation, as argv (never a shell string).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedCommand {
    program: String,
    args: Vec<String>,
}

impl PlannedCommand {
    /// Shell-ish rendering for display only. Never executed through a shell.
    fn display(&self) -> String {
        let mut s = self.program.clone();
        for arg in &self.args {
            s.push(' ');
            s.push_str(arg);
        }
        s
    }
}

fn validate_package(package: &str) -> Result<()> {
    if package.is_empty() || package.len() > 128 {
        bail!("package must be 1-128 characters, got {}", package.len());
    }
    // Segments split by '/' (brew taps, e.g. `homebrew/cask/firefox`).
    // Every segment must start alphanumeric and contain only safe chars,
    // so no value can inject a flag (`-e`) or a shell metacharacter.
    let segments: Vec<&str> = package.split('/').collect();
    if segments.len() > 3 {
        bail!("package '{package}' has too many '/' separators");
    }
    for segment in segments {
        if segment.is_empty()
            || !segment
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '~' | '-'))
        {
            bail!(
                "invalid package '{package}': use letters, digits and . _ + ~ -, \
                 with '/' only between brew tap segments"
            );
        }
    }
    Ok(())
}

/// The manager for this OS, found by scanning PATH (no process spawned).
fn detect_manager() -> Option<Manager> {
    if cfg!(windows) {
        return Some(Manager::Winget);
    }
    if cfg!(target_os = "macos") {
        return Some(Manager::Brew);
    }
    if find_on_path("apt-get").is_some() {
        return Some(Manager::Apt);
    }
    if find_on_path("dnf").is_some() {
        return Some(Manager::Dnf);
    }
    None
}

fn resolve_manager(requested: &str) -> Result<Manager> {
    match requested {
        "auto" => detect_manager().ok_or_else(|| {
            anyhow::anyhow!(
                "no supported package manager found on this machine \
                 (winget on Windows, brew on macOS, apt or dnf on Linux)"
            )
        }),
        "winget" => {
            if cfg!(windows) {
                Ok(Manager::Winget)
            } else {
                bail!("winget is only available on Windows")
            }
        }
        "brew" => {
            if cfg!(target_os = "macos") {
                Ok(Manager::Brew)
            } else {
                bail!("brew is only available on macOS")
            }
        }
        "apt" => {
            if cfg!(target_os = "linux") {
                Ok(Manager::Apt)
            } else {
                bail!("apt is only available on Linux")
            }
        }
        "dnf" => {
            if cfg!(target_os = "linux") {
                Ok(Manager::Dnf)
            } else {
                bail!("dnf is only available on Linux")
            }
        }
        other => bail!("unknown manager '{other}'; use auto, winget, brew, apt or dnf"),
    }
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        for ext in ["exe", "cmd", "bat"] {
            let candidate = dir.join(format!("{program}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Do not flash a console window for helper processes on Windows.
#[cfg(windows)]
fn hide_helper_console(cmd: &mut tokio::process::Command) {
    use std::os::windows::process::CommandExt as _;
    // CREATE_NO_WINDOW
    cmd.as_std_mut().creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn hide_helper_console(_cmd: &mut tokio::process::Command) {}

fn install_command(manager: Manager, package: &str) -> PlannedCommand {
    let args: Vec<String> = match manager {
        Manager::Winget => vec![
            "install".into(),
            "--id".into(),
            package.into(),
            "-e".into(),
            "--accept-source-agreements".into(),
            "--accept-package-agreements".into(),
        ],
        Manager::Brew => vec!["install".into(), package.into()],
        Manager::Apt => vec!["install".into(), "-y".into(), package.into()],
        Manager::Dnf => vec!["install".into(), "-y".into(), package.into()],
    };
    PlannedCommand {
        program: manager.program().to_string(),
        args,
    }
}

fn uninstall_command(manager: Manager, package: &str) -> PlannedCommand {
    let args: Vec<String> = match manager {
        Manager::Winget => vec![
            "uninstall".into(),
            "--id".into(),
            package.into(),
            "-e".into(),
            "--silent".into(),
        ],
        Manager::Brew => vec!["uninstall".into(), package.into()],
        Manager::Apt => vec!["remove".into(), "-y".into(), package.into()],
        Manager::Dnf => vec!["remove".into(), "-y".into(), package.into()],
    };
    PlannedCommand {
        program: manager.program().to_string(),
        args,
    }
}

/// Read-only query that shows `package` when it is installed, and shows
/// nothing (or fails) when it is not. Used for the pre-flight check and
/// for verifying an install/uninstall afterwards.
fn installed_query(manager: Manager, package: &str) -> PlannedCommand {
    let args: Vec<String> = match manager {
        Manager::Winget => vec!["list".into(), "--id".into(), package.into(), "-e".into()],
        Manager::Brew => vec!["list".into(), "--versions".into(), package.into()],
        Manager::Apt => vec!["list".into(), "--installed".into(), package.into()],
        Manager::Dnf => vec!["list".into(), "installed".into(), package.into()],
    };
    PlannedCommand {
        program: manager.program().to_string(),
        args,
    }
}

fn list_command(manager: Manager, package: Option<&str>) -> PlannedCommand {
    let mut args: Vec<String> = match manager {
        Manager::Winget => vec!["list".into()],
        Manager::Brew => vec!["list".into()],
        Manager::Apt => vec!["list".into(), "--installed".into()],
        Manager::Dnf => vec!["list".into(), "installed".into()],
    };
    if let Some(package) = package {
        args.push(package.to_string());
    }
    PlannedCommand {
        program: manager.program().to_string(),
        args,
    }
}

fn search_command(manager: Manager, query: &str) -> PlannedCommand {
    let program = match manager {
        // `apt-cache` is the read-only search frontend; `apt-get` has no
        // search subcommand.
        Manager::Apt => "apt-cache",
        other => other.program(),
    };
    PlannedCommand {
        program: program.to_string(),
        args: vec!["search".into(), query.to_string()],
    }
}

async fn run_command(cmd: &PlannedCommand, timeout: Duration) -> Result<std::process::Output> {
    let mut command = tokio::process::Command::new(&cmd.program);
    hide_helper_console(&mut command);
    command
        .args(&cmd.args)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    match tokio::time::timeout(timeout, command.output()).await {
        Err(_) => bail!(
            "command timed out after {}s: {}",
            timeout.as_secs(),
            cmd.display()
        ),
        Ok(Err(error)) => Err(anyhow::anyhow!("failed to run {}: {error}", cmd.display())),
        Ok(Ok(output)) => Ok(output),
    }
}

/// Probe a package-manager binary with a short timeout.
async fn manager_available(manager: Manager) -> bool {
    let mut cmd = tokio::process::Command::new(manager.program());
    hide_helper_console(&mut cmd);
    cmd.arg("--version")
        .kill_on_drop(true)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

/// True when the manager's own query shows `package` as installed.
/// Both the exit code and the output must agree: `apt list` and
/// `dnf list installed` exit 0 even with no match, so the output must
/// also name the package.
async fn is_installed(manager: Manager, package: &str) -> Result<bool> {
    let query = installed_query(manager, package);
    let output = run_command(&query, QUERY_TIMEOUT).await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(output.status.success()
        && stdout
            .to_ascii_lowercase()
            .contains(&package.to_ascii_lowercase()))
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("... [truncated]");
    out
}

fn manager_hint(manager: Manager) -> String {
    match manager {
        Manager::Winget => "winget is required but was not found on PATH. On Windows it ships \
             with the App Installer from the Microsoft Store."
            .to_string(),
        Manager::Brew => "brew is required but was not found on PATH. Install it from \
             https://brew.sh, then reopen the terminal so PATH updates."
            .to_string(),
        Manager::Apt => "apt-get is required but was not found on PATH. On Debian/Ubuntu it \
             ships with the OS; on Fedora/RHEL use manager=dnf instead."
            .to_string(),
        Manager::Dnf => "dnf is required but was not found on PATH. On Fedora/RHEL it ships \
             with the OS; on Debian/Ubuntu use manager=apt instead."
            .to_string(),
    }
}

fn tail_of(output: &std::process::Output) -> String {
    let mut tail = String::new();
    if !output.stderr.is_empty() {
        tail.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    if tail.is_empty() && !output.stdout.is_empty() {
        tail.push_str(&String::from_utf8_lossy(&output.stdout));
    }
    truncate(tail.trim(), MAX_REPORT_CHARS)
}

#[async_trait]
impl Tool for InstallUninstallTool {
    fn name(&self) -> &str {
        "install_uninstall"
    }

    fn description(&self) -> &str {
        "Install, uninstall, list or search OS packages: winget on Windows, \
         brew on macOS, apt/dnf on Linux. Install/uninstall NEVER run silently: \
         without confirm=true the tool only returns the exact plan (package, \
         manager, full command) and runs nothing — re-call with confirm=true \
         only after the user approves that exact plan. Shows what will be \
         installed or removed before running, and verifies the result with the \
         package manager afterwards."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "intent": super::intent_schema_property(),
                "action": {
                    "type": "string",
                    "enum": ["install", "uninstall", "list", "search"],
                    "description": "What to do. install/uninstall need confirm=true to run; list/search are read-only."
                },
                "package": {
                    "type": "string",
                    "description": "Package id: a winget id (e.g. BurntSushi.ripgrep.MSVC), a brew formula, or an apt/dnf package name. Required for install/uninstall; optional filter for list, required query for search."
                },
                "manager": {
                    "type": "string",
                    "enum": ["auto", "winget", "brew", "apt", "dnf"],
                    "description": "Package manager override (default auto: winget on Windows, brew on macOS, apt then dnf on Linux)."
                },
                "confirm": {
                    "type": "boolean",
                    "description": "Explicit user approval for this exact install/uninstall. Without true, the tool only returns the plan and runs nothing."
                }
            }
        })
    }

    fn execution_class(&self, input: &Value) -> ToolExecutionClass {
        match input.get("action").and_then(Value::as_str) {
            Some("list") | Some("search") => ToolExecutionClass::ReadOnly,
            _ => ToolExecutionClass::Mutating,
        }
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput> {
        let params: InstallUninstallInput = serde_json::from_value(input)?;
        let action = params.action.trim().to_ascii_lowercase();
        match action.as_str() {
            "install" => self.install(&params).await,
            "uninstall" => self.uninstall(&params).await,
            "list" => self.list(&params).await,
            "search" => self.search(&params).await,
            other => bail!("unknown action '{other}': use install, uninstall, list or search"),
        }
    }
}

impl InstallUninstallTool {
    fn require_package<'a>(params: &'a InstallUninstallInput, action: &str) -> Result<&'a str> {
        let package = params
            .package
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow::anyhow!("{action} needs a non-empty `package`"))?;
        validate_package(package)?;
        Ok(package)
    }

    async fn install(&self, params: &InstallUninstallInput) -> Result<ToolOutput> {
        let package = Self::require_package(params, "install")?;
        let manager = resolve_manager(&params.manager)?;
        let command = install_command(manager, package);

        if !params.confirm {
            // Plan only: nothing is spawned, nothing changes. The agent
            // must show this to the user and re-call with confirm=true
            // only after the user approves this exact plan.
            let mut out = ToolOutput::new(format!(
                "install_uninstall install plan — NOT RUN, awaiting your approval.\n\
                 package: {package}\n\
                 manager: {} ({})\n\
                 command: {}\n\
                 \n\
                 Nothing was installed. To proceed, approve this exact plan \
                 and re-call install_uninstall with action=install, package={package}, \
                 confirm=true.",
                manager.name(),
                std::env::consts::OS,
                command.display()
            ))
            .with_metadata(json!({
                "action": "install",
                "package": package,
                "manager": manager.name(),
                "command": command.display(),
                "confirmed": false,
                "ran": false,
            }));
            out.title = Some(format!("install_uninstall install plan: {package}"));
            return Ok(out);
        }

        let _guard = INSTALL_LOCK.lock().await;
        if !manager_available(manager).await {
            bail!("{}", manager_hint(manager));
        }
        if is_installed(manager, package).await? {
            let mut out = ToolOutput::new(format!(
                "{package} is already installed ({}); nothing was run.",
                manager.name()
            ))
            .with_metadata(json!({
                "action": "install",
                "package": package,
                "manager": manager.name(),
                "already_installed": true,
                "ran": false,
            }));
            out.title = Some(format!("install_uninstall: {package} already installed"));
            return Ok(out);
        }

        let output = run_command(&command, INSTALL_TIMEOUT).await?;
        if !output.status.success() {
            bail!(
                "install of {package} failed ({}): {}",
                manager.name(),
                tail_of(&output)
            );
        }
        if is_installed(manager, package).await? {
            let mut out = ToolOutput::new(format!(
                "Installed {package} with {}. Verified with the package manager.",
                manager.name()
            ))
            .with_metadata(json!({
                "action": "install",
                "package": package,
                "manager": manager.name(),
                "command": command.display(),
                "verified": true,
                "ran": true,
            }));
            out.title = Some(format!("install_uninstall installed: {package}"));
            Ok(out)
        } else {
            // The installer exited 0 but the package still does not show
            // as installed — report that honestly instead of claiming
            // success.
            let mut out = ToolOutput::new(format!(
                "Installer for {package} exited successfully, but {} does not \
                 show it as installed afterwards. Check the install manually; \
                 installer output: {}",
                manager.name(),
                tail_of(&output)
            ))
            .with_metadata(json!({
                "action": "install",
                "package": package,
                "manager": manager.name(),
                "command": command.display(),
                "verified": false,
                "ran": true,
            }));
            out.title = Some(format!("install_uninstall install unverified: {package}"));
            Ok(out)
        }
    }

    async fn uninstall(&self, params: &InstallUninstallInput) -> Result<ToolOutput> {
        let package = Self::require_package(params, "uninstall")?;
        let manager = resolve_manager(&params.manager)?;
        let command = uninstall_command(manager, package);

        if !params.confirm {
            // Plan only: nothing is spawned, nothing changes.
            let mut out = ToolOutput::new(format!(
                "install_uninstall uninstall plan — NOT RUN, awaiting your approval.\n\
                 package: {package}\n\
                 manager: {} ({})\n\
                 command: {}\n\
                 will remove: {package} (apt/dnf `remove` keeps configuration \
                 files; winget/brew remove the application)\n\
                 \n\
                 Nothing was removed. On confirm, the tool first checks the \
                 package is actually installed and refuses if it is not. To \
                 proceed, approve this exact plan and re-call install_uninstall with \
                 action=uninstall, package={package}, confirm=true.",
                manager.name(),
                std::env::consts::OS,
                command.display()
            ))
            .with_metadata(json!({
                "action": "uninstall",
                "package": package,
                "manager": manager.name(),
                "command": command.display(),
                "confirmed": false,
                "ran": false,
            }));
            out.title = Some(format!("install_uninstall uninstall plan: {package}"));
            return Ok(out);
        }

        let _guard = INSTALL_LOCK.lock().await;
        if !manager_available(manager).await {
            bail!("{}", manager_hint(manager));
        }
        if !is_installed(manager, package).await? {
            bail!(
                "{package} is not installed according to {}; nothing to remove.",
                manager.name()
            );
        }

        let output = run_command(&command, UNINSTALL_TIMEOUT).await?;
        if !output.status.success() {
            bail!(
                "uninstall of {package} failed ({}): {}",
                manager.name(),
                tail_of(&output)
            );
        }
        if is_installed(manager, package).await? {
            let mut out = ToolOutput::new(format!(
                "Uninstall of {package} ran, but {} still shows it as \
                 installed. Check the removal manually; uninstaller output: {}",
                manager.name(),
                tail_of(&output)
            ))
            .with_metadata(json!({
                "action": "uninstall",
                "package": package,
                "manager": manager.name(),
                "command": command.display(),
                "verified": false,
                "ran": true,
            }));
            out.title = Some(format!("install_uninstall uninstall unverified: {package}"));
            Ok(out)
        } else {
            let mut out = ToolOutput::new(format!(
                "Removed {package} with {}. Verified with the package manager.",
                manager.name()
            ))
            .with_metadata(json!({
                "action": "uninstall",
                "package": package,
                "manager": manager.name(),
                "command": command.display(),
                "verified": true,
                "ran": true,
            }));
            out.title = Some(format!("install_uninstall removed: {package}"));
            Ok(out)
        }
    }

    async fn list(&self, params: &InstallUninstallInput) -> Result<ToolOutput> {
        let manager = resolve_manager(&params.manager)?;
        let package = params
            .package
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        if let Some(package) = package {
            validate_package(package)?;
        }
        let command = list_command(manager, package);
        let output = run_command(&command, QUERY_TIMEOUT).await?;
        if !output.status.success() {
            bail!("list failed ({}): {}", manager.name(), tail_of(&output));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut out = ToolOutput::new(format!(
            "Installed packages ({}):\n{}",
            manager.name(),
            truncate(stdout.trim(), MAX_REPORT_CHARS)
        ))
        .with_metadata(json!({
            "action": "list",
            "manager": manager.name(),
            "filter": package,
        }));
        out.title = Some(format!("install_uninstall list ({})", manager.name()));
        Ok(out)
    }

    async fn search(&self, params: &InstallUninstallInput) -> Result<ToolOutput> {
        let query = params
            .package
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow::anyhow!("search needs a `package` query string"))?;
        // A search query is free text, not a package id: it is passed as a
        // single argv element (never a shell), so spaces are safe. Only
        // length and control characters are constrained.
        if query.len() > 128 || query.chars().any(char::is_control) {
            bail!("search query must be 1-128 characters without control characters");
        }
        let manager = resolve_manager(&params.manager)?;
        let command = search_command(manager, query);
        let output = run_command(&command, QUERY_TIMEOUT).await?;
        if !output.status.success() {
            bail!("search failed ({}): {}", manager.name(), tail_of(&output));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut out = ToolOutput::new(format!(
            "Search results for '{query}' ({}):\n{}",
            manager.name(),
            truncate(stdout.trim(), MAX_REPORT_CHARS)
        ))
        .with_metadata(json!({
            "action": "search",
            "package": query,
            "manager": manager.name(),
        }));
        out.title = Some(format!("install_uninstall search: {query}"));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::r3v_code_tool_core::ToolExecutionMode;

    fn test_ctx() -> ToolContext {
        ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::Direct,
        }
    }

    #[test]
    fn package_validation_accepts_real_ids() {
        for ok in [
            "BurntSushi.ripgrep.MSVC",
            "jqlang.jq",
            "ripgrep",
            "golang-go",
            "homebrew/cask/firefox",
            "python3.12",
            "node@20",
        ] {
            validate_package(ok).unwrap_or_else(|e| panic!("{ok} should be valid: {e}"));
        }
    }

    #[test]
    fn package_validation_rejects_injection() {
        for bad in [
            "",
            "-e",
            "--id",
            "foo; rm -rf /",
            "foo && whoami",
            "foo|cat",
            "foo bar",
            "foo$(id)",
            "foo`id`",
            "foo\"bar",
            "foo'bar",
            "foo\\bar",
            "/foo",
            "foo/",
            "foo//bar",
            "a/b/c/d",
        ] {
            assert!(validate_package(bad).is_err(), "{bad} should be rejected");
        }
        assert!(validate_package(&"x".repeat(129)).is_err());
    }

    #[test]
    fn winget_install_uses_exact_id_and_agreements() {
        let cmd = install_command(Manager::Winget, "BurntSushi.ripgrep.MSVC");
        assert_eq!(cmd.program, "winget");
        assert_eq!(
            cmd.args,
            vec![
                "install",
                "--id",
                "BurntSushi.ripgrep.MSVC",
                "-e",
                "--accept-source-agreements",
                "--accept-package-agreements",
            ]
        );
        assert_eq!(
            cmd.display(),
            "winget install --id BurntSushi.ripgrep.MSVC -e \
             --accept-source-agreements --accept-package-agreements"
        );
    }

    #[test]
    fn uninstall_commands_are_exact_and_non_interactive() {
        assert_eq!(
            uninstall_command(Manager::Winget, "Some.App").args,
            vec!["uninstall", "--id", "Some.App", "-e", "--silent"]
        );
        assert_eq!(
            uninstall_command(Manager::Apt, "ripgrep").args,
            vec!["remove", "-y", "ripgrep"]
        );
        assert_eq!(
            uninstall_command(Manager::Dnf, "ripgrep").args,
            vec!["remove", "-y", "ripgrep"]
        );
        assert_eq!(
            uninstall_command(Manager::Brew, "ripgrep").args,
            vec!["uninstall", "ripgrep"]
        );
    }

    #[test]
    fn apt_search_uses_apt_cache() {
        let cmd = search_command(Manager::Apt, "ripgrep");
        assert_eq!(cmd.program, "apt-cache");
        assert_eq!(cmd.args, vec!["search", "ripgrep"]);
    }

    #[tokio::test]
    async fn install_without_confirm_is_plan_only() {
        // No process is spawned on this path by construction (manager
        // resolution only scans PATH); the test asserts the plan text.
        let tool = InstallUninstallTool;
        let out = tool
            .execute(
                json!({
                    "action": "install",
                    "package": "BurntSushi.ripgrep.MSVC",
                    "manager": "winget",
                }),
                test_ctx(),
            )
            .await;
        // On non-Windows hosts winget resolution fails before any plan;
        // the plan itself is what this test pins, so only assert on
        // Windows where the manager resolves.
        #[cfg(windows)]
        {
            let out = out.unwrap();
            assert!(out.output.contains("NOT RUN"), "{}", out.output);
            assert!(out.output.contains("confirm=true"), "{}", out.output);
            assert_eq!(out.metadata.unwrap()["ran"], false);
        }
        #[cfg(not(windows))]
        {
            assert!(out.is_err(), "winget must not resolve off Windows");
        }
    }

    #[test]
    fn execution_class_is_read_only_for_queries() {
        // `matches!` rather than `==`: no claim is made here about whether
        // ToolExecutionClass derives PartialEq.
        let tool = InstallUninstallTool;
        assert!(matches!(
            tool.execution_class(&json!({"action": "list"})),
            ToolExecutionClass::ReadOnly
        ));
        assert!(matches!(
            tool.execution_class(&json!({"action": "search"})),
            ToolExecutionClass::ReadOnly
        ));
        assert!(matches!(
            tool.execution_class(&json!({"action": "install"})),
            ToolExecutionClass::Mutating
        ));
        assert!(matches!(
            tool.execution_class(&json!({"action": "uninstall"})),
            ToolExecutionClass::Mutating
        ));
        // Unknown/missing action defaults to the safe side.
        assert!(matches!(
            tool.execution_class(&json!({})),
            ToolExecutionClass::Mutating
        ));
    }
}
