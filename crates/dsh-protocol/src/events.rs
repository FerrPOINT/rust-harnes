//! Session event union (`contracts/session-events/`).
//!
//! The physical v4 event envelope is `{type, seq, time, data}` plus the
//! optional `ignorable` marker and, for surface events, `surfaceOp` /
//! `sourceEventSeqs`. The `type` discriminator and the `data` payload are
//! modelled by [`SessionEventKind`]; the remaining envelope fields live on
//! [`SessionEvent`].
//!
//! Golden fixtures carry neither `seq` nor `time` and may normalize
//! `request/header` `data.header.tools` to a placeholder; readers restore
//! those positions before deserialization (`contracts/NORMALIZATION.md`).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::const_str::const_string;
use crate::fleet::{FleetInteraction, FleetInteractionClosed};
use crate::ids::{
    ActionCardId, ApprovalRequestId, CommandId, CompactionId, GoalId, JobId,
    MessageFeedbackVersion, MessageId, ReasoningEffortId, RetryId, ScheduleId, SessionId,
    SessionSeq, SessionTitleProviderId, TeamId, TeamMessageId, TeamTaskId, TimestampMs, ToolCallId,
    WorkflowRunId,
};
use crate::llm::{
    AssistantStreamRecord, LlmCallConfig, LlmCallConfigAdapterDefaults, LlmFailure, ToolSchema,
};
use crate::message::{
    AssistantMessage, ContentBlock, DeveloperMessage, Message, SystemMessage, TokenUsage,
    ToolResultMessage, UserMessage,
};

const_string!(/// `outcome` value of a cancelled inbox splice (`"canceled"`).
InboxSpliceOutcome = "canceled");
const_string!(/// `source` value of a delegation-inherited policy (`"delegation"`).
DelegationSource = "delegation");
const_string!(/// `systemPromptUpdate` value (`"in-history"`).
SystemPromptUpdate = "in-history");
const_string!(/// `kind` of a goal change record (`"goal/change"`).
GoalChangeKind = "goal/change");
const_string!(/// `op` of the append surface operation (`"append"`).
AppendOp = "append");
const_string!(/// `op` of the replace surface operation (`"replace"`).
ReplaceOp = "replace");

/// Surface operation of a surface event (`SurfaceOp`): `append` or a
/// `{op: "replace", startSeq, endSeq}` span replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SurfaceOp {
    /// Append to the surface (`"append"`).
    Append(AppendOp),
    /// Replace a span of earlier surface events.
    Replace(SurfaceOpReplace),
}

/// Replace span of [`SurfaceOp::Replace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SurfaceOpReplace {
    /// Operation tag (`replace`).
    pub op: ReplaceOp,
    /// First replaced seq (inclusive).
    pub start_seq: SessionSeq,
    /// Last replaced seq (inclusive).
    pub end_seq: SessionSeq,
}

/// A session event: envelope plus discriminated payload.
///
/// The journal admits unknown extensions through [`crate::session::SessionRecord`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEvent {
    /// Position in the physical log (dense from 0 after the header row).
    pub seq: SessionSeq,
    /// Event timestamp, unix epoch milliseconds.
    pub time: TimestampMs,
    /// Marks an event a reader may safely skip when it does not recognize the
    /// type (`true` when present; absent means required).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignorable: Option<bool>,
    /// Surface operation; present on surface events (`system/message`,
    /// `developer/message`, `user/message`, `assistant/message`, `tool/result`).
    #[serde(rename = "surfaceOp", default, skip_serializing_if = "Option::is_none")]
    pub surface_op: Option<SurfaceOp>,
    /// Complete non-empty set of known earlier source-event seqs.
    #[serde(
        rename = "sourceEventSeqs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub source_event_seqs: Option<Vec<SessionSeq>>,
    /// Discriminator (`type`) and payload (`data`).
    #[serde(flatten)]
    pub kind: SessionEventKind,
}

