//! Shared replay harness for the golden-session gate (`fixtures/session`).
//!
//! A scenario run creates a JSONL-backed session in a scratch directory, logs
//! the three setup events, drives one `followup` turn through [`AgentLoop`]
//! with a replay provider and fixture tools, and compares the written log
//! against the golden file with placeholder/timestamp normalization.

// Each integration test binary uses its own subset of the helpers.
#![allow(dead_code)]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use dsh_llm::assistant_stream::expand_assistant_stream;
use dsh_llm::provider::{ChunkStream, LlmProvider, LlmProviderInfo, LlmRequest, PreparedLlmCall};
use dsh_llm::retry::{BackoffConfig, ResolvedRetryPolicy, RetryPolicyConfig, resolve_retry_policy};
use dsh_loop::driver::{AgentLoop, AgentOptions};
use dsh_loop::prompt::{
    AssembleInput, AssembledContext, PromptAssembly, RenderedSection, SystemPromptService,
};
use dsh_loop::session::LoopSession;
use dsh_loop::title::{FallbackTitleConfig, install_fallback_title};
use dsh_protocol::events::{
    ApprovalPolicy, ApprovalPolicyData, PermissionPresetData, SandboxMode, SandboxModeData,
    SessionEventKind,
};
use dsh_protocol::ids::{JobId, MessageId, SessionId, TimestampMs};
use dsh_protocol::llm::{
    AssistantStreamRecord, LlmCallConfig, LlmCallConfigAdapterDefaults, StreamChunk, ToolSchema,
};
use dsh_protocol::message::{ContentBlock, MessageSource, UserMessage, UserRole};
use dsh_protocol::session::SessionHeader;
use dsh_session::{CreateOptions, JsonlStore, SessionStore};
use dsh_tools::{Tool, ToolRegistry, ToolRunContext};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Root of the golden session fixtures.
pub fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("session")
}

fn fixture_dir(scenario: &str) -> PathBuf {
    fixtures_root().join(scenario)
}

/// The golden writer log of one scenario (v4 generation).
pub fn golden_lines(scenario: &str) -> Vec<Value> {
    let dir = fixture_dir(scenario);
    let writer = dir.join("writer.expected.jsonl");
    let path = if writer.exists() {
        writer
    } else {
        dir.join("session.v4.jsonl")
    };
    read_jsonl(&path)
}

/// The sidecar tool schemas (`tool-schemas.expected.json` of text-turn).
pub fn tool_schemas() -> Vec<ToolSchema> {
    let path = fixture_dir("text-turn").join("tool-schemas.expected.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let value: Value = serde_json::from_str(&raw).expect("tool schemas sidecar parses");
    serde_json::from_value(value["initial"].clone()).expect("initial tool schemas parse")
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("golden line parses"))
        .collect()
}

/// The recorded assistant streams of a golden log, expanded to raw chunks in
/// emission order (one entry per model call).
pub fn golden_streams(golden: &[Value]) -> Vec<Vec<StreamChunk>> {
    let mut streams = Vec::new();
    for line in golden {
        let kind = line["type"].as_str().unwrap_or("");
        if kind != "assistant/message" && kind != "assistant/attempt" {
            continue;
        }
        let records: Vec<AssistantStreamRecord> =
            serde_json::from_value(line["data"]["stream"].clone()).expect("stream records parse");
        let chunks = expand_assistant_stream(&records).expect("golden stream expands");
        streams.push(chunks.into_iter().map(|timed| timed.chunk).collect());
    }
    streams
}

/// The user prompt of a golden log (the first `agent/inbox/spliced` insert).
pub fn golden_prompt(scenario: &str, golden: &[Value]) -> UserMessage {
    let _ = scenario;
    for line in golden {
        if line["type"].as_str() != Some("agent/inbox/spliced") {
            continue;
        }
        let inserted = &line["data"]["inserted"];
        if let Some(first) = inserted.get(0) {
            let content: Vec<ContentBlock> =
                serde_json::from_value(first["content"].clone()).expect("prompt content parses");
            return UserMessage {
                role: UserRole::Expected,
                id: MessageId::new("replay-prompt"),
                content,
                source: MessageSource::User {
                    client_time_zone: None,
                    rpc_id: None,
                },
            };
        }
    }
    panic!("golden log has no inbox insert");
}

