//! Minimal YAML parser for SKILL.md frontmatter.
//!
//! The TS provider parses frontmatter with the full `yaml` package (YAML 1.2
//! core schema). `serde_yaml` is not available in the vendored dependency
//! set, so this module implements the subset real skill frontmatter uses, and
//! fails loud on anything outside it — matching the TS posture, where an
//! unparsable frontmatter skips the file with a warning instead of producing
//! a half-parsed skill.
//!
//! Supported:
//!
//! - block mappings (`key: value`) with arbitrary nesting by indentation;
//! - block sequences (`- item`) of scalars, nested under mapping values;
//! - literal (`|`) and folded (`>`) block scalars with clip/strip/keep
//!   chomping (`|-`, `|+`, `>-`, `>+`);
//! - plain, single-quoted, and double-quoted scalars, typed per the YAML 1.2
//!   core schema (`true`/`false`, `null`/`~`, integers, floats, else string);
//! - single-line flow sequences (`[a, b]`) and flow mappings (`{a: b}`),
//!   nestable up to a bounded depth;
//! - full-line and trailing ` #` comments;
//! - multi-line plain scalars (continuation lines fold to one space).
//!
//! Deliberately unsupported (fail loud): anchors/aliases/tags/directives,
//! multi-line quoted scalars, multi-line flow collections, compact notation
//! (`key: - item`, `- key: value`), mapping-looking continuation lines of
//! multi-line plain scalars, explicit block-scalar indent indicators, and
//! tabs anywhere in frontmatter.

use serde_json::{Map, Value};

/// Frontmatter YAML parse failure; the message is wrapped by the caller into
/// the `skill file … ignored: invalid YAML frontmatter: …` warning, so it is
/// operator-facing, not model-facing.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct YamlError(pub String);

fn error(message: impl Into<String>) -> YamlError {
    YamlError(message.into())
}

/// Maximum nesting depth of flow collections.
const MAX_FLOW_DEPTH: usize = 16;

/// One physical line: indentation width and the content after it.
struct Line<'a> {
    indent: usize,
    content: &'a str,
    /// Raw line including indentation, kept for block-scalar stripping.
    raw: &'a str,
}

/// Parse a complete YAML document into a [`Value`] (the frontmatter subset).
pub fn parse_yaml(yaml: &str) -> Result<Value, YamlError> {
    let mut lines = Vec::new();
    for raw in yaml.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if raw.contains('\t') {
            return Err(error("tab characters are not supported in frontmatter"));
        }
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        lines.push(Line {
            indent,
            content: &raw[indent..],
            raw,
        });
    }
    // `split('\n')` leaves a phantom empty element after a trailing newline;
    // it is not a real document line.
    if yaml.ends_with('\n') {
        lines.pop();
    }
    let mut parser = Parser { lines, pos: 0 };
    let value = parser.parse_document()?;
    if parser.skip_blank(parser.pos) != parser.lines.len() {
        return Err(error("unexpected content after the document"));
    }
    Ok(value)
}

