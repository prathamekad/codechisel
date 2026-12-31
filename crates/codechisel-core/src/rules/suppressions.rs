//! Inline suppression comment parsing and finding filtering across all supported languages.
//!
//! Supported directive forms (using the host language's line or single-line block comment syntax):
//! - `codechisel-ignore` — suppresses all rules starting on the same line.
//! - `codechisel-ignore <rule-id>[, <rule-id>...] [-- reason]` — suppresses listed rules on the same line.
//! - `codechisel-ignore-next-line` — suppresses all rules starting on the next target line.
//! - `codechisel-ignore-next-line <rule-id>[, <rule-id>...] [-- reason]` — suppresses listed rules on the next target line.
//!
//! Directives are parsed exclusively from Tree-sitter comment AST nodes (excluding doc comments
//! and shebangs), so text inside string literals or documentation can never trigger suppressions.
//! Unknown rule IDs fail closed and never widen a suppression to all rules.

use crate::lang::{CommentSyntax, adapter_for, node_text};
use crate::model::{Finding, Language, Span, SuppressionWarning};
use crate::rules::catalog::known_rule;
use crate::rules::{standalone_line_span, starts_with_any_ignore_case};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tree_sitter::Node;

const IGNORE_NEXT_LINE: &str = "codechisel-ignore-next-line";
const IGNORE_SAME_LINE: &str = "codechisel-ignore";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectiveKind {
    SameLine,
    NextLine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuleFilter {
    All,
    /// Validated rule IDs; an empty set means unknown rule token(s) were supplied and
    /// suppresses nothing (fail-closed).
    Specific(BTreeSet<&'static str>),
}

impl RuleFilter {
    fn matches(&self, rule_id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Specific(ids) => ids.contains(rule_id),
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedDirective {
    line: usize,
    kind: DirectiveKind,
    filter: RuleFilter,
    /// True when the directive comment is the only non-whitespace token on its line.
    standalone: bool,
}

/// AST-derived line mappings so suppressions bridge accurately across attributes, decorators,
/// annotations, and Python docstrings without fragile text scanning.
#[derive(Default)]
struct AstLineLinks {
    /// Maps a declaration-prefix line (attribute/decorator/`//go:` line) to its target
    /// declaration's start line, only when the two sit on different lines.
    prefix_to_decl: HashMap<usize, usize>,
    /// Maps a finding's `start_line` to alternate declaration-header lines where a user may
    /// place an inline or next-line suppression (e.g., an annotated Java/Kotlin method's name
    /// line, which sits below its `@Override`/`@Composable` annotation).
    finding_alt_lines: HashMap<usize, Vec<usize>>,
    /// Maps a doc comment's 1-indexed start line to its target function's declaration line
    /// (for Python docstrings inside `def` and GoDoc runs above `func`).
    doc_to_fn: HashMap<usize, usize>,
}

fn contains_ignore_keyword(source: &str) -> bool {
    let needle = IGNORE_SAME_LINE.as_bytes();
    source
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Returns true when a trimmed single-line comment body begins with a CodeChisel
/// suppression directive (`codechisel-ignore` or `codechisel-ignore-next-line`).
/// Used by comment cleanup rules so suppression comments are never deleted or
/// accidentally uncovered by emoji stripping.
pub(crate) fn is_suppression_comment(trimmed: &str) -> bool {
    parse_directive_body(trimmed).is_some()
}

/// Collects warnings for unknown or malformed rule tokens in `codechisel-ignore*` directives
/// within comment AST nodes (excluding strings, shebangs, doc comments, and multi-line block
/// comments). Unknown tokens always fail closed and never suppress findings.
pub fn collect_suppression_warnings(
    source: &str,
    root: Node<'_>,
    language: Language,
) -> Vec<SuppressionWarning> {
    if !contains_ignore_keyword(source) {
        return Vec::new();
    }
    let syntax = adapter_for(language).comment_syntax();
    let mut warnings = Vec::new();
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if syntax.node_kinds.contains(&node.kind()) {
            collect_warning_from_comment(source, node, &syntax, &mut warnings);
            continue;
        }
        let first = stack.len();
        stack.extend(node.children(&mut cursor));
        stack[first..].reverse();
    }
    warnings.sort_by_key(|w| (w.span.start_byte, w.span.end_byte));
    warnings
}

fn collect_warning_from_comment(
    source: &str,
    node: Node<'_>,
    syntax: &CommentSyntax,
    warnings: &mut Vec<SuppressionWarning>,
) {
    let Some(body) = extract_directive_comment_body(node_text(node, source), syntax) else {
        return;
    };
    let Some((_, _, unknown_tokens)) = parse_directive_body_detailed(body.trim()) else {
        return;
    };
    if unknown_tokens.is_empty() {
        return;
    }
    let formatted: Vec<String> = unknown_tokens.iter().map(|t| format!("`{t}`")).collect();
    let message = if unknown_tokens.len() == 1 {
        format!(
            "Unknown rule ID {} in suppression directive (failed closed; ignored). Use `-- <reason>` for inline notes.",
            formatted[0]
        )
    } else {
        format!(
            "Unknown rule IDs {} in suppression directive (failed closed; ignored). Use `-- <reason>` for inline notes.",
            formatted.join(", ")
        )
    };
    warnings.push(SuppressionWarning {
        span: Span::from_node(node),
        unknown_tokens,
        message,
    });
}

/// Removes findings suppressed by inline `codechisel-ignore` / `codechisel-ignore-next-line`
/// comments in `root`.
pub(crate) fn filter_suppressed(
    source: &str,
    root: Node<'_>,
    language: Language,
    findings: &mut Vec<Finding>,
) {
    if findings.is_empty() || !contains_ignore_keyword(source) {
        return;
    }
    let syntax = adapter_for(language).comment_syntax();
    let (directives, tool_directive_lines) = collect_directives(source, root, &syntax);
    if directives.is_empty() {
        return;
    }

    let links = collect_ast_line_links(source, root, language, &syntax);
    let suppressed = build_suppression_map(source, &directives, &tool_directive_lines, &links);
    if suppressed.is_empty() {
        return;
    }

    findings.retain(|finding| !is_finding_suppressed(finding, language, &suppressed, &links));
}

fn is_finding_suppressed(
    finding: &Finding,
    language: Language,
    suppressed: &BTreeMap<usize, Vec<RuleFilter>>,
    links: &AstLineLinks,
) -> bool {
    let line = finding.span.start_line;
    if line_suppresses(suppressed, line, &finding.rule_id) {
        return true;
    }
    if let Some(alt_lines) = links.finding_alt_lines.get(&line)
        && alt_lines
            .iter()
            .any(|&alt| line_suppresses(suppressed, alt, &finding.rule_id))
    {
        return true;
    }
    // For Python docstrings (inside `def`) and GoDoc blocks (above `func`), suppressing
    // `docs/parroting-docstring` on or above the function declaration line also suppresses
    // its attached doc comment.
    if matches!(language, Language::Python | Language::Go)
        && finding.rule_id == "docs/parroting-docstring"
        && let Some(&fn_line) = links.doc_to_fn.get(&line)
        && line_suppresses(suppressed, fn_line, &finding.rule_id)
    {
        return true;
    }
    false
}

fn line_suppresses(
    suppressed: &BTreeMap<usize, Vec<RuleFilter>>,
    line: usize,
    rule_id: &str,
) -> bool {
    suppressed
        .get(&line)
        .is_some_and(|filters| filters.iter().any(|f| f.matches(rule_id)))
}

fn collect_directives(
    source: &str,
    root: Node<'_>,
    syntax: &CommentSyntax,
) -> (Vec<ParsedDirective>, BTreeSet<usize>) {
    let mut directives = Vec::new();
    let mut tool_directive_lines = BTreeSet::new();
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if syntax.node_kinds.contains(&node.kind()) {
            classify_comment_node(
                source,
                node,
                syntax,
                &mut directives,
                &mut tool_directive_lines,
            );
            continue;
        }
        // Use a TreeCursor (`children`) instead of indexed `child(idx)`, which is O(idx)
        // on parents with thousands of siblings.
        let first = stack.len();
        stack.extend(node.children(&mut cursor));
        stack[first..].reverse();
    }
    (directives, tool_directive_lines)
}

fn classify_comment_node(
    source: &str,
    node: Node<'_>,
    syntax: &CommentSyntax,
    directives: &mut Vec<ParsedDirective>,
    tool_directive_lines: &mut BTreeSet<usize>,
) {
    let raw = node_text(node, source);
    let Some(body) = extract_directive_comment_body(raw, syntax) else {
        return;
    };
    let trimmed = body.trim();
    let line = node.start_position().row + 1;
    let standalone = standalone_line_span(source, node.start_byte(), node.end_byte()).is_some();
    if let Some((kind, filter)) = parse_directive_body(trimmed) {
        directives.push(ParsedDirective {
            line,
            kind,
            filter,
            standalone,
        });
    } else if standalone && starts_with_any_ignore_case(trimmed, syntax.directive_prefixes) {
        tool_directive_lines.insert(line);
    }
}

/// Extracts the inner text of an ordinary single-line comment or single-line block comment,
/// rejecting shebangs, documentation comments, and multi-line block comments.
fn extract_directive_comment_body<'a>(raw: &'a str, syntax: &CommentSyntax) -> Option<&'a str> {
    if raw.starts_with("#!") || syntax.doc_prefixes.iter().any(|p| raw.starts_with(p)) {
        return None;
    }
    if let Some((open, close)) = syntax.block_delimiters
        && raw.starts_with(open)
    {
        if raw.contains(['\n', '\r']) {
            return None;
        }
        return raw.strip_prefix(open)?.strip_suffix(close);
    }
    syntax
        .line_prefixes
        .iter()
        .find_map(|prefix| raw.strip_prefix(prefix))
}

fn parse_directive_body(trimmed: &str) -> Option<(DirectiveKind, RuleFilter)> {
    let (kind, filter, _) = parse_directive_body_detailed(trimmed)?;
    Some((kind, filter))
}

fn parse_directive_body_detailed(
    trimmed: &str,
) -> Option<(DirectiveKind, RuleFilter, Vec<String>)> {
    let (kind, rest) = strip_directive_keyword(trimmed)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();

    // Optional rationale begins at `--` or `—` (at start of remaining text or after whitespace).
    let rules_part = strip_rationale(rest).trim();
    if rules_part.is_empty() {
        return Some((kind, RuleFilter::All, Vec::new()));
    }

    let mut ids = BTreeSet::new();
    let mut unknown = Vec::new();
    for token in rules_part.split(|c: char| c.is_whitespace() || c == ',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(rule) = known_rule(token) {
            ids.insert(rule.id);
        } else {
            unknown.push(token.to_string());
        }
    }
    if ids.is_empty() && unknown.is_empty() {
        unknown.push(rules_part.to_string());
    }
    Some((kind, RuleFilter::Specific(ids), unknown))
}

