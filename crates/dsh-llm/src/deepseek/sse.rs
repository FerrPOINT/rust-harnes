//! SSE framing and frame decoding (`packages/llm/llm-deepseek/src/sse.ts`).
//!
//! The parser is a small incremental port of the `eventsource-parser`
//! semantics the TS adapter relies on: lines split on CRLF, LF, and lone CR;
//! `:`-prefixed lines are heartbeat comments; multiple `data` fields join with
//! `\n`; a blank line dispatches only when at least one `data` field was seen;
//! an unterminated tail is not an event.

use serde_json::Value;

use crate::deepseek::replay::object;
use crate::deepseek::transport::provider_error;
use crate::error::{LlmError, codes};

/// One complete SSE frame: the accumulated `data` payload plus the optional
/// `event` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// The `event` field, when the frame carries one.
    pub event: Option<String>,
    /// The joined `data` fields.
    pub data: String,
}

/// Incremental SSE frame parser fed with raw response bytes.
#[derive(Debug, Default)]
pub struct SseParser {
    /// Undecoded byte tail (a line split across reads, or a trailing CR that
    /// may yet pair with an LF).
    buffer: Vec<u8>,
    /// Data buffer of the frame being accumulated.
    data: String,
    /// Event field of the frame being accumulated.
    event: Option<String>,
    /// Whether the current frame saw at least one `data` field.
    has_data: bool,
    /// Whether the leading byte-order mark still has to be stripped.
    strip_bom: bool,
}

impl SseParser {
    /// A parser at stream start (strips a leading UTF-8 BOM, as
    /// `TextDecoderStream` does).
    pub fn new() -> Self {
        Self {
            strip_bom: true,
            ..Self::default()
        }
    }

    /// Feeds bytes; returns the frames completed by them.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        self.buffer.extend_from_slice(bytes);
        if self.strip_bom {
            if self.buffer.len() < 3 && self.buffer.starts_with(b"\xEF") {
                // A BOM may be split across reads; wait for enough bytes.
                return Vec::new();
            }
            self.strip_bom = false;
            if self.buffer.starts_with(b"\xEF\xBB\xBF") {
                self.buffer.drain(..3);
            }
        }
        let mut frames = Vec::new();
        while let Some((line, consumed, complete)) = self.take_line() {
            if !complete {
                break;
            }
            self.buffer.drain(..consumed);
            if let Some(frame) = self.process_line(&line) {
                frames.push(frame);
            }
        }
        frames
    }

    /// Ends the stream. An unterminated tail is not an event, so nothing is
    /// dispatched from it; the translator owns stream-completion errors.
    pub fn finish(self) -> Vec<SseFrame> {
        Vec::new()
    }

    /// Extracts one complete line. `(line, consumed, complete)`; an incomplete
    /// trailing CR returns `complete: false` and stays buffered.
    fn take_line(&self) -> Option<(Vec<u8>, usize, bool)> {
        for (index, byte) in self.buffer.iter().enumerate() {
            match byte {
                b'\n' => {
                    let mut line = self.buffer[..index].to_vec();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Some((line, index + 1, true));
                }
                b'\r' => {
                    if index + 1 == self.buffer.len() {
                        // A trailing CR may yet pair with an LF; wait for it.
                        return Some((Vec::new(), 0, false));
                    }
                    let consumed = if self.buffer[index + 1] == b'\n' {
                        index + 2
                    } else {
                        index + 1
                    };
                    return Some((self.buffer[..index].to_vec(), consumed, true));
                }
                _ => {}
            }
        }
        None
    }

    /// Processes one line; returns a frame when the line completes one.
    fn process_line(&mut self, line: &[u8]) -> Option<SseFrame> {
        if line.is_empty() {
            // Blank line: dispatch when any data field was seen.
            let frame = self.has_data.then(|| SseFrame {
                event: self.event.take(),
                data: std::mem::take(&mut self.data),
            });
            self.event = None;
            self.data.clear();
            self.has_data = false;
            return frame;
        }
        if line[0] == b':' {
            // Heartbeat comment: the surrounding read deadline counts the
            // bytes as activity, so nothing surfaces here.
            return None;
        }
        let (name, value) = match line.iter().position(|byte| *byte == b':') {
            Some(colon) => {
                let value = &line[colon + 1..];
                let value = value.strip_prefix(b" ").unwrap_or(value);
                (&line[..colon], value)
            }
            // A line without a colon is a field name with an empty value.
            None => (line, &line[..0]),
        };
        let value = String::from_utf8_lossy(value);
        match name {
            b"data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(&value);
                self.has_data = true;
            }
            b"event" => self.event = Some(value.into_owned()),
            // Other fields (`id`, `retry`, custom) carry no adapter meaning.
            _ => {}
        }
        None
    }
}

/// Decodes one SSE frame into a validated provider event (`parseSse`'s frame
/// half). An `error` event becomes the classified provider failure; a frame
/// whose `event` field disagrees with the JSON `type` is malformed.
pub fn decode_frame(frame: &SseFrame) -> Result<Value, LlmError> {
    let raw: Value = serde_json::from_str(&frame.data).map_err(|_| {
        LlmError::new(
            "DeepSeek Messages SSE contains invalid JSON",
            codes::MALFORMED_RESPONSE,
        )
    })?;
    let event = object(&raw, codes::MALFORMED_RESPONSE)?;
    let event_type = event.get("type").and_then(Value::as_str);
    if event_type.is_none()
        || frame
            .event
            .as_ref()
            .is_some_and(|name| Some(name.as_str()) != event_type)
    {
        return Err(LlmError::new(
            "DeepSeek Messages SSE event type mismatch",
            codes::MALFORMED_RESPONSE,
        ));
    }
    if event_type == Some("error") {
        return Err(provider_error(Some(&raw), None, None, None));
    }
    Ok(raw)
}