struct Parser<'a> {
    lines: Vec<Line<'a>>,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn parse_document(&mut self) -> Result<Value, YamlError> {
        let pos = self.skip_blank(0);
        if pos == self.lines.len() {
            return Ok(Value::Null);
        }
        self.pos = pos;
        if self.lines[pos].indent != 0 {
            return Err(error("the document must start at indentation 0"));
        }
        self.parse_block()
    }

    /// Skip blank and comment-only lines starting at `pos`.
    fn skip_blank(&self, mut pos: usize) -> usize {
        while pos < self.lines.len() {
            let content = self.lines[pos].content;
            if content.is_empty() || content.starts_with('#') {
                pos += 1;
            } else {
                break;
            }
        }
        pos
    }

    /// The `(indent, content)` pair of one line, copied out of the borrow.
    fn line(&self, pos: usize) -> (usize, &'a str) {
        let line = &self.lines[pos];
        (line.indent, line.content)
    }

    /// Parse one block node whose entries sit at `self.lines[self.pos]`.
    fn parse_block(&mut self) -> Result<Value, YamlError> {
        let (_, content) = self.line(self.pos);
        if is_sequence_entry(content) {
            self.parse_sequence()
        } else {
            self.parse_mapping()
        }
    }

    fn parse_mapping(&mut self) -> Result<Value, YamlError> {
        let (indent, _) = self.line(self.pos);
        let mut map = Map::new();
        loop {
            let pos = self.skip_blank(self.pos);
            if pos == self.lines.len() {
                break;
            }
            let (line_indent, content) = self.line(pos);
            if line_indent < indent {
                break;
            }
            if line_indent > indent {
                return Err(error(format!(
                    "unexpected indentation in mapping: {content}"
                )));
            }
            if is_sequence_entry(content) {
                return Err(error("sequence entries cannot start a mapping entry"));
            }
            let (key, rest) = split_mapping_entry(content)?;
            let key = parse_key(key)?;
            if map.contains_key(&key) {
                return Err(error(format!("duplicate mapping key \"{key}\"")));
            }
            self.pos = pos + 1;
            let value = self.parse_value(rest, indent)?;
            map.insert(key, value);
        }
        Ok(Value::Object(map))
    }

    fn parse_sequence(&mut self) -> Result<Value, YamlError> {
        let (indent, _) = self.line(self.pos);
        let mut items = Vec::new();
        loop {
            let pos = self.skip_blank(self.pos);
            if pos == self.lines.len() {
                break;
            }
            let (line_indent, content) = self.line(pos);
            if line_indent != indent || !is_sequence_entry(content) {
                break;
            }
            self.pos = pos + 1;
            let rest = content[1..].trim_start();
            items.push(self.parse_value(rest, indent)?);
        }
        Ok(Value::Array(items))
    }

    /// Parse the value after a mapping colon or a sequence dash; `rest` is
    /// the inline remainder, `parent_indent` the owning entry's indent.
    fn parse_value(&mut self, rest: &str, parent_indent: usize) -> Result<Value, YamlError> {
        let rest = strip_comment(rest).trim_end();
        if rest.is_empty() {
            return self.parse_nested(parent_indent);
        }
        if let Some((literal, chomping)) = block_scalar_header(rest)? {
            return self.parse_block_scalar(parent_indent, literal, chomping);
        }
        let plain = !matches!(rest.chars().next(), Some('\'' | '"' | '[' | '{'));
        let mut value = parse_inline_scalar(rest)?;
        // Multi-line plain scalars fold deeper-indented continuation lines
        // into the value with single spaces.
        if plain && let Value::String(text) = &mut value {
            loop {
                let pos = self.skip_blank(self.pos);
                if pos == self.lines.len() {
                    break;
                }
                let (indent, content) = self.line(pos);
                if indent <= parent_indent
                    || is_sequence_entry(content)
                    || split_mapping_entry(content).is_ok()
                {
                    break;
                }
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(strip_comment(content).trim());
                self.pos = pos + 1;
            }
        }
        Ok(value)
    }

    /// A mapping value that starts on the following lines (`key:` alone).
    fn parse_nested(&mut self, parent_indent: usize) -> Result<Value, YamlError> {
        let pos = self.skip_blank(self.pos);
        if pos == self.lines.len() || self.lines[pos].indent <= parent_indent {
            return Ok(Value::Null);
        }
        self.pos = pos;
        self.parse_block()
    }

    /// Literal or folded block scalar: content lines are more indented than
    /// the owning key; the block indent is set by the first non-blank line.
    fn parse_block_scalar(
        &mut self,
        parent_indent: usize,
        literal: bool,
        chomping: Chomping,
    ) -> Result<Value, YamlError> {
        let start = self.pos;
        let mut block_indent = None;
        let mut end = start;
        while end < self.lines.len() {
            let line = &self.lines[end];
            if line.content.is_empty() {
                end += 1;
                continue;
            }
            let indent = *block_indent.get_or_insert(line.indent);
            if indent <= parent_indent {
                return Err(error(
                    "block scalar content must be indented deeper than its key",
                ));
            }
            if line.indent < indent {
                break;
            }
            end += 1;
        }
        let Some(block_indent) = block_indent else {
            self.pos = end;
            return Ok(Value::String(String::new()));
        };
        self.pos = end;
        let mut text = String::new();
        let mut previous_text_line = false;
        for line in &self.lines[start..end] {
            if line.content.is_empty() {
                // Blank lines are line breaks in both styles; folding turns a
                // break after a text line into a newline only via the empty
                // line itself.
                text.push('\n');
                previous_text_line = false;
                continue;
            }
            let content = line.raw.get(block_indent..).ok_or_else(|| {
                error("block scalar content line is shorter than its indentation")
            })?;
            if previous_text_line && !literal {
                text.push(' ');
            }
            text.push_str(content);
            if literal {
                text.push('\n');
            }
            previous_text_line = true;
        }
        if !literal {
            text.push('\n');
        }
        Ok(Value::String(apply_chomping(text, chomping)))
    }
}

