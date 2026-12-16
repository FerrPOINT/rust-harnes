use super::*;

const TOKEN: &str = "fixture-result-secret";
const WRONG_VALUE: &str = "fixture-rejected-result";

async fn schema_server(external_schema: String) -> MockLlm {
    MockLlm::with_responder(
        Arc::new(move |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({
                    "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
                    "serverInfo":{"name":"schema-fixture","version":"1"},
                    "capabilities":{"tools":{}}
                }),
                "notifications/initialized" => {
                    return Some(MockReply::json("202 Accepted", Value::Null));
                }
                "tools/list" => json!({"tools":[
                    {"name":"measure","inputSchema":{"type":"object"},"outputSchema":{
                        "$defs":{"measurement":{"type":"object","properties":{
                            "answer":{"type":"integer"}, "token":{"type":"string","pattern":"^fixture-result-[a-z]+$"}
                        },"required":["answer","token"],"additionalProperties":false}},
                        "$ref":"#/$defs/measurement"
                    }},
                    {"name":"bad_schema","inputSchema":{"type":"object"},"outputSchema":{"type":"object","properties":{"bad":{"pattern":"("}}}},
                    {"name":"external_schema","inputSchema":{"type":"object"},"outputSchema":{"$ref":external_schema}},
                    {"name":"plain","inputSchema":{"type":"object"}}
                ]}),
                "tools/call" => match request["params"]["name"].as_str().unwrap() {
                    "measure" => match request["params"]["arguments"]["case"].as_str().unwrap() {
                        "ok" => json!({"content":[{"type":"text","text":format!("Measured 42, credential {TOKEN}")}],"structuredContent":{"answer":42,"token":TOKEN}}),
                        "wrong" => json!({"content":[{"type":"image","mimeType":"image/png","data":PNG}],"structuredContent":{"answer":WRONG_VALUE,"token":TOKEN}}),
                        "missing" => json!({"content":[{"type":"text","text":"missing structured result"}]}),
                        "error" => json!({"content":[{"type":"text","text":"server declined to measure"}],"isError":true}),
                        case => panic!("unexpected case {case}"),
                    },
                    "plain" => json!({"content":[{"type":"text","text":"plain result"}]}),
                    tool => panic!("invalid schema tool {tool} was invoked"),
                },
                method => panic!("unexpected MCP method {method}"),
            };
            Some(MockReply::json("200 OK", json!({"jsonrpc":"2.0","id":request["id"],"result":result})))
        }),
        Vec::new(),
    ).await
}

#[tokio::test]
async fn mcp_output_schema_checks_wire_results_before_redaction_and_image_storage() {
    let remote_schema = MockLlm::with_files(
        vec![MockReply::json("200 OK", json!({"type":"object"}))],
        Vec::new(),
    )
    .await;
    let mcp = schema_server(format!("{}/schema.json", remote_schema.base_url())).await;
    let model = MockLlm::start(vec![
        sse_tool_calls(&[
            ("bad_schema", "mcp__test__bad_schema", json!({})),
            ("external_schema", "mcp__test__external_schema", json!({})),
            ("bad_result", "mcp__test__measure", json!({"case":"wrong"})),
            (
                "missing_result",
                "mcp__test__measure",
                json!({"case":"missing"}),
            ),
            (
                "explicit_error",
                "mcp__test__measure",
                json!({"case":"error"}),
            ),
            ("valid_result", "mcp__test__measure", json!({"case":"ok"})),
            ("plain_result", "mcp__test__plain", json!({})),
        ]),
        sse_text_reply("SCHEMA_CHECKS_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let config = write_config(root, &model.base_url());
    let profile = std::fs::read_to_string(&config).unwrap()
        + &mcp_server_setting("test", &mcp.base_url())
        + "expandTemplates = true\n[mcp.headers]\nx-mcp-resource-only = \"${credential:MCP_RESULT_TOKEN}\"\n";
    std::fs::write(&config, profile).unwrap();
    let output = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        dsh_rs(root)
            .env("MCP_RESULT_TOKEN", TOKEN)
            .args([
                "--profile",
                "headless",
                "--config",
                config.to_str().unwrap(),
                "--json",
                "Measure and compare the results.",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("SCHEMA_CHECKS_OK"));
    let sessions = root.join("sessions");
    let journal = std::fs::read_to_string(find_session_log(&sessions)).unwrap();
    let events = json_lines(&journal);
    let result = |id: &str| {
        &events
            .iter()
            .find(|row| row["type"] == "tool/result" && row["data"]["message"]["toolCallId"] == id)
            .unwrap()["data"]
    };
    for (id, message) in [
        ("bad_schema", "output schema cannot be compiled"),
        ("external_schema", "output schema cannot be compiled"),
        (
            "bad_result",
            "structured content does not match the output schema",
        ),
        ("missing_result", "returned no structured content"),
    ] {
        let row = result(id);
        assert_eq!(row["error"]["code"], "MCP_INVALID_RESULT");
        assert!(
            row["message"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(message)
        );
    }
    assert_eq!(result("explicit_error")["error"]["code"], "MCP_TOOL_ERROR");
    assert_eq!(
        result("valid_result")["message"]["content"][0]["text"],
        "Measured 42, credential [redacted]"
    );
    assert_eq!(
        result("plain_result")["message"]["content"][0]["text"],
        "plain result"
    );
    assert!(
        !dsh_attachment::AttachmentStore::under_catalog(&sessions)
            .root()
            .join("objects")
            .exists()
    );
    let model_requests = model.recorded();
    assert_eq!(model_requests.len(), 2);
    assert!(provider_tool_result(&model_requests[1].1, "bad_result")["is_error"] == true);
    let model_input = model_requests[1].1.to_string();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for text in [
        journal.as_str(),
        model_input.as_str(),
        stdout.as_ref(),
        stderr.as_ref(),
    ] {
        assert!(!text.contains(TOKEN) && !text.contains(WRONG_VALUE) && !text.contains(PNG));
    }
    let requests = mcp.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.resource_header == TOKEN)
    );
    let invoked = requests
        .iter()
        .filter(|request| {
            serde_json::from_slice::<Value>(&request.body).unwrap()["method"] == "tools/call"
        })
        .count();
    assert_eq!(invoked, 5);
    assert!(remote_schema.requests.lock().unwrap().is_empty());
}