/// The session event types supported by the runtime
/// (`KNOWN_SESSION_EVENT_TYPES`), discriminated by `type` with the payload in
/// `data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum SessionEventKind {
    /// `action-cards/decision` — action card fields, kind-defined.
    #[serde(rename = "action-cards/decision")]
    ActionCardsDecision(ActionCardsDecisionData),
    /// `agent-preset/selected` — active agent preset.
    #[serde(rename = "agent-preset/selected")]
    AgentPresetSelected(AgentPresetSelectedData),
    /// `agent/inbox/spliced` — inbox mutation for the next turn/step.
    #[serde(rename = "agent/inbox/spliced")]
    AgentInboxSpliced(AgentInboxSplicedData),
    /// `approval/asked` — a guarded tool call requested approval.
    #[serde(rename = "approval/asked")]
    ApprovalAsked(ApprovalAskedData),
    /// `approval/decided` — approval outcome.
    #[serde(rename = "approval/decided")]
    ApprovalDecided(ApprovalDecidedData),
    /// `approval/policy` — active approval policy.
    #[serde(rename = "approval/policy")]
    ApprovalPolicy(ApprovalPolicyData),
    /// `assistant/attempt` — provider stream of one assistant attempt.
    #[serde(rename = "assistant/attempt")]
    AssistantAttempt(AssistantAttemptData),
    /// `assistant/message` — surface assistant message.
    #[serde(rename = "assistant/message")]
    AssistantMessage(AssistantMessageData),
    /// `command/done` — slash command finished.
    #[serde(rename = "command/done")]
    CommandDone(CommandDoneData),
    /// `command/run` — slash command started.
    #[serde(rename = "command/run")]
    CommandRun(CommandRunData),
    /// `compaction/end` — compaction finished.
    #[serde(rename = "compaction/end")]
    CompactionEnd(CompactionEndData),
    /// `compaction/prune` — events shadowed by a compaction summary.
    #[serde(rename = "compaction/prune")]
    CompactionPrune(CompactionPruneData),
    /// `compaction/start` — compaction started.
    #[serde(rename = "compaction/start")]
    CompactionStart(CompactionStartData),
    /// `compaction/summary` — compaction result.
    #[serde(rename = "compaction/summary")]
    CompactionSummary(Box<CompactionSummaryData>),
    /// `deliverables/presented` — deliverable files presented.
    #[serde(rename = "deliverables/presented")]
    DeliverablesPresented(DeliverablesPresentedData),
    /// `developer/message` — surface developer message.
    #[serde(rename = "developer/message")]
    DeveloperMessage(DeveloperMessageData),
    /// `feedback/message-delete` — message feedback removed.
    #[serde(rename = "feedback/message-delete")]
    FeedbackMessageDelete(FeedbackMessageDeleteData),
    /// `feedback/message-put` — message feedback stored.
    #[serde(rename = "feedback/message-put")]
    FeedbackMessagePut(FeedbackMessagePutData),
    /// `feedback/record` — free-form feedback.
    #[serde(rename = "feedback/record")]
    FeedbackRecord(FeedbackRecordData),
    /// `fleet/interaction-closed` — audit of an answered or withdrawn wait.
    #[serde(rename = "fleet/interaction-closed")]
    FleetInteractionClosed(FleetInteractionClosed),
    /// `fleet/interaction-requested` — a live run opened an interaction.
    #[serde(rename = "fleet/interaction-requested")]
    FleetInteractionRequested(FleetInteraction),
    /// `goal/change` — goal mutation.
    #[serde(rename = "goal/change")]
    GoalChange(GoalChangeData),
    /// `hook/invoked` — a hook fired.
    #[serde(rename = "hook/invoked")]
    HookInvoked(HookInvokedData),
    /// `hook/result` — hook outcome.
    #[serde(rename = "hook/result")]
    HookResult(HookResultData),
    /// `image/offload` — images offloaded from the log.
    #[serde(rename = "image/offload")]
    ImageOffload(ImageOffloadData),
    /// `job/registered` — background job registered.
    #[serde(rename = "job/registered")]
    JobRegistered(JobRegisteredData),
    /// `job/settled` — background job settled.
    #[serde(rename = "job/settled")]
    JobSettled(JobSettledData),
    /// `llm/retry` — LLM retry decision.
    #[serde(rename = "llm/retry")]
    LlmRetry(LlmRetryData),
    /// `llm/retry-started` — LLM retry sequence started.
    #[serde(rename = "llm/retry-started")]
    LlmRetryStarted(LlmRetryStartedData),
    /// `model/selection` — active model changed.
    #[serde(rename = "model/selection")]
    ModelSelection(ModelSelectionData),
    /// `permission/preset` — active permission preset.
    #[serde(rename = "permission/preset")]
    PermissionPreset(PermissionPresetData),
    /// `plan/mode` — plan mode toggled.
    #[serde(rename = "plan/mode")]
    PlanMode(PlanModeData),
    /// `request/context` — request context of a model call.
    #[serde(rename = "request/context")]
    RequestContext(RequestContextData),
    /// `request/header` — epoch header of a model call.
    #[serde(rename = "request/header")]
    RequestHeader(RequestHeaderData),
    /// `sandbox/mode` — active sandbox mode.
    #[serde(rename = "sandbox/mode")]
    SandboxMode(SandboxModeData),
    /// `schedule/change` — legacy session-local schedule mutation.
    #[serde(rename = "schedule/change")]
    ScheduleChange(ScheduleChangeData),
    /// `session-log-deepseek/delivery-accepted` — delivery checkpoint.
    #[serde(rename = "session-log-deepseek/delivery-accepted")]
    SessionLogDeepseekDeliveryAccepted(SessionLogDeepseekDeliveryAcceptedData),
    /// `session/end-seed` — seed events of a resumed session end here.
    #[serde(rename = "session/end-seed")]
    SessionEndSeed(SessionEndSeedData),
    /// `session/title` — session title set.
    #[serde(rename = "session/title")]
    SessionTitle(SessionTitleData),
    /// `session/title-llm-request` — title generation call.
    #[serde(rename = "session/title-llm-request")]
    SessionTitleLlmRequest(SessionTitleLlmRequestData),
    /// `step/end` — step ended.
    #[serde(rename = "step/end")]
    StepEnd(StepEndData),
    /// `step/start` — step started.
    #[serde(rename = "step/start")]
    StepStart(StepStartData),
    /// `subagent/catalog` — parent-owned subagent catalog entry.
    #[serde(rename = "subagent/catalog")]
    SubagentCatalog(SubagentCatalogData),
    /// `subagent/descriptor` — subagent descriptor.
    #[serde(rename = "subagent/descriptor")]
    SubagentDescriptor(SubagentDescriptorData),
    /// `subagent/model-selection-policy` — allowed subagent models.
    #[serde(rename = "subagent/model-selection-policy")]
    SubagentModelSelectionPolicy(SubagentModelSelectionPolicyData),
    /// `system/message` — surface system message.
    #[serde(rename = "system/message")]
    SystemMessage(SystemMessageData),
    /// `team/member` — team member record.
    #[serde(rename = "team/member")]
    TeamMember(TeamMemberData),
    /// `team/message/delivered` — team message delivered.
    #[serde(rename = "team/message/delivered")]
    TeamMessageDelivered(TeamMessageDeliveredData),
    /// `team/message/queued` — team message queued.
    #[serde(rename = "team/message/queued")]
    TeamMessageQueued(TeamMessageQueuedData),
    /// `team/mode` — team mode toggled.
    #[serde(rename = "team/mode")]
    TeamMode(TeamModeData),
    /// `team/task` — team task record.
    #[serde(rename = "team/task")]
    TeamTask(TeamTaskData),
    /// `todo/write` — todo list replaced.
    #[serde(rename = "todo/write")]
    TodoWrite(TodoWriteData),
    /// `tool-workflow/agent-end` — workflow agent finished.
    #[serde(rename = "tool-workflow/agent-end")]
    ToolWorkflowAgentEnd(ToolWorkflowAgentEndData),
    /// `tool-workflow/agent-start` — workflow agent started.
    #[serde(rename = "tool-workflow/agent-start")]
    ToolWorkflowAgentStart(ToolWorkflowAgentStartData),
    /// `tool-workflow/run-end` — workflow run ended.
    #[serde(rename = "tool-workflow/run-end")]
    ToolWorkflowRunEnd(ToolWorkflowRunEndData),
    /// `tool-workflow/run-start` — workflow run started.
    #[serde(rename = "tool-workflow/run-start")]
    ToolWorkflowRunStart(ToolWorkflowRunStartData),
    /// `tool/call` — tool call dispatched.
    #[serde(rename = "tool/call")]
    ToolCall(ToolCallData),
    /// `tool/ptc-dispatch` — PTC dispatch finished.
    #[serde(rename = "tool/ptc-dispatch")]
    ToolPtcDispatch(ToolPtcDispatchData),
    /// `tool/ptc-dispatch-start` — PTC dispatch started.
    #[serde(rename = "tool/ptc-dispatch-start")]
    ToolPtcDispatchStart(ToolPtcDispatchStartData),
    /// `tool/result` — surface tool result message.
    #[serde(rename = "tool/result")]
    ToolResult(ToolResultData),
    /// `turn/end` — turn ended.
    #[serde(rename = "turn/end")]
    TurnEnd(TurnEndData),
    /// `turn/start` — turn started.
    #[serde(rename = "turn/start")]
    TurnStart(TurnStartData),
    /// `user/message` — surface user message.
    #[serde(rename = "user/message")]
    UserMessage(UserMessage),
    /// `web/deepseek-search-llm-request` — DeepSeek search LLM call.
    #[serde(rename = "web/deepseek-search-llm-request")]
    WebDeepseekSearchLlmRequest(WebDeepseekSearchLlmRequestData),
    /// `working-directory/change` — session cwd changed.
    #[serde(rename = "working-directory/change")]
    WorkingDirectoryChange(WorkingDirectoryChangeData),
    /// `workspace-root/change` — workspace root changed.
    #[serde(rename = "workspace-root/change")]
    WorkspaceRootChange(WorkspaceRootChangeData),
    /// `workspace/changes` — workspace changed during a turn.
    #[serde(rename = "workspace/changes")]
    WorkspaceChanges(WorkspaceChangesData),
}