/// Chomping indicator of a block scalar.
#[derive(Debug, Clone, Copy)]
enum Chomping {
    /// Default: one trailing newline.
    Clip,
    /// `-`: no trailing newlines.
    Strip,
    /// `+`: keep every trailing newline.
    Keep,
}

fn apply_chomping(mut text: String, chomping: Chomping) -> String {
    match chomping {
        Chomping::Clip => {
            text.truncate(text.trim_end_matches('\n').len());
            text.push('\n');
            text
        }
        Chomping::Strip => {
            text.truncate(text.trim_end_matches('\n').len());
            text
        }
        Chomping::Keep => text,
    }
}

fn is_sequence_entry(content: &str) -> bool {
    content == "-" || content.starts_with("- ")
}

/// Validate the block-scalar header (`|`, `>`, with `-`/`+` chomping) and
/// return `(literal, chomping)`; `None` when `rest` is not a header.
fn block_scalar_header(rest: &str) -> Result<Option<(bool, Chomping)>, YamlError> {
    let Some(indicator) = rest.chars().next() else {
        return Ok(None);
    };
    if indicator != '|' && indicator != '>' {
        return Ok(None);
    }
    let chomping = match &rest[1..] {
        "" => Chomping::Clip,
        "-" => Chomping::Strip,
        "+" => Chomping::Keep,
        _ => {
            return Err(error(format!("unsupported block scalar header \"{rest}\"")));
        }
    };
    Ok(Some((indicator == '|', chomping)))
}

/// Split `key: value` / `key:` at the first colon outside quotes; returns the
/// raw key and the remainder after the colon.
fn split_mapping_entry(content: &str) -> Result<(&str, &str), YamlError> {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    for (index, ch) in content.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if double => escaped = true,
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            ':' if !single && !double => {
                let after = &content[index + 1..];
                if after.is_empty() || after.starts_with(' ') {
                    return Ok((content[..index].trim_end(), after.trim_start()));
                }
            }
            _ => {}
        }
    }
    Err(error(format!(
        "expected a mapping entry (`key: value`): {content}"
    )))
}

fn parse_key(raw: &str) -> Result<String, YamlError> {
    if raw.starts_with('\'') {
        let (value, rest) = parse_single_quoted(raw)?;
        return require_consumed(value, rest);
    }
    if raw.starts_with('"') {
        let (value, rest) = parse_double_quoted(raw)?;
        return require_consumed(value, rest);
    }
    if raw.is_empty() {
        return Err(error("mapping key must not be empty"));
    }
    Ok(raw.to_string())
}

fn require_consumed(value: String, rest: &str) -> Result<String, YamlError> {
    let rest = strip_comment(rest).trim();
    if rest.is_empty() {
        Ok(value)
    } else {
        Err(error(format!("unexpected trailing content: {rest}")))
    }
}

