//! Schedules one assistant step's tool calls (`tools/batch.ts`
//! `executeToolBatch`): exclusive calls form barriers; concurrency-safe calls
//! use a bounded rolling pool with model-ordered commits; abort drains
//! started calls and records synthetic results for skipped ones.

use std::sync::Arc;

use dsh_protocol::events::{ToolCallData, ToolResultData};
use dsh_protocol::ids::{MessageId, SessionSeq, ToolCallId};
use dsh_protocol::message::UserMessage;
use dsh_tools::{
    CancelToken, PreparedToolCall, ScheduledToolResult, ScopeId, ToolExecution, ToolExecutionInput,
    ToolExecutionResult, ToolFailure, ToolPipeline, ToolRegistry, ToolStep,
};
use futures::StreamExt;
use futures::stream::FuturesUnordered;

use crate::error::LoopError;
use crate::session::LoopSession;

/// Concurrency-safe calls of one batch that run at once without an override
/// (`DEFAULT_MAX_PARALLEL_TOOL_CALLS`).
pub const DEFAULT_MAX_PARALLEL_TOOL_CALLS: usize = 10;

/// One model-issued tool call of a batch (the `tool-call` content block).
#[derive(Debug, Clone)]
pub struct ToolBatchCall {
    /// Tool call id.
    pub id: ToolCallId,
    /// Tool name.
    pub name: String,
    /// Raw JSON arguments exactly as the model produced them.
    pub arguments: String,
}

/// Durable logging target of a batch (`log: { turn, step }` with a session).
#[derive(Debug, Clone)]
pub struct BatchLog {
    /// The session that records `tool/call` and `tool/result`.
    pub session: LoopSession,
    /// Owning turn.
    pub turn: i64,
    /// Owning step.
    pub step: i64,
}

/// Input of [`execute_tool_batch`].
pub struct ToolBatchInput {
    /// The calls in model order.
    pub calls: Vec<ToolBatchCall>,
    /// Cancellation shared with the owning activity.
    pub cancel: CancelToken,
    /// The agent scope on whose behalf the calls run.
    pub agent_scope: Option<ScopeId>,
    /// The step whose declarations admit the calls.
    pub tool_step: Option<Arc<ToolStep>>,
    /// Pool bound for concurrency-safe calls.
    pub max_parallel: usize,
    /// Durable logging target; absent for off-session executions.
    pub log: Option<BatchLog>,
}

/// One committed call outcome (`ToolCallResult`).
#[derive(Debug)]
pub struct ToolCallOutcome {
    /// Tool call id.
    pub call_id: ToolCallId,
    /// The settled result.
    pub result: ToolExecutionResult,
}

/// Model-ordered batch outcome (`ToolBatchResult`).
#[derive(Debug)]
pub struct ToolBatchResult {
    /// Committed results in model order.
    pub results: Vec<ToolCallOutcome>,
    /// Contexts the committed results deferred, in commit order.
    pub additional_contexts: Vec<UserMessage>,
    /// Whether any committed result concluded the turn.
    pub concluded: bool,
}

