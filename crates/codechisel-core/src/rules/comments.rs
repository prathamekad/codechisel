use crate::lang::{CommentSyntax, adapter_for, node_text};
use crate::model::{Finding, Language, LanguageFamily, Severity, Span, TextEdit, Tier};
use crate::rules::suppressions::is_suppression_comment;
use crate::rules::{standalone_line_span, starts_with_any_ignore_case};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

const AI_DECORATIVE_EMOJIS: &[&str] = &[
    "🚀", "✅", "✨", "🔥", "⚡", "💡", "🎯", "🛠️", "🛠", "📦", "🔍", "🧹", "🎉", "⚠️", "⚠", "👉",
    "📌", "🧠", "📝", "🔧", "🛡️", "🛡", "🔒", "📊", "🎨", "🌐", "⏱️", "⏱", "🧪", "🤖", "💥",
];

const PROTECTED_TAGS: &[&str] = &[
    "todo",
    "fixme",
    "hack",
    "xxx",
    "bug",
    "note",
    "safety",
    "invariant",
    "warning",
    "deprecated",
    "review",
    "copyright",
    "spdx-license-identifier",
    "licensed under",
    "mit license",
    "apache license",
    "eslint",
    "prettier",
    "@ts-",
    "ts-ignore",
    "ts-expect-error",
    "ts-nocheck",
    "noqa",
    "type: ignore",
    "pylint",
    "mypy",
    "pyright",
    "fmt:",
    "isort:",
    "pragma:",
    "c8 ignore",
    "istanbul ignore",
    "v8 ignore",
    "biome-ignore",
    "/// <reference",
    "#region",
    "#endregion",
];

const WHY_AND_DOMAIN_WORDS: &[&str] = &[
    "because",
    "since",
    "workaround",
    "otherwise",
    "must",
    "contract",
    "intentionally",
    "avoid",
    "prevent",
    "compat",
    "legacy",
    "quirk",
    "race",
    "deadlock",
    "reentrancy",
    "edge",
    "invariant",
    "fallback",
    "upstream",
    "partner",
    "protocol",
    "rfc",
    "spec",
    "policy",
    "runbook",
    "timeout",
    "never",
    "always",
    "only",
    "not",
    "before",
    "after",
    "unless",
    "until",
    "instead",
    "rather",
    "copy",
    "mutate",
    "mutates",
    "valid",
    "invalid",
    "cache",
    "lock",
    "sorted",
    "newest",
    "oldest",
    "gdpr",
    "coppa",
    "tuned",
    "relies",
    "guard",
    "safely",
    "safe",
    "don't",
];

const NARRATION_PREFIXES: &[&str] = &[
    "initialize ",
    "init ",
    "loop through ",
    "iterate through ",
    "iterate over ",
    "return the ",
    "check if ",
    "check whether ",
    "validate ",
    "trim whitespace",
    "add ",
    "helper function",
    "main function",
];