/// Parse an inline value: quoted scalar, flow collection, or typed plain
/// scalar.
fn parse_inline_scalar(rest: &str) -> Result<Value, YamlError> {
    match rest.chars().next() {
        Some('\'') => {
            let (value, tail) = parse_single_quoted(rest)?;
            require_consumed(value, tail).map(Value::String)
        }
        Some('"') => {
            let (value, tail) = parse_double_quoted(rest)?;
            require_consumed(value, tail).map(Value::String)
        }
        Some('[' | '{') => {
            let mut flow = FlowParser { rest };
            let value = flow.parse_value(0)?;
            flow.finish()?;
            Ok(value)
        }
        Some('&' | '*' | '!' | '%') => Err(error(format!(
            "unsupported YAML construct in frontmatter: {rest}"
        ))),
        _ => {
            if find_plain_colon_space(rest).is_some() {
                return Err(error(format!(
                    "plain scalars must not contain `: ` (quote the value): {rest}"
                )));
            }
            Ok(type_plain_scalar(rest))
        }
    }
}

/// The position of `: ` inside a plain scalar, which YAML forbids.
fn find_plain_colon_space(rest: &str) -> Option<usize> {
    rest.find(": ")
}

/// Type a plain scalar per the YAML 1.2 core schema.
fn type_plain_scalar(rest: &str) -> Value {
    match rest {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        "null" | "~" | "" => return Value::Null,
        _ => {}
    }
    let unsigned = rest.strip_prefix(['-', '+']).unwrap_or(rest);
    if !unsigned.is_empty()
        && unsigned.bytes().all(|b| b.is_ascii_digit())
        && let Ok(number) = rest.parse::<i64>()
    {
        return Value::Number(number.into());
    }
    if is_float_literal(rest)
        && let Ok(number) = rest.parse::<f64>()
        && let Some(number) = serde_json::Number::from_f64(number)
    {
        return Value::Number(number);
    }
    Value::String(rest.to_string())
}

fn is_float_literal(rest: &str) -> bool {
    let body = rest.strip_prefix(['-', '+']).unwrap_or(rest);
    let (mantissa, exponent) = match body.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent),
        None => (body, ""),
    };
    let has_exponent = !exponent.is_empty();
    let exponent_digits = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
    if has_exponent
        && (exponent_digits.is_empty() || !exponent_digits.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let has_dot = mantissa.bytes().filter(|b| *b == b'.').count() == 1;
    let mantissa_valid = mantissa.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && mantissa.bytes().filter(|b| *b == b'.').count() <= 1
        && mantissa.bytes().any(|b| b.is_ascii_digit());
    mantissa_valid && (has_dot || has_exponent)
}

/// Remove a trailing ` #comment` outside quotes; `#` inside the text stays.
fn strip_comment(text: &str) -> &str {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    let mut previous = ' ';
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            previous = ch;
            continue;
        }
        match ch {
            '\\' if double => escaped = true,
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '#' if !single && !double && previous == ' ' => return text[..index].trim_end(),
            _ => {}
        }
        previous = ch;
    }
    text
}

/// Parse a single-quoted scalar; `''` is the escaped quote. Returns the value
/// and the unconsumed remainder.
fn parse_single_quoted(text: &str) -> Result<(String, &str), YamlError> {
    let mut chars = text.char_indices();
    // Consume the opening quote.
    chars.next();
    let mut value = String::new();
    while let Some((index, ch)) = chars.next() {
        if ch == '\'' {
            match chars.clone().next() {
                Some((_, '\'')) => {
                    chars.next();
                    value.push('\'');
                }
                _ => return Ok((value, &text[index + 1..])),
            }
        } else {
            value.push(ch);
        }
    }
    Err(error("unterminated single-quoted scalar"))
}