fn strip_directive_keyword(trimmed: &str) -> Option<(DirectiveKind, &str)> {
    for (keyword, kind) in [
        (IGNORE_NEXT_LINE, DirectiveKind::NextLine),
        (IGNORE_SAME_LINE, DirectiveKind::SameLine),
    ] {
        if let Some(head) = trimmed.get(..keyword.len())
            && head.eq_ignore_ascii_case(keyword)
        {
            let rest = &trimmed[keyword.len()..];
            let valid_boundary = rest
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || c == ':');
            if valid_boundary {
                return Some((kind, rest));
            }
        }
    }
    None
}

fn strip_rationale(rest: &str) -> &str {
    let mut earliest: Option<usize> = None;
    for marker in ["--", "—"] {
        if rest.starts_with(marker) {
            return "";
        }
        for (idx, _) in rest.match_indices(marker) {
            if rest[..idx]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
            {
                earliest = Some(earliest.map_or(idx, |prev| prev.min(idx)));
                break;
            }
        }
    }
    earliest.map_or(rest, |idx| &rest[..idx])
}

fn build_suppression_map(
    source: &str,
    directives: &[ParsedDirective],
    tool_directive_lines: &BTreeSet<usize>,
    links: &AstLineLinks,
) -> BTreeMap<usize, Vec<RuleFilter>> {
    let total_lines = source.lines().count();

    // Precompute the resolved target line for every standalone next-line directive or
    // intervening tool-directive line in O(N) via a single reverse pass.
    let mut passthrough: BTreeSet<usize> = directives
        .iter()
        .filter(|d| d.kind == DirectiveKind::NextLine && d.standalone)
        .map(|d| d.line)
        .collect();
    passthrough.extend(tool_directive_lines.iter().copied());

    let mut resolved_target: HashMap<usize, usize> = HashMap::with_capacity(passthrough.len());
    for &line in passthrough.iter().rev() {
        let next = line + 1;
        let target = resolved_target.get(&next).copied().unwrap_or(next);
        resolved_target.insert(line, target);
    }

    let mut map: BTreeMap<usize, Vec<RuleFilter>> = BTreeMap::new();
    for directive in directives {
        if directive.kind == DirectiveKind::SameLine {
            map.entry(directive.line)
                .or_default()
                .push(directive.filter.clone());
            continue;
        }
        let next = directive.line + 1;
        let target = resolved_target.get(&next).copied().unwrap_or(next);
        if target > total_lines {
            continue;
        }
        map.entry(target)
            .or_default()
            .push(directive.filter.clone());
        if let Some(&decl_line) = links.prefix_to_decl.get(&target) {
            map.entry(decl_line)
                .or_default()
                .push(directive.filter.clone());
        }
    }
    map
}

