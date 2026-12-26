//! The program root shared by local and SSH profiles. Bindings use the same frozen tool step,
//! policy pipeline, session journal, and deferred context as native calls.

use std::time::Duration;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use crate::working_directory::WorkspaceFiles;
use async_trait::async_trait;
use dsh_loop::LoopSession;
#[cfg(target_os = "linux")]
use dsh_protocol::events::SandboxMode;
use dsh_protocol::{
    events::{SessionEventKind, ToolError, ToolPtcDispatchData, ToolPtcDispatchStartData},
    ids::{MessageId, ToolCallId},
    message::{ContentBlock, MessageSource, UserMessage, UserRole},
    ptc::{BindingErrorClass, Namespace, ProgramFormat},
};
use dsh_remote::ssh::{
    HelperConnection,
    ptc::{
        BindingCall, BindingError, NodeError, NodeEvaluation, NodeLaunch, NodeOutcome, NodeRuntime,
    },
};
use dsh_tools::{
    CancelToken, RUN_CODE_NAME, ScopeId, Tool, ToolExecutionInput, ToolFailure, ToolPipeline,
    ToolRegistry, ToolRunContext, ToolStep, project_tool_schema,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const DEFAULT_TIMEOUT: u64 = 120_000;
const MAX_TIMEOUT: u64 = 600_000;
const OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MESSAGE_BYTES: usize = 128 * 1024 * 1024;
const CALLS_PER_MINUTE: usize = 1024;

/// Operator-selected Node runtime in the execution environment.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PtcConfig {
    pub executable: String,
    pub bootstrap: String,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default)]
    pub script_persistence: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    #[default]
    PerCall,
    PersistentInMemory,
    VmScript,
}

impl PtcConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if [&self.executable, &self.bootstrap]
            .iter()
            .any(|path| !path.starts_with('/') || path.contains('\0'))
        {
            return Err("PTC requires absolute Node and bootstrap paths");
        }
        if self.script_persistence && self.execution_mode != ExecutionMode::VmScript {
            return Err("PTC scriptPersistence requires executionMode = vm-script");
        }
        Ok(())
    }

    fn format(&self) -> ProgramFormat {
        match self.execution_mode {
            ExecutionMode::PerCall => ProgramFormat::FunctionBody,
            ExecutionMode::PersistentInMemory => ProgramFormat::Repl,
            ExecutionMode::VmScript => ProgramFormat::Script,
        }
    }

    fn retained(&self) -> bool {
        self.execution_mode == ExecutionMode::PersistentInMemory || self.script_persistence
    }

    fn syntax(&self) -> &'static str {
        match self.execution_mode {
            ExecutionMode::PerCall => "An async TypeScript function body with await and return.",
            ExecutionMode::PersistentInMemory => {
                "TypeScript REPL statements with an optional final expression. Use await at the top level."
            }
            ExecutionMode::VmScript => {
                "TypeScript script statements with an optional final expression. Use await at the top level."
            }
        }
    }
}

pub(crate) enum ProgramWorld {
    Ssh(Arc<HelperConnection>),
    #[cfg(target_os = "linux")]
    Local {
        workspace: Arc<WorkspaceFiles>,
        mode: SandboxMode,
    },
}

#[derive(Default)]
pub(crate) struct PtcWorkers {
    scopes: Mutex<HashMap<ScopeId, Arc<tokio::sync::Mutex<ProgramRuntime>>>>,
}

impl PtcWorkers {
    pub(crate) fn bind(&self, scope: ScopeId, mut tool: ProgramTool) -> Arc<dyn Tool> {
        if tool.launch.retained() {
            let mut scopes = self
                .scopes
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            tool.worker = Some(
                scopes
                    .entry(scope)
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(ProgramRuntime::new(true))))
                    .clone(),
            );
        }
        Arc::new(tool)
    }

    pub(crate) async fn close(&self, scope: ScopeId) -> Result<(), NodeError> {
        let worker = self
            .scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&scope)
            .cloned();
        if let Some(worker) = worker {
            worker.lock().await.close().await?;
            self.scopes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&scope);
        }
        Ok(())
    }
}

struct ProgramRuntime {
    node: NodeRuntime,
    #[cfg(target_os = "linux")]
    local: Option<LocalHelper>,
}

#[cfg(target_os = "linux")]
struct LocalHelper {
    workspace: Arc<WorkspaceFiles>,
    mode: SandboxMode,
    connection: Arc<HelperConnection>,
}

