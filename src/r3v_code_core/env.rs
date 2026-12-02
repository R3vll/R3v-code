use std::ffi::OsStr;

/// Mutate the process environment for r3v_code runtime configuration.
///
/// Rust 2024 makes environment mutation unsafe because it can race with
/// concurrent environment access in foreign code. r3v_code intentionally mutates
/// process-local env vars to coordinate provider/runtime bootstrap before or
/// during task execution. We centralize that unsafety here so call sites remain
/// auditable.
pub fn set_var<K, V>(key: K, value: V)
where
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    // SAFETY: r3v_code treats these mutations as process-global configuration.
    // They are a pre-existing design choice used throughout startup, auth,
    // provider bootstrap, tests, and self-dev flows. Centralizing the unsafe
    // operation here makes the Rust 2024 requirement explicit without
    // scattering unsafe blocks across hundreds of call sites.
    unsafe {
        std::env::set_var(key, value);
    }
}

/// Remove a process environment variable used by r3v_code runtime configuration.
pub fn remove_var<K>(key: K)
where
    K: AsRef<OsStr>,
{
    // SAFETY: see `set_var` above; this is the corresponding centralized
    // removal operation for the same process-global configuration surface.
    unsafe {
        std::env::remove_var(key);
    }
}

/// Environment variables that describe how r3v_code resolves and routes a
/// request.
///
/// R3v_code sets several of these itself during startup and provider
/// activation (see `provider_catalog` and `provider::activation`), and the
/// process environment is then inherited by every child process. These
/// variables are r3v_code's own runtime configuration, not part of the
/// environment contract that tools run under.
///
/// Tool subprocesses therefore get a process environment without them: a shell
/// command, browser driver, or recon tool has no use for alpha's provider and
/// routing state, and including it would expose internal configuration as
/// ordinary tool output.
///
/// Deliberately excluded: tool plumbing tools do rely on
/// (`R3V_CODE_SCRATCH_DIR`), self-dev/build plumbing, and credential
/// variables. Those are separate concerns with their own blast radius.
pub const INTERNAL_ROUTING_ENV_VARS: &[&str] = &[
    // Active identity
    "R3V_CODE_MODEL",
    "R3V_CODE_PROVIDER",
    "R3V_CODE_ACTIVE_PROVIDER",
    "R3V_CODE_RUNTIME_PROVIDER",
    "R3V_CODE_PROVIDER_PROFILE_ACTIVE",
    "R3V_CODE_PROVIDER_PROFILE_NAME",
    "R3V_CODE_NAMED_PROVIDER_PROFILE",
    "R3V_CODE_INITIAL_PROVIDER_EXPLICIT",
    // Per-role model selection
    "R3V_CODE_AMBIENT_MODEL",
    "R3V_CODE_AMBIENT_PROVIDER",
    "R3V_CODE_AUTOJUDGE_MODEL",
    "R3V_CODE_AUTOREVIEW_MODEL",
    "R3V_CODE_SWARM_MODEL",
    "R3V_CODE_MEMORY_MODEL",
    "R3V_CODE_ISSUE_DRIVEN_LIVE_MODEL",
    "R3V_CODE_ISSUE_DRIVEN_LIVE_PROVIDER",
    "R3V_CODE_OPENCODE_ZEN_LIVE_TOOL_MODEL",
    // Provider model pins
    "R3V_CODE_ANTHROPIC_MODEL",
    "R3V_CODE_ANTIGRAVITY_MODEL",
    "R3V_CODE_BEDROCK_MODEL",
    "R3V_CODE_CLAUDE_CLI_MODEL",
    "R3V_CODE_COPILOT_MODEL",
    "R3V_CODE_CURSOR_MODEL",
    "R3V_CODE_GEMINI_MODEL",
    "R3V_CODE_OPENAI_MODEL",
    "R3V_CODE_OPENAI_COMPAT_DEFAULT_MODEL",
    "R3V_CODE_MEMORY_EMBEDDING_MODEL",
    // OpenRouter routing internals
    "R3V_CODE_OPENROUTER_MODEL",
    "R3V_CODE_OPENROUTER_STATIC_MODELS",
    "R3V_CODE_OPENROUTER_MODEL_CATALOG",
    "R3V_CODE_OPENROUTER_PROVIDER",
    "R3V_CODE_OPENROUTER_PROVIDER_FEATURES",
    "R3V_CODE_OPENROUTER_TRANSPORT_STATE",
    "R3V_CODE_OPENROUTER_API_BASE",
    "R3V_CODE_OPENROUTER_ENV_FILE",
    "R3V_CODE_OPENROUTER_CONTEXT_WINDOW",
    "R3V_CODE_OPENROUTER_MAX_TOKENS",
    "R3V_CODE_OPENROUTER_CACHE_NAMESPACE",
    "R3V_CODE_OPENROUTER_NO_FALLBACK",
    "R3V_CODE_OPENROUTER_ALLOW_NO_AUTH",
    "R3V_CODE_CROSS_PROVIDER_FAILOVER",
    "R3V_CODE_SAME_PROVIDER_ACCOUNT_FAILOVER",
    // Auth-header configuration lives in R3V_CODE_CREDENTIAL_ENV_VARS, not
    // here, because those values carry a bearer credential.
    // Catalog / bootstrap routing state
    "R3V_CODE_REMOTE_BOOTSTRAP_MODEL_CATALOG",
    "R3V_CODE_DISABLE_CATALOG_REFRESH",
    "R3V_CODE_LOG_SERVED_MODEL",
];

