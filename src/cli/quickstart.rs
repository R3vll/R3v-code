//! `r3v_code quickstart` — the headless first-run guide (upstream v1.1.36 P-3).
//!
//! The TUI has its own first-run flow; this is the text fallback for
//! headless installs and SSH sessions: the same content, printed plainly,
//! ending at the guided example prompt whose reply confirms the
//! connection end to end. Running it marks the quickstart completed so
//! the first-launch TUI pointer does not repeat it.
//!
//! Wiring (see `quickstart_wiring.md`): register `quickstart` as a CLI
//! subcommand in `src/cli/dispatch.rs` (mirroring upstream) calling
//! this function.

use anyhow::Result;

pub fn run_quickstart() -> Result<()> {
    println!(
        "{}",
        crate::r3v_code_setup_hints::quickstart::render_quickstart()
    );
    crate::r3v_code_setup_hints::mark_quickstart_completed();
    Ok(())
}
