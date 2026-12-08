//! Lossless compact representation of one model-stream attempt
//! (`packages/llm/llm/src/assistant-stream.ts`): the accumulator that packs
//! consecutive deltas into `AssistantStreamRecord`s, the validating
//! [`expand_assistant_stream`] reader for records read at a durable boundary,
//! and the record-level readers the token accounting folds share.

use dsh_protocol::ids::ToolCallId;
use dsh_protocol::llm::{AssistantStreamRecord, StreamChunk};
use thiserror::Error;

use crate::assembler::BlockAssembler;

/// Largest magnitude the compact format accepts for times and indexes
/// (`Number.isSafeInteger`).
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// One model chunk paired with its original session timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct TimedStreamChunk {
    /// Chunk timestamp (unix epoch milliseconds).
    pub time: i64,
    /// The chunk itself.
    pub chunk: StreamChunk,
}

/// Validation failure of [`AssistantStreamAccumulator::push`] or
/// [`expand_assistant_stream`] (TS throws `TypeError`; the exact messages are
/// diagnostic text, not a contract).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct AssistantStreamError(pub String);

fn safe_time(value: i64) -> Result<i64, AssistantStreamError> {
    if value.abs() > MAX_SAFE_INTEGER {
        return Err(AssistantStreamError(format!(
            "Assistant stream time must be a safe integer, got {value}"
        )));
    }
    Ok(value)
}

fn safe_index(value: i64, label: &str) -> Result<i64, AssistantStreamError> {
    if !(0..=MAX_SAFE_INTEGER).contains(&value) {
        return Err(AssistantStreamError(format!(
            "{label} index must be a non-negative safe integer"
        )));
    }
    Ok(value)
}

fn safe_gap(previous: i64, next: i64) -> Option<i64> {
    let gap = next.checked_sub(previous)?;
    if previous.checked_add(gap)? == next {
        Some(gap)
    } else {
        None
    }
}

#[derive(Debug)]
enum MutableRecord {
    TextChunks {
        time0: i64,
        index: i64,
        dt: Vec<i64>,
        texts: Vec<String>,
        last_time: i64,
    },
    ReasoningChunks {
        time0: i64,
        index: i64,
        dt: Vec<i64>,
        texts: Vec<String>,
        last_time: i64,
    },
    ToolCallChunks {
        time0: i64,
        index: i64,
        dt: Vec<i64>,
        id: ToolCallId,
        name: Option<String>,
        args: Vec<String>,
        last_time: i64,
    },
    Chunk {
        time: i64,
        chunk: StreamChunk,
    },
}

/// Incrementally compacts one attempt without retaining a second raw-chunk
/// list (`AssistantStreamAccumulator`).
#[derive(Debug, Default)]
pub struct AssistantStreamAccumulator {
    records: Vec<MutableRecord>,
}

