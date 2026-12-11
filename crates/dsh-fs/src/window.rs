//! Bounded, line-numbered read windows and the model-facing read envelope.
//! Port of `packages/fs/tool-fs/src/read-render.ts` reduced to whole-file
//! reads (the Rust port reads the file into memory; the TS streaming branch
//! exists only to bound memory on size-unknown backends).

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

/// Truncate one line to `max` characters with the TS overflow suffix.
fn truncate_line(line: &str, max: usize) -> String {
    let count = line.chars().count();
    if count <= max {
        return line.to_string();
    }
    let kept: String = line.chars().take(max).collect();
    format!("{kept}... (line truncated to {max} chars)")
}

/// Build the bounded window of `text` (decoded UTF-8, may contain `\r\n`).
///
/// Lines split on `\n`; a trailing `\r` is stripped per line; a final line
/// without a terminating `\n` still counts. An offset past EOF fails with the
/// TS `FS_NOT_FOUND` offset diagnostic.
pub fn build_window(
    text: &str,
    request: &ReadWindow,
    display_path: &str,
) -> Result<WindowResult, FsError> {
    let mut lines = Vec::new();
    let mut total_lines = 0_u64;
    let mut output_bytes = 0_usize;
    let mut truncated_by_bytes = false;
    let mut remainder = text;
    loop {
        let (raw, has_next) = match remainder.find('\n') {
            Some(index) => {
                let line = &remainder[..index];
                remainder = &remainder[index + 1..];
                (line, true)
            }
            None => (remainder, false),
        };
        if !has_next && raw.is_empty() {
            break;
        }
        total_lines += 1;
        let wanted = !truncated_by_bytes
            && total_lines >= request.offset
            && (lines.len() as u64) < request.limit;
        if wanted {
            let stripped = raw.strip_suffix('\r').unwrap_or(raw);
            let text = truncate_line(stripped, request.max_line_length);
            let bytes = text.len() + usize::from(!lines.is_empty());
            if output_bytes + bytes > request.max_bytes {
                truncated_by_bytes = true;
            } else {
                output_bytes += bytes;
                lines.push(FileTextLine {
                    number: total_lines,
                    text,
                });
            }
        }
        if !has_next {
            break;
        }
    }
    if !truncated_by_bytes
        && request.offset > total_lines
        && !(total_lines == 0 && request.offset == 1)
    {
        return Err(FsError::OffsetOutOfRange {
            offset: request.offset,
            path: display_path.to_string(),
            total_lines,
        });
    }
    Ok(WindowResult {
        lines,
        total_lines,
        truncated_by_bytes,
    })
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
