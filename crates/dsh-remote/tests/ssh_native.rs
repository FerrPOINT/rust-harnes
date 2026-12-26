//! Native helper lifecycle and isolated OpenSSH acceptance.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::Read;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use dsh_protocol::ssh::{Frame, Hello, HelloRequest, Request, Target, VERSION};
use dsh_remote::ssh::{HelperConnection, SshConfig, SshError};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_dsh-ssh-helper");

async fn send(stream: &mut tokio::process::ChildStdin, message: Frame) {
    let payload = serde_json::to_vec(&message).unwrap();
    stream
        .write_u32(payload.len().try_into().unwrap())
        .await
        .unwrap();
    stream.write_all(&payload).await.unwrap();
    stream.flush().await.unwrap();
}

async fn read(stream: &mut tokio::process::ChildStdout) -> Frame {
    let mut payload = vec![0; stream.read_u32().await.unwrap() as usize];
    stream.read_exact(&mut payload).await.unwrap();
    serde_json::from_slice(&payload).unwrap()
}

fn digest(path: &str) -> String {
    let mut file = std::fs::File::open(path).unwrap();
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    format!("{:x}", hash.finalize())
}

#[tokio::test]
async fn native_helper_exits_when_a_client_holds_the_pipe_without_heartbeats() {
    let remote = tempfile::tempdir().unwrap();
    let mut child = Command::new(BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut tx = child.stdin.take().unwrap();
    let mut rx = child.stdout.take().unwrap();
    let id = Uuid::new_v4();
    send(
        &mut tx,
        Frame::Request {
            id,
            request: Request::Hello(HelloRequest {
                protocol: VERSION,
                workspace: remote.path().to_str().unwrap().into(),
                lease_ms: 3000,
                process_mode: None,
            }),
        },
    )
    .await;
    let reply = tokio::time::timeout(Duration::from_secs(8), read(&mut rx))
        .await
        .unwrap();
    let Frame::Result {
        id: reply_id,
        value,
    } = reply
    else {
        panic!("expected hello: {reply:?}");
    };
    let hello: Hello = serde_json::from_value(value).unwrap();
    assert_eq!(hello.protocol, VERSION);
    assert_eq!(reply_id, id);
    assert_eq!(hello.hash, digest(BIN));
    assert!(
        tokio::time::timeout(Duration::from_secs(8), child.wait())
            .await
            .expect("helper exits with stdin still open")
            .unwrap()
            .success()
    );
    drop(tx);
}

#[tokio::test]
#[ignore = "requires an isolated real sshd and deployment-owned test config"]
async fn native_helper_reads_the_remote_workspace_over_strict_openssh() {
    let fixture = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
    let helper = std::env::var("DSH_SSH_TEST_HELPER").unwrap();
    let config = SshConfig {
        host: "fixture".into(),
        open_ssh_config: Some(PathBuf::from(&fixture).join("ssh_config")),
        helper_hash: digest(&helper),
        helper,
        workspace: format!("{fixture}/workspace"),
        request_timeout_ms: 7000,
        lease_ms: 3000,
        process_mode: None,
        max_frame_bytes: 4096,
        max_pending: 4,
    };
    let wrong_key = SshConfig {
        host: "fixture-wrong-key".into(),
        ..config.clone()
    };
    assert!(matches!(
        HelperConnection::connect(&wrong_key).await,
        Err(SshError::Disconnected)
    ));
    let wrong_digest = SshConfig {
        helper_hash: "0".repeat(64),
        ..config.clone()
    };
    assert!(matches!(
        HelperConnection::connect(&wrong_digest).await,
        Err(SshError::Digest)
    ));

    let connection = HelperConnection::connect(&config).await.unwrap();
    assert_eq!(connection.workspace(), config.workspace);
    let (a, b) = tokio::join!(
        connection.resolve("link/../marker.txt", None),
        connection.resolve("marker.txt", None),
    );
    assert_eq!(
        a.as_ref().unwrap().target_key,
        format!("{fixture}/workspace/branch/marker.txt")
    );
    assert_eq!(
        connection.read_text(a.unwrap()).await.unwrap(),
        "physical remote path\n"
    );
    assert_eq!(
        connection.read_text(b.unwrap()).await.unwrap(),
        "lexical marker\n"
    );

    assert!(connection.resolve("escape", None).await.is_err());
    let path = format!("{fixture}/outside.txt");
    assert!(matches!(
        connection.read_text(Target { target_key: path, display_path: "outside".into() }).await,
        Err(SshError::Remote(error)) if error.code.as_deref() == Some("FS_OUTSIDE_ROOT")
    ));
    tokio::time::sleep(Duration::from_millis(3300)).await;
    let target = connection.resolve("marker.txt", None).await.unwrap();
    assert_eq!(
        connection.read_text(target).await.unwrap(),
        "lexical marker\n"
    );
    connection.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated real sshd and deployment-owned test config"]
async fn native_helper_image_frame_refusal_leaves_the_connection_usable() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let fixture = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
    let helper = std::env::var("DSH_SSH_TEST_HELPER").unwrap();
    let workspace = format!("{fixture}/workspace");
    let config = SshConfig {
        host: "fixture".into(),
        open_ssh_config: Some(PathBuf::from(&fixture).join("ssh_config")),
        helper_hash: digest(&helper),
        helper,
        workspace: workspace.clone(),
        request_timeout_ms: 7000,
        lease_ms: 3000,
        process_mode: None,
        max_frame_bytes: 320,
        max_pending: 4,
    };
    let pixel = PathBuf::from(&workspace).join("ssh-frame.png");
    let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC").unwrap();
    std::fs::write(&pixel, png).unwrap();
    let connection = HelperConnection::connect(&config).await.unwrap();
    let error = connection
        .read_image("ssh-frame.png", &workspace, None)
        .await;
    assert!(
        matches!(&error, Err(SshError::Remote(error)) if error.code.as_deref() == Some("SSH_IMAGE_FRAME_LIMIT")),
        "{error:?}"
    );
    let target = connection.resolve("marker.txt", None).await.unwrap();
    assert_eq!(
        connection.read_text(target).await.unwrap(),
        "lexical marker\n"
    );
    connection.close().await.unwrap();
    std::fs::remove_file(pixel).unwrap();
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use dsh_protocol::{
        events::SandboxMode,
        ssh::{
            PROCESS_CHUNK_BYTES, ProcessInput, ProcessRequest, ProcessStream, ProcessWriteStream,
            TerminalOpen, TerminalRead, TerminalResize, TerminalSend, TerminalSendFrame,
            TerminalSignal,
        },
        terminal::{SendResult, Signal, Status, WaitReason},
    };

    fn spec(connection: &HelperConnection, script: &str) -> ProcessRequest {
        ProcessRequest {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: connection.workspace().into(),
            stdin: ProcessInput::Null,
            stdout_max_bytes: 32,
            stderr_max_bytes: 32,
            stdout_stream: false,
            stderr_stream: false,
            control_stream: false,
            timeout_ms: None,
        }
    }

    async fn start_sleep(connection: &HelperConnection, file: &str) -> (Uuid, u32, u32) {
        let request = spec(
            connection,
            &format!("sleep 90 & printf '%s' \"$!\" > '{file}'; wait"),
        );
        let id = connection.prepare_process(request).await.unwrap();
        let process = connection.start_process(id).await.unwrap();
        let child = pid_file(connection.workspace(), file).await;
        (id, process.pid, child)
    }

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|text| {
                text.rsplit_once(") ")
                    .map(|(_, fields)| !fields.starts_with("Z ") && !fields.starts_with("X "))
            })
            .unwrap_or(false)
    }

    fn code<T: std::fmt::Debug>(result: Result<T, SshError>, expected: &str) {
        assert!(
            matches!(&result, Err(SshError::Remote(error)) if error.code.as_deref() == Some(expected)),
            "{result:?}"
        );
    }

    fn linux_fixture(fixture: &str) -> SshConfig {
        let helper = std::env::var("DSH_SSH_TEST_HELPER").unwrap();
        SshConfig {
            host: "fixture".into(),
            open_ssh_config: Some(PathBuf::from(fixture).join("ssh_config")),
            helper_hash: digest(&helper),
            helper,
            workspace: format!("{fixture}/workspace"),
            request_timeout_ms: 7000,
            lease_ms: 3000,
            max_frame_bytes: 65536,
            max_pending: 4,
            process_mode: Some(SandboxMode::DangerFullAccess),
        }
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd and deployment-owned test config"]
    async fn native_helper_controls_owned_processes_over_openssh() {
        let fixture = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
        let config = linux_fixture(&fixture);
        let workspace = std::path::Path::new(&config.workspace);
        let filesystem = HelperConnection::connect(&SshConfig {
            process_mode: None,
            ..config.clone()
        })
        .await
        .unwrap();
        code(
            filesystem
                .prepare_process(spec(&filesystem, "exit 0"))
                .await,
            "SSH_PROCESSES_UNAVAILABLE",
        );
        filesystem.close().await.unwrap();

        let connection = HelperConnection::connect(&config).await.unwrap();
        let mut outside = spec(&connection, "exit 0");
        outside.cwd = fixture.clone();
        code(connection.prepare_process(outside).await, "FS_OUTSIDE_ROOT");

        let mut request = spec(
            &connection,
            "printf x >> ran; cat; printf 'abcdef' >&2; exit 7",
        );
        request.cwd = format!("{}/link/..", config.workspace);
        request.stdin = ProcessInput::Bytes {
            base64: STANDARD.encode([0, 0xff, 1, 2, 3]),
        };
        request.stdout_max_bytes = 3;
        request.stderr_max_bytes = 4;
        let id = connection.prepare_process(request).await.unwrap();
        let ran = workspace.join("branch/ran");
        assert!(!ran.exists());
        code(
            connection.process_result(id).await,
            "SSH_PROCESS_NOT_STARTED",
        );
        connection.start_process(id).await.unwrap();
        code(
            connection.start_process(id).await,
            "SSH_PROCESS_ALREADY_STARTED",
        );
        for _ in 0..2 {
            let result = connection.process_result(id).await.unwrap();
            assert_eq!(result.exit_code, Some(7));
            assert_eq!(result.signal, None);
            assert!(!result.timed_out);
            assert_eq!(STANDARD.decode(result.stdout.tail).unwrap(), [1, 2, 3]);
            assert_eq!(result.stdout.total_bytes, 5);
            assert_eq!(STANDARD.decode(result.stderr.tail).unwrap(), b"cdef");
            assert_eq!(result.stderr.total_bytes, 6);
        }
        assert_eq!(std::fs::read(ran).unwrap(), b"x");

        let id = connection
            .prepare_process(spec(&connection, "printf NO > cancelled"))
            .await
            .unwrap();
        connection.terminate_process(id).await.unwrap();
        code(connection.start_process(id).await, "SSH_PROCESS_UNKNOWN");
        assert!(!workspace.join("cancelled").exists());

        let mut slow = spec(&connection, "exec sleep 90");
        slow.timeout_ms = Some(3500);
        let id = connection.prepare_process(slow).await.unwrap();
        connection.start_process(id).await.unwrap();
        let result = connection.process_result(id).await.unwrap();
        assert!(result.timed_out);
        assert_eq!(result.signal.as_deref(), Some("SIGKILL"));

        let (id, parent, child) = start_sleep(&connection, "terminate.pid").await;
        assert!(alive(parent) && alive(child));
        let (result, stop) = tokio::join!(
            connection.process_result(id),
            connection.terminate_process(id)
        );
        stop.unwrap();
        assert_eq!(result.unwrap().signal.as_deref(), Some("SIGKILL"));
        assert!(!alive(parent) && !alive(child));

        let (_, parent, child) = start_sleep(&connection, "close.pid").await;
        assert!(alive(parent) && alive(child));
        connection.close().await.unwrap();
        assert!(!alive(parent) && !alive(child));

        let connection = HelperConnection::connect(&config).await.unwrap();
        let (_, parent, child) = start_sleep(&connection, "eof.pid").await;
        drop(connection);
        tokio::time::timeout(Duration::from_secs(7), async {
            while alive(parent) || alive(child) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("transport loss stops the remote process session");

        let restricted = HelperConnection::connect(&SshConfig {
            process_mode: Some(SandboxMode::ReadOnly),
            ..config.clone()
        })
        .await
        .unwrap();
        let id = restricted
            .prepare_process(spec(&restricted, "printf NO > sandbox-escape"))
            .await
            .unwrap();
        let result = match restricted.start_process(id).await {
            Ok(_) => restricted
                .process_result(id)
                .await
                .map(|process| process.exit_code),
            Err(error) => Err(error),
        };
        match result {
            Ok(Some(exit)) => assert_ne!(exit, 0, "read-only command must fail to write"),
            Err(SshError::Remote(error))
                if error.code.as_deref() == Some("SANDBOX_UNAVAILABLE") => {}
            other => panic!("expected confinement or fail-closed refusal: {other:?}"),
        }
        assert!(!workspace.join("sandbox-escape").exists());
        restricted.close().await.unwrap();
    }

    fn open_request(cwd: &str) -> TerminalOpen {
        TerminalOpen {
            cwd: cwd.into(),
            name: Some("main".into()),
        }
    }

    async fn terminal_line(connection: &HelperConnection, id: &str, text: &str) -> SendResult {
        connection
            .send_terminal(TerminalSend {
                id: id.into(),
                text: text.into(),
                submit: true,
            })
            .await
            .unwrap()
    }

    async fn pid_file(workspace: &str, file: &str) -> u32 {
        let file = std::path::Path::new(workspace).join(file);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(data) = std::fs::read_to_string(&file)
                    && let Ok(pid) = data.parse::<u32>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child process wrote its PID")
    }

    async fn stopped(pid: u32) {
        tokio::time::timeout(Duration::from_secs(7), async {
            while alive(pid) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("remote process was stopped");
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd and deployment-owned test config"]
    async fn native_helper_controls_an_owned_pty_over_openssh() {
        let fixture = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
        let config = linux_fixture(&fixture);
        let filesystem = HelperConnection::connect(&SshConfig {
            process_mode: None,
            ..config.clone()
        })
        .await
        .unwrap();
        code(
            filesystem
                .open_terminal(open_request(filesystem.workspace()))
                .await,
            "SSH_TERMINALS_UNAVAILABLE",
        );
        filesystem.close().await.unwrap();

        let connection = HelperConnection::connect(&config).await.unwrap();
        code(
            connection.open_terminal(open_request(&fixture)).await,
            "FS_OUTSIDE_ROOT",
        );
        let nested = format!("{}/link/..", config.workspace);
        let open = connection
            .open_terminal(open_request(&nested))
            .await
            .unwrap();
        let id = open.session.session_id;
        assert_eq!(open.session.status, Status::Running);
        assert!(alive(open.session.pid));
        code(
            connection.open_terminal(open_request(&nested)).await,
            "NAME_IN_USE",
        );
        assert_eq!(connection.list_terminals().await.unwrap()[0].session_id, id);

        let other = HelperConnection::connect(&config).await.unwrap();
        let other_response = other
            .open_terminal(open_request(other.workspace()))
            .await
            .unwrap();
        assert_ne!(other_response.session.session_id, id);
        code(
            other
                .read_terminal(TerminalRead {
                    id: id.clone(),
                    offset: 0,
                    count: 10,
                })
                .await,
            "NO_SESSION",
        );

        let set = terminal_line(
            &connection,
            &id,
            "test -t 0 && test -t 1 && printf '\nPTY=ok\n'; export REMOTE_VALUE=retained",
        )
        .await;
        assert!(
            set.viewport.lines().any(|line| line == "PTY=ok"),
            "{}",
            set.viewport
        );
        let result = terminal_line(
            &connection,
            &id,
            "printf '\nstate=%s:%s\n' \"$REMOTE_VALUE\" \"$PWD\"",
        )
        .await;
        assert!(
            result
                .viewport
                .lines()
                .any(|line| line == format!("state=retained:{}/branch", config.workspace)),
            "{}",
            result.viewport
        );

        connection
            .resize_terminal(TerminalResize {
                id: id.clone(),
                rows: 37,
                cols: 103,
            })
            .await
            .unwrap();
        let size = terminal_line(&connection, &id, "stty size").await;
        assert!(
            size.viewport.lines().any(|line| line == "37 103"),
            "{}",
            size.viewport
        );
        let scroll = connection
            .read_terminal(TerminalRead {
                id: id.clone(),
                offset: 0,
                count: 40,
            })
            .await
            .unwrap();
        assert!(scroll.text.contains("PTY=ok"));
        assert!(!scroll.text.contains("DSH-PROMPT-"));

        let request = TerminalSendFrame {
            id: id.clone(),
            text: "printf '\nFRAME-BEGIN\n'; sleep 1; printf '\nFRAME-STATUS:0\n'; sleep 1; printf '\nFRAME-IDLE\n'".into(),
            start_line: "FRAME-BEGIN".into(),
            status_prefix: "\nFRAME-STATUS:".into(),
            timeout_ms: 5000,
        };
        let framed = connection.send_terminal_frame(request).await.unwrap();
        assert_eq!(framed.wait_reason, WaitReason::StdinRead);
        assert!(framed.viewport.lines().any(|line| line == "FRAME-STATUS:0"));

        assert!(framed.viewport.lines().any(|line| line == "FRAME-IDLE"));

        let input = terminal_line(&connection, &id, "bash -c 'printf \"\\nvalue?\\n\"; read -r value; printf \"\\nreply=%s\\n\" \"$value\"'").await;
        assert_eq!(
            input.wait_reason,
            WaitReason::StdinRead,
            "{}",
            input.viewport
        );
        assert!(input.viewport.lines().any(|line| line == "value?"));
        let answer = terminal_line(&connection, &id, "ssh-pty").await;
        assert!(
            answer.viewport.lines().any(|line| line == "reply=ssh-pty"),
            "{}",
            answer.viewport
        );

        let _ = terminal_line(
            &connection,
            &id,
            "bash -c 'printf \"%s\" \"$BASHPID\" > foreground.pid; exec sleep 90'",
        )
        .await;
        let foreground = pid_file(&format!("{}/branch", config.workspace), "foreground.pid").await;
        let result = connection
            .signal_terminal(TerminalSignal {
                id: id.clone(),
                signal: Signal::Sigint,
            })
            .await
            .unwrap();
        assert_eq!(result.target_pgid, foreground as i32);
        stopped(foreground).await;

        let canceled = TerminalSendFrame {
            id: id.clone(),
            text: "printf '\nCANCEL-BEGIN\n'; bash -c 'printf \"%s\" \"$BASHPID\" > canceled-pty.pid; exec sleep 90'".into(),
            start_line: "CANCEL-BEGIN".into(),
            status_prefix: "\nCANCEL-STATUS:".into(),
            timeout_ms: 15000,
        };
        let branch = format!("{}/branch", config.workspace);
        let foreground = {
            let frame = connection.send_terminal_frame(canceled);
            tokio::pin!(frame);
            tokio::select! {
                result = &mut frame => panic!("foreground frame must still be active: {result:?}"),
                pid = pid_file(&branch, "canceled-pty.pid") => pid,
            }
        };
        stopped(foreground).await;
        assert!(
            terminal_line(&connection, &id, "printf '\nPTY-reused\n'")
                .await
                .viewport
                .lines()
                .any(|line| line == "PTY-reused")
        );

        let _ = terminal_line(
            &connection,
            &id,
            "sleep 90 & printf '%s' \"$!\" > terminal-close.pid; exit",
        )
        .await;
        let child = pid_file(
            &format!("{}/branch", config.workspace),
            "terminal-close.pid",
        )
        .await;
        connection.close_terminal(&id).await.unwrap();
        assert!(!alive(open.session.pid) && !alive(child));
        assert!(connection.list_terminals().await.unwrap().is_empty());
        let next = connection
            .open_terminal(open_request(connection.workspace()))
            .await
            .unwrap();
        let _ = terminal_line(
            &connection,
            &next.session.session_id,
            "sleep 90 & printf '%s' \"$!\" > connection-close-pty.pid",
        )
        .await;
        let child = pid_file(&config.workspace, "connection-close-pty.pid").await;
        assert!(alive(next.session.pid) && alive(child));
        connection.close().await.unwrap();
        assert!(!alive(next.session.pid) && !alive(child));

        let other_id = other_response.session.session_id;
        let _ = terminal_line(
            &other,
            &other_id,
            "sleep 90 & printf '%s' \"$!\" > terminal-eof.pid",
        )
        .await;
        let child = pid_file(&config.workspace, "terminal-eof.pid").await;
        assert!(alive(other_response.session.pid) && alive(child));
        drop(other);
        stopped(other_response.session.pid).await;
        stopped(child).await;

        let restricted = HelperConnection::connect(&SshConfig {
            process_mode: Some(SandboxMode::ReadOnly),
            ..config
        })
        .await
        .unwrap();
        match restricted
            .open_terminal(open_request(restricted.workspace()))
            .await
        {
            Err(SshError::Remote(error))
                if error.code.as_deref() == Some("SANDBOX_UNAVAILABLE") => {}
            Ok(open) => {
                let output = terminal_line(
                    &restricted,
                    &open.session.session_id,
                    "printf NO > terminal-sandbox-marker",
                )
                .await;
                assert!(
                    !std::path::Path::new(restricted.workspace())
                        .join("terminal-sandbox-marker")
                        .exists(),
                    "{}",
                    output.viewport
                );
            }
            result => panic!("expected confinement or refusal: {result:?}"),
        }
        restricted.close().await.unwrap();
    }

    fn streamed_process(connection: &HelperConnection, script: &str) -> ProcessRequest {
        let mut request = spec(connection, "");
        request.argv = vec![
            "/usr/bin/python3".into(),
            "-u".into(),
            "-c".into(),
            script.into(),
        ];
        request.stdin = ProcessInput::Stream;
        request.stdout_stream = true;
        request.stderr_stream = true;
        request.timeout_ms = Some(15_000);
        request
    }

    async fn read_stream(
        connection: &HelperConnection,
        id: Uuid,
        stream: ProcessStream,
        mut offset: u64,
    ) -> Result<Vec<u8>, SshError> {
        let mut data = Vec::new();
        loop {
            let chunk = connection.read_process_output(id, stream, offset).await?;
            data.extend(chunk.data);
            if chunk.eof {
                return Ok(data);
            }
            offset = chunk.next_offset;
        }
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd and deployment-owned test config"]
    async fn native_helper_streams_process_pipes_over_openssh() {
        let fixture = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
        let config = linux_fixture(&fixture);
        let connection = HelperConnection::connect(&config).await.unwrap();
        let id = connection
            .prepare_process(streamed_process(
                &connection,
                r#"
import os
os.write(1, b'\x00START\xff')
os.write(2, b'\xffSEPARATE')
while True:
    data = os.read(0, 4096)
    if not data:
        break
    os.write(1, data)
for _ in range(32):
    os.write(2, b'\x00stderr\xff' * 1024)
os.write(1, b'\x00EOF')
"#,
            ))
            .await
            .unwrap();
        connection.start_process(id).await.unwrap();

        let stdout = connection
            .read_process_output(id, ProcessStream::Stdout, 0)
            .await
            .unwrap();
        assert_eq!(stdout.data, b"\x00START\xff");
        let stderr = connection
            .read_process_output(id, ProcessStream::Stderr, 0)
            .await
            .unwrap();
        assert_eq!(stderr.data, b"\xffSEPARATE");
        assert_eq!(
            connection
                .read_process_output(id, ProcessStream::Stdout, 0)
                .await
                .unwrap(),
            stdout
        );
        code(
            connection
                .read_process_output(id, ProcessStream::Stdout, 1)
                .await,
            "SSH_PROCESS_CURSOR",
        );

        let pending = connection.read_process_output(id, ProcessStream::Stdout, stdout.next_offset);
        assert!(
            tokio::time::timeout(Duration::from_millis(150), pending)
                .await
                .is_err()
        );
        let next = connection
            .write_process_input(id, ProcessWriteStream::Stdin, 0, &[0, 1, 2, 255], false)
            .await
            .unwrap();
        assert_eq!(next, 4);
        code(
            connection
                .write_process_input(id, ProcessWriteStream::Stdin, 0, b"duplicate", false)
                .await,
            "SSH_PROCESS_CURSOR",
        );
        let echo = connection
            .read_process_output(id, ProcessStream::Stdout, stdout.next_offset)
            .await
            .unwrap();
        assert_eq!(echo.data, [0, 1, 2, 255]);

        let payload = (0..12 * PROCESS_CHUNK_BYTES + 111)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let send = async {
            let mut offset = next;
            for chunk in payload.chunks(PROCESS_CHUNK_BYTES) {
                offset = connection
                    .write_process_input(id, ProcessWriteStream::Stdin, offset, chunk, false)
                    .await
                    .unwrap();
            }
            assert_eq!(offset, next + payload.len() as u64);
            assert_eq!(
                connection
                    .write_process_input(id, ProcessWriteStream::Stdin, offset, b"", true)
                    .await
                    .unwrap(),
                offset
            );
            code(
                connection
                    .write_process_input(id, ProcessWriteStream::Stdin, offset, b"late", false)
                    .await,
                "SSH_PROCESS_STDIN_CLOSED",
            );
        };
        let ((), stdout_rest, stderr_rest, result) =
            tokio::time::timeout(Duration::from_secs(12), async {
                tokio::join!(
                    send,
                    read_stream(&connection, id, ProcessStream::Stdout, echo.next_offset),
                    read_stream(&connection, id, ProcessStream::Stderr, stderr.next_offset),
                    connection.process_result(id),
                )
            })
            .await
            .expect("independent streams deliver output and completion under backpressure");
        let stdout_rest = stdout_rest.unwrap();
        let stderr_rest = stderr_rest.unwrap();
        assert_eq!(&stdout_rest[..payload.len()], &payload);
        assert_eq!(&stdout_rest[payload.len()..], b"\0EOF");
        assert_eq!(stderr_rest, b"\0stderr\xff".repeat(32 * 1024));

        let result = result.unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(
            result.stdout.total_bytes,
            (stdout.data.len() + echo.data.len() + stdout_rest.len()) as u64
        );
        assert_eq!(
            result.stderr.total_bytes,
            (stderr.data.len() + stderr_rest.len()) as u64
        );
        assert_eq!(
            STANDARD.decode(result.stdout.tail).unwrap(),
            stdout_rest[stdout_rest.len() - 32..]
        );
        assert_eq!(
            STANDARD.decode(result.stderr.tail).unwrap(),
            stderr_rest[stderr_rest.len() - 32..]
        );

        let id = connection
            .prepare_process(streamed_process(
                &connection,
                r#"
import os
os.write(2, b'writing')
while True:
    os.write(1, b'X' * 8192)
"#,
            ))
            .await
            .unwrap();
        let process = connection.start_process(id).await.unwrap();
        let marker = connection
            .read_process_output(id, ProcessStream::Stderr, 0)
            .await
            .unwrap();
        assert_eq!(marker.data, b"writing");
        let first = connection
            .read_process_output(id, ProcessStream::Stdout, 0)
            .await
            .unwrap();
        assert!(!first.eof && !first.data.is_empty());
        assert!(alive(process.pid));
        tokio::time::timeout(Duration::from_secs(5), connection.terminate_process(id))
            .await
            .expect("a paused reader cannot hold the process owner")
            .unwrap();
        assert!(!alive(process.pid));
        assert_eq!(
            connection
                .process_result(id)
                .await
                .unwrap()
                .signal
                .as_deref(),
            Some("SIGKILL")
        );
        code(
            read_stream(&connection, id, ProcessStream::Stdout, first.next_offset).await,
            "SSH_PROCESS_OUTPUT_INTERRUPTED",
        );
        connection.close().await.unwrap();

        let connection = HelperConnection::connect(&config).await.unwrap();
        let id = connection
            .prepare_process(streamed_process(&connection, "import os; os.read(0, 1)"))
            .await
            .unwrap();
        let process = connection.start_process(id).await.unwrap();
        assert!(alive(process.pid));
        drop(connection);
        stopped(process.pid).await;
    }

    fn control_process(connection: &HelperConnection, script: &str) -> ProcessRequest {
        let mut request = streamed_process(connection, script);
        request.stdin = ProcessInput::Null;
        request.control_stream = true;
        request
    }

    async fn exchange_control(connection: &HelperConnection, id: Uuid, bytes: &[u8]) -> u64 {
        let mut offset = 0;
        for chunk in bytes.chunks(PROCESS_CHUNK_BYTES) {
            offset = connection
                .write_process_input(id, ProcessWriteStream::Control, offset, chunk, false)
                .await
                .unwrap();
        }
        let closed = connection
            .write_process_input(id, ProcessWriteStream::Control, offset, b"", true)
            .await
            .unwrap();
        assert_eq!(closed, offset);
        offset
    }

    #[tokio::test]
    #[ignore = "requires an isolated real sshd and deployment-owned test config"]
    async fn native_helper_exchanges_inherited_fd7_over_openssh() {
        let fixture = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
        let config = linux_fixture(&fixture);
        let connection = HelperConnection::connect(&config).await.unwrap();

        let mut missing = control_process(&connection, "");
        missing.argv = vec!["/no-dsh-control-program".into()];
        let missing = connection.prepare_process(missing).await.unwrap();
        code(connection.start_process(missing).await, "SSH_PROCESS_START");

        let mut plain = control_process(
            &connection,
            r#"
import errno, os
assert "DSH_SUBPROCESS_CONTROL" not in os.environ
try:
    os.fstat(7)
except OSError as error:
    assert error.errno == errno.EBADF
else:
    raise RuntimeError("fd 7 leaked into a process without a control channel")
"#,
        );
        plain.control_stream = false;
        plain.stdout_stream = false;
        plain.stderr_stream = false;
        let plain = connection.prepare_process(plain).await.unwrap();
        connection.start_process(plain).await.unwrap();
        code(
            connection
                .read_process_output(plain, ProcessStream::Control, 0)
                .await,
            "SSH_PROCESS_STDIO_UNAVAILABLE",
        );
        assert_eq!(
            connection.process_result(plain).await.unwrap().exit_code,
            Some(0)
        );

        let id = connection
            .prepare_process(control_process(
                &connection,
                r#"
import os, socket
assert os.environ.pop("DSH_SUBPROCESS_CONTROL") == "pipe"
control = socket.socket(fileno=7)
assert os.read(0, 1) == b""
os.write(1, b'ordinary stdout')
os.write(2, b'ordinary stderr')
data = bytearray()
while block := control.recv(4096):
    data.extend(block)
control.sendall(data)
control.shutdown(socket.SHUT_WR)
"#,
            ))
            .await
            .unwrap();
        connection.start_process(id).await.unwrap();
        // These are larger than the queue window on either side of the channel.
        let payload = (0..128 * 1024 + 15)
            .map(|i| (i % 256) as u8)
            .collect::<Vec<_>>();
        let finished = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                exchange_control(&connection, id, &payload),
                read_stream(&connection, id, ProcessStream::Control, 0),
                read_stream(&connection, id, ProcessStream::Stdout, 0),
                read_stream(&connection, id, ProcessStream::Stderr, 0),
            )
        })
        .await
        .expect("fd 7 and both standard outputs make independent progress");
        assert_eq!(finished.0, payload.len() as u64);
        assert_eq!(finished.1.unwrap(), payload);
        assert_eq!(finished.2.unwrap(), b"ordinary stdout");
        assert_eq!(finished.3.unwrap(), b"ordinary stderr");
        assert_eq!(
            connection.process_result(id).await.unwrap().exit_code,
            Some(0)
        );

        let id = connection
            .prepare_process(control_process(
                &connection,
                r#"
import os, socket
control = socket.socket(fileno=7)
control.sendall(b'output finished')
control.shutdown(socket.SHUT_WR)
data = bytearray()
while block := control.recv(4096):
    data.extend(block)
os.write(1, b'input=' + data)
"#,
            ))
            .await
            .unwrap();
        connection.start_process(id).await.unwrap();
        assert_eq!(
            read_stream(&connection, id, ProcessStream::Control, 0)
                .await
                .unwrap(),
            b"output finished"
        );
        exchange_control(&connection, id, b"still writable").await;
        assert_eq!(
            read_stream(&connection, id, ProcessStream::Stdout, 0)
                .await
                .unwrap(),
            b"input=still writable"
        );
        assert_eq!(
            connection.process_result(id).await.unwrap().exit_code,
            Some(0)
        );

        let id = connection
            .prepare_process(control_process(
                &connection,
                r#"
import os, socket, time
control = socket.socket(fileno=7)
os.set_blocking(1, False)
written = 0
deadline = time.monotonic() + 3
while time.monotonic() < deadline:
    try:
        written += os.write(1, b'X' * 8192)
    except BlockingIOError:
        if written >= 40960:
            break
        time.sleep(0.01)
else:
    raise RuntimeError("stdout did not reach backpressure")
control.sendall(b'backpressure')
control.sendall(control.recv(128))
control.recv(1)
while True:
    time.sleep(1)
"#,
            ))
            .await
            .unwrap();
        let process = connection.start_process(id).await.unwrap();
        let marker = connection
            .read_process_output(id, ProcessStream::Control, 0)
            .await
            .unwrap();
        assert_eq!(marker.data, b"backpressure");
        let offset = connection
            .write_process_input(id, ProcessWriteStream::Control, 0, b"\x00ping\xff", false)
            .await
            .unwrap();
        assert_eq!(offset, 6);
        let ping = connection
            .read_process_output(id, ProcessStream::Control, marker.next_offset)
            .await
            .unwrap();
        assert_eq!(ping.data, b"\x00ping\xff");
        tokio::time::timeout(Duration::from_secs(5), connection.terminate_process(id))
            .await
            .expect("paused stdout does not block stopping the control session")
            .unwrap();
        assert!(!alive(process.pid));
        assert_eq!(
            connection
                .process_result(id)
                .await
                .unwrap()
                .signal
                .as_deref(),
            Some("SIGKILL")
        );
        connection.close().await.unwrap();

        let restricted = HelperConnection::connect(&SshConfig {
            process_mode: Some(SandboxMode::ReadOnly),
            ..config
        })
        .await
        .unwrap();
        let id = restricted
            .prepare_process(control_process(
                &restricted,
                r#"
import os, socket
try:
    open("fd7-forbidden", "w").close()
except OSError:
    pass
else:
    raise RuntimeError("read-only process wrote to its workspace")
control = socket.socket(fileno=7)
data = bytearray()
while block := control.recv(4096):
    data.extend(block)
control.sendall(data)
control.shutdown(socket.SHUT_WR)
"#,
            ))
            .await
            .unwrap();
        match restricted.start_process(id).await {
            Err(SshError::Remote(error))
                if error.code.as_deref() == Some("SANDBOX_UNAVAILABLE") => {}
            Ok(_) => {
                let (written, received, result) = tokio::join!(
                    exchange_control(&restricted, id, b"\x00sandbox\xff"),
                    read_stream(&restricted, id, ProcessStream::Control, 0),
                    restricted.process_result(id),
                );
                assert_eq!(written, 9);
                assert_eq!(received.unwrap(), b"\x00sandbox\xff");
                assert_eq!(result.unwrap().exit_code, Some(0));
            }
            result => panic!("expected confinement or refusal: {result:?}"),
        }
        assert!(
            !std::path::Path::new(restricted.workspace())
                .join("fd7-forbidden")
                .exists()
        );
        restricted.close().await.unwrap();
    }
}