impl SessionEventKind {
    /// Every `type` discriminator of the union, in `index.json` order.
    pub const ALL_TYPES: [&'static str; 67] = [
        "action-cards/decision",
        "agent-preset/selected",
        "agent/inbox/spliced",
        "approval/asked",
        "approval/decided",
        "approval/policy",
        "assistant/attempt",
        "assistant/message",
        "command/done",
        "command/run",
        "compaction/end",
        "compaction/prune",
        "compaction/start",
        "compaction/summary",
        "deliverables/presented",
        "developer/message",
        "feedback/message-delete",
        "feedback/message-put",
        "feedback/record",
        "fleet/interaction-closed",
        "fleet/interaction-requested",
        "goal/change",
        "hook/invoked",
        "hook/result",
        "image/offload",
        "job/registered",
        "job/settled",
        "llm/retry",
        "llm/retry-started",
        "model/selection",
        "permission/preset",
        "plan/mode",
        "request/context",
        "request/header",
        "sandbox/mode",
        "schedule/change",
        "session-log-deepseek/delivery-accepted",
        "session/end-seed",
        "session/title",
        "session/title-llm-request",
        "step/end",
        "step/start",
        "subagent/catalog",
        "subagent/descriptor",
        "subagent/model-selection-policy",
        "system/message",
        "team/member",
        "team/message/delivered",
        "team/message/queued",
        "team/mode",
        "team/task",
        "todo/write",
        "tool-workflow/agent-end",
        "tool-workflow/agent-start",
        "tool-workflow/run-end",
        "tool-workflow/run-start",
        "tool/call",
        "tool/ptc-dispatch",
        "tool/ptc-dispatch-start",
        "tool/result",
        "turn/end",
        "turn/start",
        "user/message",
        "web/deepseek-search-llm-request",
        "working-directory/change",
        "workspace-root/change",
        "workspace/changes",
    ];
}

// ---------------------------------------------------------------------------
// Payload types (`data` of each event), in `index.json` order.
// ---------------------------------------------------------------------------

/// Payload of `action-cards/decision` (`ActionCardFields` carrier).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActionCardsDecisionData {
    /// Action card id.
    pub card_id: ActionCardId,
    /// Action taken on the card.
    pub action: String,
    /// Card phase.
    pub phase: String,
    /// Kind-defined card fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Map<String, Value>>,
}

/// Payload of `agent-preset/selected`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentPresetSelectedData {
    /// Selected agent preset.
    pub agent_preset: String,
}

/// Splice target of `agent/inbox/spliced`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InboxTarget {
    /// Inbox of the next turn.
    #[serde(rename = "next-turn")]
    NextTurn,
    /// Inbox of the next step.
    #[serde(rename = "next-step")]
    NextStep,
}

/// Payload of `agent/inbox/spliced`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentInboxSplicedData {
    /// Which inbox was spliced.
    pub target: InboxTarget,
    /// Splice start index.
    pub start: i64,
    /// Number of removed entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_count: Option<i64>,
    /// Inserted user messages.
    pub inserted: Vec<UserMessage>,
    /// `canceled` when the splice was cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<InboxSpliceOutcome>,
}

/// Payload of `approval/asked`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalAskedData {
    /// Approval request id.
    pub id: ApprovalRequestId,
    /// Tool awaiting approval.
    pub tool_name: String,
    /// Tool call awaiting approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<ToolCallId>,
    /// Reason shown to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Outcome of an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalOutcome {
    /// Allowed this once.
    #[serde(rename = "allowed-once")]
    AllowedOnce,
    /// Rejected.
    #[serde(rename = "rejected")]
    Rejected,
    /// Cancelled.
    #[serde(rename = "cancelled")]
    Cancelled,
    /// The approval channel was unavailable (session events only).
    #[serde(rename = "unavailable")]
    Unavailable,
}

/// Payload of `approval/decided`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecidedData {
    /// Approval request id.
    pub id: ApprovalRequestId,
    /// Decision.
    pub outcome: ApprovalOutcome,
}

/// Approval policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApprovalPolicy {
    /// Ask before guarded actions.
    #[serde(rename = "ask")]
    Ask,
    /// Never ask.
    #[serde(rename = "never")]
    Never,
}

/// Payload of `approval/policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalPolicyData {
    /// Active policy.
    pub policy: ApprovalPolicy,
    /// `delegation` when inherited from a delegating parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DelegationSource>,
}

/// Payload of `assistant/attempt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAttemptData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// Recorded provider stream.
    pub stream: Vec<AssistantStreamRecord>,
}

/// Payload of `assistant/message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMessageData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// The assistant message.
    pub message: AssistantMessage,
    /// Recorded provider stream (embeds the provider record).
    pub stream: Vec<AssistantStreamRecord>,
    /// Token usage of the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Marker: the stream was interrupted (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<bool>,
}

/// Kind of a finished command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommandDoneKind {
    /// Command succeeded.
    #[serde(rename = "success")]
    Success,
    /// Command failed.
    #[serde(rename = "error")]
    Error,
}

/// Payload of `command/done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandDoneData {
    /// Command id.
    pub command_id: CommandId,
    /// Success or error.
    pub kind: CommandDoneKind,
    /// Result text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Seq of the event the command produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_event_seq: Option<SessionSeq>,
}

/// Source of a slash command (`CommandSourceMap`; currently only `user`,
/// merge-extensible, extra fields preserved).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSource {
    /// Source kind.
    pub kind: String,
    /// Extra fields of merge-extended sources.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Payload of `command/run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandRunData {
    /// Command id.
    pub command_id: CommandId,
    /// Command name.
    pub name: String,
    /// Raw argument string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    /// Command source.
    pub source: CommandSource,
}

/// Inclusive seq range shadowed by a compaction (`shadowedRange`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowedRange {
    /// First shadowed seq.
    pub start: SessionSeq,
    /// Last shadowed seq.
    pub end: SessionSeq,
}

