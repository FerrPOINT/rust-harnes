//! Port of `packages/test-support/session-snapshot/src/normalize.ts` (the
//! session-log and stdout normalizers) plus `decodeSeqRanges` of
//! `packages/core/session/src/seq-ranges.ts`.
//!
//! Not ported (unused by the phase-2 corpus, which is v4-only and has no
//! tool results): `tokenizeSessionFixtureCwd` (fixture authoring) and the
//! `prepareSessionSnapshotFixtureForComparison` catalog migration of
//! `@deepseek-ai/dsh-llm-replay` (an identity transform for current-format
//! logs; documented in the crate README).

use serde_json::{Map, Value};

use crate::error::{ParityError, parse_jsonl};
use crate::identity::redact_session_snapshot_ids;

const SESSION_ID: &str = "{{sessionId}}";
const MESSAGE_ID: &str = "{{messageId}}";
const USED_TOKENS: &str = "{{usedTokens}}";
const CWD: &str = "{{cwd}}";
const SYSTEM: &str = "{{system}}";
const TOOLS: &str = "{{tools}}";
const EVENT_TIME: &str = "{{eventTime}}";
const EVENT_OMITTED_BYTES: &str = "{{eventOmittedBytes}}";
const SOURCE_SESSION_FORMAT: &str = "{{sourceSessionFormatVersion}}";

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Inputs the normalizers need to recognize a run's volatile values.
#[derive(Debug, Clone, Default)]
pub struct NormalizeContext {
    /// The session id(s) the run issued — replaced with `{{sessionId}}` in
    /// legacy identity mode.
    pub session_ids: Vec<String>,
    /// The generated cwd the run used — replaced with `{{cwd}}`.
    pub cwd: String,
    /// Other filesystem spellings of the same cwd.
    pub cwd_aliases: Vec<String>,
}

/// How cwd-rooted path separators are represented after the cwd is tokenized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CwdPathMode {
    /// Use `/` for shared goldens.
    #[default]
    Canonical,
    /// Preserve captured separators for a platform-specific golden.
    Native,
}

/// Optional controls shared by stdout and session-log normalization.
#[derive(Debug, Clone, Copy, Default)]
pub struct NormalizeOptions {
    /// Separator output mode.
    pub cwd_path_mode: CwdPathMode,
    /// Legacy mode rewrites already-redacted typed ids and arbitrary
    /// UUID-like prose; preserve mode keeps them for the typed redaction.
    pub identity_mode: IdentityMode,
}

/// Identity scrubbing mode of [`normalize_stdout`] and [`normalize_session_log`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdentityMode {
    /// Replace session ids and any stray UUID with `{{sessionId}}`.
    #[default]
    Legacy,
    /// Keep ids for [`redact_session_snapshot_ids`].
    Preserve,
}

/// The compiled patterns of the scrubbers (built once per normalization).
struct Patterns {
    cwd_rooted_path: regex::Regex,
    path_tag: regex::Regex,
    additional_instructions_path: regex::Regex,
    embedded_event_time: regex::Regex,
    event_read_omitted_bytes: regex::Regex,
    event_read_target_region: regex::Regex,
    uuid: regex::Regex,
    local_spill_path: regex::Regex,
    snapshot_spill_path: regex::Regex,
}

