#![cfg(target_os = "linux")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use dsh_protocol::events::SandboxMode;
use dsh_protocol::terminal::{Signal, Status, WaitReason};
use dsh_remote::terminal::{OpenTerminal, TerminalError, TerminalOptions, TerminalService};
use dsh_tools::{CancelToken, ToolRegistry};

fn shell(root: &Path) -> OpenTerminal<'_> {
    OpenTerminal {
        backend: "shell",
        name: Some("main"),
        workspace: root,
        cwd: None,
        mode: SandboxMode::DangerFullAccess,
    }
}

fn service() -> TerminalService {
    TerminalService::new(TerminalOptions {
        timeout_ms: 5000,
        idle_silence_ms: 300,
        ..TerminalOptions::default()
    })
    .unwrap()
}

#[tokio::test]
async fn terminal_keeps_tty_state_and_fences_owners() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    std::fs::create_dir(root.join("nested")).unwrap();
    let registry = ToolRegistry::new();
    let a = registry.new_scope(None).unwrap();
    let b = registry.new_scope(None).unwrap();
    let terminals = service();
    let cancel = CancelToken::new();
    terminals.attach(a);
    terminals.attach(b);
    let a_terminal = terminals.open(a, shell(root), &cancel).await.unwrap();
    let b_terminal = terminals.open(b, shell(root), &cancel).await.unwrap();
    assert_eq!(a_terminal.session.status, Status::Running);
    let a_id = a_terminal.session.session_id;
    let b_id = b_terminal.session.session_id;
    assert_ne!(a_id, b_id);
    assert_eq!(terminals.list(a).await.unwrap().len(), 1);
    assert_eq!(terminals.list(b).await.unwrap()[0].session_id, b_id);
    assert!(matches!(
        terminals.read(b, &a_id, 0, 20).await,
        Err(TerminalError::ForeignSession(_))
    ));
    assert!(matches!(
        terminals.open(a, shell(root), &cancel).await,
        Err(TerminalError::NameInUse(_))
    ));
    assert!(
        terminals
            .check_mode(a, SandboxMode::ReadOnly)
            .await
            .is_err()
    );

    let send = terminals.send(a, &a_id,
        "test -t 0 && test -t 1 && test -t 2 && printf '\\nTTY=%s\\n' yes; cd nested; export FIXTURE=retained",
        true, &cancel
    ).await.unwrap();
    assert_eq!(send.wait_reason, WaitReason::StdinRead, "{}", send.viewport);
    assert!(
        send.viewport.lines().any(|line| line == "TTY=yes"),
        "{}",
        send.viewport
    );
    let send = terminals
        .send(
            a,
            &a_id,
            "printf '\\nstate=%s:%s\\n' \"$FIXTURE\" \"$PWD\"",
            true,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(send.wait_reason, WaitReason::StdinRead, "{}", send.viewport);
    assert!(
        send.viewport
            .lines()
            .any(|line| line.ends_with("/nested") && line.starts_with("state=retained:"))
    );
    assert!(!send.viewport.contains("DSH-PROMPT-"));
    let page = terminals.read(a, &a_id, 0, 30).await.unwrap();
    assert!(page.text.contains("TTY=yes"));
    assert!(page.total_lines >= page.line_end);
    terminals.close(a, &a_id).await.unwrap();
    assert!(terminals.list(a).await.unwrap().is_empty());
    assert_eq!(terminals.list(b).await.unwrap()[0].status, Status::Running);
    terminals.dispose(a).await.unwrap();
    terminals.dispose(b).await.unwrap();
    assert!(matches!(
        terminals.list(b).await,
        Err(TerminalError::OwnerClosed)
    ));
}

#[tokio::test]
async fn foreground_terminal_input_can_be_answered_in_a_later_send() {
    let workspace = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new();
    let agent = registry.new_scope(None).unwrap();
    let terminals = service();
    let cancel = CancelToken::new();
    terminals.attach(agent);
    let terminal = terminals
        .open(agent, shell(workspace.path()), &cancel)
        .await
        .unwrap();
    let id = terminal.session.session_id;
    for (command, answer) in [
        (
            "python3 -c 'import os; print(\"INPUT_READY\", flush=True); print(os.read(0, 100).decode().strip().upper())'",
            "first answer",
        ),
        (
            "python3 -c 'import os, select; print(\"INPUT_READY\", flush=True); select.select([0], [], []); print(os.read(0, 100).decode().strip().upper())'",
            "second answer",
        ),
        (
            "true | python3 -c 'import os; os.dup2(os.open(\"/dev/tty\", os.O_RDONLY), 0); print(\"INPUT_READY\", flush=True); print(os.read(0, 100).decode().strip().upper())'",
            "third answer",
        ),
    ] {
        let asked = terminals
            .send(agent, &id, command, true, &cancel)
            .await
            .unwrap();
        assert_eq!(
            asked.wait_reason,
            WaitReason::StdinRead,
            "{}",
            asked.viewport
        );
        assert!(asked.viewport.lines().any(|line| line == "INPUT_READY"));
        let replied = terminals
            .send(agent, &id, answer, true, &cancel)
            .await
            .unwrap();
        assert_eq!(
            replied.wait_reason,
            WaitReason::StdinRead,
            "{}",
            replied.viewport
        );
        assert!(
            replied
                .viewport
                .lines()
                .any(|line| line == answer.to_uppercase())
        );
    }

    let pipe = terminals
        .send(agent, &id, "sleep 30 | cat", true, &cancel)
        .await
        .unwrap();
    assert_eq!(pipe.wait_reason, WaitReason::InferredIdle);
    assert_eq!(pipe.session_status, Status::Running);
    terminals.dispose(agent).await.unwrap();
    assert!(!process_live(terminal.session.pid));
}