/// R3v_code's own copies of credential material.
///
/// Every one of these is a *secret or a pointer to one*. R3v_code holds them
/// in its own process environment for provider auth, and the environment is
/// inherited by tool subprocesses, so a tool output could contain them. Tool
/// output is rendered straight into the transcript, so anything in it should
/// be something the user is comfortable reading and copying.
///
/// Scope is deliberately narrow: only `R3V_CODE_*`. A user's own
/// `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `GITHUB_TOKEN` are theirs to place
/// in the environment of the tools they run, and r3v_code does not get to
/// decide that. The `R3V_CODE_`-prefixed entries are r3v_code's working
/// copies of the same material.
pub const R3V_CODE_CREDENTIAL_ENV_VARS: &[&str] = &[
    "R3V_CODE_API_KEY",
    "R3V_CODE_ANTHROPIC_API_KEY",
    "R3V_CODE_ANTIGRAVITY_CLIENT_SECRET",
    "R3V_CODE_BING_API_KEY",
    "R3V_CODE_BING_API_KEY_ENV",
    "R3V_CODE_COPILOT_ALLOW_GH_AUTH_TOKEN",
    "R3V_CODE_DISCORD_BOT_TOKEN",
    "R3V_CODE_TELEGRAM_BOT_TOKEN",
    "R3V_CODE_JADE_RELAY_TOKEN",
    "R3V_CODE_JADE_RELAY_TOKEN_ID",
    "R3V_CODE_SMTP_PASSWORD",
    "R3V_CODE_OPENAI_COMPAT_API_KEY_NAME",
    "R3V_CODE_OPENROUTER_API_KEY_NAME",
    "R3V_CODE_OPENROUTER_AUTH_HEADER",
    "R3V_CODE_OPENROUTER_AUTH_HEADER_NAME",
    "R3V_CODE_OPENROUTER_DYNAMIC_BEARER_PROVIDER",
    "R3V_CODE_AUTH_LIFECYCLE_CEREBRAS_API_KEY",
    "R3V_CODE_AUTH_LIFECYCLE_OPENCODE_API_KEY",
];

/// Anything that can drop an environment variable from a not-yet-spawned
/// process.
///
/// Implemented for both `std::process::Command` and
/// `tokio::process::Command` so the environment filter is a single call
/// regardless of which runtime a tool spawns through.
pub trait CommandEnv {
    fn remove_env(&mut self, key: &str);
}

impl CommandEnv for std::process::Command {
    fn remove_env(&mut self, key: &str) {
        self.env_remove(key);
    }
}

impl CommandEnv for tokio::process::Command {
    fn remove_env(&mut self, key: &str) {
        self.env_remove(key);
    }
}