/// Iterative single-pass AST walk collecting language-aware declaration prefix and
/// alternate-header line links. Never overflows the stack on deeply nested trees.
fn collect_ast_line_links(
    source: &str,
    root: Node<'_>,
    language: Language,
    syntax: &CommentSyntax,
) -> AstLineLinks {
    let mut links = AstLineLinks::default();
    let mut stack = vec![root];
    let mut cursor = root.walk();

    while let Some(node) = stack.pop() {
        match language {
            Language::Rust => collect_rust_links(node, syntax.node_kinds, &mut links),
            Language::Python => collect_python_links(node, &mut links),
            Language::Go => collect_go_links(node, source, syntax.directive_prefixes, &mut links),
            Language::Java | Language::Kotlin => collect_jvm_links(node, &mut links),
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
                collect_js_ts_links(node, syntax.node_kinds, &mut links);
            }
            Language::C | Language::Cpp => collect_c_cpp_links(node, &mut links),
            Language::CSharp => collect_csharp_links(node, &mut links),
        }
        stack.extend(node.named_children(&mut cursor));
    }
    links
}

fn record_prefix_links(
    prefix_lines: &mut Vec<usize>,
    decl_line: usize,
    out: &mut HashMap<usize, usize>,
) {
    for prefix_line in prefix_lines.drain(..) {
        if prefix_line != decl_line {
            out.insert(prefix_line, decl_line);
        }
    }
}

