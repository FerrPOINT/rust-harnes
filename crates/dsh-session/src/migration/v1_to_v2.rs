//! v1 → v2 adjacent migration stage.
//!
//! Ports `session-format-v1-to-v2/src/migration.ts`: legacy top-level
//! `assistant/chunk` events (loose or packed runs) are compacted into
//! `assistant/attempt` streams, interrupted legacy turns gain an explicit
//! `turn/end`, legacy goal user-messages split into `goal/change`, seeded
//! logs gain the inherited `session/end-seed` marker, and every emitted
//! reference is remapped through the source→target seq mapping.
//!
//! `refusal()` in TS maps to [`MigrationError::Unsupported`] here; payload key
//! violations keep their malformed classification. Where TS reads coordinates
//! blindly (`coordinate()` is a cast), this stage validates them as counts —
//! fixture data always satisfies the stricter rule.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::stream::{StreamAccumulator, TimedRecord, append_stream_record, record_last_time};
use super::{
    Item, PackedRun, Stage, assert_v0_payload, check_keys, check_logical_header, count, event_data,
    event_seq, event_time, required_count, v0_disposition,
};
use crate::error::MigrationError;

fn refusal(message: impl Into<String>) -> MigrationError {
    MigrationError::unsupported(message)
}

/// TS `migrateHeader`.
pub(crate) fn migrate_header(
    source: &Map<String, Value>,
) -> Result<Map<String, Value>, MigrationError> {
    check_logical_header(source, 1, false)?;
    let mut target = source.clone();
    target.insert("version".to_string(), Value::from(2u64));
    check_logical_header(&target, 2, false)?;
    Ok(target)
}

/// TS `AttemptGroup` plus the buffered tail (`StreamingAttempt`).
struct AttemptGroup {
    turn: u64,
    step: u64,
    spans: Vec<(u64, u64)>,
    stream: Vec<TimedRecord>,
    accumulator: Option<StreamAccumulator>,
    chunk_count: u64,
    last_chunk_seq: Option<u64>,
    last_chunk_time: Option<i64>,
    terminal: bool,
    buffered: Vec<Map<String, Value>>,
}

impl AttemptGroup {
    fn new(turn: u64, step: u64) -> Self {
        Self {
            turn,
            step,
            spans: Vec::new(),
            stream: Vec::new(),
            accumulator: None,
            chunk_count: 0,
            last_chunk_seq: None,
            last_chunk_time: None,
            terminal: false,
            buffered: Vec::new(),
        }
    }
}

/// TS `ReleasedV1ToV2Stage` (transformed and decoded variants).
pub(crate) struct StageV1ToV2 {
    source_cut: u64,
    mapping: HashMap<u64, u64>,
    open_turn: Option<u64>,
    open_step: Option<u64>,
    /// Previous observed event type and whether it was a nonempty next-turn
    /// inbox splice (TS keeps the whole event; only these reads exist).
    previous: Option<(String, bool)>,
    pending: Option<AttemptGroup>,
    target_seq: u64,
    target_cut: Option<u64>,
    last_time: i64,
    session_id: String,
    is_seeded: bool,
    parent_session: bool,
    decoded: bool,
}