impl AssistantStreamAccumulator {
    /// An empty accumulator.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one timed chunk to the compact attempt stream.
    pub fn push(&mut self, value: TimedStreamChunk) -> Result<(), AssistantStreamError> {
        let time = safe_time(value.time)?;
        match value.chunk {
            StreamChunk::TextDelta { index, text } => {
                safe_index(index, "text-delta")?;
                self.push_text_delta(time, index, text, true);
            }
            StreamChunk::ReasoningDelta { index, text } => {
                safe_index(index, "reasoning-delta")?;
                self.push_text_delta(time, index, text, false);
            }
            StreamChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                safe_index(index, "tool-call-delta")?;
                if id.as_str().is_empty() || name.as_deref() == Some("") {
                    self.records.push(MutableRecord::Chunk {
                        time,
                        chunk: StreamChunk::ToolCallDelta {
                            index,
                            id,
                            name,
                            arguments_delta,
                        },
                    });
                    return Ok(());
                }
                let append_gap = match self.records.last() {
                    Some(MutableRecord::ToolCallChunks {
                        index: run_index,
                        id: run_id,
                        name: run_name,
                        last_time,
                        ..
                    }) if *run_index == index && *run_id == id && *run_name == name => {
                        safe_gap(*last_time, time)
                    }
                    _ => None,
                };
                if let Some(gap) = append_gap {
                    if let Some(MutableRecord::ToolCallChunks {
                        dt,
                        args,
                        last_time,
                        ..
                    }) = self.records.last_mut()
                    {
                        dt.push(gap);
                        args.push(arguments_delta);
                        *last_time = time;
                        return Ok(());
                    }
                }
                self.records.push(MutableRecord::ToolCallChunks {
                    time0: time,
                    index,
                    dt: Vec::new(),
                    id,
                    name,
                    args: vec![arguments_delta],
                    last_time: time,
                });
            }
            chunk @ (StreamChunk::BlockStart { .. }
            | StreamChunk::BlockEnd { .. }
            | StreamChunk::Usage { .. }
            | StreamChunk::Finish { .. }) => {
                self.records.push(MutableRecord::Chunk { time, chunk });
            }
        }
        Ok(())
    }

    fn push_text_delta(&mut self, time: i64, index: i64, text: String, is_text: bool) {
        let append_gap = match self.records.last() {
            Some(MutableRecord::TextChunks {
                index: run_index,
                last_time,
                ..
            }) if is_text && *run_index == index => safe_gap(*last_time, time),
            Some(MutableRecord::ReasoningChunks {
                index: run_index,
                last_time,
                ..
            }) if !is_text && *run_index == index => safe_gap(*last_time, time),
            _ => None,
        };
        if let Some(gap) = append_gap {
            if let Some(MutableRecord::TextChunks {
                dt,
                texts,
                last_time,
                ..
            })
            | Some(MutableRecord::ReasoningChunks {
                dt,
                texts,
                last_time,
                ..
            }) = self.records.last_mut()
            {
                dt.push(gap);
                texts.push(text);
                *last_time = time;
                return;
            }
        }
        self.push_fresh_text_run(time, index, text, is_text);
    }

    fn push_fresh_text_run(&mut self, time: i64, index: i64, text: String, is_text: bool) {
        let record = if is_text {
            MutableRecord::TextChunks {
                time0: time,
                index,
                dt: Vec::new(),
                texts: vec![text],
                last_time: time,
            }
        } else {
            MutableRecord::ReasoningChunks {
                time0: time,
                index,
                dt: Vec::new(),
                texts: vec![text],
                last_time: time,
            }
        };
        self.records.push(record);
    }

    /// The current compact attempt stream, suitable for a durable event.
    pub fn snapshot(&self) -> Vec<AssistantStreamRecord> {
        self.records
            .iter()
            .map(|record| match record {
                MutableRecord::TextChunks {
                    time0,
                    index,
                    dt,
                    texts,
                    ..
                } => AssistantStreamRecord::TextChunks {
                    time0: *time0,
                    index: *index,
                    dt: dt.clone(),
                    texts: texts.clone(),
                },
                MutableRecord::ReasoningChunks {
                    time0,
                    index,
                    dt,
                    texts,
                    ..
                } => AssistantStreamRecord::ReasoningChunks {
                    time0: *time0,
                    index: *index,
                    dt: dt.clone(),
                    texts: texts.clone(),
                },
                MutableRecord::ToolCallChunks {
                    time0,
                    index,
                    dt,
                    id,
                    name,
                    args,
                    ..
                } => AssistantStreamRecord::ToolCallChunks {
                    time0: *time0,
                    index: *index,
                    dt: dt.clone(),
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                },
                MutableRecord::Chunk { time, chunk } => AssistantStreamRecord::Chunk {
                    time: *time,
                    chunk: chunk.clone(),
                },
            })
            .collect()
    }
}

fn validate_run(
    time0: i64,
    index: i64,
    dt: &[i64],
    members: usize,
    label: &str,
) -> Result<(), AssistantStreamError> {
    safe_time(time0)?;
    safe_index(index, label)?;
    if dt.iter().any(|gap| gap.abs() > MAX_SAFE_INTEGER) {
        return Err(AssistantStreamError(format!(
            "{label} dt must contain safe integers"
        )));
    }
    if dt.len() != members - 1 {
        return Err(AssistantStreamError(format!(
            "{label} dt length must be one less than its members"
        )));
    }
    let mut time = time0;
    for gap in dt {
        time = time
            .checked_add(*gap)
            .filter(|t| t.abs() <= MAX_SAFE_INTEGER)
            .ok_or_else(|| {
                AssistantStreamError(format!("{label} member times must stay safe integers"))
            })?;
    }
    Ok(())
}

fn validate_record(record: &AssistantStreamRecord) -> Result<(), AssistantStreamError> {
    match record {
        AssistantStreamRecord::TextChunks {
            time0,
            index,
            dt,
            texts,
        }
        | AssistantStreamRecord::ReasoningChunks {
            time0,
            index,
            dt,
            texts,
        } => {
            let label = if matches!(record, AssistantStreamRecord::TextChunks { .. }) {
                "text-chunks"
            } else {
                "reasoning-chunks"
            };
            if texts.is_empty() {
                return Err(AssistantStreamError(format!(
                    "{label} texts must be non-empty"
                )));
            }
            validate_run(*time0, *index, dt, texts.len(), label)
        }
        AssistantStreamRecord::ToolCallChunks {
            time0,
            index,
            dt,
            id,
            name,
            args,
        } => {
            if args.is_empty() {
                return Err(AssistantStreamError(
                    "tool-call-chunks args must be non-empty".to_string(),
                ));
            }
            if id.as_str().is_empty() {
                return Err(AssistantStreamError(
                    "tool-call-chunks id must be a non-empty string".to_string(),
                ));
            }
            if name.as_deref() == Some("") {
                return Err(AssistantStreamError(
                    "tool-call-chunks name must be a non-empty string".to_string(),
                ));
            }
            validate_run(*time0, *index, dt, args.len(), "tool-call-chunks")
        }
        AssistantStreamRecord::Chunk { time, .. } => {
            safe_time(*time)?;
            Ok(())
        }
    }
}

