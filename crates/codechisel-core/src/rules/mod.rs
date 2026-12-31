pub mod c_rules;
pub mod catalog;
pub mod comments;
pub mod cpp_rules;
pub mod csharp_rules;
pub mod go_rules;
pub mod header_macros;
pub mod java_rules;
pub mod kotlin_rules;
mod line_observers;
pub mod py_rules;
pub mod rust_rules;
pub mod suppressions;
pub mod ts_rules;

pub use header_macros::HeaderMacros;
pub use suppressions::collect_suppression_warnings;

use crate::lang::{ParsedFile, adapter_for, node_text};
use crate::model::{Finding, Language, Severity, Span, TextEdit, Tier, UtilitySymbol};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

/// Default `complexity/deep-nesting` threshold.
pub const MAX_NESTING_DEPTH: usize = 4;

/// Tunable rule settings for one analysis run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalysisOptions {
    /// Report functions whose control-flow nesting depth reaches this value.
    pub deep_nesting: usize,
}

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            deep_nesting: MAX_NESTING_DEPTH,
        }
    }
}

thread_local! {
    // Scoped by `analyze_tree_with_options` so every adapter honors the configured threshold
    // without widening the `LanguageAdapter::check_rules` signature for one number.
    static NESTING_THRESHOLD: Cell<usize> = const { Cell::new(MAX_NESTING_DEPTH) };
}

/// Restores the previous threshold even if a rule panics mid-analysis.
struct ThresholdScope(usize);

impl ThresholdScope {
    fn enter(threshold: usize) -> Self {
        Self(NESTING_THRESHOLD.replace(threshold))
    }
}

impl Drop for ThresholdScope {
    fn drop(&mut self) {
        NESTING_THRESHOLD.set(self.0);
    }
}

pub(crate) fn nesting_threshold() -> usize {
    NESTING_THRESHOLD.get()
}

pub fn analyze_tree(
    file: &str,
    source: &str,
    tree: &Tree,
    language: Language,
    existing_utils: &[UtilitySymbol],
) -> Vec<Finding> {
    analyze_tree_with_options(
        file,
        source,
        tree,
        language,
        existing_utils,
        &AnalysisOptions::default(),
    )
}

pub fn analyze_tree_with_options(
    file: &str,
    source: &str,
    tree: &Tree,
    language: Language,
    existing_utils: &[UtilitySymbol],
    options: &AnalysisOptions,
) -> Vec<Finding> {
    let header_macros = HeaderMacros::default();
    let context = ParseContext {
        header_macros: &header_macros,
        masked_ranges: &[],
    };
    analyze(
        file,
        source,
        tree,
        language,
        existing_utils,
        context,
        options,
    )
}

/// Like [`analyze_tree`] for a [`ParsedFile`], so rules also see the original text of any
/// C or C++ macros masked for parsing.
pub fn analyze_parsed(
    file: &str,
    source: &str,
    parsed: &ParsedFile,
    language: Language,
    existing_utils: &[UtilitySymbol],
) -> Vec<Finding> {
    analyze_tree_in_repo(
        file,
        source,
        parsed,
        language,
        existing_utils,
        &HeaderMacros::default(),
        &AnalysisOptions::default(),
    )
}

/// Like [`analyze_parsed`], with the `#define`s indexed from the repository's C and C++
/// headers and configured options. Other languages ignore `header_macros`.
pub fn analyze_tree_in_repo(
    file: &str,
    source: &str,
    parsed: &ParsedFile,
    language: Language,
    existing_utils: &[UtilitySymbol],
    header_macros: &HeaderMacros,
    options: &AnalysisOptions,
) -> Vec<Finding> {
    let context = ParseContext {
        header_macros,
        masked_ranges: &parsed.masked_ranges,
    };
    analyze(
        file,
        source,
        &parsed.tree,
        language,
        existing_utils,
        context,
        options,
    )
}

/// What C and C++ rules know beyond the syntax tree.
#[derive(Clone, Copy)]
struct ParseContext<'a> {
    header_macros: &'a HeaderMacros,
    /// Source ranges masked for parsing, which the tree holds as whitespace.
    masked_ranges: &'a [(usize, usize)],
}