/// Parse model arguments (`parseArguments`): empty maps to `{}`, invalid JSON
/// is preserved as text.
fn parse_arguments(raw: &str) -> serde_json::Value {
    if raw.is_empty() {
        return serde_json::Value::Object(serde_json::Map::new());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
}

/// `pipeline.executionMode`: whether the call may overlap others. A failed or
/// empty resolution is exclusive; preparation repeats the lookup and settles
/// the call with its failure.
fn is_parallel(registry: &ToolRegistry, input: &ToolBatchInput, call: &ToolBatchCall) -> bool {
    let arguments = parse_arguments(&call.arguments);
    let resolved = match registry.get(&call.name, input.agent_scope) {
        Ok(Some(entry)) => match &input.tool_step {
            Some(step) if !step.declares(entry.as_ref()) => None,
            _ => Some(entry),
        },
        Ok(None) | Err(_) => None,
    };
    resolved.is_some_and(|tool| tool.is_concurrency_safe(&arguments))
}

struct Settlement {
    log: Option<BatchLog>,
    results: Vec<ToolCallOutcome>,
    contexts: Vec<UserMessage>,
    concluded: bool,
}

impl Settlement {
    async fn start(&mut self, call: &ToolBatchCall) -> Result<Option<SessionSeq>, LoopError> {
        let Some(log) = &self.log else {
            return Ok(None);
        };
        let event = log
            .session
            .append(
                dsh_protocol::events::SessionEventKind::ToolCall(ToolCallData {
                    turn: log.turn,
                    step: log.step,
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                }),
                None,
                None,
            )
            .await?;
        Ok(Some(event.seq))
    }

    async fn commit(
        &mut self,
        call: &ToolBatchCall,
        result: ToolExecutionResult,
        call_seq: Option<SessionSeq>,
    ) -> Result<(), LoopError> {
        if let Some(log) = &self.log {
            let message = result
                .to_result_message(&call.id, MessageId::new(uuid::Uuid::new_v4().to_string()));
            log.session
                .append(
                    dsh_protocol::events::SessionEventKind::ToolResult(ToolResultData {
                        turn: log.turn,
                        step: log.step,
                        message,
                        error: result.error_info().cloned(),
                        meta: result.meta().cloned(),
                    }),
                    Some(dsh_protocol::events::SurfaceOp::Append(
                        dsh_protocol::events::AppendOp::Expected,
                    )),
                    Some(vec![call_seq.ok_or_else(|| {
                        LoopError::composition(
                            "tool-call scheduler: a logged result requires its call seq",
                        )
                    })?]),
                )
                .await?;
        }
        self.concluded |= result.concludes_turn();
        self.contexts
            .extend(result.additional_contexts().iter().cloned());
        self.results.push(ToolCallOutcome {
            call_id: call.id.clone(),
            result,
        });
        Ok(())
    }

    /// Abort records a synthetic error result for a skipped call (`skip`).
    async fn skip(&mut self, call: &ToolBatchCall) -> Result<(), LoopError> {
        let call_seq = self.start(call).await?;
        self.commit(
            call,
            ToolExecutionResult::failure(ToolFailure::aborted_before_dispatch()),
            call_seq,
        )
        .await
    }
}

type Slot = (Arc<ToolExecution>, ScheduledToolResult);
type DispatchOutcome = (usize, Arc<ToolExecution>, ScheduledToolResult);
type DispatchPool<'a> = FuturesUnordered<
    std::pin::Pin<Box<dyn std::future::Future<Output = DispatchOutcome> + Send + 'a>>,
>;

struct GroupState<'a> {
    slots: Vec<Option<Slot>>,
    call_seqs: Vec<Option<SessionSeq>>,
    in_flight: DispatchPool<'a>,
    next_to_start: usize,
    committed: usize,
    started: usize,
    aborted: bool,
}

impl GroupState<'_> {
    fn new(size: usize, aborted: bool) -> Self {
        Self {
            slots: (0..size).map(|_| None).collect(),
            call_seqs: (0..size).map(|_| None).collect(),
            in_flight: FuturesUnordered::new(),
            next_to_start: 0,
            committed: 0,
            started: 0,
            aborted,
        }
    }
}

/// `commitReady`: the commit cursor advances only across contiguous
/// model-order slots.
async fn commit_ready(
    pipeline: &ToolPipeline<'_>,
    settlement: &mut Settlement,
    group: &[ToolBatchCall],
    state: &mut GroupState<'_>,
) -> Result<(), LoopError> {
    while state.committed < group.len() {
        let Some((exec, outcome)) = state.slots[state.committed].take() else {
            break;
        };
        let result = pipeline.complete(&exec, outcome).await;
        settlement
            .commit(
                &group[state.committed],
                result,
                state.call_seqs[state.committed],
            )
            .await?;
        state.committed += 1;
    }
    Ok(())
}