/// Expands compact records into the exact timed chunk sequence
/// (`expandAssistantStream`). This is the validating path for records read at
/// a durable boundary.
pub fn expand_assistant_stream(
    stream: &[AssistantStreamRecord],
) -> Result<Vec<TimedStreamChunk>, AssistantStreamError> {
    let mut chunks = Vec::new();
    for record in stream {
        validate_record(record)?;
        match record {
            AssistantStreamRecord::Chunk { time, chunk } => {
                chunks.push(TimedStreamChunk {
                    time: *time,
                    chunk: chunk.clone(),
                });
            }
            AssistantStreamRecord::TextChunks {
                time0,
                index,
                dt,
                texts,
            }
            | AssistantStreamRecord::ReasoningChunks {
                time0,
                index,
                dt,
                texts,
            } => {
                let is_text = matches!(record, AssistantStreamRecord::TextChunks { .. });
                let mut time = *time0;
                for (member, text) in texts.iter().enumerate() {
                    if member > 0 {
                        time += dt[member - 1];
                    }
                    let chunk = if is_text {
                        StreamChunk::TextDelta {
                            index: *index,
                            text: text.clone(),
                        }
                    } else {
                        StreamChunk::ReasoningDelta {
                            index: *index,
                            text: text.clone(),
                        }
                    };
                    chunks.push(TimedStreamChunk { time, chunk });
                }
            }
            AssistantStreamRecord::ToolCallChunks {
                time0,
                index,
                dt,
                id,
                name,
                args,
            } => {
                let mut time = *time0;
                for (member, arguments_delta) in args.iter().enumerate() {
                    if member > 0 {
                        time += dt[member - 1];
                    }
                    chunks.push(TimedStreamChunk {
                        time,
                        chunk: StreamChunk::ToolCallDelta {
                            index: *index,
                            id: id.clone(),
                            name: name.clone(),
                            arguments_delta: arguments_delta.clone(),
                        },
                    });
                }
            }
        }
    }
    Ok(chunks)
}

/// The last raw chunk of one never-packed type (`lastAssistantStreamChunk`),
/// scanning backwards. Delta chunk types live in packed runs and are not
/// matched here.
pub fn last_assistant_stream_chunk<'a>(
    stream: &'a [AssistantStreamRecord],
    predicate: impl Fn(&'a StreamChunk) -> bool,
) -> Option<&'a StreamChunk> {
    stream.iter().rev().find_map(|record| match record {
        AssistantStreamRecord::Chunk { chunk, .. } if predicate(chunk) => Some(chunk),
        _ => None,
    })
}

/// The usage of one compact stream: the last `usage` chunk, when present.
pub fn stream_usage(stream: &[AssistantStreamRecord]) -> Option<dsh_protocol::message::TokenUsage> {
    last_assistant_stream_chunk(stream, |chunk| matches!(chunk, StreamChunk::Usage { .. }))
        .and_then(|chunk| match chunk {
            StreamChunk::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
}

/// Feeds one compact stream into a [`BlockAssembler`] without materializing
/// members (`assembleAssistantStream`): each run contributes one delta carrying
/// its joined fragments, which assembles the same blocks as the original
/// per-member deltas because assembly only concatenates them. The records are
/// trusted, not validated: validate a stream read at a durable boundary with
/// [`expand_assistant_stream`] first.
pub fn assemble_assistant_stream(stream: &[AssistantStreamRecord], assembler: &mut BlockAssembler) {
    for record in stream {
        match record {
            AssistantStreamRecord::Chunk { chunk, .. } => assembler.push(chunk),
            AssistantStreamRecord::TextChunks { index, texts, .. } => {
                assembler.push(&StreamChunk::TextDelta {
                    index: *index,
                    text: texts.join(""),
                });
            }
            AssistantStreamRecord::ReasoningChunks { index, texts, .. } => {
                assembler.push(&StreamChunk::ReasoningDelta {
                    index: *index,
                    text: texts.join(""),
                });
            }
            AssistantStreamRecord::ToolCallChunks {
                index,
                id,
                name,
                args,
                ..
            } => {
                assembler.push(&StreamChunk::ToolCallDelta {
                    index: *index,
                    id: id.clone(),
                    name: name.clone(),
                    arguments_delta: args.join(""),
                });
            }
        }
    }
}
