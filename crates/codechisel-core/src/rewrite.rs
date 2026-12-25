use crate::model::TextEdit;
use similar::{DiffOp, TextDiff};
use std::cmp::Reverse;
use std::collections::BTreeSet;

/// Applies non-overlapping byte-exact edits from bottom to top so earlier byte
/// offsets never shift. Never mutates untouched bytes, strings, or line endings
/// outside the explicit edit ranges.
pub fn apply_non_overlapping_edits(source: &str, edits: &[TextEdit]) -> (String, usize) {
    let mut valid: Vec<&TextEdit> = edits
        .iter()
        .filter(|e| {
            e.start_byte <= e.end_byte
                && e.end_byte <= source.len()
                && source.is_char_boundary(e.start_byte)
                && source.is_char_boundary(e.end_byte)
        })
        .collect();

    if valid.is_empty() {
        return (source.to_string(), 0);
    }

    // Sort by start ascending, then wider outer edit first.
    valid.sort_by_key(|e| (e.start_byte, Reverse(e.end_byte)));

    let mut chosen: Vec<&TextEdit> = Vec::new();
    let mut cursor = 0usize;
    for edit in valid {
        if edit.start_byte >= cursor {
            cursor = edit.end_byte;
            chosen.push(edit);
        }
    }

    if chosen.is_empty() {
        return (source.to_string(), 0);
    }

    let mut out = source.to_string();
    // Apply from end to start so byte ranges remain exact.
    for edit in chosen.iter().rev() {
        out.replace_range(edit.start_byte..edit.end_byte, &edit.replacement);
    }

    (out, chosen.len())
}

/// Remaps 1-indexed changed line numbers from `before` onto `after` so multi-pass
/// diff-scoped cleaning never drifts into untouched surrounding lines.
pub fn remap_changed_lines(
    before: &str,
    after: &str,
    old_changed: &BTreeSet<usize>,
) -> BTreeSet<usize> {
    let diff = TextDiff::from_lines(before, after);
    let mut remapped = BTreeSet::new();

    for op in diff.ops() {
        match *op {
            DiffOp::Equal {
                old_index,
                new_index,
                len,
            } => {
                for offset in 0..len {
                    if old_changed.contains(&(old_index + offset + 1)) {
                        remapped.insert(new_index + offset + 1);
                    }
                }
            }
            DiffOp::Replace {
                new_index, new_len, ..
            }
            | DiffOp::Insert {
                new_index, new_len, ..
            } => {
                for offset in 0..new_len {
                    remapped.insert(new_index + offset + 1);
                }
            }
            DiffOp::Delete { .. } => {}
        }
    }
    remapped
}

/// Generates a standard unified diff between `before` and `after`.
pub fn unified_diff(path: &str, before: &str, after: &str) -> String {
    if before == after {
        return String::new();
    }
    TextDiff::from_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}
