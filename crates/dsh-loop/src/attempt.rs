//! Process-local assistant attempt framing and durable stream accumulation
//! (`agent-loop/assistant-stream.ts`).

use dsh_llm::assembler::BlockAssembler;
use dsh_llm::assistant_stream::{AssistantStreamAccumulator, TimedStreamChunk};
use dsh_protocol::ids::SessionSeq;
use dsh_protocol::llm::{AssistantStreamRecord, FinishReason, ReplayEnvelope, StreamChunk};
use dsh_protocol::message::{ContentBlock, TokenUsage};

use crate::error::LoopError;
use crate::events::{
    AgentChannels, AssistantSettle, AssistantStreamFrame, AssistantStreamFrameKind,
    AssistantStreamOutcome,
};
use crate::session::Clock;

/// Folds one model attempt into one compact stream plus ordered transient
/// frames (`AssistantStreamAttempt`).
pub struct AssistantStreamAttempt {
    accumulator: AssistantStreamAccumulator,
    assembler: BlockAssembler,
    clock: Clock,
    channels: AgentChannels,
    index: u64,
    revision: u64,
    terminal: bool,
    attempt_id: String,
    turn: i64,
    step: i64,
}

impl AssistantStreamAttempt {
    /// A fresh attempt; `attempt` is the attached-session-local counter.
    pub fn new(
        session_id: &str,
        attempt: u64,
        turn: i64,
        step: i64,
        clock: Clock,
        channels: AgentChannels,
    ) -> Self {
        Self {
            accumulator: AssistantStreamAccumulator::new(),
            assembler: BlockAssembler::new(),
            clock,
            channels,
            index: 0,
            revision: 0,
            terminal: false,
            attempt_id: format!("{session_id}:{attempt}"),
            turn,
            step,
        }
    }

    fn next_revision(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    async fn emit(&mut self, kind: AssistantStreamFrameKind) {
        let frame = AssistantStreamFrame {
            attempt_id: self.attempt_id.clone(),
            revision: self.next_revision(),
            turn: self.turn,
            step: self.step,
            kind,
        };
        if let Err(failures) = self.channels.assistant_stream.dispatch(&frame).await {
            for failure in failures.failures() {
                tracing::warn!("assistant-stream observer failed: {failure}");
            }
        }
    }

    /// Publish the opening marker before the first delivered chunk.
    pub async fn start(&mut self) {
        self.emit(AssistantStreamFrameKind::Start).await;
    }

    /// Snapshot one chunk once, then feed durable compaction, assembly, and
    /// live publication.
    pub async fn push(&mut self, chunk: StreamChunk) -> Result<(), LoopError> {
        let timed = TimedStreamChunk {
            time: (self.clock)(),
            chunk,
        };
        self.accumulator
            .push(timed.clone())
            .map_err(|error| LoopError::Assembly(error.0))?;
        self.assembler.push(&timed.chunk);
        let index = self.index;
        self.index += 1;
        self.emit(AssistantStreamFrameKind::Chunk {
            index,
            time: timed.time,
            chunk: timed.chunk,
        })
        .await;
        Ok(())
    }

    /// Whether this started attempt has emitted its terminal frame.
    pub fn ended(&self) -> bool {
        self.terminal
    }

    /// Publish the committed terminal frame after its durable event landed
    /// (`settle`; the append itself is the driver's job and runs first).
    pub async fn mark_committed(&mut self, event_type: AssistantSettle, seq: SessionSeq) {
        self.terminal = true;
        self.emit(AssistantStreamFrameKind::End {
            index: self.index,
            outcome: AssistantStreamOutcome::Committed { event_type, seq },
        })
        .await;
    }

    /// Publish abandonment when no durable attempt event can be committed.
    pub async fn abandon(&mut self) {
        self.terminal = true;
        self.emit(AssistantStreamFrameKind::End {
            index: self.index,
            outcome: AssistantStreamOutcome::Abandoned,
        })
        .await;
    }

    /// Exact compact stream for the final durable event.
    pub fn stream(&self) -> Vec<AssistantStreamRecord> {
        self.accumulator.snapshot()
    }

    /// Canonical completed-message blocks from the same chunks.
    pub fn blocks(&self) -> Result<Vec<ContentBlock>, LoopError> {
        self.assembler
            .blocks()
            .map_err(|error| LoopError::Assembly(error.0))
    }

    /// Safe visible prefix when cancellation interrupts the attempt.
    pub fn interrupted_blocks(&self) -> Vec<ContentBlock> {
        self.assembler.interrupted_blocks()
    }

    /// Latest adapter-reported usage in the stream.
    pub fn usage(&self) -> Option<TokenUsage> {
        self.assembler.usage().cloned()
    }

    /// Terminal reason, defaulting to stop when the stream omitted one.
    pub fn finish(&self) -> FinishReason {
        self.assembler.finish()
    }

    /// Replay state carried by the terminal finish record.
    pub fn replay_state(&self) -> Option<ReplayEnvelope> {
        self.assembler.replay_state()
    }
}