/// Payload of `compaction/end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompactionEndData {
    /// Compaction run id.
    pub compaction_id: CompactionId,
    /// Command that requested the compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<CommandId>,
    /// Turn the compaction covers; `null` when turnless (required, nullable).
    pub turn: Option<i64>,
    /// Failure message, when the compaction failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Payload of `compaction/prune`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompactionPruneData {
    /// Inclusive shadowed seq range.
    pub shadowed_range: ShadowedRange,
    /// Individually shadowed seqs.
    pub shadowed_seqs: Vec<SessionSeq>,
    /// Token count shadowed by the prune.
    pub shadowed_token_count: i64,
}

/// Payload of `compaction/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompactionStartData {
    /// Compaction run id.
    pub compaction_id: CompactionId,
    /// Command that requested the compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<CommandId>,
    /// Turn the compaction covers; `null` when turnless (required, nullable).
    pub turn: Option<i64>,
}

/// Payload of `compaction/summary`.
///
/// The contract keeps this object open (`additionalProperties: true`) and
/// couples `rawOutput` with `llmStreamCall: true`; unknown fields are
/// preserved in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSummaryData {
    /// Compaction run id.
    pub compaction_id: CompactionId,
    /// Command that requested the compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<CommandId>,
    /// Summary blocks replacing the shadowed range.
    pub summary: Vec<ContentBlock>,
    /// Inclusive shadowed seq range.
    pub shadowed_range: ShadowedRange,
    /// Individually shadowed seqs.
    pub shadowed_seqs: Vec<SessionSeq>,
    /// Token count shadowed by the summary.
    pub shadowed_token_count: i64,
    /// Provider that produced the summary.
    pub provider: String,
    /// Model that produced the summary.
    pub model: String,
    /// Output token cap of the summary call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    /// Token usage of the summary call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Raw model output, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Vec<ContentBlock>>,
    /// Marker: the summary came from an LLM stream call (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_stream_call: Option<bool>,
    /// Open contract extension fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One presented deliverable file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverableFile {
    /// File path.
    pub path: String,
    /// File description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Payload of `deliverables/presented`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeliverablesPresentedData {
    /// Turn number.
    pub turn: i64,
    /// Tool call that presented the deliverables.
    pub call_id: ToolCallId,
    /// Presented files.
    pub files: Vec<DeliverableFile>,
}

/// Payload of `developer/message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeveloperMessageData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// The developer message.
    pub message: DeveloperMessage,
    /// Request header seq; present exactly when tool additions are present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_seq: Option<SessionSeq>,
}

/// Payload of `feedback/message-delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeedbackMessageDeleteData {
    /// Owning session id.
    pub session_id: SessionId,
    /// Message the feedback referred to.
    pub message_id: MessageId,
}

/// Feedback category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FeedbackCategory {
    /// Task result quality.
    #[serde(rename = "task-result")]
    TaskResult,
    /// Instruction following.
    #[serde(rename = "instruction-following")]
    InstructionFollowing,
    /// Product interaction.
    #[serde(rename = "product-interaction")]
    ProductInteraction,
    /// Service stability.
    #[serde(rename = "service-stability")]
    ServiceStability,
    /// Resource cost.
    #[serde(rename = "resource-cost")]
    ResourceCost,
    /// Security/privacy/permission.
    #[serde(rename = "security-privacy-permission")]
    SecurityPrivacyPermission,
    /// Anything else.
    #[serde(rename = "other")]
    Other,
}

/// Feedback rating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FeedbackRating {
    /// Positive.
    #[serde(rename = "positive")]
    Positive,
    /// Negative.
    #[serde(rename = "negative")]
    Negative,
}

/// Stored message feedback (`feedback/message-put` item).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MessageFeedbackItem {
    /// Message the feedback refers to.
    pub message_id: MessageId,
    /// Rating.
    pub rating: FeedbackRating,
    /// Free-form note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<FeedbackCategory>,
    /// Feedback record version.
    pub version: MessageFeedbackVersion,
    /// Host-assigned creation time.
    pub created_at: TimestampMs,
    /// Most recent material update time.
    pub updated_at: TimestampMs,
}

/// Payload of `feedback/message-put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeedbackMessagePutData {
    /// Owning session id.
    pub session_id: SessionId,
    /// Stored feedback item.
    pub item: MessageFeedbackItem,
}

/// Payload of `feedback/record` (both members optional).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackRecordData {
    /// Free-form feedback text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Feedback category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<FeedbackCategory>,
}

/// Snapshot of a goal (`GoalSnapshot`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoalSnapshot {
    /// Goal id.
    pub id: GoalId,
    /// Goal revision.
    pub revision: i64,
    /// Objective text.
    pub objective: String,
    /// Current phase.
    pub phase: GoalPhase,
    /// Why the goal is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<GoalBlockedReason>,
    /// Maximum number of goal rounds.
    pub max_goal_rounds: i64,
}

/// Goal phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GoalPhase {
    /// Active.
    #[serde(rename = "active")]
    Active,
    /// Paused.
    #[serde(rename = "paused")]
    Paused,
    /// Blocked.
    #[serde(rename = "blocked")]
    Blocked,
    /// Complete.
    #[serde(rename = "complete")]
    Complete,
}

/// Why a goal is blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalBlockedReason {
    /// Machine-readable code.
    pub code: String,
    /// Human-readable message.
    pub message: String,
}

/// Reference to a goal (`GoalRef`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalRef {
    /// Goal id.
    pub id: GoalId,
    /// Goal revision.
    pub revision: i64,
}

/// Shared payload of the snapshot goal operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoalSnapshotChange {
    /// Record kind (`goal/change`).
    pub kind: GoalChangeKind,
    /// Record version (currently always `1`).
    pub version: u64,
    /// Goal snapshot after the operation.
    pub goal: GoalSnapshot,
    /// Rounds started so far.
    pub rounds_started: i64,
    /// Creation time of the goal.
    pub created_at: TimestampMs,
    /// Update time of the goal.
    pub updated_at: TimestampMs,
}

/// Payload of the `clear` goal operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoalClearChange {
    /// Record kind (`goal/change`).
    pub kind: GoalChangeKind,
    /// Record version (currently always `1`).
    pub version: u64,
    /// Cleared goal reference.
    pub cleared: GoalRef,
    /// Clear time.
    pub cleared_at: TimestampMs,
}

/// Payload of `goal/change` (`GoalChangeMeta`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation")]
pub enum GoalChangeData {
    /// Goal created.
    #[serde(rename = "create")]
    Create(GoalSnapshotChange),
    /// Goal edited.
    #[serde(rename = "edit")]
    Edit(GoalSnapshotChange),
    /// Goal paused.
    #[serde(rename = "pause")]
    Pause(GoalSnapshotChange),
    /// Goal resumed.
    #[serde(rename = "resume")]
    Resume(GoalSnapshotChange),
    /// Goal completed.
    #[serde(rename = "complete")]
    Complete(GoalSnapshotChange),
    /// Goal blocked.
    #[serde(rename = "block")]
    Block(GoalSnapshotChange),
    /// Goal cleared.
    #[serde(rename = "clear")]
    Clear(GoalClearChange),
}

