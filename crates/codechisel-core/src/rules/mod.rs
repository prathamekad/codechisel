pub mod comments;
pub mod py_rules;
pub mod ts_rules;

use crate::lang::adapter_for;
use crate::model::{Finding, Language, UtilitySymbol};
use std::borrow::Cow;
use tree_sitter::Tree;

pub fn analyze_tree(
    file: &str,
    source: &str,
    tree: &Tree,
    language: Language,
    existing_utils: &[UtilitySymbol],
) -> Vec<Finding> {
    let mut findings = Vec::new();
    let root = tree.root_node();

    comments::check_comments(file, source, root, language, &mut findings);

    // A file cannot import a helper from another language family, so adapters never see one.
    let family = language.family();
    let same_family: Cow<'_, [UtilitySymbol]> =
        if existing_utils.iter().all(|u| u.language.family() == family) {
            Cow::Borrowed(existing_utils)
        } else {
            Cow::Owned(
                existing_utils
                    .iter()
                    .filter(|u| u.language.family() == family)
                    .cloned()
                    .collect(),
            )
        };
    adapter_for(language).check_rules(file, source, root, &same_family, &mut findings);

    findings.sort_by_key(|f| (f.span.start_byte, f.span.end_byte, f.rule_id.clone()));
    findings
}

/// Normalizes `camelCase`, `PascalCase`, and `snake_case` names into a shared
/// lowercase token key so duplicate utility detection works across naming styles.
pub fn normalize_symbol_name(name: &str) -> String {
    split_identifier_words(name).join("_")
}

pub fn split_identifier_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = name.chars().collect();

    for (i, &ch) in chars.iter().enumerate() {
        if ch == '_' || ch == '-' || !ch.is_alphanumeric() {
            if !current.is_empty() {
                words.push(current.to_ascii_lowercase());
                current.clear();
            }
            continue;
        }
        if ch.is_uppercase() && !current.is_empty() {
            let prev_lower = i > 0 && chars[i - 1].is_lowercase();
            let next_lower = i + 1 < chars.len() && chars[i + 1].is_lowercase();
            if prev_lower || next_lower {
                words.push(current.to_ascii_lowercase());
                current.clear();
            }
        }
        current.push(ch);
    }
    if !current.is_empty() {
        words.push(current.to_ascii_lowercase());
    }
    words
}

/// Checks whether a docstring merely echoes the function name and parameter names.
pub fn is_parroting_docstring(doc_text: &str, fn_name: &str, param_names: &[String]) -> bool {
    if doc_text.chars().any(|c| !c.is_ascii() && c.is_alphabetic()) {
        return false;
    }
    let non_empty_lines = doc_text.lines().filter(|l| !l.trim().is_empty()).count();
    if non_empty_lines == 0 || non_empty_lines > 8 {
        return false;
    }

    let lower_doc = doc_text.to_ascii_lowercase();
    if lower_doc.contains("http://")
        || lower_doc.contains("https://")
        || lower_doc.contains("example")
        || lower_doc.contains("raises")
        || lower_doc.contains("throws")
        || lower_doc.contains("note:")
        || lower_doc.contains("warning")
        || lower_doc.contains("because")
        || lower_doc.contains("deprecated")
        || lower_doc.contains("invariant")
    {
        return false;
    }

    let mut known_words = split_identifier_words(fn_name);
    for p in param_names {
        known_words.extend(split_identifier_words(p));
    }

    const STOP_WORDS: &[&str] = &[
        "a", "an", "the", "of", "to", "for", "in", "on", "at", "from", "with", "and", "or", "is",
        "are", "be", "by", "this", "that", "it", "its", "as", "into", "param", "params", "arg",
        "args", "returns", "return", "type", "given", "value", "values", "input", "inputs",
        "output", "result", "object", "string", "number", "boolean", "bool", "int", "float",
        "list", "dict", "array", "function", "method", "helper", "utility",
    ];

    let mut novel_words = std::collections::BTreeSet::new();
    for token in doc_text.split(|c: char| !c.is_alphabetic()) {
        let word = token.to_ascii_lowercase();
        if word.len() <= 2 || STOP_WORDS.contains(&word.as_str()) {
            continue;
        }
        let echoes_known = known_words.iter().any(|k| {
            k == &word
                || (k.len() >= 4 && word.starts_with(k.as_str()))
                || (word.len() >= 4 && k.starts_with(word.as_str()))
        });
        if !echoes_known {
            novel_words.insert(word);
        }
    }

    novel_words.is_empty()
}

/// Computes the byte range of the full line containing `start..end`, returning `Some`
/// only if there is no non-whitespace code before `start` or after `end` on the same line.
/// Preserves a leading UTF-8 BOM at byte 0 if present.
pub fn standalone_line_span(source: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let bytes = source.as_bytes();
    let mut line_start = start;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    if line_start == 0 && source.starts_with('\u{feff}') && start >= 3 {
        line_start = 3;
    }
    if source[line_start..start]
        .chars()
        .any(|c| !c.is_whitespace())
    {
        return None;
    }

    let mut line_end = end;
    while line_end < bytes.len() && (bytes[line_end] == b' ' || bytes[line_end] == b'\t') {
        line_end += 1;
    }
    if line_end < bytes.len() {
        if bytes[line_end] == b'\r' && line_end + 1 < bytes.len() && bytes[line_end + 1] == b'\n' {
            line_end += 2;
        } else if bytes[line_end] == b'\n' {
            line_end += 1;
        } else {
            return None;
        }
    }
    Some((line_start, line_end))
}