impl ProgramRuntime {
    fn new(retained: bool) -> Self {
        Self {
            node: NodeRuntime::new(retained),
            #[cfg(target_os = "linux")]
            local: None,
        }
    }

    async fn run<F, Fut>(
        &mut self,
        world: &ProgramWorld,
        launch: NodeLaunch<'_>,
        mut evaluation: NodeEvaluation<'_>,
        cancel: &CancelToken,
        deadline: tokio::time::Instant,
        invoke: F,
    ) -> Result<NodeOutcome, NodeError>
    where
        F: FnMut(BindingCall) -> Fut,
        Fut: Future<Output = Result<Value, BindingError>>,
    {
        let helper = match world {
            ProgramWorld::Ssh(helper) => helper.clone(),
            #[cfg(target_os = "linux")]
            ProgramWorld::Local { workspace, mode } => {
                self.local_helper(workspace, *mode, cancel, deadline)
                    .await?
            }
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(NodeError::Timeout);
        }
        evaluation.timeout_ms = (remaining.as_millis() as u64).max(1);
        self.node
            .evaluate(helper, launch, evaluation, cancel, invoke)
            .await
    }

    #[cfg(target_os = "linux")]
    async fn local_helper(
        &mut self,
        workspace: &Arc<WorkspaceFiles>,
        mode: SandboxMode,
        cancel: &CancelToken,
        deadline: tokio::time::Instant,
    ) -> Result<Arc<HelperConnection>, NodeError> {
        if let Some(existing) = &self.local {
            if Arc::ptr_eq(&existing.workspace, workspace) && existing.mode == mode {
                return Ok(existing.connection.clone());
            }
            self.close().await?;
        }
        let root = workspace
            .canonical_root()
            .to_str()
            .ok_or_else(|| NodeError::Host("the PTC workspace path must be UTF-8".into()))?;
        let directory = workspace
            .file_tools()
            .workspace_directory()
            .try_clone()
            .map_err(|error| NodeError::Host(error.to_string()))?
            .into_std_file();
        let connection = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(NodeError::Cancelled),
            result = tokio::time::timeout_at(
                deadline,
                HelperConnection::connect_local(directory, root, mode),
            ) => result.map_err(|_| NodeError::Timeout)?.map_err(NodeError::from),
        }?;
        let connection = Arc::new(connection);
        self.local = Some(LocalHelper {
            workspace: workspace.clone(),
            mode,
            connection: connection.clone(),
        });
        Ok(connection)
    }

    async fn close(&mut self) -> Result<(), NodeError> {
        self.node.close().await?;
        #[cfg(target_os = "linux")]
        if let Some(local) = &self.local {
            local
                .connection
                .close()
                .await
                .map_err(|source| NodeError::Cleanup {
                    source,
                    evaluation: None,
                })?;
            self.local = None;
        }
        Ok(())
    }
}

pub(crate) struct ProgramTool {
    world: ProgramWorld,
    launch: PtcConfig,
    cwd: String,
    session: LoopSession,
    registry: ToolRegistry,
    parameters: Map<String, Value>,
    worker: Option<Arc<tokio::sync::Mutex<ProgramRuntime>>>,
}

impl ProgramTool {
    pub(crate) fn new(
        world: ProgramWorld,
        launch: PtcConfig,
        cwd: String,
        session: LoopSession,
        registry: ToolRegistry,
    ) -> Self {
        let syntax = launch.syntax();
        Self {
            world,
            worker: None,
            launch,
            cwd,
            session,
            registry,
            parameters: Map::from_iter([
                ("type".into(), json!("object")),
                (
                    "properties".into(),
                    json!({
                        "code":{"type":"string","description": syntax},
                        "description":{"type":"string","description":"A short summary of the program."},
                        "timeoutMs":{"type":"number","exclusiveMinimum":0,"description":
                            "Positive elapsed milliseconds. Defaults to 120000 and is capped at 600000."},
                    }),
                ),
                ("required".into(), json!(["code", "description"])),
                ("additionalProperties".into(), json!(false)),
            ]),
        }
    }

