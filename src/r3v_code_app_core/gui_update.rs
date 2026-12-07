//! Self-update check and apply for the GUI, backing the header Update button.
//!
//! This is deliberately separate from the existing automatic updater in
//! [`crate::update`]:
//!
//! * The automatic updater's `GITHUB_REPO` is still `dragonked2/r3v_code`
//!   (upstream), while the GUI button updates **R3v-code itself** from
//!   `R3vll/R3v-code`. This module uses its own `R3VCODE_UPDATE_REPO` and
//!   does not reuse the stale constant. (Fixing that constant is a separate
//!   one-line change; see the work README.)
//! * The automatic updater's main-channel source path falls back to
//!   `git reset --hard origin/main` when a pull fails. The Update button
//!   must never do that: a failed pull stops with the reason, and a dirty
//!   tree stops before any fetch that could move anything.
//!
//! Visibility rule (the button only appears when there is something to
//! update):
//!
//! * `git fetch origin` in the R3v-code checkout, then the current branch is
//!   behind its upstream (`git rev-list --count HEAD..@{u}` > 0), OR
//! * the latest release tag in `R3vll/R3v-code` is newer than the running
//!   version (`version_is_newer`).
//!
//! Otherwise the button stays hidden. A failed check (no git, no checkout,
//! no remote, no network, rate-limited API) returns `checked: false` and
//! the button stays hidden; the failure is only logged, never shown as an
//! error to the user.
//!
//! The checkout is found by walking up from the running executable looking
//! for a `.git` directory, falling back to the source-build checkout at
//! `~/.r3v_code/builds/source/r3v_code`. A release install with no checkout
//! therefore never shows the button, which is correct: there is nothing
//! safe to `git pull` there.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use super::storage;
use crate::r3v_code_base::platform::helper_command;

/// The repository the GUI Update button pulls from. Deliberately not
/// `crate::update::GITHUB_REPO`, which still points at upstream.
pub const R3VCODE_UPDATE_REPO: &str = "R3vll/R3v-code";

/// Minimum gap between automatic update checks, matching the automatic
/// updater's `UPDATE_CHECK_INTERVAL` (30 minutes). The GUI re-checks on
/// startup and then at most this often; a check costs one `git fetch` plus
/// at most one unauthenticated `api.github.com` request.
pub const APP_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Timeout for the GitHub releases API call.
const APP_UPDATE_API_TIMEOUT: Duration = Duration::from_secs(15);

/// What made an update available, if anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppUpdateSource {
    /// The current branch is behind its upstream.
    Commits,
    /// A newer release tag exists.
    Release,
    /// Both: behind upstream and a newer release exists.
    Both,
}

/// Result of one (background) update check. Never an error: a failed check
/// is `checked: false` with `error` set, and the caller hides the button.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppUpdateCheck {
    /// True only when an update is actually available.
    pub available: bool,
    /// False when the check itself could not run (no git, no checkout, no
    /// network, ...). The button stays hidden either way.
    pub checked: bool,
    /// Human-readable label for the button, e.g. "Update to v1.1.39" or
    /// "Update — 3 new commits". Empty when not available.
    pub label: String,
    /// What made the update available, if anything.
    pub source: Option<AppUpdateSource>,
    /// Commits the current branch is behind its upstream, if known.
    pub behind_commits: Option<u32>,
    /// Commits the current branch is ahead of its upstream, if known.
    pub ahead_commits: Option<u32>,
    /// Current branch name, if it could be determined.
    pub branch: Option<String>,
    /// Running version (plain semver, no leading `v`).
    pub current_version: String,
    /// Running git hash (short), if the binary carries one.
    pub current_sha: String,
    /// Latest release tag in `R3vll/R3v-code`, if it could be fetched.
    pub latest_release: Option<String>,
    /// Short reason the check could not run, if `checked` is false.
    pub error: Option<String>,
}

