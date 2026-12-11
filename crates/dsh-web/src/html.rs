//! Minimal HTML → text conversion and the lexical nesting-depth guard.
//!
//! [`exceeds_conversion_depth`] is a faithful port of the TS
//! `exceedsConversionDepth` robustness invariant: HTML nested beyond
//! [`MAX_CONVERSION_DEPTH`] skips conversion so conversion work stays linear.
//!
//! [`html_to_text`] is a deliberately minimal converter, not a turndown port:
//! it drops non-content elements (`script`/`style`/`noscript`/`template`/
//! `iframe`/`object`/`embed` and hidden elements), keeps block structure,
//! headings (`#`-style), list items (`- `), fenced `pre` blocks, markdown
//! links, and decodes the common entities. It does NOT reproduce turndown's
//! GFM tables, emphasis markers, or reference-style links — see the crate
//! README for the divergence ledger.

/// Nesting-depth ceiling above which HTML skips conversion and passes through
/// a fixed omission marker (`MAX_CONVERSION_DEPTH`).
pub const MAX_CONVERSION_DEPTH: usize = 512;

/// Elements that never take a closing tag (`VOID_ELEMENTS`).
const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Elements whose contents HTML parses as text until their matching end tag
/// (`RAW_TEXT_ELEMENTS`).
const RAW_TEXT_ELEMENTS: &[&str] = &["script", "style", "noscript"];

/// Non-content elements removed wholesale, including their children (the
/// non-raw-text half of turndown's `removeNonVisibleContent` rule).
const REMOVED_ELEMENTS: &[&str] = &["template", "iframe", "object", "embed"];

/// Block-level elements rendered as newline boundaries.
const BLOCK_ELEMENTS: &[&str] = &[
    "p",
    "div",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "aside",
    "nav",
    "ul",
    "ol",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "tr",
    "blockquote",
    "figure",
    "figcaption",
    "form",
    "dl",
    "dt",
    "dd",
    "fieldset",
    "address",
    "caption",
];

/// Find the next byte equal to `byte` at or after `from`.
fn find_byte(bytes: &[u8], byte: u8, from: usize) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|b| *b == byte)
        .map(|i| i + from)
}

