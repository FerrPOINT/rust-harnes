//! Unit tests of the ported normalization: `normalize.ts` (stdout and session
//! logs), `identity.ts` (typed identity redaction), and `decodeSeqRanges`.
//! Fixture fixed-point checks skip when the snapshot checkout is unavailable.

use dsh_snapshot_parity::corpus;
use dsh_snapshot_parity::identity::redact_session_snapshot_ids;
use dsh_snapshot_parity::normalize::{
    self, CwdPathMode, IdentityMode, ModelRequestScrub, NormalizeContext, NormalizeOptions,
};

fn ctx(cwd: &str) -> NormalizeContext {
    NormalizeContext {
        session_ids: Vec::new(),
        cwd: cwd.to_string(),
        cwd_aliases: Vec::new(),
    }
}

fn preserve() -> NormalizeOptions {
    NormalizeOptions {
        cwd_path_mode: CwdPathMode::Canonical,
        identity_mode: IdentityMode::Preserve,
    }
}

#[test]
fn decode_seq_ranges_expands_pairs() {
    use dsh_snapshot_parity::normalize::decode_seq_ranges;
    let flat = decode_seq_ranges(&serde_json::json!([1, [3, 5], 8])).expect("decodes");
    assert_eq!(flat, vec![1, 3, 4, 5, 8]);
    let plain = decode_seq_ranges(&serde_json::json!([2, 9])).expect("decodes");
    assert_eq!(plain, vec![2, 9]);
    assert!(decode_seq_ranges(&serde_json::json!([[5, 3]])).is_err());
    assert!(decode_seq_ranges(&serde_json::json!([[2, 3], 3])).is_err());
    assert!(decode_seq_ranges(&serde_json::json!([{"a": 1}])).is_err());
    assert!(decode_seq_ranges(&serde_json::json!([-1])).is_err());
}

#[test]
fn stdout_normalization_renumbers_jsonrpc_ids_and_scrubs_cwd() {
    let raw = concat!(
        r#"{"jsonrpc":"2.0","id":"a-1","method":"initialize","params":{"cwd":"/tmp/work x"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":"a-1","result":{"serverInfo":{"name":"n","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":7,"result":{}}"#,
        "\n",
    );
    let normalized =
        normalize::normalize_stdout(raw, &ctx("/tmp/work x"), NormalizeOptions::default())
            .expect("normalizes");
    let frames: Vec<serde_json::Value> = normalized
        .lines()
        .map(|line| serde_json::from_str(line).expect("frame parses"))
        .collect();
    assert_eq!(frames[0]["id"], serde_json::json!(1));
    assert_eq!(frames[1]["id"], serde_json::json!(1));
    assert_eq!(frames[2]["id"], serde_json::json!(2));
    assert_eq!(
        frames[0]["params"]["cwd"],
        serde_json::json!("{{cwd}}"),
        "the cwd is tokenized"
    );
}