/// Hook dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookDialect {
    /// Claude Code hook protocol.
    #[serde(rename = "claude-code")]
    ClaudeCode,
    /// Codex hook protocol.
    #[serde(rename = "codex")]
    Codex,
}

/// Payload of `hook/invoked`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HookInvokedData {
    /// Turn number.
    pub turn: i64,
    /// Hook point (e.g. `PreToolUse`).
    pub point: String,
    /// Hook dialect.
    pub dialect: HookDialect,
    /// Matcher that selected the handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// Handler id.
    pub handler_id: String,
}

/// Payload of `hook/result`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HookResultData {
    /// Turn number.
    pub turn: i64,
    /// Hook point.
    pub point: String,
    /// Handler id.
    pub handler_id: String,
    /// Hook decision (dialect vocabulary).
    pub decision: String,
    /// Handler exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// Truncated handler stderr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_summary: Option<String>,
    /// Handler wall time in milliseconds.
    pub duration_ms: f64,
}

/// One offload target of `image/offload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageOffloadTarget {
    /// Seq of the event whose images were offloaded.
    pub seq: SessionSeq,
    /// Indexes of the offloaded images within the event.
    pub image_indexes: Vec<i64>,
}

/// Payload of `image/offload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageOffloadData {
    /// Offload targets (at least one).
    pub targets: Vec<ImageOffloadTarget>,
}

/// Tool call a background job belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobToolCall {
    /// Tool call id.
    pub call_id: ToolCallId,
    /// Root tool call id.
    pub root_call_id: ToolCallId,
}

/// Payload of `job/registered`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobRegisteredData {
    /// Job id.
    pub job_id: JobId,
    /// Owning session id.
    pub owner: SessionId,
    /// Job kind.
    pub kind: String,
    /// Human-readable label.
    pub label: String,
    /// Start time.
    pub started_at: TimestampMs,
    /// Tool call the job belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<JobToolCall>,
}

/// Terminal job status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobStatus {
    /// Completed.
    #[serde(rename = "completed")]
    Completed,
    /// Killed.
    #[serde(rename = "killed")]
    Killed,
    /// Failed.
    #[serde(rename = "failed")]
    Failed,
}

/// Why a job settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobCause {
    /// The producer finished it.
    #[serde(rename = "producer")]
    Producer,
    /// It was killed.
    #[serde(rename = "kill")]
    Kill,
    /// Runtime teardown.
    #[serde(rename = "teardown")]
    Teardown,
}

/// Payload of `job/settled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobSettledData {
    /// Job id.
    pub job_id: JobId,
    /// Owning session id.
    pub owner: SessionId,
    /// Job kind.
    pub kind: String,
    /// Human-readable label.
    pub label: String,
    /// Start time.
    pub started_at: TimestampMs,
    /// Tool call the job belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<JobToolCall>,
    /// Finish time.
    pub finished_at: TimestampMs,
    /// Terminal status.
    pub status: JobStatus,
    /// Why the job settled.
    pub cause: JobCause,
    /// Whether the producer reported the outcome itself.
    pub producer_reported: bool,
    /// Additional detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Payload of `llm/retry` (`LlmRetryEventData`); the `always` mode carries no
/// `maxRetries`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all_fields = "camelCase")]
pub enum LlmRetryData {
    /// Bounded retries (`normal`).
    #[serde(rename = "normal")]
    Normal {
        /// Retry sequence id.
        retry_id: RetryId,
        /// Turn number.
        turn: i64,
        /// Step number.
        step: i64,
        /// Provider id.
        provider: String,
        /// Retry policy key.
        policy_key: String,
        /// Retry attempt number.
        retry: i64,
        /// Configured maximum attempts.
        max_retries: i64,
        /// Delay before the retry.
        delay_ms: f64,
        /// Failure being retried.
        failure: LlmFailure,
    },
    /// Unbounded retries (`always`).
    #[serde(rename = "always")]
    Always {
        /// Retry sequence id.
        retry_id: RetryId,
        /// Turn number.
        turn: i64,
        /// Step number.
        step: i64,
        /// Provider id.
        provider: String,
        /// Retry policy key.
        policy_key: String,
        /// Retry attempt number.
        retry: i64,
        /// Delay before the retry.
        delay_ms: f64,
        /// Failure being retried.
        failure: LlmFailure,
    },
}

/// Payload of `llm/retry-started`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LlmRetryStartedData {
    /// Retry sequence id.
    pub retry_id: RetryId,
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// Retry attempt number.
    pub retry: i64,
}

/// Payload of `model/selection` (`ModelSelection`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelSelectionData {
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// Reasoning effort id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortId>,
}

/// Payload of `permission/preset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionPresetData {
    /// Active permission preset.
    pub preset: String,
}

/// Payload of `plan/mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanModeData {
    /// Whether plan mode is active.
    pub active: bool,
}

/// Payload of `request/context` (`RequestContext`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestContextData {
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// Context window size in tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    /// How the system prompt is updated (`in-history`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_update: Option<SystemPromptUpdate>,
}

/// Epoch header of a model call (`EpochHeader`); `system` is
/// persistence-reserved and never present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EpochHeader {
    /// Call configuration.
    pub config: LlmCallConfig,
    /// Which config fields the adapter defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_defaults: Option<LlmCallConfigAdapterDefaults>,
    /// Tool schemas offered to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSchema>>,
}

/// Why a request header was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RequestHeaderReason {
    /// First call of the session.
    #[serde(rename = "initial")]
    Initial,
    /// Session resumed.
    #[serde(rename = "resume")]
    Resume,
    /// Call configuration changed.
    #[serde(rename = "change")]
    Change,
    /// A new series of calls started.
    #[serde(rename = "series")]
    Series,
}

/// Payload of `request/header`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestHeaderData {
    /// Epoch header.
    pub header: EpochHeader,
    /// Why the header was written.
    pub reason: RequestHeaderReason,
    /// Marker: this header starts a series (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starts_series: Option<bool>,
}

/// Sandbox mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxMode {
    /// Read-only.
    #[serde(rename = "read-only")]
    ReadOnly,
    /// Workspace writes allowed.
    #[serde(rename = "workspace-write")]
    WorkspaceWrite,
    /// Unrestricted.
    #[serde(rename = "danger-full-access")]
    DangerFullAccess,
}