pub fn check_comments(
    file: &str,
    source: &str,
    root: Node<'_>,
    language: Language,
    findings: &mut Vec<Finding>,
) {
    let adapter = adapter_for(language);
    let syntax = adapter.comment_syntax();
    let language_protected_lines = adapter.protected_comment_lines(source, root);
    let mut comment_nodes = Vec::new();
    collect_comment_nodes_iter(root, syntax.node_kinds, &mut comment_nodes);

    // Map 1-indexed line -> comment body for neighborhood checks (multi-line
    // paragraphs, license borders, ASCII tables, and ✅/❌ paired examples).
    let mut line_bodies: BTreeMap<usize, &str> = BTreeMap::new();
    let mut protected_lines: BTreeSet<usize> = BTreeSet::new();
    let mut non_divider_comment_lines: BTreeSet<usize> = BTreeSet::new();
    // Suppression lines stay transparent when walking contiguous license/verbatim blocks
    // without masquerading as prose in paragraphs or heading underlines.
    let mut suppression_lines: BTreeSet<usize> = BTreeSet::new();

    for &n in &comment_nodes {
        let raw = node_text(n, source);
        let line = n.start_position().row + 1;
        if let Some((_, body)) = split_single_line_comment(raw, &syntax) {
            let trimmed = body.trim();
            if is_suppression_comment(trimmed) {
                suppression_lines.insert(line);
                continue;
            }
            line_bodies.insert(line, trimmed);
            if is_protected_comment(trimmed) {
                protected_lines.insert(line);
            }
            if !is_divider_comment(trimmed) {
                non_divider_comment_lines.insert(line);
            }
        }
    }
    let verbatim_lines =
        verbatim_comment_lines(&line_bodies, &suppression_lines, syntax.verbatim_markers);

    for node in comment_nodes {
        let raw = node_text(node, source);
        if raw.starts_with("#!")
            || syntax
                .block_delimiters
                .is_some_and(|(open, _)| raw.starts_with(open))
            || syntax.doc_prefixes.iter().any(|p| raw.starts_with(p))
        {
            continue;
        }
        let Some((prefix_len, body)) = split_single_line_comment(raw, &syntax) else {
            continue;
        };
        let trimmed = body.trim();
        if trimmed.is_empty()
            || is_protected_comment(trimmed)
            || is_suppression_comment(trimmed)
            || starts_with_any_ignore_case(trimmed, syntax.directive_prefixes)
        {
            continue;
        }

        let span = Span::from_node(node);
        let line_no = span.start_line;
        if language_protected_lines.contains(&line_no) || verbatim_lines.contains(&line_no) {
            continue;
        }

        // Removing this line would splice the next one onto the line above.
        if language.family() == LanguageFamily::CCpp
            && follows_line_continuation(source, node.start_byte())
        {
            continue;
        }

        // Rule 1: Decorative AI divider banners (`// ======`, `# ------`).
        // Never remove license box borders, heading underlines, or ASCII tables.
        if is_divider_comment(trimmed) {
            if is_structural_divider(line_no, &line_bodies, &protected_lines, &suppression_lines) {
                continue;
            }
            if let Some((ls, le)) = standalone_line_span(source, node.start_byte(), node.end_byte())
            {
                findings.push(Finding {
                    rule_id: "comment/divider-banner".to_string(),
                    tier: Tier::Safe,
                    severity: Severity::Low,
                    file: file.to_string(),
                    span,
                    message: "Remove decorative AI divider banner comment.".to_string(),
                    rationale:
                        "ASCII divider lines add visual noise without conveying domain information."
                            .to_string(),
                    edit: Some(TextEdit {
                        start_byte: ls,
                        end_byte: le,
                        replacement: String::new(),
                        rule_id: "comment/divider-banner".to_string(),
                    }),
                });
            }
            continue;
        }

        // Rule 2: Decorative AI emoji prefixes in comments.
        // Preserve paired ✅ / ❌ comparison comments.
        if let Some((emoji, emoji_byte_start, emoji_byte_end)) =
            find_leading_decorative_emoji(raw, prefix_len)
        {
            if emoji == "✅" && has_adjacent_cross_emoji(line_no, &line_bodies) {
                continue;
            }
            if stripping_changes_comment_kind(
                raw,
                prefix_len,
                emoji_byte_start,
                emoji_byte_end,
                &syntax,
            ) {
                continue;
            }
            let edit_start = node.start_byte() + emoji_byte_start;
            let edit_end = node.start_byte() + emoji_byte_end;
            findings.push(Finding {
                rule_id: "comment/emoji-noise".to_string(),
                tier: Tier::Safe,
                severity: Severity::Low,
                file: file.to_string(),
                span: span.clone(),
                message: "Strip decorative emoji prefix from comment.".to_string(),
                rationale: "Decorative emoji prefixes in code comments are common AI formatting noise and hurt searchability.".to_string(),
                edit: Some(TextEdit {
                    start_byte: edit_start,
                    end_byte: edit_end,
                    replacement: String::new(),
                    rule_id: "comment/emoji-noise".to_string(),
                }),
            });
            continue;
        }

        // Rule 3: Standalone single-line "what" narration comments.
        let is_part_of_paragraph = non_divider_comment_lines.contains(&line_no.saturating_sub(1))
            || non_divider_comment_lines.contains(&(line_no + 1));
        if is_part_of_paragraph {
            continue;
        }

        if let Some((ls, le)) = standalone_line_span(source, node.start_byte(), node.end_byte()) {
            let next_code_line = next_non_empty_line(source, le);
            if is_narration_comment(trimmed, next_code_line) {
                findings.push(Finding {
                    rule_id: "comment/narration".to_string(),
                    tier: Tier::Safe,
                    severity: Severity::Low,
                    file: file.to_string(),
                    span,
                    message: format!("Remove obvious narration comment: `{trimmed}`"),
                    rationale: "This comment restates what the immediately following line does rather than explaining why.".to_string(),
                    edit: Some(TextEdit {
                        start_byte: ls,
                        end_byte: le,
                        replacement: String::new(),
                        rule_id: "comment/narration".to_string(),
                    }),
                });
            }
        }
    }
}