/// Find the next occurrence of `needle` at or after `from` (exact bytes).
fn find_sub(bytes: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || bytes.len() < needle.len() {
        return None;
    }
    let last = bytes.len() - needle.len();
    let mut index = from;
    while index <= last {
        if bytes.get(index..index + needle.len()) == Some(needle) {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Find the next occurrence of `needle` at or after `from`, comparing ASCII
/// case-insensitively (tag names are ASCII; non-ASCII bytes never match).
fn find_sub_ascii_ci(bytes: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || bytes.len() < needle.len() {
        return None;
    }
    let last = bytes.len() - needle.len();
    let mut index = from;
    while index <= last {
        let candidate = bytes.get(index..index + needle.len())?;
        if candidate.eq_ignore_ascii_case(needle) {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Whether a character can occur after a raw-text end-tag name
/// (`isTagBoundary`).
fn is_tag_boundary(byte: Option<&u8>) -> bool {
    match byte {
        None => true,
        Some(ch) => *ch == b'>' || *ch == b'/' || ch.is_ascii_whitespace(),
    }
}

/// Find the matching raw-text end tag without interpreting markup-like body
/// text (`findRawTextEnd`).
fn find_raw_text_end(html: &str, name: &str, from: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let prefix = format!("</{name}");
    let needle = prefix.as_bytes();
    let mut candidate = find_sub_ascii_ci(bytes, needle, from);
    while let Some(pos) = candidate {
        if is_tag_boundary(bytes.get(pos + needle.len())) {
            return Some(pos);
        }
        candidate = find_sub_ascii_ci(bytes, needle, pos + needle.len());
    }
    None
}

/// Conservatively reject HTML whose lexical element stack crosses the
/// conversion depth ceiling (`exceedsConversionDepth`). The single pass
/// ignores closing tags inside comments, skips raw-text bodies, respects
/// quoted `>` characters, and only accepts a closing tag for the current
/// element; malformed input therefore over-counts rather than hiding nesting.
pub fn exceeds_conversion_depth(html: &str) -> bool {
    let bytes = html.as_bytes();
    let mut open_elements: Vec<String> = Vec::new();
    let mut offset = 0usize;
    let mut in_comment = false;

    while offset < bytes.len() {
        let start = find_byte(bytes, b'<', offset);
        if in_comment
            && let Some(end) = find_sub(bytes, b"-->", offset)
            && start.is_none_or(|s| end < s)
        {
            in_comment = false;
            offset = end + 3;
            continue;
        }
        let Some(start) = start else { break };
        if !in_comment && bytes[start..].starts_with(b"<!--") {
            in_comment = true;
            offset = start + 4;
            continue;
        }

        let mut cursor = start + 1;
        let closing = bytes.get(cursor) == Some(&b'/');
        if closing {
            cursor += 1;
        }
        let name_start = cursor;
        while let Some(ch) = bytes.get(cursor) {
            if ch.is_ascii_alphanumeric() || *ch == b'-' {
                cursor += 1;
            } else {
                break;
            }
        }
        if cursor == name_start || !bytes[name_start].is_ascii_alphabetic() {
            offset = start + 1;
            continue;
        }

        let name = html[name_start..cursor].to_ascii_lowercase();
        let mut quote: Option<u8> = None;
        let mut terminated = false;
        while let Some(ch) = bytes.get(cursor) {
            let ch = *ch;
            cursor += 1;
            match quote {
                Some(q) if ch == q => quote = None,
                Some(_) => {}
                None if ch == b'"' || ch == b'\'' => quote = Some(ch),
                None if ch == b'>' => {
                    terminated = true;
                    break;
                }
                None => {}
            }
        }
        if !terminated {
            break;
        }

        if closing {
            if !in_comment && open_elements.last().is_some_and(|top| *top == name) {
                open_elements.pop();
            }
        } else {
            // Self-closing: the last non-whitespace character before `>`.
            let mut last = cursor.saturating_sub(2);
            while last > name_start && bytes[last].is_ascii_whitespace() {
                last -= 1;
            }
            if !VOID_ELEMENTS.contains(&name.as_str()) && bytes[last] != b'/' {
                open_elements.push(name.clone());
                if open_elements.len() > MAX_CONVERSION_DEPTH {
                    return true;
                }
                if !in_comment && RAW_TEXT_ELEMENTS.contains(&name.as_str()) {
                    match find_raw_text_end(html, &name, cursor) {
                        Some(end) => {
                            offset = end;
                            continue;
                        }
                        None => break,
                    }
                }
            }
        }
        offset = cursor;
    }
    false
}

/// The element name of a tag slice (`<name ...>` or `</name ...>`), lower-cased.
fn tag_name(tag: &str) -> String {
    let bytes = tag.as_bytes();
    let mut cursor = 1;
    if bytes.get(cursor) == Some(&b'/') {
        cursor += 1;
    }
    let start = cursor;
    while let Some(ch) = bytes.get(cursor) {
        if ch.is_ascii_alphanumeric() || *ch == b'-' {
            cursor += 1;
        } else {
            break;
        }
    }
    tag[start..cursor].to_ascii_lowercase()
}

/// Whether the tag slice closes itself (`<br/>`).
fn is_self_closing(tag: &str) -> bool {
    tag.trim_end_matches('>').trim_end().ends_with('/')
}

/// The value of one attribute in a tag slice (`href`, case-insensitive name;
/// double-, single-quoted, or bare values), or `None`.
fn tag_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_whitespace() {
            let rest_start = index + 1;
            let rest = &tag[rest_start..];
            let rest_bytes = &bytes[rest_start..];
            let mut name_len = 0;
            while let Some(ch) = rest_bytes.get(name_len) {
                if ch.is_ascii_alphanumeric() || *ch == b'-' {
                    name_len += 1;
                } else {
                    break;
                }
            }
            if name_len > 0 && rest[..name_len].eq_ignore_ascii_case(name) {
                let mut cursor = rest_start + name_len;
                while bytes.get(cursor).is_some_and(|ch| ch.is_ascii_whitespace()) {
                    cursor += 1;
                }
                if bytes.get(cursor) != Some(&b'=') {
                    // Bare attribute: present without a value.
                    return Some("");
                }
                cursor += 1;
                while bytes.get(cursor).is_some_and(|ch| ch.is_ascii_whitespace()) {
                    cursor += 1;
                }
                return match bytes.get(cursor) {
                    Some(b'"') => tag[cursor + 1..]
                        .find('"')
                        .map(|end| &tag[cursor + 1..cursor + 1 + end]),
                    Some(b'\'') => tag[cursor + 1..]
                        .find('\'')
                        .map(|end| &tag[cursor + 1..cursor + 1 + end]),
                    Some(_) => {
                        let start = cursor;
                        let mut end = cursor;
                        while let Some(ch) = bytes.get(end) {
                            if ch.is_ascii_whitespace() || *ch == b'>' {
                                break;
                            }
                            end += 1;
                        }
                        Some(&tag[start..end])
                    }
                    None => Some(""),
                };
            }
            index = rest_start;
        } else {
            index += 1;
        }
    }
    None
}

/// Whether a tag declares its element non-visible (the attribute half of
/// turndown's `removeNonVisibleContent` rule: `hidden`, `aria-hidden="true"`,
/// inline `display: none` / `visibility: hidden|collapse`).
fn is_hidden(tag: &str) -> bool {
    if tag_attr(tag, "hidden").is_some() {
        return true;
    }
    if let Some(value) = tag_attr(tag, "aria-hidden")
        && value.eq_ignore_ascii_case("true")
    {
        return true;
    }
    if let Some(style) = tag_attr(tag, "style") {
        let compact: String = style
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect::<String>()
            .to_lowercase();
        let compact = compact.replace("!important", "");
        for declaration in compact.split(';') {
            let Some((property, value)) = declaration.split_once(':') else {
                continue;
            };
            if (property == "display" && value == "none")
                || (property == "visibility" && (value == "hidden" || value == "collapse"))
            {
                return true;
            }
        }
    }
    false
}

/// Decode the common named and numeric entities. Unknown entities pass
/// through verbatim, so conversion never loses source text.
pub fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(end) = rest.find(';') else {
            break;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" | "#39" => Some("'".to_string()),
            "nbsp" => Some("\u{a0}".to_string()),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|ch| ch.to_string())
            }
            _ if entity.starts_with('#') => entity[1..]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(|ch| ch.to_string()),
            _ => None,
        };
        match decoded {
            Some(text) => {
                out.push_str(&text);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Sentinels delimiting verbatim `pre` regions inside the assembled output.
const PRE_OPEN: char = '\u{e000}';
const PRE_CLOSE: char = '\u{e001}';

/// Convert HTML to a minimal model-facing text (see the module docs for the
/// exact subset and the documented divergences from turndown).
pub fn html_to_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut line_has_content = false;
    let mut in_pre = false;
    // Stack of removal elements currently open (skip counting).
    let mut skipping: Vec<String> = Vec::new();
    // Stack of open `<a>` hrefs (None: a link without href).
    let mut links: Vec<Option<String>> = Vec::new();
    let mut offset = 0usize;

    while offset < bytes.len() {
        let Some(start) = find_byte(bytes, b'<', offset) else {
            push_text(
                &mut out,
                &decode_entities(&html[offset..]),
                in_pre,
                &mut line_has_content,
            );
            break;
        };
        if start > offset && skipping.is_empty() {
            push_text(
                &mut out,
                &decode_entities(&html[offset..start]),
                in_pre,
                &mut line_has_content,
            );
        }

        // Comments and declarations carry no content.
        if bytes[start..].starts_with(b"<!--") {
            offset = find_sub(bytes, b"-->", start + 4).map_or(bytes.len(), |end| end + 3);
            continue;
        }
        if bytes.get(start + 1) == Some(&b'!') || bytes.get(start + 1) == Some(&b'?') {
            offset = find_byte(bytes, b'>', start).map_or(bytes.len(), |end| end + 1);
            continue;
        }

        let end = match find_byte(bytes, b'>', start) {
            Some(end) => end,
            None => break,
        };
        let tag = &html[start..=end];
        let name = tag_name(tag);
        let closing = bytes.get(start + 1) == Some(&b'/');
        offset = end + 1;

        if name.is_empty() {
            continue;
        }

        // Skip mode: count nested removals until the stack empties.
        if !skipping.is_empty() {
            if RAW_TEXT_ELEMENTS.contains(&name.as_str()) && !closing {
                if let Some(raw_end) = find_raw_text_end(html, &name, offset) {
                    offset = skip_past_close_tag(html, raw_end);
                } else {
                    offset = bytes.len();
                }
                continue;
            }
            if closing {
                if skipping.last().is_some_and(|top| *top == name) {
                    skipping.pop();
                }
            } else if !is_self_closing(tag)
                && !VOID_ELEMENTS.contains(&name.as_str())
                && skipping.last().is_some_and(|top| *top == name)
            {
                skipping.push(name);
            }
            continue;
        }

        // Raw-text bodies are never interpreted as markup; their content is
        // dropped (script/style/noscript are non-content).
        if RAW_TEXT_ELEMENTS.contains(&name.as_str()) && !closing {
            if let Some(raw_end) = find_raw_text_end(html, &name, offset) {
                offset = skip_past_close_tag(html, raw_end);
            } else {
                offset = bytes.len();
            }
            continue;
        }

        if closing {
            match name.as_str() {
                "a" => {
                    if let Some(href) = links.pop().flatten() {
                        out.push_str("](");
                        out.push_str(&href);
                        out.push(')');
                    }
                }
                "pre" => {
                    in_pre = false;
                    out.push(PRE_CLOSE);
                    out.push_str("\n```\n");
                    line_has_content = false;
                }
                "li" | "p" => {
                    out.push('\n');
                    line_has_content = false;
                }
                name if BLOCK_ELEMENTS.contains(&name) || is_heading(name) => {
                    out.push('\n');
                    line_has_content = false;
                }
                _ => {}
            }
            continue;
        }

        // Non-content and hidden elements are removed wholesale.
        if REMOVED_ELEMENTS.contains(&name.as_str()) || is_hidden(tag) {
            if !is_self_closing(tag) && !VOID_ELEMENTS.contains(&name.as_str()) {
                skipping.push(name);
            }
            continue;
        }

        match name.as_str() {
            "br" => {
                out.push('\n');
                line_has_content = false;
            }
            "hr" => {
                out.push_str("\n---\n");
                line_has_content = false;
            }
            "pre" => {
                in_pre = true;
                out.push('\n');
                out.push_str("```\n");
                out.push(PRE_OPEN);
                line_has_content = false;
            }
            "li" => {
                out.push_str("\n- ");
                line_has_content = false;
            }
            "a" => {
                let href = tag_attr(tag, "href").map(str::to_string);
                if href.is_some() {
                    out.push('[');
                }
                links.push(href);
            }
            "img" => {
                if let Some(alt) = tag_attr(tag, "alt")
                    && !alt.is_empty()
                {
                    push_text(
                        &mut out,
                        &decode_entities(alt),
                        in_pre,
                        &mut line_has_content,
                    );
                }
            }
            "td" | "th" => {
                if line_has_content {
                    out.push_str(" | ");
                }
            }
            name if is_heading(name) => {
                let level = name.as_bytes()[1] - b'0';
                out.push('\n');
                for _ in 0..level {
                    out.push('#');
                }
                out.push(' ');
                line_has_content = false;
            }
            name if BLOCK_ELEMENTS.contains(&name) => {
                out.push('\n');
                line_has_content = false;
            }
            _ => {}
        }
    }

    normalize(&out)
}

/// Whether the element name is `h1`…`h6`.
fn is_heading(name: &str) -> bool {
    name.len() == 2
        && name.as_bytes()[0] == b'h'
        && name.as_bytes()[1].is_ascii_digit()
        && (b'1'..=b'6').contains(&name.as_bytes()[1])
}

/// Advance past the close tag that starts at `close_start` (`</name ...>`).
fn skip_past_close_tag(html: &str, close_start: usize) -> usize {
    find_byte(html.as_bytes(), b'>', close_start).map_or(html.len(), |end| end + 1)
}

/// Append decoded text; inside `pre` it stays verbatim, outside only the
/// line-content bookkeeping is updated (whitespace collapses in
/// [`normalize`]).
fn push_text(out: &mut String, text: &str, in_pre: bool, line_has_content: &mut bool) {
    if text.is_empty() {
        return;
    }
    out.push_str(text);
    if !in_pre {
        // The current line holds content when non-whitespace text follows the
        // last newline (or, without a newline, when it already did and the
        // appended text adds some).
        *line_has_content = match text.rfind('\n') {
            Some(index) => text[index + 1..].chars().any(|ch| !ch.is_whitespace()),
            None => *line_has_content || text.chars().any(|ch| !ch.is_whitespace()),
        };
    }
}

/// Collapse whitespace runs outside `pre` regions: a run containing two or
/// more newlines becomes one blank line, a run with one newline stays one
/// newline, any other run becomes a single space. `pre` regions pass through
/// verbatim.
fn normalize(assembled: &str) -> String {
    let mut out = String::with_capacity(assembled.len());
    let mut in_pre = false;
    let mut run = String::new();
    let flush = |out: &mut String, run: &mut String| {
        if run.is_empty() {
            return;
        }
        let newlines = run.chars().filter(|ch| *ch == '\n').count();
        if newlines >= 2 {
            out.push_str("\n\n");
        } else if newlines == 1 {
            out.push('\n');
        } else {
            out.push(' ');
        }
        run.clear();
    };
    for ch in assembled.chars() {
        match ch {
            PRE_OPEN => {
                flush(&mut out, &mut run);
                in_pre = true;
            }
            PRE_CLOSE => {
                flush(&mut out, &mut run);
                in_pre = false;
            }
            _ if in_pre => out.push(ch),
            _ if ch.is_whitespace() => run.push(ch),
            _ => {
                flush(&mut out, &mut run);
                out.push(ch);
            }
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_guard_counts_nesting_like_ts() {
        let shallow = "<div>".repeat(512) + &"</div>".repeat(512);
        assert!(!exceeds_conversion_depth(&shallow));
        let deep = "<div>".repeat(513);
        assert!(exceeds_conversion_depth(&deep));
    }

    #[test]
    fn depth_guard_ignores_raw_text_and_comment_closings() {
        let nested_in_script = format!("<script>{}</script>", "<div>".repeat(1000));
        assert!(!exceeds_conversion_depth(&nested_in_script));
        // Openings inside comments count; closings inside comments do not pop
        // (the TS single-pass rule).
        let opens_in_comment = format!("<!-- {} -->", "<div>".repeat(513));
        assert!(exceeds_conversion_depth(&opens_in_comment));
        let comment_closing = "<div><!-- </div> -->".to_string() + &"<div>".repeat(512);
        assert!(exceeds_conversion_depth(&comment_closing));
    }

    #[test]
    fn entities_decode_common_forms() {
        assert_eq!(
            decode_entities("a &amp; b &lt;c&gt; &#65; &#x42; &nbsp;end"),
            "a & b <c> A B \u{a0}end"
        );
        assert_eq!(
            decode_entities("keep &unknown; as-is"),
            "keep &unknown; as-is"
        );
    }

    #[test]
    fn converter_keeps_structure_and_drops_non_content() {
        let html = "<html><head><style>.x{color:red}</style><script>evil()</script></head>\
                    <body><h1>Title</h1><p>Hello <a href=\"https://example.test\">link</a>!</p>\
                    <ul><li>one</li><li>two</li></ul>\
                    <template><b>hidden</b></template>\
                    <p hidden>secret</p>\
                    <pre>line1\nline2</pre></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("# Title"), "heading kept: {text}");
        assert!(
            text.contains("Hello [link](https://example.test)!"),
            "link: {text}"
        );
        assert!(text.contains("- one"), "list item: {text}");
        assert!(!text.contains("evil"), "script dropped: {text}");
        assert!(!text.contains("hidden"), "template dropped: {text}");
        assert!(!text.contains("secret"), "hidden paragraph dropped: {text}");
        assert!(
            text.contains("```\nline1\nline2\n```"),
            "pre fenced: {text}"
        );
    }
}
