use std::collections::VecDeque;

use dsh_protocol::terminal::{Page, Status};

/// Bounded, line-oriented view of the PTY. Control sequences and readiness
/// markers do not reach the model or the session journal.
pub(super) struct Screen {
    tail: VecDeque<u8>,
    retained: usize,
    written: u64,
    marker: Vec<u8>,
    matched: usize,
    utf8: Vec<u8>,
    parser: Parser,
    pub prompts: u64,
    pub status: Status,
    pub input_closed: bool,
}

/// Scans only newly retained bytes for a newline-delimited command status frame.
pub(super) struct StatusFrame<'a> {
    start: &'a [u8],
    start_match: Option<usize>,
    pub started: bool,
    prefix: &'a [u8],
    cursor: u64,
    matched: usize,
    digits: bool,
}

impl<'a> StatusFrame<'a> {
    pub fn new(start: &'a str, prefix: &'a str, cursor: u64) -> Self {
        Self {
            start: start.as_bytes(),
            start_match: Some(0),
            started: false,
            prefix: prefix.as_bytes(),
            cursor,
            matched: 0,
            digits: false,
        }
    }

    pub fn seen(&mut self, screen: &Screen) -> bool {
        let retained_from = screen.written.saturating_sub(screen.tail.len() as u64);
        if self.cursor < retained_from {
            self.start_match = None;
            self.matched = 0;
            self.digits = false;
        }
        let offset = self.cursor.saturating_sub(retained_from) as usize;
        self.cursor = screen.written;
        for &byte in screen.tail.iter().skip(offset) {
            if !self.started {
                if byte == b'\n' {
                    self.started = self.start_match == Some(self.start.len());
                    self.start_match = Some(0);
                } else {
                    self.start_match = self
                        .start_match
                        .filter(|offset| self.start.get(*offset) == Some(&byte))
                        .map(|offset| offset + 1);
                }
            }
            if !self.started {
                continue;
            }
            if self.matched == self.prefix.len() {
                if byte.is_ascii_digit() {
                    self.digits = true;
                    continue;
                }
                if byte == b'\n' && self.digits {
                    return true;
                }
                self.digits = false;
                self.matched = 0;
            }
            if byte == self.prefix[self.matched] {
                self.matched += 1;
            } else {
                // The prefix starts with a newline and contains no other newlines.
                self.matched = usize::from(byte == self.prefix[0]);
            }
        }
        false
    }
}

#[derive(Default)]
enum Parser {
    #[default]
    Text,
    Escape,
    Csi,
    String,
    StringEscape,
}

impl Screen {
    pub fn new(retained: usize, marker: &[u8]) -> Self {
        Self {
            tail: VecDeque::new(),
            retained,
            written: 0,
            marker: marker.to_vec(),
            matched: 0,
            utf8: Vec::with_capacity(4),
            parser: Parser::default(),
            prompts: 0,
            status: Status::Running,
            input_closed: false,
        }
    }

    pub fn append(&mut self, data: &[u8]) {
        for &byte in data {
            if matches!(self.parser, Parser::Text) && byte == self.marker[self.matched] {
                self.matched += 1;
                if self.matched == self.marker.len() {
                    self.matched = 0;
                    self.prompts += 1;
                }
                continue;
            }
            if self.matched != 0 {
                let matched = std::mem::take(&mut self.matched);
                for index in 0..matched {
                    self.render(self.marker[index]);
                }
                if matches!(self.parser, Parser::Text) && byte == self.marker[0] {
                    self.matched = 1;
                    continue;
                }
            }
            self.render(byte);
        }
    }

    fn render(&mut self, byte: u8) {
        self.parser = match self.parser {
            Parser::Text if byte == 0x1b => Parser::Escape,
            Parser::Text => {
                if byte == b'\n' || byte == b'\t' || byte >= 0x20 && byte != 0x7f {
                    self.push_text(byte);
                }
                Parser::Text
            }
            Parser::Escape => match byte {
                b'[' => Parser::Csi,
                b']' | b'P' | b'X' | b'^' | b'_' => Parser::String,
                _ => Parser::Text,
            },
            Parser::Csi if (0x40..=0x7e).contains(&byte) => Parser::Text,
            Parser::Csi => Parser::Csi,
            Parser::String if byte == 7 => Parser::Text,
            Parser::String if byte == 0x1b => Parser::StringEscape,
            Parser::String => Parser::String,
            Parser::StringEscape if byte == b'\\' => Parser::Text,
            Parser::StringEscape => Parser::String,
        };
    }