    async fn dispatch(
        &self,
        context: &ToolRunContext<'_>,
        step: &Arc<ToolStep>,
        sequence: usize,
        binding: BindingCall,
    ) -> Result<Value, BindingError> {
        let outer = context.execution();
        let data = ToolPtcDispatchStartData {
            root_call_id: outer.root_call_id().clone(),
            parent_call_id: outer.call_id().clone(),
            sub_call_id: ToolCallId::new(format!("{}:ptc:{sequence}", outer.call_id())),
            name: binding.name,
            arguments: binding.arguments,
        };
        self.session
            .append(
                SessionEventKind::ToolPtcDispatchStart(data.clone()),
                None,
                None,
            )
            .await
            .map_err(|error| BindingError::Host(error.to_string()))?;
        let result = ToolPipeline::new(&self.registry)
            .run(ToolExecutionInput {
                call_id: data.sub_call_id.clone(),
                root_call_id: Some(data.root_call_id.clone()),
                name: data.name.clone(),
                arguments: data.arguments.clone(),
                agent: Some(step.scope()),
                tool_step: Some(step.clone()),
                cancel: binding.cancel,
            })
            .await;
        self.session
            .append(
                SessionEventKind::ToolPtcDispatch(ToolPtcDispatchData {
                    root_call_id: data.root_call_id,
                    parent_call_id: data.parent_call_id,
                    sub_call_id: data.sub_call_id,
                    name: data.name,
                    arguments: data.arguments,
                    is_error: result.is_error(),
                    content: result.content().to_vec(),
                    meta: result.meta().cloned(),
                    error: result.error_info().cloned(),
                }),
                None,
                None,
            )
            .await
            .map_err(|error| BindingError::Host(error.to_string()))?;
        if !result.is_error() {
            let images = result
                .content()
                .iter()
                .filter(|block| matches!(block, ContentBlock::Image { .. }))
                .cloned()
                .collect::<Vec<_>>();
            if !images.is_empty() {
                context.defer_context(UserMessage {
                    role: UserRole::Expected,
                    id: MessageId::new(format!("ptc-image-{}", uuid::Uuid::new_v4())),
                    content: images,
                    source: MessageSource::Unknown(json!({"kind":"ptc-mode"})),
                });
            }
        }
        for context_message in result.additional_contexts() {
            context.defer_context(context_message.clone());
        }
        if result.concludes_turn() {
            context.conclude_turn();
        }
        match result {
            dsh_tools::ToolExecutionResult::Success(result) => Ok(result.value),
            dsh_tools::ToolExecutionResult::Failure(result) => {
                Err(BindingError::Rejected(result.error.message))
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Arguments {
    code: String,
    description: String,
    timeout_ms: Option<f64>,
}

#[async_trait]
impl Tool for ProgramTool {
    fn name(&self) -> &str {
        RUN_CODE_NAME
    }

    fn description(&self) -> &str {
        "Run an async TypeScript program with the tools available to this session."
    }

    fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    async fn execute(&self, args: &Value, ctx: &ToolRunContext<'_>) -> Result<Value, ToolFailure> {
        let args: Arguments = serde_json::from_value(args.clone())
            .map_err(|error| ToolFailure::new(format!("invalid run_code arguments: {error}")))?;
        if args.description.trim().is_empty() {
            return Err(ToolFailure::new("run_code description must not be empty"));
        }
        if args
            .timeout_ms
            .is_some_and(|ms| !ms.is_finite() || ms <= 0.0)
        {
            return Err(ToolFailure::new(
                "timeoutMs must be a positive finite number",
            ));
        }
        let timeout_ms = args.timeout_ms.map_or(DEFAULT_TIMEOUT, |ms| {
            ms.ceil().min(MAX_TIMEOUT as f64) as u64
        });
        let step = ctx
            .execution()
            .tool_step()
            .ok_or_else(|| ToolFailure::new("run_code requires a model step"))?;
        let tools = step
            .program_bindings()
            .ok_or_else(|| ToolFailure::new("run_code requires a program step"))?;
        let namespace = Namespace {
            global: "tools".into(),
            names: tools.iter().map(|tool| tool.name().into()).collect(),
            error_class: Some(BindingErrorClass {
                name: "ToolCallError".into(),
                member_name_property: "toolName".into(),
            }),
        };
        let launch = NodeLaunch {
            executable: &self.launch.executable,
            bootstrap: &self.launch.bootstrap,
        };
        let evaluation = NodeEvaluation {
            code: &args.code,
            cwd: &self.cwd,
            format: self.launch.format(),
            namespaces: &[namespace],
            timeout_ms,
            message_bytes: MESSAGE_BYTES,
            output_bytes: OUTPUT_BYTES,
            call_budget: (timeout_ms as usize * CALLS_PER_MINUTE) / 60_000,
        };
        let cancel = ctx.cancel_token();
        let mut sequence = 0;
        let mut invoke = |binding| {
            sequence += 1;
            self.dispatch(ctx, step, sequence, binding)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let outcome = if let Some(worker) = &self.worker {
            let mut worker = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(NodeError::Cancelled),
                result = tokio::time::timeout_at(deadline, worker.lock()) => {
                    result.map_err(|_| NodeError::Timeout)
                }
            }
            .map_err(tool_failure)?;
            worker
                .run(
                    &self.world,
                    launch,
                    evaluation,
                    cancel,
                    deadline,
                    &mut invoke,
                )
                .await
        } else {
            let mut worker = ProgramRuntime::new(false);
            let outcome = worker
                .run(
                    &self.world,
                    launch,
                    evaluation,
                    cancel,
                    deadline,
                    &mut invoke,
                )
                .await;
            match worker.close().await {
                Err(NodeError::Cleanup { source, .. }) => Err(NodeError::Cleanup {
                    source,
                    evaluation: outcome.err().map(Box::new),
                }),
                Err(error) => Err(error),
                Ok(()) => outcome,
            }
        };
        let output = outcome.map_err(tool_failure)?;
        let result = output
            .completion
            .map_err(|error| program_failure(error.message))?;
        let mut value = Map::from_iter([("logs".into(), json!(output.logs))]);
        if let Some(result) = result {
            value.insert("result".into(), result);
        }
        Ok(Value::Object(value))
    }

    fn render(&self, _args: &Value, value: &Value) -> Vec<ContentBlock> {
        let logs = value["logs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        let mut text = logs.collect::<Vec<_>>().join("\n");
        if let Some(result) = value.get("result") {
            if !text.is_empty() {
                text.push('\n');
            }
            if let Some(string) = result.as_str() {
                text.push_str(string);
            } else {
                render_json(result, &mut text, 0);
            }
        }
        if text.is_empty() {
            text = "(run_code completed with no output)".into();
        }
        vec![ContentBlock::Text { text }]
    }
}

/// Render useful indentation without multiplying large nested output by depth.
fn render_json(value: &Value, output: &mut String, depth: usize) {
    if depth < 5 {
        let indent = "  ".repeat(depth + 1);
        match value {
            Value::Array(values) if !values.is_empty() => {
                output.push_str("[\n");
                for (index, child) in values.iter().enumerate() {
                    if index != 0 {
                        output.push_str(",\n");
                    }
                    output.push_str(&indent);
                    render_json(child, output, depth + 1);
                }
                output.push('\n');
                output.push_str(&indent[..depth * 2]);
                output.push(']');
                return;
            }
            Value::Object(entries) if !entries.is_empty() => {
                output.push_str("{\n");
                for (index, (key, child)) in entries.iter().enumerate() {
                    if index != 0 {
                        output.push_str(",\n");
                    }
                    output.push_str(&indent);
                    output.push_str(&Value::String(key.clone()).to_string());
                    output.push_str(": ");
                    render_json(child, output, depth + 1);
                }
                output.push('\n');
                output.push_str(&indent[..depth * 2]);
                output.push('}');
                return;
            }
            _ => {}
        }
    }
    output.push_str(&value.to_string());
}

fn tool_failure(error: NodeError) -> ToolFailure {
    match error {
        NodeError::Cancelled => ToolFailure::aborted(),
        error => program_failure(error.to_string()),
    }
}

fn program_failure(message: String) -> ToolFailure {
    ToolFailure::with_info(
        message,
        ToolError {
            name: "CodeRunError".into(),
            code: "CODE_RUN_FAILED".into(),
            reason: None,
        },
    )
}

pub(crate) fn guidance(
    config: &PtcConfig,
    bindings: &[Arc<dyn Tool>],
) -> Result<String, serde_json::Error> {
    let schemas = bindings
        .iter()
        .map(|tool| project_tool_schema(tool.as_ref()))
        .collect::<Vec<_>>();
    let lifetime = if config.retained() {
        "Variables can be reused by this agent until its worker is stopped, including on an \
         in-flight timeout or cancellation. Variables start empty after restarting the agent."
    } else {
        "Every run starts fresh."
    };
    Ok(format!(
        "Call run_code with code and a short description. {} {lifetime} \
         Call a binding as await tools.name(arguments). A failed call throws ToolCallError \
         with toolName and message. Await each operation before completing. Use console.log \
         or produce a JSON value to show results. Available bindings and their parameter schemas:\n{}",
        config.syntax(),
        serde_json::to_string(&schemas)?
    ))
}