/// In Rust, outer `#[...]` `attribute_item` nodes are siblings before the item they
/// annotate. Map each attribute's start line to the annotated item's start line when they
/// sit on different lines with no blank line between them (so single-line `#[inline] pub fn f()`
/// never leaks into the body).
fn collect_rust_links(node: Node<'_>, comment_kinds: &[&str], links: &mut AstLineLinks) {
    if !matches!(
        node.kind(),
        "source_file" | "declaration_list" | "block" | "field_declaration_list"
    ) {
        return;
    }
    let mut pending_attr_lines: Vec<usize> = Vec::new();
    let mut last_end_row: Option<usize> = None;
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        let start_row = child.start_position().row;
        let end_row = child.end_position().row;
        if last_end_row.is_some_and(|prev_end| start_row > prev_end + 1) {
            pending_attr_lines.clear();
        }
        let kind = child.kind();
        if kind == "attribute_item" {
            pending_attr_lines.push(start_row + 1);
            last_end_row = Some(end_row);
            continue;
        }
        if comment_kinds.contains(&kind) {
            if !pending_attr_lines.is_empty() {
                last_end_row = Some(end_row);
            }
            continue;
        }
        record_prefix_links(
            &mut pending_attr_lines,
            start_row + 1,
            &mut links.prefix_to_decl,
        );
        last_end_row = None;
    }
}