fn analyze(
    file: &str,
    source: &str,
    tree: &Tree,
    language: Language,
    existing_utils: &[UtilitySymbol],
    context: ParseContext<'_>,
    options: &AnalysisOptions,
) -> Vec<Finding> {
    let header_macros = context.header_macros;
    let _threshold = ThresholdScope::enter(options.deep_nesting);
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
    adapter_for(language).check_rules_with_macros(
        file,
        source,
        root,
        &same_family,
        header_macros,
        &mut findings,
    );
    suppressions::filter_suppressed(source, root, language, &mut findings);
    if let Some(observer) = line_observers::line_number_observer(
        source,
        root,
        language,
        header_macros,
        context.masked_ranges,
    ) {
        line_observers::downgrade_line_shifting_edits(source, &observer, &mut findings);
    }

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

    let mut known_words = Vec::new();
    for name in std::iter::once(fn_name).chain(param_names.iter().map(String::as_str)) {
        known_words.extend(split_identifier_words(name));
        // Doc tokens split only on non-letters, so `@param userId` yields `userid`.
        let joined: String = name
            .chars()
            .filter(char::is_ascii_alphabetic)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        known_words.push(joined);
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
                // Third-person verbs echo short names: `Gets` for `get`, `Sets` for `set`.
                || word.strip_suffix('s') == Some(k.as_str())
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

pub(crate) fn starts_with_any_ignore_case(text: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| {
        text.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

pub(crate) fn has_descendant_kind(node: Node<'_>, kinds: &[&str]) -> bool {
    let mut stack = vec![node];
    let mut cursor = node.walk();
    while let Some(n) = stack.pop() {
        if kinds.contains(&n.kind()) {
            return true;
        }
        stack.extend(n.children(&mut cursor));
    }
    false
}

pub(crate) fn non_comment_named_children<'a>(
    node: Node<'a>,
    comment_kinds: &[&str],
) -> Vec<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|n| !comment_kinds.contains(&n.kind()))
        .collect()
}

pub(crate) fn count_identifiers(root: Node<'_>, source: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(n) = stack.pop() {
        if n.kind() == "identifier" {
            *counts.entry(node_text(n, source).to_string()).or_insert(0) += 1;
        } else {
            stack.extend(n.children(&mut cursor));
        }
    }
    counts
}

/// The current file is excluded so a utility module never reports itself as a duplicate.
pub(crate) fn utility_map<'a>(
    existing_utils: &'a [UtilitySymbol],
    file: &str,
) -> HashMap<&'a str, &'a UtilitySymbol> {
    existing_utils
        .iter()
        .filter(|u| u.file != file)
        .map(|u| (u.normalized_name.as_str(), u))
        .collect()
}

pub(crate) fn span_covering(first: Node<'_>, last: Node<'_>) -> Span {
    let mut span = Span::from_node(first);
    let end = Span::from_node(last);
    span.end_byte = end.end_byte;
    span.end_line = end.end_line;
    span.end_col = end.end_col;
    span
}

pub(crate) fn safe_fix(
    rule_id: &str,
    file: &str,
    span: Span,
    range: (usize, usize),
    replacement: String,
    message: String,
    rationale: &str,
) -> Finding {
    Finding {
        rule_id: rule_id.to_string(),
        tier: Tier::Safe,
        severity: Severity::Low,
        file: file.to_string(),
        span,
        message,
        rationale: rationale.to_string(),
        edit: Some(TextEdit {
            start_byte: range.0,
            end_byte: range.1,
            replacement,
            rule_id: rule_id.to_string(),
        }),
    }
}

pub(crate) fn diagnostic(
    rule_id: &str,
    severity: Severity,
    file: &str,
    span: Span,
    message: String,
    rationale: &str,
) -> Finding {
    Finding {
        rule_id: rule_id.to_string(),
        tier: Tier::Diagnostic,
        severity,
        file: file.to_string(),
        span,
        message,
        rationale: rationale.to_string(),
        edit: None,
    }
}

/// Grammar vocabulary for measuring control-flow depth inside one function body.
pub(crate) struct NestingKinds {
    pub nesting: &'static [&'static str],
    /// An `if` reached as the alternative of another `if` continues an `else if` chain at
    /// the same depth.
    pub if_kind: &'static str,
    /// Nested functions are measured on their own, so the walk stops at them.
    pub functions: &'static [&'static str],
}