/// Whether the line before the one holding `at` ends in a backslash, which joins the two.
fn follows_line_continuation(source: &str, at: usize) -> bool {
    let before = source.get(..at).unwrap_or_default();
    before
        .rfind('\n')
        .is_some_and(|newline| before[..newline].trim_end().ends_with('\\'))
}

/// Iterative tree walk so deeply nested ASTs never overflow the call stack.
fn collect_comment_nodes_iter<'a>(root: Node<'a>, kinds: &[&str], out: &mut Vec<Node<'a>>) {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if kinds.contains(&node.kind()) {
            out.push(node);
            continue;
        }
        // Use a TreeCursor (`children`) instead of indexed `child(idx)`, which is O(idx)
        // on parents with thousands of siblings.
        let first = stack.len();
        stack.extend(node.children(&mut cursor));
        stack[first..].reverse();
    }
}

fn split_single_line_comment<'a>(raw: &'a str, syntax: &CommentSyntax) -> Option<(usize, &'a str)> {
    syntax
        .line_prefixes
        .iter()
        .find_map(|prefix| raw.strip_prefix(prefix).map(|rest| (prefix.len(), rest)))
}

fn verbatim_comment_lines(
    line_bodies: &BTreeMap<usize, &str>,
    suppression_lines: &BTreeSet<usize>,
    markers: &[&str],
) -> BTreeSet<usize> {
    let mut lines = BTreeSet::new();
    for (&line, body) in line_bodies {
        if lines.contains(&line) || !starts_with_any_ignore_case(body, markers) {
            continue;
        }
        let mut cur = line;
        while line_bodies.contains_key(&cur) || suppression_lines.contains(&cur) {
            lines.insert(cur);
            cur += 1;
        }
    }
    lines
}

fn is_protected_comment(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("http://") || lower.contains("https://") {
        return true;
    }
    PROTECTED_TAGS.iter().any(|tag| lower.contains(tag))
}

/// Pure single-character decorative divider (`======`, `------`, `******`, `~~~~~~`).
/// Rejects internal spaces (e.g. ASCII table `------  -----`) and `#` runs in Python
/// (which Sphinx-Gallery uses as cell separators).
fn is_divider_comment(trimmed: &str) -> bool {
    if trimmed.len() < 6 {
        return false;
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '=' | '-' | '*' | '~' | '_') && chars.all(|c| c == first)
}