impl SandboxMode {
    /// Stable mode spelling used by permission presets and configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }
}

/// Payload of `sandbox/mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxModeData {
    /// Active mode.
    pub mode: SandboxMode,
    /// `delegation` when inherited from a delegating parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DelegationSource>,
}

/// Legacy session-local schedule record (`LegacyScheduleRecord`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum LegacySchedule {
    /// Fire once after a delay (`after`).
    #[serde(rename = "after")]
    After {
        /// Schedule entry id.
        id: ScheduleId,
        /// Optional title (v1 records may lack it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Prompt to run.
        prompt: String,
        /// Delay in seconds.
        after_seconds: i64,
        /// Scheduling time (ISO 8601).
        scheduled_at: String,
    },
    /// Fire once at a time (`at`).
    #[serde(rename = "at")]
    At {
        /// Schedule entry id.
        id: ScheduleId,
        /// Optional title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Prompt to run.
        prompt: String,
        /// Scheduling time (ISO 8601).
        scheduled_at: String,
    },
    /// Fire periodically (`every`).
    #[serde(rename = "every")]
    Every {
        /// Schedule entry id.
        id: ScheduleId,
        /// Optional title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Prompt to run.
        prompt: String,
        /// Period in seconds.
        every_seconds: i64,
        /// Scheduling time (ISO 8601).
        scheduled_at: String,
    },
}

/// Payload of `schedule/change` (`ScheduleChange`, historical v1 records).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all_fields = "camelCase")]
pub enum ScheduleChangeData {
    /// Entry created.
    #[serde(rename = "create")]
    Create {
        /// Record version (always `1`).
        version: u64,
        /// Created schedule entry.
        schedule: LegacySchedule,
    },
    /// Entry deleted.
    #[serde(rename = "delete")]
    Delete {
        /// Record version (always `1`).
        version: u64,
        /// Deleted entry id.
        id: ScheduleId,
    },
    /// Entry dispatched.
    #[serde(rename = "dispatch")]
    Dispatch {
        /// Record version (always `1`).
        version: u64,
        /// Dispatched entry id.
        id: ScheduleId,
        /// Acceptance time (ISO 8601), when acknowledged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accepted_at: Option<String>,
    },
}

/// Payload of `session-log-deepseek/delivery-accepted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionLogDeepseekDeliveryAcceptedData {
    /// Session id.
    pub session_id: SessionId,
    /// Session format version of the delivered log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_format_version: Option<i64>,
    /// Delivery was accepted through this seq.
    pub through_seq: SessionSeq,
}

/// Payload of `session/end-seed`. Empty unless the marker is present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEndSeedData {
    /// Marker: the log prefix was inherited (`true` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited: Option<bool>,
}

/// Source of a session title (`SessionTitleSource`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum SessionTitleSource {
    /// Derived without a model call (`fallback`).
    #[serde(rename = "fallback")]
    Fallback,
    /// Produced by a title provider (`provider`).
    #[serde(rename = "provider")]
    Provider {
        /// Title provider id.
        provider: SessionTitleProviderId,
        /// Model route used.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelRoute>,
    },
    /// Set by the user (`user`).
    #[serde(rename = "user")]
    User,
}

/// Provider/model pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRoute {
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
}

/// Payload of `session/title`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTitleData {
    /// The title.
    pub title: String,
    /// Seqs of the messages the title covers.
    pub message_seqs: Vec<SessionSeq>,
    /// Title source.
    pub source: SessionTitleSource,
}

/// Payload of `session/title-llm-request`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTitleLlmRequestData {
    /// Title provider id.
    pub title_provider: SessionTitleProviderId,
    /// Seqs of the messages summarized.
    pub message_seqs: Vec<SessionSeq>,
    /// Model route of the title call.
    pub route: ModelRoute,
    /// System prompt of the title call.
    pub system: String,
    /// Messages of the title call.
    pub messages: Vec<Message>,
    /// Output token cap.
    pub max_tokens: i64,
    /// Reasoning effort id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortId>,
}

/// Payload of `step/end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepEndData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
}

/// Payload of `step/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepStartData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
}

/// Mode of a subagent catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubagentCatalogMode {
    /// One-shot subagent.
    #[serde(rename = "one-shot")]
    OneShot,
    /// Continuable subagent.
    #[serde(rename = "continuable")]
    Continuable,
    /// Unknown mode (historical record).
    #[serde(rename = "unknown")]
    Unknown,
    /// External subagent.
    #[serde(rename = "external")]
    External,
}

/// Payload of `subagent/catalog` (`SubagentCatalogEvent`).
///
/// The schema is a version x mode union (v0-v3); the members share one shape,
/// so it is modelled as a single struct. Per-variant field requirements
/// (`label`/`name`) are the writer's business.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentCatalogData {
    /// Record version.
    pub version: i64,
    /// Child session id.
    pub child_id: SessionId,
    /// Child creation time.
    pub child_created_at: TimestampMs,
    /// Subagent mode.
    pub mode: SubagentCatalogMode,
    /// Human-readable label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Registry name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Tool allow/deny filter of a continuable subagent descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolFilter {
    /// Allowed tool names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Denied tool names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<String>>,
}

/// Payload of `subagent/descriptor` (`SubagentDescriptorData`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all_fields = "camelCase")]
pub enum SubagentDescriptorData {
    /// One-shot subagent.
    #[serde(rename = "one-shot")]
    OneShot {
        /// Descriptor version (current writers stamp `3`).
        version: i64,
        /// Provider id.
        provider: String,
        /// Human-readable label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Continuable subagent; historical records may carry composition fields.
    #[serde(rename = "continuable")]
    Continuable {
        /// Descriptor version (current writers stamp `3`).
        version: i64,
        /// Provider id.
        provider: String,
        /// Human-readable label.
        label: String,
        /// Agent provider override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_provider: Option<String>,
        /// Agent model override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_model: Option<String>,
        /// Agent reasoning effort override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_reasoning_effort: Option<ReasoningEffortId>,
        /// Persona override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persona: Option<String>,
        /// Tool allow/deny filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_filter: Option<ToolFilter>,
    },
}

/// Payload of `subagent/model-selection-policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentModelSelectionPolicyData {
    /// Model routes subagents may select.
    pub allowed_models: Vec<ModelRoute>,
}

/// Payload of `system/message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemMessageData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// The system message.
    pub message: SystemMessage,
}

/// Context of a team member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TeamMemberContext {
    /// Fresh context.
    #[serde(rename = "fresh")]
    Fresh,
    /// Forked context.
    #[serde(rename = "fork")]
    Fork,
}

/// Phase of a team member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TeamMemberPhase {
    /// Being provisioned.
    #[serde(rename = "provisioning")]
    Provisioning,
    /// Active.
    #[serde(rename = "active")]
    Active,
    /// Failed.
    #[serde(rename = "failed")]
    Failed,
}

