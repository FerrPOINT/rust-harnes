//! Acceptance against the actual installed Node worker on a disposable sshd.
#![cfg(target_os = "linux")]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dsh_protocol::events::SandboxMode;
use dsh_protocol::ptc::{BindingErrorClass, Namespace, ProgramErrorKind, ProgramFormat};
use dsh_remote::ssh::{
    HelperConnection, SshConfig, SshError,
    ptc::{BindingError, NodeError, NodeEvaluation, NodeLaunch, NodeRuntime},
};
use dsh_tools::CancelToken;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

struct Fixture {
    config: SshConfig,
    node: String,
    bootstrap: String,
    namespaces: Vec<Namespace>,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::var("DSH_SSH_TEST_ROOT").unwrap();
        let helper = std::env::var("DSH_SSH_TEST_HELPER").unwrap();
        let mut digest = Sha256::new();
        let mut file = std::fs::File::open(&helper).unwrap();
        let mut bytes = [0; 8192];
        loop {
            let count = file.read(&mut bytes).unwrap();
            if count == 0 {
                break;
            }
            digest.update(&bytes[..count]);
        }
        Self {
            config: SshConfig {
                host: "fixture".into(),
                helper_hash: format!("{:x}", digest.finalize()),
                helper,
                open_ssh_config: Some(PathBuf::from(&root).join("ssh_config")),
                workspace: format!("{root}/workspace"),
                request_timeout_ms: 5000,
                lease_ms: 4000,
                max_frame_bytes: 65536,
                max_pending: 8,
                process_mode: Some(SandboxMode::DangerFullAccess),
            },
            node: std::env::var("DSH_TEST_PTC_NODE").unwrap(),
            bootstrap: std::env::var("DSH_TEST_PTC_BOOTSTRAP").unwrap(),
            namespaces: vec![Namespace {
                global: "tools".into(),
                names: vec!["check".into(), "refuse".into()],
                error_class: Some(BindingErrorClass {
                    name: "ToolCallError".into(),
                    member_name_property: "toolName".into(),
                }),
            }],
        }
    }

    fn launch(&self) -> NodeLaunch<'_> {
        NodeLaunch {
            executable: &self.node,
            bootstrap: &self.bootstrap,
        }
    }

    fn evaluation<'a>(&'a self, code: &'a str) -> NodeEvaluation<'a> {
        NodeEvaluation {
            code,
            cwd: &self.config.workspace,
            format: ProgramFormat::FunctionBody,
            namespaces: &self.namespaces,
            timeout_ms: 5000,
            message_bytes: 65536,
            output_bytes: 1024,
            call_budget: 4,
        }
    }
}

