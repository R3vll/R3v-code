//! One-key resume for a terminally failed local turn.
//!
//! Port of upstream v1.1.36 Pass 2 (P-2), adapted to R3v-code.
//! Upstream: `src/alphacode_tui/tui/app/turn_resume.rs` plus the arming
//! site in the turn-failure path. The base this patch targets
//! (`ui-rebrand-remove-alphacode` at `acfce70`) has no failed-turn resume
//! at all: there is no `failed_turn_resume` state, no arming call, and no
//! Ctrl+Y resume handling — only the older post-error *fallback-switch*
//! offer, which already owns Ctrl+Y (see `turn_resume_wiring.md`).
//!
//! This module is deliberately `App`-free: it is the state machine and
//! the decision rule, with unit tests. The thin `impl App` wiring
//! (one struct field, arm/resume methods, key routing, status line)
//! is specified in `turn_resume_wiring.md` against the fields verified
//! to exist in the base `App` (`is_processing`, `is_remote`,
//! `pending_turn`, `last_stream_error`, `status_notice`).

/// Armed resume state: the session whose failed turn may be resumed.
///
/// The failed turn's transcript — prompt, completed tool outputs, and
/// any partial response preserved by the recovery path — is already
/// persisted in the session, so resuming continues that exact state in
/// place instead of routing the user through the session picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedTurnResume {
    pub session_id: String,
}

/// Outcome of attempting a one-key resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeDecision {
    /// A turn was armed and is now resuming.
    Resume,
    /// Nothing is armed; the key falls through to its other meaning
    /// (the fallback-switch offer, when one is showing).
    NoArm,
    /// A turn is already running; the arm stays armed.
    TurnRunning,
    /// The arm belongs to a different session; it is stale and dropped.
    WrongSession,
}

/// Arm the one-key resume after a local turn fails terminally.
///
/// Remote sessions resend through the server and are not armed here.
pub fn arm_failed_turn_resume(is_remote: bool, session_id: String) -> Option<FailedTurnResume> {
    if is_remote {
        return None;
    }
    Some(FailedTurnResume { session_id })
}

/// Decide whether a Ctrl+Y press resumes the armed failed turn.
///
/// The arm is consumed either way: a stale arm (different session, or a
/// turn already running) must never fire later against the wrong state.
/// The caller clears the arm unless the decision is `TurnRunning`.
pub fn decide_resume(
    armed: Option<&FailedTurnResume>,
    current_session_id: &str,
    is_processing: bool,
) -> ResumeDecision {
    let Some(armed) = armed else {
        return ResumeDecision::NoArm;
    };
    if is_processing {
        return ResumeDecision::TurnRunning;
    }
    if armed.session_id != current_session_id {
        return ResumeDecision::WrongSession;
    }
    ResumeDecision::Resume
}

/// Short status notice set when a resume starts.
pub fn resume_status_notice() -> &'static str {
    "Resuming failed turn"
}

/// Status-line hint shown while a resume is armed, explaining what was
/// kept and what will be re-run instead of leaving the failure implicit.
///
/// `kept_tool_outputs` counts completed tool outputs already in the
/// transcript; `has_partial_reply` is whether a partial assistant reply
/// was preserved; `rerun_tool_calls` counts tool calls that were
/// announced but never executed and will run again.
// Not wired yet: shown once the interrupted-tool-output recording lands
// (see turn_recovery.rs); kept for the Ctrl+Y resume status line.
#[allow(dead_code)]
pub fn armed_resume_hint(
    kept_tool_outputs: usize,
    has_partial_reply: bool,
    rerun_tool_calls: usize,
) -> String {
    let kept = match (kept_tool_outputs, has_partial_reply) {
        (0, false) => "nothing kept".to_string(),
        (outputs, false) => format!("kept {outputs} tool output{}", plural(outputs)),
        (0, true) => "kept partial reply".to_string(),
        (outputs, true) => format!(
            "kept {outputs} tool output{} + partial reply",
            plural(outputs)
        ),
    };
    let rerun = if rerun_tool_calls == 0 {
        "nothing to re-run".to_string()
    } else {
        format!(
            "will re-run {rerun_tool_calls} tool call{}",
            plural(rerun_tool_calls)
        )
    };
    format!("Previous turn interrupted — Ctrl+Y to resume · {kept} · {rerun}")
}

// Only called by `armed_resume_hint` (above), which is itself not wired yet.
#[allow(dead_code)]
fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_sessions_are_never_armed() {
        assert_eq!(arm_failed_turn_resume(true, "s1".to_string()), None);
        assert!(arm_failed_turn_resume(false, "s1".to_string()).is_some());
    }

    #[test]
    fn resume_requires_arm_same_session_and_idle() {
        let armed = FailedTurnResume {
            session_id: "s1".to_string(),
        };
        assert_eq!(decide_resume(None, "s1", false), ResumeDecision::NoArm);
        assert_eq!(
            decide_resume(Some(&armed), "s1", true),
            ResumeDecision::TurnRunning
        );
        assert_eq!(
            decide_resume(Some(&armed), "s2", false),
            ResumeDecision::WrongSession
        );
        assert_eq!(
            decide_resume(Some(&armed), "s1", false),
            ResumeDecision::Resume
        );
    }

    #[test]
    fn armed_hint_names_kept_and_rerun() {
        let hint = armed_resume_hint(3, true, 2);
        assert!(hint.contains("Ctrl+Y to resume"));
        assert!(hint.contains("kept 3 tool outputs + partial reply"));
        assert!(hint.contains("will re-run 2 tool calls"));
        assert!(armed_resume_hint(0, false, 0).contains("nothing kept"));
    }
}