/// Parse a double-quoted scalar with the JSON-style escape set.
fn parse_double_quoted(text: &str) -> Result<(String, &str), YamlError> {
    let mut chars = text.char_indices();
    // Consume the opening quote.
    chars.next();
    let mut value = String::new();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => return Ok((value, &text[index + 1..])),
            '\\' => {
                let Some((_, escape)) = chars.next() else {
                    return Err(error("unterminated escape sequence"));
                };
                match escape {
                    '"' => value.push('"'),
                    '\\' => value.push('\\'),
                    '/' => value.push('/'),
                    'n' => value.push('\n'),
                    't' => value.push('\t'),
                    'r' => value.push('\r'),
                    'b' => value.push('\u{8}'),
                    'f' => value.push('\u{c}'),
                    '0' => value.push('\0'),
                    'u' => {
                        let mut code = 0u32;
                        for _ in 0..4 {
                            let Some((_, digit)) = chars.next() else {
                                return Err(error("unterminated \\u escape"));
                            };
                            code = code * 16
                                + digit
                                    .to_digit(16)
                                    .ok_or_else(|| error("invalid hex digit in \\u escape"))?;
                        }
                        let ch =
                            char::from_u32(code).ok_or_else(|| error("invalid unicode escape"))?;
                        value.push(ch);
                    }
                    other => {
                        return Err(error(format!("unsupported escape sequence \\{other}")));
                    }
                }
            }
            other => value.push(other),
        }
    }
    Err(error("unterminated double-quoted scalar"))
}

/// Single-line flow-collection parser (`[…]`, `{…}`, nestable); `rest`
/// advances as characters are consumed.
struct FlowParser<'a> {
    rest: &'a str,
}