impl Patterns {
    fn new() -> Result<Self, ParityError> {
        let build = |name: &'static str, source: &str| {
            regex::Regex::new(source).map_err(|source| ParityError::Pattern { name, source })
        };
        Ok(Self {
            // The JS lookaheads of the source patterns are captured as an
            // explicit trailing group instead (the regex crate has no
            // lookaround); replacements re-append the captured terminator.
            cwd_rooted_path: build("cwd-rooted-path", r#"\{\{cwd\}\}(?:[\\/][^\s<>"'`]+)+"#)?,
            path_tag: build("path-tag", r"(<path>)([^<]*)(</path>)")?,
            additional_instructions_path: build(
                "additional-instructions-path",
                r"(Additional instructions from: )([^\r\n]+)",
            )?,
            embedded_event_time: build("embedded-event-time", r#"(?m)^(  "time": )\d+(,\r?$)"#)?,
            event_read_omitted_bytes: build(
                "event-read-omitted-bytes",
                r"(\r?\n\r?\n\(Omitted )\d+( bytes\.)",
            )?,
            event_read_target_region: build(
                "event-read-target-region",
                r"(?m)^Session [^\r\n]+ — [^\r\n]+\r?\nTarget event seq \d+:\r?\n```json\r?\n\{\r?\n[\s\S]*?(\r?\n```(?:\r?\n|$)|\r?\n\r?\n\(Omitted )",
            )?,
            uuid: build(
                "uuid",
                r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
            )?,
            local_spill_path: build(
                "local-spill-path",
                r#"\{\{cwd\}\}[\\/]+\.spill[\\/]+session-[0-9a-f]{12}[\\/]+[0-9a-f]{12}-([A-Za-z0-9._~-]+?)(\. Use read with offset/limit|[\s)"]|\\+"|$)"#,
            )?,
            snapshot_spill_path: build(
                "snapshot-spill-path",
                r#"(?:[A-Za-z]:)?[\\/]+(?:tmp|t)[\\/]+(?:dsh-acp-snap-[0-9a-f]{9}|dsh-acp-snapshot-spill)[\\/]+session-[0-9a-f]{12}[\\/]+[0-9a-f]{12}-([A-Za-z0-9._~-]+?)(\. Use read with offset/limit|[\s)"]|\\+"|$)"#,
            )?,
        })
    }
}

/// Expand a JSON storage-form source sequence array (`decodeSeqRanges`).
pub fn decode_seq_ranges(value: &Value) -> Result<Vec<u64>, ParityError> {
    decode_seq_ranges_bounded(value, MAX_SAFE_INTEGER)
}

/// `decodeSeqRanges` with an explicit entry bound.
fn decode_seq_ranges_bounded(value: &Value, max_entries: u64) -> Result<Vec<u64>, ParityError> {
    let Value::Array(entries) = value else {
        return Err(ParityError::SeqRanges(
            "sourceEventSeqs must be an array".to_string(),
        ));
    };
    let assert_seq = |value: &Value| -> Result<u64, ParityError> {
        match value.as_u64() {
            Some(seq) if seq <= MAX_SAFE_INTEGER => Ok(seq),
            _ => Err(ParityError::SeqRanges(
                "sourceEventSeqs must contain non-negative safe integers".to_string(),
            )),
        }
    };
    let mut decoded: Vec<u64> = Vec::new();
    let mut has_range = false;
    for entry in entries {
        if entry.is_number() {
            let seq = assert_seq(entry)?;
            if decoded.len() as u64 >= max_entries {
                return Err(ParityError::SeqRanges(
                    "sourceEventSeqs exceeds its event sequence".to_string(),
                ));
            }
            decoded.push(seq);
            continue;
        }
        let pair = entry.as_array().filter(|pair| pair.len() == 2);
        let Some(pair) = pair else {
            return Err(ParityError::SeqRanges(
                "sourceEventSeqs range entries must be [start, end] pairs".to_string(),
            ));
        };
        let start = assert_seq(&pair[0])?;
        let end = assert_seq(&pair[1])?;
        if end < start {
            return Err(ParityError::SeqRanges(
                "sourceEventSeqs ranges require start <= end".to_string(),
            ));
        }
        let length = end - start + 1;
        if length > max_entries - decoded.len() as u64 {
            return Err(ParityError::SeqRanges(
                "sourceEventSeqs range exceeds its event sequence".to_string(),
            ));
        }
        decoded.extend(start..=end);
        has_range = true;
    }
    if has_range && !decoded.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(ParityError::SeqRanges(
            "sourceEventSeqs ranges must be strictly increasing".to_string(),
        ));
    }
    Ok(decoded)
}

/// Every known spelling of the generated cwd, most specific first.
fn cwd_spellings(ctx: &NormalizeContext) -> Vec<String> {
    let mut spellings: Vec<String> = Vec::new();
    for spelling in std::iter::once(&ctx.cwd).chain(&ctx.cwd_aliases) {
        if !spelling.is_empty() && !spellings.contains(spelling) {
            spellings.push(spelling.clone());
        }
    }
    let mac_aliases: Vec<String> = spellings
        .iter()
        .filter(|spelling| spelling.starts_with('/') && !spelling.starts_with("/private/"))
        .map(|spelling| format!("/private{spelling}"))
        .collect();
    for alias in mac_aliases {
        if !spellings.contains(&alias) {
            spellings.push(alias);
        }
    }
    spellings.sort_by_key(String::len);
    spellings.reverse();
    spellings
}

/// `[\s<>'"`()\[\]{},;:!?=]`.
fn is_path_text_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '<' | '>'
                | '\''
                | '"'
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | '='
        )
}

/// `(?:^|[^a-z0-9+.-])file:///?$` against the text before a match.
fn has_file_uri_prefix(before: &str) -> bool {
    let lower = before.to_ascii_lowercase();
    for suffix in ["file:///", "file://"] {
        if let Some(head) = lower.strip_suffix(suffix) {
            return head
                .chars()
                .next_back()
                .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-')));
        }
    }
    false
}