/// Team member record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamMemberRecord {
    /// Member session id.
    pub id: SessionId,
    /// Member name.
    pub name: String,
    /// Member description.
    pub description: String,
    /// Provider id.
    pub provider: String,
    /// Context mode.
    pub context: TeamMemberContext,
    /// Lifecycle phase.
    pub phase: TeamMemberPhase,
    /// Failure message, when `phase` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Payload of `team/member`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TeamMemberData {
    /// Record version (always `2`).
    pub version: u64,
    /// Team id.
    pub team_id: TeamId,
    /// Member record.
    pub member: TeamMemberRecord,
}

/// Payload of `team/message/delivered`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TeamMessageDeliveredData {
    /// Record version (always `2`).
    pub version: u64,
    /// Team id.
    pub team_id: TeamId,
    /// Delivered message id.
    pub message_id: TeamMessageId,
    /// Recipient session id.
    pub target_id: SessionId,
}

/// Team message record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TeamMessageRecord {
    /// Message id.
    pub id: TeamMessageId,
    /// Sender session id.
    pub sender_id: SessionId,
    /// Sender display name.
    pub sender_name: String,
    /// Recipient session id.
    pub target_id: SessionId,
    /// Message content.
    pub content: Vec<ContentBlock>,
}

/// Payload of `team/message/queued`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TeamMessageQueuedData {
    /// Record version (always `2`).
    pub version: u64,
    /// Team id.
    pub team_id: TeamId,
    /// Queued message.
    pub message: TeamMessageRecord,
}

/// Payload of `team/mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamModeData {
    /// Whether team mode is enabled.
    pub enabled: bool,
}

/// Team task status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TeamTaskStatus {
    /// Pending.
    #[serde(rename = "pending")]
    Pending,
    /// In progress.
    #[serde(rename = "in_progress")]
    InProgress,
    /// Completed.
    #[serde(rename = "completed")]
    Completed,
    /// Deleted.
    #[serde(rename = "deleted")]
    Deleted,
}

/// Team task record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TeamTaskRecord {
    /// Task id.
    pub id: TeamTaskId,
    /// Task revision.
    pub revision: i64,
    /// Short subject.
    pub subject: String,
    /// Long description.
    pub description: String,
    /// Status.
    pub status: TeamTaskStatus,
    /// Owner session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<SessionId>,
    /// Owner display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// Tasks blocking this one.
    pub blocked_by: Vec<TeamTaskId>,
    /// Write scopes granted to the task.
    pub write_scopes: Vec<String>,
}

/// Payload of `team/task`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TeamTaskData {
    /// Record version (always `2`).
    pub version: u64,
    /// Team id.
    pub team_id: TeamId,
    /// Task record.
    pub task: TeamTaskRecord,
}

/// Todo entry status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TodoStatus {
    /// Pending.
    #[serde(rename = "pending")]
    Pending,
    /// In progress.
    #[serde(rename = "in_progress")]
    InProgress,
    /// Completed.
    #[serde(rename = "completed")]
    Completed,
}

/// One todo entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    /// Entry text.
    pub content: String,
    /// Entry status.
    pub status: TodoStatus,
}

/// Payload of `todo/write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoWriteData {
    /// The full todo list.
    pub todos: Vec<TodoItem>,
}

/// Outcome of a workflow agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkflowAgentOutcome {
    /// Completed.
    #[serde(rename = "completed")]
    Completed,
    /// Failed.
    #[serde(rename = "failed")]
    Failed,
    /// Cancelled.
    #[serde(rename = "cancelled")]
    Cancelled,
}

/// Payload of `tool-workflow/agent-end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolWorkflowAgentEndData {
    /// Workflow run id.
    pub run_id: WorkflowRunId,
    /// Agent index within the run.
    pub seq: i64,
    /// Outcome.
    pub outcome: WorkflowAgentOutcome,
}

/// Payload of `tool-workflow/agent-start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolWorkflowAgentStartData {
    /// Workflow run id.
    pub run_id: WorkflowRunId,
    /// Agent index within the run.
    pub seq: i64,
    /// Human-readable label.
    pub label: String,
    /// Workflow phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Child session id.
    pub child_id: SessionId,
}

/// Why a workflow run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkflowRunStopReason {
    /// Completed.
    Completed,
    /// Cancelled.
    Cancelled,
    /// Errored.
    Error,
}

/// Payload of `tool-workflow/run-end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolWorkflowRunEndData {
    /// Workflow run id.
    pub run_id: WorkflowRunId,
    /// Why the run ended.
    pub stop_reason: WorkflowRunStopReason,
}

/// Payload of `tool-workflow/run-start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolWorkflowRunStartData {
    /// Workflow run id.
    pub run_id: WorkflowRunId,
    /// Workflow name.
    pub name: String,
}

/// Payload of `tool/call`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolCallData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// Tool call id.
    pub call_id: ToolCallId,
    /// Tool name.
    pub name: String,
    /// Raw JSON arguments exactly as the model produced them (unparsed).
    pub arguments: String,
}

/// Payload of `tool/ptc-dispatch-start` (`PtcDispatchStartEventData`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolPtcDispatchStartData {
    /// Root tool call id.
    pub root_call_id: ToolCallId,
    /// Parent tool call id.
    pub parent_call_id: ToolCallId,
    /// Sub tool call id.
    pub sub_call_id: ToolCallId,
    /// Tool name.
    pub name: String,
    /// JSON-normalized arguments.
    pub arguments: Value,
}

/// Structured tool error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolError {
    /// Error name.
    pub name: String,
    /// Error code.
    pub code: String,
    /// Error reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Payload of `tool/ptc-dispatch` (`PtcDispatchEventData`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolPtcDispatchData {
    /// Root tool call id.
    pub root_call_id: ToolCallId,
    /// Parent tool call id.
    pub parent_call_id: ToolCallId,
    /// Sub tool call id.
    pub sub_call_id: ToolCallId,
    /// Tool name.
    pub name: String,
    /// JSON-normalized arguments.
    pub arguments: Value,
    /// Whether the tool reported an error.
    pub is_error: bool,
    /// Result content blocks.
    pub content: Vec<ContentBlock>,
    /// Tool-owned JSON metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    /// Structured error (only when `isError`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolError>,
}

