//! Token-budgeted retention of one bash result text with a recoverable spill
//! address.
//!
//! Port of the text arm of `packages/spill/spill-policy`
//! (`retainContent`/`bound` for a single text block) over the fixed-density
//! token estimate of `packages/llm/token-meter/src/estimate.ts`
//! (`ceil(chars / 4) + 4` per block, chars counted as UTF-16 code units like
//! the JS `string.length`). A result over the budget keeps its priced head
//! and tail around a `[...]` gap and appends the spill notice; the complete
//! text is persisted first, so the inline copy stays recoverable.

use crate::spill::SpillRef;

/// The gap marker between the retained head and tail (the TS `GAP` text).
pub const GAP: &str = "\n\n[...]\n\n";

/// The fixed text density of the TS estimate (`CHARS_PER_TOKEN`).
const CHARS_PER_TOKEN: usize = 4;
/// The per-block structural overhead of the TS estimate (`BLOCK_OVERHEAD`).
const BLOCK_OVERHEAD: usize = 4;

/// The TS `estimateContent` price of one text block: UTF-16 code units over
/// the fixed density, plus the structural overhead.
pub fn price_text(text: &str) -> usize {
    price_units(text.encode_utf16().count())
}

fn price_units(units: usize) -> usize {
    units.div_ceil(CHARS_PER_TOKEN) + BLOCK_OVERHEAD
}

/// The spill notice appended to a retained preview (the TS
/// `formatSpillNotice`, text-only arm: no image count).
pub fn format_spill_notice(omitted_bytes: usize, spill_ref: &SpillRef) -> String {
    format!(
        "(Omitted {omitted_bytes} bytes. Full formatted result stored at: {}. {})",
        spill_ref.locator, spill_ref.retrieval_hint
    )
}

/// Largest char-aligned prefix whose price fits `budget` (the TS `fitText`,
/// head direction; the surrogate-safe cut of `textSlice` is the Rust char
/// boundary).
fn fit_head(text: &str, budget: usize) -> &str {
    let mut units = 0;
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = units + ch.len_utf16();
        if price_units(next) > budget {
            break;
        }
        units = next;
        end = index + ch.len_utf8();
    }
    &text[..end]
}

/// Largest char-aligned suffix whose price fits `budget` (`fitText`, tail
/// direction).
fn fit_tail(text: &str, budget: usize) -> &str {
    let mut units = 0;
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        let next = units + ch.len_utf16();
        if price_units(next) > budget {
            break;
        }
        units = next;
        start = index;
    }
    &text[start..]
}

/// Retain one result text within `max_tokens`, persisting the complete text
/// through `save` first (the TS spill-policy `bound`).
///
/// Returns `None` — the inline content stays — when the text fits the
/// budget, when the save fails, or when the notice alone exceeds the budget
/// (all TS `bound` degradation paths; the caller logs the save failure).
pub fn retain_result(
    text: &str,
    max_tokens: usize,
    save: impl FnOnce(&str) -> Option<SpillRef>,
) -> Option<String> {
    if price_text(text) <= max_tokens {
        return None;
    }
    let total_bytes = text.len();
    // The complete text is persisted before the inline copy is narrowed.
    let spill_ref = save(text)?;
    // The reserved budget prices the worst-case notice (the full byte count
    // has at least as many digits as the final omitted count, and the digit
    // count is what the price sees).
    let worst_notice = format_spill_notice(total_bytes, &spill_ref);
    if price_text(&worst_notice) > max_tokens {
        tracing::warn!("dsh-shell: spill notice exceeds max_inline_tokens; keeping inline content");
        return None;
    }
    let reserved = price_text(GAP) + price_text(&format!("\n\n{worst_notice}"));
    let budget = max_tokens.saturating_sub(reserved);
    // Each end receives half the content budget; the tail is cut from the
    // remainder after the head cut (the TS single-block path).
    let head = fit_head(text, budget.div_ceil(2));
    let tail = fit_tail(&text[head.len()..], budget / 2);
    let omitted_bytes = total_bytes - head.len() - tail.len();
    let footer = format_spill_notice(omitted_bytes, &spill_ref);
    if head.is_empty() && tail.is_empty() {
        return Some(footer);
    }
    Some(format!("{head}{GAP}{tail}\n\n{footer}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save_ok(locator_len: usize) -> impl FnOnce(&str) -> Option<SpillRef> {
        let locator = "/".repeat(locator_len - 1);
        move |_| {
            Some(SpillRef {
                locator,
                retrieval_hint: crate::spill::RETRIEVAL_HINT.to_string(),
            })
        }
    }

    /// The golden `bash-spill` arithmetic: a 2022-byte result under a
    /// 200-token budget with a 70-char locator retains a 264-byte head and a
    /// 264-byte tail and omits exactly 1494 bytes.
    #[test]
    fn golden_bash_spill_arithmetic() {
        let text = format!("SPILL_START-{}-SPILL_END", "x".repeat(2000));
        assert_eq!(text.len(), 2022);
        let retained = retain_result(&text, 200, save_ok(70)).expect("over budget");
        let gap = retained.find(GAP).expect("gap");
        let head = &retained[..gap];
        let after_gap = &retained[gap + GAP.len()..];
        let notice_at = after_gap.find("\n\n(Omitted ").expect("notice");
        let tail = &after_gap[..notice_at];
        let notice = &after_gap[notice_at + 2..];
        assert_eq!(head.len(), 264);
        assert_eq!(tail.len(), 264);
        assert!(notice.starts_with("(Omitted 1494 bytes. Full formatted result stored at: "));
        assert!(
            notice.ends_with("Use read with offset/limit, or grep this path to search within it.)")
        );
    }

    #[test]
    fn under_budget_passes_through() {
        assert_eq!(retain_result("short", 200, save_ok(70)), None);
    }

    #[test]
    fn save_failure_keeps_inline() {
        assert_eq!(retain_result(&"x".repeat(10_000), 10, |_| None), None);
    }

    #[test]
    fn notice_longer_than_budget_keeps_inline() {
        let text = "x".repeat(10_000);
        // A huge locator inflates the notice past the tiny budget.
        assert_eq!(retain_result(&text, 60, save_ok(400)), None);
    }

    #[test]
    fn tiny_budget_retains_ends() {
        let text = "0123456789".repeat(30);
        let retained = retain_result(&text, 60, save_ok(10)).expect("over budget");
        assert!(retained.contains(GAP));
        assert!(retained.starts_with("0123"));
        assert!(retained.contains("6789"));
    }

    #[test]
    fn surrogate_pairs_are_never_split() {
        // An emoji (2 UTF-16 units) is retained whole or not at all:
        // "abc" prices at ceil(3/4)+4 = 5, "abc💡" at ceil(5/4)+4 = 6.
        assert_eq!(fit_head("abc💡def", 5), "abc");
        assert_eq!(fit_tail("abc💡def", 5), "def");
        // The whole string is 8 units → price 6.
        assert_eq!(fit_head("abc💡def", 6), "abc💡def");
    }
}
