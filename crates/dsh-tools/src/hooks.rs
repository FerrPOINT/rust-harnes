//! Policy hook vocabulary: waterfall decisions, guards, and the `next` seams.
//!
//! Port of the `tools/pre-execute`, `tools/execute`, `tools/post-execute`, and
//! `tools/result` event contracts (`packages/core/tools/src/events.ts` and
//! `pipeline.ts`). Each interception waterfall returns a typed decision;
//! calling `next` delegates to the remaining listeners and finally to the
//! default, returning a decision short-circuits.
//!
//! Hooks are scoped like contributions: the effective listener list of a call
//! is the global layer followed by the call scope's chain, farthest ancestor
//! first, registration order within each layer.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use dsh_protocol::events::ToolError as ToolErrorInfo;
use dsh_protocol::message::{ContentBlock, UserMessage};
use serde_json::Value;

use crate::pipeline::ToolExecution;
use crate::result::ToolExecutionResult;

/// Boxed async hook output.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Pre-dispatch decision of the `tools/pre-execute` waterfall
/// (`PreToolDecision`).
///
/// Input rewriting is excluded by design: arguments are already logged and
/// presented, and history, audit, UI, and execution must agree.
#[derive(Debug, Clone, PartialEq)]
pub enum PreToolDecision {
    /// Run the call (`next()` delegates to allow).
    Allow,
    /// Deny the call: the reason is materialized as the model-facing
    /// `Error: `-enveloped content; the optional identity is recorded beside it.
    Deny {
        /// Model-facing denial reason.
        reason: String,
        /// Structured error identity persisted on the result.
        info: Option<ToolErrorInfo>,
    },
    /// Select the canonical pre-dispatch cancellation result without
    /// presenting a policy denial.
    Cancel,
    /// Ask the approval seam; runs only after an approval service returns
    /// `allowed-once`, and otherwise denies.
    Ask {
        /// Audited approval reason.
        reason: Option<String>,
    },
}

/// Which projection a post-execute `accept` decision replaces.
///
/// The TS union allows `content` XOR `value`, enforced by a runtime check;
/// the port makes the exclusion type-level.
#[derive(Debug, Clone, PartialEq)]
pub enum PostReplacement {
    /// Replace only the model-facing content; the canonical value and
    /// existing metadata are preserved (presentation policy, not
    /// confidentiality policy).
    Content(Vec<ContentBlock>),
    /// Replace the canonical value; content and metadata are recomputed from
    /// it through the tool's output projection.
    Value(Value),
}

/// Post-dispatch `accept` decision (`PostToolDecision` accept member).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PostToolAccept {
    /// Optional single-projection replacement.
    pub replacement: Option<PostReplacement>,
    /// Context accepted for the next request.
    pub additional_contexts: Vec<UserMessage>,
}

/// Post-dispatch decision of the `tools/post-execute` waterfall
/// (`PostToolDecision`).
#[derive(Debug, Clone, PartialEq)]
pub enum PostToolDecision {
    /// Accept the result, optionally replacing one projection and/or
    /// attaching context for the next request.
    Accept(PostToolAccept),
    /// Turn corrective feedback into an error result; context deferred by the
    /// tool body is discarded, only the decision's own contexts survive.
    Block {
        /// Corrective feedback rendered as the failed call's content.
        feedback: Vec<ContentBlock>,
        /// Structured error identity persisted on the result.
        info: Option<ToolErrorInfo>,
        /// Context accepted for the next request.
        additional_contexts: Vec<UserMessage>,
    },
}

/// A guard denial: the model-facing reason and the optional structured error
/// identity recorded on the result (`ToolGuardDenial`).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolGuardDenial {
    /// Model-facing reason rendered as the failed call's content.
    pub reason: String,
    /// Structured error identity persisted beside the reason.
    pub info: Option<ToolErrorInfo>,
}

impl ToolGuardDenial {
    /// A denial with a reason and no structured identity.
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            info: None,
        }
    }
}