/// Build a command whose child process does not inherit r3v_code's internal
/// configuration.
///
/// Removes both [`INTERNAL_ROUTING_ENV_VARS`] (routing and model identity)
/// and [`R3V_CODE_CREDENTIAL_ENV_VARS`] (alpha's working copies of secrets).
/// Apply this to processes the agent can start — shell, python, browser,
/// scrapers, recon tools. Do **not** apply it to r3v_code's own respawn paths
/// (`/reload`, self-dev, ACP bootstrap): those start a new R3v_code process
/// that needs this configuration to rebuild its provider state.
///
/// Tool output is presented to the user as ordinary program output, so the
/// tool environment should contain what tools need and nothing that belongs to
/// alpha's internals.
pub fn strip_internal_env<T: CommandEnv>(command: &mut T) {
    for key in INTERNAL_ROUTING_ENV_VARS {
        command.remove_env(key);
    }
    for key in R3V_CODE_CREDENTIAL_ENV_VARS {
        command.remove_env(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_list_has_no_duplicates_and_no_blank_keys() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for key in INTERNAL_ROUTING_ENV_VARS {
            assert!(!key.trim().is_empty(), "blank routing env key");
            assert!(
                key.starts_with("R3V_CODE_"),
                "{key} is not r3v_code-owned"
            );
            assert!(seen.insert(*key), "duplicate routing env key: {key}");
        }
    }

    /// Regression guard for the routing variables that were being reported as
    /// ordinary tool output.
    #[test]
    fn the_reported_leak_vars_are_all_covered() {
        for key in [
            "R3V_CODE_OPENROUTER_MODEL",
            "R3V_CODE_OPENROUTER_STATIC_MODELS",
            "R3V_CODE_OPENROUTER_MODEL_CATALOG",
        ] {
            assert!(
                INTERNAL_ROUTING_ENV_VARS.contains(&key),
                "{key} is still inherited by tool subprocesses"
            );
        }
    }

    /// Tool plumbing must survive the filter or tool output paths break.
    #[test]
    fn tool_plumbing_is_preserved() {
        for key in ["R3V_CODE_SCRATCH_DIR", "R3V_CODE_READY_FD"] {
            assert!(
                !INTERNAL_ROUTING_ENV_VARS.contains(&key),
                "{key} is tool plumbing and must remain available"
            );
        }
    }

    #[test]
    fn credential_list_is_alpha_owned_and_secret_bearing() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for key in R3V_CODE_CREDENTIAL_ENV_VARS {
            assert!(
                key.starts_with("R3V_CODE_"),
                "{key} is not r3v_code-owned"
            );
            assert!(!key.trim().is_empty(), "blank credential env key");
            assert!(seen.insert(*key), "duplicate credential env key: {key}");
        }
    }

    /// The user's own credentials are theirs to expose to the tools they run;
    /// alpha must not remove them.
    #[test]
    fn user_owned_credentials_are_left_alone() {
        for key in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GITHUB_TOKEN",
            "OPENROUTER_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(
                !R3V_CODE_CREDENTIAL_ENV_VARS.contains(&key),
                "{key} belongs to the user and must not be removed from tool processes"
            );
        }
    }

    /// The two lists must not overlap; a duplicate would be dead weight and a
    /// signal that one of them was edited carelessly.
    #[test]
    fn routing_and_credential_lists_are_disjoint() {
        for key in R3V_CODE_CREDENTIAL_ENV_VARS {
            assert!(
                !INTERNAL_ROUTING_ENV_VARS.contains(key),
                "{key} appears in both lists"
            );
        }
    }

    /// `Command::get_envs()` reports the command's *overrides*, not the inherited
    /// environment. `env_remove` records the key with a `None` value, which is
    /// the removal marker — so the correct assertion is that the key is
    /// present-and-`None`, not absent.
    #[test]
    fn filter_marks_the_vars_for_removal_from_the_child_environment() {
        use std::collections::HashMap;
        let routing = "R3V_CODE_OPENROUTER_MODEL";
        let credential = "R3V_CODE_ANTHROPIC_API_KEY";
        // SAFETY: single-threaded test scope; production code centralizes
        // env mutation in this module's helpers for good reason.
        unsafe {
            std::env::set_var(routing, "routing-placeholder");
            std::env::set_var(credential, "credential-placeholder");
        }

        let mut command = std::process::Command::new("program-name-not-executed");
        strip_internal_env(&mut command);
        let overrides = command
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect::<HashMap<_, _>>();

        for key in [routing, credential] {
            assert_eq!(
                overrides.get(key),
                Some(&None),
                "{key} must be recorded as a removal, not as a value or left inherited"
            );
        }

        unsafe {
            std::env::remove_var(routing);
            std::env::remove_var(credential);
        }
    }
}