/// Replay provider: serves recorded chunk streams in call order.
pub struct ReplayProvider {
    info: LlmProviderInfo,
    retry_policy: ResolvedRetryPolicy,
    streams: Mutex<VecDeque<Vec<StreamChunk>>>,
}

impl ReplayProvider {
    /// A provider for the golden route with the fixture retry policy
    /// (`maxRetries` 2, 1ms backoff without jitter — the recorded policy).
    pub fn new(streams: Vec<Vec<StreamChunk>>) -> Self {
        let config = RetryPolicyConfig::Normal {
            max_retries: Some(2.0),
            retryable_codes: None,
            backoff: Some(BackoffConfig {
                initial_delay_ms: Some(1.0),
                max_delay_ms: Some(1.0),
                jitter_ratio: Some(0.0),
            }),
        };
        let retry_policy =
            resolve_retry_policy(Some(&config), "replay").expect("fixture retry policy resolves");
        Self {
            info: LlmProviderInfo {
                id: "deepseek-official".to_string(),
                name: "DeepSeek (replay)".to_string(),
            },
            retry_policy,
            streams: Mutex::new(streams.into()),
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for ReplayProvider {
    fn provider_info(&self) -> LlmProviderInfo {
        self.info.clone()
    }

    fn retry_policy(&self) -> &ResolvedRetryPolicy {
        &self.retry_policy
    }

    async fn prepare_call(
        &self,
        config: &LlmCallConfig,
        _cancel: CancellationToken,
    ) -> Result<PreparedLlmCall, dsh_llm::error::LlmError> {
        Ok(PreparedLlmCall::new(
            0,
            config.clone(),
            self.retry_policy.clone(),
            LlmCallConfigAdapterDefaults {
                reasoning_effort: None,
                max_tokens: None,
            },
            None,
        ))
    }

    fn stream(
        &self,
        _prepared: PreparedLlmCall,
        _request: LlmRequest,
        cancel: CancellationToken,
    ) -> ChunkStream {
        let chunks = self
            .streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
            .unwrap_or_else(|| panic!("replay provider exhausted its recorded streams"));
        let (tx, rx) = tokio::sync::mpsc::channel(chunks.len() + 1);
        let producer = tokio::spawn(async move {
            for chunk in chunks {
                if cancel.is_cancelled() {
                    let _ = tx
                        .send(Err(dsh_llm::error::LlmError::new(
                            "aborted",
                            dsh_llm::error::codes::ABORTED,
                        )))
                        .await;
                    return;
                }
                if tx.send(Ok(chunk)).await.is_err() {
                    return;
                }
            }
        });
        ChunkStream::new(rx, producer)
    }
}

fn schema_of(tools: &[ToolSchema], name: &str) -> ToolSchema {
    tools
        .iter()
        .find(|tool| tool.name == name)
        .unwrap_or_else(|| panic!("sidecar has no schema for {name}"))
        .clone()
}

/// The fixture `bash` tool: replays `echo …` and logs the job pair.
struct FixtureBash {
    schema: ToolSchema,
    session: LoopSession,
    cwd: String,
}

#[async_trait::async_trait]
impl Tool for FixtureBash {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        &self.schema.description
    }

    fn parameters(&self) -> &serde_json::Map<String, Value> {
        &self.schema.parameters
    }

    async fn execute(
        &self,
        args: &Value,
        ctx: &ToolRunContext<'_>,
    ) -> Result<Value, dsh_tools::ToolFailure> {
        let command = args["command"].as_str().unwrap_or("").to_string();
        let output = command
            .strip_prefix("echo ")
            .map(|text| format!("{text}\n"))
            .unwrap_or_default();
        let execution = ctx.execution();
        let tool_call = dsh_protocol::events::JobToolCall {
            call_id: execution.call_id().clone(),
            root_call_id: execution.root_call_id().clone(),
        };
        let job_id = JobId::new(format!("job-{}", execution.call_id().as_str()));
        let owner = self.session.id().await;
        self.session
            .append(
                SessionEventKind::JobRegistered(dsh_protocol::events::JobRegisteredData {
                    job_id: job_id.clone(),
                    owner: owner.clone(),
                    kind: "bash".to_string(),
                    label: command.clone(),
                    started_at: TimestampMs((self.session.clock())()),
                    tool_call: Some(tool_call.clone()),
                }),
                None,
                None,
            )
            .await
            .map_err(|error| dsh_tools::ToolFailure::new(error.to_string()))?;
        self.session
            .append(
                SessionEventKind::JobSettled(dsh_protocol::events::JobSettledData {
                    job_id,
                    owner,
                    kind: "bash".to_string(),
                    label: command,
                    started_at: TimestampMs((self.session.clock())()),
                    tool_call: Some(tool_call),
                    finished_at: TimestampMs((self.session.clock())()),
                    status: dsh_protocol::events::JobStatus::Completed,
                    cause: dsh_protocol::events::JobCause::Producer,
                    producer_reported: true,
                    detail: Some("exit code: 0".to_string()),
                }),
                None,
                None,
            )
            .await
            .map_err(|error| dsh_tools::ToolFailure::new(error.to_string()))?;
        Ok(json!({ "output": output }))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: value["output"].as_str().unwrap_or("").to_string(),
        }]
    }

