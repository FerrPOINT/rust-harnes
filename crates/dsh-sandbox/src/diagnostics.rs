//! Classify observed sandbox runner failures and file-effect denials (port of
//! `packages/sandbox/sandbox/src/diagnostics.ts`).
//!
//! The spawn-failure classifier takes `std::io::Error` instead of a Node error
//! object: Rust does not carry Node's `syscall`/`path` fields, so the portable
//! core is the error kind (`NotFound`/`PermissionDenied`, the spawn-time
//! ENOENT/EACCES pair) plus the independently ruled-out caller workdir.

use std::path::Path;

use crate::policy::{RunnerFailureMatch, RunnerFailureRule};

/// Whether the caller-owned spawn cwd can be entered. Checked at
/// classification time, not atomically with spawn; concurrent path
/// replacement may change attribution but cannot permit an unconfined
/// execution.
fn is_usable_workdir(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Attribute a spawn failure to the runner executable once cwd ambiguity is
/// eliminated (port of `isRunnerSpawnFailure`). With a usable cwd, an
/// ENOENT/EACCES-class spawn error describes resolution or execute permission
/// for the runner argv[0] or its interpreter.
pub fn is_runner_spawn_failure(
    error: &std::io::Error,
    runner_program: Option<&str>,
    workdir: &Path,
) -> bool {
    if runner_program.is_none() || !is_usable_workdir(workdir) {
        return false;
    }
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    )
}

/// Split stderr into lines like Node's `split(/\r?\n/)`.
fn stderr_lines(stderr: &str) -> impl Iterator<Item = &str> {
    stderr
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// Classify one settled process against the selected backend's structured
/// runner-failure rules (TS `classifyRunnerFailure`). Each rule requires a
/// nonzero exit, its optional exit-code gate, and a fatal signature on one
/// stderr line after exact informational lines are excluded.
pub fn classify_runner_failure(
    exit_code: Option<i32>,
    stderr: &str,
    rules: &[RunnerFailureRule],
) -> Option<RunnerFailureMatch> {
    let exit_code = exit_code?;
    if exit_code == 0 {
        return None;
    }
    for rule in rules {
        if let Some(allowed) = &rule.allowed_exit_codes
            && !allowed.contains(&exit_code)
        {
            continue;
        }
        let informational: Vec<String> = rule
            .informational_lines
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|line| line.to_lowercase())
            .collect();
        // An empty or whitespace-only substring is not meaningful runner
        // evidence. Ignore it while keeping any valid signatures beside it
        // active.
        let fatal: Vec<String> = rule
            .fatal_signatures
            .iter()
            .filter(|signature| !signature.trim().is_empty())
            .map(|signature| signature.to_lowercase())
            .collect();
        for line in stderr_lines(stderr) {
            let lowered = line.to_lowercase();
            if informational.contains(&lowered) {
                continue;
            }
            if fatal.iter().any(|signature| lowered.contains(signature)) {
                return Some(RunnerFailureMatch {
                    detail: line.to_string(),
                });
            }
        }
    }
    None
}