/// In Python, `decorated_definition` wraps `decorator` nodes and the `definition`. Also maps
/// each function's docstring start line back to its `def` line.
fn collect_python_links(node: Node<'_>, links: &mut AstLineLinks) {
    match node.kind() {
        "decorated_definition" => collect_python_decorated_links(node, links),
        "function_definition" => collect_python_docstring_link(node, links),
        _ => {}
    }
}

fn collect_python_decorated_links(node: Node<'_>, links: &mut AstLineLinks) {
    let Some(def) = node.child_by_field_name("definition") else {
        return;
    };
    let decl_line = def.start_position().row + 1;
    let mut pending_dec_lines: Vec<usize> = Vec::new();
    let mut last_end_row: Option<usize> = None;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !child.is_named() {
            continue;
        }
        let start_row = child.start_position().row;
        let end_row = child.end_position().row;
        if last_end_row.is_some_and(|prev_end| start_row > prev_end + 1) {
            pending_dec_lines.clear();
        }
        if child.id() == def.id() {
            record_prefix_links(&mut pending_dec_lines, decl_line, &mut links.prefix_to_decl);
            break;
        }
        if child.kind() == "decorator" {
            pending_dec_lines.push(start_row + 1);
            last_end_row = Some(end_row);
        } else if child.kind() == "comment" && !pending_dec_lines.is_empty() {
            last_end_row = Some(end_row);
        }
    }
}

fn collect_python_docstring_link(node: Node<'_>, links: &mut AstLineLinks) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut bc = body.walk();
    let Some(first) = body.named_children(&mut bc).find(|n| n.kind() != "comment") else {
        return;
    };
    if first.kind() == "expression_statement"
        && let Some(str_node) = first.named_child(0)
        && str_node.kind() == "string"
    {
        links.doc_to_fn.insert(
            str_node.start_position().row + 1,
            node.start_position().row + 1,
        );
    }
}

/// In Go, `//go:` directives (and empty `//` separator lines gofmt places before them) are
/// sibling comments directly above a declaration with no blank lines between them. Trailing
/// comments on code lines never start a GoDoc run (matching `go_rules::doc_comments_by_child`).
fn collect_go_links(
    node: Node<'_>,
    source: &str,
    directive_prefixes: &[&str],
    links: &mut AstLineLinks,
) {
    if node.kind() != "source_file" {
        return;
    }
    let mut run: Vec<(usize, &str, usize)> = Vec::new();
    let mut last_code_row: Option<usize> = None;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let start_row = child.start_position().row;
        let end_row = child.end_position().row;
        let follows_run = run
            .last()
            .is_some_and(|&(_, _, prev_end)| start_row == prev_end + 1);
        if child.kind() == "comment" {
            if !follows_run {
                run.clear();
            }
            if last_code_row != Some(start_row)
                && let Some(body) = node_text(child, source).strip_prefix("//")
            {
                run.push((start_row + 1, body.trim(), end_row));
            }
            continue;
        }
        if follows_run && matches!(child.kind(), "function_declaration" | "method_declaration") {
            let decl_line = start_row + 1;
            record_go_directive_links(
                &run,
                decl_line,
                directive_prefixes,
                &mut links.prefix_to_decl,
            );
            if let Some(&(first_doc_line, _, _)) = run
                .iter()
                .find(|&&(_, body, _)| !is_suppression_comment(body))
            {
                links.doc_to_fn.insert(first_doc_line, decl_line);
            }
        }
        run.clear();
        last_code_row = Some(end_row);
    }
}

