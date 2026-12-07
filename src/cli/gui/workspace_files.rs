//! Windows workspace folder picker (upstream v1.1.31).
//!
//! The GUI opens the native shell folder dialog (STA COM) to choose a
//! workspace root. Ported from upstream
//! `src/cli/gui/workspace_files.rs` (`pick_folder` /
//! `pick_folder_windows`); the base (`ui-rebrand-remove-alphacode` at
//! `acfce70`) has no `workspace_files.rs` at all, so this file is the
//! whole new module — only the picker, not the rest of upstream's
//! workspace-files helpers (git branch, shell exec, path validation),
//! which the base already covers elsewhere or does not need for this
//! feature. Adaptations: dialog title and picker thread name use
//! R3v-code; behaviour is unchanged.
//!
//! Wiring (see `workspace_files_wiring.md`):
//! - declare `mod workspace_files;` in `src/cli/gui.rs` (or the GUI
//!   module root) and route the bridge `pick_folder` action to
//!   `workspace_files::pick_folder()`;
//! - add the `windows` crate to `Cargo.toml` (the base has no `windows`
//!   dependency; upstream v1.1.38 pins `0.62.2` with features
//!   `Win32_Foundation`, `Win32_System_Com`, `Win32_UI_Shell`).

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::sync::oneshot;

pub(super) async fn pick_folder() -> Value {
    #[cfg(windows)]
    {
        // The modal COM dialog needs its own STA thread. Using a dedicated
        // thread also lets the bridge shut down if the picker is still open.
        let (tx, rx) = oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("r3v-code-folder-picker".into())
            .spawn(move || {
                let _ = tx.send(pick_folder_windows());
            });
        let result = match worker {
            Ok(_) => rx
                .await
                .context("Folder picker closed unexpectedly")
                .and_then(|result| result),
            Err(error) => Err(error).context("Could not open the folder picker"),
        };
        match result {
            Ok(Some(path)) => {
                json!({"ok": true, "action": "pick_folder", "path": path, "cancelled": false})
            }
            Ok(None) => json!({"ok": true, "action": "pick_folder", "cancelled": true}),
            Err(error) => {
                json!({"ok": false, "action": "pick_folder", "error": format!("{error:#}")})
            }
        }
    }
    #[cfg(not(windows))]
    {
        json!({"ok": false, "action": "pick_folder", "error": "Folder picker is only supported on Windows"})
    }
}

#[cfg(windows)]
pub(super) fn pick_folder_windows() -> Result<Option<String>> {
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
    };
    use windows::core::{HRESULT, w};

    struct ComApartment;
    impl Drop for ComApartment {
        fn drop(&mut self) {
            // This guard is created and dropped on the picker thread.
            unsafe { CoUninitialize() };
        }
    }

    // The dialog and its returned COM object are confined to this STA. The
    // shell allocates the displayed path, which we copy before freeing it.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = ComApartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        dialog.SetTitle(w!("Select R3v-code Workspace Folder"))?;
        match dialog.Show(None) {
            Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => {
                return Ok(None);
            }
            result => result?,
        }
        let item = dialog.GetResult()?;
        let raw = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(Some(path?))
    }
}