/// Whether an embedded cwd match starts and ends at a path/text boundary.
fn is_cwd_match(value: &str, start: usize, length: usize) -> bool {
    let before = value[..start].chars().next_back();
    let after = value[start + length..].chars().next();
    let after_punctuation = value[start + length..].chars().nth(1);
    let starts_at_boundary =
        before.is_none_or(is_path_text_boundary) || has_file_uri_prefix(&value[..start]);
    let ends_at_boundary = after.is_none_or(|ch| {
        ch == '/'
            || ch == '\\'
            || is_path_text_boundary(ch)
            || (ch == '.' && after_punctuation.is_none_or(is_path_text_boundary))
    });
    starts_at_boundary && ends_at_boundary
}

/// Replace one cwd spelling without matching a longer path segment that
/// merely shares its prefix.
fn replace_cwd_spelling(value: &str, spelling: &str, replacement: &str) -> String {
    let mut cursor = 0;
    let mut out = String::new();
    while cursor < value.len() {
        let Some(offset) = value[cursor..].find(spelling) else {
            return out + &value[cursor..];
        };
        let found = cursor + offset;
        let end = found + spelling.len();
        if is_cwd_match(value, found, spelling.len()) {
            out.push_str(&value[cursor..found]);
            out.push_str(replacement);
        } else {
            out.push_str(&value[cursor..end]);
        }
        cursor = end;
    }
    out
}

/// Replace every known cwd spelling with one stable token.
fn replace_cwd(value: &str, ctx: &NormalizeContext, replacement: &str) -> String {
    let mut out = value.to_string();
    for spelling in cwd_spellings(ctx) {
        out = replace_cwd_spelling(&out, &spelling, replacement);
    }
    out
}

/// Convert separators only inside generated path-bearing text markers.
fn canonicalize_embedded_paths(value: &str, patterns: &Patterns) -> String {
    let value = patterns
        .path_tag
        .replace_all(value, |captures: &regex::Captures| {
            format!(
                "{}{}{}",
                &captures[1],
                captures[2].replace('\\', "/"),
                &captures[3]
            )
        });
    patterns
        .additional_instructions_path
        .replace_all(&value, |captures: &regex::Captures| {
            format!("{}{}", &captures[1], captures[2].replace('\\', "/"))
        })
        .into_owned()
}

/// Scrub the pretty-printed event-read target region of a tool result.
fn scrub_event_read_regions(value: &str, patterns: &Patterns) -> String {
    if !patterns.event_read_target_region.is_match(value) {
        return value.to_string();
    }
    let value =
        patterns
            .event_read_target_region
            .replace_all(value, |captures: &regex::Captures| {
                let whole = &captures[0];
                let terminator = &captures[1];
                let region = &whole[..whole.len() - terminator.len()];
                let region = patterns
                    .embedded_event_time
                    .replace_all(region, format!("$1{EVENT_TIME}$2"));
                format!("{region}{terminator}")
            });
    patterns
        .event_read_omitted_bytes
        .replace_all(&value, format!("$1{EVENT_OMITTED_BYTES}$2"))
        .into_owned()
}

/// Replace cwd, session ids, and any stray UUID with stable tokens in a string.
fn scrub_string(
    value: &str,
    ctx: &NormalizeContext,
    cwd_path_mode: CwdPathMode,
    identity_mode: IdentityMode,
    patterns: &Patterns,
) -> String {
    let mut out = replace_cwd(value, ctx, CWD);
    // macOS symlinks /tmp and /var under /private: collapse a residual
    // prefixed token after every spelling was covered longest-first.
    out = out.replace(&format!("/private{CWD}"), CWD);
    if cwd_path_mode == CwdPathMode::Canonical {
        // Restrict separator conversion to paths rooted at the cwd token. A
        // global backslash rewrite would corrupt regexes, commands, and
        // model-authored text.
        out = patterns
            .cwd_rooted_path
            .replace_all(&out, |captures: &regex::Captures| {
                captures[0].replace('\\', "/")
            })
            .into_owned();
        out = canonicalize_embedded_paths(&out, patterns);
    }
    out = patterns
        .local_spill_path
        .replace_all(&out, |captures: &regex::Captures| {
            format!("{{{{spillLocator:{}}}}}{}", &captures[1], &captures[2])
        })
        .into_owned();
    out = patterns
        .snapshot_spill_path
        .replace_all(&out, |captures: &regex::Captures| {
            format!("{{{{spillLocator:{}}}}}{}", &captures[1], &captures[2])
        })
        .into_owned();
    out = scrub_event_read_regions(&out, patterns);
    if identity_mode == IdentityMode::Legacy {
        for id in &ctx.session_ids {
            out = out.replace(id.as_str(), SESSION_ID);
        }
        out = patterns.uuid.replace_all(&out, SESSION_ID).into_owned();
    }
    out
}

