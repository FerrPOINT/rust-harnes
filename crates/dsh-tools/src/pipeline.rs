//! The guarded execution pipeline (`ToolExecutionPipeline`).
//!
//! Port of `packages/core/tools/src/pipeline.ts`: prepare/dispatch/complete
//! staging, the pre-execute/execute/post-execute waterfalls, the approval
//! seam, and the cancellation outcome rules. A scheduler may stage calls with
//! [`ToolPipeline::prepare`] and drive them itself; [`ToolPipeline::run`] is
//! the single-call composition.
//!
//! Cancellation is cooperative: the caller-owned [`CancelToken`] is checked at
//! every stage boundary, a started body settles before its outcome is
//! replaced, and the canonical outcomes are `ABORTED` (body invoked) and
//! `ABORTED_BEFORE_DISPATCH` (body never invoked).
//!
//! Deliberately not ported (see the crate README): wrapper signal replacement
//! and fusing, the PTC `parent`/`schema` input fields and environment
//! resolution, output-schema validation (tools validate their own arguments;
//! `render` is total), and hook error containment — a panicking hook
//! propagates; only `tools/result` observer failures are contained.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use dsh_protocol::events::{ApprovalOutcome, ToolError as ToolErrorInfo};
use dsh_protocol::ids::ToolCallId;
use dsh_protocol::message::{ContentBlock, UserMessage};
use serde_json::Value;

use crate::cancel::CancelToken;
use crate::error::{
    ABORT_ERROR_NAME, APPROVAL_CANCELLED, APPROVAL_ERROR_NAME, APPROVAL_REJECTED,
    APPROVAL_UNAVAILABLE, RUN_CODE_NAME, RegistryError, TOOL_ABORTED, ToolFailure,
};
use crate::hooks::{
    BoxFuture, ExecuteNext, PostExecuteNext, PostReplacement, PostToolDecision, PreExecuteNext,
    PreToolDecision,
};
use crate::registry::ToolRegistry;
use crate::result::{
    ToolExecutionFailure, ToolExecutionResult, ToolExecutionSuccess, failure_message_from_content,
};
use crate::scope::ScopeId;
use crate::step::ToolStep;
use crate::tool::Tool;

/// Opaque executor-assigned identity of one pending call
/// (`ToolExecutionToken`); permits correlation without exposing mutable
/// execution state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExecutionToken(u64);

impl ExecutionToken {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The raw numeric id (for diagnostics only).
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// Parsed input to the invocation pipeline (`ToolExecutionInput`).
///
/// The pipeline adds its own [`ExecutionToken`]; callers do not choose it.
/// `schema`/`parent` (PTC inner calls) are not ported.
#[derive(Debug)]
pub struct ToolExecutionInput {
    /// Tool call id assigned by the caller.
    pub call_id: ToolCallId,
    /// Root model-requested call owning this execution tree; `None` for a
    /// root execution (the call id becomes the root).
    pub root_call_id: Option<ToolCallId>,
    /// Called tool name.
    pub name: String,
    /// Parsed arguments as the model produced them (lossless JSON; the tool
    /// validates its own schema).
    pub arguments: Value,
    /// The scope on whose behalf the call runs (an agent scope), or `None`
    /// for a standalone call.
    pub agent: Option<ScopeId>,
    /// Model step whose declarations admit this call; a call outside a model
    /// step omits it and resolves the registry's current entries.
    pub tool_step: Option<Arc<ToolStep>>,
    /// Required caller-owned cancellation for this invocation.
    pub cancel: CancelToken,
}

impl ToolExecutionInput {
    /// A root, agent-less, uncancelled call with fresh cancellation state;
    /// set the remaining fields as needed.
    pub fn new(call_id: ToolCallId, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            call_id,
            root_call_id: None,
            name: name.into(),
            arguments,
            agent: None,
            tool_step: None,
            cancel: CancelToken::new(),
        }
    }
}