/// Protects license boxes of any height, doc-block heading underlines, and multi-line comment tables.
fn is_structural_divider(
    line_no: usize,
    line_bodies: &BTreeMap<usize, &str>,
    protected_lines: &BTreeSet<usize>,
    suppression_lines: &BTreeSet<usize>,
) -> bool {
    // 1. Directly near a protected/license comment (within 3 lines even across blank lines).
    for offset in 1..=3usize {
        if protected_lines.contains(&line_no.saturating_sub(offset))
            || protected_lines.contains(&(line_no + offset))
        {
            return true;
        }
    }

    // 2. Part of a contiguous comment block of any length containing a protected/license line
    //    (e.g. an Apache/MIT license header box whose copyright line sits 4+ lines below the border).
    let mut cur = line_no;
    for _ in 0..50 {
        let Some(prev) = cur.checked_sub(1) else {
            break;
        };
        if !line_bodies.contains_key(&prev) && !suppression_lines.contains(&prev) {
            break;
        }
        if protected_lines.contains(&prev) {
            return true;
        }
        cur = prev;
    }
    let mut cur = line_no;
    for _ in 0..50 {
        let next = cur + 1;
        if !line_bodies.contains_key(&next) && !suppression_lines.contains(&next) {
            break;
        }
        if protected_lines.contains(&next) {
            return true;
        }
        cur = next;
    }

    let has_above = line_bodies.contains_key(&line_no.saturating_sub(1));
    let has_below = line_bodies.contains_key(&(line_no + 1));

    // 3. Surrounded on BOTH sides by comments (e.g. RST/Markdown heading underline inside a
    //    Sphinx-Gallery text cell or ASCII table divider).
    if has_above && has_below {
        return true;
    }

    // 4. Heading underline directly beneath a comment when there is NO matching top border
    //    two lines up (so `// =====\n// Title\n// =====` IS recognized as an AI section banner,
    //    while `// Title\n// -----` is preserved as an underline).
    if has_above && !has_below {
        let two_up_is_divider = line_no >= 3
            && line_bodies.get(&(line_no - 2)).is_some_and(|b| {
                b.len() >= 6 && b.chars().all(|c| matches!(c, '=' | '-' | '*' | '~' | '_'))
            });
        if !two_up_is_divider {
            return true;
        }
    }

    false
}

fn has_adjacent_cross_emoji(line_no: usize, line_bodies: &BTreeMap<usize, &str>) -> bool {
    let start = line_no.saturating_sub(5);
    let end = line_no + 5;
    for neighbor in start..=end {
        if neighbor == line_no {
            continue;
        }
        if let Some(body) = line_bodies.get(&neighbor)
            && body.contains('❌')
        {
            return true;
        }
    }
    false
}

fn find_leading_decorative_emoji(
    raw: &str,
    prefix_len: usize,
) -> Option<(&'static str, usize, usize)> {
    let after_prefix = &raw[prefix_len..];
    let leading_ws = after_prefix.len() - after_prefix.trim_start_matches([' ', '\t']).len();
    let trimmed_start = prefix_len + leading_ws;
    let rest = &raw[trimmed_start..];

    for &emoji in AI_DECORATIVE_EMOJIS {
        if let Some(after_emoji) = rest.strip_prefix(emoji) {
            let trailing_ws = after_emoji.len() - after_emoji.trim_start_matches([' ', '\t']).len();
            let end = trimmed_start + emoji.len() + trailing_ws;
            if end < raw.len() {
                return Some((emoji, trimmed_start, end));
            }
        }
    }
    None
}

/// Removing the emoji must leave an ordinary comment. `// 🚀 @ts-ignore` would become a live
/// directive, and `//🚀/ x` or `#🚀!/bin/sh` would become a doc comment or a shebang.
fn stripping_changes_comment_kind(
    raw: &str,
    prefix_len: usize,
    emoji_start: usize,
    emoji_end: usize,
    syntax: &CommentSyntax,
) -> bool {
    let rest = &raw[emoji_end..];
    let rest_trimmed = rest.trim_start();
    if is_suppression_comment(rest_trimmed)
        || starts_with_any_ignore_case(rest_trimmed, syntax.directive_prefixes)
    {
        return true;
    }
    emoji_start == prefix_len
        && rest
            .chars()
            .next()
            .is_some_and(|c| !c.is_alphanumeric() && !c.is_whitespace())
}

