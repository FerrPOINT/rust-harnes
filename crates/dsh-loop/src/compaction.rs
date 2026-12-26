//! Compaction over the driver's current route and durable surface.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use dsh_compaction::{
    COMPACTION_INSTRUCTION, CompactionError, CompactionRange, NodePrice, PruneConfig,
    ResolvedConfig, ResolvedTargetPolicy, build_summarization_input, compact_checkpoint_source,
    frame_summary, has_summary_text, needs_compaction, plan_session_prune, resolve_compact_spec,
    resolve_target_policy, select_compactable_range, summary_text, total_tokens, validate_shrink,
};
use dsh_llm::assembler::BlockAssembler;
use dsh_llm::error::{LlmError, codes};
use dsh_llm::meter::estimate::{estimate_message, estimate_tools_tokens};
use dsh_llm::provider::{LlmProvider, LlmRequest, PreparedLlmCall};
use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{
    CommandDoneData, CommandDoneKind, CompactionEndData, CompactionPruneData, CompactionStartData,
    CompactionSummaryData, EpochHeader, ReplaceOp, SessionEventKind, ShadowedRange, SurfaceOp,
    SurfaceOpReplace,
};
use dsh_protocol::ids::{CommandId, CompactionId, MessageId, SessionSeq};
use dsh_protocol::jsonrpc::{CommandExecution, CommandResult};
use dsh_protocol::llm::{FinishReason, LlmCallConfig, StreamChunk, ToolSchema};
use dsh_protocol::message::{ContentBlock, Message, UserMessage, UserRole};
use tokio_util::sync::CancellationToken;

use crate::error::LoopError;
use crate::image_offload;
use crate::session::{EventDraft, LoopSession, SessionState};

pub(crate) struct Compactor<'a> {
    pub session: &'a LoopSession,
    pub config: &'a ResolvedConfig,
    pub providers: &'a HashMap<String, Arc<dyn LlmProvider>>,
    pub attachments: Option<&'a dsh_attachment::AttachmentStore>,
}

#[derive(Clone)]
enum Owner {
    Turn(i64),
    Command(Option<CommandId>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pressure {
    Step,
    ModelSwitch,
}

/// Durable result of one compacted history range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionReceipt {
    /// Correlation id of the compacting activity.
    pub id: CompactionId,
    /// Journal entry with the generated summary.
    pub summary_seq: SessionSeq,
    /// Number of replaced surface nodes.
    pub shadowed_items: usize,
    /// Estimated tokens of the replaced nodes.
    pub shadowed_tokens: u64,
}

impl Compactor<'_> {
    fn prices(&self, state: &SessionState) -> Vec<NodePrice> {
        state
            .surface
            .nodes()
            .iter()
            .map(|node| {
                let projected =
                    dsh_attachment::project_file_handles(&node.message, self.attachments);
                NodePrice {
                    seq: node.seq,
                    tokens: estimate_message(&projected) as u64,
                }
            })
            .collect()
    }