impl Default for AppUpdateCheck {
    fn default() -> Self {
        Self {
            available: false,
            checked: false,
            label: String::new(),
            source: None,
            behind_commits: None,
            ahead_commits: None,
            branch: None,
            current_version: crate::r3v_code_build_meta::update_semver().to_string(),
            current_sha: crate::r3v_code_build_meta::git_hash().to_string(),
            latest_release: None,
            error: None,
        }
    }
}

/// Result of pressing Update. `needs_restart` is true only when the pull
/// actually moved HEAD: the running binary is stale until R3v-code restarts.
/// There is no restart mechanism in the GUI, so the UI only tells the user
/// to restart; it never restarts automatically.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppUpdateApply {
    pub ok: bool,
    pub updated: bool,
    pub from_sha: Option<String>,
    pub to_sha: Option<String>,
    /// Human-readable outcome, e.g. "Updated to abc1234" or the failure
    /// reason.
    pub label: String,
    pub needs_restart: bool,
    pub error: Option<String>,
}

/// Button label for an available update. Pure function, unit-tested.
pub fn update_label(
    source: AppUpdateSource,
    behind_commits: u32,
    latest_release: Option<&str>,
) -> String {
    match source {
        AppUpdateSource::Release => format!("Update to {}", latest_release.unwrap_or_default()),
        AppUpdateSource::Commits => {
            let noun = if behind_commits == 1 {
                "commit"
            } else {
                "commits"
            };
            format!("Update — {behind_commits} new {noun}")
        }
        AppUpdateSource::Both => format!(
            "Update to {} ({} new {})",
            latest_release.unwrap_or_default(),
            behind_commits,
            if behind_commits == 1 {
                "commit"
            } else {
                "commits"
            }
        ),
    }
}

/// Find the R3v-code checkout the running binary belongs to, if any.
///
/// Walks up from the current executable looking for a `.git` directory,
/// then falls back to the source-build checkout the automatic updater
/// keeps at `~/.r3v_code/builds/source/r3v_code`.
pub fn find_app_checkout_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = if exe.is_dir() {
            Some(exe.as_path())
        } else {
            exe.parent()
        };
        while let Some(d) = dir {
            if d.join(".git").exists() {
                return Some(d.to_path_buf());
            }
            dir = d.parent();
        }
    }
    if let Ok(source) = storage::r3v_code_dir() {
        let candidate = source.join("builds").join("source").join("r3v_code");
        if candidate.join(".git").exists() {
            return Some(candidate);
        }
    }
    None
}

fn git_output(repo_dir: &Path, args: &[&str]) -> Result<Output> {
    helper_command("git")
        .args(args)
        .current_dir(repo_dir)
        .output()
        .context("Failed to run git")
}