fn record_go_directive_links(
    run: &[(usize, &str, usize)],
    decl_line: usize,
    directive_prefixes: &[&str],
    out: &mut HashMap<usize, usize>,
) {
    // Bridge `//go:` directive lines (and any immediately preceding empty `//` line
    // that separates GoDoc from `//go:`), stepping cleanly across intervening tool
    // directives (`//nolint:...`) or suppression comments without bridging ordinary prose.
    let mut saw_go_directive = false;
    for &(line, body, _) in run.iter().rev() {
        if starts_with_any_ignore_case(body, &["go:"]) {
            saw_go_directive = true;
            if line != decl_line {
                out.insert(line, decl_line);
            }
            continue;
        }
        if is_suppression_comment(body) || starts_with_any_ignore_case(body, directive_prefixes) {
            if line != decl_line {
                out.insert(line, decl_line);
            }
            continue;
        }
        if saw_go_directive && body.is_empty() {
            if line != decl_line {
                out.insert(line, decl_line);
            }
            continue;
        }
        break;
    }
}

/// In Java and Kotlin, annotations belong inside the method/function AST node, so findings
/// start on the first annotation line while users may suppress on the method-header line.
fn collect_jvm_links(node: Node<'_>, links: &mut AstLineLinks) {
    if !matches!(
        node.kind(),
        "method_declaration" | "constructor_declaration" | "function_declaration"
    ) {
        return;
    }
    let start_line = node.start_position().row + 1;
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name_line = name_node.start_position().row + 1;
    if name_line != start_line {
        links
            .finding_alt_lines
            .entry(start_line)
            .or_default()
            .push(name_line);
    }
}

/// In C and C++, attributes (`[[nodiscard]]`, `__attribute__((...))`) sit inside
/// `function_definition`, and `template <...>` wraps a `function_definition` or class.
fn collect_c_cpp_links(node: Node<'_>, links: &mut AstLineLinks) {
    match node.kind() {
        "function_definition" => {
            let start_line = node.start_position().row + 1;
            if let Some(decl) = node.child_by_field_name("declarator") {
                let decl_line = decl.start_position().row + 1;
                if decl_line != start_line {
                    links
                        .finding_alt_lines
                        .entry(start_line)
                        .or_default()
                        .push(decl_line);
                }
            }
        }
        "template_declaration" => {
            let template_line = node.start_position().row + 1;
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if matches!(
                    child.kind(),
                    "function_definition" | "class_specifier" | "struct_specifier"
                ) {
                    let decl_line = child.start_position().row + 1;
                    if template_line != decl_line {
                        links.prefix_to_decl.insert(template_line, decl_line);
                    }
                    break;
                }
            }
        }
        _ => {}
    }
}

/// In C#, `[Attribute]` lists are children of the declaration node, so findings start on
/// the first attribute line while users may place a suppression directly above the header.
fn collect_csharp_links(node: Node<'_>, links: &mut AstLineLinks) {
    if !matches!(
        node.kind(),
        "method_declaration"
            | "constructor_declaration"
            | "local_function_statement"
            | "class_declaration"
            | "struct_declaration"
            | "record_declaration"
    ) {
        return;
    }
    let start_line = node.start_position().row + 1;
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name_line = name_node.start_position().row + 1;
    if name_line != start_line {
        links
            .finding_alt_lines
            .entry(start_line)
            .or_default()
            .push(name_line);
    }
}

/// In TypeScript and JavaScript, decorators may appear as children of a declaration or as
/// preceding siblings inside a `class_body`/`program`. Link each decorator's start line only
/// to its own declaration, never across sibling fields or methods.
fn collect_js_ts_links(node: Node<'_>, comment_kinds: &[&str], links: &mut AstLineLinks) {
    let kind = node.kind();
    if matches!(kind, "class_body" | "program") {
        collect_js_ts_sibling_decorators(node, comment_kinds, links);
    }
    if matches!(
        kind,
        "method_definition" | "class_declaration" | "export_statement"
    ) {
        let start_line = node.start_position().row + 1;
        let name_line = node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("declaration"))
            .map(|n| n.start_position().row + 1);
        if let Some(name_line) = name_line
            && name_line != start_line
        {
            links
                .finding_alt_lines
                .entry(start_line)
                .or_default()
                .push(name_line);
        }
    }
}

