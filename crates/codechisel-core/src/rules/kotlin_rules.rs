use crate::lang::{
    CommentSyntax, LanguageAdapter, field_text, find_declaration_line, node_text, normalize_sig,
    signature_text, signature_text_until,
};
use crate::model::{ExportSignature, Finding, Language, Span, UtilitySymbol};
use crate::rules::{
    JVM_DIRECTIVE_PREFIXES, NestingKinds, bool_literal_compare, check_deep_nesting,
    check_reinvented_util, empty_catch, has_descendant_kind, has_same_line_trailing_comment,
    identical_branches, is_fail_callee, jvm_doc_prose, nodes_structurally_equal,
    non_comment_named_children, noop_try_catch, parroting_doc, parrots_signature, redundant_else,
    safe_fix, single_use_return_temp, span_covering, unreachable_code, utility_map,
    would_merge_adjacent_token,
};
use std::collections::HashMap;
use tree_sitter::Node;

const COMMENTS: &[&str] = &["line_comment", "block_comment"];

const KOTLIN_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: COMMENTS,
    line_prefixes: &["//"],
    block_delimiters: Some(("/*", "*/")),
    block_line_prefix: Some("*"),
    doc_prefixes: &["/**"],
    directive_prefixes: JVM_DIRECTIVE_PREFIXES,
    verbatim_markers: &[],
};

const KOTLIN_NESTING: NestingKinds = NestingKinds {
    nesting: &[
        "if_expression",
        "for_statement",
        "while_statement",
        "do_while_statement",
        "when_expression",
        "try_expression",
    ],
    if_kind: "if_expression",
    // Trailing lambdas (`forEach { ... }`, `apply { ... }`) read as nested control flow of
    // the enclosing function, so only real function boundaries stop the measurement.
    functions: &[
        "function_declaration",
        "anonymous_function",
        "class_body",
        "object_literal",
    ],
};

/// Nodes whose statements are children without a `block` wrapper.
const STATEMENT_LISTS: &[&str] = &["block", "lambda_literal", "source_file"];

/// Parents of a `block` whose value is always discarded, so an `if` that ends the block
/// is still only a statement.
const UNIT_BLOCK_PARENTS: &[&str] = &[
    "function_body",
    "for_statement",
    "while_statement",
    "do_while_statement",
    "anonymous_initializer",
    "secondary_constructor",
    "finally_block",
];

const REDUNDANT_BOOL_RATIONALE: &str = "Comparison, logical, and type-check operators always yield a non-null `Boolean`, so returning the condition is identical to returning the literals, including after boxing.";

const BOOL_LITERAL_COMPARE_RATIONALE: &str = "Comparison, logical, and type-check operators always yield a non-null `Boolean`, so comparing against `true` or `false` is redundant.";

const UNREACHABLE_SKIP_KINDS: &[&str] = &[
    "function_declaration",
    "class_declaration",
    "object_declaration",
    "type_alias",
];

pub struct KotlinAdapter;

impl LanguageAdapter for KotlinAdapter {
    fn language(&self) -> Language {
        Language::Kotlin
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        tree_sitter_kotlin_ng::LANGUAGE.into()
    }

    fn comment_syntax(&self) -> CommentSyntax {
        KOTLIN_COMMENTS
    }

    fn extract_public_exports(&self, source: &str, root: Node<'_>) -> Vec<ExportSignature> {
        let mut exports = Vec::new();
        collect_exports(source, root, &mut exports);
        exports
    }

    fn check_rules(
        &self,
        file: &str,
        source: &str,
        root: Node<'_>,
        existing_utils: &[UtilitySymbol],
        findings: &mut Vec<Finding>,
    ) {
        check_kotlin(file, source, root, existing_utils, findings);
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["function_declaration"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["fun"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_declaration_line(source, "fun", name)
    }
}

/// Where an expression sits, carried down the walk because `parent()` lookups are
/// quadratic on long `else if` chains.
#[derive(Clone, Copy)]
enum Slot {
    /// Element of a statement list. `value_unused` is false for the last statement of a
    /// lambda or of a block whose value flows somewhere.
    Statement {
        value_unused: bool,
    },
    /// Branch after `else`; inherits whether the chain head's value is unused.
    ElseBranch {
        head_value_unused: bool,
    },
    /// A `block` whose value is always discarded.
    UnitBlock,
    Other,
}

impl Slot {
    /// `if` without `else` is only legal where its value is never used, so the empty
    /// branch may only go when the whole chain is a plain statement.
    fn allows_empty_else_removal(self) -> bool {
        match self {
            Slot::Statement { value_unused } => value_unused,
            Slot::ElseBranch { head_value_unused } => head_value_unused,
            Slot::UnitBlock | Slot::Other => false,
        }
    }
}

/// `if (cond) consequence else alternative`; the grammar only names the condition.
struct IfParts<'a> {
    cond: Node<'a>,
    cons: Option<Node<'a>>,
    alt: Option<Node<'a>>,
}

fn if_parts(node: Node<'_>) -> Option<IfParts<'_>> {
    let cond = node.child_by_field_name("condition")?;
    let mut parts = IfParts {
        cond,
        cons: None,
        alt: None,
    };
    let mut after_else = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.start_byte() < cond.end_byte() || COMMENTS.contains(&child.kind()) {
            continue;
        }
        if !child.is_named() {
            after_else |= child.kind() == "else";
            continue;
        }
        if after_else {
            parts.alt = Some(child);
            break;
        }
        parts.cons.get_or_insert(child);
    }
    Some(parts)
}

fn check_kotlin(
    file: &str,
    source: &str,
    root: Node<'_>,
    existing_utils: &[UtilitySymbol],
    findings: &mut Vec<Finding>,
) {
    let util_map = utility_map(existing_utils, file);
    // The flag tells functions callable without an instance from class members.
    let mut stack = vec![(root, "", Slot::Other, true)];
    while let Some((node, parent_kind, slot, static_scope)) = stack.pop() {
        let kind = node.kind();
        let parts = (kind == "if_expression").then(|| if_parts(node)).flatten();
        if let Some(parts) = &parts {
            if slot.allows_empty_else_removal() {
                check_empty_else(file, source, parts, findings);
            }
            let identical = !matches!(slot, Slot::ElseBranch { .. })
                && check_identical_branches(file, source, node, parts, findings);
            if matches!(slot, Slot::Statement { .. }) {
                check_redundant_bool_if(file, source, node, parts, findings);
            }
            // Only a discarded `if` may lose its `else`; a value-producing one needs it.
            if matches!(slot, Slot::Statement { value_unused: true }) && !identical {
                check_redundant_else(file, source, parts, findings);
            }
        }
        match kind {
            "binary_expression" => {
                check_bool_literal_compare(file, source, node, parent_kind, findings);
            }
            "try_expression" => {
                check_noop_try_catch(file, source, node, findings);
                check_empty_catch(file, source, node, findings);
            }
            "function_declaration" => {
                check_function(file, source, node, static_scope, &util_map, findings);
            }
            _ => {}
        }
        if matches!(kind, "block" | "lambda_literal") {
            check_unreachable_code(file, source, node, findings);
        }
        if STATEMENT_LISTS.contains(&kind) {
            check_statement_pairs(file, source, node, findings);
        }
        if matches!(kind, "source_file" | "class_body" | "enum_class_body") {
            check_member_docs(file, source, node, findings);
        }

        let child_static_scope = match kind {
            "source_file" | "object_declaration" | "companion_object" => true,
            "class_declaration" | "object_literal" => false,
            _ => static_scope,
        };
        let unit_context = match kind {
            "if_expression" => slot.allows_empty_else_removal(),
            "try_expression" | "when_expression" => {
                matches!(slot, Slot::Statement { value_unused: true })
            }
            "catch_block" | "when_entry" => matches!(slot, Slot::UnitBlock),
            _ => false,
        };
        let children = non_comment_named_children(node, COMMENTS);
        let first = stack.len();
        for (idx, &child) in children.iter().enumerate() {
            let is_last = idx + 1 == children.len();
            let is_else_if = parts
                .as_ref()
                .and_then(|p| p.alt)
                .is_some_and(|alt| alt.id() == child.id() && child.kind() == "if_expression");
            let child_slot = if is_else_if {
                Slot::ElseBranch {
                    head_value_unused: slot.allows_empty_else_removal(),
                }
            } else if STATEMENT_LISTS.contains(&kind) {
                Slot::Statement {
                    value_unused: !is_last || matches!(slot, Slot::UnitBlock),
                }
            } else if (child.kind() == "block"
                && (UNIT_BLOCK_PARENTS.contains(&kind) || unit_context))
                || (unit_context && matches!(child.kind(), "catch_block" | "when_entry"))
            {
                Slot::UnitBlock
            } else {
                Slot::Other
            };
            stack.push((child, kind, child_slot, child_static_scope));
        }
        stack[first..].reverse();
    }
}

fn check_function(
    file: &str,
    source: &str,
    node: Node<'_>,
    static_scope: bool,
    util_map: &HashMap<&str, &UtilitySymbol>,
    findings: &mut Vec<Finding>,
) {
    let Some(name) = field_text(node, "name", source) else {
        return;
    };
    if let Some(body) = child_of_kind(node, "function_body") {
        check_deep_nesting(file, node, &name, body, &KOTLIN_NESTING, findings);
    }
    // Instance methods belong to their type, and `override`, `expect`, and `actual` functions
    // are bound to a matching declaration, so none can be replaced by a shared helper.
    let bound_to_contract = ["override", "expect", "actual"]
        .iter()
        .any(|keyword| has_modifier(node, source, keyword));
    if static_scope && !bound_to_contract {
        check_reinvented_util(file, node, &name, util_map, findings);
    }
}

fn child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find(|c| c.kind() == kind)
}