/// Recursively scrub a parsed JSON value (strings replaced; structure kept).
fn scrub_value(
    value: &Value,
    ctx: &NormalizeContext,
    cwd_path_mode: CwdPathMode,
    identity_mode: IdentityMode,
    key: Option<&str>,
    patterns: &Patterns,
) -> Value {
    if let Some(text) = value.as_str() {
        if identity_mode == IdentityMode::Legacy && key == Some("messageId") {
            return Value::String(MESSAGE_ID.to_string());
        }
        let scrubbed = scrub_string(text, ctx, cwd_path_mode, identity_mode, patterns);
        return Value::String(
            if cwd_path_mode == CwdPathMode::Canonical && key == Some("path") {
                scrubbed.replace('\\', "/")
            } else {
                scrubbed
            },
        );
    }
    if let Some(array) = value.as_array() {
        return Value::Array(
            array
                .iter()
                .map(|item| scrub_value(item, ctx, cwd_path_mode, identity_mode, None, patterns))
                .collect(),
        );
    }
    if let Some(object) = value.as_object() {
        let mut out = Map::new();
        for (k, v) in object {
            out.insert(
                k.clone(),
                scrub_value(v, ctx, cwd_path_mode, identity_mode, Some(k), patterns),
            );
        }
        if object.get("sessionUpdate").and_then(Value::as_str) == Some("usage_update")
            && object.get("used").is_some_and(Value::is_number)
        {
            out.insert("used".to_string(), Value::String(USED_TOKENS.to_string()));
        }
        return Value::Object(out);
    }
    value.clone()
}

/// Normalize a raw stdout transcript (newline-delimited JSON-RPC frames) into
/// a stable NDJSON output: the JSON-RPC `id` is rewritten to a per-transcript
/// sequence (1, 2, 3, …) and all volatile strings are scrubbed.
pub fn normalize_stdout(
    raw_stdout: &str,
    ctx: &NormalizeContext,
    options: NormalizeOptions,
) -> Result<String, ParityError> {
    let patterns = Patterns::new()?;
    let lines = parse_jsonl(raw_stdout, "<stdout>")?;
    let mut id_seq: Vec<String> = Vec::new();
    let frames: Vec<Value> = lines
        .into_iter()
        .map(|line| {
            let mut frame = line;
            if let Some(object) = frame.as_object_mut()
                && let Some(id) = object.get_mut("id")
                && !id.is_null()
            {
                let key = serde_json::to_string(id).unwrap_or_default();
                let position = match id_seq.iter().position(|known| *known == key) {
                    Some(position) => position + 1,
                    None => {
                        id_seq.push(key);
                        id_seq.len()
                    }
                };
                *id = Value::from(position as u64);
            }
            scrub_value(
                &frame,
                ctx,
                options.cwd_path_mode,
                options.identity_mode,
                None,
                &patterns,
            )
        })
        .collect();
    Ok(join_jsonl(frames))
}

/// Whether a record is a historical packed stream row.
fn is_packed_fixture_row(record: &Value) -> bool {
    matches!(
        record.get("type").and_then(Value::as_str),
        Some("text-chunks" | "reasoning-chunks" | "tool-call-chunks")
    )
}

/// Zero a numeric field of an object when present.
fn zero_field(object: &mut Map<String, Value>, key: &str) {
    if object.contains_key(key) {
        object.insert(key.to_string(), Value::from(0));
    }
}

/// Zero a numeric field of an object when it holds a number.
fn zero_number_field(object: &mut Map<String, Value>, key: &str) {
    if object.get(key).is_some_and(Value::is_number) {
        object.insert(key.to_string(), Value::from(0));
    }
}

/// Normalize service-owned feedback clocks without touching user payloads.
fn normalize_feedback_clocks(record: &mut Value) {
    if record.get("type").and_then(Value::as_str) != Some("feedback/message-put") {
        return;
    }
    if let Some(item) = record
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .and_then(|data| data.get_mut("item"))
        .and_then(Value::as_object_mut)
    {
        zero_field(item, "createdAt");
        zero_field(item, "updatedAt");
    }
}