fn next_non_empty_line(source: &str, from_byte: usize) -> Option<&str> {
    let rest = source.get(from_byte..)?;
    for line in rest.lines() {
        let t = line.trim();
        if !t.is_empty() {
            return Some(t);
        }
    }
    None
}

fn is_narration_comment(trimmed: &str, next_code_line: Option<&str>) -> bool {
    if trimmed.len() > 65 {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();

    // Strip optional `Step N: ` prefix, then require the remaining text to still satisfy
    // the strict narration + next-line corroboration checks so genuine protocol/algorithm
    // steps (e.g. `# Step 2: derive the shared secret`) are never removed.
    let candidate = strip_step_prefix(&lower).unwrap_or(lower.as_str());

    // Reject comments containing rationale punctuation (`:`, `;`, `,`, parens, `?`),
    // quotes, or commented-out code syntax (`(`, `)`, `.`, `=`, `[`, `]`, `{`, `}`).
    if has_rationale_or_code_syntax(candidate) {
        return false;
    }

    let words: Vec<&str> = candidate.split_whitespace().collect();
    if words.len() < 2 || words.len() > 7 {
        return false;
    }

    if contains_why_word(candidate) {
        return false;
    }

    let matches_prefix = NARRATION_PREFIXES.iter().any(|p| candidate.starts_with(p));
    if !matches_prefix {
        return false;
    }

    let Some(code_line) = next_code_line else {
        return false;
    };
    let code_lower = code_line.to_ascii_lowercase();

    if (candidate.starts_with("return the ") && code_lower.starts_with("return"))
        || ((candidate.starts_with("loop through ") || candidate.starts_with("iterate "))
            && (code_lower.starts_with("for ") || code_lower.contains(".foreach")))
        || ((candidate.starts_with("check if ") || candidate.starts_with("check whether "))
            && code_lower.starts_with("if"))
        || (candidate.starts_with("initialize ")
            && (code_lower.contains('=')
                || code_lower.starts_with("let ")
                || code_lower.starts_with("const ")))
        || (candidate.starts_with("validate ") && words.len() <= 4 && code_lower.starts_with("if"))
        || (candidate.starts_with("trim whitespace") && code_lower.contains(".trim"))
    {
        return true;
    }

    // For `add ...`, require direct identifier/operator corroboration (`+=` or `.push`/`append`).
    if candidate.starts_with("add ")
        && (code_lower.contains("+=")
            || code_lower.contains(".push(")
            || code_lower.contains(".append("))
    {
        let comment_words: Vec<&str> = candidate
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 4)
            .filter(|w| !matches!(*w, "from" | "with" | "into" | "that" | "this"))
            .collect();
        return comment_words.iter().any(|w| code_lower.contains(w));
    }

    false
}

fn has_rationale_or_code_syntax(lower: &str) -> bool {
    // Allow a single trailing period; reject any other punctuation or code token.
    let body = lower.strip_suffix('.').unwrap_or(lower);
    body.chars().any(|c| {
        matches!(
            c,
            ':' | ';'
                | ','
                | '?'
                | '!'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '='
                | '"'
                | '\''
                | '`'
                | '.'
                | '/'
                | '\\'
        )
    })
}

fn contains_why_word(lower: &str) -> bool {
    lower
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .any(|w| WHY_AND_DOMAIN_WORDS.contains(&w))
}

fn strip_step_prefix(lower: &str) -> Option<&str> {
    let rest = lower.strip_prefix("step ")?;
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let after = &rest[digits..];
    after
        .strip_prefix(':')
        .or_else(|| after.strip_prefix('.'))
        .or_else(|| after.strip_prefix(" -"))
        .map(str::trim)
}