    fn presentation_meta(&self, _args: &Value, _value: &Value) -> Option<Value> {
        Some(json!({ "cwd": self.cwd }))
    }
}

/// The fixture `read` tool: reads one file from the scenario workspace.
struct FixtureRead {
    schema: ToolSchema,
    cwd: String,
}

#[async_trait::async_trait]
impl Tool for FixtureRead {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        &self.schema.description
    }

    fn parameters(&self) -> &serde_json::Map<String, Value> {
        &self.schema.parameters
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(
        &self,
        args: &Value,
        _ctx: &ToolRunContext<'_>,
    ) -> Result<Value, dsh_tools::ToolFailure> {
        let file_path = args["file_path"].as_str().unwrap_or("");
        let full = Path::new(&self.cwd).join(file_path);
        let text = std::fs::read_to_string(&full)
            .map_err(|error| dsh_tools::ToolFailure::new(format!("read {file_path}: {error}")))?;
        let lines: Vec<Value> = text
            .lines()
            .enumerate()
            .map(|(index, line)| json!({ "number": index + 1, "text": line }))
            .collect();
        Ok(json!({
            "path": full.to_string_lossy(),
            "lines": lines,
        }))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let path = value["path"].as_str().unwrap_or("");
        let lines = value["lines"].as_array().cloned().unwrap_or_default();
        let body = lines
            .iter()
            .map(|line| {
                format!(
                    "{}: {}",
                    line["number"],
                    line["text"].as_str().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        vec![ContentBlock::Text {
            text: format!(
                "<path>{path}</path>\n<type>file</type>\n<content>\n{body}\n\n(End of file - total {} lines)\n</content>",
                lines.len()
            ),
        }]
    }

    fn presentation_meta(&self, _args: &Value, value: &Value) -> Option<Value> {
        let lines = value["lines"].as_array().cloned().unwrap_or_default();
        Some(json!({
            "path": value["path"].as_str().unwrap_or(""),
            "offset": 1,
            "lines": lines,
            "totalLines": lines.len(),
        }))
    }
}

/// The fixed prompt assembly of the golden corpus: the 15 instruction
/// sections of `system-prompt.expected.md` and the 4 runtime-context
/// contributions of the golden trace.
struct FixtureAssembly {
    sections: Vec<RenderedSection>,
    contexts: Vec<AssembledContext>,
    tools: Vec<ToolSchema>,
}

impl PromptAssembly for FixtureAssembly {
    fn sections(&self) -> &[RenderedSection] {
        &self.sections
    }

    fn contexts(&self) -> &[AssembledContext] {
        &self.contexts
    }

    fn tools(&self) -> &[ToolSchema] {
        &self.tools
    }
}

/// Prompt seam returning the fixture assembly unchanged.
pub struct FixturePrompt {
    assembly: Arc<FixtureAssembly>,
}

#[async_trait::async_trait]
impl SystemPromptService for FixturePrompt {
    async fn assemble(
        &self,
        _input: &AssembleInput,
    ) -> Result<Arc<dyn PromptAssembly>, dsh_loop::LoopError> {
        Ok(self.assembly.clone())
    }
}

/// Section names and orders of the golden `system/message`.
const SECTION_ORDER: &[(&str, f64)] = &[
    ("harness:identity", -1000.0),
    ("deployment:persona-prefix", 0.0),
    ("tool:bash", 1000.0),
    ("tool:read", 1100.0),
    ("tool:write", 1200.0),
    ("tool:edit", 1300.0),
    ("tool:apply_patch", 1350.0),
    ("tool:glob", 1400.0),
    ("tool:grep", 1500.0),
    ("tool:jobs", 1600.0),
    ("tool:web_search", 2000.0),
    ("tool:web_fetch", 2100.0),
    ("tool:goal", 2400.0),
    ("tool:workflow", 2600.0),
    ("tool:subagent", 2800.0),
];

impl FixturePrompt {
    /// Build the fixture prompt for one workspace directory.
    pub fn new(cwd: &str) -> Self {
        let md_path = fixture_dir("text-turn").join("system-prompt.expected.md");
        let markdown = std::fs::read_to_string(&md_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", md_path.display()));
        let mut paragraphs: Vec<&str> = markdown.trim_end().split("\n\n").collect();
        assert_eq!(
            paragraphs.len(),
            17,
            "system-prompt.expected.md keeps 17 paragraphs for 15 sections"
        );
        // The golden pins the joined prompt only; the last section carries the
        // three closing paragraphs.
        let tail = paragraphs.split_off(13);
        let mut texts: Vec<String> = paragraphs.iter().map(|text| text.to_string()).collect();
        texts.push(tail[0].to_string());
        texts.push(tail[1..].join("\n\n"));
        let sections = SECTION_ORDER
            .iter()
            .zip(texts)
            .map(|((name, order), text)| RenderedSection::Active {
                name: name.to_string(),
                order: *order,
                text,
                replacement: None,
                complete: false,
            })
            .collect();
        let contexts = vec![
            AssembledContext {
                name: "working-directory:current".to_string(),
                text: format!("Current working directory: \"{cwd}\"."),
            },
            AssembledContext {
                name: "sandbox:policy".to_string(),
                text: "Current DSH file policy: danger-full-access. The DSH file sandbox does not \
                       restrict file modifications by available operations."
                    .to_string(),
            },
            AssembledContext {
                name: "approval:policy".to_string(),
                text: "Approval prompts are disabled in this session: actions that require \
                       approval are rejected automatically — do not request sandbox escalation \
                       (do not set `sandbox_permissions`)."
                    .to_string(),
            },
            AssembledContext {
                name: "subagent:identity".to_string(),
                text: "You are the root agent. Your name is \"lead\".\n\nTo message other agents, \
                       use send_message({ agent: \"<agent-name>\", message: \"...\" }).\nUse \
                       list_agents({}) to find your collaborator agents and their names."
                    .to_string(),
            },
        ];
        Self {
            assembly: Arc::new(FixtureAssembly {
                sections,
                contexts,
                tools: tool_schemas(),
            }),
        }
    }
}

/// The outcome of one replayed scenario.
pub struct ScenarioRun {
    /// Physical log lines, parsed.
    pub lines: Vec<Value>,
    /// The scenario workspace path (the `{{cwd}}` substitution).
    pub cwd: String,
}

/// Drive one golden scenario through the loop and return its written log.
pub async fn run_scenario(scenario: &str) -> ScenarioRun {
    let golden = golden_lines(scenario);
    let streams = golden_streams(&golden);
    let prompt_message = golden_prompt(scenario, &golden);

    let scratch = tempfile::tempdir().expect("scratch dir");
    let workspace = scratch.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::write(workspace.join("a.txt"), "alpha\n").expect("a.txt");
    std::fs::write(workspace.join("b.txt"), "beta\n").expect("b.txt");
    let cwd = workspace.to_string_lossy().replace('\\', "/");

    let store = JsonlStore::new(scratch.path().join("sessions"));
    let header = SessionHeader {
        record_type: dsh_protocol::session::SessionHeaderType::Expected,
        version: 4,
        id: SessionId::new(format!("replay-{scenario}")),
        created_at: TimestampMs(0),
        cwd: Some(cwd.clone()),
        parent_session: None,
        is_seeded: false,
        origin: None,
        delegation_depth: 0,
        agent_preset: None,
    };
    let handle = store
        .create(&header, CreateOptions::default())
        .await
        .expect("create session");
    let session = LoopSession::from_handle(handle, Arc::new(|| 0), None)
        .await
        .expect("open loop session");

    session
        .append(
            SessionEventKind::PermissionPreset(PermissionPresetData {
                preset: "danger-full-access".to_string(),
            }),
            None,
            None,
        )
        .await
        .expect("permission/preset");
    session
        .append(
            SessionEventKind::SandboxMode(SandboxModeData {
                mode: SandboxMode::DangerFullAccess,
                source: None,
            }),
            None,
            None,
        )
        .await
        .expect("sandbox/mode");
    session
        .append(
            SessionEventKind::ApprovalPolicy(ApprovalPolicyData {
                policy: ApprovalPolicy::Never,
                source: None,
            }),
            None,
            None,
        )
        .await
        .expect("approval/policy");

    let _title_guard = install_fallback_title(&session, FallbackTitleConfig::default());

    let tools = tool_schemas();
    let registry = ToolRegistry::new();
    let _bash_registration = registry
        .register(
            None,
            Arc::new(FixtureBash {
                schema: schema_of(&tools, "bash"),
                session: session.clone(),
                cwd: cwd.clone(),
            }),
        )
        .expect("register bash");
    let _read_registration = registry
        .register(
            None,
            Arc::new(FixtureRead {
                schema: schema_of(&tools, "read"),
                cwd: cwd.clone(),
            }),
        )
        .expect("register read");

    let agent_loop = AgentLoop::new(registry, Arc::new(FixturePrompt::new(&cwd)))
        .with_provider(Arc::new(ReplayProvider::new(streams)));
    let agent = agent_loop
        .create(
            session.clone(),
            AgentOptions {
                provider: Some("deepseek-official".to_string()),
                model: Some("deepseek-v4-flash".to_string()),
                reasoning_effort: None,
                max_tokens: None,
            },
        )
        .await
        .expect("create agent");
    agent.followup(prompt_message).await.expect("followup");
    agent.when_idle().await;
    agent.shutdown().await.expect("shutdown");

    let log = find_log(scratch.path());
    let lines = read_jsonl(&log);
    ScenarioRun { lines, cwd }
}

fn find_log(root: &Path) -> PathBuf {
    for entry in walk(root) {
        if entry.file_name() == Some(std::ffi::OsStr::new("session.v4.jsonl")) {
            return entry;
        }
    }
    panic!("no session.v4.jsonl under {}", root.display());
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// Compare one replayed log with the golden lines.
///
/// Normalization: actual top-level `seq`/`time` are dropped; timestamp keys
/// (`time`, `time0`, `createdAt`, `startedAt`, `finishedAt`, `acceptedAt`)
/// compare by presence; `dt` arrays compare by length; numbers compare as
/// f64 (serde_json prints integral f64 with a fraction). Golden placeholders:
/// `{{cwd}}` (also embedded), `{{tools}}` (the sidecar `initial` list),
/// `{{system}}` (any text), and consistent `{{name:N}}` captures.
pub fn assert_golden(scenario: &str, run: &ScenarioRun) {
    let golden = golden_lines(scenario);
    let tools = tool_schemas();
    let tools_value = serde_json::to_value(&tools).expect("tools serialize");
    let mut bindings: HashMap<String, Value> = HashMap::new();
    assert_eq!(
        golden.len(),
        run.lines.len(),
        "{scenario}: line count differs\ngolden: {}\nactual: {}",
        golden.len(),
        run.lines.len(),
    );
    for (index, (expected, actual)) in golden.iter().zip(run.lines.iter()).enumerate() {
        assert_eq!(
            expected["type"],
            actual["type"],
            "{scenario}: event type at line {}, actual {actual}",
            index + 1,
        );
        let mut actual = actual.clone();
        if let Some(object) = actual.as_object_mut() {
            object.remove("seq");
            object.remove("time");
        }
        compare(
            expected,
            &actual,
            &run.cwd,
            &tools_value,
            &mut bindings,
            &format!("line {}", index + 1),
        );
    }
}

const TIME_KEYS: &[&str] = &[
    "time",
    "time0",
    "createdAt",
    "startedAt",
    "finishedAt",
    "acceptedAt",
];

fn compare(
    expected: &Value,
    actual: &Value,
    cwd: &str,
    tools: &Value,
    bindings: &mut HashMap<String, Value>,
    path: &str,
) {
    if let Some(text) = expected.as_str() {
        if text == "{{tools}}" {
            assert_eq!(actual, tools, "{path}: tools header differs");
            return;
        }
        if text == "{{system}}" {
            assert!(actual.is_string(), "{path}: expected a system text block");
            return;
        }
        if is_capture(text) {
            match bindings.get(text) {
                Some(bound) => assert_eq!(bound, actual, "{path}: placeholder {text} rebound"),
                None => {
                    bindings.insert(text.to_string(), actual.clone());
                }
            }
            return;
        }
        if text.contains("{{cwd}}") {
            let substituted = text.replace("{{cwd}}", cwd);
            assert_eq!(
                actual.as_str(),
                Some(substituted.as_str()),
                "{path}: cwd-substituted text differs"
            );
            return;
        }
    }
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            for key in expected.keys() {
                let Some(actual_value) = actual.get(key) else {
                    panic!("{path}: missing key {key} (expected {expected:?})");
                };
                if TIME_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if key == "dt" {
                    let left = expected[key].as_array().map(Vec::len).unwrap_or(0);
                    let right = actual_value.as_array().map(Vec::len).unwrap_or(0);
                    assert_eq!(left, right, "{path}: dt length differs");
                    continue;
                }
                compare(
                    &expected[key],
                    actual_value,
                    cwd,
                    tools,
                    bindings,
                    &format!("{path}.{key}"),
                );
            }
            for key in actual.keys() {
                assert!(
                    expected.contains_key(key),
                    "{path}: unexpected key {key} (actual {})",
                    actual[key]
                );
            }
        }
        (Value::Array(expected), Value::Array(actual)) => {
            assert_eq!(
                expected.len(),
                actual.len(),
                "{path}: array length differs\nexpected: {expected:?}\nactual: {actual:?}"
            );
            for (index, (left, right)) in expected.iter().zip(actual.iter()).enumerate() {
                compare(
                    left,
                    right,
                    cwd,
                    tools,
                    bindings,
                    &format!("{path}[{index}]"),
                );
            }
        }
        (Value::Number(left), Value::Number(right)) => {
            assert_eq!(
                left.as_f64(),
                right.as_f64(),
                "{path}: number differs ({left} vs {right})"
            );
        }
        _ => assert_eq!(expected, actual, "{path}: values differ"),
    }
}

fn is_capture(text: &str) -> bool {
    let Some(inner) = text
        .strip_prefix("{{")
        .and_then(|rest| rest.strip_suffix("}}"))
    else {
        return false;
    };
    let Some((name, index)) = inner.split_once(':') else {
        return false;
    };
    !name.is_empty()
        && name.chars().all(|ch| ch.is_ascii_lowercase())
        && index.parse::<u64>().is_ok()
}