impl StageV1ToV2 {
    pub(crate) fn new(
        header: &Map<String, Value>,
        inherited: Option<u64>,
        decoded: bool,
    ) -> Result<Self, MigrationError> {
        let source_cut = inherited.ok_or_else(|| {
            MigrationError::malformed("v1-to-v2 requires the source inherited event count")
        })?;
        let is_seeded = header
            .get("isSeeded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Self {
            source_cut,
            mapping: HashMap::new(),
            open_turn: None,
            open_step: None,
            previous: None,
            pending: None,
            target_seq: 0,
            target_cut: if is_seeded { None } else { Some(0) },
            last_time: required_count(header, "createdAt", "v1-to-v2 header")? as i64,
            session_id: header
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            is_seeded,
            parent_session: header.contains_key("parentSession"),
            decoded,
        })
    }

    /// TS `legacyInterruptedTurn` reduced to the old turn number it emits.
    fn legacy_interrupted_turn(
        &self,
        event_type: &str,
        event: &Map<String, Value>,
    ) -> Result<Option<u64>, MigrationError> {
        if event_type != "turn/start" || self.open_turn.is_none() || self.open_step.is_some() {
            return Ok(None);
        }
        let data = event_data(event, "turn/start data")?;
        let turn = required_count(data, "turn", "turn/start data")?;
        let Some(open_turn) = self.open_turn else {
            return Ok(None);
        };
        if turn != open_turn + 1 {
            return Ok(None);
        }
        Ok(match &self.previous {
            Some((previous_type, next_turn_splice))
                if previous_type == "agent/inbox/spliced" && *next_turn_splice =>
            {
                Some(open_turn)
            }
            _ => None,
        })
    }

    /// TS `observeLegacyTurn`.
    fn observe_legacy_turn(
        &mut self,
        event_type: &str,
        event: &Map<String, Value>,
    ) -> Result<(), MigrationError> {
        let data = event_data(event, "event data")?;
        match event_type {
            "turn/start" => {
                self.open_turn = Some(required_count(data, "turn", "turn/start data")?);
                self.open_step = None;
            }
            "turn/end" => {
                self.open_turn = None;
                self.open_step = None;
            }
            "step/start" => {
                self.open_step = Some(required_count(data, "step", "step/start data")?);
            }
            "step/end" => {
                self.open_step = None;
            }
            _ => {}
        }
        let next_turn_splice = event_type == "agent/inbox/spliced"
            && data.get("target").and_then(Value::as_str) == Some("next-turn")
            && data
                .get("inserted")
                .and_then(Value::as_array)
                .is_some_and(|inserted| !inserted.is_empty());
        self.previous = Some((event_type.to_string(), next_turn_splice));
        Ok(())
    }

    /// TS `transformChunk`.
    fn transform_chunk(
        &mut self,
        event: Map<String, Value>,
        out: &mut Vec<Item>,
    ) -> Result<(), MigrationError> {
        let seq = event_seq(&event)?;
        let time = event_time(&event)?;
        let data = event_data(&event, "assistant/chunk data")?;
        let turn = required_count(data, "turn", "assistant/chunk data")?;
        let step = required_count(data, "step", "assistant/chunk data")?;
        let chunk = data
            .get("chunk")
            .cloned()
            .ok_or_else(|| refusal(format!("assistant/chunk {seq} lacks required member chunk")))?;
        let mismatched = match &self.pending {
            Some(group) => group.terminal || group.turn != turn || group.step != step,
            None => false,
        };
        if mismatched {
            self.finish_attempt(out)?;
        } else if self.pending.is_some() {
            self.flush_buffered(out)?;
        }
        if self.pending.is_none() {
            self.pending = Some(AttemptGroup::new(turn, step));
        }
        self.assert_attempt_cut(seq)?;
        let group = self
            .pending
            .as_mut()
            .ok_or_else(|| refusal("v1-to-v2 lost its pending attempt group"))?;
        group
            .accumulator
            .get_or_insert_with(StreamAccumulator::new)
            .push(time, &chunk)?;
        record_chunk_span(group, seq, 1, time);
        if chunk.get("type").and_then(Value::as_str) == Some("finish") {
            group.terminal = true;
        }
        Ok(())
    }

    /// TS `transformReleasedRun` for packed assistant-chunk runs.
    fn transform_run_impl(
        &mut self,
        run: PackedRun,
        out: &mut Vec<Item>,
    ) -> Result<(), MigrationError> {
        self.previous = None;
        self.last_time = run.last_time;
        let mismatched = match &self.pending {
            Some(group) => group.terminal || group.turn != run.turn || group.step != run.step,
            None => false,
        };
        if mismatched {
            self.finish_attempt(out)?;
        } else if self.pending.is_some() {
            self.flush_buffered(out)?;
        }
        if self.pending.is_none() {
            self.pending = Some(AttemptGroup::new(run.turn, run.step));
        }
        if (run.first_seq < self.source_cut) != (run.last_seq < self.source_cut) {
            return Err(refusal(format!(
                "inherited Session cut {} splits one Assistant attempt",
                self.source_cut
            )));
        }
        let group = self
            .pending
            .as_mut()
            .ok_or_else(|| refusal("v1-to-v2 lost its pending attempt group"))?;
        flush_accumulator(group)?;
        append_stream_record(&mut group.stream, run.stream, run.last_time)?;
        record_chunk_span(group, run.first_seq, run.event_count, run.last_time);
        Ok(())
    }

    /// TS `transformMessage`.
    fn transform_message(
        &mut self,
        event: Map<String, Value>,
        out: &mut Vec<Item>,
    ) -> Result<(), MigrationError> {
        let seq = event_seq(&event)?;
        let data = event_data(&event, "assistant/message data")?;
        let turn = required_count(data, "turn", "assistant/message data")?;
        let step = required_count(data, "step", "assistant/message data")?;
        let sources = event
            .get("sourceEventSeqs")
            .and_then(Value::as_array)
            .map(|members| {
                members
                    .iter()
                    .map(|member| count(member, "assistant/message sources"))
                    .collect::<Result<Vec<u64>, MigrationError>>()
            })
            .transpose()?;
        let mismatched = match &self.pending {
            Some(group) => group.turn != turn || group.step != step,
            None => false,
        };
        if mismatched {
            self.finish_attempt(out)?;
            let event = self.message_event(event, None)?;
            self.emit_source(event, out)?;
            return Ok(());
        }
        let Some(sources) = sources else {
            if self.pending.is_some() {
                return Err(refusal(format!(
                    "assistant/message {seq} does not cite its complete v1 chunk attempt"
                )));
            }
            let event = self.message_event(event, None)?;
            self.emit_source(event, out)?;
            return Ok(());
        };
        if sources.is_empty() {
            self.finish_attempt(out)?;
            let event = self.message_event(event, None)?;
            self.emit_source(event, out)?;
            return Ok(());
        }
        let matches = match &self.pending {
            Some(group) => matches_chunk_sources(group, &sources),
            None => false,
        };
        if !matches {
            return Err(refusal(format!(
                "assistant/message {seq} chunk references are not one complete ordered attempt"
            )));
        }
        self.assert_attempt_cut(seq)?;
        let mut group = self
            .pending
            .take()
            .ok_or_else(|| refusal("v1-to-v2 lost its pending attempt group"))?;
        group.terminal = true;
        let buffered = std::mem::take(&mut group.buffered);
        for buffered_event in buffered {
            self.emit_source(buffered_event, out)?;
        }
        let event = self.message_event(event, Some(group))?;
        self.emit_source(event, out)?;
        Ok(())
    }

    /// TS `finishAttempt`.
    fn finish_attempt(&mut self, out: &mut Vec<Item>) -> Result<(), MigrationError> {
        let Some(mut group) = self.pending.take() else {
            return Ok(());
        };
        flush_accumulator(&mut group)?;
        if let (Some(origin), Some(time)) = (group.last_chunk_seq, group.last_chunk_time) {
            let stream: Vec<Value> = group
                .stream
                .iter()
                .map(|record| record.record.clone())
                .collect();
            let data = json!({ "turn": group.turn, "step": group.step, "stream": stream });
            self.emit_generated(origin, "assistant/attempt", data, time, out)?;
        }
        let buffered = std::mem::take(&mut group.buffered);
        for event in buffered {
            self.emit_source(event, out)?;
        }
        Ok(())
    }

    /// TS `flushBuffered`.
    fn flush_buffered(&mut self, out: &mut Vec<Item>) -> Result<(), MigrationError> {
        let buffered = match &mut self.pending {
            Some(group) => std::mem::take(&mut group.buffered),
            None => Vec::new(),
        };
        for event in buffered {
            self.emit_source(event, out)?;
        }
        Ok(())
    }

    /// TS `emitSource`.
    fn emit_source(
        &mut self,
        mut event: Map<String, Value>,
        out: &mut Vec<Item>,
    ) -> Result<(), MigrationError> {
        let seq = event_seq(&event)?;
        let time = event_time(&event)?;
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if self.is_seeded && seq == self.source_cut && event_type == "session/end-seed" {
            event.insert("data".to_string(), json!({ "inherited": true }));
        }
        self.ensure_target_cut(seq, time, &event_type, out)?;
        self.mapping.insert(seq, self.target_seq);
        let event = self.remap_references(event)?;
        out.push(Item::Event(event));
        self.target_seq += 1;
        Ok(())
    }

    /// TS `emitGenerated`: no mapping entry is recorded for generated events.
    fn emit_generated(
        &mut self,
        origin: u64,
        event_type: &str,
        data: Value,
        time: i64,
        out: &mut Vec<Item>,
    ) -> Result<(), MigrationError> {
        self.ensure_target_cut(origin, time, event_type, out)?;
        let mut event = Map::new();
        event.insert("type".to_string(), Value::from(event_type));
        event.insert("seq".to_string(), Value::from(self.target_seq));
        event.insert("time".to_string(), Value::from(time));
        event.insert("data".to_string(), data);
        let event = self.remap_references(event)?;
        out.push(Item::Event(event));
        self.target_seq += 1;
        Ok(())
    }

    /// TS `ensureTargetCut`.
    fn ensure_target_cut(
        &mut self,
        origin: u64,
        time: i64,
        event_type: &str,
        out: &mut Vec<Item>,
    ) -> Result<(), MigrationError> {
        if !self.is_seeded || self.target_cut.is_some() || origin < self.source_cut {
            return Ok(());
        }
        self.target_cut = Some(self.target_seq);
        if origin == self.source_cut && event_type == "session/end-seed" {
            return Ok(());
        }
        let mut marker = Map::new();
        marker.insert("type".to_string(), Value::from("session/end-seed"));
        marker.insert("seq".to_string(), Value::from(self.target_seq));
        marker.insert("time".to_string(), Value::from(time));
        marker.insert("data".to_string(), json!({ "inherited": true }));
        out.push(Item::Event(marker));
        self.target_seq += 1;
        Ok(())
    }

    /// TS `assertAttemptCut`: one attempt must not straddle the inherited cut.
    fn assert_attempt_cut(&self, member: u64) -> Result<(), MigrationError> {
        let first = self
            .pending
            .as_ref()
            .and_then(|group| group.spans.first().map(|(first, _)| *first))
            .unwrap_or(member);
        if (first < self.source_cut) != (member < self.source_cut) {
            return Err(refusal(format!(
                "inherited Session cut {} splits one Assistant attempt",
                self.source_cut
            )));
        }
        Ok(())
    }

    /// TS `messageEvent`: strips the consumed envelope sources and embeds the
    /// compacted attempt stream.
    fn message_event(
        &self,
        mut event: Map<String, Value>,
        group: Option<AttemptGroup>,
    ) -> Result<Map<String, Value>, MigrationError> {
        event.remove("sourceEventSeqs");
        let mut stream = Vec::new();
        if let Some(mut group) = group {
            flush_accumulator(&mut group)?;
            stream = group
                .stream
                .into_iter()
                .map(|record| record.record)
                .collect();
        }
        let data = event
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| refusal("assistant/message data must be an object"))?;
        data.insert("stream".to_string(), Value::Array(stream));
        Ok(event)
    }

    /// TS `mapOne`: every reference must name an already-emitted source event.
    fn map_one(&self, value: u64) -> Result<u64, MigrationError> {
        self.mapping.get(&value).copied().ok_or_else(|| {
            refusal(format!(
                "reference targets consumed assistant/chunk {value}"
            ))
        })
    }

    /// TS `remapReferences` + `remapPayloadReferences`.
    fn remap_references(
        &self,
        mut event: Map<String, Value>,
    ) -> Result<Map<String, Value>, MigrationError> {
        let seq = event_seq(&event)?;
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let label = format!("{event_type} {seq}");
        event.insert("seq".to_string(), Value::from(self.target_seq));
        if let Some(sources) = event.get("sourceEventSeqs").cloned() {
            let members = sources
                .as_array()
                .ok_or_else(|| refusal(format!("{label} sources must be an array")))?
                .iter()
                .map(|member| self.map_one(count(member, &format!("{label} sources"))?))
                .collect::<Result<Vec<u64>, MigrationError>>()?;
            event.insert(
                "sourceEventSeqs".to_string(),
                Value::Array(members.into_iter().map(Value::from).collect()),
            );
        }
        if let Some(surface_op) = event.get("surfaceOp").cloned() {
            if let Some(replacement) = surface_op.as_object() {
                let start = count(
                    replacement.get("start").unwrap_or(&Value::Null),
                    &format!("{label} surface start"),
                )?;
                let end = count(
                    replacement.get("end").unwrap_or(&Value::Null),
                    &format!("{label} surface end"),
                )?;
                event.insert(
                    "surfaceOp".to_string(),
                    json!({
                        "op": "replace",
                        "start": self.map_one(start)?,
                        "end": self.map_one(end)?,
                    }),
                );
            }
        }
        if let Some(data) = event.get_mut("data").and_then(Value::as_object_mut) {
            match event_type.as_str() {
                "command/done" => {
                    if let Some(source) = data.get("sourceEventSeq").cloned() {
                        let mapped =
                            self.map_one(count(&source, "command/done sourceEventSeq")?)?;
                        data.insert("sourceEventSeq".to_string(), Value::from(mapped));
                    }
                }
                "compaction/prune" | "compaction/summary" => {
                    let range = data
                        .get("shadowedRange")
                        .and_then(Value::as_object)
                        .cloned()
                        .ok_or_else(|| {
                            refusal(format!("{label} shadowedRange must be an object"))
                        })?;
                    let start = count(
                        range.get("start").unwrap_or(&Value::Null),
                        &format!("{label} shadowedRange start"),
                    )?;
                    let end = count(
                        range.get("end").unwrap_or(&Value::Null),
                        &format!("{label} shadowedRange end"),
                    )?;
                    data.insert(
                        "shadowedRange".to_string(),
                        json!({ "start": self.map_one(start)?, "end": self.map_one(end)? }),
                    );
                    if let Some(seqs) = data.get("shadowedSeqs").cloned() {
                        let members = seqs
                            .as_array()
                            .ok_or_else(|| {
                                refusal(format!("{label} shadowedSeqs must be an array"))
                            })?
                            .iter()
                            .map(|member| {
                                self.map_one(count(member, &format!("{label} shadowedSeqs"))?)
                            })
                            .collect::<Result<Vec<u64>, MigrationError>>()?;
                        data.insert(
                            "shadowedSeqs".to_string(),
                            Value::Array(members.into_iter().map(Value::from).collect()),
                        );
                    }
                }
                "session/title" | "session/title-llm-request" => {
                    if let Some(seqs) = data.get("messageSeqs").cloned() {
                        let members = seqs
                            .as_array()
                            .ok_or_else(|| {
                                refusal(format!("{label} messageSeqs must be an array"))
                            })?
                            .iter()
                            .map(|member| {
                                self.map_one(count(member, &format!("{label} messageSeqs"))?)
                            })
                            .collect::<Result<Vec<u64>, MigrationError>>()?;
                        data.insert(
                            "messageSeqs".to_string(),
                            Value::Array(members.into_iter().map(Value::from).collect()),
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(event)
    }
}

/// TS `recordChunkSpan`.
fn record_chunk_span(group: &mut AttemptGroup, first_seq: u64, event_count: u64, last_time: i64) {
    match group.spans.last_mut() {
        Some(previous) if previous.0 + previous.1 == first_seq => {
            previous.1 += event_count;
        }
        _ => group.spans.push((first_seq, event_count)),
    }
    group.chunk_count += event_count;
    group.last_chunk_seq = Some(first_seq + event_count - 1);
    group.last_chunk_time = Some(last_time);
}

/// TS `matchesChunkSources`.
fn matches_chunk_sources(group: &AttemptGroup, sources: &[u64]) -> bool {
    if sources.len() as u64 != group.chunk_count {
        return false;
    }
    let mut index = 0;
    for (first, event_count) in &group.spans {
        for offset in 0..*event_count {
            if sources.get(index) != Some(&(*first + offset)) {
                return false;
            }
            index += 1;
        }
    }
    true
}

/// TS `flushAccumulator`.
fn flush_accumulator(group: &mut AttemptGroup) -> Result<(), MigrationError> {
    if let Some(accumulator) = group.accumulator.take() {
        for record in accumulator.snapshot() {
            let last_time = record_last_time(&record)?;
            append_stream_record(&mut group.stream, record, last_time)?;
        }
    }
    Ok(())
}

/// TS `assertChunkEnvelope`.
fn assert_chunk_envelope(event: &Map<String, Value>) -> Result<(), MigrationError> {
    let seq = event_seq(event)?;
    let label = format!("assistant/chunk {seq}");
    check_keys(
        event,
        &["type", "seq", "time", "data"],
        &["ignorable", "sourceEventSeqs", "surfaceOp"],
        &label,
    )?;
    if let Some(ignorable) = event.get("ignorable")
        && ignorable != &Value::Bool(true)
    {
        return Err(refusal(format!(
            "{label} ignorable must be true when present"
        )));
    }
    Ok(())
}

impl Stage for StageV1ToV2 {
    fn name(&self) -> &'static str {
        "v1-to-v2"
    }

    /// The inherited cut is computed at finish (TS leaves
    /// `headerInheritedEventCount` undefined on this edge).
    fn predeclared_cut(&self) -> Option<u64> {
        None
    }

    fn transform_event(&mut self, event: Map<String, Value>) -> Result<Vec<Item>, MigrationError> {
        let seq = event_seq(&event)?;
        let time = event_time(&event)?;
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let label = format!("{event_type} {seq} data");
        if event_type == "assistant/chunk" {
            assert_chunk_envelope(&event)?;
        }
        if v0_disposition(&event_type).is_none() {
            return Err(refusal(format!(
                "format v1 contains unknown event type {event_type:?} at seq {seq}"
            )));
        }
        if self.decoded && event_type != "assistant/chunk" {
            let data = event_data(&event, &label)?;
            assert_v0_payload(&event_type, data, true, &label)?;
        }
        let interrupted = self.legacy_interrupted_turn(&event_type, &event)?;
        if event_type == "turn/start" && self.open_turn.is_some() && interrupted.is_none() {
            let data = event_data(&event, &label)?;
            let turn = count(data.get("turn").unwrap_or(&Value::Null), "turn/start turn")?;
            return Err(refusal(format!(
                "turn/start {turn} does not close the prior turn"
            )));
        }
        if event_type == "session-log-deepseek/delivery-accepted" {
            let data = event_data(&event, &label)?;
            let inherited = self.parent_session && seq < self.source_cut;
            if data.get("sessionFormatVersion") == Some(&Value::from(1u64))
                && !inherited
                && data
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    != self.session_id
            {
                return Err(refusal(
                    "current-generation delivery marker names the wrong Session",
                ));
            }
        }
        self.observe_legacy_turn(&event_type, &event)?;
        self.last_time = time;
        let mut out = Vec::new();
        if let Some(old_turn) = interrupted {
            self.finish_attempt(&mut out)?;
            self.emit_generated(
                seq,
                "turn/end",
                json!({ "turn": old_turn, "reason": { "kind": "interrupted" } }),
                time,
                &mut out,
            )?;
        }
        // TS `splitLegacyGoalChange`.
        if event_type == "user/message" {
            let data = event_data(&event, &label)?;
            if let Some(source) = data.get("source").and_then(Value::as_object)
                && source.get("kind").and_then(Value::as_str) == Some("goal")
                && source.contains_key("change")
            {
                let change = source.get("change").cloned().unwrap_or(Value::Null);
                self.emit_generated(seq, "goal/change", change, time, &mut out)?;
                let mut event = event;
                event
                    .get_mut("data")
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| refusal(format!("{label} must be an object")))?
                    .insert(
                        "source".to_string(),
                        json!({ "kind": "plugin", "plugin": "goal" }),
                    );
                self.emit_source(event, &mut out)?;
                return Ok(out);
            }
        }
        if event_type == "assistant/chunk" {
            self.transform_chunk(event, &mut out)?;
            return Ok(out);
        }
        if event_type == "assistant/message" {
            self.transform_message(event, &mut out)?;
            return Ok(out);
        }
        if matches!(
            event_type.as_str(),
            "turn/end" | "step/end" | "llm/retry" | "llm/retry-started"
        ) {
            self.finish_attempt(&mut out)?;
            self.emit_source(event, &mut out)?;
            return Ok(out);
        }
        if let Some(group) = &mut self.pending {
            group.buffered.push(event);
            return Ok(out);
        }
        self.emit_source(event, &mut out)?;
        Ok(out)
    }

    fn transform_run(&mut self, run: PackedRun) -> Result<Vec<Item>, MigrationError> {
        let mut out = Vec::new();
        self.transform_run_impl(run, &mut out)?;
        Ok(out)
    }

    /// TS `finishMigration`.
    fn finish(&mut self) -> Result<(Vec<Item>, u64), MigrationError> {
        let mut out = Vec::new();
        self.finish_attempt(&mut out)?;
        if self.is_seeded && self.target_cut.is_none() {
            self.target_cut = Some(self.target_seq);
            let mut marker = Map::new();
            marker.insert("type".to_string(), Value::from("session/end-seed"));
            marker.insert("seq".to_string(), Value::from(self.target_seq));
            marker.insert("time".to_string(), Value::from(self.last_time));
            marker.insert("data".to_string(), json!({ "inherited": true }));
            out.push(Item::Event(marker));
            self.target_seq += 1;
        }
        Ok((out, self.target_cut.unwrap_or(0)))
    }
}
