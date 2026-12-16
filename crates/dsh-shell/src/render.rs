//! Model-facing result rendering for the bash tool.
//!
//! Port of `packages/shell/tool-bash/src/render.ts` (`renderResult`,
//! `streamText`): stdout, then a marked stderr section, then the
//! timeout/signal/exit markers. Non-zero exits are reported, not errored —
//! the model decides how to react; only infrastructure failures surface as
//! `isError` results. A file denial includes the enforcing mode and the
//! escalation hint when the session can request approval.

use crate::shell::ShellRunResult;
use dsh_sandbox::{escalation_hint_marker, sandbox_denial_marker};

/// One collected stream of a finished run (the TS `CollectedOutput`): the
/// retained tail, whether bytes were dropped, and the full-stream spill file
/// when truncation occurred and storage was available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedOutput {
    /// The retained stream text (the tail when truncated).
    pub text: String,
    /// True when the in-memory cap dropped the stream's head.
    pub truncated: bool,
    /// Full-stream spill file locator, when spilled and intact.
    pub spill_path: Option<String>,
}

/// Append the truncation notice (with the full-output spill path) to a
/// stream's text (the TS `streamText`).
fn stream_text(output: &CollectedOutput) -> String {
    if !output.truncated {
        return output.text.clone();
    }
    let notice = format!(
        "[output truncated; full output: {}]",
        output.spill_path.as_deref().unwrap_or("(unavailable)")
    );
    if output.text.is_empty() {
        notice
    } else {
        format!("{}\n{notice}", output.text)
    }
}

/// Shape one finished run into the text the model sees (the TS
/// `renderResult`, without the sandbox and stopped markers): the output body
/// (or `(no output)`), then the timeout and exit markers, each on its own
/// line.
pub fn render_result(result: &ShellRunResult, allow_escalation: bool) -> String {
    let out = stream_text(&result.stdout);
    let err = stream_text(&result.stderr);

    let mut body = out;
    if !err.is_empty() {
        // Single newline between sections (stdout usually ends with one).
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str("[stderr]\n");
        body.push_str(&err);
    }
    if body.is_empty() {
        body = "(no output)".to_string();
    }

    let mut markers: Vec<String> = Vec::new();
    if let Some(mode) = result.sandbox_denial {
        markers.push(sandbox_denial_marker(mode));
        if allow_escalation {
            markers.push(escalation_hint_marker("command"));
        }
    }
    // Keep the exit marker last (the TS presentation parse anchors there).
    // A command may trap termination and exit 0 after the timeout; still
    // report the interruption.
    if result.timed_out {
        markers.push(format!("[timed out after {}ms]", result.timeout_ms));
    }
    if let Some(signal) = &result.signal {
        markers.push(format!("[killed by signal: {signal}]"));
    } else if result.exit_code != Some(0) {
        match result.exit_code {
            Some(code) => markers.push(format!("[exit code: {code}]")),
            None => markers.push("[exit code: null]".to_string()),
        }
    }
    if markers.is_empty() {
        return body;
    }
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body + &markers.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(stdout: &str, stderr: &str, exit_code: Option<i32>, timed_out: bool) -> ShellRunResult {
        ShellRunResult {
            sandbox_denial: None,
            cwd: "/work".to_string(),
            exit_code,
            signal: None,
            timed_out,
            aborted: false,
            timeout_ms: 120_000,
            stdout: CollectedOutput {
                text: stdout.to_string(),
                truncated: false,
                spill_path: None,
            },
            stderr: CollectedOutput {
                text: stderr.to_string(),
                truncated: false,
                spill_path: None,
            },
        }
    }

    #[test]
    fn clean_success_is_the_output_verbatim() {
        assert_eq!(
            render_result(&run("TERMINAL_OK\n", "", Some(0), false), false),
            "TERMINAL_OK\n"
        );
    }

    #[test]
    fn stderr_gets_a_marked_section() {
        assert_eq!(
            render_result(&run("out\n", "err\n", Some(0), false), false),
            "out\n[stderr]\nerr\n"
        );
    }

    #[test]
    fn nonzero_exit_is_reported_not_errored() {
        assert_eq!(
            render_result(&run("", "", Some(3), false), false),
            "(no output)\n[exit code: 3]"
        );
    }

    #[test]
    fn timeout_marks_the_interruption() {
        assert_eq!(
            render_result(&run("", "", None, true), false),
            "(no output)\n[timed out after 120000ms]\n[exit code: null]"
        );
    }

    #[test]
    fn truncated_stream_carries_the_spill_notice() {
        let mut result = run("tail-bytes", "", Some(0), false);
        result.stdout.truncated = true;
        result.stdout.spill_path = Some("/spill/abc-bash-stdout.txt".to_string());
        assert_eq!(
            render_result(&result, false),
            "tail-bytes\n[output truncated; full output: /spill/abc-bash-stdout.txt]"
        );
    }

    #[test]
    fn truncated_stream_without_spill_reports_unavailable() {
        let mut result = run("", "", Some(0), false);
        result.stdout.truncated = true;
        assert_eq!(
            render_result(&result, false),
            "[output truncated; full output: (unavailable)]"
        );
    }

    #[test]
    fn signal_marker_replaces_the_exit_marker() {
        let mut result = run("", "", None, false);
        result.signal = Some("SIGKILL".to_string());
        assert_eq!(
            render_result(&result, false),
            "(no output)\n[killed by signal: SIGKILL]"
        );
    }

    #[test]
    fn offers_a_retry_only_when_the_session_can_ask() {
        let mut result = run("", "Read-only file system", Some(1), false);
        result.sandbox_denial = Some(dsh_protocol::events::SandboxMode::ReadOnly);
        let denied = render_result(&result, false);
        assert!(denied.contains("[sandbox: file access denied under read-only mode]"));
        assert!(!denied.contains("escalation available"));
        let ask = render_result(&result, true);
        assert!(ask.contains("[sandbox: escalation available"));
        assert!(ask.ends_with("[exit code: 1]"));
    }
}