fn has_modifier(decl: Node<'_>, source: &str, keyword: &str) -> bool {
    let Some(modifiers) = child_of_kind(decl, "modifiers") else {
        return false;
    };
    let mut cursor = modifiers.walk();
    modifiers
        .named_children(&mut cursor)
        .filter(|m| m.kind() != "annotation")
        .any(|m| node_text(m, source).trim() == keyword)
}

fn is_bool_literal(node: Node<'_>, source: &str) -> Option<bool> {
    if !matches!(node.kind(), "identifier" | "boolean_literal") {
        return None;
    }
    match node_text(node, source) {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn unwrap_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        let Some(inner) = node.named_child(0) else {
            break;
        };
        node = inner;
    }
    node
}

/// Only operators whose result is always a non-null `Boolean` qualify. A bare property
/// or call could have the platform type `Boolean!` from Java, which `return flag` would
/// pass through as null to a nullable or `Any` return type.
fn is_provable_bool(cond: Node<'_>, source: &str) -> bool {
    let node = unwrap_parens(cond);
    let operator_of = |n: Node<'_>| {
        n.child_by_field_name("operator")
            .map(|op| node_text(op, source))
    };
    match node.kind() {
        "is_expression" => true,
        // tree-sitter-kotlin-ng parses the generic call `read<Boolean>("k")` as
        // `(read < Boolean) > ("k")`. Kotlin comparisons do not chain, so that shape is
        // always a call and its result may be a nullable or platform `Boolean`.
        "binary_expression"
            if operator_of(node) == Some(">")
                && node.child_by_field_name("left").is_some_and(|left| {
                    left.kind() == "binary_expression" && operator_of(left) == Some("<")
                }) =>
        {
            false
        }
        "binary_expression" => matches!(
            operator_of(node),
            Some("==" | "!=" | "===" | "!==" | "<" | "<=" | ">" | ">=" | "&&" | "||")
        ),
        "unary_expression" => operator_of(node) == Some("!"),
        _ => is_bool_literal(node, source).is_some(),
    }
}

/// Strictly boolean expression in arbitrary expression context. Unlike `if (!x)`, where
/// Kotlin requires the condition to be non-null `Boolean`, a standalone `!box` can invoke an
/// overloaded `operator fun not()` returning `Boolean?` or `Any`, so `!` only passes when its
/// operand is itself strictly `Boolean`.
fn is_strictly_bool(root: Node<'_>, source: &str) -> bool {
    let operator_of = |n: Node<'_>| {
        n.child_by_field_name("operator")
            .map(|op| node_text(op, source))
    };
    let mut stack = vec![root];
    while let Some(raw) = stack.pop() {
        let node = unwrap_parens(raw);
        match node.kind() {
            "is_expression" => {}
            // tree-sitter-kotlin-ng parses the generic call `read<Boolean>("k")` as
            // `(read < Boolean) > ("k")`.
            "binary_expression"
                if operator_of(node) == Some(">")
                    && node.child_by_field_name("left").is_some_and(|left| {
                        left.kind() == "binary_expression" && operator_of(left) == Some("<")
                    }) =>
            {
                return false;
            }
            "binary_expression" => {
                if !matches!(
                    operator_of(node),
                    Some("==" | "!=" | "===" | "!==" | "<" | "<=" | ">" | ">=" | "&&" | "||")
                ) {
                    return false;
                }
            }
            "unary_expression" if operator_of(node) == Some("!") => {
                let Some(arg) = node.child_by_field_name("argument") else {
                    return false;
                };
                stack.push(arg);
            }
            _ if is_bool_literal(node, source).is_some() => {}
            _ => return false,
        }
    }
    true
}

