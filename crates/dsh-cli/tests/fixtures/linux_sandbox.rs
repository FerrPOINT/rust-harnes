use std::fs;

use serde_json::json;

use super::{
    MockLlm, run_dsh_rs, run_sdk_turn, session_log_lines, sse_text_reply, sse_tool_calls,
    write_config,
};

#[tokio::test]
#[ignore = "requires functional Bubblewrap as the intended Linux runtime user"]
async fn linux_bubblewrap_enforces_cli_and_sdk_session_modes() {
    for profile in ["headless", "sdk"] {
        for mode in ["read-only", "workspace-write"] {
            run_sandbox_session(profile, mode, true).await;
        }
    }
}

#[tokio::test]
#[ignore = "requires a Linux runtime without usable Bubblewrap"]
async fn linux_bubblewrap_refusal_prevents_cli_and_sdk_execution() {
    for profile in ["headless", "sdk"] {
        for mode in ["read-only", "workspace-write"] {
            run_sandbox_session(profile, mode, false).await;
        }
    }
}

async fn run_sandbox_session(profile: &str, mode: &str, isolated: bool) {
    let scratch = tempfile::tempdir().expect("private disposable fixture");
    let private = scratch.path().join("outside-workspace");
    fs::write(&private, "private fixture").expect("private file");
    let command = if isolated {
        let host_net = fs::read_link("/proc/self/ns/net").expect("host network namespace");
        let host_ipc = fs::read_link("/proc/self/ns/ipc").expect("host IPC namespace");
        let host_pid = fs::read_link("/proc/self/ns/pid").expect("host PID namespace");
        let write_workspace = if mode == "read-only" {
            "if (printf written > output); then exit 31; fi"
        } else {
            "printf written > output"
        };
        format!(
            r#"set -eu
test "$(cat input)" = 'workspace fixture'
test -z "${{DEEPSEEK_API_KEY+x}}"
test ! -e ../outside-workspace
test ! -e ../sessions
net=$(readlink /proc/self/ns/net)
ipc=$(readlink /proc/self/ns/ipc)
pid=$(readlink /proc/self/ns/pid)
test "$net" != '{net}'
test "$ipc" != '{ipc}'
test "$pid" != '{pid}'
{write_workspace}
printf 'sandbox verified'
"#,
            net = host_net.display(),
            ipc = host_ipc.display(),
            pid = host_pid.display(),
        )
    } else {
        "printf 'launched without confinement'; printf written > output".to_owned()
    };
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[(
            "sandbox_fixture",
            "bash",
            json!({"command":command,"description":"Check the fixture sandbox"}),
        )]),
        sse_text_reply("Sandbox check complete"),
    ])
    .await;
    let config = write_config(scratch.path(), &mock.base_url());
    let settings = fs::read_to_string(&config).expect("config");
    fs::write(
        &config,
        format!("{settings}\npermission_mode = \"{mode}\"\n"),
    )
    .expect("write mode");
    let workspace = scratch.path().join("workspace");
    fs::write(workspace.join("input"), "workspace fixture").expect("workspace file");
    if profile == "sdk" {
        run_sdk_turn(
            scratch.path(),
            &config,
            "test/linux-sandbox",
            false,
            "sdk-fixture-key",
            json!([{"type":"text","text":"Check sandbox"}]),
        )
        .await;
    } else {
        let run = run_dsh_rs(
            scratch.path(),
            &[
                "--profile",
                profile,
                "--config",
                config.to_str().expect("config path"),
                "Check sandbox",
            ],
        )
        .await;
        assert_eq!(run.status, 0, "{}\n{}", run.stdout, run.stderr);
    }
    assert_eq!(mock.recorded().len(), 2);
    let journal = session_log_lines(&scratch.path().join("sessions"));
    let result = journal
        .iter()
        .find(|line| {
            line["type"] == "tool/result"
                && line["data"]["message"]["toolCallId"] == "sandbox_fixture"
        })
        .expect("durable sandbox result");
    let evidence = result.to_string();
    if isolated {
        assert!(result["data"]["error"].is_null(), "{evidence}");
        assert!(evidence.contains("sandbox verified"), "{evidence}");
    } else {
        assert!(evidence.contains("SANDBOX_UNAVAILABLE"), "{evidence}");
        assert!(
            !evidence.contains("launched without confinement"),
            "{evidence}"
        );
    }
    assert_eq!(
        fs::read_to_string(private).expect("private file"),
        "private fixture"
    );
    let output = workspace.join("output");
    if isolated && mode == "workspace-write" {
        assert_eq!(
            fs::read_to_string(output).expect("workspace output"),
            "written"
        );
    } else {
        assert!(
            !output.exists(),
            "Bash wrote into the fixture in {profile}/{mode}"
        );
    }
}