/// `fillPool`: ordered starts and commits; only dispatch overlaps.
async fn fill_pool<'a>(
    pipeline: &'a ToolPipeline<'a>,
    settlement: &mut Settlement,
    input: &ToolBatchInput,
    group: &[ToolBatchCall],
    mode_parallel: bool,
    state: &mut GroupState<'a>,
) -> Result<(), LoopError> {
    while !state.aborted
        && state.next_to_start < group.len()
        && state.in_flight.len() < input.max_parallel
    {
        // Re-read later modes after ordered commits so registry changes can
        // create a barrier.
        let next_call = &group[state.next_to_start];
        if state.next_to_start > 0
            && mode_parallel
            && !is_parallel(pipeline.registry(), input, next_call)
        {
            break;
        }
        state.call_seqs[state.next_to_start] = settlement.start(next_call).await?;
        state.started += 1;
        let exec_input = ToolExecutionInput {
            call_id: next_call.id.clone(),
            root_call_id: None,
            name: next_call.name.clone(),
            arguments: parse_arguments(&next_call.arguments),
            agent: input.agent_scope,
            tool_step: input.tool_step.clone(),
            cancel: input.cancel.clone(),
        };
        let index = state.next_to_start;
        state.next_to_start += 1;
        match pipeline.prepare(exec_input).await {
            PreparedToolCall::Dispatch(exec) => {
                state.in_flight.push(Box::pin(async move {
                    let outcome = pipeline.dispatch(&exec).await;
                    (index, exec, outcome)
                }));
            }
            PreparedToolCall::Settled(exec, outcome) => {
                state.slots[index] = Some((exec, outcome));
            }
        }
        commit_ready(pipeline, settlement, group, state).await?;
        // Abort may arrive while pre-execute awaits.
        if input.cancel.is_cancelled() {
            state.aborted = true;
        }
    }
    Ok(())
}

struct GroupOutcome {
    consumed: usize,
    aborted: bool,
}

/// Run one exclusive barrier or parallel pool (`runGroup`).
///
/// The TS scheduler-failure path does not exist here: `prepare`/`dispatch`/
/// `complete` of `ToolPipeline` are infallible, so only durable logging fails.
async fn run_group(
    pipeline: &ToolPipeline<'_>,
    settlement: &mut Settlement,
    input: &ToolBatchInput,
    group: &[ToolBatchCall],
    mode_parallel: bool,
) -> Result<GroupOutcome, LoopError> {
    let mut state = GroupState::new(group.len(), input.cancel.is_cancelled());
    fill_pool(
        pipeline,
        settlement,
        input,
        group,
        mode_parallel,
        &mut state,
    )
    .await?;
    while let Some((index, exec, outcome)) = state.in_flight.next().await {
        state.slots[index] = Some((exec, outcome));
        commit_ready(pipeline, settlement, group, &mut state).await?;
        if input.cancel.is_cancelled() {
            state.aborted = true;
        }
        fill_pool(
            pipeline,
            settlement,
            input,
            group,
            mode_parallel,
            &mut state,
        )
        .await?;
    }

    if state.aborted {
        // Started calls and accepted context settle first; every remaining
        // model call then receives an ordered synthetic result.
        for call in &group[state.started.min(group.len())..] {
            settlement.skip(call).await?;
        }
        return Ok(GroupOutcome {
            consumed: group.len(),
            aborted: true,
        });
    }
    Ok(GroupOutcome {
        consumed: state.started,
        aborted: false,
    })
}

/// Execute raw calls with ordered policy and results around overlapping tool
/// bodies (`executeToolBatch`).
pub async fn execute_tool_batch(
    pipeline: &ToolPipeline<'_>,
    input: ToolBatchInput,
) -> Result<ToolBatchResult, LoopError> {
    if input.max_parallel == 0 {
        return Err(LoopError::composition(
            "maxParallelToolCalls must be a positive integer",
        ));
    }
    let mut settlement = Settlement {
        log: input.log.clone(),
        results: Vec::new(),
        contexts: Vec::new(),
        concluded: false,
    };
    let mut next = 0usize;
    while next < input.calls.len() {
        // Commit before classifying again so registry changes affect unstarted calls.
        let first = &input.calls[next];
        let mode_parallel = is_parallel(pipeline.registry(), &input, first);
        let group = if mode_parallel {
            &input.calls[next..]
        } else {
            &input.calls[next..next + 1]
        };
        let outcome = run_group(pipeline, &mut settlement, &input, group, mode_parallel).await?;
        next += outcome.consumed;
        if outcome.aborted {
            for call in &input.calls[next..] {
                settlement.skip(call).await?;
            }
            break;
        }
    }
    Ok(ToolBatchResult {
        results: settlement.results,
        additional_contexts: settlement.contexts,
        concluded: settlement.concluded,
    })
}
