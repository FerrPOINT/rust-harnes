//! Contextual diff hunks for the `write`/`edit` `meta` payloads.
//!
//! Port of `packages/fs/tool-fs/src/diff.ts` (`computeHunkDiffs`): one
//! [`DiffHunk`] per applied unified-diff hunk with [`DIFF_CONTEXT`] context
//! lines, built on a Myers line diff. Context lines appear on both sides;
//! `old_text` is `None` only for a hunk without deleted or context lines (a
//! pure insertion into an empty file).

/// Context lines shown on each side of an applied hunk.
pub const DIFF_CONTEXT: usize = 3;

/// One applied hunk (the TS `FileDiff`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// The path stamped on every hunk (the model-facing `file_path`).
    pub path: String,
    /// Deleted and context lines joined by `\n`; `None` for pure insertions.
    pub old_text: Option<String>,
    /// Inserted and context lines joined by `\n`.
    pub new_text: String,
}

/// One edit step of the Myers script, in sequence order.
#[derive(Debug, Clone, Copy)]
enum Op {
    /// Line present on both sides (context).
    Equal(usize, usize),
    /// Line only on the old side.
    Delete(usize),
    /// Line only on the new side.
    Insert(usize),
}

/// Split `text` into diff lines: one entry per `\n`-terminated line plus a
/// final unterminated line; the empty text has no lines (the jsdiff
/// `diffLines` convention).
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// Myers shortest edit script over line arrays, backtracked into sequence
/// order (the algorithm jsdiff's `structuredPatch` uses).
fn myers_ops(old: &[&str], new: &[&str]) -> Vec<Op> {
    let n = old.len() as isize;
    let m = new.len() as isize;
    let max = n + m;
    let offset = max;
    let width = (2 * offset + 2) as usize;
    let mut history: Vec<Vec<isize>> = Vec::with_capacity((max + 1) as usize);
    let mut v = vec![0_isize; width];
    let mut final_d = max;
    'outer: for d in 0..=max {
        let mut k = -d;
        while k <= d {
            let ki = (k + offset) as usize;
            let mut x = if k == -d || (k != d && v[ki - 1] < v[ki + 1]) {
                v[ki + 1]
            } else {
                v[ki - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && old[x as usize] == new[y as usize] {
                x += 1;
                y += 1;
            }
            v[ki] = x;
            if x >= n && y >= m {
                final_d = d;
                break 'outer;
            }
            k += 2;
        }
        history.push(v.clone());
    }
    let mut ops = Vec::new();
    let mut x = n;
    let mut y = m;
    for d in (1..=final_d).rev() {
        let v_prev = &history[(d - 1) as usize];
        let k = x - y;
        let prev_k = if k == -d
            || (k != d && v_prev[(k - 1 + offset) as usize] < v_prev[(k + 1 + offset) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = v_prev[(prev_k + offset) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            ops.push(Op::Equal((x - 1) as usize, (y - 1) as usize));
            x -= 1;
            y -= 1;
        }
        if d == final_d && x == prev_x && y == prev_y {
            continue;
        }
        if x == prev_x {
            ops.push(Op::Insert(prev_y as usize));
            y -= 1;
        } else {
            ops.push(Op::Delete(prev_x as usize));
            x -= 1;
        }
    }
    while x > 0 && y > 0 {
        ops.push(Op::Equal((x - 1) as usize, (y - 1) as usize));
        x -= 1;
        y -= 1;
    }
    ops.reverse();
    ops
}

/// Compute one [`DiffHunk`] per applied hunk between `before` and `after`,
/// each carrying the applied change plus [`DIFF_CONTEXT`] context lines
/// (`computeHunkDiffs`). Identical texts produce no hunks.
pub fn compute_hunk_diffs(path: &str, before: &str, after: &str) -> Vec<DiffHunk> {
    let old_lines = split_lines(before);
    let new_lines = split_lines(after);
    let ops = myers_ops(&old_lines, &new_lines);

    // Change regions: maximal runs of non-equal ops.
    let mut regions: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < ops.len() {
        if matches!(ops[index], Op::Equal(..)) {
            index += 1;
            continue;
        }
        let start = index;
        while index < ops.len() && !matches!(ops[index], Op::Equal(..)) {
            index += 1;
        }
        regions.push((start, index));
    }
    // Merge regions whose contexts would overlap (unified-diff rule: fewer
    // than 2*CONTEXT equal lines between changes keep them in one hunk).
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for region in regions {
        if let Some(last) = merged.last_mut()
            && region.0.saturating_sub(last.1) <= 2 * DIFF_CONTEXT
        {
            last.1 = region.1;
            continue;
        }
        merged.push(region);
    }
    // Expand each merged region with up to DIFF_CONTEXT equal lines around it.
    let mut hunks = Vec::new();
    let mut previous_end = 0;
    for region in merged {
        let start = region.0 - (region.0 - previous_end).min(DIFF_CONTEXT);
        let end = region.1 + (ops.len() - region.1).min(DIFF_CONTEXT);
        previous_end = end;
        let mut old_text = Vec::new();
        let mut new_text = Vec::new();
        for op in &ops[start..end] {
            match op {
                Op::Equal(old_index, new_index) => {
                    old_text.push(old_lines[*old_index]);
                    new_text.push(new_lines[*new_index]);
                }
                Op::Delete(old_index) => old_text.push(old_lines[*old_index]),
                Op::Insert(new_index) => new_text.push(new_lines[*new_index]),
            }
        }
        hunks.push(DiffHunk {
            path: path.to_string(),
            old_text: if old_text.is_empty() {
                None
            } else {
                Some(old_text.join("\n"))
            },
            new_text: new_text.join("\n"),
        });
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_texts_produce_no_hunks() {
        assert!(compute_hunk_diffs("a.txt", "same\ntext\n", "same\ntext\n").is_empty());
    }

    #[test]
    fn single_line_replacement_without_context() {
        let hunks = compute_hunk_diffs("data.txt", "original contents", "replaced");
        assert_eq!(
            hunks,
            vec![DiffHunk {
                path: "data.txt".to_string(),
                old_text: Some("original contents".to_string()),
                new_text: "replaced".to_string(),
            }]
        );
    }

    #[test]
    fn replacement_with_context_lines_on_both_sides() {
        let before = "mode=DEBUG\nlevel=info\n";
        let after = "mode=RELEASE\nlevel=info\n";
        let hunks = compute_hunk_diffs("config.txt", before, after);
        assert_eq!(
            hunks,
            vec![DiffHunk {
                path: "config.txt".to_string(),
                old_text: Some("mode=DEBUG\nlevel=info".to_string()),
                new_text: "mode=RELEASE\nlevel=info".to_string(),
            }]
        );
    }

    #[test]
    fn insertion_into_an_empty_file_is_a_pure_insertion() {
        let hunks = compute_hunk_diffs("new.txt", "", "content\n");
        assert_eq!(
            hunks,
            vec![DiffHunk {
                path: "new.txt".to_string(),
                old_text: None,
                new_text: "content".to_string(),
            }]
        );
    }

    #[test]
    fn scattered_replacements_stay_in_separate_hunks() {
        let before = (0..20)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let after = (0..20)
            .map(|n| {
                if n == 2 {
                    "changed2".to_string()
                } else if n == 17 {
                    "changed17".to_string()
                } else {
                    format!("line{n}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let hunks = compute_hunk_diffs("many.txt", &before, &after);
        assert_eq!(hunks.len(), 2);
        assert_eq!(
            hunks[0].old_text,
            Some("line0\nline1\nline2\nline3\nline4\nline5".to_string())
        );
        assert_eq!(
            hunks[0].new_text,
            "line0\nline1\nchanged2\nline3\nline4\nline5".to_string()
        );
    }
}