/// One pending tool call inside the executor pipeline (`ToolExecution`).
///
/// The pipeline-facing view is read-only; mutation surfaces
/// (`defer_context`, `conclude_turn`) are exposed to the tool body through
/// [`ToolRunContext`].
pub struct ToolExecution {
    token: ExecutionToken,
    call_id: ToolCallId,
    root_call_id: ToolCallId,
    name: String,
    arguments: Value,
    agent: Option<ScopeId>,
    tool_step: Option<Arc<ToolStep>>,
    cancel: CancelToken,
    /// The definition captured before policy runs; `None` when the name
    /// resolved to nothing the caller may execute (that call fails at
    /// dispatch as `UNKNOWN_TOOL`) or when the call was settled during
    /// preparation.
    definition: Option<Arc<dyn Tool>>,
    deferred: Mutex<Vec<UserMessage>>,
    concludes_turn: AtomicBool,
    body_invoked: AtomicBool,
    projection: Mutex<Option<OutputProjection>>,
}

impl ToolExecution {
    /// Executor-assigned correlation identity.
    pub fn token(&self) -> ExecutionToken {
        self.token
    }

    /// Tool call id.
    pub fn call_id(&self) -> &ToolCallId {
        &self.call_id
    }

    /// Root model-requested call of this execution tree.
    pub fn root_call_id(&self) -> &ToolCallId {
        &self.root_call_id
    }

    /// Called tool name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Parsed arguments exactly as supplied.
    pub fn arguments(&self) -> &Value {
        &self.arguments
    }

    /// The scope on whose behalf the call runs.
    pub fn agent(&self) -> Option<ScopeId> {
        self.agent
    }

    /// The model step admitting this call, when any.
    pub fn tool_step(&self) -> Option<&Arc<ToolStep>> {
        self.tool_step.as_ref()
    }

    /// Caller-owned cancellation of this invocation.
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    /// The definition captured at preparation; absent for calls that settle
    /// as `UNKNOWN_TOOL` at dispatch.
    pub fn definition(&self) -> Option<&Arc<dyn Tool>> {
        self.definition.as_ref()
    }

    /// Whether the agent loop stops after committing this call's result.
    pub fn concludes_turn(&self) -> bool {
        self.concludes_turn.load(Ordering::SeqCst)
    }

    fn defer_context(&self, context: UserMessage) {
        lock(&self.deferred).push(context);
    }

    fn conclude_turn(&self) {
        self.concludes_turn.store(true, Ordering::SeqCst);
    }

    fn take_deferred(&self) -> Vec<UserMessage> {
        std::mem::take(&mut *lock(&self.deferred))
    }

    fn mark_body_invoked(&self) {
        self.body_invoked.store(true, Ordering::SeqCst);
    }

    fn body_invoked(&self) -> bool {
        self.body_invoked.load(Ordering::SeqCst)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

struct OutputProjection {
    value: Value,
    content: Vec<ContentBlock>,
    meta: Option<Value>,
}

/// Runtime context handed to a tool body after the executor accepted the
/// call (`ToolRunContext`).
pub struct ToolRunContext<'a> {
    execution: &'a ToolExecution,
}

impl<'a> ToolRunContext<'a> {
    pub(crate) fn new(execution: &'a ToolExecution) -> Self {
        Self { execution }
    }

    /// The accepted execution.
    pub fn execution(&self) -> &'a ToolExecution {
        self.execution
    }

    /// Defer one context until this tool's final result reaches the agent
    /// loop; the loop appends it after the durable `tool/result`. Contexts
    /// are emitted in call order, before any contexts the result carries.
    pub fn defer_context(&self, context: UserMessage) {
        self.execution.defer_context(context);
    }

    /// Mark a successful final result as terminal for the current agent
    /// turn; the marker rides this execution's own result.
    pub fn conclude_turn(&self) {
        self.execution.conclude_turn();
    }