/// Tier 1 Safe: simplify `(a > b) == true` / `(a > b) != false` when the non-literal
/// operand is provably a non-null `Boolean`. Skips `===`/`!==`, bare identifiers/properties/calls
/// (idiomatic `flag == true` for `Boolean?`), overloaded `!box`, and generic calls parsed as
/// `a < b > c`.
fn check_bool_literal_compare(
    file: &str,
    source: &str,
    node: Node<'_>,
    parent_kind: &str,
    findings: &mut Vec<Finding>,
) {
    if node.start_position().row != node.end_position().row || has_descendant_kind(node, COMMENTS) {
        return;
    }
    let (Some(left), Some(op_node), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("operator"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    let op = node_text(op_node, source);
    if !matches!(op, "==" | "!=") {
        return;
    }
    let (lit_val, other) = match (
        is_bool_literal(left, source),
        is_bool_literal(right, source),
    ) {
        (Some(_), Some(_)) => return,
        (Some(val), None) => (val, right),
        (None, Some(val)) => (val, left),
        (None, None) => return,
    };
    let inner = unwrap_parens(other);
    if is_bool_literal(inner, source).is_some() || !is_strictly_bool(inner, source) {
        return;
    }
    let keep_positive = (op == "==" && lit_val) || (op == "!=" && !lit_val);
    let inner_text = node_text(inner, source).trim();
    let mut replacement = if !keep_positive {
        format!("!({inner_text})")
    } else if matches!(
        parent_kind,
        "parenthesized_expression"
            | "return_expression"
            | "function_body"
            | "property_declaration"
            | "assignment"
            | "value_argument"
            | "if_expression"
            | "while_statement"
    ) {
        inner_text.to_string()
    } else {
        format!("({inner_text})")
    };
    if would_merge_adjacent_token(source, node, &replacement) {
        replacement = format!("({replacement})");
    }
    findings.push(bool_literal_compare(
        file,
        node,
        replacement,
        BOOL_LITERAL_COMPARE_RATIONALE,
    ));
}

/// `return true` without a label, so it leaves the same function as `return <cond>`.
fn return_bool(stmt: Node<'_>, source: &str) -> Option<bool> {
    if stmt.kind() != "return_expression"
        || stmt.child_by_field_name("label").is_some()
        || stmt.named_child_count() != 1
    {
        return None;
    }
    is_bool_literal(stmt.named_child(0)?, source)
}

fn branch_return_bool(branch: Node<'_>, source: &str) -> Option<bool> {
    if branch.kind() != "block" {
        return return_bool(branch, source);
    }
    match non_comment_named_children(branch, COMMENTS)[..] {
        [stmt] => return_bool(stmt, source),
        _ => None,
    }
}

fn bool_return(source: &str, cond: Node<'_>, value: bool) -> Option<String> {
    if !is_provable_bool(cond, source) {
        return None;
    }
    let text = node_text(unwrap_parens(cond), source).trim();
    if text.contains(['\n', '\r']) {
        return None;
    }
    Some(if value {
        format!("return {text}")
    } else {
        format!("return !({text})")
    })
}

/// Tier 1 Safe: `if (<cond>) { return true } else { return false }` becomes
/// `return <cond>`. Both forms have type `Nothing`, so any statement position is fine;
/// `else if` members, labeled returns, comments, and multi-line conditions are skipped.
fn check_redundant_bool_if(
    file: &str,
    source: &str,
    node: Node<'_>,
    parts: &IfParts<'_>,
    findings: &mut Vec<Finding>,
) {
    let (Some(cons), Some(alt)) = (parts.cons, parts.alt) else {
        return;
    };
    let (Some(then_bool), Some(else_bool)) = (
        branch_return_bool(cons, source),
        branch_return_bool(alt, source),
    ) else {
        return;
    };
    if then_bool == else_bool || has_descendant_kind(node, COMMENTS) {
        return;
    }
    let Some(replacement) = bool_return(source, parts.cond, then_bool) else {
        return;
    };
    findings.push(safe_fix(
        "expr/redundant-bool",
        file,
        Span::from_node(node),
        (node.start_byte(), node.end_byte()),
        replacement.clone(),
        format!("Simplify redundant boolean if/else to `{replacement}`."),
        REDUNDANT_BOOL_RATIONALE,
    ));
}

/// Tier 1 Safe: drop an empty `else {}` after a braced branch when the `if` is a plain
/// statement. A braced consequence keeps the next line from joining the `if`.
fn check_empty_else(file: &str, source: &str, parts: &IfParts<'_>, findings: &mut Vec<Finding>) {
    let (Some(cons), Some(alt)) = (parts.cons, parts.alt) else {
        return;
    };
    if cons.kind() != "block" || alt.kind() != "block" || alt.named_child_count() > 0 {
        return;
    }
    let gap_has_comment = source
        .get(cons.end_byte()..alt.start_byte())
        .is_none_or(|gap| gap.contains("//") || gap.contains("/*"));
    if gap_has_comment {
        return;
    }
    findings.push(safe_fix(
        "syntax/empty-block",
        file,
        Span::from_node(alt),
        (cons.end_byte(), alt.end_byte()),
        String::new(),
        "Remove empty `else {}` block.".to_string(),
        "An empty else branch has no runtime effect.",
    ));
}

/// Adjacent statement pairs: `if (c) return true` + `return false` (Tier 1) and
/// `val x = expr` + `return x` (Tier 2).
fn check_statement_pairs(file: &str, source: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    let stmts = non_comment_named_children(list, COMMENTS);
    let mut in_guard_ladder = false;
    for pair in stmts.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        match first.kind() {
            "if_expression" if !in_guard_ladder => {
                check_redundant_bool_tail(file, source, first, second, findings);
            }
            "property_declaration" => check_return_temp(file, source, first, second, findings),
            _ => {}
        }
        in_guard_ladder = match first.kind() {
            "property_declaration" => in_guard_ladder,
            _ => is_bool_guard(first, source),
        };
    }
}

/// A guard ladder (`equals()`, multi-step predicates) reads best with every rung alike, so
/// its last `if`/`return` pair is left alone. A ladder starts at a boolean guard and continues
/// through further guards and local declarations (such as casts) between them; any other statement ends it.
fn is_bool_guard(stmt: Node<'_>, source: &str) -> bool {
    stmt.kind() == "if_expression"
        && if_parts(stmt).is_some_and(|parts| {
            parts.alt.is_none()
                && parts
                    .cons
                    .is_some_and(|cons| branch_return_bool(cons, source).is_some())
        })
}

fn check_redundant_bool_tail(
    file: &str,
    source: &str,
    if_expr: Node<'_>,
    ret: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    let Some(parts) = if_parts(if_expr) else {
        return;
    };
    let Some(cons) = parts.cons.filter(|_| parts.alt.is_none()) else {
        return;
    };
    let (Some(then_bool), Some(after_bool)) =
        (branch_return_bool(cons, source), return_bool(ret, source))
    else {
        return;
    };
    if then_bool == after_bool || has_descendant_kind(if_expr, COMMENTS) {
        return;
    }
    // The merged rewrite deletes everything between the two statements.
    let gap_is_blank = source
        .get(if_expr.end_byte()..ret.start_byte())
        .is_some_and(|gap| gap.chars().all(|c| c.is_whitespace() || c == ';'));
    if !gap_is_blank {
        return;
    }
    let Some(replacement) = bool_return(source, parts.cond, then_bool) else {
        return;
    };
    findings.push(safe_fix(
        "expr/redundant-bool",
        file,
        span_covering(if_expr, ret),
        (if_expr.start_byte(), ret.end_byte()),
        replacement.clone(),
        format!("Simplify redundant boolean if/return to `{replacement}`."),
        REDUNDANT_BOOL_RATIONALE,
    ));
}

/// Tier 2 Diagnostic: `val x = expr` directly followed by `return x`.
fn check_return_temp(
    file: &str,
    source: &str,
    decl: Node<'_>,
    ret: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    if ret.kind() != "return_expression"
        || ret.child_by_field_name("label").is_some()
        || child_of_kind(decl, "property_delegate").is_some()
    {
        return;
    }
    let mut cursor = decl.walk();
    let has_initializer = decl.children(&mut cursor).any(|c| c.kind() == "=");
    let name = child_of_kind(decl, "variable_declaration").and_then(|v| v.named_child(0));
    let (Some(name), Some(returned)) = (name, ret.named_child(0)) else {
        return;
    };
    let name = node_text(name, source);
    if has_initializer && returned.kind() == "identifier" && node_text(returned, source) == name {
        findings.push(single_use_return_temp(file, decl, name));
    }
}

/// Tier 2 Diagnostic: `try { ... } catch (e: E) { throw e }` with a single catch and no
/// `finally`. `try` is an expression, so unwrapping by hand may change its value.
fn check_noop_try_catch(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if child_of_kind(node, "finally_block").is_some() {
        return;
    }
    let mut cursor = node.walk();
    let catches: Vec<Node<'_>> = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "catch_block")
        .collect();
    let [catch] = catches[..] else {
        return;
    };
    let (Some(param), Some(body)) = (
        child_of_kind(catch, "identifier"),
        child_of_kind(catch, "block"),
    ) else {
        return;
    };
    if has_descendant_kind(body, COMMENTS) {
        return;
    }
    let [throw] = non_comment_named_children(body, COMMENTS)[..] else {
        return;
    };
    let rethrows_param = throw.kind() == "throw_expression"
        && throw.named_child(0).is_some_and(|thrown| {
            thrown.kind() == "identifier" && node_text(thrown, source) == node_text(param, source)
        });
    if rethrows_param {
        findings.push(noop_try_catch(file, node));
    }
}

fn try_ends_with_fail(try_node: Node<'_>, source: &str) -> bool {
    let Some(body) = child_of_kind(try_node, "block") else {
        return false;
    };
    let stmts = non_comment_named_children(body, COMMENTS);
    let Some(call) = stmts.last().filter(|s| s.kind() == "call_expression") else {
        return false;
    };
    call.named_child(0)
        .is_some_and(|callee| is_fail_callee(node_text(callee, source)))
}

/// Tier 2 Diagnostic: `catch (e: E) {}` with no statements and no comment. `finally`
/// blocks and `try { ... fail(...) } catch` expected-exception tests are never inspected.
fn check_empty_catch(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if try_ends_with_fail(node, source) {
        return;
    }
    let mut cursor = node.walk();
    let silent = node.named_children(&mut cursor).filter(|clause| {
        clause.kind() == "catch_block"
            && !has_descendant_kind(*clause, COMMENTS)
            && !has_same_line_trailing_comment(source, clause.end_byte(), &["//", "/*"])
            && child_of_kind(*clause, "block")
                .is_some_and(|body| non_comment_named_children(body, COMMENTS).is_empty())
    });
    for catch in silent {
        findings.push(empty_catch(file, catch));
    }
}

/// A lone nested construct still earns a flatter `else`; any other single statement
/// reads as a symmetric two-way branch and is left alone.
const CONTROL_KINDS: &[&str] = &[
    "if_expression",
    "for_statement",
    "while_statement",
    "do_while_statement",
    "when_expression",
    "try_expression",
];

/// tree-sitter-kotlin-ng parses bare `break` and `continue` as identifiers.
fn is_exit(stmt: Node<'_>, source: &str) -> bool {
    match stmt.kind() {
        "return_expression"
        | "throw_expression"
        | "jump_expression"
        | "break_expression"
        | "continue_expression" => true,
        "identifier" => matches!(node_text(stmt, source), "break" | "continue"),
        _ => false,
    }
}

/// Statements of a braced block, or the braceless expression itself.
fn branch_statements(branch: Node<'_>) -> Vec<Node<'_>> {
    if branch.kind() == "block" {
        non_comment_named_children(branch, COMMENTS)
    } else {
        vec![branch]
    }
}

/// Tier 2 Diagnostic: report the first unreachable executable statement directly after an
/// unconditional exit in a block or lambda literal.
fn check_unreachable_code(file: &str, source: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    let mut exited = false;
    for stmt in non_comment_named_children(list, COMMENTS) {
        if exited && !UNREACHABLE_SKIP_KINDS.contains(&stmt.kind()) {
            findings.push(unreachable_code(file, stmt));
            return;
        }
        if is_exit(stmt, source) {
            exited = true;
        }
    }
}

/// Tier 2 Diagnostic: standalone two-way `if`/`else` whose branches execute identical code.
/// Skips `else if` chains, empty branches, and branches containing comments.
fn check_identical_branches(
    file: &str,
    source: &str,
    node: Node<'_>,
    parts: &IfParts<'_>,
    findings: &mut Vec<Finding>,
) -> bool {
    let (Some(cons), Some(alt)) = (parts.cons, parts.alt) else {
        return false;
    };
    if alt.kind() == "if_expression" {
        return false;
    }
    let cons_stmts = branch_statements(cons);
    let alt_stmts = branch_statements(alt);
    if !nodes_structurally_equal(&cons_stmts, &alt_stmts, source, COMMENTS)
        || has_descendant_kind(cons, COMMENTS)
        || has_descendant_kind(alt, COMMENTS)
    {
        return false;
    }
    findings.push(identical_branches(file, node));
    true
}

/// Tier 2 Diagnostic: `if (c) { ...; return } else { <2+ statements or nested control> }`
/// where the `if` is a discarded statement. `else if` chains and braceless `else` bodies
/// are skipped.
fn check_redundant_else(
    file: &str,
    source: &str,
    parts: &IfParts<'_>,
    findings: &mut Vec<Finding>,
) {
    let (Some(cons), Some(alt)) = (parts.cons, parts.alt) else {
        return;
    };
    if alt.kind() != "block" {
        return;
    }
    let exits = branch_statements(cons)
        .last()
        .is_some_and(|last| is_exit(*last, source));
    if !exits {
        return;
    }
    let nontrivial = match non_comment_named_children(alt, COMMENTS)[..] {
        [] => false,
        [only] => CONTROL_KINDS.contains(&only.kind()),
        _ => true,
    };
    if nontrivial {
        findings.push(redundant_else(file, alt));
    }
}

/// Tier 2 Diagnostic: KDoc on a function that only restates its signature.
fn check_member_docs(file: &str, source: &str, body: Node<'_>, findings: &mut Vec<Finding>) {
    let mut cursor = body.walk();
    let mut previous: Option<Node<'_>> = None;
    for member in body.named_children(&mut cursor) {
        let doc = previous.replace(member);
        if member.kind() != "function_declaration" {
            continue;
        }
        let Some(doc) = doc.filter(|d| d.kind() == "block_comment") else {
            continue;
        };
        let (Some(prose), Some(name)) = (
            jvm_doc_prose(node_text(doc, source)),
            field_text(member, "name", source),
        ) else {
            continue;
        };
        let params = param_names(member, source);
        if parrots_signature(&prose, &name, &params) {
            findings.push(parroting_doc(file, Span::from_node(doc), &name));
        }
    }
}

fn param_names(decl: Node<'_>, source: &str) -> Vec<String> {
    let Some(params) = child_of_kind(decl, "function_value_parameters") else {
        return Vec::new();
    };
    let mut cursor = params.walk();
    params
        .named_children(&mut cursor)
        .filter(|p| p.kind() == "parameter")
        .filter_map(|p| child_of_kind(p, "identifier"))
        .map(|name| node_text(name, source).to_string())
        .collect()
}

fn is_visible(decl: Node<'_>, source: &str) -> bool {
    let Some(modifiers) = child_of_kind(decl, "modifiers") else {
        return true;
    };
    let mut cursor = modifiers.walk();
    !modifiers
        .named_children(&mut cursor)
        .filter(|m| m.kind() == "visibility_modifier")
        .any(|m| matches!(node_text(m, source).trim(), "private" | "internal"))
}

fn has_keyword(node: Node<'_>, keyword: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|c| !c.is_named() && c.kind() == keyword)
}

/// Declarations without `private` or `internal`. Top-level and `object` functions are
/// kind `fun` so the utility index can offer them; class members are `method`.
/// Signatures stop where a body starts, so cleanups inside bodies never read as API changes.
/// Nested class bodies are queued rather than recursed into, so deep nesting cannot
/// overflow the stack.
fn collect_exports(source: &str, root: Node<'_>, out: &mut Vec<ExportSignature>) {
    let mut pending = vec![(root, String::new(), true)];
    while let Some((container, owner, static_scope)) = pending.pop() {
        collect_body_exports(source, container, &owner, static_scope, &mut pending, out);
    }
}

fn collect_body_exports<'a>(
    source: &str,
    container: Node<'a>,
    owner: &str,
    static_scope: bool,
    pending: &mut Vec<(Node<'a>, String, bool)>,
    out: &mut Vec<ExportSignature>,
) {
    let mut cursor = container.walk();
    for decl in container.named_children(&mut cursor) {
        let kind = decl.kind();
        if kind == "enum_entry" {
            if let Some(name) = child_of_kind(decl, "identifier") {
                let name = node_text(name, source).to_string();
                out.push(ExportSignature {
                    kind: "enum entry".to_string(),
                    signature: format!("{owner}.{name}"),
                    name,
                });
            }
            continue;
        }
        if !is_visible(decl, source) {
            continue;
        }
        match kind {
            "function_declaration" => {
                let name = field_text(decl, "name", source).unwrap_or_default();
                let end = child_of_kind(decl, "function_body")
                    .map_or(decl.end_byte(), |b| b.start_byte());
                let mut signature = signature_text_until(decl, end, source, COMMENTS);
                if !owner.is_empty() {
                    signature = format!("{owner}: {signature}");
                }
                out.push(ExportSignature {
                    kind: if static_scope { "fun" } else { "method" }.to_string(),
                    name,
                    signature,
                });
            }
            "class_declaration" | "object_declaration" | "companion_object" => {
                let name = field_text(decl, "name", source).unwrap_or_else(|| "Companion".into());
                let qualified = if owner.is_empty() {
                    name
                } else {
                    format!("{owner}.{name}")
                };
                let body = child_of_kind(decl, "class_body")
                    .or_else(|| child_of_kind(decl, "enum_class_body"));
                let end = body.map_or(decl.end_byte(), |b| b.start_byte());
                let decl_kind = match kind {
                    "class_declaration" if has_keyword(decl, "interface") => "interface",
                    "class_declaration" => "class",
                    _ => "object",
                };
                out.push(ExportSignature {
                    kind: decl_kind.to_string(),
                    name: qualified.clone(),
                    signature: signature_text_until(decl, end, source, COMMENTS),
                });
                if let Some(body) = body {
                    pending.push((body, qualified, decl_kind == "object"));
                }
            }
            "type_alias" => {
                let name = field_text(decl, "type", source).unwrap_or_default();
                out.push(ExportSignature {
                    kind: "typealias".to_string(),
                    name,
                    signature: normalize_sig(&signature_text(decl, source, COMMENTS)),
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::analyze_source_snippet;
    use crate::lang::{extract_public_exports, parse_source};
    use crate::model::{Finding, Language};
    use crate::rewrite::apply_non_overlapping_edits;

    fn findings(src: &str) -> Vec<Finding> {
        let parsed = parse_source(src, Language::Kotlin).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet("src/App.kt", src, Language::Kotlin).unwrap()
    }

    fn rules(src: &str) -> Vec<String> {
        findings(src).into_iter().map(|f| f.rule_id).collect()
    }

    fn cleaned(src: &str) -> String {
        let edits: Vec<_> = findings(src).into_iter().filter_map(|f| f.edit).collect();
        let (out, _) = apply_non_overlapping_edits(src, &edits);
        let reparsed = parse_source(&out, Language::Kotlin).unwrap();
        assert_eq!(
            reparsed.parse_errors, 0,
            "cleaned output must parse:\n{out}"
        );
        out
    }

    #[test]
    fn generic_calls_are_not_provable_booleans() {
        // tree-sitter-kotlin-ng reads `read<Boolean>("debug")` as `(read < Boolean) > ("debug")`.
        let src = "\
fun debugFlag(): Any? {
    if (read<Boolean>(\"debug\")) return true else return false
}

fun tail(x: Any): Any {
    if (isA<String>(x)) return true
    return false
}

fun lambda(): Any {
    if (enabled<Feature> { it.on }) return true else return false
}
";
        assert!(
            !rules(src).contains(&"expr/redundant-bool".to_string()),
            "{:?}",
            findings(src)
        );
        let out = cleaned(
            "fun f(a: Int, b: Int, c: Int): Boolean {\n    if (a < b && b > c) return true else return false\n}\n",
        );
        assert!(out.contains("return a < b && b > c"), "{out}");
    }

    #[test]
    fn deeply_nested_classes_do_not_overflow_the_stack() {
        let depth = 5_000;
        let src = format!(
            "{}fun f(x: Int): Boolean {{ if (x > 0) return true else return false }}\n{}",
            (0..depth)
                .map(|i| format!("class C{i} {{\n"))
                .collect::<String>(),
            "}\n".repeat(depth)
        );
        let parsed = parse_source(&src, Language::Kotlin).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let exports = extract_public_exports(&src, &parsed.tree, Language::Kotlin);
        assert_eq!(exports.len(), depth + 1);
        assert!(rules(&src).contains(&"expr/redundant-bool".to_string()));
    }

    #[test]
    fn rewrites_provable_boolean_returns() {
        let src = "\
fun a(x: Int, y: Int): Boolean {
    if (x > y && y != 0) {
        return true
    } else {
        return false
    }
}

fun b(o: Any): Any {
    if (o is String) return false
    return true
}

fun c(f: Boolean): Boolean {
    if (!f) return true else return false
}
";
        let out = cleaned(src);
        assert!(out.contains("    return x > y && y != 0\n}"), "{out}");
        assert!(out.contains("    return !(o is String)\n}"), "{out}");
        assert!(out.contains("    return !f\n}"), "{out}");
        assert!(
            findings(&out).is_empty(),
            "second pass must be clean:\n{out}"
        );
    }

    #[test]
    fn guard_ladders_keep_their_last_rung() {
        let src = "\
class P(val a: Int, val b: Int) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is P) return false
        if (a != other.a) return false
        // compared last because it is the slowest
        if (b != other.b) return false
        return true
    }
}

fun braced(a: Int, b: Int): Boolean {
    if (a < 0) {
        return true
    }
    if (b > 0) {
        return true
    }
    return false
}
";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn locals_between_guards_continue_the_ladder() {
        let src = "\
class Foo(val a: Int) {
    override fun equals(other: Any?): Boolean {
        if (other !is Foo) return false
        val o = other as Foo
        if (a != o.a) return false
        return true
    }
}
";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn unrelated_work_ends_the_ladder() {
        for work in [
            "    println(a)\n",
            "    println(a)\n    val b = a\n",
            "    for (i in 0..a) println(i)\n",
            "    if (a < 5) println(a)\n",
        ] {
            let body = |tail: &str| {
                format!(
                    "fun f(a: Int): Boolean {{\n    if (a < 0) return false\n{work}    {tail}\n}}\n"
                )
            };
            assert_eq!(
                cleaned(&body("if (a == 3) return true\n    return false")),
                body("return a == 3")
            );
        }
    }

    #[test]
    fn only_a_preceding_boolean_guard_protects_the_tail() {
        for before in [
            "",
            "    println(a)\n",
            "    if (a < 0) println(a)\n",
            "    if (a < 0) throw IllegalArgumentException()\n",
            "    if (a < 0) return false else println(a)\n",
        ] {
            let src = format!(
                "fun f(a: Int): Boolean {{\n{before}    if (a == 3) return true\n    return false\n}}\n"
            );
            assert_eq!(
                cleaned(&src),
                format!("fun f(a: Int): Boolean {{\n{before}    return a == 3\n}}\n")
            );
        }
    }

    #[test]
    fn keeps_boolean_branches_that_are_not_provable() {
        let cases = [
            // A Java getter may return a nullable platform `Boolean!`.
            "fun f(o: java.util.concurrent.atomic.AtomicBoolean): Any? {\n    if (o.get()) {\n        return true\n    } else {\n        return false\n    }\n}\n",
            // A labeled return leaves the lambda, not the function.
            "fun f(xs: List<Int>): Boolean = xs.any {\n    if (it > 0) return@any true else return@any false\n}\n",
            "fun f(x: Int): Boolean {\n    if (x > 0) {\n        // positive inputs are always accepted\n        return true\n    } else {\n        return false\n    }\n}\n",
            "fun f(x: Int): Boolean {\n    if (x > 0) {\n        return true\n    } else if (x < -5) {\n        return true\n    } else {\n        return false\n    }\n}\n",
            "fun f(x: Int, xs: List<Int>): Boolean {\n    if (x in xs) return true\n    return false\n}\n",
        ];
        for src in cases {
            assert!(
                !rules(src).contains(&"expr/redundant-bool".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn removes_empty_else_only_where_the_if_is_a_statement() {
        let src = "\
fun f(a: Boolean, b: Boolean) {
    if (a) {
        run()
    } else {
    }
    if (a) {
        run()
    } else if (b) {
        run()
    } else {}
    for (i in 0..2) {
        if (a) { run() } else { }
    }
}

fun run() {}
";
        let out = cleaned(src);
        assert!(
            !out.contains("else {}") && !out.contains("else { }"),
            "{out}"
        );
        assert!(!out.contains("} else {\n    }"), "{out}");
        assert!(out.contains("} else if (b) {"), "{out}");

        // Each of these uses the `if` as a value, where dropping `else` does not compile.
        let values = [
            "fun f(a: Boolean): Any {\n    val x = if (a) { 1 } else { }\n    return x\n}\n",
            "fun f(a: Boolean) = run { if (a) { 1 } else { } }\n",
            "fun f(a: Boolean, n: Int) {\n    when (n) {\n        1 -> if (a) { g() } else { }\n    }\n}\n\nfun g() {}\n",
            "fun f(a: Boolean, b: Boolean): Any {\n    val x = if (a) {\n        if (b) { 1 } else { }\n    } else {\n        2\n    }\n    return x\n}\n",
            "fun f(a: Boolean): Any {\n    return if (a) { 1 } else { }\n}\n",
        ];
        for src in values {
            assert!(
                !rules(src).contains(&"syntax/empty-block".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn comment_rules_preserve_kdoc_and_tool_directives() {
        let src = "\
// ==========
/** 🚀 Fast path. See [Other]. */
@Suppress(\"UNUSED_PARAMETER\")
fun f(x: Int): Int {
    //noinspection SpellCheckingInspection
    // ktlint-disable no-wildcard-imports
    // language=SQL
    // Initialize the counter
    val count = 0
    // 🚀 Compute the value
    return count + x
}
";
        let out = cleaned(src);
        for kept in [
            "/** 🚀 Fast path. See [Other]. */",
            "@Suppress(\"UNUSED_PARAMETER\")",
            "//noinspection SpellCheckingInspection",
            "// ktlint-disable no-wildcard-imports",
            "// language=SQL",
            // Part of a comment paragraph, so it is not standalone narration.
            "// Initialize the counter",
        ] {
            assert!(out.contains(kept), "lost {kept:?}:\n{out}");
        }
        assert!(out.contains("    // Compute the value\n"), "{out}");
        assert!(!out.contains("=========="), "{out}");
    }

    #[test]
    fn diagnostics_cover_docs_temps_try_and_nesting() {
        let src = "\
/**
 * Is adult.
 *
 * @param age the age
 * @return the is adult result
 */
fun isAdult(age: Int): Boolean {
    val adult = age >= 18
    return adult
}

/**
 * Loads the user.
 *
 * @throws java.io.IOException when the disk fails
 */
fun loadUser() {
    try {
        read()
    } catch (e: java.io.IOException) {
        throw e
    }
}

fun read() {}

fun deep(xs: List<Int>): Int {
    var a = 0
    for (x in xs) {
        xs.forEach {
            if (it > x) {
                when (it) {
                    1 -> if (a >= 0) a++
                }
            }
        }
    }
    return a
}
";
        let found = findings(src);
        let ids: Vec<&str> = found.iter().map(|f| f.rule_id.as_str()).collect();
        assert_eq!(
            ids.iter()
                .filter(|r| **r == "docs/parroting-docstring")
                .count(),
            1,
            "@throws keeps the second KDoc: {ids:?}"
        );
        for rule in [
            "expr/single-use-return-temp",
            "control/noop-try-catch",
            "complexity/deep-nesting",
        ] {
            assert!(ids.contains(&rule), "{rule}: {ids:?}");
        }
        assert!(
            found.iter().all(|f| f.edit.is_none()),
            "diagnostics never edit"
        );
    }

    fn count(src: &str, rule: &str) -> usize {
        rules(src).iter().filter(|r| *r == rule).count()
    }

    #[test]
    fn empty_catch_flags_only_silent_handlers() {
        let wrap = |tail: &str| {
            format!("fun f() {{\n    try {{\n        run()\n    }}{tail}\n}}\n\nfun run() {{}}\n")
        };
        for (tail, expected) in [
            (" catch (e: Exception) {\n    }", 1),
            (
                " catch (e: IllegalStateException) {} catch (e: RuntimeException) {}",
                2,
            ),
            (" catch (e: Exception) {\n    } finally {\n    }", 1),
            (
                " catch (e: Exception) {\n        // expected: best effort\n    }",
                0,
            ),
            (" catch (ignored: Exception) { /* best effort */ }", 0),
            (" catch (e: Exception) {} // best effort", 0),
            (" catch (e: Exception) {\n        println(e)\n    }", 0),
            (" finally {\n    }", 0),
        ] {
            let src = wrap(tail);
            assert_eq!(count(&src, "control/empty-catch"), expected, "{src}");
        }
        for test_src in [
            "fun testThrows() {\n    try {\n        run()\n        fail(\"expected\")\n    } catch (_: Exception) {}\n}\nfun run() {}\n",
            "fun testQualifiedFail() {\n    try {\n        run()\n        org.junit.Assert.fail(\"expected\")\n    } catch (_: Exception) {}\n}\nfun run() {}\n",
        ] {
            assert_eq!(count(test_src, "control/empty-catch"), 0, "{test_src}");
        }
    }

    #[test]
    fn redundant_else_flags_only_nontrivial_statement_else_after_exit() {
        let wrap = |body: &str| {
            format!(
                "fun f(x: Int, xs: List<Int>): Int {{\n{body}\n    return 0\n}}\n\nfun run(x: Int) {{}}\n"
            )
        };
        for flagged in [
            "    if (x == 0) {\n        return -1\n    } else {\n        val y = x * 2\n        run(y)\n    }",
            "    if (x < 0) {\n        throw IllegalArgumentException()\n    } else {\n        run(x)\n        run(x)\n    }",
            "    for (v in xs) {\n        if (v == 0) {\n            run(v)\n            continue\n        } else {\n            run(v)\n            run(x)\n        }\n    }",
            "    for (v in xs) {\n        if (v > 3) break else {\n            run(v)\n            run(x)\n        }\n    }",
            "    if (x == 0) {\n        return 1\n    } else {\n        for (v in xs) {\n            run(v)\n        }\n    }",
            "    if (x == 0) {\n        return 1\n    } else {\n        when (x) {\n            1 -> run(x)\n        }\n    }",
        ] {
            assert_eq!(
                count(&wrap(flagged), "control/redundant-else"),
                1,
                "{flagged}"
            );
        }
        for kept in [
            "    if (x > 0) {\n        return 1\n    } else {\n        return 2\n    }",
            "    if (x > 0) return 1 else run(x)",
            "    if (x > 1) {\n        return 1\n    } else if (x > 0) {\n        run(x)\n        run(x)\n    } else {\n        run(x)\n        run(x)\n    }",
            "    if (x > 0) {\n        return 1\n    } else {\n    }",
            "    if (x > 0) {\n        run(x)\n    } else {\n        run(x)\n        run(x)\n    }",
            // The `if` produces a value, so its `else` is required.
            "    val y = if (x > 0) {\n        return 1\n    } else {\n        run(x)\n        x * 2\n    }\n    run(y)",
            // Tail of a lambda: the `if` is the lambda's result.
            "    xs.forEach {\n        if (it > 0) return@forEach else {\n            run(it)\n            run(x)\n        }\n    }",
            // Braceless `else` body is not a block.
            "    if (x == 0) { return 1 } else for (v in xs) { run(v) }",
        ] {
            assert_eq!(count(&wrap(kept), "control/redundant-else"), 0, "{kept}");
        }
        // Nested `if/else` at the tail of `if`, `else`, `try`, `catch`, `finally`, and `when`
        // inside a discarded (Unit) context is still flagged.
        for nested_unit in [
            "fun f(a: Boolean, b: Boolean) {\n    if (a) {\n        if (b) { return } else { run(1); run(2) }\n    }\n}\nfun run(x: Int) {}\n",
            "fun f(a: Boolean, b: Boolean) {\n    if (a) {\n        run(1)\n    } else {\n        if (b) { return } else { run(1); run(2) }\n    }\n}\nfun run(x: Int) {}\n",
            "fun f(a: Boolean) {\n    try {\n        if (a) { return } else { run(1); run(2) }\n    } catch (e: Exception) {\n        run(0)\n    }\n}\nfun run(x: Int) {}\n",
            "fun f(a: Boolean) {\n    try {\n        run(0)\n    } catch (e: Exception) {\n        if (a) { return } else { run(1); run(2) }\n    }\n}\nfun run(x: Int) {}\n",
            "fun f(a: Boolean) {\n    try {\n        run(0)\n    } finally {\n        if (a) { return } else { run(1); run(2) }\n    }\n}\nfun run(x: Int) {}\n",
            "fun f(x: Int, b: Boolean) {\n    when (x) {\n        1 -> {\n            if (b) { return } else { run(1); run(2) }\n        }\n    }\n}\nfun run(x: Int) {}\n",
        ] {
            assert_eq!(
                count(nested_unit, "control/redundant-else"),
                1,
                "{nested_unit}"
            );
        }
        // Value-producing outer `if`/`try`/`when` keeps inner tail `if/else` untouched.
        for nested_value in [
            "fun f(a: Boolean, b: Boolean): Int {\n    val y = if (a) {\n        if (b) { return 1 } else { run(1); 2 }\n    } else {\n        3\n    }\n    return y\n}\nfun run(x: Int) {}\n",
            "fun f(a: Boolean): Int {\n    val y = try {\n        if (a) { return 1 } else { run(1); 2 }\n    } catch (e: Exception) {\n        0\n    }\n    return y\n}\nfun run(x: Int) {}\n",
        ] {
            assert_eq!(
                count(nested_value, "control/redundant-else"),
                0,
                "{nested_value}"
            );
        }
    }

    #[test]
    fn exports_skip_private_and_internal_declarations() {
        let src = "\
package p

fun slugify(s: String): String = s.lowercase()
private fun hidden() {}
internal fun moduleOnly() {}
class Api(val name: String) : Base() {
    fun run(): Int { return 1 }
    private fun secret() {}
    companion object {
        fun create(): Api = Api(\"x\")
    }
}
// tree-sitter-kotlin-ng rejects a one-line `object { ... }` followed by a declaration.
object Registry {
    fun lookup(key: String): Int = 0
}
interface Shape {
    fun area(): Double
}
enum class Mode { FAST, SLOW }
typealias Name = String
private class Internal {
    fun exposed() {}
}
";
        let parsed = parse_source(src, Language::Kotlin).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let exports = extract_public_exports(src, &parsed.tree, Language::Kotlin);
        let names: Vec<(&str, &str)> = exports
            .iter()
            .map(|e| (e.kind.as_str(), e.name.as_str()))
            .collect();
        for expected in [
            ("fun", "slugify"),
            ("class", "Api"),
            ("method", "run"),
            ("object", "Api.Companion"),
            ("fun", "create"),
            ("object", "Registry"),
            ("fun", "lookup"),
            ("interface", "Shape"),
            ("method", "area"),
            ("class", "Mode"),
            ("enum entry", "FAST"),
            ("typealias", "Name"),
        ] {
            assert!(names.contains(&expected), "{expected:?} missing: {names:?}");
        }
        for hidden in ["hidden", "moduleOnly", "secret", "Internal", "exposed"] {
            assert!(
                names.iter().all(|(_, n)| *n != hidden),
                "{hidden} leaked: {names:?}"
            );
        }
        let slug = exports.iter().find(|e| e.name == "slugify").unwrap();
        assert_eq!(slug.signature, "fun slugify(s: String): String");
    }

    #[test]
    fn bool_literal_compare_rewrites_provable_booleans_and_preserves_precedence() {
        let src = "\
fun a(x: Int, y: Int): Boolean {
    return (x > y) == true
}

fun b(x: Any): Boolean {
    return (x is String) == false
}

fun c(a: Int): Boolean {
    return false != (a > 0)
}

fun d(c: Boolean, a: Boolean, b: Boolean): Boolean {
    val r = c && (a || b) == true
    return r
}

fun e(x: Int, y: Int) {
    var flag = (x > y) == true
    flag = true == (x > y)
    if ((x > y) == true) {
        take((x > y) != true)
    }
    while ((x > y) == true) {
        take(flag)
    }
}

fun take(v: Boolean) {}
";
        let out = cleaned(src);
        assert!(out.contains("    return x > y\n}"), "{out}");
        assert!(out.contains("    return !(x is String)\n}"), "{out}");
        assert!(out.contains("    return a > 0\n}"), "{out}");
        assert!(out.contains("    val r = c && (a || b)\n"), "{out}");
        assert!(out.contains("    var flag = x > y\n"), "{out}");
        assert!(out.contains("    flag = x > y\n"), "{out}");
        assert!(out.contains("    if (x > y) {\n"), "{out}");
        assert!(out.contains("        take(!(x > y))\n"), "{out}");
        assert!(out.contains("    while (x > y) {\n"), "{out}");
        assert_eq!(
            count(&out, "expr/bool-literal-compare"),
            0,
            "second pass must be clean:\n{out}"
        );
    }

    #[test]
    fn bool_literal_compare_skips_nullable_reference_eq_generic_calls_and_comments() {
        let cases = [
            // Idiomatic nullable `Boolean?` checks must never be rewritten.
            "fun f(flag: Boolean?): Boolean = flag == true\n",
            "fun f(flag: Boolean?): Boolean = false != flag\n",
            "fun f(o: Box): Boolean = o.flag == true\nclass Box(val flag: Boolean?)\n",
            "fun f(): Boolean = check() == false\nfun check(): Boolean? = null\n",
            // Reference equality `===` / `!==` must never be touched.
            "fun f(a: Int, b: Int): Boolean = (a > b) === true\n",
            "fun f(a: Int, b: Int): Boolean = (a > b) !== false\n",
            // Generic calls parsed as `(read < Boolean) > ("k")` by tree-sitter-kotlin-ng.
            "fun f(): Boolean = read<Boolean>(\"k\") == true\n",
            // Commented or multiline comparisons are skipped.
            "fun f(a: Int, b: Int): Boolean = (a > b) /* keep */ == true\n",
            "fun f(a: Int, b: Int): Boolean {\n    return (a > b)\n        == true\n}\n",
        ];
        for src in cases {
            assert_eq!(count(src, "expr/bool-literal-compare"), 0, "{src}");
        }
    }

    #[test]
    fn unreachable_code_reports_once_per_tail_and_skips_local_decls() {
        let wrap = |body: &str| {
            format!("fun f(x: Int, xs: List<Int>): Int {{\n{body}\n}}\n\nfun run(x: Int) {{}}\n")
        };
        for flagged in [
            "    return 1\n    run(x)\n    run(x + 1)",
            "    throw IllegalStateException()\n    val y = 1\n    return y",
            "    for (v in xs) {\n        break\n        run(v)\n        run(x)\n    }\n    return 0",
            "    for (v in xs) {\n        continue\n        run(v)\n    }\n    return 0",
            "    xs.forEach {\n        return@forEach\n        run(it)\n        run(x)\n    }\n    return 0",
            "    return 1\n    fun local() {}\n    run(x)",
        ] {
            let src = wrap(flagged);
            assert_eq!(count(&src, "control/unreachable-code"), 1, "{src}");
        }

        for kept in [
            "    return 1\n    fun local() {}\n    class Local\n    object Obj\n    typealias Alias = Int",
            "    if (x > 0) {\n        return 1\n    }\n    return 0",
        ] {
            let src = wrap(kept);
            assert_eq!(count(&src, "control/unreachable-code"), 0, "{src}");
        }
    }

    #[test]
    fn identical_branches_flags_standalone_if_else_without_redundant_else_overlap() {
        let wrap = |body: &str| {
            format!(
                "fun f(a: Boolean, b: Boolean, x: Int): Int {{\n{body}\n    return 0\n}}\n\nfun run(x: Int) {{}}\n"
            )
        };

        let identical_basic = wrap(
            "    if (a) {\n        run(x)\n        return 1\n    } else {\n        run(x)\n        return 1\n    }",
        );
        assert_eq!(
            count(&identical_basic, "control/identical-branches"),
            1,
            "{identical_basic}"
        );
        assert_eq!(
            count(&identical_basic, "control/redundant-else"),
            0,
            "identical-branches must suppress redundant-else:\n{identical_basic}"
        );

        let identical_expr = wrap("    val v = if (a) 1 else 1\n    run(v)");
        assert_eq!(
            count(&identical_expr, "control/identical-branches"),
            1,
            "{identical_expr}"
        );

        for kept in [
            // `else if` chain head and members are skipped.
            "    if (a) {\n        return 1\n    } else if (b) {\n        return 2\n    } else {\n        return 2\n    }",
            // Commented branches are skipped.
            "    if (a) {\n        // keep separate\n        return 1\n    } else {\n        return 1\n    }",
            "    if (a) {\n        return 1\n    } else {\n        /* keep */\n        return 1\n    }",
            // Empty branches are skipped.
            "    if (a) {\n    } else {\n    }",
            // Different branches are skipped (including distinct char/string literals).
            "    if (a) {\n        return 1\n    } else {\n        return 2\n    }",
            "    val sep = if (a) '&' else '?'\n    if (sep == '&') run(1)",
            "    val pad = if (a) \" \" else \"  \"\n    if (pad.isEmpty()) run(1)",
        ] {
            let src = wrap(kept);
            assert_eq!(count(&src, "control/identical-branches"), 0, "{src}");
        }
    }

    #[test]
    fn bool_literal_compare_preserves_token_boundary_on_return() {
        let src = "fun f(a: Int, b: Int): Boolean {\n    return(a > b) == true\n}\n";
        let out = cleaned(src);
        assert!(out.contains("    return(a > b)\n}"), "{out}");
        assert_eq!(count(&out, "expr/bool-literal-compare"), 0, "{out}");
    }

    #[test]
    fn bool_literal_compare_handles_overloaded_not_and_strictly_bool_not() {
        let overloaded = "\
class Box { operator fun not(): Boolean? = null }
fun f(box: Box) {
    val x = (!box) == true
    val y = (!box) == false
}
";
        assert_eq!(
            count(overloaded, "expr/bool-literal-compare"),
            0,
            "{overloaded}"
        );

        let strictly_bool = "\
fun f(a: Int, b: Int): Boolean = (!(a > b)) == true
fun g(a: Int, b: Int): Boolean {
    val z = (!(a > b)) == true
    return z
}
";
        let out = cleaned(strictly_bool);
        assert!(out.contains("= !(a > b)\n"), "{out}");
        assert!(out.contains("    val z = !(a > b)\n"), "{out}");
        assert_eq!(count(&out, "expr/bool-literal-compare"), 0, "{out}");
    }

    #[test]
    fn bool_literal_compare_skips_literal_vs_literal() {
        for src in [
            "fun f(): Boolean = true == true\n",
            "fun f(): Boolean = false == false\n",
        ] {
            assert_eq!(count(src, "expr/bool-literal-compare"), 0, "{src}");
        }
    }
}