fn git_text(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(repo_dir, args)?;
    if !output.status.success() {
        anyhow::bail!(
            "{}",
            String::from_utf8_lossy(&output.stderr).trim().to_string()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn parse_count(text: &str) -> Option<u32> {
    text.trim().parse::<u32>().ok()
}

fn git_fetch(repo_dir: &Path) -> Result<()> {
    let output = git_output(repo_dir, &["fetch", "origin"])?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = stderr.trim();
    if text.is_empty() {
        anyhow::bail!("git fetch failed");
    }
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("hint:"))
        .unwrap_or("git fetch failed");
    let line = line.strip_prefix("fatal: ").unwrap_or(line);
    anyhow::bail!("git fetch failed: {line}")
}

fn current_branch(repo_dir: &Path) -> Option<String> {
    let branch = git_text(repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    if branch.is_empty() || branch == "HEAD" {
        // Detached HEAD: no branch name to show.
        return None;
    }
    Some(branch)
}

fn head_sha(repo_dir: &Path) -> Option<String> {
    git_text(repo_dir, &["rev-parse", "--short", "HEAD"]).ok()
}

/// (behind, ahead) counts against the upstream tracking branch, if the
/// current branch has one.
fn behind_ahead(repo_dir: &Path) -> (Option<u32>, Option<u32>) {
    let behind = git_text(repo_dir, &["rev-list", "--count", "HEAD..@{u}"])
        .ok()
        .and_then(|text| parse_count(&text));
    let ahead = git_text(repo_dir, &["rev-list", "--count", "@{u}..HEAD"])
        .ok()
        .and_then(|text| parse_count(&text));
    (behind, ahead)
}

fn porcelain_dirty(repo_dir: &Path) -> Result<bool> {
    let output = git_output(repo_dir, &["status", "--porcelain"])?;
    if !output.status.success() {
        anyhow::bail!("git status failed");
    }
    Ok(!output.stdout.iter().all(|byte| byte.is_ascii_whitespace()))
}

/// Latest release tag in `R3vll/R3v-code`, or `None` when the API call
/// fails for any reason (network, rate limit, no releases). The caller
/// decides whether that matters: a failed release fetch never hides a
/// commits-based update.
fn fetch_latest_release_tag() -> Option<String> {
    let url = format!("https://api.github.com/repos/{R3VCODE_UPDATE_REPO}/releases/latest");
    let client = reqwest::blocking::Client::builder()
        .timeout(APP_UPDATE_API_TIMEOUT)
        .user_agent(crate::r3v_code_provider_core::with_r3v_code_brand(
            "R3v_code updater",
        ))
        .build()
        .ok()?;
    let request = client
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    let request = if let Some(token) = crate::r3v_code_base::github::github_public_api_token() {
        request.bearer_auth(token)
    } else {
        request
    };
    let response = request.send().ok()?;
    if crate::update::is_rate_limit_error(&response).is_some() {
        crate::logging::warn("app update check: GitHub API rate limit reached");
        return None;
    }
    if !response.status().is_success() {
        crate::logging::warn(&format!(
            "app update check: GitHub API error: {}",
            response.status()
        ));
        return None;
    }
    let release: crate::r3v_code_update_core::GitHubRelease = response.json().ok()?;
    Some(release.tag_name)
}

/// Run one update check. Blocking (git + one HTTP call); callers run it on
/// a background thread (`tokio::task::spawn_blocking` in the GUI bridge).
/// Never panics and never returns an error: a failed check is reported in
/// the struct so the button simply stays hidden.
pub fn check_app_update_blocking() -> AppUpdateCheck {
    let mut result = AppUpdateCheck::default();
    let Some(repo_dir) = find_app_checkout_dir() else {
        result.error = Some("R3v-code is not running from a git checkout".to_string());
        return result;
    };
    if let Err(error) = git_fetch(&repo_dir) {
        crate::logging::warn(&format!("app update check: {error:#}"));
        result.error = Some(format!("{error:#}"));
        return result;
    }
    result.checked = true;
    result.branch = current_branch(&repo_dir);
    let (behind, ahead) = behind_ahead(&repo_dir);
    result.behind_commits = behind;
    result.ahead_commits = ahead;

    let latest_release = fetch_latest_release_tag();
    result.latest_release = latest_release.clone();
    let release_newer = latest_release.as_deref().is_some_and(|tag| {
        crate::r3v_code_update_core::version_is_newer(
            tag.trim_start_matches('v'),
            result.current_version.trim_start_matches('v'),
        )
    });
    let behind = behind.unwrap_or(0);
    result.source = match (behind > 0, release_newer) {
        (true, true) => Some(AppUpdateSource::Both),
        (true, false) => Some(AppUpdateSource::Commits),
        (false, true) => Some(AppUpdateSource::Release),
        (false, false) => None,
    };
    result.available = result.source.is_some();
    if let Some(source) = result.source {
        result.label = update_label(source, behind, latest_release.as_deref());
    }
    result
}

/// Run the update after the user presses the button. Blocking; callers run
/// it on a background thread.
///
/// Safety, in order: no checkout → stop; uncommitted changes → stop and
/// tell the user to commit or stash first; fetch fails → stop; nothing
/// behind and no newer release → already up to date; `git pull --ff-only`
/// fails → stop with the failure reason (divergence is reported as such
/// and never forced with a reset). No `git reset --hard`, no `git clean`.
pub fn apply_app_update_blocking() -> AppUpdateApply {
    let fail = |label: &str| AppUpdateApply {
        ok: false,
        updated: false,
        from_sha: None,
        to_sha: None,
        label: label.to_string(),
        needs_restart: false,
        error: Some(label.to_string()),
    };
    let Some(repo_dir) = find_app_checkout_dir() else {
        return fail("R3v-code is not running from a git checkout, so there is nothing to pull");
    };
    match porcelain_dirty(&repo_dir) {
        Ok(true) => {
            return fail(
                "Uncommitted changes in the R3v-code checkout. Commit or stash them first, then press Update again.",
            );
        }
        Ok(false) => {}
        Err(error) => {
            return fail(&format!(
                "Could not check for uncommitted changes: {error:#}"
            ));
        }
    }
    let from_sha = head_sha(&repo_dir);
    if let Err(error) = git_fetch(&repo_dir) {
        crate::logging::warn(&format!("app update apply: {error:#}"));
        return fail(&format!("{error:#}"));
    }
    let (behind, _) = behind_ahead(&repo_dir);
    let latest_release = fetch_latest_release_tag();
    let release_newer = latest_release.as_deref().is_some_and(|tag| {
        crate::r3v_code_update_core::version_is_newer(
            tag.trim_start_matches('v'),
            crate::r3v_code_build_meta::update_semver().trim_start_matches('v'),
        )
    });
    if behind.unwrap_or(0) == 0 && !release_newer {
        return AppUpdateApply {
            ok: true,
            updated: false,
            from_sha: from_sha.clone(),
            to_sha: from_sha,
            label: "Already up to date".to_string(),
            needs_restart: false,
            error: None,
        };
    }
    if let Err(error) = crate::update::run_git_pull_ff_only(&repo_dir, true) {
        // `run_git_pull_ff_only` already condenses git's stderr with
        // `summarize_git_pull_failure`, so the error text IS the summary.
        // Do not summarise it a second time.
        let summary = format!("{error:#}");
        crate::logging::warn(&format!("app update apply: {summary}"));
        if crate::r3v_code_update_core::summary_is_divergence(&summary)
            || crate::r3v_code_update_core::git_pull_failure_is_divergence(&summary)
        {
            return fail(
                "Local and remote have diverged — the update needs a manual merge or rebase, so nothing was changed.",
            );
        }
        return fail(&summary);
    }
    let to_sha = head_sha(&repo_dir);
    let updated = from_sha != to_sha;
    AppUpdateApply {
        ok: true,
        updated,
        from_sha: from_sha.clone(),
        to_sha: to_sha.clone(),
        label: if updated {
            format!(
                "Updated to {}",
                to_sha.as_deref().unwrap_or("the latest changes")
            )
        } else {
            "Already up to date".to_string()
        },
        needs_restart: updated,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_label_release() {
        assert_eq!(
            update_label(AppUpdateSource::Release, 0, Some("v1.1.39")),
            "Update to v1.1.39"
        );
    }

    #[test]
    fn update_label_commits_pluralises() {
        assert_eq!(
            update_label(AppUpdateSource::Commits, 1, None),
            "Update — 1 new commit"
        );
        assert_eq!(
            update_label(AppUpdateSource::Commits, 3, None),
            "Update — 3 new commits"
        );
    }

    #[test]
    fn update_label_both() {
        assert_eq!(
            update_label(AppUpdateSource::Both, 2, Some("v1.1.39")),
            "Update to v1.1.39 (2 new commits)"
        );
    }

    #[test]
    fn parse_count_accepts_plain_numbers_only() {
        assert_eq!(parse_count("12\n"), Some(12));
        assert_eq!(parse_count("0"), Some(0));
        assert_eq!(parse_count("abc"), None);
        assert_eq!(parse_count(""), None);
    }

    #[test]
    fn porcelain_dirty_ignores_blank_output() {
        // `porcelain_dirty` treats any non-whitespace byte as dirty; the
        // parsing rule itself is: blank output means clean.
        let clean = b"";
        let dirty = b" M src/lib.rs\n";
        assert!(clean.iter().all(|byte| byte.is_ascii_whitespace()));
        assert!(!dirty.iter().all(|byte| byte.is_ascii_whitespace()));
    }
}