pub(crate) fn measure_nesting(body: Node<'_>, kinds: &NestingKinds) -> usize {
    let mut max_depth = 0usize;
    let mut stack = vec![(body, 0usize, false)];
    let mut cursor = body.walk();
    while let Some((node, depth, continues_chain)) = stack.pop() {
        let kind = node.kind();
        if kinds.functions.contains(&kind) {
            continue;
        }
        let next_depth = if continues_chain || !kinds.nesting.contains(&kind) {
            depth
        } else {
            depth + 1
        };
        max_depth = max_depth.max(next_depth);

        let alternative = node.child_by_field_name("alternative");
        // Grammars without an `alternative` field (Kotlin) mark the branch with an `else` token.
        let mut after_else = false;
        for child in node.children(&mut cursor) {
            if !child.is_named() {
                after_else = child.kind() == "else";
                continue;
            }
            let chained = child.kind() == kinds.if_kind
                && (kind == "else_clause"
                    || after_else
                    || alternative.is_some_and(|alt| alt.id() == child.id()));
            stack.push((child, next_depth, chained));
            after_else = false;
        }
    }
    max_depth
}

pub(crate) fn check_deep_nesting(
    file: &str,
    fn_node: Node<'_>,
    name: &str,
    body: Node<'_>,
    kinds: &NestingKinds,
    findings: &mut Vec<Finding>,
) {
    let depth = measure_nesting(body, kinds);
    let threshold = nesting_threshold();
    if depth < threshold {
        return;
    }
    findings.push(deep_nesting(file, fn_node, name, depth, threshold));
}

pub(crate) fn deep_nesting(
    file: &str,
    fn_node: Node<'_>,
    name: &str,
    depth: usize,
    threshold: usize,
) -> Finding {
    diagnostic(
        "complexity/deep-nesting",
        Severity::Medium,
        file,
        Span::from_node(fn_node),
        format!(
            "Function `{name}` reaches control-flow nesting depth {depth} (threshold: {threshold})."
        ),
        "Deeply nested branches can usually be flattened with early returns / guard clauses.",
    )
}

pub(crate) fn check_reinvented_util(
    file: &str,
    fn_node: Node<'_>,
    name: &str,
    util_map: &HashMap<&str, &UtilitySymbol>,
    findings: &mut Vec<Finding>,
) {
    let norm = normalize_symbol_name(name);
    if norm.len() < 4 {
        return;
    }
    let Some(existing) = util_map.get(norm.as_str()) else {
        return;
    };
    findings.push(diagnostic(
        "duplication/reinvented-util",
        Severity::Medium,
        file,
        Span::from_node(fn_node),
        format!(
            "Function `{name}` may duplicate existing utility `{}` in `{}:{}`.",
            existing.name, existing.file, existing.line
        ),
        "Reusing the repository's existing utility prevents drift and duplicate maintenance.",
    ));
}

pub(crate) fn single_use_wrapper(file: &str, fn_node: Node<'_>, name: &str) -> Finding {
    diagnostic(
        "abstraction/single-use-wrapper",
        Severity::Low,
        file,
        Span::from_node(fn_node),
        format!("Private helper `{name}` only forwards to a single call and is called once."),
        "Single-use pass-through wrappers add indirection without isolating complexity.",
    )
}

pub(crate) fn single_use_return_temp(file: &str, decl: Node<'_>, name: &str) -> Finding {
    diagnostic(
        "expr/single-use-return-temp",
        Severity::Low,
        file,
        Span::from_node(decl),
        format!("Variable `{name}` is assigned and immediately returned on the next line."),
        "Returning the expression directly avoids unnecessary temporary variables unless the name adds domain clarity.",
    )
}

/// `is_parroting_docstring` treats a doc without words as parroting, but in Go and Rust a
/// symbol-only doc such as `/// %S` documents a format directive, so it never counts.
pub(crate) fn parrots_signature(doc: &str, fn_name: &str, params: &[String]) -> bool {
    doc.split(|c: char| !c.is_alphabetic())
        .any(|word| word.len() > 2)
        && is_parroting_docstring(doc, fn_name, params)
}

pub(crate) fn parroting_doc(file: &str, span: Span, fn_name: &str) -> Finding {
    diagnostic(
        "docs/parroting-docstring",
        Severity::Low,
        file,
        span,
        format!("Doc comment for `{fn_name}` merely repeats its name and parameter names."),
        "Boilerplate doc comments that restate the signature add clutter and go stale quickly.",
    )
}

pub(crate) fn empty_catch(file: &str, catch_node: Node<'_>) -> Finding {
    diagnostic(
        "control/empty-catch",
        Severity::Medium,
        file,
        Span::from_node(catch_node),
        "Empty catch block silently swallows errors without handling or comment.".to_string(),
        "Silently discarding errors hides failures; log, handle, rethrow, or add a comment explaining why ignoring is intentional.",
    )
}