fn collect_js_ts_sibling_decorators(
    node: Node<'_>,
    comment_kinds: &[&str],
    links: &mut AstLineLinks,
) {
    let mut pending_dec_lines: Vec<usize> = Vec::new();
    let mut last_end_row: Option<usize> = None;
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        let start_row = child.start_position().row;
        let end_row = child.end_position().row;
        if last_end_row.is_some_and(|prev_end| start_row > prev_end + 1) {
            pending_dec_lines.clear();
        }
        let ck = child.kind();
        if ck == "decorator" {
            pending_dec_lines.push(start_row + 1);
            last_end_row = Some(end_row);
            continue;
        }
        if comment_kinds.contains(&ck) {
            if !pending_dec_lines.is_empty() {
                last_end_row = Some(end_row);
            }
            continue;
        }
        record_prefix_links(
            &mut pending_dec_lines,
            start_row + 1,
            &mut links.prefix_to_decl,
        );
        last_end_row = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_directive_variants_and_fails_closed_on_unknown_rules() {
        assert_eq!(
            parse_directive_body("codechisel-ignore"),
            Some((DirectiveKind::SameLine, RuleFilter::All))
        );
        assert_eq!(
            parse_directive_body("CODECHISEL-IGNORE-NEXT-LINE"),
            Some((DirectiveKind::NextLine, RuleFilter::All))
        );
        assert_eq!(
            parse_directive_body("codechisel-ignore: -- intentional"),
            Some((DirectiveKind::SameLine, RuleFilter::All))
        );
        assert_eq!(
            parse_directive_body("codechisel-ignore-next-line — em-dash reason"),
            Some((DirectiveKind::NextLine, RuleFilter::All))
        );
        assert_eq!(
            parse_directive_body(
                "codechisel-ignore-next-line expr/redundant-bool, comment/narration -- legacy"
            ),
            Some((
                DirectiveKind::NextLine,
                RuleFilter::Specific(BTreeSet::from(
                    ["expr/redundant-bool", "comment/narration",]
                ))
            ))
        );
        assert_eq!(
            parse_directive_body("codechisel-ignore expr/redundant-bool — em-dash reason"),
            Some((
                DirectiveKind::SameLine,
                RuleFilter::Specific(BTreeSet::from(["expr/redundant-bool"]))
            ))
        );
        // Unknown rule IDs never widen to `All`.
        assert_eq!(
            parse_directive_body("codechisel-ignore comment/not-a-real-rule"),
            Some((
                DirectiveKind::SameLine,
                RuleFilter::Specific(BTreeSet::new())
            ))
        );
        // Non-matching prefix boundary is not a directive.
        assert_eq!(parse_directive_body("codechisel-ignore-foo"), None);
        assert_eq!(parse_directive_body("see codechisel-ignore docs"), None);

        // Detailed parsing collects unknown/malformed tokens alongside any valid IDs.
        let (_, filter, unknown) = parse_directive_body_detailed(
            "codechisel-ignore-next-line expr/redundant-bool, typo/rule -- note",
        )
        .unwrap();
        assert_eq!(
            filter,
            RuleFilter::Specific(BTreeSet::from(["expr/redundant-bool"]))
        );
        assert_eq!(unknown, vec!["typo/rule"]);

        let (_, filter, unknown) =
            parse_directive_body_detailed("codechisel-ignore-next-line legacy branch kept")
                .unwrap();
        assert_eq!(filter, RuleFilter::Specific(BTreeSet::new()));
        assert_eq!(unknown, vec!["legacy", "branch", "kept"]);

        let (_, filter, unknown) =
            parse_directive_body_detailed("codechisel-ignore , -- empty list").unwrap();
        assert_eq!(filter, RuleFilter::Specific(BTreeSet::new()));
        assert_eq!(unknown, vec![","]);
    }
}