#[tokio::test]
async fn tty_signals_the_verified_foreground_and_reaps_background_members() {
    let workspace = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new();
    let agent = registry.new_scope(None).unwrap();
    let terminals = Arc::new(service());
    let cancel = CancelToken::new();
    terminals.attach(agent);
    let terminal = terminals
        .open(agent, shell(workspace.path()), &cancel)
        .await
        .unwrap();
    let id = terminal.session.session_id;
    assert!(matches!(
        terminals.signal(agent, &id, Signal::Sigkill).await,
        Err(TerminalError::ShellKill)
    ));
    let command = tokio::spawn({
        let terminals = terminals.clone();
        let id = id.clone();
        async move {
            terminals
                .send(
                    agent,
                    &id,
                    "python3 -c 'print(\"FOREGROUND_READY\", flush=True); input()'",
                    true,
                    &CancelToken::new(),
                )
                .await
                .unwrap()
        }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let page = terminals.read(agent, &id, 0, 25).await.unwrap();
            if page.text.lines().any(|line| line == "FOREGROUND_READY") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("foreground child reached its input wait");
    let signal = terminals.signal(agent, &id, Signal::Sigint).await.unwrap();
    assert!(signal.delivered);
    assert_ne!(signal.target_pgid as u32, terminal.session.pid);
    let _ = command.await.unwrap();
    let started = terminals
        .send(
            agent,
            &id,
            "sleep 45 & printf '\\nworker=%s\\n' \"$!\"",
            true,
            &cancel,
        )
        .await
        .unwrap();
    let worker: u32 = started
        .viewport
        .lines()
        .find_map(|line| line.strip_prefix("worker=")?.parse().ok())
        .expect("PTY reported its background process");
    assert!(process_live(worker));
    terminals.dispose(agent).await.unwrap();
    assert!(!process_live(terminal.session.pid));
    assert!(!process_live(worker));
}

#[tokio::test]
async fn terminal_open_checks_the_workspace_before_starting_any_process() {
    let scratch = tempfile::tempdir().unwrap();
    let workspace = scratch.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::os::unix::fs::symlink(scratch.path(), workspace.join("escape")).unwrap();
    let registry = ToolRegistry::new();
    let agent = registry.new_scope(None).unwrap();
    let terminals = service();
    let cancel = CancelToken::new();
    terminals.attach(agent);
    for path in ["..", "escape"] {
        let error = terminals
            .open(
                agent,
                OpenTerminal {
                    cwd: Some(Path::new(path)),
                    ..shell(&workspace)
                },
                &cancel,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.code(), "FS_OUTSIDE_ROOT");
    }
    cancel.cancel();
    assert!(matches!(
        terminals.open(agent, shell(&workspace), &cancel).await,
        Err(TerminalError::Cancelled)
    ));
    assert!(terminals.list(agent).await.unwrap().is_empty());
}

fn process_live(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, fields)| !fields.starts_with("Z ") && !fields.starts_with("X "))
    })
}

#[tokio::test]
async fn restricted_terminal_refuses_to_launch_when_the_runner_is_unavailable() {
    if Path::new("/usr/bin/bwrap").exists() {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    let registry = ToolRegistry::new();
    let agent = registry.new_scope(None).unwrap();
    let terminals = service();
    terminals.attach(agent);
    for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite] {
        let result = terminals
            .open(
                agent,
                OpenTerminal {
                    mode,
                    ..shell(workspace.path())
                },
                &CancelToken::new(),
            )
            .await;
        assert_eq!(result.unwrap_err().code(), "SANDBOX_UNAVAILABLE");
        assert!(terminals.list(agent).await.unwrap().is_empty());
    }
}
