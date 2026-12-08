//! Recovery helpers for a partial or interrupted turn.
//!
//! Port of upstream v1.1.36 (`src/alphacode_tui/tui/app/turn_recovery.rs`),
//! adapted to R3v-code. Upstream's file is an `impl App` block whose
//! helpers call App methods the base (`ui-rebrand-remove-alphacode` at
//! `acfce70`) does not have (`add_provider_message`,
//! `commit_pending_streaming_assistant_message`,
//! `clear_streaming_render_state`, `bump_display_messages_version`,
//! `set_status_notice`, `session.save()`, `session.add_message()` —
//! all zero hits in the base `app.rs`). What is ported here is the
//! behaviour that does not depend on those methods: the texts, the
//! kept/re-run accounting, and the pure planning of which tool results
//! to record for an interrupted batch. The App-side calls are specified
//! in `turn_resume_wiring.md`; the one seam that needs locating at
//! apply time is how the base appends a message to the session (the
//! base flags a save with `session_save_pending` instead of calling
//! `session.save()`).

// The helpers in this module are the Ctrl+Y turn-recovery pieces whose
// call sites (recording interrupted-tool-output results) are not wired
// yet; they are kept for that wiring instead of deleting the feature.
// `dead_code` is allowed at module level until then.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

/// Text recorded for a tool call that was interrupted mid-execution.
/// Its outcome may be partial; the model is told to inspect state
/// before retrying.
pub const INTERRUPTED_TOOL_OUTPUT: &str =
    "Tool execution interrupted. Its outcome may be partial; inspect state before retrying.";

/// Text recorded for a tool call that never started.
pub const NOT_RUN_TOOL_OUTPUT: &str = "Tool not run: the turn was interrupted before execution.";

/// The continuation reminder appended when the transcript ends with a
/// (partial) assistant message. Appending it — and only it — is what
/// makes the manual Ctrl+Y resume and the automatic partial resume mark
/// the continuation identically.
pub const INTERRUPTED_CONTINUATION_REMINDER: &str = "<system-reminder>The previous response was interrupted. Continue from the partial response without repeating completed work.</system-reminder>";

/// A tool result to record for one call of an interrupted batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedToolResult {
    pub tool_use_id: String,
    pub content: String,
    pub is_error: bool,
}

/// Plan the tool results to record when a tool batch is interrupted.
///
/// `calls` are the batch's tool-use ids in order; `completed` maps ids
/// that already finished to their `(output, is_error)`. Calls with no
/// recorded result and no completed output get the interrupted / not-run
/// text: the first such call is the one that was running, the rest never
/// started. Calls whose result is already in the transcript (`result_ids`)
/// are skipped — they must not be recorded twice.
pub fn plan_interrupted_tool_results(
    calls: &[String],
    completed: &HashMap<String, (String, bool)>,
    result_ids: &HashSet<&str>,
) -> Vec<InterruptedToolResult> {
    let pending: Vec<&String> = calls
        .iter()
        .filter(|call| !result_ids.contains(call.as_str()))
        .collect();
    pending
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let (content, is_error) = completed.get(tool.as_str()).cloned().unwrap_or_else(|| {
                (
                    if index == 0 {
                        INTERRUPTED_TOOL_OUTPUT.to_string()
                    } else {
                        NOT_RUN_TOOL_OUTPUT.to_string()
                    },
                    true,
                )
            });
            InterruptedToolResult {
                tool_use_id: (*tool).clone(),
                content,
                is_error,
            }
        })
        .collect()
}

/// What an interrupted turn kept, for the status line (upstream 1.1.36:
/// "the status line explains what was kept and what will be re-run").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InterruptedTurnSummary {
    /// Completed tool outputs already in the transcript.
    pub kept_tool_outputs: usize,
    /// Whether a partial assistant reply was preserved.
    pub has_partial_reply: bool,
    /// Tool calls announced but never executed; they will run again.
    pub rerun_tool_calls: usize,
}

impl InterruptedTurnSummary {
    /// "kept … · will re-run …" fragment for the status line.
    pub fn kept_and_rerun(&self) -> String {
        let kept = match (self.kept_tool_outputs, self.has_partial_reply) {
            (0, false) => "nothing kept".to_string(),
            (outputs, false) => format!("kept {outputs} tool output{}", plural(outputs)),
            (0, true) => "kept partial reply".to_string(),
            (outputs, true) => format!(
                "kept {outputs} tool output{} + partial reply",
                plural(outputs)
            ),
        };
        let rerun = if self.rerun_tool_calls == 0 {
            "nothing to re-run".to_string()
        } else {
            format!(
                "will re-run {} tool call{}",
                self.rerun_tool_calls,
                plural(self.rerun_tool_calls)
            )
        };
        format!("{kept} · {rerun}")
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Status line shown while an in-turn busy retry waits: the attempt, the
/// expected wait, and how long the turn has been running, so a long wait
/// never reads as a hang. `elapsed_secs` is read from the App's
/// `processing_started` at the call site (that field exists in the base).
pub fn provider_busy_retry_status(
    attempt: u32,
    budget: u32,
    wait_secs: u64,
    elapsed_secs: u64,
) -> String {
    format!(
        "provider busy - retry {attempt}/{budget} in {wait_secs}s (turn elapsed {elapsed_secs}s)"
    )
}

/// Status text for the automatic partial-response resume wait state
/// (the `WaitingForNetwork` listener string upstream sets in
/// `prepare_partial_response_resume`).
pub fn partial_resume_status(attempt: u32, delay_secs: u64) -> String {
    format!(
        "resuming partial response - attempt {attempt}, expected wait {delay_secs}s; session saved; Esc to stop"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_batch_marks_first_call_running_rest_not_run() {
        let calls = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let completed = HashMap::new();
        let mut result_ids = HashSet::new();
        result_ids.insert("a");
        let planned = plan_interrupted_tool_results(&calls, &completed, &result_ids);
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].tool_use_id, "b");
        assert_eq!(planned[0].content, INTERRUPTED_TOOL_OUTPUT);
        assert!(planned[0].is_error);
        assert_eq!(planned[1].tool_use_id, "c");
        assert_eq!(planned[1].content, NOT_RUN_TOOL_OUTPUT);
    }

    #[test]
    fn completed_output_is_kept_verbatim() {
        let calls = vec!["a".to_string()];
        let mut completed = HashMap::new();
        completed.insert("a".to_string(), ("done".to_string(), false));
        let planned = plan_interrupted_tool_results(&calls, &completed, &HashSet::new());
        assert_eq!(planned[0].content, "done");
        assert!(!planned[0].is_error);
    }

    #[test]
    fn summary_text_covers_kept_and_rerun() {
        let summary = InterruptedTurnSummary {
            kept_tool_outputs: 2,
            has_partial_reply: true,
            rerun_tool_calls: 1,
        };
        assert_eq!(
            summary.kept_and_rerun(),
            "kept 2 tool outputs + partial reply · will re-run 1 tool call"
        );
        assert_eq!(
            provider_busy_retry_status(2, 5, 30, 95),
            "provider busy - retry 2/5 in 30s (turn elapsed 95s)"
        );
    }
}