#[test]
fn cwd_tokenization_respects_segment_boundaries() {
    let options = NormalizeOptions::default();
    let normalized = normalize::normalize_session_log(
        concat!(
            "{\"type\":\"session\",\"version\":4,\"id\":\"s\",\"createdAt\":7,\"cwd\":\"/tmp/work\"}\n",
            "{\"type\":\"request/context\",\"seq\":1,\"time\":9,\"data\":{\"a\":\"/tmp/work/sub\",\"b\":\"/tmp/worker\",\"c\":\"/tmp/work\"}}\n",
        ),
        &ctx("/tmp/work"),
        options,
    )
    .expect("normalizes");
    assert!(
        normalized.contains(r#""a":"{{cwd}}/sub""#),
        "a cwd-rooted path is tokenized: {normalized}"
    );
    assert!(
        normalized.contains(r#""b":"/tmp/worker""#),
        "a longer sibling path is untouched: {normalized}"
    );
    assert!(
        normalized.contains(r#""c":"{{cwd}}""#),
        "the exact cwd is tokenized: {normalized}"
    );
}

#[test]
fn session_log_normalization_zeroes_clocks_and_stream_times() {
    let raw = concat!(
        "{\"type\":\"session\",\"version\":4,\"id\":\"s\",\"createdAt\":7,\"cwd\":\"/w\"}\n",
        "{\"type\":\"assistant/message\",\"seq\":3,\"time\":11,\"data\":{\"stream\":[",
        "{\"type\":\"chunk\",\"time\":100,\"chunk\":{\"type\":\"block-start\",\"index\":0,\"blockType\":\"text\"}},",
        "{\"type\":\"text-chunks\",\"time0\":101,\"index\":0,\"dt\":[5,6],\"texts\":[\"a\",\"b\",\"c\"]}",
        "]}}\n",
        "{\"type\":\"hook/result\",\"seq\":4,\"time\":12,\"data\":{\"durationMs\":42}}\n",
    );
    let normalized =
        normalize::normalize_session_log(raw, &ctx("/w"), preserve()).expect("normalizes");
    assert!(normalized.contains(r#""createdAt":0"#), "{normalized}");
    assert!(normalized.contains(r#""time":0"#), "{normalized}");
    assert!(normalized.contains(r#""time0":0"#), "{normalized}");
    assert!(normalized.contains(r#""dt":[0,0]"#), "{normalized}");
    assert!(normalized.contains(r#""durationMs":0"#), "{normalized}");
    // A fixed point: normalizing twice changes nothing.
    let twice = normalize::normalize_session_log(&normalized, &ctx("/w"), preserve())
        .expect("normalizes again");
    assert_eq!(normalized, twice);
}

#[test]
fn scrub_model_request_content_tokenizes_system_and_tools() {
    let raw = concat!(
        "{\"type\":\"session\",\"version\":4,\"id\":\"s\"}\n",
        "{\"type\":\"system/message\",\"data\":{\"message\":{\"content\":[",
        "{\"type\":\"text\",\"text\":\"  real prompt text  \"}]}}}\n",
        "{\"type\":\"request/header\",\"data\":{\"header\":{\"config\":{\"model\":\"m\"},\"tools\":[{\"name\":\"bash\"}]},\"reason\":\"initial\"}}\n",
    );
    let scrubbed = normalize::scrub_model_request_content(
        raw,
        ModelRequestScrub {
            system: true,
            tools: true,
        },
    )
    .expect("scrubs");
    assert!(
        scrubbed.contains(r#""text":"  {{system}}  ""#),
        "surrounding whitespace is retained: {scrubbed}"
    );
    assert!(scrubbed.contains(r#""tools":"{{tools}}""#), "{scrubbed}");
    // Idempotent, and lines without payloads pass through byte-for-byte.
    let twice = normalize::scrub_model_request_content(
        &scrubbed,
        ModelRequestScrub {
            system: true,
            tools: true,
        },
    )
    .expect("scrubs again");
    assert_eq!(scrubbed, twice);
}

#[test]
fn scrub_tool_schemas_retains_names_with_developer_messages() {
    let raw = concat!(
        "{\"type\":\"session\",\"version\":4,\"id\":\"s\"}\n",
        "{\"type\":\"developer/message\",\"data\":{\"message\":{\"content\":[]}}}\n",
        "{\"type\":\"request/header\",\"data\":{\"header\":{\"tools\":[{\"name\":\"bash\"},{\"name\":\"read\"}]}}}\n",
    );
    let scrubbed = normalize::scrub_model_request_content(
        raw,
        ModelRequestScrub {
            system: false,
            tools: true,
        },
    )
    .expect("scrubs");
    assert!(
        scrubbed.contains(r#""tools":["bash","read"]"#),
        "developer/message logs retain tool names: {scrubbed}"
    );
}

#[test]
fn identity_redaction_claims_typed_tokens_and_preserves_relationships() {
    let session = "11111111-2222-3333-4444-555555555555";
    let message_a = "aaaaaaaa-1111-2222-3333-444444444444";
    let message_b = "bbbbbbbb-1111-2222-3333-444444444444";
    let log = format!(
        concat!(
            "{{\"type\":\"session\",\"version\":4,\"id\":\"{session}\"}}\n",
            "{{\"type\":\"user/message\",\"data\":{{\"id\":\"{message_a}\",\"role\":\"user\",\"content\":[],\"source\":{{\"kind\":\"user\"}}}}}}\n",
            "{{\"type\":\"assistant/message\",\"data\":{{\"message\":{{\"id\":\"{message_b}\",\"role\":\"assistant\",\"content\":[],\"source\":{{\"kind\":\"model\"}}}},\"note\":\"see {message_a} and {{{{message:9}}}}\"}}}}\n",
        ),
        session = session,
        message_a = message_a,
        message_b = message_b,
    );
    let redacted = redact_session_snapshot_ids(&[log])
        .expect("redacts")
        .into_iter()
        .next()
        .expect("one log");
    assert!(
        redacted.contains(r#""id":"{{session:1}}""#),
        "the header id is claimed first: {redacted}"
    );
    assert!(redacted.contains(r#""id":"{{message:1}}""#), "{redacted}");
    assert!(redacted.contains(r#""id":"{{message:2}}""#), "{redacted}");
    assert!(
        redacted.contains("see {{message:1}} and {{message:9}}"),
        "embedded references follow the same binding, canonical tokens are preserved: {redacted}"
    );
}

#[test]
fn identity_redaction_reserves_canonical_ordinals() {
    let canonical = "{{message:3}}";
    let fresh = "cccccccc-1111-2222-3333-444444444444";
    let log = format!(
        concat!(
            "{{\"type\":\"session\",\"version\":4,\"id\":\"s\"}}\n",
            "{{\"type\":\"user/message\",\"data\":{{\"id\":\"{canonical}\",\"role\":\"user\",\"content\":[],\"source\":{{\"kind\":\"user\"}}}}}}\n",
            "{{\"type\":\"user/message\",\"data\":{{\"id\":\"{fresh}\",\"role\":\"user\",\"content\":[],\"source\":{{\"kind\":\"user\"}}}}}}\n",
        ),
        canonical = canonical,
        fresh = fresh,
    );
    let redacted = redact_session_snapshot_ids(&[log])
        .expect("redacts")
        .into_iter()
        .next()
        .expect("one log");
    assert!(
        redacted.contains(r#""id":"{{message:3}}""#),
        "the canonical token stays: {redacted}"
    );
    assert!(
        redacted.contains(r#""id":"{{message:4}}""#),
        "the fresh id takes the next free ordinal: {redacted}"
    );
}

#[test]
fn session_format_metadata_omits_version_and_tokenizes_delivery() {
    let raw = concat!(
        "{\"type\":\"session\",\"version\":4,\"id\":\"s\"}\n",
        "{\"type\":\"session-log-deepseek/delivery-accepted\",\"data\":{\"sessionFormatVersion\":4}}\n",
        "{\"type\":\"session-log-deepseek/delivery-accepted\",\"data\":{\"sessionFormatVersion\":3}}\n",
    );
    let normalized =
        normalize::normalize_session_format_metadata(raw, Some(4)).expect("normalizes");
    assert!(!normalized.contains(r#""version":4"#), "{normalized}");
    assert!(
        normalized.contains(r#""sessionFormatVersion":"{{sourceSessionFormatVersion}}""#),
        "{normalized}"
    );
    assert!(
        normalized.contains(r#""sessionFormatVersion":3"#),
        "other delivery generations keep their value: {normalized}"
    );
}

#[test]
fn committed_fixtures_are_normalization_fixed_points() {
    let Ok(root) = corpus::snapshots_root() else {
        eprintln!("SKIP committed_fixtures_are_normalization_fixed_points: no snapshot checkout");
        return;
    };
    let options = preserve();
    for spec in corpus::phase2_corpus() {
        let dir = corpus::scenario_dir(&root, &spec).expect("the scenario dir exists");
        for file in [spec.replay_input, spec.oracle] {
            let text = std::fs::read_to_string(dir.join(file)).expect("the fixture reads");
            let once = normalize::normalize_session_log(&text, &ctx(""), options)
                .unwrap_or_else(|error| panic!("{file}: {error}"));
            let twice = normalize::normalize_session_log(&once, &ctx(""), options)
                .unwrap_or_else(|error| panic!("{file}: {error}"));
            assert_eq!(once, twice, "{file}: normalizeSessionLog is a fixed point");
        }
    }
}

#[test]
fn snapshot_pipeline_projects_and_scrubs_committed_fixtures() {
    let Ok(root) = corpus::snapshots_root() else {
        eprintln!("SKIP snapshot_pipeline_projects_and_scrubs_committed_fixtures: no checkout");
        return;
    };
    let spec = corpus::phase2_corpus()
        .into_iter()
        .find(|spec| spec.name == "session-title-after-turn")
        .expect("the corpus carries session-title-after-turn");
    let dir = corpus::scenario_dir(&root, &spec).expect("the scenario dir exists");
    let text = std::fs::read_to_string(dir.join(spec.oracle)).expect("the oracle reads");
    let normalized = normalize::normalize_session_snapshots(
        std::slice::from_ref(&text),
        &ctx(""),
        CwdPathMode::Canonical,
        true,
    )
    .expect("normalizes")
    .into_iter()
    .next()
    .expect("one log");
    let header = normalized.lines().next().expect("a header line");
    assert!(
        !header.contains(r#""version""#),
        "the header generation is omitted: {header}"
    );
    assert!(
        !normalized.contains(r#""seq""#),
        "the persistence envelope is projected out"
    );
    assert!(
        normalized.contains(r#""{{system}}""#) && normalized.contains(r#""tools":"{{tools}}""#),
        "prompt text and tool schemas stay tokenized"
    );
}