#[tokio::test]
#[ignore = "requires isolated OpenSSH and the DSH Node PTC worker"]
async fn ssh_node_ptc_round_trips_bindings_and_settles_workers() {
    let lab = Fixture::new();
    let ssh = Arc::new(HelperConnection::connect(&lab.config).await.unwrap());
    let remember_pid = std::sync::atomic::AtomicU64::new(0);
    let cancel = CancelToken::new();
    let mut runtime = NodeRuntime::new(false);
    let first = runtime
        .evaluate(
            Arc::clone(&ssh),
            lab.launch(),
            lab.evaluation(
                r#"
const result = await tools.check({ pid: process.pid, items: [1, null, "проект"] });
try { await tools.refuse({}); } catch (error) {
    console.log(error.toolName, error.message);
}
return { result, cwd: process.cwd(), hasControlMarker: "DSH_SUBPROCESS_CONTROL" in process.env };
"#,
            ),
            &cancel,
            |call| {
                assert_eq!(call.namespace, "tools");
                let reply = match call.name.as_str() {
                    "check" => {
                        let pid = call.arguments["pid"].as_u64().unwrap();
                        remember_pid.store(pid, std::sync::atomic::Ordering::Relaxed);
                        assert_eq!(call.arguments["items"], json!([1, null, "проект"]));
                        Ok(json!({"checked":call.arguments["items"],"nested":{"ok":true}}))
                    }
                    "refuse" => {
                        assert_eq!(call.arguments, json!({}));
                        Err(BindingError::Rejected(
                            "fixture policy refused the operation".into(),
                        ))
                    }
                    _ => panic!("undeclared host call: {call:?}"),
                };
                std::future::ready(reply)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        first.completion.unwrap().unwrap(),
        json!({
            "result":{"checked":[1,null,"проект"],"nested":{"ok":true}},
            "cwd":lab.config.workspace,
            "hasControlMarker":false,
        })
    );
    let logs = first.logs.join("\n");
    assert!(logs.contains("refuse"));
    assert!(logs.contains("fixture policy refused the operation"));
    let pid = remember_pid.load(std::sync::atomic::Ordering::Relaxed);
    assert!(pid > 0 && !Path::new(&format!("/proc/{pid}")).exists());

    let invalid = runtime
        .evaluate(
            Arc::clone(&ssh),
            lab.launch(),
            lab.evaluation("return new Map([['lost', 'value']]);"),
            &cancel,
            |_| async { panic!("no binding was called") },
        )
        .await
        .unwrap();
    assert_eq!(
        invalid.completion.unwrap_err().kind,
        ProgramErrorKind::InvalidOutput
    );

    let overflow = runtime
        .evaluate(
            Arc::clone(&ssh),
            lab.launch(),
            lab.evaluation("console.log('я'.repeat(1000)); return true;"),
            &cancel,
            |_| async { panic!("no binding was called") },
        )
        .await;
    assert!(
        matches!(overflow, Err(NodeError::OutputLimit)),
        "{overflow:?}"
    );

    let limited = runtime
        .evaluate(
            Arc::clone(&ssh),
            lab.launch(),
            NodeEvaluation {
                call_budget: 0,
                ..lab.evaluation("await tools.check({});")
            },
            &cancel,
            |_| async { panic!("no binding was admitted") },
        )
        .await;
    assert!(matches!(limited, Err(NodeError::CallLimit)), "{limited:?}");

    let running = tokio::sync::Notify::new();
    let settled = std::sync::atomic::AtomicBool::new(false);
    let drive = runtime.evaluate(
        Arc::clone(&ssh),
        lab.launch(),
        lab.evaluation("await tools.check({ pid: process.pid }); for (;;) {}"),
        &cancel,
        |call| {
            remember_pid.store(
                call.arguments["pid"].as_u64().unwrap(),
                std::sync::atomic::Ordering::Relaxed,
            );
            running.notify_one();
            let settled = &settled;
            async move {
                call.cancel.cancelled().await;
                settled.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(Value::Null)
            }
        },
    );
    let stop = async {
        tokio::time::timeout(Duration::from_secs(3), running.notified())
            .await
            .unwrap();
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(drive, stop);
    assert!(matches!(result, Err(NodeError::Cancelled)), "{result:?}");
    assert!(settled.load(std::sync::atomic::Ordering::Relaxed));
    let pid = remember_pid.load(std::sync::atomic::Ordering::Relaxed);
    assert!(pid > 0 && !Path::new(&format!("/proc/{pid}")).exists());
    ssh.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated OpenSSH with the Node worker and no process sandbox runner"]
async fn ssh_node_ptc_refuses_to_launch_when_sandbox_is_unavailable() {
    let lab = Fixture::new();
    let ssh = Arc::new(
        HelperConnection::connect(&SshConfig {
            process_mode: Some(SandboxMode::ReadOnly),
            ..lab.config.clone()
        })
        .await
        .unwrap(),
    );
    let mut runtime = NodeRuntime::new(false);
    let outcome = runtime
        .evaluate(
            Arc::clone(&ssh),
            lab.launch(),
            lab.evaluation("return 'must not execute';"),
            &CancelToken::new(),
            |_| async { panic!("program must not start") },
        )
        .await;
    assert!(
        matches!(&outcome, Err(NodeError::Ssh(SshError::Remote(error)))
            if error.code.as_deref() == Some("SANDBOX_UNAVAILABLE")),
        "{outcome:?}"
    );
    ssh.close().await.unwrap();
}
