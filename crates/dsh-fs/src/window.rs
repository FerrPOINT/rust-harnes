//! Bounded, line-numbered read windows and the model-facing read envelope.
//! Port of `packages/fs/tool-fs/src/read-render.ts`.

use std::io::Read;

use crate::error::FsError;

/// One returned line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTextLine {
    /// 1-based line number in the file.
    pub number: u64,
    /// Line text without its trailing newline.
    pub text: String,
}

/// The windowed result [`build_window`] produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowResult {
    /// Returned lines, already numbered.
    pub lines: Vec<FileTextLine>,
    /// Exact total line count in the file.
    pub total_lines: u64,
    /// Whether selected output hit the byte cap.
    truncated_by_bytes: bool,
}

/// Resolved read window (the TS `ReadWindow` after defaulting).
#[derive(Debug, Clone, Copy)]
pub struct ReadWindow {
    /// 1-based first line to return.
    pub offset: u64,
    /// Maximum number of lines to return.
    pub limit: u64,
    /// Maximum characters returned for a single line; overflow is truncated
    /// with a suffix.
    pub max_line_length: usize,
    /// Maximum bytes of selected output; overflow stops the scan and marks
    /// `truncated_by_bytes`.
    pub max_bytes: usize,
}

struct LineScanner<'a> {
    window: &'a ReadWindow,
    result: WindowResult,
    line: String,
    line_chars: usize,
    ends_with_cr: bool,
    output_bytes: usize,
}

impl LineScanner<'_> {
    fn wanted(&self) -> bool {
        !self.result.truncated_by_bytes
            && self.result.total_lines + 1 >= self.window.offset
            && (self.result.lines.len() as u64) < self.window.limit
    }

    fn accept(&mut self, text: &str) {
        for character in text.chars() {
            if character == '\n' {
                self.end_line();
            } else {
                self.line_chars += 1;
                self.ends_with_cr = character == '\r';
                if self.line_chars <= self.window.max_line_length && self.wanted() {
                    self.line.push(character);
                }
            }
        }
    }

    fn end_line(&mut self) {
        if self.wanted() {
            let chars = self.line_chars - usize::from(self.ends_with_cr);
            if self.ends_with_cr && self.line_chars <= self.window.max_line_length {
                self.line.pop();
            }
            if chars > self.window.max_line_length {
                use std::fmt::Write as _;
                let _ = write!(
                    self.line,
                    "... (line truncated to {} chars)",
                    self.window.max_line_length
                );
            }
            let bytes = self.line.len() + usize::from(!self.result.lines.is_empty());
            if self.output_bytes + bytes > self.window.max_bytes {
                self.result.truncated_by_bytes = true;
                self.line.clear();
            } else {
                self.output_bytes += bytes;
                self.result.lines.push(FileTextLine {
                    number: self.result.total_lines + 1,
                    text: std::mem::take(&mut self.line),
                });
            }
        }
        self.result.total_lines += 1;
        self.line_chars = 0;
        self.ends_with_cr = false;
    }
}