/// Normalize only Timeline-owned task clocks and their card receipts.
fn normalize_timeline_clocks(record: &mut Value) {
    let zero = |value: &mut Value, keys: &[&str]| {
        if let Some(fields) = value.as_object_mut() {
            for key in keys {
                zero_number_field(fields, key);
            }
        }
    };
    let record_type = record
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(data) = record.get_mut("data").and_then(Value::as_object_mut) else {
        return;
    };
    match record_type.as_deref() {
        Some("plugin:timeline/tree") => {
            if let Some(tree) = data.get_mut("tree") {
                zero(tree, &["createdAt", "lastTaskUpdate"]);
                if let Some(tasks) = tree.get_mut("tasks").and_then(Value::as_array_mut) {
                    for task in tasks {
                        zero(task, &["createdAt", "updatedAt"]);
                    }
                }
            }
            if let Some(receipt) = data.get_mut("receipt") {
                zero(receipt, &["at", "previousAt"]);
            }
        }
        Some("tool/result") => {
            if let Some(timeline) = data
                .get_mut("meta")
                .and_then(Value::as_object_mut)
                .and_then(|meta| meta.get_mut("timeline"))
            {
                zero(timeline, &["at", "previousAt"]);
            }
        }
        _ => {}
    }
}

/// Normalize a session JSONL log: volatile clocks are zeroed, packed rows and
/// embedded assistant streams are normalized, `sourceEventSeqs` ranges are
/// expanded, and all volatile strings are scrubbed.
pub fn normalize_session_log(
    raw_log: &str,
    ctx: &NormalizeContext,
    options: NormalizeOptions,
) -> Result<String, ParityError> {
    let patterns = Patterns::new()?;
    let parsed = parse_jsonl(raw_log, "<session-log>")?;
    // Legacy job-id tokens (`{{id:N}}`), claiming numbers not already reserved
    // by the fixture.
    let mut job_tokens: Vec<(String, String)> = Vec::new();
    if options.identity_mode == IdentityMode::Legacy {
        let reserved: Vec<String> = regex::Regex::new(r"\{\{id:[1-9]\d*\}\}")
            .map_err(|source| ParityError::Pattern {
                name: "reserved-id-token",
                source,
            })?
            .find_iter(raw_log)
            .map(|found| found.as_str().to_string())
            .collect();
        let mut next_job_token = 1u64;
        let short_job_id =
            regex::Regex::new(r"(?i)-[0-9a-f]{16}$").map_err(|source| ParityError::Pattern {
                name: "short-job-id",
                source,
            })?;
        for record in &parsed {
            let record_type = record.get("type").and_then(Value::as_str);
            if record_type != Some("job/registered") && record_type != Some("job/settled") {
                continue;
            }
            let id = record
                .get("data")
                .and_then(Value::as_object)
                .and_then(|data| data.get("jobId"))
                .and_then(Value::as_str);
            let Some(id) = id else { continue };
            if (!patterns.uuid.is_match(id) && !short_job_id.is_match(id))
                || job_tokens.iter().any(|(known, _)| known == id)
            {
                continue;
            }
            let mut token = format!("{{{{id:{next_job_token}}}}}");
            next_job_token += 1;
            while reserved.contains(&token) {
                token = format!("{{{{id:{next_job_token}}}}}");
                next_job_token += 1;
            }
            job_tokens.push((id.to_string(), token));
        }
    }
    let replace_jobs = |value: &Value| -> Value {
        fn replace(value: &Value, tokens: &[(String, String)]) -> Value {
            if let Some(text) = value.as_str() {
                let mut out = text.to_string();
                for (id, token) in tokens {
                    out = out.replace(id.as_str(), token);
                }
                return Value::String(out);
            }
            if let Some(array) = value.as_array() {
                return Value::Array(array.iter().map(|item| replace(item, tokens)).collect());
            }
            if let Some(object) = value.as_object() {
                return Value::Object(
                    object
                        .iter()
                        .map(|(k, v)| (k.clone(), replace(v, tokens)))
                        .collect(),
                );
            }
            value.clone()
        }
        replace(value, &job_tokens)
    };
    let mut records = Vec::with_capacity(parsed.len());
    for raw in parsed {
        let mut record = if job_tokens.is_empty() {
            raw
        } else {
            replace_jobs(&raw)
        };
        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        if record_type.as_deref() == Some("session") {
            if let Some(object) = record.as_object_mut() {
                zero_field(object, "createdAt");
            }
        } else if is_packed_fixture_row(&record) {
            if let Some(object) = record.as_object_mut() {
                zero_field(object, "time0");
            }
            if let Some(dt) = record
                .get_mut("data")
                .and_then(Value::as_object_mut)
                .and_then(|data| data.get_mut("dt"))
                .and_then(Value::as_array_mut)
            {
                for gap in dt.iter_mut() {
                    *gap = Value::from(0);
                }
            }
        } else if let Some(object) = record.as_object_mut()
            && object.contains_key("time")
        {
            object.insert("time".to_string(), Value::from(0));
        }
        if matches!(
            record_type.as_deref(),
            Some("assistant/message" | "assistant/attempt")
        ) && let Some(stream) = record
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .and_then(|data| data.get_mut("stream"))
            .and_then(Value::as_array_mut)
        {
            for member in stream.iter_mut() {
                if let Some(timed) = member.as_object_mut() {
                    zero_number_field(timed, "time");
                    zero_number_field(timed, "time0");
                    if let Some(dt) = timed.get_mut("dt").and_then(Value::as_array_mut) {
                        for gap in dt.iter_mut() {
                            *gap = Value::from(0);
                        }
                    }
                }
            }
        }
        if record_type.as_deref() == Some("hook/result")
            && let Some(data) = record.get_mut("data").and_then(Value::as_object_mut)
        {
            zero_field(data, "durationMs");
        }
        normalize_feedback_clocks(&mut record);
        normalize_timeline_clocks(&mut record);
        if matches!(
            record_type.as_deref(),
            Some("job/registered" | "job/settled")
        ) && let Some(data) = record.get_mut("data").and_then(Value::as_object_mut)
        {
            zero_field(data, "startedAt");
            zero_field(data, "finishedAt");
        }
        if record_type.as_deref() == Some("goal/change")
            && let Some(data) = record.get_mut("data").and_then(Value::as_object_mut)
        {
            zero_field(data, "createdAt");
            zero_field(data, "updatedAt");
        }
        if record_type.as_deref() == Some("subagent/catalog")
            && let Some(data) = record.get_mut("data").and_then(Value::as_object_mut)
        {
            zero_field(data, "childCreatedAt");
        }
        if let Some(object) = record.as_object_mut()
            && object.contains_key("sourceEventSeqs")
        {
            let decoded = decode_seq_ranges(&object["sourceEventSeqs"])?;
            object.insert(
                "sourceEventSeqs".to_string(),
                Value::Array(decoded.into_iter().map(Value::from).collect()),
            );
        }
        records.push(scrub_value(
            &record,
            ctx,
            options.cwd_path_mode,
            options.identity_mode,
            None,
            &patterns,
        ));
    }
    Ok(join_jsonl(records))
}