    /// Reuse a projection produced by the environment that executed the tool.
    /// A later replacement of the canonical value uses the tool's renderer.
    pub fn set_output_projection(
        &self,
        value: &Value,
        content: Vec<ContentBlock>,
        meta: Option<Value>,
    ) {
        let mut projection = self
            .execution
            .projection
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *projection = Some(OutputProjection {
            value: value.clone(),
            content,
            meta,
        });
    }

    /// Cancellation of this invocation; observe it cooperatively from async
    /// work and settle only after owned work reaches quiescence.
    pub fn cancel_token(&self) -> &'a CancelToken {
        &self.execution.cancel
    }
}

/// One approval request routed to the deployment's approval service
/// (`approval.request`).
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// Called tool name.
    pub tool_name: String,
    /// Tool call id awaiting the decision.
    pub call_id: ToolCallId,
    /// The audited reason the asking `pre-execute` hook supplied.
    pub reason: Option<String>,
    /// Cancellation of the waiting invocation.
    pub cancel: CancelToken,
}

/// The approval seam: resolves an `ask` pre-execute decision to an outcome.
///
/// Deployments compose one implementation (session UI, auto-review, policy
/// engine); a pipeline without one degrades every `ask` to a denial with the
/// `APPROVAL_UNAVAILABLE` identity, as the TS service does when no
/// `approval` service is mounted.
#[async_trait]
pub trait ApprovalService: Send + Sync {
    /// Ask for one tool call; the outcome maps one-to-one onto the call's
    /// continuation (`allowed-once` proceeds, the rest deny).
    async fn request(&self, request: &ApprovalRequest) -> ApprovalOutcome;
}

/// The result a scheduler stage produced, with its post-execute requirement
/// (`ScheduledToolDispatch`).
pub enum ScheduledToolResult {
    /// The result still receives `tools/post-execute` policy.
    PostExecute(ToolExecutionResult),
    /// The result bypasses post-execute (pipeline-level failures and
    /// cancellations that precede policy).
    Final(ToolExecutionResult),
}

impl ScheduledToolResult {
    /// The carried result.
    pub fn result(&self) -> &ToolExecutionResult {
        match self {
            Self::PostExecute(result) | Self::Final(result) => result,
        }
    }
}

/// The output of [`ToolPipeline::prepare`] (`ScheduledToolPreparation`).
pub enum PreparedToolCall {
    /// The call was accepted; dispatch it.
    Dispatch(Arc<ToolExecution>),
    /// The call settled during preparation; complete it with the scheduled
    /// outcome.
    Settled(Arc<ToolExecution>, ScheduledToolResult),
}

impl PreparedToolCall {
    /// The prepared execution.
    pub fn execution(&self) -> &Arc<ToolExecution> {
        match self {
            Self::Dispatch(exec) | Self::Settled(exec, _) => exec,
        }
    }
}

/// Shared invocation stages for schedulers (`ToolExecutionPipeline`).
///
/// Staging lets a scheduler order `prepare`/`complete` while dispatches
/// overlap; [`Self::run`] composes the three stages for one complete call.
pub struct ToolPipeline<'a> {
    registry: &'a ToolRegistry,
    approval: Option<&'a dyn ApprovalService>,
}

impl<'a> ToolPipeline<'a> {
    /// A pipeline over `registry` without an approval service.
    pub fn new(registry: &'a ToolRegistry) -> Self {
        Self {
            registry,
            approval: None,
        }
    }

    /// A pipeline whose `ask` decisions route to `approval`.
    pub fn with_approval(registry: &'a ToolRegistry, approval: &'a dyn ApprovalService) -> Self {
        Self {
            registry,
            approval: Some(approval),
        }
    }

