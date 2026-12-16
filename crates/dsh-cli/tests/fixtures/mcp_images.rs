use super::*;

const TOOL: &str = "mcp__gallery__picture";

async fn gallery() -> MockLlm {
    MockLlm::with_responder(
        Arc::new(|body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let image = |data: &str| json!({
                "type":"image", "mimeType":"image/png", "data":data,
                "attachment":{"attachmentId":"sha256:foreign-reference"}
            });
            let text = |value: &str| json!({"type":"text","text":value});
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({
                    "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
                    "serverInfo":{"name":"image-fixture","version":"1"},
                    "capabilities":{"tools":{}}
                }),
                "notifications/initialized" => return Some(MockReply::json("202 Accepted", Value::Null)),
                "tools/list" => json!({"tools":[{"name":"picture","inputSchema":{"type":"object"}}]}),
                "tools/call" => match request["params"]["arguments"]["scenario"].as_str().unwrap() {
                    "valid" => json!({"content":[text("before"), image(PNG), text("between"), image(PNG), text("after")]}),
                    "bad-batch" => json!({"content":[image(OTHER_PNG), image("not-base64")]}),
                    "failed" => json!({"content":[image(OTHER_PNG)],"isError":true}),
                    "text-model" => json!({"content":[image(OTHER_PNG)]}),
                    variant => panic!("unexpected MCP image scenario {variant}"),
                },
                method => panic!("unexpected MCP method {method}"),
            };
            Some(MockReply::json("200 OK", json!({"jsonrpc":"2.0","id":request["id"],"result":result})))
        }),
        Vec::new(),
    ).await
}

#[tokio::test]
async fn mcp_images_preserve_order_and_replay_only_verified_attachments() {
    let mcp = gallery().await;
    let mock = MockLlm::start(vec![
        sse_tool_calls(&[
            ("valid", TOOL, json!({"scenario":"valid"})),
            ("bad", TOOL, json!({"scenario":"bad-batch"})),
            ("failed", TOOL, json!({"scenario":"failed"})),
        ]),
        sse_text_reply("Saw the verified image"),
        sse_text_reply("Continued with the same image"),
        sse_tool_calls(&[("text-model", TOOL, json!({"scenario":"text-model"}))]),
        sse_text_reply("Processed the diagnostic"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let sdk_root = scratch.path().join("sdk");
    let headless_root = scratch.path().join("headless");
    let profile = |root: &Path, model: &str| {
        std::fs::create_dir(root).unwrap();
        let config = write_config(root, &mock.base_url());
        let settings = std::fs::read_to_string(&config)
            .unwrap()
            .replace("deepseek-flash", model)
            + &mcp_server_setting("gallery", &mcp.base_url());
        std::fs::write(&config, settings).unwrap();
        config
    };
    let sdk_config = profile(&sdk_root, "deepseek-flash");
    let frames = run_sdk_turn(
        &sdk_root,
        &sdk_config,
        "mcp-images",
        false,
        "e2e-test-key",
        json!([{"type":"text","text":"Use the image tool."}]),
    )
    .await;
    let sessions = sdk_root.join("sessions");
    let journal = find_session_log(&sessions);
    let original = std::fs::read_to_string(&journal).unwrap();
    let rows = json_lines(&original);
    let responses: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] == "assistant/message")
        .map(|row| &row["data"]["message"]["content"][0])
        .collect();
    assert!(
        responses
            .iter()
            .any(|block| block["text"] == "Saw the verified image"),
        "session did not complete: {responses:?}"
    );
    let find_result = |call: &str| {
        rows.iter()
            .find(|row| {
                row["type"] == "tool/result" && row["data"]["message"]["toolCallId"] == call
            })
            .unwrap()
    };
    let valid = &find_result("valid")["data"]["message"]["content"];
    assert!(frames.iter().any(|frame| {
        frame["method"] == "session.event"
            && frame["params"]["event"]["type"] == "tool/result"
            && frame["params"]["event"]["data"]["message"]["content"] == *valid
    }));
    assert_eq!(valid.as_array().unwrap().len(), 5);
    assert_eq!(valid[0], json!({"type":"text","text":"before"}));
    assert_eq!(valid[2], json!({"type":"text","text":"between"}));
    assert_eq!(valid[4], json!({"type":"text","text":"after"}));
    assert_eq!(valid[1]["type"], "image");
    assert_eq!(valid[1], valid[3]);
    let reference = serde_json::from_value(valid[1]["attachment"].clone()).unwrap();
    let store = dsh_attachment::AttachmentStore::under_catalog(&sessions);
    assert_eq!(
        store.load(&reference).await.unwrap(),
        STANDARD.decode(PNG).unwrap()
    );
    let shards = std::fs::read_dir(store.root().join("objects"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(shards.len(), 1);
    assert_eq!(std::fs::read_dir(shards[0].path()).unwrap().count(), 1);

    let bad = &find_result("bad")["data"]["message"];
    assert_ne!(bad["isError"], true);
    assert_eq!(bad["content"].as_array().unwrap().len(), 2);
    for block in bad["content"].as_array().unwrap() {
        assert_eq!(block["type"], "text");
        assert!(
            block["text"]
                .as_str()
                .unwrap()
                .contains("image admission rejected the result")
        );
    }
    assert_eq!(find_result("failed")["data"]["message"]["isError"], true);
    for sensitive in [PNG, OTHER_PNG, "not-base64", "foreign-reference"] {
        assert!(!original.contains(sensitive));
        assert!(
            !frames
                .iter()
                .any(|frame| frame.to_string().contains(sensitive))
        );
    }

    run_sdk_turn(
        &sdk_root,
        &sdk_config,
        "mcp-images",
        true,
        "e2e-test-key",
        json!([{"type":"text","text":"Continue with the earlier result."}]),
    )
    .await;
    let restored = std::fs::read_to_string(&journal).unwrap();
    assert!(restored.starts_with(&original));
    assert!(json_lines(&restored).iter().any(|row| {
        row["type"] == "assistant/message"
            && row["data"]["message"]["content"][0]["text"] == "Continued with the same image"
    }));

    let text_config = profile(&headless_root, "deepseek-v4-pro");
    let outcome = run_dsh_rs(
        &headless_root,
        &[
            "--profile",
            "headless",
            "--config",
            text_config.to_str().unwrap(),
            "--json",
            "Read the MCP result.",
        ],
    )
    .await;
    assert_eq!(outcome.status, 0, "{}", outcome.stderr);
    assert!(
        !dsh_attachment::AttachmentStore::under_catalog(&headless_root.join("sessions"))
            .root()
            .join("objects")
            .exists()
    );

    let requests = mock.recorded();
    assert_eq!(requests.len(), 5);
    let image =
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}});
    for (_, request) in &requests[1..3] {
        let result = provider_tool_result(request, "valid");
        assert_eq!(
            result["content"],
            json!([
                {"type":"text","text":"before"}, image,
                {"type":"text","text":"between"}, image,
                {"type":"text","text":"after"}
            ])
        );
        assert!(!request.to_string().contains(OTHER_PNG));
    }
    let result = provider_tool_result(&requests[4].1, "text-model");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("does not declare image input")
    );
    assert!(image_sources(&requests[4].1).is_empty());
}