/// Omit the persistence-only envelope fields of one body record.
fn omit_fixture_envelope(record: &mut Value) {
    if let Some(object) = record.as_object_mut() {
        for key in ["seq", "time", "seq0", "time0"] {
            object.remove(key);
        }
    }
}

/// Canonicalize projected body records: one record per event, independent of
/// persistence flush boundaries. The header line stays byte-identical.
pub fn project_session_snapshot(raw_log: &str) -> Result<String, ParityError> {
    let mut lines = raw_log.split('\n').filter(|line| !line.trim().is_empty());
    let header = lines.next().unwrap_or_default().to_string();
    let mut out = header;
    for (index, line) in lines.enumerate() {
        let mut record: Value =
            serde_json::from_str(line).map_err(|source| ParityError::Jsonl {
                path: "<project>".to_string(),
                line: index + 2,
                source,
            })?;
        omit_fixture_envelope(&mut record);
        out.push('\n');
        out.push_str(&serde_json::to_string(&record).unwrap_or_default());
    }
    out.push('\n');
    Ok(out)
}

/// Tokenize system text while retaining whitespace separators and source
/// attribution. Returns whether any block changed.
fn scrub_system_prompt(data: &mut Map<String, Value>) -> bool {
    let Some(blocks) = data
        .get_mut("message")
        .and_then(Value::as_object_mut)
        .and_then(|message| message.get_mut("content"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut changed = false;
    for block in blocks.iter_mut() {
        let Some(text) = block
            .as_object_mut()
            .and_then(|block| block.get_mut("text"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
        else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(start) = text.find(trimmed) else {
            continue;
        };
        let replacement = format!(
            "{}{SYSTEM}{}",
            &text[..start],
            &text[start + trimmed.len()..]
        );
        if let Some(object) = block.as_object_mut() {
            object.insert("text".to_string(), Value::String(replacement));
        }
        changed = true;
    }
    changed
}

/// Which independent model-request payloads a scrubber replaces.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelRequestScrub {
    /// Tokenize the prompt text of every `system/message` event.
    pub system: bool,
    /// Tokenize the `tools` field of every `request/header` event.
    pub tools: bool,
}

/// Transform the selected model-request payloads (`scrubModelRequestContent`).
/// Lines without content to scrub pass through byte-for-byte.
pub fn scrub_model_request_content(
    raw_log: &str,
    options: ModelRequestScrub,
) -> Result<String, ParityError> {
    let lines: Vec<&str> = raw_log.split('\n').collect();
    let records: Vec<Option<Value>> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if line.trim().is_empty() {
                Ok(None)
            } else {
                serde_json::from_str(line)
                    .map(Some)
                    .map_err(|source| ParityError::Jsonl {
                        path: "<scrub>".to_string(),
                        line: index + 1,
                        source,
                    })
            }
        })
        .collect::<Result<_, _>>()?;
    let retain_tool_names = records
        .iter()
        .flatten()
        .any(|record| record.get("type").and_then(Value::as_str) == Some("developer/message"));
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for (line, record) in lines.iter().zip(records) {
        let Some(record) = record else {
            out.push((*line).to_string());
            continue;
        };
        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut replaced: Option<Value> = None;
        if options.system && record_type.as_deref() == Some("system/message") {
            let mut candidate = record.clone();
            if let Some(data) = candidate.get_mut("data").and_then(Value::as_object_mut)
                && scrub_system_prompt(data)
            {
                replaced = Some(candidate);
            }
        }
        if options.tools && record_type.as_deref() == Some("request/header") {
            let mut candidate = record.clone();
            if let Some(header) = candidate
                .get_mut("data")
                .and_then(Value::as_object_mut)
                .and_then(|data| data.get_mut("header"))
                .and_then(Value::as_object_mut)
                && header.contains_key("tools")
            {
                let tools = if retain_tool_names {
                    match header.get("tools").and_then(Value::as_array) {
                        Some(tools) => Value::Array(
                            tools
                                .iter()
                                .map(|tool| {
                                    tool.as_str()
                                        .map(str::to_string)
                                        .or_else(|| {
                                            tool.get("name")
                                                .and_then(Value::as_str)
                                                .map(str::to_string)
                                        })
                                        .map(Value::String)
                                        .unwrap_or(Value::Null)
                                })
                                .collect(),
                        ),
                        None => Value::String(TOOLS.to_string()),
                    }
                } else {
                    Value::String(TOOLS.to_string())
                };
                header.insert("tools".to_string(), tools);
                replaced = Some(candidate);
            }
        }
        match replaced {
            Some(value) => out.push(serde_json::to_string(&value).unwrap_or_default()),
            None => out.push((*line).to_string()),
        }
    }
    Ok(out.join("\n"))
}

/// Replace all bulky model-request content with stable tokens
/// (`scrubModelRequestBulk`).
pub fn scrub_model_request_bulk(raw_log: &str) -> Result<String, ParityError> {
    scrub_model_request_content(
        raw_log,
        ModelRequestScrub {
            system: true,
            tools: true,
        },
    )
}

/// Project a persisted session log while tokenizing prompt text and schema
/// bulk (`scrubSessionSnapshot`).
pub fn scrub_session_snapshot(raw_log: &str) -> Result<String, ParityError> {
    let scrubbed = scrub_model_request_bulk(raw_log)?;
    let mut out: Vec<String> = Vec::new();
    let mut record_index = 0usize;
    for (index, line) in scrubbed.split('\n').enumerate() {
        if line.trim().is_empty() {
            out.push(line.to_string());
            continue;
        }
        if record_index == 0 {
            record_index += 1;
            let record: Value =
                serde_json::from_str(line).map_err(|source| ParityError::Jsonl {
                    path: "<scrub-snapshot>".to_string(),
                    line: 1,
                    source,
                })?;
            if record.get("type").and_then(Value::as_str) != Some("session") {
                return Err(ParityError::MissingSessionHeader);
            }
            out.push(line.to_string());
            continue;
        }
        let mut record: Value =
            serde_json::from_str(line).map_err(|source| ParityError::Jsonl {
                path: "<scrub-snapshot>".to_string(),
                line: index + 1,
                source,
            })?;
        omit_fixture_envelope(&mut record);
        if let Some(object) = record.as_object_mut()
            && object.contains_key("sourceEventSeqs")
        {
            let decoded = decode_seq_ranges(&object["sourceEventSeqs"])?;
            object.insert(
                "sourceEventSeqs".to_string(),
                Value::Array(decoded.into_iter().map(Value::from).collect()),
            );
        }
        normalize_feedback_clocks(&mut record);
        normalize_timeline_clocks(&mut record);
        out.push(serde_json::to_string(&record).unwrap_or_default());
    }
    Ok(out.join("\n"))
}

/// Normalize and project persisted session JSONL for a committed fixture
/// (`normalizeSessionSnapshot`).
pub fn normalize_session_snapshot(
    raw_log: &str,
    ctx: &NormalizeContext,
    options: NormalizeOptions,
) -> Result<String, ParityError> {
    project_session_snapshot(&scrub_session_snapshot(&normalize_session_log(
        raw_log, ctx, options,
    )?)?)
}

/// The session header record of a log.
fn session_header(raw_log: &str) -> Result<Value, ParityError> {
    let first = raw_log
        .split(['\r', '\n'])
        .find(|line| !line.trim().is_empty())
        .ok_or(ParityError::MissingSessionHeader)?;
    let header: Value = serde_json::from_str(first).map_err(|source| ParityError::Jsonl {
        path: "<header>".to_string(),
        line: 1,
        source,
    })?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return Err(ParityError::MissingSessionHeader);
    }
    Ok(header)
}