    /// The registry this pipeline resolves against.
    pub fn registry(&self) -> &'a ToolRegistry {
        self.registry
    }

    /// Classify a model call using the same scope and presentation as preparation.
    pub fn is_concurrency_safe(
        &self,
        name: &str,
        arguments: &Value,
        agent: Option<ScopeId>,
        tool_step: Option<&ToolStep>,
    ) -> bool {
        self.resolve_execution(name, agent, tool_step, false)
            .ok()
            .flatten()
            .is_some_and(|tool| tool.is_concurrency_safe(arguments))
    }

    /// Snapshot input, assign the execution token, settle calls the registry
    /// refuses (a composition failure), and run ordered pre-execute policy,
    /// the approval seam, and guards for the others.
    ///
    /// Cancellation before policy yields a `Final` `ABORTED_BEFORE_DISPATCH`
    /// that bypasses post-execute; cancellation met after policy yields the
    /// same outcome through post-execute.
    pub async fn prepare(&self, input: ToolExecutionInput) -> PreparedToolCall {
        let (exec, settled) = self.create_execution(input);
        if let Some(result) = settled {
            return PreparedToolCall::Settled(exec, ScheduledToolResult::Final(result));
        }
        if exec.cancel.is_cancelled() {
            return PreparedToolCall::Settled(
                exec,
                ScheduledToolResult::Final(ToolExecutionResult::failure(
                    ToolFailure::aborted_before_dispatch(),
                )),
            );
        }
        let hooks = self.registry.pre_execute_hooks(exec.agent);
        let gate = PreExecuteNext { hooks: &hooks }.run(&exec).await;
        let (decision, approval_cancelled) = match gate {
            PreToolDecision::Ask { reason } => self.service_ask(&exec, reason).await,
            gate => (gate, false),
        };
        if exec.cancel.is_cancelled() && approval_cancelled {
            return PreparedToolCall::Settled(
                exec,
                ScheduledToolResult::PostExecute(ToolExecutionResult::failure(
                    ToolFailure::aborted_before_dispatch(),
                )),
            );
        }
        let denial = match decision {
            PreToolDecision::Allow => self
                .registry
                .check_guards(&exec)
                .map(|denial| (denial.reason, denial.info)),
            PreToolDecision::Deny { reason, info } => Some((reason, info)),
            PreToolDecision::Cancel => {
                return PreparedToolCall::Settled(
                    exec,
                    ScheduledToolResult::PostExecute(ToolExecutionResult::failure(
                        ToolFailure::aborted_before_dispatch(),
                    )),
                );
            }
            PreToolDecision::Ask { .. } => {
                unreachable!("ask decisions are resolved through the approval seam")
            }
        };
        if let Some((reason, info)) = denial {
            return PreparedToolCall::Settled(
                exec,
                ScheduledToolResult::PostExecute(ToolExecutionResult::failure(ToolFailure {
                    message: reason,
                    info,
                })),
            );
        }
        if exec.cancel.is_cancelled() {
            return PreparedToolCall::Settled(
                exec,
                ScheduledToolResult::PostExecute(ToolExecutionResult::failure(
                    ToolFailure::aborted_before_dispatch(),
                )),
            );
        }
        PreparedToolCall::Dispatch(exec)
    }

    /// Run the around-dispatch wrappers and the tool body.
    ///
    /// Tool and unknown-tool failures still receive post-execute; a
    /// wrapper-authored success is normalized through the captured
    /// definition's output projection. Cancellation replaces a successful
    /// outcome with the canonical cancellation result.
    pub async fn dispatch(&self, exec: &Arc<ToolExecution>) -> ScheduledToolResult {
        let wrappers = self.registry.execute_wrappers(exec.agent);
        // The waterfall borrows are call-local; the terminal future owns its
        // `Arc` execution and borrows the pipeline through the call region.
        let terminal = {
            let exec = Arc::clone(exec);
            move || {
                let exec = Arc::clone(&exec);
                Box::pin(async move { self.dispatch_tool_body(&exec).await })
                    as BoxFuture<'_, ToolExecutionResult>
            }
        };
        let result = ExecuteNext {
            wrappers: &wrappers,
            terminal: &terminal,
        }
        .run(exec)
        .await;
        let normalized = match self.normalize_dispatch_result(exec, result) {
            Ok(normalized) => normalized,
            Err(failure) => {
                return ScheduledToolResult::Final(ToolExecutionResult::failure(failure));
            }
        };
        // Context deferred by the running body precedes the result's own.
        let deferred = exec.take_deferred();
        let merged = if deferred.is_empty() {
            normalized
        } else {
            let mut contexts = deferred;
            contexts.extend(normalized.additional_contexts().iter().cloned());
            normalized.with_contexts(contexts)
        };
        let settled = if exec.cancel.is_cancelled() && !merged.is_error() {
            cancellation_result(exec, Some(&merged))
        } else {
            merged
        };
        ScheduledToolResult::PostExecute(settled)
    }

    /// Run post-execute when required, apply definition-owned content
    /// finalization, and deliver the final result to `tools/result`
    /// observers. Cancellation replaces a successful outcome before final
    /// materialization; tool-owned errors remain intact.
    pub async fn complete(
        &self,
        exec: &Arc<ToolExecution>,
        outcome: ScheduledToolResult,
    ) -> ToolExecutionResult {
        let result = match outcome {
            ScheduledToolResult::Final(result) => return self.finish(exec, result),
            ScheduledToolResult::PostExecute(result) => result,
        };
        let projected = match exec
            .definition
            .as_ref()
            .and_then(|definition| definition.project_content(exec, &result))
        {
            Some(content) => result.with_content(content),
            None => result,
        };
        let post = self.post_execute(exec, projected).await;
        let settled = if exec.cancel.is_cancelled() && !post.is_error() {
            cancellation_result(exec, Some(&post))
        } else {
            post
        };
        self.finish(exec, settled)
    }

    /// Run one complete call through prepare, dispatch, and complete.
    pub async fn run(&self, input: ToolExecutionInput) -> ToolExecutionResult {
        match self.prepare(input).await {
            PreparedToolCall::Dispatch(exec) => {
                let outcome = self.dispatch(&exec).await;
                self.complete(&exec, outcome).await
            }
            PreparedToolCall::Settled(exec, outcome) => self.complete(&exec, outcome).await,
        }
    }

    /// Mint the execution, resolve its definition, and settle calls the
    /// registry refuses (a lookup that fails composition); the refusal
    /// settles before policy, and cancellation takes precedence over it.
    fn create_execution(
        &self,
        input: ToolExecutionInput,
    ) -> (Arc<ToolExecution>, Option<ToolExecutionResult>) {
        let root_call_id = input
            .root_call_id
            .clone()
            .unwrap_or_else(|| input.call_id.clone());
        let mut definition = None;
        let mut refusal = None;
        let nested = input.call_id != root_call_id;
        match self.resolve_execution(&input.name, input.agent, input.tool_step.as_deref(), nested) {
            Ok(None)
                if input
                    .tool_step
                    .as_ref()
                    .is_some_and(|step| step.program_bindings().is_some()) =>
            {
                let callable = if nested {
                    Vec::new()
                } else {
                    vec![RUN_CODE_NAME.to_owned()]
                };
                refusal = Some(ToolFailure::unknown_tool(&input.name, &callable));
            }
            Ok(resolved) => definition = resolved,
            Err(error) => {
                refusal =
                    Some(self.convert_lookup_error(&input.name, &input.call_id, input.agent, error))
            }
        }
        let exec = Arc::new(ToolExecution {
            token: ExecutionToken::new(),
            call_id: input.call_id,
            root_call_id,
            name: input.name,
            arguments: input.arguments,
            agent: input.agent,
            tool_step: input.tool_step,
            cancel: input.cancel,
            definition,
            deferred: Mutex::new(Vec::new()),
            concludes_turn: AtomicBool::new(false),
            body_invoked: AtomicBool::new(false),
            projection: Mutex::new(None),
        });
        let settled = refusal.map(|failure| {
            if exec.cancel.is_cancelled() {
                ToolExecutionResult::failure(ToolFailure::aborted_before_dispatch())
            } else {
                ToolExecutionResult::failure(failure)
            }
        });
        (exec, settled)
    }

    /// Resolve the definition one call may execute: the registry's current
    /// entries filtered by the model step's declarations, when the call
    /// carries a step.
    fn resolve_execution(
        &self,
        name: &str,
        agent: Option<ScopeId>,
        tool_step: Option<&ToolStep>,
        nested: bool,
    ) -> Result<Option<Arc<dyn Tool>>, RegistryError> {
        let Some(step) = tool_step else {
            return self.registry.get(name, agent);
        };
        if agent != Some(step.scope()) {
            return Ok(None);
        }
        let declared = if nested && step.program_bindings().is_some() {
            step.binding(name)
        } else {
            step.declared(name)
        };
        let Some(declared) = declared else {
            return Ok(None);
        };
        if name == RUN_CODE_NAME {
            return Ok(Some(declared));
        }
        Ok(self
            .registry
            .get(name, agent)?
            .filter(|current| Arc::ptr_eq(current, &declared)))
    }

    /// Convert a lookup failure into the call's refusal: a composition
    /// failure is logged with its diagnosing message, and the call fails
    /// with the message the model can act on.
    fn convert_lookup_error(
        &self,
        name: &str,
        call_id: &ToolCallId,
        agent: Option<ScopeId>,
        error: RegistryError,
    ) -> ToolFailure {
        match error {
            RegistryError::InvalidToolComposition(message) => {
                let caller = agent
                    .map(|agent| format!(" from {agent}"))
                    .unwrap_or_default();
                tracing::warn!("tool {name:?} (call {call_id}{caller}) cannot run: {message}");
                ToolFailure::misconfigured(name)
            }
            other => ToolFailure::new(other.to_string()),
        }
    }

    /// Resolve an `ask` decision to allow/deny through the approval seam.
    ///
    /// Without a service or an agent the ask degrades to a denial with
    /// `APPROVAL_UNAVAILABLE`; the three non-granting outcomes deny with
    /// distinct reasons and identities so the model can tell a human "no"
    /// from an absent approval channel.
    async fn service_ask(
        &self,
        exec: &ToolExecution,
        reason: Option<String>,
    ) -> (PreToolDecision, bool) {
        let name = exec.name();
        let Some(approval) = self.approval else {
            return (
                approval_denial(
                    reason.unwrap_or_else(|| {
                        format!("tool {name:?} requires approval (not yet supported)")
                    }),
                    APPROVAL_UNAVAILABLE,
                ),
                false,
            );
        };
        if exec.agent.is_none() {
            return (
                approval_denial(
                    format!(
                        "tool {name:?} requires approval, but the call has no agent to route it through"
                    ),
                    APPROVAL_UNAVAILABLE,
                ),
                false,
            );
        }
        let outcome = approval
            .request(&ApprovalRequest {
                tool_name: name.to_string(),
                call_id: exec.call_id.clone(),
                reason,
                cancel: exec.cancel.clone(),
            })
            .await;
        match outcome {
            ApprovalOutcome::AllowedOnce => (PreToolDecision::Allow, false),
            ApprovalOutcome::Rejected => (
                approval_denial(
                    format!("the user rejected tool {name:?}"),
                    APPROVAL_REJECTED,
                ),
                false,
            ),
            ApprovalOutcome::Cancelled => (
                approval_denial(
                    format!("approval for tool {name:?} was cancelled"),
                    APPROVAL_CANCELLED,
                ),
                true,
            ),
            ApprovalOutcome::Unavailable => (
                approval_denial(
                    format!(
                        "tool {name:?} requires approval, but no approval channel is available"
                    ),
                    APPROVAL_UNAVAILABLE,
                ),
                false,
            ),
        }
    }

    /// Dispatch the captured definition's body. Cancellation never abandons
    /// the body: a started future settles before its outcome becomes
    /// `ABORTED`. A failure the body returns after cancellation without a
    /// structured identity of its own keeps its message and gains the
    /// `ABORTED` identity; classified failures stay unchanged.
    async fn dispatch_tool_body(&self, exec: &ToolExecution) -> ToolExecutionResult {
        if exec.cancel.is_cancelled() {
            return ToolExecutionResult::failure(ToolFailure::aborted_before_dispatch());
        }
        let tool = match self.captured_definition(exec) {
            Ok(tool) => tool,
            Err(failure) => return ToolExecutionResult::failure(failure),
        };
        exec.mark_body_invoked();
        let ctx = ToolRunContext::new(exec);
        match tool.execute(&exec.arguments, &ctx).await {
            Ok(value) => {
                let success = create_success_result(exec, &tool, value);
                if exec.cancel.is_cancelled() {
                    cancellation_result(exec, Some(&success))
                } else {
                    success
                }
            }
            Err(failure) => {
                if exec.cancel.is_cancelled() && failure.info.is_none() {
                    ToolExecutionResult::failure(ToolFailure::with_info(
                        failure.message,
                        ToolErrorInfo {
                            name: ABORT_ERROR_NAME.to_string(),
                            code: TOOL_ABORTED.to_string(),
                            reason: None,
                        },
                    ))
                } else {
                    ToolExecutionResult::failure(failure)
                }
            }
        }
    }

    /// The definition dispatch runs: the one prepare captured, while the
    /// registry still offers exactly it (`capturedDefinition`).
    fn captured_definition(&self, exec: &ToolExecution) -> Result<Arc<dyn Tool>, ToolFailure> {
        let Some(definition) = exec.definition.clone() else {
            return Err(ToolFailure::unknown_tool(exec.name(), &[]));
        };
        let current = self
            .resolve_execution(
                exec.name(),
                exec.agent,
                exec.tool_step.as_deref(),
                exec.call_id() != exec.root_call_id(),
            )
            .map_err(|error| {
                self.convert_lookup_error(exec.name(), exec.call_id(), exec.agent, error)
            })?;
        match current {
            Some(current) if Arc::ptr_eq(&current, &definition) => Ok(definition),
            _ => Err(ToolFailure::unknown_tool(exec.name(), &[])),
        }
    }

    /// Normalize an around-dispatch wrapper's authored result through the
    /// owning output contract (`normalizeDispatchResult`): a failure passes
    /// through; a success is re-rendered from its canonical value.
    fn normalize_dispatch_result(
        &self,
        exec: &ToolExecution,
        result: ToolExecutionResult,
    ) -> Result<ToolExecutionResult, ToolFailure> {
        match result {
            ToolExecutionResult::Failure(_) => Ok(result),
            ToolExecutionResult::Success(success) => {
                let Some(definition) = exec.definition.clone() else {
                    return Err(ToolFailure::unknown_tool(exec.name(), &[]));
                };
                let mut normalized = create_success_result(exec, &definition, success.value);
                if !success.additional_contexts.is_empty() {
                    normalized = normalized.with_contexts(success.additional_contexts);
                }
                Ok(normalized)
            }
        }
    }

    /// Run the `tools/post-execute` waterfall over a dispatched result and
    /// apply its decision (`postExecute`): `accept` keeps the call's success
    /// (replacing one projection when given), `block` turns the corrective
    /// feedback into an error result, discarding context the body deferred.
    async fn post_execute(
        &self,
        exec: &ToolExecution,
        result: ToolExecutionResult,
    ) -> ToolExecutionResult {
        let hooks = self.registry.post_execute_hooks(exec.agent);
        let decision = PostExecuteNext { hooks: &hooks }.run(exec, &result).await;
        match decision {
            PostToolDecision::Block {
                feedback,
                info,
                additional_contexts,
            } => {
                let message = failure_message_from_content(&feedback);
                ToolExecutionResult::Failure(ToolExecutionFailure {
                    error: ToolFailure { message, info },
                    content: feedback,
                    meta: None,
                    additional_contexts,
                })
            }
            PostToolDecision::Accept(accept) => {
                let mut contexts = result.additional_contexts().to_vec();
                contexts.extend(accept.additional_contexts);
                let mut result = match accept.replacement {
                    None => result,
                    Some(PostReplacement::Content(content)) => result.with_content(content),
                    Some(PostReplacement::Value(value)) => {
                        if result.is_error() {
                            return ToolExecutionResult::failure(ToolFailure::new(
                                "tools/post-execute cannot replace the value of a failed result",
                            ));
                        }
                        let Some(definition) = exec.definition.clone() else {
                            return ToolExecutionResult::failure(ToolFailure::unknown_tool(
                                exec.name(),
                                &[],
                            ));
                        };
                        create_success_result(exec, &definition, value)
                    }
                };
                if !contexts.is_empty() {
                    result = result.with_contexts(contexts);
                }
                result
            }
        }
    }

    /// Apply the definition-owned final content transform, then deliver the
    /// authoritative result to `tools/result` observers (`finish`).
    /// Observer failures are contained and logged; observers cannot
    /// transform the outcome.
    fn finish(
        &self,
        exec: &Arc<ToolExecution>,
        result: ToolExecutionResult,
    ) -> ToolExecutionResult {
        let result = match exec
            .definition
            .as_ref()
            .and_then(|definition| definition.finalize_content(exec, &result))
        {
            Some(content) => result.with_content(content),
            None => result,
        };
        for observer in self.registry.result_observers(exec.agent) {
            let panicked = catch_unwind(AssertUnwindSafe(|| observer(exec.as_ref(), &result)));
            if let Err(payload) = panicked {
                let detail = payload
                    .downcast_ref::<&str>()
                    .map(|message| (*message).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-string panic payload".to_string());
                tracing::warn!(
                    "tool {:?} ({}): tools/result observer failed: {detail}",
                    exec.name(),
                    exec.call_id(),
                );
            }
        }
        result
    }
}