    fn push_text(&mut self, byte: u8) {
        self.utf8.push(byte);
        while !self.utf8.is_empty() {
            let width = match std::str::from_utf8(&self.utf8) {
                Ok(_) => self.utf8.len(),
                Err(error) if error.error_len().is_none() => return,
                Err(error) => {
                    if let Some(invalid) = error.error_len() {
                        self.utf8.drain(..invalid);
                        for byte in "�".as_bytes() {
                            self.push_byte(*byte);
                        }
                    }
                    continue;
                }
            };
            for index in 0..width {
                self.push_byte(self.utf8[index]);
            }
            self.utf8.clear();
        }
    }

    fn push_byte(&mut self, byte: u8) {
        if self.tail.len() == self.retained {
            self.tail.pop_front();
        }
        self.tail.push_back(byte);
        self.written += 1;
    }

    pub fn finish(&mut self) {
        self.input_closed = true;
        if !self.utf8.is_empty() {
            self.utf8.clear();
            for byte in "�".as_bytes() {
                self.push_byte(*byte);
            }
        }
    }

    pub fn cursor(&self) -> u64 {
        self.written
    }

    pub fn since(&self, cursor: u64, cap: usize) -> (String, bool) {
        let wanted = self.written.saturating_sub(cursor);
        let count = usize::try_from(wanted)
            .unwrap_or(usize::MAX)
            .min(self.tail.len())
            .min(cap);
        let bytes: Vec<_> = self
            .tail
            .iter()
            .skip(self.tail.len() - count)
            .copied()
            .collect();
        let text = text_tail(&bytes, count);
        (text, wanted > count as u64)
    }

    pub fn page(&self, offset: usize, count: usize, cap: usize) -> Page {
        let bytes: Vec<_> = self.tail.iter().copied().collect();
        let view = text_tail(&bytes, bytes.len());
        let lines: Vec<_> = view.split('\n').collect();
        let end = offset.min(lines.len());
        let start = end.saturating_add(count).min(lines.len());
        let selected = lines[lines.len() - start..lines.len() - end].join("\n");
        Page {
            text: text_tail(selected.as_bytes(), cap),
            total_lines: lines.len(),
            line_begin: end,
            line_end: start,
            truncated: self.written > self.tail.len() as u64 || selected.len() > cap,
        }
    }
}

fn text_tail(bytes: &[u8], cap: usize) -> String {
    let tail = &bytes[bytes.len().saturating_sub(cap)..];
    let first = tail
        .iter()
        .position(|byte| byte & 0b1100_0000 != 0b1000_0000)
        .unwrap_or(tail.len());
    let mut text = String::new();
    for chunk in tail[first..].utf8_chunks() {
        for ch in chunk
            .valid()
            .chars()
            .chain((!chunk.invalid().is_empty()).then_some('\u{fffd}'))
        {
            if text.len() + ch.len_utf8() > cap {
                return text;
            }
            text.push(ch);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_utf8_and_prompt_across_reads_without_exposing_controls() {
        let mut screen = Screen::new(32, b"\x1eprivate\x1f");
        screen.append(b"\x1b[31mred\x1b[0m\r\n\x1b]title\x07\xe2\x82\x1epri");
        assert_eq!(screen.since(0, 32).0, "red\n");
        assert_eq!(screen.prompts, 0);
        let cursor = screen.cursor();
        screen.append(b"vate\x1f\xac");
        assert_eq!(screen.prompts, 1);
        assert_eq!(screen.since(cursor, 32).0, "€");
        screen.append(b"\xf0x");
        assert_eq!(screen.since(0, 32).0, "red\n€�x");
    }

    #[test]
    fn waits_for_a_complete_new_status_frame() {
        let mut screen = Screen::new(32, b"\x1eprivate\x1f");
        screen.append(b"\nEND:0\n");
        let mut frame = StatusFrame::new("START", "\nEND:", screen.cursor());
        screen.append(b"echo START\nEND:99\nSTA");
        assert!(!frame.seen(&screen));
        assert!(!frame.started);
        screen.append(b"RT\n");
        assert!(!frame.seen(&screen));
        assert!(frame.started);
        screen.append(b"hello\nEND:");
        assert!(!frame.seen(&screen));
        screen.append(b"x\nEN");
        assert!(!frame.seen(&screen));
        screen.append(b"D:23");
        assert!(!frame.seen(&screen));
        screen.append(b"\n");
        assert!(frame.seen(&screen));
    }
}