/// Build a bounded UTF-8 window without allocating the complete file or a
/// complete unbounded line. Count and validate the rest of the input as well.
pub fn read_window(
    mut reader: impl Read,
    request: &ReadWindow,
    display_path: &str,
) -> Result<WindowResult, FsError> {
    const SAMPLE: u64 = 8192;
    let io_error = |error| FsError::from_io(&error, "read", display_path);
    let text_error = |reason| FsError::NotText {
        verb: "read",
        path: display_path.to_owned(),
        reason,
    };
    let mut sample = Vec::new();
    (&mut reader)
        .take(SAMPLE)
        .read_to_end(&mut sample)
        .map_err(io_error)?;
    if sample.contains(&0) {
        return Err(text_error("binary file"));
    }
    let mut reader = std::io::Cursor::new(sample).chain(reader);
    let mut scanner = LineScanner {
        window: request,
        result: WindowResult {
            lines: Vec::new(),
            total_lines: 0,
            truncated_by_bytes: false,
        },
        line: String::new(),
        line_chars: 0,
        ends_with_cr: false,
        output_bytes: 0,
    };
    let mut buffer = [0; 8192 + 3];
    let mut carry = 0;
    loop {
        let length = match reader.read(&mut buffer[carry..]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.map_err(io_error)?,
        };
        if length == 0 {
            if carry != 0 {
                return Err(text_error("invalid UTF-8 text"));
            }
            break;
        }
        let filled = carry + length;
        match std::str::from_utf8(&buffer[..filled]) {
            Ok(text) => {
                scanner.accept(text);
                carry = 0;
            }
            Err(error) if error.error_len().is_none() => {
                let valid = error.valid_up_to();
                let text = std::str::from_utf8(&buffer[..valid])
                    .map_err(|_| text_error("invalid UTF-8 text"))?;
                scanner.accept(text);
                buffer.copy_within(valid..filled, 0);
                carry = filled - valid;
            }
            Err(_) => return Err(text_error("invalid UTF-8 text")),
        }
    }
    if scanner.line_chars > 0 {
        scanner.end_line();
    }
    let result = scanner.result;
    let total_lines = result.total_lines;
    if !result.truncated_by_bytes
        && request.offset > total_lines
        && !(total_lines == 0 && request.offset == 1)
    {
        return Err(FsError::OffsetOutOfRange {
            offset: request.offset,
            path: display_path.to_string(),
            total_lines,
        });
    }
    Ok(result)
}

/// The outcome [`format_read_output`] renders (the TS `FileReadOutcome`).
#[derive(Debug, Clone)]
pub struct FileReadOutcome {
    /// 1-based first line requested.
    pub offset: u64,
    /// Returned lines, already numbered.
    pub lines: Vec<FileTextLine>,
    /// Exact total line count in the file.
    pub total_lines: u64,
    /// Whether selected output hit the byte cap.
    pub truncated_by_bytes: bool,
}

#[cfg(test)]
impl WindowResult {
    /// The renderable outcome with the requested offset attached.
    pub fn into_outcome(self, offset: u64) -> FileReadOutcome {
        FileReadOutcome {
            offset,
            lines: self.lines,
            total_lines: self.total_lines,
            truncated_by_bytes: self.truncated_by_bytes,
        }
    }
}