/// Whether a fixture declares a released Session format.
fn has_session_format_version(raw_log: &str) -> Result<bool, ParityError> {
    Ok(session_header(raw_log)?
        .as_object()
        .is_some_and(|header| header.contains_key("version")))
}

/// The declared header generation of a log (`sessionHeaderVersion`).
pub fn session_header_version(raw_log: &str) -> Result<u64, ParityError> {
    session_header(raw_log)?
        .get("version")
        .and_then(Value::as_u64)
        .ok_or(ParityError::MissingSessionHeader)
}

/// Omit the artifact header generation after official migration for
/// comparison; tokenize delivery markers of the original input generation
/// (`normalizeSessionFormatMetadata`).
pub fn normalize_session_format_metadata(
    raw_log: &str,
    source_version: Option<u64>,
) -> Result<String, ParityError> {
    let mut out: Vec<String> = Vec::new();
    for (index, line) in raw_log.split('\n').enumerate() {
        if line.trim().is_empty() {
            out.push(line.to_string());
            continue;
        }
        let mut record: Value =
            serde_json::from_str(line).map_err(|source| ParityError::Jsonl {
                path: "<format-metadata>".to_string(),
                line: index + 1,
                source,
            })?;
        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        if record_type.as_deref() == Some("session")
            && record
                .as_object()
                .is_some_and(|r| r.contains_key("version"))
        {
            record.as_object_mut().map(|r| r.remove("version"));
            out.push(serde_json::to_string(&record).unwrap_or_default());
        } else if source_version.is_some()
            && record_type.as_deref() == Some("session-log-deepseek/delivery-accepted")
        {
            let matches_source = record
                .get("data")
                .and_then(Value::as_object)
                .and_then(|data| data.get("sessionFormatVersion"))
                .and_then(Value::as_u64)
                == source_version;
            if !matches_source {
                out.push(line.to_string());
                continue;
            }
            if let Some(data) = record.get_mut("data").and_then(Value::as_object_mut) {
                data.insert(
                    "sessionFormatVersion".to_string(),
                    Value::String(SOURCE_SESSION_FORMAT.to_string()),
                );
            }
            out.push(serde_json::to_string(&record).unwrap_or_default());
        } else {
            out.push(line.to_string());
        }
    }
    Ok(out.join("\n"))
}