/// Match a non-zero exit against case-insensitive stderr signatures (TS
/// `matchesSignature`).
pub fn matches_signature(exit_code: Option<i32>, stderr: &str, signatures: &[String]) -> bool {
    let exit_code = match exit_code {
        Some(code) => code,
        None => return false,
    };
    if exit_code == 0 {
        return false;
    }
    let lowered = stderr.to_lowercase();
    signatures
        .iter()
        .any(|signature| lowered.contains(&signature.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTICE: &str = "landlock-run: partial enforcement (older Landlock ABI)";

    fn landlock_rules() -> Vec<RunnerFailureRule> {
        vec![RunnerFailureRule {
            allowed_exit_codes: Some(vec![125]),
            fatal_signatures: vec!["landlock-run: ".to_string()],
            informational_lines: Some(vec![NOTICE.to_string()]),
        }]
    }

    #[test]
    fn empty_and_whitespace_fatal_signatures_are_ignored() {
        let rule = vec![RunnerFailureRule {
            allowed_exit_codes: Some(vec![125]),
            fatal_signatures: vec!["".into(), " ".into(), "\t".into()],
            informational_lines: None,
        }];
        assert_eq!(classify_runner_failure(Some(125), "", &rule), None);
        assert_eq!(classify_runner_failure(Some(125), NOTICE, &rule), None);
    }

    #[test]
    fn valid_signatures_stay_active_beside_an_ignored_empty_entry() {
        let fatal = "landlock-run: ruleset creation failed";
        let rules = vec![RunnerFailureRule {
            allowed_exit_codes: Some(vec![125]),
            fatal_signatures: vec!["".into(), " ".into(), "landlock-run: ".into()],
            informational_lines: Some(vec![NOTICE.to_string()]),
        }];
        let matched = classify_runner_failure(
            Some(125),
            &format!("{NOTICE}\nchild diagnostic\n{fatal}"),
            &rules,
        );
        assert_eq!(
            matched,
            Some(RunnerFailureMatch {
                detail: fatal.to_string()
            })
        );
    }

    #[test]
    fn landlock_requires_exit_125_plus_a_non_notice_fatal_line() {
        let rules = landlock_rules();
        assert_eq!(classify_runner_failure(Some(1), NOTICE, &rules), None);
        assert_eq!(classify_runner_failure(Some(2), NOTICE, &rules), None);
        assert_eq!(classify_runner_failure(Some(125), NOTICE, &rules), None);
        assert_eq!(
            classify_runner_failure(Some(125), &NOTICE.to_uppercase(), &rules),
            None
        );
        assert_eq!(
            classify_runner_failure(Some(125), &format!("{NOTICE}: extra detail"), &rules),
            Some(RunnerFailureMatch {
                detail: format!("{NOTICE}: extra detail")
            })
        );
        let fatal = "landlock-run: exec failed: No such file or directory";
        assert_eq!(
            classify_runner_failure(Some(125), &format!("{NOTICE}\n{fatal}"), &rules),
            Some(RunnerFailureMatch {
                detail: fatal.to_string()
            })
        );
    }

    #[test]
    fn known_and_future_landlock_fatals_stay_fail_closed() {
        let rules = landlock_rules();
        for fatal in [
            "landlock-run: usage error: missing `-- <argv>...` command",
            "landlock-run: landlock is not enforced by this kernel (ABI unsupported or disabled)",
            "landlock-run: cannot open rule path: /gone: No such file or directory",
            "landlock-run: landlock ruleset error: Invalid argument",
            "landlock-run: exec failed: Permission denied",
            "landlock-run: out of memory",
            "landlock-run: future fatal diagnostic",
        ] {
            assert_eq!(
                classify_runner_failure(Some(125), fatal, &rules),
                Some(RunnerFailureMatch {
                    detail: fatal.to_string()
                })
            );
        }
    }

    #[test]
    fn clean_or_signal_exits_never_classify() {
        let rules = vec![RunnerFailureRule {
            allowed_exit_codes: None,
            fatal_signatures: vec!["runner failed".to_string()],
            informational_lines: None,
        }];
        assert_eq!(
            classify_runner_failure(Some(0), "runner failed", &rules),
            None
        );
        assert_eq!(classify_runner_failure(None, "runner failed", &rules), None);
        assert_eq!(
            classify_runner_failure(Some(1), "ordinary text", &rules),
            None
        );
        assert_eq!(
            classify_runner_failure(Some(1), "RUNNER FAILED: detail", &rules),
            Some(RunnerFailureMatch {
                detail: "RUNNER FAILED: detail".to_string()
            })
        );
    }

    #[test]
    fn matches_signature_only_on_failed_exits() {
        let signatures = vec!["permission denied".to_string()];
        assert!(!matches_signature(None, "Permission denied", &signatures));
        assert!(!matches_signature(
            Some(0),
            "Permission denied",
            &signatures
        ));
        assert!(matches_signature(Some(1), "PERMISSION DENIED", &signatures));
        assert!(!matches_signature(Some(1), "ordinary output", &signatures));
    }

    #[test]
    fn spawn_failure_requires_the_executable_error_class_and_a_usable_workdir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_workdir = dir.path().join("missing");
        let file_workdir = dir.path().join("file");
        std::fs::write(&file_workdir, "").expect("write");
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let other = std::io::Error::from(std::io::ErrorKind::InvalidInput);

        assert!(is_runner_spawn_failure(
            &not_found,
            Some("bwrap"),
            dir.path()
        ));
        assert!(is_runner_spawn_failure(&denied, Some("bwrap"), dir.path()));
        assert!(!is_runner_spawn_failure(&other, Some("bwrap"), dir.path()));
        assert!(!is_runner_spawn_failure(
            &not_found,
            Some("bwrap"),
            &missing_workdir
        ));
        assert!(!is_runner_spawn_failure(
            &not_found,
            Some("bwrap"),
            &file_workdir
        ));
        assert!(!is_runner_spawn_failure(&not_found, None, dir.path()));
    }
}
