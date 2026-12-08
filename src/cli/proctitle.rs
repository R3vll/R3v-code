//! Mapping from parsed CLI arguments to an initial process title.
//!
//! This logic depends on the clap `Args`/`Command` types defined in `cli`, so
//! it lives in the CLI layer. The low-level title-setting primitives it uses
//! (`compact_process_title`, `session_name`, `set_title`) live in the
//! `process_title` core module.

use crate::cli::args::{AmbientCommand, Args, Command};
use crate::r3v_code_base::process_title::{compact_process_title, session_name, set_title};

pub(crate) fn initial_title(args: &Args) -> String {
    if args.gui {
        return "r3v_code gui".to_string();
    }
    match &args.command {
        Some(Command::Gui { .. }) => "r3v_code gui".to_string(),
        Some(Command::Serve { .. }) => "r3v_code:server".to_string(),
        Some(Command::Acp) => "r3v_code acp".to_string(),
        Some(Command::Server { .. }) => "r3v_code server".to_string(),
        Some(Command::Connect) => "r3v_code:client".to_string(),
        Some(Command::Support { .. }) => "r3v_code:support".to_string(),
        Some(Command::Run { .. }) => "r3v_code run".to_string(),
        Some(Command::Login { .. }) => "r3v_code login".to_string(),
        Some(Command::Account { .. }) => "r3v_code account".to_string(),
        Some(Command::Repl) => "r3v_code repl".to_string(),
        Some(Command::Update) => "r3v_code update".to_string(),
        Some(Command::Quickstart) => "r3v_code quickstart".to_string(),
        Some(Command::Doctor { .. }) => "r3v_code doctor".to_string(),
        Some(Command::Telemetry(_)) => "r3v_code telemetry".to_string(),
        Some(Command::Version { .. }) => "r3v_code version".to_string(),
        Some(Command::Usage { .. }) => "r3v_code usage".to_string(),
        Some(Command::SelfDev { .. }) => "r3v_code:selfdev".to_string(),
        Some(Command::Debug { .. }) => "r3v_code debug".to_string(),
        Some(Command::Auth(_)) => "r3v_code auth".to_string(),
        Some(Command::Provider(_)) => "r3v_code provider".to_string(),
        Some(Command::Memory(_)) => "r3v_code memory".to_string(),
        Some(Command::Session(_)) => "r3v_code session".to_string(),
        Some(Command::Ambient(subcommand)) => match subcommand {
            AmbientCommand::RunVisible => "r3v_code ambient visible".to_string(),
            _ => "r3v_code ambient".to_string(),
        },
        Some(Command::Schedule(_)) => "r3v_code schedule".to_string(),
        Some(Command::Cloud(_)) => "r3v_code cloud".to_string(),
        Some(Command::Plugin(_)) => "r3v_code plugin".to_string(),
        Some(Command::Pair { .. }) => "r3v_code pair".to_string(),
        Some(Command::Permissions) => "r3v_code permissions".to_string(),
        Some(Command::Transcript { .. }) => "r3v_code transcript".to_string(),
        Some(Command::Dictate { .. }) => "r3v_code dictate".to_string(),
        Some(Command::SetupHotkey {
            listen_macos_hotkey,
            notify_cli_launch,
            listen_windows_hotkey,
            uninstall,
        }) => {
            if *listen_macos_hotkey || *listen_windows_hotkey {
                "r3v_code hotkey listener".to_string()
            } else if notify_cli_launch.is_some() {
                "r3v_code shortcut reminder".to_string()
            } else if *uninstall {
                "r3v_code hotkey uninstall".to_string()
            } else {
                "r3v_code hotkey setup".to_string()
            }
        }
        Some(Command::Browser { .. }) => "r3v_code browser".to_string(),
        Some(Command::Replay { .. }) => "r3v_code replay".to_string(),
        Some(Command::Model(_)) => "r3v_code model".to_string(),
        Some(Command::ProviderTestCoverage { .. }) => "r3v_code provider-test-coverage".to_string(),
        Some(Command::ProviderDoctor { .. }) => "r3v_code provider-doctor".to_string(),
        Some(Command::BugBounty { .. }) => "r3v_code bugbounty".to_string(),
        Some(Command::AuthTest { .. }) => "r3v_code auth-test".to_string(),
        Some(Command::Restart { .. }) => "r3v_code restart".to_string(),
        Some(Command::Menubar { .. }) => "r3v_code menubar".to_string(),
        Some(Command::SetupLauncher) => "r3v_code setup-launcher".to_string(),
        #[cfg(unix)]
        Some(Command::ApiBridge { .. }) => "r3v_code api-bridge".to_string(),
        None => {
            if let Some(resume) = args.resume.as_deref().filter(|resume| !resume.is_empty()) {
                let prefix = if crate::cli::selfdev::client_selfdev_requested() {
                    "r3v_code:d:"
                } else {
                    "r3v_code:c:"
                };
                compact_process_title(prefix, Some(&session_name(resume)))
            } else if crate::cli::selfdev::client_selfdev_requested() {
                "r3v_code:selfdev".to_string()
            } else {
                "r3v_code:client".to_string()
            }
        }
    }
}

pub(crate) fn set_initial_title(args: &Args) {
    set_title(initial_title(args));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::r3v_code_base::storage::lock_test_env;
    use clap::Parser;

    const SELFDEV_ENV: &str = crate::r3v_code_selfdev_types::CLIENT_SELFDEV_ENV;

    fn with_selfdev_env_removed<T>(f: impl FnOnce() -> T) -> T {
        let _guard = lock_test_env();
        let previous = std::env::var_os(SELFDEV_ENV);
        crate::r3v_code_core::env::remove_var(SELFDEV_ENV);
        let result = f();
        if let Some(value) = previous {
            crate::r3v_code_core::env::set_var(SELFDEV_ENV, value);
        }
        result
    }

    #[test]
    fn initial_title_labels_server() {
        with_selfdev_env_removed(|| {
            let args = Args::parse_from(["r3v_code", "serve"]);
            assert_eq!(initial_title(&args), "r3v_code:server");
        });
    }

    #[test]
    fn initial_title_labels_resume_client_with_short_name() {
        with_selfdev_env_removed(|| {
            let args = Args::parse_from(["r3v_code", "--resume", "session_fox_123"]);
            assert_eq!(initial_title(&args), "r3v_code:c:fox");
        });
    }

    #[test]
    fn initial_title_labels_selfdev_command() {
        with_selfdev_env_removed(|| {
            let args = Args::parse_from(["r3v_code", "self-dev"]);
            assert_eq!(initial_title(&args), "r3v_code:selfdev");
        });
    }

    #[test]
    fn initial_title_labels_windows_hotkey_listener() {
        let args = Args::parse_from(["r3v_code", "setup-hotkey", "--listen-windows-hotkey"]);
        assert_eq!(initial_title(&args), "r3v_code hotkey listener");
    }

    #[test]
    fn initial_title_labels_hotkey_uninstall() {
        let args = Args::parse_from(["r3v_code", "setup-hotkey", "--uninstall"]);
        assert_eq!(initial_title(&args), "r3v_code hotkey uninstall");
    }
}