/// A non-granting approval outcome as a denial with the routable
/// `ApprovalError` identity (`approvalDenial`).
fn approval_denial(reason: String, code: &str) -> PreToolDecision {
    PreToolDecision::Deny {
        reason,
        info: Some(ToolErrorInfo {
            name: APPROVAL_ERROR_NAME.to_string(),
            code: code.to_string(),
            reason: None,
        }),
    }
}

/// Snapshot, render, and optionally project one successful body value
/// (`createSuccessResult`). The port's `render`/`presentation_meta` are
/// total, so the TS projector failure channel does not exist.
fn create_success_result(
    exec: &ToolExecution,
    tool: &Arc<dyn Tool>,
    value: Value,
) -> ToolExecutionResult {
    let projected = exec
        .projection
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .as_ref()
        .filter(|projection| projection.value == value)
        .map(|projection| (projection.content.clone(), projection.meta.clone()));
    let (content, meta) = projected.unwrap_or_else(|| {
        (
            tool.render(&exec.arguments, &value),
            tool.presentation_meta(&exec.arguments, &value),
        )
    });
    ToolExecutionResult::Success(ToolExecutionSuccess {
        value,
        content,
        meta,
        additional_contexts: Vec::new(),
        concludes_turn: exec.concludes_turn(),
    })
}

/// Canonical cancellation outcome selected by whether the tool body started
/// (`cancellationResult`); a prior outcome's deferred contexts survive.
fn cancellation_result(
    exec: &ToolExecution,
    prior: Option<&ToolExecutionResult>,
) -> ToolExecutionResult {
    let failure = if exec.body_invoked() {
        ToolFailure::aborted()
    } else {
        ToolFailure::aborted_before_dispatch()
    };
    let result = ToolExecutionResult::failure(failure);
    match prior {
        Some(prior) if !prior.additional_contexts().is_empty() => {
            result.with_contexts(prior.additional_contexts().to_vec())
        }
        _ => result,
    }
}