pub(crate) fn noop_try_catch(file: &str, try_node: Node<'_>) -> Finding {
    diagnostic(
        "control/noop-try-catch",
        Severity::Medium,
        file,
        Span::from_node(try_node),
        "No-op try/catch only rethrows the caught error unchanged.".to_string(),
        "Catching an error solely to rethrow it adds nesting; unwrap manually after confirming scoping and surrounding control flow.",
    )
}

pub(crate) fn redundant_else(file: &str, else_node: Node<'_>) -> Finding {
    diagnostic(
        "control/redundant-else",
        Severity::Low,
        file,
        Span::from_node(else_node),
        "Unnecessary `else` block after an `if` branch that unconditionally exits.".to_string(),
        "Because the `if` branch exits via return, throw, break, or continue, dropping the `else` wrapper flattens control flow.",
    )
}

pub(crate) fn unreachable_code(file: &str, stmt_node: Node<'_>) -> Finding {
    diagnostic(
        "control/unreachable-code",
        Severity::Medium,
        file,
        Span::from_node(stmt_node),
        "Unreachable statement immediately follows an unconditional exit.".to_string(),
        "Code directly after `return`, `throw`/`raise`, `break`, or `continue` in the same block never executes and is usually leftover refactor residue.",
    )
}

pub(crate) fn identical_branches(file: &str, if_node: Node<'_>) -> Finding {
    diagnostic(
        "control/identical-branches",
        Severity::Medium,
        file,
        Span::from_node(if_node),
        "`if` and `else` branches execute identical code.".to_string(),
        "Identical branches either make the condition dead scaffolding or hide a copy-paste bug.",
    )
}

pub(crate) fn bool_literal_compare(
    file: &str,
    node: Node<'_>,
    replacement: String,
    rationale: &str,
) -> Finding {
    safe_fix(
        "expr/bool-literal-compare",
        file,
        Span::from_node(node),
        (node.start_byte(), node.end_byte()),
        replacement.clone(),
        format!("Simplify redundant boolean literal comparison to `{replacement}`."),
        rationale,
    )
}

/// True when replacing `node` with `replacement` would glue an adjacent identifier/keyword
/// before `node.start_byte()` or after `node.end_byte()` onto `replacement` (for example
/// `return(a > b) == true` -> `returna > b`, or `True == (x is None)and y` -> `x is Noneand y`).
/// Removes the Tier 1 findings added since `start`, for code whose spelling is observable or
/// whose meaning is unknown. Diagnostics stay.
pub(crate) fn drop_edits_since(findings: &mut Vec<Finding>, start: usize) {
    let added = findings.split_off(start);
    findings.extend(added.into_iter().filter(|f| f.edit.is_none()));
}

pub(crate) fn would_merge_adjacent_token(source: &str, node: Node<'_>, replacement: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    let merges_before = source
        .get(..node.start_byte())
        .and_then(|s| s.chars().next_back())
        .zip(replacement.chars().next())
        .is_some_and(|(prev, first)| is_word(prev) && is_word(first));
    let merges_after = replacement
        .chars()
        .next_back()
        .zip(source.get(node.end_byte()..).and_then(|s| s.chars().next()))
        .is_some_and(|(last, next)| is_word(last) && is_word(next));
    merges_before || merges_after
}

fn is_atomic_text_node(kind: &str) -> bool {
    matches!(
        kind,
        "character_literal"
            | "char_literal"
            | "string"
            | "string_literal"
            | "raw_string_literal"
            | "verbatim_string_literal"
            | "interpolated_string_expression"
            | "concatenated_string"
            | "interpreted_string_literal"
            | "multiline_string_literal"
            | "template_string"
            | "regex"
            | "regex_pattern"
    )
}

fn has_non_whitespace_gap(parent: Node<'_>, children: &[Node<'_>], source: &str) -> bool {
    let mut pos = parent.start_byte();
    for child in children {
        if let Some(gap) = source.get(pos..child.start_byte())
            && !gap.trim().is_empty()
        {
            return true;
        }
        pos = child.end_byte();
    }
    source
        .get(pos..parent.end_byte())
        .is_some_and(|tail| !tail.trim().is_empty())
}