/// A monotonic execution guard (`ToolGuard`), evaluated after every
/// `pre-execute` listener and before the tool body.
///
/// Guards deliberately have no allow result: `None` preserves the waterfall
/// decision, a returned denial can only reduce permission, so listener
/// ordering cannot turn a denial back into permission.
pub type ToolGuard = Arc<dyn Fn(&ToolExecution) -> Option<ToolGuardDenial> + Send + Sync>;

/// Continuation handed to a `pre-execute` hook: runs the remaining listeners.
///
/// Delegating past the last listener yields the waterfall's default `allow`
/// decision, exactly like the TS pipeline's terminal.
pub struct PreExecuteNext<'a> {
    pub(crate) hooks: &'a [PreExecuteHook],
}

impl<'a> PreExecuteNext<'a> {
    /// Delegate to the remaining listeners, or to the default decision.
    pub async fn run(self, exec: &'a ToolExecution) -> PreToolDecision {
        match self.hooks.split_first() {
            Some((first, rest)) => first(exec, Self { hooks: rest }).await,
            None => PreToolDecision::Allow,
        }
    }
}

/// A `tools/pre-execute` waterfall listener.
pub type PreExecuteHook = Arc<
    dyn for<'a> Fn(&'a ToolExecution, PreExecuteNext<'a>) -> BoxFuture<'a, PreToolDecision>
        + Send
        + Sync,
>;

/// Continuation handed to an `execute` wrapper: runs the remaining wrappers,
/// ending in the tool body dispatch.
///
/// The terminal takes no argument: the pipeline's body dispatch already
/// carries its execution, so a retry wrapper may delegate more than once.
pub struct ExecuteNext<'a> {
    pub(crate) wrappers: &'a [ExecuteWrapper],
    pub(crate) terminal: &'a (dyn Fn() -> BoxFuture<'a, ToolExecutionResult> + Send + Sync),
}

impl<'a> ExecuteNext<'a> {
    /// Delegate to the remaining wrappers, or to the tool body dispatch.
    pub async fn run(self, exec: &'a ToolExecution) -> ToolExecutionResult {
        match self.wrappers.split_first() {
            Some((first, rest)) => {
                first(
                    exec,
                    Self {
                        wrappers: rest,
                        terminal: self.terminal,
                    },
                )
                .await
            }
            None => (self.terminal)().await,
        }
    }
}

/// A `tools/execute` around-dispatch wrapper (timeout, retry, metrics).
///
/// The TS wrapper may replace `exec.signal` for its delegated lifetime; the
/// port does not support signal replacement (dropping the inner future is
/// already cooperative cancellation), so wrappers receive the immutable
/// execution and wrap `next` — e.g. with `tokio::time::timeout`.
pub type ExecuteWrapper = Arc<
    dyn for<'a> Fn(&'a ToolExecution, ExecuteNext<'a>) -> BoxFuture<'a, ToolExecutionResult>
        + Send
        + Sync,
>;

/// Continuation handed to a `post-execute` hook: runs the remaining listeners.
///
/// Delegating past the last listener yields the waterfall's default `accept`
/// decision, exactly like the TS pipeline's terminal.
pub struct PostExecuteNext<'a> {
    pub(crate) hooks: &'a [PostExecuteHook],
}

impl<'a> PostExecuteNext<'a> {
    /// Delegate to the remaining listeners, or to the default decision.
    pub async fn run(
        self,
        exec: &'a ToolExecution,
        result: &'a ToolExecutionResult,
    ) -> PostToolDecision {
        match self.hooks.split_first() {
            Some((first, rest)) => first(exec, result, Self { hooks: rest }).await,
            None => PostToolDecision::Accept(PostToolAccept::default()),
        }
    }
}

/// A `tools/post-execute` waterfall listener.
pub type PostExecuteHook = Arc<
    dyn for<'a> Fn(
            &'a ToolExecution,
            &'a ToolExecutionResult,
            PostExecuteNext<'a>,
        ) -> BoxFuture<'a, PostToolDecision>
        + Send
        + Sync,
>;

/// A `tools/result` observer: receives the frozen final outcome after
/// materialization. Observer failures (panics) are contained and logged;
/// observers cannot transform the outcome.
pub type ResultObserver = Arc<dyn Fn(&ToolExecution, &ToolExecutionResult) + Send + Sync>;