/// Format a read outcome as the OpenCode-style line-numbered envelope (the
/// exact TS `formatReadOutput` text).
pub fn format_read_output(display_path: &str, outcome: &FileReadOutcome) -> String {
    let end_line = outcome
        .lines
        .last()
        .map(|line| line.number)
        .unwrap_or(outcome.offset.saturating_sub(1));
    let footer = if outcome.truncated_by_bytes {
        format!(
            "(Output capped. Showing lines {}-{end_line}. Use offset={} to continue.)",
            outcome.offset,
            end_line + 1
        )
    } else if end_line < outcome.total_lines {
        format!(
            "(Showing lines {}-{end_line} of {}. Use offset={} to continue.)",
            outcome.offset,
            outcome.total_lines,
            end_line + 1
        )
    } else {
        format!("(End of file - total {} lines)", outcome.total_lines)
    };
    let body = if outcome.lines.is_empty() {
        footer.clone()
    } else {
        let numbered = outcome
            .lines
            .iter()
            .map(|line| format!("{}: {}", line.number, line.text))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{numbered}\n\n{footer}")
    };
    format!("<path>{display_path}</path>\n<type>file</type>\n<content>\n{body}\n</content>")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_window(
        text: &str,
        request: &ReadWindow,
        display_path: &str,
    ) -> Result<WindowResult, FsError> {
        read_window(text.as_bytes(), request, display_path)
    }

    fn window(offset: u64, limit: u64) -> ReadWindow {
        ReadWindow {
            offset,
            limit,
            max_line_length: 2000,
            max_bytes: 50 * 1024,
        }
    }

    #[test]
    fn counts_lines_the_ts_way() {
        let result = build_window("a\n", &window(1, 2000), "x").expect("window");
        assert_eq!(result.total_lines, 1);
        assert_eq!(result.lines[0].text, "a");
        let result = build_window("a\n\n", &window(1, 2000), "x").expect("window");
        assert_eq!(result.total_lines, 2);
        let result = build_window("", &window(1, 2000), "x").expect("window");
        assert_eq!(result.total_lines, 0);
        let result = build_window("no-newline", &window(1, 2000), "x").expect("window");
        assert_eq!(result.total_lines, 1);
    }

    #[test]
    fn utf8_split_over_the_sample_boundary_and_long_lines_have_a_bounded_window() {
        let text = format!("{}💬\r\nsecond\r\n", "a".repeat(8191));
        let result = build_window(&text, &window(1, 2000), "attachment").expect("window");
        assert_eq!(result.total_lines, 2);
        assert_eq!(
            result.lines[0].text,
            format!("{}... (line truncated to 2000 chars)", "a".repeat(2000))
        );
        assert_eq!(result.lines[1].text, "second");
        let invalid = "a".repeat(8192) + "\n";
        let mut bytes = invalid.into_bytes();
        bytes.extend([0xf0, 0x9f]);
        assert_eq!(
            read_window(&bytes[..], &window(1, 1), "attachment")
                .expect_err("invalid late UTF-8")
                .code(),
            "FS_NOT_TEXT"
        );
    }

    #[test]
    fn strips_carriage_returns() {
        let result = build_window("a\r\nb\r\n", &window(1, 2000), "x").expect("window");
        assert_eq!(result.lines[0].text, "a");
        assert_eq!(result.lines[1].text, "b");
    }

    #[test]
    fn offset_past_eof_fails_loud() {
        let error = build_window("a\n", &window(5, 10), "file.txt").expect_err("out of range");
        assert_eq!(error.code(), "FS_NOT_FOUND");
        assert_eq!(
            error.to_string(),
            "offset 5 is out of range for \"file.txt\" (1 lines)"
        );
    }

    #[test]
    fn empty_file_offset_one_is_valid() {
        let result = build_window("", &window(1, 10), "file.txt").expect("window");
        assert!(result.lines.is_empty());
        assert_eq!(result.total_lines, 0);
    }

    #[test]
    fn long_lines_truncate_with_suffix() {
        let long = "x".repeat(3000);
        let result = build_window(&long, &window(1, 10), "file.txt").expect("window");
        assert_eq!(
            result.lines[0].text,
            format!("{}... (line truncated to 2000 chars)", "x".repeat(2000))
        );
    }

    #[test]
    fn byte_cap_stops_the_window_but_counts_lines() {
        let mut request = window(1, 2000);
        request.max_bytes = 3;
        let text = "aa\nbb\ncc\n";
        let result = build_window(text, &request, "file.txt").expect("window");
        assert_eq!(result.total_lines, 3);
        assert!(result.truncated_by_bytes);
        assert_eq!(result.lines.len(), 1);
    }

    #[test]
    fn formats_the_end_of_file_envelope() {
        let result = build_window("hello\n", &window(1, 2000), "greeting.txt")
            .expect("window")
            .into_outcome(1);
        let text = format_read_output("greeting.txt", &result);
        assert_eq!(
            text,
            "<path>greeting.txt</path>\n<type>file</type>\n<content>\n1: hello\n\n(End of file - total 1 lines)\n</content>"
        );
    }

    #[test]
    fn formats_the_continuation_footer() {
        let result = build_window("l1\nl2\nl3\nl4\nl5\n", &window(2, 2), "big.txt")
            .expect("window")
            .into_outcome(2);
        let text = format_read_output("big.txt", &result);
        assert_eq!(
            text,
            "<path>big.txt</path>\n<type>file</type>\n<content>\n2: l2\n3: l3\n\n(Showing lines 2-3 of 5. Use offset=4 to continue.)\n</content>"
        );
    }

    #[test]
    fn formats_the_capped_footer() {
        let mut request = window(1, 2000);
        request.max_bytes = 3;
        let result = build_window("aa\nbb\ncc\n", &request, "big.txt")
            .expect("window")
            .into_outcome(1);
        let text = format_read_output("big.txt", &result);
        assert_eq!(
            text,
            "<path>big.txt</path>\n<type>file</type>\n<content>\n1: aa\n\n(Output capped. Showing lines 1-1. Use offset=2 to continue.)\n</content>"
        );
    }
}