/// True when `a` and `b` are non-empty statement slices with identical AST structure and
/// leaf tokens (ignoring comments and whitespace/formatting while preserving interior block
/// boundaries, statement boundaries, string/char literals, and node kinds). Iterative and
/// short-circuiting so mismatches fail immediately without allocating full token streams.
pub(crate) fn nodes_structurally_equal(
    a: &[Node<'_>],
    b: &[Node<'_>],
    source: &str,
    comments: &[&str],
) -> bool {
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut stack_a: Vec<Node<'_>> = a.iter().copied().rev().collect();
    let mut stack_b: Vec<Node<'_>> = b.iter().copied().rev().collect();
    while let (Some(na), Some(nb)) = (stack_a.pop(), stack_b.pop()) {
        if na.kind() != nb.kind() {
            return false;
        }
        if is_atomic_text_node(na.kind()) {
            if node_text(na, source) != node_text(nb, source) {
                return false;
            }
            continue;
        }
        let mut ca = na.walk();
        let children_a: Vec<Node<'_>> = na
            .children(&mut ca)
            .filter(|c| !comments.contains(&c.kind()))
            .collect();
        let mut cb = nb.walk();
        let children_b: Vec<Node<'_>> = nb
            .children(&mut cb)
            .filter(|c| !comments.contains(&c.kind()))
            .collect();
        if children_a.len() != children_b.len() {
            return false;
        }
        if children_a.is_empty()
            || has_non_whitespace_gap(na, &children_a, source)
            || has_non_whitespace_gap(nb, &children_b, source)
        {
            if node_text(na, source) != node_text(nb, source) {
                return false;
            }
            if children_a.is_empty() {
                continue;
            }
        }
        stack_a.extend(children_a.into_iter().rev());
        stack_b.extend(children_b.into_iter().rev());
    }
    stack_a.is_empty() && stack_b.is_empty()
}

/// True when a comment starts on the remainder of the same line immediately after `end_byte`
/// (for example `try { run(); } catch (e) {} // intentionally ignored`).
pub(crate) fn has_same_line_trailing_comment(
    source: &str,
    end_byte: usize,
    prefixes: &[&str],
) -> bool {
    let rest = source.get(end_byte..).unwrap_or_default();
    let line = rest.split(['\n', '\r']).next().unwrap_or_default();
    let trimmed = line.trim_start_matches([' ', '\t']);
    prefixes.iter().any(|prefix| trimmed.starts_with(prefix))
}

/// True when a call callee is `fail` or `*.fail` (such as JUnit `Assert.fail`, `pytest.fail`,
/// or `self.fail`), identifying an expected-exception test block whose empty `catch` is the pass path.
pub(crate) fn is_fail_callee(callee: &str) -> bool {
    let trimmed = callee.trim();
    trimmed == "fail" || trimmed.ends_with(".fail")
}

/// Comment bodies that IDEs, linters, and formatters on the JVM read as instructions.
pub(crate) const JVM_DIRECTIVE_PREFIXES: &[&str] = &[
    "noinspection",
    "@formatter:",
    "@suppress",
    "checkstyle:",
    "nosonar",
    "nopmd",
    "language=",
    "$non-nls",
    "spotless:",
    "ktlint",
    "detekt",
    "lint:",
    "region",
    "endregion",
    "<editor-fold",
    "</editor-fold",
];

/// Javadoc / KDoc markers that carry information beyond the signature: links, thrown
/// exceptions, cross references, deprecation, samples, and visibility suppression.
const DOC_PRESERVE_MARKERS: &[&str] = &[
    "{@link",
    "{@inheritdoc",
    "{@code",
    "@see",
    "@throws",
    "@exception",
    "@deprecated",
    "@since",
    "@sample",
    "@suppress",
    "@implnote",
    "@apinote",
    "[",
];

/// Prose of a `/** ... */` comment without its delimiters and leading `*`, or `None`
/// when the comment holds a marker that makes it worth keeping regardless of wording.
pub(crate) fn jvm_doc_prose(raw: &str) -> Option<String> {
    let body = raw.strip_prefix("/**")?.strip_suffix("*/")?;
    let lower = body.to_ascii_lowercase();
    if DOC_PRESERVE_MARKERS.iter().any(|m| lower.contains(m)) {
        return None;
    }
    let lines: Vec<&str> = body
        .lines()
        .map(|line| line.trim().trim_start_matches('*').trim())
        .filter(|line| !line.is_empty())
        .collect();
    Some(lines.join("\n"))
}