    pub(crate) async fn command(
        &self,
        command_id: CommandId,
        name: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<CommandExecution, LoopError> {
        self.session
            .append(
                SessionEventKind::CommandRun(NativeCommand::Compact.invocation(
                    command_id.clone(),
                    name,
                    "",
                )),
                None,
                None,
            )
            .await?;
        let result = if let Some(cancel) = cancel {
            match self.manual(Some(command_id.clone()), cancel).await {
                Ok(Some(receipt)) => CommandResult::Success {
                    text: Some(compact_result_text(
                        receipt.shadowed_items,
                        receipt.shadowed_tokens,
                    )),
                    source_event_seq: Some(receipt.summary_seq),
                },
                Ok(None) => CommandResult::Success {
                    text: Some("No compactable history yet.".to_owned()),
                    source_event_seq: None,
                },
                Err(error) => {
                    tracing::warn!(%error, "manual compaction failed");
                    CommandResult::Error {
                        text: command_error(&error).to_owned(),
                    }
                }
            }
        } else {
            CommandResult::Error {
                text: "Compaction is unavailable because this process has an active compaction, or the agent is not idle.".to_owned(),
            }
        };
        let (kind, text, source_event_seq) = match &result {
            CommandResult::Success {
                text,
                source_event_seq,
            } => (CommandDoneKind::Success, text.clone(), *source_event_seq),
            CommandResult::Error { text } => (CommandDoneKind::Error, Some(text.clone()), None),
        };
        self.session
            .append(
                SessionEventKind::CommandDone(CommandDoneData {
                    command_id: command_id.clone(),
                    kind,
                    text,
                    source_event_seq,
                }),
                None,
                None,
            )
            .await?;
        self.session.flush().await?;
        Ok(CommandExecution { command_id, result })
    }

    pub(crate) async fn pressure(
        &self,
        turn: i64,
        cancel: &CancellationToken,
    ) -> Result<(), LoopError> {
        if !self.config.auto {
            return Ok(());
        }
        let state = self.session.state().await;
        let Some(header) = state.request_header.clone() else {
            return Ok(());
        };
        let adapter = self.provider(&header.config)?;
        let prepared = adapter.prepare_call(&header.config, cancel.clone()).await?;
        self.compact_pressure(
            state,
            &prepared,
            header.tools,
            Owner::Turn(turn),
            Pressure::Step,
            cancel,
        )
        .await
    }

    /// Check the exact destination request before publishing its header. The
    /// committed header still belongs to the source of the summary.
    pub(crate) async fn model_switch(
        &self,
        prepared: &PreparedLlmCall,
        tools: &[ToolSchema],
        turn: i64,
        cancel: &CancellationToken,
    ) -> Result<(), LoopError> {
        if !self.config.auto || cancel.is_cancelled() {
            return Ok(());
        }
        let state = self.session.state().await;
        let target = prepared.config();
        if !state.request_header.as_ref().is_some_and(|header| {
            header.config.provider != target.provider || header.config.model != target.model
        }) {
            return Ok(());
        }
        let result = self
            .compact_pressure(
                state,
                prepared,
                Some(tools.to_vec()),
                Owner::Turn(turn),
                Pressure::ModelSwitch,
                cancel,
            )
            .await;
        if cancel.is_cancelled() {
            return Err(LoopError::Aborted);
        }
        result.map_err(|error| LlmError::new(
            format!("Cannot switch to {}/{}: context compaction failed: {error}. The previous request model is preserved; retry or select a model with a larger context window.",
                target.provider, target.model),
            codes::MODEL_SWITCH_COMPACTION_FAILED,
        ).with_source(error).into())
    }

    async fn compact_pressure(
        &self,
        mut state: SessionState,
        prepared: &PreparedLlmCall,
        tools: Option<Vec<ToolSchema>>,
        owner: Owner,
        mode: Pressure,
        cancel: &CancellationToken,
    ) -> Result<(), LoopError> {
        let route = prepared.config();
        let Some(window) = prepared.context_window() else {
            return match mode {
                Pressure::Step => Ok(()),
                Pressure::ModelSwitch => Err(CompactionError::Config(format!(
                    "no context capacity for {}/{}",
                    route.provider, route.model
                ))
                .into()),
            };
        };
        let window =
            u64::try_from(window).map_err(|error| CompactionError::Config(error.to_string()))?;
        let reserved = u64::try_from(route.max_tokens.unwrap_or(0))
            .map_err(|error| CompactionError::Config(error.to_string()))?;
        let policy = self.policy(route);
        let spec = resolve_compact_spec(&policy, window, reserved)?;
        let header = EpochHeader {
            config: route.clone(),
            tools,
            adapter_defaults: None,
        };
        let tool_tokens = estimate_tools_tokens(Some(&header)) as u64;
        let measure = |state: &SessionState| self.prices(state);
        let total = |prices: &[NodePrice]| total_tokens(prices).saturating_add(tool_tokens);
        let mut prices = measure(&state);
        if !needs_compaction(&spec, total(&prices)) {
            return Ok(());
        }
        if self.prune(&state, cancel).await? {
            state = self.session.state().await;
            prices = measure(&state);
        }
        let attempts = policy.fields.compaction_retries + 1;
        for attempt in 0..attempts {
            let tokens = total(&prices);
            if !needs_compaction(&spec, tokens) {
                return Ok(());
            }
            let Some(range) =
                select_compactable_range(state.surface.nodes(), &prices, spec.retain_tokens)?
            else {
                if attempt == 0 && mode == Pressure::Step {
                    return Ok(());
                }
                return Err(CompactionError::Region(format!(
                    "no safe compaction range can reduce context below threshold ({tokens} estimated tokens >= threshold {})",
                    spec.threshold_tokens
                )).into());
            };
            self.summarize(&state, range, &prices, &policy, owner.clone(), cancel)
                .await?;
            state = self.session.state().await;
            prices = measure(&state);
        }
        if needs_compaction(&spec, total(&prices)) {
            return Err(CompactionError::Region(format!(
                "compaction still above threshold after {attempts} compaction attempts"
            ))
            .into());
        }
        Ok(())
    }

    pub(crate) async fn manual(
        &self,
        source_command_id: Option<CommandId>,
        cancel: &CancellationToken,
    ) -> Result<Option<CompactionReceipt>, LoopError> {
        let state = self.session.state().await;
        let prices = self.prices(&state);
        let Some(range) = select_compactable_range(state.surface.nodes(), &prices, 0)? else {
            return Ok(None);
        };
        let header = state.request_header.as_ref().ok_or_else(|| {
            CompactionError::Config("no routed request available to summarize".to_string())
        })?;
        let policy = self.policy(&header.config);
        let receipt = self
            .summarize(
                &state,
                range,
                &prices,
                &policy,
                Owner::Command(source_command_id),
                cancel,
            )
            .await?;
        Ok(Some(receipt))
    }

    pub(crate) async fn recover_overflow(
        &self,
        turn: i64,
        attempts: u64,
        cancel: &CancellationToken,
    ) -> Result<bool, LoopError> {
        if !self.config.auto || cancel.is_cancelled() {
            return Ok(false);
        }
        let mut state = self.session.state().await;
        let Some(header) = state.request_header.as_ref() else {
            return Ok(false);
        };
        let policy = self.policy(&header.config);
        if attempts >= policy.fields.max_overflow_retries {
            return Ok(false);
        }
        let pruned = self.prune(&state, cancel).await?;
        if pruned {
            state = self.session.state().await;
        }
        let prices = self.prices(&state);
        let Some(range) = select_compactable_range(state.surface.nodes(), &prices, 0)? else {
            return Ok(pruned);
        };
        match self
            .summarize(&state, range, &prices, &policy, Owner::Turn(turn), cancel)
            .await
        {
            Ok(_) => Ok(true),
            Err(error)
                if pruned
                    && !matches!(
                        error,
                        LoopError::Aborted | LoopError::Session(_) | LoopError::Projection(_)
                    ) =>
            {
                tracing::warn!(%error, "overflow summary failed after pruning; retrying from the pruned surface");
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    async fn prune(
        &self,
        state: &SessionState,
        cancel: &CancellationToken,
    ) -> Result<bool, LoopError> {
        let nodes = state.surface.nodes();
        let plan = plan_session_prune(&PruneConfig::default(), nodes)?;
        if plan.pruned.is_empty() {
            return Ok(false);
        }
        let mut events = Vec::with_capacity(plan.pruned.len() * 2);
        let mut nodes_order = nodes.iter();
        for item in plan.pruned {
            let seq = item.original_seq;
            let mut result = nodes_order
                .find(|node| node.seq == seq)
                .and_then(|node| state.surface.tool_result(node))
                .ok_or_else(|| {
                    LoopError::projection(format!(
                        "surface tool result at seq {} is missing",
                        seq.0
                    ))
                })?;
            result.message.content = item.content;
            events.push(EventDraft::plain(SessionEventKind::CompactionPrune(
                CompactionPruneData {
                    shadowed_range: ShadowedRange {
                        start: seq,
                        end: seq,
                    },
                    shadowed_seqs: vec![seq],
                    shadowed_token_count: i64::try_from(item.shadowed_token_count)
                        .unwrap_or(i64::MAX),
                },
            )));
            events.push(EventDraft {
                kind: SessionEventKind::ToolResult(result),
                surface_op: Some(SurfaceOp::Replace(SurfaceOpReplace {
                    op: ReplaceOp::Expected,
                    start_seq: seq,
                    end_seq: seq,
                })),
                sources: Some(vec![seq]),
            });
        }
        let changed = self
            .session
            .replace_surface(&state.surface, cancel, |_| events)
            .await?
            .is_some();
        if changed {
            self.session.flush().await?;
        }
        Ok(changed)
    }

    fn provider(&self, route: &LlmCallConfig) -> Result<&dyn LlmProvider, LoopError> {
        self.providers
            .get(&route.provider)
            .map(Arc::as_ref)
            .ok_or_else(|| {
                CompactionError::Config(format!("no provider for {}", route.provider)).into()
            })
    }

    fn policy(&self, route: &LlmCallConfig) -> ResolvedTargetPolicy {
        resolve_target_policy(self.config, &route.provider, &route.model)
    }

    async fn summarize(
        &self,
        state: &SessionState,
        range: CompactionRange,
        prices: &[NodePrice],
        policy: &ResolvedTargetPolicy,
        owner: Owner,
        cancel: &CancellationToken,
    ) -> Result<CompactionReceipt, LoopError> {
        if cancel.is_cancelled() {
            return Err(LoopError::Aborted);
        }
        let id = CompactionId::new(uuid::Uuid::new_v4().to_string());
        let (turn, source_command_id) = match owner {
            Owner::Turn(turn) => (Some(turn), None),
            Owner::Command(command) => (None, command),
        };
        let start = CompactionStartData {
            compaction_id: id.clone(),
            source_command_id,
            turn,
        };
        let started = self
            .session
            .append(SessionEventKind::CompactionStart(start.clone()), None, None)
            .await?;
        let shadowed_tokens: u64 = prices
            .iter()
            .filter(|price| range.shadowed_seqs.contains(&price.seq))
            .map(|price| price.tokens)
            .sum();
        let mut current = Cow::Borrowed(state);
        let result = loop {
            let result = self
                .request_summary(&current, &range, policy, shadowed_tokens, &start, cancel)
                .await;
            let Err(LoopError::Llm(error)) = &result else {
                break result;
            };
            let Some(count) = image_offload::required_count(&error.failure()) else {
                break result;
            };
            match image_offload::commit(
                self.session,
                &current.surface,
                Some(&range.shadowed_seqs),
                count,
                cancel,
            )
            .await
            {
                Ok(true) => {
                    let updated = self.session.state().await;
                    if !updated
                        .surface
                        .nodes()
                        .iter()
                        .map(|node| node.seq)
                        .eq(current.surface.nodes().iter().map(|node| node.seq))
                    {
                        break Err(CompactionError::Region(
                            "surface changed during summarization".to_owned(),
                        )
                        .into());
                    }
                    current = Cow::Owned(updated);
                }
                Ok(false) => break result,
                Err(error) => break Err(error),
            }
        };
        let (summary, checkpoint) = match result {
            Ok(output) => output,
            Err(error) => {
                self.close_failed(start, &error).await?;
                return Err(error);
            }
        };
        let shadowed_items = range.shadowed_seqs.len();
        let message = UserMessage {
            role: UserRole::default(),
            id: MessageId::new(uuid::Uuid::new_v4().to_string()),
            content: checkpoint,
            source: compact_checkpoint_source(&id, start.source_command_id.as_ref()),
        };
        let completed = self
            .session
            .replace_surface(&current.surface, cancel, |summary_seq| {
                let sources = [started.seq, summary_seq]
                    .into_iter()
                    .chain(range.shadowed_seqs)
                    .collect();
                [
                    EventDraft::plain(SessionEventKind::CompactionSummary(Box::new(summary))),
                    EventDraft {
                        kind: SessionEventKind::UserMessage(message),
                        surface_op: Some(SurfaceOp::Replace(SurfaceOpReplace {
                            op: ReplaceOp::Expected,
                            start_seq: range.start,
                            end_seq: range.end,
                        })),
                        sources: Some(sources),
                    },
                    EventDraft::plain(SessionEventKind::CompactionEnd(close(&start, None))),
                ]
            })
            .await;
        match completed {
            Ok(Some(summary_seq)) => {
                self.session.flush().await?;
                Ok(CompactionReceipt {
                    id,
                    summary_seq,
                    shadowed_items,
                    shadowed_tokens,
                })
            }
            Ok(None) => {
                let error =
                    CompactionError::Region("surface changed during summarization".to_owned())
                        .into();
                self.close_failed(start, &error).await?;
                Err(error)
            }
            Err(LoopError::Aborted) => {
                self.close_failed(start, &LoopError::Aborted).await?;
                Err(LoopError::Aborted)
            }
            Err(error) => Err(error),
        }
    }

    async fn close_failed(
        &self,
        start: CompactionStartData,
        error: &LoopError,
    ) -> Result<(), LoopError> {
        self.session
            .append(
                SessionEventKind::CompactionEnd(close(&start, Some(error.to_string()))),
                None,
                None,
            )
            .await?;
        self.session.flush().await
    }

    async fn request_summary(
        &self,
        state: &SessionState,
        range: &CompactionRange,
        policy: &ResolvedTargetPolicy,
        shadowed_tokens: u64,
        start: &CompactionStartData,
        cancel: &CancellationToken,
    ) -> Result<(CompactionSummaryData, Vec<ContentBlock>), LoopError> {
        let header: Option<&EpochHeader> = state.request_header.as_ref();
        let input = build_summarization_input(
            state.surface.nodes(),
            &range.shadowed_seqs,
            header.and_then(|header| header.tools.clone()),
        );
        let (provider, model) = if policy.fields.summarization_provider.is_empty() {
            let source = &header
                .ok_or_else(|| {
                    CompactionError::Config("no routed request available to summarize".to_string())
                })?
                .config;
            (&source.provider, &source.model)
        } else {
            (
                &policy.fields.summarization_provider,
                &policy.fields.summarization_model,
            )
        };
        let max_tokens = i64::try_from(policy.fields.max_tokens)
            .map_err(|error| CompactionError::Config(error.to_string()))?;
        let config = LlmCallConfig {
            provider: provider.clone(),
            model: model.clone(),
            reasoning_effort: None,
            temperature: None,
            max_tokens: Some(max_tokens),
            stop: None,
        };
        let adapter = self.provider(&config)?;
        let prepared = adapter.prepare_call(&config, cancel.clone()).await?;
        let mut messages = input.messages;
        for message in &mut messages {
            if let Cow::Owned(projected) =
                dsh_attachment::project_file_handles(message, self.attachments)
            {
                *message = projected;
            }
        }
        messages.push(Message::User(UserMessage {
            role: UserRole::default(),
            id: MessageId::new(start.compaction_id.as_str().to_owned()),
            content: vec![ContentBlock::Text {
                text: COMPACTION_INSTRUCTION.to_owned(),
            }],
            source: compact_checkpoint_source(
                &start.compaction_id,
                start.source_command_id.as_ref(),
            ),
        }));
        let request = LlmRequest {
            messages,
            tools: input.tools,
            session_id: Some(self.session.id().await),
            purpose: Some("compaction".to_owned()),
            ..LlmRequest::default()
        };
        let prepared = prepared.with_session_log(Arc::new(self.session.clone()));
        let mut stream = adapter.stream(prepared, request, cancel.clone());
        let mut assembler = BlockAssembler::new();
        let mut finished = false;
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(LoopError::Aborted),
                item = stream.next() => item,
            };
            let Some(chunk) = chunk else { break };
            let chunk = chunk?;
            finished |= matches!(chunk, StreamChunk::Finish { .. });
            assembler.push(&chunk);
        }
        match assembler.finish() {
            FinishReason::Error { failure } | FinishReason::Aborted { failure } => {
                return Err(LlmError::from_failure(failure).into());
            }
            FinishReason::Stop | FinishReason::MaxTokens if finished => {}
            _ => {
                return Err(CompactionError::Summary(
                    "compaction response did not finish with text output".to_owned(),
                )
                .into());
            }
        }
        let raw_output = assembler
            .blocks()
            .map_err(|error| LoopError::Assembly(error.to_string()))?;
        let summary = summary_text(&raw_output)?;
        if !has_summary_text(&summary) {
            return Err(CompactionError::Summary(
                "summarization produced no text summary content".to_owned(),
            )
            .into());
        }
        let checkpoint = frame_summary(&summary);
        validate_shrink(shadowed_tokens, &checkpoint)?;
        let record = CompactionSummaryData {
            compaction_id: start.compaction_id.clone(),
            source_command_id: start.source_command_id.clone(),
            summary,
            shadowed_range: ShadowedRange {
                start: range.start,
                end: range.end,
            },
            shadowed_seqs: range.shadowed_seqs.clone(),
            shadowed_token_count: i64::try_from(shadowed_tokens).unwrap_or(i64::MAX),
            provider: config.provider,
            model: config.model,
            max_tokens: config.max_tokens,
            usage: assembler.usage().cloned(),
            raw_output: Some(raw_output),
            llm_stream_call: Some(true),
            extra: Default::default(),
        };
        Ok((record, checkpoint))
    }
}

fn close(start: &CompactionStartData, error: Option<String>) -> CompactionEndData {
    CompactionEndData {
        compaction_id: start.compaction_id.clone(),
        source_command_id: start.source_command_id.clone(),
        turn: start.turn,
        error,
    }
}

fn command_error(error: &LoopError) -> &'static str {
    match error {
        LoopError::Aborted => "Compaction cancelled.",
        LoopError::Compaction(CompactionError::Region(_)) => {
            "The history selected for compaction changed before it could be replaced. The attempt is recorded in the session log."
        }
        LoopError::Session(_) | LoopError::Projection(_) => {
            "Compaction did not finish cleanly; some session history may have changed. Inspect the current session state before retrying."
        }
        _ => {
            "Compaction could not produce a useful summary. The attempt is recorded in the session log."
        }
    }
}

pub(crate) fn compact_result_text(items: usize, tokens: u64) -> String {
    format!("Compacted {items} history items (~{tokens} tokens).")
}