impl<'a> FlowParser<'a> {
    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.rest = &self.rest[ch.len_utf8()..];
        Some(ch)
    }

    fn skip_spaces(&mut self) {
        while self.peek() == Some(' ') {
            self.bump();
        }
    }

    fn expect(&mut self, expected: char) -> Result<(), YamlError> {
        self.skip_spaces();
        match self.bump() {
            Some(ch) if ch == expected => Ok(()),
            _ => Err(error(format!("expected `{expected}` in flow collection"))),
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, YamlError> {
        if depth >= MAX_FLOW_DEPTH {
            return Err(error("flow collection nesting is too deep"));
        }
        self.skip_spaces();
        match self.peek() {
            Some('[') => {
                self.bump();
                let mut items = Vec::new();
                loop {
                    self.skip_spaces();
                    if self.peek() == Some(']') {
                        self.bump();
                        return Ok(Value::Array(items));
                    }
                    if !items.is_empty() {
                        self.expect(',')?;
                    }
                    items.push(self.parse_value(depth + 1)?);
                }
            }
            Some('{') => {
                self.bump();
                let mut map = Map::new();
                loop {
                    self.skip_spaces();
                    if self.peek() == Some('}') {
                        self.bump();
                        return Ok(Value::Object(map));
                    }
                    if !map.is_empty() {
                        self.expect(',')?;
                    }
                    let key = self.parse_flow_scalar(&[':'])?;
                    if key.is_empty() {
                        return Err(error("flow mapping key must not be empty"));
                    }
                    self.expect(':')?;
                    let value = self.parse_value(depth + 1)?;
                    map.insert(key, value);
                }
            }
            Some('\'') => {
                let (value, rest) = parse_single_quoted(self.rest)?;
                self.rest = rest;
                Ok(Value::String(value))
            }
            Some('"') => {
                let (value, rest) = parse_double_quoted(self.rest)?;
                self.rest = rest;
                Ok(Value::String(value))
            }
            Some(_) => {
                let scalar = self.parse_flow_scalar(&[',', ']', '}'])?;
                if scalar.is_empty() {
                    return Err(error("empty value in flow collection"));
                }
                Ok(type_plain_scalar(&scalar))
            }
            None => Err(error("unclosed flow collection")),
        }
    }

    /// Read a plain scalar up to one of the terminator characters.
    fn parse_flow_scalar(&mut self, terminators: &[char]) -> Result<String, YamlError> {
        let mut value = String::new();
        while let Some(ch) = self.peek() {
            if terminators.contains(&ch) {
                break;
            }
            if ch == '#' {
                return Err(error("comments inside flow collections are unsupported"));
            }
            self.bump();
            value.push(ch);
        }
        Ok(value.trim().to_string())
    }

    fn finish(&mut self) -> Result<(), YamlError> {
        self.skip_spaces();
        match self.peek() {
            None | Some('#') => Ok(()),
            Some(ch) => Err(error(format!(
                "unexpected character after flow value: {ch}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(yaml: &str) -> Value {
        parse_yaml(yaml).expect("frontmatter should parse")
    }

    #[test]
    fn parses_flat_scalars() {
        assert_eq!(
            parse("name: demo\ndescription: A demo skill\nlicense: MIT\n"),
            json!({"name": "demo", "description": "A demo skill", "license": "MIT"})
        );
    }

    #[test]
    fn types_core_scalars() {
        assert_eq!(
            parse("a: true\nb: false\nc: null\nd: ~\ne: 42\nf: -7\ng: 1.5\nh: '1'\ni: yes\nj: 0\n",),
            json!({
                "a": true, "b": false, "c": null, "d": null, "e": 42, "f": -7,
                "g": 1.5, "h": "1", "i": "yes", "j": 0,
            })
        );
    }

    #[test]
    fn parses_nested_maps_and_sequences() {
        assert_eq!(
            parse(
                "metadata:\n  skills-hub:\n    canonical-scope: codex-personal\n    source-copies: '1'\n  tags:\n    - ui\n    - ux\n",
            ),
            json!({
                "metadata": {
                    "skills-hub": {
                        "canonical-scope": "codex-personal",
                        "source-copies": "1",
                    },
                    "tags": ["ui", "ux"],
                }
            })
        );
    }

    #[test]
    fn parses_quoted_scalars() {
        assert_eq!(
            parse("a: \"double \\\"quoted\\\"\"\nb: 'single ''quoted'''\n"),
            json!({"a": "double \"quoted\"", "b": "single 'quoted'"})
        );
    }

    #[test]
    fn parses_literal_and_folded_block_scalars() {
        assert_eq!(
            parse("description: |\n  Includes a ---- marker.\n"),
            json!({"description": "Includes a ---- marker.\n"})
        );
        assert_eq!(
            parse("description: |-\n  no trailing newline\n"),
            json!({"description": "no trailing newline"})
        );
        assert_eq!(
            parse("description: >\n  folded line\n  second line\n"),
            json!({"description": "folded line second line\n"})
        );
        assert_eq!(
            parse("description: >-\n  folded\n\n  paragraph\n"),
            json!({"description": "folded\nparagraph"})
        );
        assert_eq!(
            parse("description: |+\n  kept\n\n"),
            json!({"description": "kept\n\n"})
        );
    }

    #[test]
    fn parses_flow_collections() {
        assert_eq!(
            parse("tags: [ui, 'ux']\nmeta: {level: 2, name: \"x\"}\n"),
            json!({"tags": ["ui", "ux"], "meta": {"level": 2, "name": "x"}})
        );
    }

    #[test]
    fn rejects_an_unclosed_flow_collection() {
        assert!(parse_yaml("description: [unclosed\n").is_err());
    }

    #[test]
    fn folds_multiline_plain_scalars() {
        assert_eq!(
            parse("description: first line\n  second line\nname: demo\n"),
            json!({"description": "first line second line", "name": "demo"})
        );
    }

    #[test]
    fn strips_comments() {
        assert_eq!(
            parse("# leading\nname: demo # trailing\ndescription: hash #2 inside\n"),
            json!({"name": "demo", "description": "hash"})
        );
    }

    #[test]
    fn rejects_colon_space_inside_plain_scalars() {
        assert!(parse_yaml("description: looks: bad\n").is_err());
    }

    #[test]
    fn rejects_duplicate_keys_and_tabs() {
        assert!(parse_yaml("name: a\nname: b\n").is_err());
        assert!(parse_yaml("name:\ta\n").is_err());
    }
}