/// Normalize one scenario's primary and child logs with shared typed identity
/// redaction (`normalizeSessionSnapshots`). Comparison-only output.
pub fn normalize_session_snapshots(
    raw_logs: &[String],
    ctx: &NormalizeContext,
    cwd_path_mode: CwdPathMode,
    native_writer_output: bool,
) -> Result<Vec<String>, ParityError> {
    let mut comparable_logs = Vec::with_capacity(raw_logs.len());
    for log in raw_logs {
        if !has_session_format_version(log)? {
            comparable_logs.push(normalize_session_format_metadata(log, None)?);
            continue;
        }
        // prepareSessionSnapshotFixtureForComparison: the catalog migration of
        // pre-v4 logs. The phase-2 corpus is v4-only at comparison time (the
        // multi-turn oracle is the retained writer output), so the transform
        // is the identity here.
        let source_version = native_writer_output
            .then(|| session_header_version(log))
            .transpose()?;
        comparable_logs.push(normalize_session_format_metadata(log, source_version)?);
    }
    let redacted = redact_session_snapshot_ids(&comparable_logs)?;
    redacted
        .iter()
        .map(|log| {
            let normalized = normalize_session_log(
                log,
                &NormalizeContext {
                    session_ids: Vec::new(),
                    cwd: ctx.cwd.clone(),
                    cwd_aliases: ctx.cwd_aliases.clone(),
                },
                NormalizeOptions {
                    cwd_path_mode,
                    identity_mode: IdentityMode::Preserve,
                },
            )?;
            project_session_snapshot(&scrub_session_snapshot(&normalized)?)
        })
        .collect()
}

/// Join records as compact JSONL with a trailing newline.
fn join_jsonl(records: Vec<Value>) -> String {
    let mut out = String::new();
    for record in records {
        out.push_str(&serde_json::to_string(&record).unwrap_or_default());
        out.push('\n');
    }
    out
}