/// Payload of `tool/result`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResultData {
    /// Turn number.
    pub turn: i64,
    /// Step number.
    pub step: i64,
    /// The tool result message.
    pub message: ToolResultMessage,
    /// Structured error (only when `message.isError`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolError>,
    /// Tool-owned JSON metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// Cancellation cause of an aborted turn (`TurnEndCancelCause`). Closed union.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum TurnEndCancelCause {
    /// Cancelled by the user.
    #[serde(rename = "user")]
    User,
    /// Cancelled by the parent session.
    #[serde(rename = "parent")]
    Parent,
    /// Cancelled by a hook.
    #[serde(rename = "hook")]
    Hook {
        /// Hook-provided reason.
        reason: String,
    },
    /// Cancelled by disposal.
    #[serde(rename = "disposed")]
    Disposed,
    /// Legacy cancellation.
    #[serde(rename = "legacy")]
    Legacy,
}

/// Why a turn ended (`TurnEndReason`).
///
/// Merge-extensible (`TurnEndReasonMap`): plugin kinds deserialize into
/// [`TurnEndReason::Unknown`] with their payload preserved.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEndReason {
    /// Turn completed (`completed`).
    Completed,
    /// Turn aborted (`aborted`).
    Aborted {
        /// Cancellation cause.
        reason: TurnEndCancelCause,
    },
    /// Turn blocked (`blocked`).
    Blocked,
    /// Turn failed (`error`).
    Error {
        /// Underlying LLM failure.
        error: LlmFailure,
    },
    /// Output token cap reached (`max-tokens`).
    MaxTokens,
    /// Turn interrupted (`interrupted`).
    Interrupted,
    /// Turn forked (`forked`).
    Forked,
    /// Plugin-declared kind outside the core vocabulary; payload kept verbatim.
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum TurnEndReasonRepr {
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "aborted")]
    Aborted { reason: TurnEndCancelCause },
    #[serde(rename = "blocked")]
    Blocked,
    #[serde(rename = "error")]
    Error { error: LlmFailure },
    #[serde(rename = "max-tokens")]
    MaxTokens,
    #[serde(rename = "interrupted")]
    Interrupted,
    #[serde(rename = "forked")]
    Forked,
}

const KNOWN_TURN_END_REASONS: [&str; 7] = [
    "completed",
    "aborted",
    "blocked",
    "error",
    "max-tokens",
    "interrupted",
    "forked",
];

impl From<TurnEndReasonRepr> for TurnEndReason {
    fn from(repr: TurnEndReasonRepr) -> Self {
        match repr {
            TurnEndReasonRepr::Completed => Self::Completed,
            TurnEndReasonRepr::Aborted { reason } => Self::Aborted { reason },
            TurnEndReasonRepr::Blocked => Self::Blocked,
            TurnEndReasonRepr::Error { error } => Self::Error { error },
            TurnEndReasonRepr::MaxTokens => Self::MaxTokens,
            TurnEndReasonRepr::Interrupted => Self::Interrupted,
            TurnEndReasonRepr::Forked => Self::Forked,
        }
    }
}

impl From<TurnEndReason> for TurnEndReasonRepr {
    fn from(reason: TurnEndReason) -> Self {
        match reason {
            TurnEndReason::Completed => Self::Completed,
            TurnEndReason::Aborted { reason } => Self::Aborted { reason },
            TurnEndReason::Blocked => Self::Blocked,
            TurnEndReason::Error { error } => Self::Error { error },
            TurnEndReason::MaxTokens => Self::MaxTokens,
            TurnEndReason::Interrupted => Self::Interrupted,
            TurnEndReason::Forked => Self::Forked,
            TurnEndReason::Unknown(_) => unreachable!("Unknown is handled by the caller"),
        }
    }
}

impl Serialize for TurnEndReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown(value) => value.serialize(serializer),
            known => TurnEndReasonRepr::from(known.clone()).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for TurnEndReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let tag = value
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if KNOWN_TURN_END_REASONS.contains(&tag) {
            let repr = TurnEndReasonRepr::deserialize(value).map_err(serde::de::Error::custom)?;
            Ok(repr.into())
        } else {
            Ok(Self::Unknown(value))
        }
    }
}

/// Payload of `turn/end`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnEndData {
    /// Turn number.
    pub turn: i64,
    /// Why the turn ended.
    pub reason: TurnEndReason,
}

/// Payload of `turn/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnStartData {
    /// Turn number.
    pub turn: i64,
}

const_string!(/// Role tag of a web-search request message (`"user"`).
WebSearchMessageRole = "user");
const_string!(/// Block type of a web-search request message (`"text"`).
WebSearchContentType = "text");
const_string!(/// Tool type of the web-search tool (`"web_search_20250305"`).
WebSearchToolType = "web_search_20250305");
const_string!(/// Tool name of the web-search tool (`"web_search"`).
WebSearchToolName = "web_search");
const_string!(/// `thinking.type` of a web-search request (`"disabled"`).
WebSearchThinkingType = "disabled");

/// Text block of a web-search request message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchTextBlock {
    /// Block type (`text`).
    #[serde(rename = "type")]
    pub content_type: WebSearchContentType,
    /// Block text.
    pub text: String,
}

/// Message of a web-search request (exactly one user message).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchMessage {
    /// Role (`user`).
    pub role: WebSearchMessageRole,
    /// Content (exactly one text block).
    pub content: Vec<WebSearchTextBlock>,
}

/// Web-search tool declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchTool {
    /// Tool type (`web_search_20250305`).
    #[serde(rename = "type")]
    pub tool_type: WebSearchToolType,
    /// Tool name (`web_search`).
    pub name: WebSearchToolName,
    /// Maximum number of uses.
    pub max_uses: i64,
}

/// Thinking configuration of a web-search request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchThinking {
    /// Thinking type (`disabled`).
    #[serde(rename = "type")]
    pub thinking_type: WebSearchThinkingType,
}

/// Body of a DeepSeek search LLM request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchRequestBody {
    /// Model id.
    pub model: String,
    /// Output token cap.
    pub max_tokens: i64,
    /// Messages (exactly one user message).
    pub messages: Vec<WebSearchMessage>,
    /// Tools (exactly one web-search tool).
    pub tools: Vec<WebSearchTool>,
    /// Thinking configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<WebSearchThinking>,
}

/// Payload of `web/deepseek-search-llm-request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebDeepseekSearchLlmRequestData {
    /// Endpoint URL.
    pub endpoint: String,
    /// API version.
    pub api_version: String,
    /// Request body.
    pub body: WebSearchRequestBody,
}

/// Payload of `working-directory/change`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryChangeData {
    /// New working directory.
    pub cwd: String,
}

/// Environment of a workspace root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceEnvironment {
    /// Environment id.
    pub id: String,
    /// Environment working directory.
    pub cwd: String,
}

/// Payload of `workspace-root/change`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRootChangeData {
    /// New workspace root.
    pub cwd: String,
    /// Environment the root belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<WorkspaceEnvironment>,
}

/// Payload of `workspace/changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceChangesData {
    /// Turn number.
    pub turn: i64,
}
