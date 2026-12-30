use crate::lang::{
    CommentSyntax, LanguageAdapter, field_text, find_declaration_line, node_text, normalize_sig,
    signature_text,
};
use crate::model::{ExportSignature, Finding, Language, Span, UtilitySymbol};
use crate::rules::suppressions::is_suppression_comment;
use crate::rules::{
    NestingKinds, bool_literal_compare, check_deep_nesting, check_reinvented_util,
    count_identifiers, has_descendant_kind, identical_branches, nodes_structurally_equal,
    non_comment_named_children, parroting_doc, parrots_signature, redundant_else, safe_fix,
    single_use_return_temp, single_use_wrapper, span_covering, split_identifier_words,
    starts_with_any_ignore_case, unreachable_code, utility_map, would_merge_adjacent_token,
};
use std::collections::{BTreeSet, HashMap};
use tree_sitter::Node;

const COMMENT: &[&str] = &["comment"];

const GO_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: COMMENT,
    line_prefixes: &["//"],
    block_delimiters: Some(("/*", "*/")),
    block_line_prefix: None,
    doc_prefixes: &[],
    directive_prefixes: &[
        "go:",
        "nolint",
        "lint:",
        "+build",
        "export ",
        "line ",
        "Output:",
        "Unordered output:",
    ],
    verbatim_markers: &["Output:", "Unordered output:"],
};

const GO_NESTING: NestingKinds = NestingKinds {
    nesting: &[
        "if_statement",
        "for_statement",
        "expression_switch_statement",
        "type_switch_statement",
        "select_statement",
    ],
    if_kind: "if_statement",
    functions: &["func_literal"],
};

const REDUNDANT_BOOL_RATIONALE: &str = "The condition is built only from comparisons and logical operators, so it is already an untyped boolean; branching to return true/false is boilerplate.";

pub struct GoAdapter;

impl LanguageAdapter for GoAdapter {
    fn language(&self) -> Language {
        Language::Go
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        tree_sitter_go::LANGUAGE.into()
    }

    fn comment_syntax(&self) -> CommentSyntax {
        GO_COMMENTS
    }

    fn extract_public_exports(&self, source: &str, root: Node<'_>) -> Vec<ExportSignature> {
        extract_go_exports(source, root)
    }

    fn check_rules(
        &self,
        file: &str,
        source: &str,
        root: Node<'_>,
        existing_utils: &[UtilitySymbol],
        findings: &mut Vec<Finding>,
    ) {
        check_go(file, source, root, existing_utils, findings);
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["function_declaration", "method_declaration"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["function"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_declaration_line(source, "func", name)
    }

    fn protected_comment_lines(&self, source: &str, root: Node<'_>) -> BTreeSet<usize> {
        attached_doc_lines(source, root)
    }
}

fn check_go(
    file: &str,
    source: &str,
    root: Node<'_>,
    existing_utils: &[UtilitySymbol],
    findings: &mut Vec<Finding>,
) {
    let ident_counts = count_identifiers(root, source);
    let util_map = utility_map(existing_utils, file);
    let bools_rebound = rebinds_bool_constants(root, source);

    for (decl, docs) in doc_comments_by_child(root) {
        if !matches!(decl.kind(), "function_declaration" | "method_declaration") {
            continue;
        }
        if !docs.is_empty() {
            check_parroting_doc(file, source, decl, &docs, findings);
        }
        if decl.kind() == "function_declaration"
            && let Some(name) = field_text(decl, "name", source)
        {
            check_single_use_wrapper(file, decl, &name, &ident_counts, findings);
            check_reinvented_util(file, decl, &name, &util_map, findings);
        }
    }

    // Each entry carries whether the node is the `else if` alternative of its parent and its parent kind.
    let mut stack = vec![(root, false, "")];
    let mut cursor = root.walk();
    while let Some((node, is_else_if, parent_kind)) = stack.pop() {
        let kind = node.kind();
        match kind {
            "if_statement" => {
                if !is_else_if && !bools_rebound {
                    check_redundant_bool_if(file, source, node, findings);
                }
                let identical =
                    !is_else_if && check_identical_branches(file, source, node, findings);
                if !is_else_if && !identical {
                    check_redundant_else(file, node, findings);
                }
                check_empty_else(file, source, node, findings);
            }
            "binary_expression" if !bools_rebound => {
                check_bool_literal_compare(file, source, node, parent_kind, findings);
            }
            "statement_list" => {
                if !bools_rebound {
                    check_redundant_bool_tail(file, source, node, findings);
                }
                check_return_temp(file, source, node, findings);
                check_unreachable_code(file, node, findings);
            }
            "function_declaration" | "method_declaration" | "func_literal" => {
                if let Some(body) = node.child_by_field_name("body") {
                    let name = field_text(node, "name", source)
                        .unwrap_or_else(|| "<anonymous>".to_string());
                    check_deep_nesting(file, node, &name, body, &GO_NESTING, findings);
                }
            }
            _ => {}
        }

        let alternative = if kind == "if_statement" {
            node.child_by_field_name("alternative")
        } else {
            None
        };
        let first = stack.len();
        for child in node.named_children(&mut cursor) {
            stack.push((
                child,
                alternative.is_some_and(|alt| alt.id() == child.id()),
                kind,
            ));
        }
        stack[first..].reverse();
    }
}

/// `true` and `false` are predeclared identifiers in Go, not keywords, so a file that
/// rebinds either one cannot have its boolean returns rewritten.
fn rebinds_bool_constants(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        let rebinds = match node.kind() {
            "identifier" | "type_identifier" => {
                matches!(node_text(node, source), "true" | "false")
            }
            "short_var_declaration" | "range_clause" | "receive_statement" => node
                .child_by_field_name("left")
                .is_some_and(|left| has_descendant_kind(left, &["true", "false"])),
            "type_switch_statement" => node
                .child_by_field_name("alias")
                .is_some_and(|alias| has_descendant_kind(alias, &["true", "false"])),
            _ => false,
        };
        if rebinds {
            return true;
        }
        stack.extend(node.children(&mut cursor));
    }
    false
}

/// Tier 1 Safe: `if <cond> { return true } else { return false }` becomes `return <cond>`.
/// Skips `else if` chain members, `if` initializers, comments, and multi-line conditions.
fn check_redundant_bool_if(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if node.child_by_field_name("initializer").is_some() {
        return;
    }
    let (Some(cond), Some(cons), Some(alt)) = (
        node.child_by_field_name("condition"),
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    if alt.kind() != "block" {
        return;
    }
    let (Some(then_bool), Some(else_bool)) = (single_return_bool(cons), single_return_bool(alt))
    else {
        return;
    };
    if then_bool == else_bool {
        return;
    }
    let Some(replacement) = bool_return(source, cond, then_bool) else {
        return;
    };
    if has_descendant_kind(node, COMMENT) {
        return;
    }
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

/// Tier 1 Safe: `if <cond> { return true }` directly followed by `return false` becomes
/// `return <cond>`, under the same rules as the `else` form.
fn check_redundant_bool_tail(
    file: &str,
    source: &str,
    list: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    let stmts = non_comment_named_children(list, COMMENT);
    let mut in_guard_ladder = false;
    for pair in stmts.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        if !in_guard_ladder {
            check_bool_tail_pair(file, source, first, second, findings);
        }
        in_guard_ladder = match first.kind() {
            "short_var_declaration" | "var_declaration" => in_guard_ladder,
            _ => is_bool_guard(first),
        };
    }
}

fn check_bool_tail_pair(
    file: &str,
    source: &str,
    if_stmt: Node<'_>,
    ret: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    if if_stmt.kind() != "if_statement"
        || if_stmt.child_by_field_name("initializer").is_some()
        || if_stmt.child_by_field_name("alternative").is_some()
    {
        return;
    }
    let (Some(cond), Some(cons)) = (
        if_stmt.child_by_field_name("condition"),
        if_stmt.child_by_field_name("consequence"),
    ) else {
        return;
    };
    let (Some(then_bool), Some(after_bool)) = (single_return_bool(cons), return_bool(ret)) else {
        return;
    };
    if then_bool == after_bool {
        return;
    }
    // The merged rewrite deletes everything between the two statements.
    let gap_is_blank = source
        .get(if_stmt.end_byte()..ret.start_byte())
        .is_some_and(|gap| gap.chars().all(|c| c.is_whitespace() || c == ';'));
    if !gap_is_blank {
        return;
    }
    let Some(replacement) = bool_return(source, cond, then_bool) else {
        return;
    };
    if has_descendant_kind(if_stmt, COMMENT) || has_descendant_kind(ret, COMMENT) {
        return;
    }
    findings.push(safe_fix(
        "expr/redundant-bool",
        file,
        span_covering(if_stmt, ret),
        (if_stmt.start_byte(), ret.end_byte()),
        replacement.clone(),
        format!("Simplify redundant boolean if/return to `{replacement}`."),
        REDUNDANT_BOOL_RATIONALE,
    ));
}

/// A guard ladder (`equals()`, multi-step predicates) reads best with every rung alike, so
/// its last `if`/`return` pair is left alone. A ladder starts at a boolean guard and continues
/// through further guards and variable declarations between them; any other statement ends it.
fn is_bool_guard(stmt: Node<'_>) -> bool {
    stmt.kind() == "if_statement"
        && stmt.child_by_field_name("alternative").is_none()
        && stmt
            .child_by_field_name("consequence")
            .is_some_and(|cons| single_return_bool(cons).is_some())
}

fn bool_return(source: &str, cond: Node<'_>, value: bool) -> Option<String> {
    let inner = unwrap_parens(cond);
    if !is_untyped_bool(inner, source) {
        return None;
    }
    let text = node_text(inner, source).trim();
    if text.contains(['\n', '\r']) {
        return None;
    }
    Some(if value {
        format!("return {text}")
    } else {
        format!("return !({text})")
    })
}

/// Comparisons yield untyped booleans, and `!`, `&&`, `||` over untyped booleans stay
/// untyped, so `return <cond>` converts to the result type exactly like the literals did.
/// A bare identifier or call could be a named bool type (`type Flag bool`), which would
/// not convert to a plain `bool` result.
fn is_untyped_bool(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    while let Some(raw) = stack.pop() {
        let node = unwrap_parens(raw);
        let operator = node
            .child_by_field_name("operator")
            .map(|op| node_text(op, source));
        match (node.kind(), operator) {
            ("true" | "false", _) => {}
            ("binary_expression", Some("==" | "!=" | "<" | "<=" | ">" | ">=")) => {}
            ("binary_expression", Some("&&" | "||")) => {
                let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) else {
                    return false;
                };
                stack.push(right);
                stack.push(left);
            }
            ("unary_expression", Some("!")) => {
                let Some(operand) = node.child_by_field_name("operand") else {
                    return false;
                };
                stack.push(operand);
            }
            _ => return false,
        }
    }
    true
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

fn is_go_exit(kind: &str) -> bool {
    matches!(
        kind,
        "return_statement" | "break_statement" | "continue_statement" | "goto_statement"
    )
}

fn unwrap_labeled_stmt(mut stmt: Node<'_>) -> Node<'_> {
    while stmt.kind() == "labeled_statement" {
        let mut cursor = stmt.walk();
        // `labeled_statement` children are `label_name` followed by the labeled statement.
        let Some(inner) = stmt
            .named_children(&mut cursor)
            .find(|c| c.kind() != "label_name" && !COMMENT.contains(&c.kind()))
        else {
            break;
        };
        stmt = inner;
    }
    stmt
}

/// Tier 2 Diagnostic: executable statement immediately following an unconditional exit
/// (`return`, `break`, `continue`, `goto`) in the same `statement_list`. A `labeled_statement`
/// starts a new reachable `goto` target and resets tracking before checking its inner statement.
fn check_unreachable_code(file: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    let mut exited = false;
    for stmt in non_comment_named_children(list, COMMENT) {
        let kind = stmt.kind();
        if kind == "labeled_statement" {
            exited = is_go_exit(unwrap_labeled_stmt(stmt).kind());
            continue;
        }
        if exited {
            if matches!(kind, "empty_statement" | "type_declaration") {
                continue;
            }
            findings.push(unreachable_code(file, stmt));
            return;
        }
        if is_go_exit(kind) {
            exited = true;
        }
    }
}

/// Tier 2 Diagnostic: standalone `if`/`else` whose branches execute identical code.
fn check_identical_branches(
    file: &str,
    source: &str,
    node: Node<'_>,
    findings: &mut Vec<Finding>,
) -> bool {
    let (Some(cons), Some(alt)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return false;
    };
    if cons.kind() != "block" || alt.kind() != "block" {
        return false;
    }
    let cons_stmts = block_statements(cons);
    if cons_stmts.iter().all(|s| s.kind() == "empty_statement") {
        return false;
    }
    let alt_stmts = block_statements(alt);
    if nodes_structurally_equal(&cons_stmts, &alt_stmts, source, COMMENT)
        && !has_descendant_kind(cons, COMMENT)
        && !has_descendant_kind(alt, COMMENT)
    {
        findings.push(identical_branches(file, node));
        return true;
    }
    false
}

/// True when `root` contains a `composite_literal` outside nested parentheses/blocks/closures,
/// which would be ambiguous with the opening `{` of an `if` or `for` header if unwrapped.
fn has_unparenthesized_composite_literal(root: Node<'_>) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        match node.kind() {
            "composite_literal" => return true,
            "parenthesized_expression" | "block" | "func_literal" => continue,
            _ => stack.extend(node.named_children(&mut cursor)),
        }
    }
    false
}

/// Tier 1 Safe: simplify `<untyped-bool> == true` / `!= false` / `== false` / `!= true`.
/// Skips arbitrary identifiers/calls (which could be `any` or named `type Flag bool`).
fn check_bool_literal_compare(
    file: &str,
    source: &str,
    node: Node<'_>,
    parent_kind: &str,
    findings: &mut Vec<Finding>,
) {
    if node.start_position().row != node.end_position().row || has_descendant_kind(node, COMMENT) {
        return;
    }
    let Some(op) = node
        .child_by_field_name("operator")
        .map(|o| node_text(o, source))
        .filter(|op| matches!(*op, "==" | "!="))
    else {
        return;
    };
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    let (other, lit_val) = match (left.kind(), right.kind()) {
        ("true" | "false", "true" | "false") => return,
        ("true" | "false", _) => (right, left.kind() == "true"),
        (_, "true" | "false") => (left, right.kind() == "true"),
        _ => return,
    };
    let inner = unwrap_parens(other);
    if !is_untyped_bool(inner, source) {
        return;
    }
    let inner_text = node_text(inner, source).trim();
    if inner_text.contains(['\n', '\r']) {
        return;
    }
    let keep_positive = matches!((op, lit_val), ("==", true) | ("!=", false));
    let composite_in_header = matches!(parent_kind, "if_statement" | "for_statement")
        && has_unparenthesized_composite_literal(inner);
    let safe_bare = !composite_in_header
        && matches!(
            parent_kind,
            "parenthesized_expression"
                | "expression_list"
                | "if_statement"
                | "for_statement"
                | "argument_list"
                | "return_statement"
                | "short_var_declaration"
                | "var_spec"
                | "assignment_statement"
        );
    let mut replacement = if !keep_positive {
        format!("!({inner_text})")
    } else if safe_bare {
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
        "The expression is already an untyped boolean; comparing it to `true`/`false` is redundant.",
    ));
}

/// Tier 2 Diagnostic: unnecessary `else` wrapping multi-statement or nested logic after an
/// `if` branch that unconditionally exits. Skips `if` initializers (whose bindings remain in
/// scope inside `else`), `else if` chains, empty `else {}`, and simple single-statement `else`.
fn check_redundant_else(file: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if node.child_by_field_name("initializer").is_some() {
        return;
    }
    let (Some(cons), Some(alt)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    if alt.kind() != "block" {
        return;
    }
    let cons_stmts = block_statements(cons);
    let exits = cons_stmts.last().is_some_and(|stmt| {
        matches!(
            stmt.kind(),
            "return_statement" | "break_statement" | "continue_statement" | "goto_statement"
        )
    });
    if !exits {
        return;
    }
    let alt_stmts = block_statements(alt);
    let non_trivial = alt_stmts.len() >= 2
        || alt_stmts
            .first()
            .is_some_and(|stmt| GO_NESTING.nesting.contains(&stmt.kind()));
    if non_trivial {
        findings.push(redundant_else(file, alt));
    }
}

/// Tier 1 Safe: drop an empty `else {}`. Go requires braces on every branch, so removing
/// one can never re-attach a different `else`, even at the end of an `else if` chain.
fn check_empty_else(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cons), Some(alt)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    if alt.kind() != "block" || alt.named_child_count() > 0 {
        return;
    }
    // A comment between `}` and `else` would be deleted with the branch.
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

fn block_statements(block: Node<'_>) -> Vec<Node<'_>> {
    let mut stmts = Vec::new();
    for child in non_comment_named_children(block, COMMENT) {
        if child.kind() == "statement_list" {
            stmts.extend(non_comment_named_children(child, COMMENT));
        } else {
            stmts.push(child);
        }
    }
    stmts
}

fn single_return_bool(block: Node<'_>) -> Option<bool> {
    match block_statements(block).as_slice() {
        [stmt] => return_bool(*stmt),
        _ => None,
    }
}

fn return_bool(stmt: Node<'_>) -> Option<bool> {
    if stmt.kind() != "return_statement" {
        return None;
    }
    let values = stmt.named_child(0)?;
    if values.kind() != "expression_list" || values.named_child_count() != 1 {
        return None;
    }
    match values.named_child(0)?.kind() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Tier 2 Diagnostic: `res := expr` immediately followed by `return res`.
fn check_return_temp(file: &str, source: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    let stmts = non_comment_named_children(list, COMMENT);
    for pair in stmts.windows(2) {
        let (decl, ret) = (pair[0], pair[1]);
        if decl.kind() != "short_var_declaration" || ret.kind() != "return_statement" {
            continue;
        }
        let Some(name) = sole_identifier(decl.child_by_field_name("left"), source) else {
            continue;
        };
        if decl
            .child_by_field_name("right")
            .is_none_or(|values| values.named_child_count() != 1)
        {
            continue;
        }
        if sole_identifier(ret.named_child(0), source) != Some(name)
            || shadows_named_result(decl, source, name)
        {
            continue;
        }
        findings.push(single_use_return_temp(file, decl, name));
    }
}

fn sole_identifier<'a>(list: Option<Node<'_>>, source: &'a str) -> Option<&'a str> {
    let list = list?;
    if list.kind() != "expression_list" || list.named_child_count() != 1 {
        return None;
    }
    let ident = list.named_child(0)?;
    (ident.kind() == "identifier").then(|| node_text(ident, source))
}

fn shadows_named_result(node: Node<'_>, source: &str, name: &str) -> bool {
    let mut current = node.parent();
    while let Some(n) = current {
        if matches!(
            n.kind(),
            "function_declaration" | "method_declaration" | "func_literal"
        ) {
            let Some(result) = n.child_by_field_name("result") else {
                return false;
            };
            let mut cursor = result.walk();
            return result.named_children(&mut cursor).any(|param| {
                let mut names = param.walk();
                param
                    .children_by_field_name("name", &mut names)
                    .any(|ident| node_text(ident, source) == name)
            });
        }
        current = n.parent();
    }
    false
}

/// A forwarded call is thin when it is one line and does nothing but pass values along.
/// Chained or nested calls and inline functions carry logic that the helper's name documents.
fn is_thin_call(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.kind() == "call_expression"
        && node.start_position().row == node.end_position().row
        && !node
            .children(&mut cursor)
            .any(|part| has_descendant_kind(part, &["call_expression", "func_literal"]))
}

/// Tier 2 Diagnostic: unexported function whose body only returns one thin call and that is
/// called once in this file. Other files of the package may call it too, so this stays
/// a review hint.
fn check_single_use_wrapper(
    file: &str,
    decl: Node<'_>,
    name: &str,
    ident_counts: &HashMap<String, usize>,
    findings: &mut Vec<Finding>,
) {
    if is_exported(name) || matches!(name, "main" | "init") {
        return;
    }
    let Some(body) = decl.child_by_field_name("body") else {
        return;
    };
    let [ret] = block_statements(body)[..] else {
        return;
    };
    let forwards_one_call = ret.kind() == "return_statement"
        && ret.named_child(0).is_some_and(|values| {
            values.kind() == "expression_list"
                && values.named_child_count() == 1
                && values.named_child(0).is_some_and(is_thin_call)
        });
    // One identifier is the declaration itself, the other the only call site.
    if forwards_one_call && ident_counts.get(name) == Some(&2) {
        findings.push(single_use_wrapper(file, decl, name));
    }
}

/// Tier 2 Diagnostic: GoDoc that only restates the function and parameter names. Suppression
/// directives are not documentation, so they neither count as prose nor anchor the finding.
fn check_parroting_doc(
    file: &str,
    source: &str,
    decl: Node<'_>,
    docs: &[Node<'_>],
    findings: &mut Vec<Finding>,
) {
    let Some(name) = field_text(decl, "name", source) else {
        return;
    };
    let mut prose = Vec::new();
    let mut extent = None;
    for &doc in docs {
        let Some(body) = node_text(doc, source).strip_prefix("//") else {
            return;
        };
        let body = body.trim();
        if is_suppression_comment(body) {
            continue;
        }
        extent = Some((extent.map_or(doc, |(first, _)| first), doc));
        if !starts_with_any_ignore_case(body, GO_COMMENTS.directive_prefixes) {
            prose.push(body);
        }
    }
    let Some((first, last)) = extent.filter(|_| !prose.is_empty()) else {
        return;
    };
    let params = param_names(decl, source);
    let mut idents: Vec<&str> = params.iter().map(String::as_str).collect();
    idents.push(&name);
    let doc_text = spell_out_identifiers(&prose.join("\n"), &idents);
    if parrots_signature(&doc_text, &name, &params) {
        findings.push(parroting_doc(file, span_covering(first, last), &name));
    }
}

/// GoDoc opens with the declared name (`// ParseURL parses ...`). Splitting such identifiers
/// into words lets that convention count as echoing the signature rather than as new prose.
fn spell_out_identifiers(doc: &str, idents: &[&str]) -> String {
    let mut out = String::with_capacity(doc.len());
    let mut word = String::new();
    for ch in doc.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            word.push(ch);
            continue;
        }
        push_word(&mut out, &word, idents);
        word.clear();
        out.push(ch);
    }
    push_word(&mut out, &word, idents);
    out
}

fn push_word(out: &mut String, word: &str, idents: &[&str]) {
    if idents.contains(&word) {
        out.push_str(&split_identifier_words(word).join(" "));
    } else {
        out.push_str(word);
    }
}

fn param_names(decl: Node<'_>, source: &str) -> Vec<String> {
    let Some(params) = decl.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut cursor = params.walk();
    for param in params.named_children(&mut cursor) {
        let mut inner = param.walk();
        names.extend(
            param
                .children_by_field_name("name", &mut inner)
                .map(|ident| node_text(ident, source).to_string()),
        );
    }
    names
}

fn is_exported(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}

/// Pairs each named non-comment child of `parent` with the comments directly above it (no
/// blank line between), which is how Go attaches doc comments. A comment trailing code on
/// the same line never starts a doc run.
fn doc_comments_by_child<'a>(parent: Node<'a>) -> Vec<(Node<'a>, Vec<Node<'a>>)> {
    let mut pairs = Vec::new();
    let mut run: Vec<Node<'a>> = Vec::new();
    let mut last_code_row = None;
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        let row = child.start_position().row;
        let follows_run = run
            .last()
            .is_some_and(|prev| row == prev.end_position().row + 1);
        if child.kind() == "comment" {
            if !follows_run {
                run.clear();
            }
            if last_code_row != Some(row) {
                run.push(child);
            }
            continue;
        }
        if child.is_named() {
            let docs = if follows_run {
                std::mem::take(&mut run)
            } else {
                Vec::new()
            };
            pairs.push((child, docs));
        }
        run.clear();
        last_code_row = Some(child.end_position().row);
    }
    pairs
}

/// Lines of comments that GoDoc publishes (exported declarations, struct fields, interface
/// methods, the package clause) or that cgo compiles (the preamble above `import "C"`).
fn attached_doc_lines(source: &str, root: Node<'_>) -> BTreeSet<usize> {
    let mut lines = BTreeSet::new();
    let mut stack = vec![root];
    while let Some(parent) = stack.pop() {
        for (child, docs) in doc_comments_by_child(parent) {
            if !docs.is_empty() && documents_public_api(child, source) {
                lines.extend(
                    docs.iter()
                        .flat_map(|doc| doc.start_position().row + 1..=doc.end_position().row + 1),
                );
            }
            // Function bodies never hold package-level declarations.
            if !matches!(child.kind(), "block" | "func_literal") && child.named_child_count() > 0 {
                stack.push(child);
            }
        }
    }
    lines
}

fn documents_public_api(node: Node<'_>, source: &str) -> bool {
    match node.kind() {
        "package_clause" | "import_declaration" => true,
        "function_declaration"
        | "method_declaration"
        | "method_elem"
        | "method_spec"
        | "type_spec"
        | "type_alias"
        | "const_spec"
        | "var_spec" => declares_exported(node, source),
        // An embedded field has no name and is promoted into the struct's API.
        "field_declaration" => {
            node.child_by_field_name("name").is_none() || declares_exported(node, source)
        }
        "type_declaration" | "const_declaration" | "var_declaration" => declaration_specs(node)
            .into_iter()
            .any(|spec| declares_exported(spec, source)),
        _ => false,
    }
}

fn declares_exported(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    node.children_by_field_name("name", &mut cursor)
        .any(|ident| is_exported(node_text(ident, source)))
}

fn declaration_specs(decl: Node<'_>) -> Vec<Node<'_>> {
    let is_spec =
        |kind: &str| matches!(kind, "const_spec" | "var_spec" | "type_spec" | "type_alias");
    let mut specs = Vec::new();
    let mut cursor = decl.walk();
    for child in decl.named_children(&mut cursor) {
        if child.kind().ends_with("_spec_list") {
            let mut inner = child.walk();
            specs.extend(
                child
                    .named_children(&mut inner)
                    .filter(|n| is_spec(n.kind())),
            );
        } else if is_spec(child.kind()) {
            specs.push(child);
        }
    }
    specs
}

/// Exported package-level functions, methods, types, constants, and variables. Function
/// bodies and variable initializers are left out, so cleanups inside them never read as
/// contract changes.
fn extract_go_exports(source: &str, root: Node<'_>) -> Vec<ExportSignature> {
    let mut exports = Vec::new();
    let mut cursor = root.walk();
    for decl in root.named_children(&mut cursor) {
        match decl.kind() {
            "function_declaration" | "method_declaration" => {
                exports.extend(func_export(source, decl));
            }
            "type_declaration" | "const_declaration" | "var_declaration" => {
                for spec in declaration_specs(decl) {
                    spec_exports(source, spec, &mut exports);
                }
            }
            _ => {}
        }
    }
    exports
}

fn field_signature(node: Node<'_>, field: &str, source: &str) -> String {
    node.child_by_field_name(field)
        .map(|n| signature_text(n, source, COMMENT))
        .unwrap_or_default()
}

fn func_export(source: &str, decl: Node<'_>) -> Option<ExportSignature> {
    let name = field_text(decl, "name", source).filter(|n| is_exported(n))?;
    let params = field_signature(decl, "parameters", source);
    let result = field_signature(decl, "result", source);
    let (kind, signature) = match decl.child_by_field_name("receiver") {
        Some(receiver) => (
            "method",
            format!(
                "func ({}) {name}{params} {result}",
                receiver_types(receiver, source)
            ),
        ),
        None => (
            "function",
            format!(
                "func {name}{}{params} {result}",
                field_signature(decl, "type_parameters", source)
            ),
        ),
    };
    Some(ExportSignature {
        kind: kind.to_string(),
        name,
        signature: normalize_sig(&signature),
    })
}

fn spec_exports(source: &str, spec: Node<'_>, out: &mut Vec<ExportSignature>) {
    let mut cursor = spec.walk();
    let names: Vec<&str> = spec
        .children_by_field_name("name", &mut cursor)
        .map(|ident| node_text(ident, source))
        .collect();
    let (kind, signature) = match spec.kind() {
        "var_spec" => (
            "var",
            format!(
                "var {} {}",
                names.join(", "),
                field_signature(spec, "type", source)
            ),
        ),
        "const_spec" => (
            "const",
            format!("const {}", signature_text(spec, source, COMMENT)),
        ),
        _ => (
            "type",
            format!("type {}", signature_text(spec, source, COMMENT)),
        ),
    };
    let signature = normalize_sig(&signature);
    out.extend(
        names
            .iter()
            .filter(|n| is_exported(n))
            .map(|name| ExportSignature {
                kind: kind.to_string(),
                name: (*name).to_string(),
                signature: signature.clone(),
            }),
    );
}

fn receiver_types(receiver: Node<'_>, source: &str) -> String {
    let mut cursor = receiver.walk();
    receiver
        .named_children(&mut cursor)
        .filter_map(|param| param.child_by_field_name("type"))
        .map(|ty| signature_text(ty, source, COMMENT))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use crate::lang::{extract_public_exports, parse_source};
    use crate::model::{Finding, Language, ScanScope};
    use crate::rewrite::apply_non_overlapping_edits;
    use crate::{analyze_source_snippet, clean_repo, scan_repo};
    use std::fs;
    use std::path::PathBuf;

    fn findings(src: &str) -> Vec<Finding> {
        let parsed = parse_source(src, Language::Go).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet("pkg/app.go", src, Language::Go).unwrap()
    }

    fn rules(src: &str) -> Vec<String> {
        findings(src).into_iter().map(|f| f.rule_id).collect()
    }

    fn cleaned(src: &str) -> String {
        let edits: Vec<_> = findings(src).into_iter().filter_map(|f| f.edit).collect();
        let (out, _) = apply_non_overlapping_edits(src, &edits);
        let reparsed = parse_source(&out, Language::Go).unwrap();
        assert_eq!(
            reparsed.parse_errors, 0,
            "cleaned output must parse:\n{out}"
        );
        out
    }

    fn temp_repo(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("codechisel-go-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rebinding_true_or_false_in_select_or_type_switch_blocks_the_rewrite() {
        for src in [
            "package p\n\nfunc f(ch chan bool, x int) bool {\n\tselect {\n\tcase true := <-ch:\n\t\tif x > 0 {\n\t\t\treturn true\n\t\t}\n\t\treturn false\n\t}\n\treturn false\n}\n",
            "package p\n\nfunc f(v any, x int) bool {\n\tswitch true := v.(type) {\n\tcase bool:\n\t\tif x > 0 {\n\t\t\treturn true\n\t\t} else {\n\t\t\treturn false\n\t\t}\n\t}\n\treturn false\n}\n",
        ] {
            assert!(
                !rules(src).contains(&"expr/redundant-bool".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn rewrites_provable_boolean_returns() {
        let src = "package p\n\nfunc a(x, y int) bool {\n\tif x > y && y != 0 {\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n\nfunc b(x int) bool {\n\tif (x <= 3) {\n\t\treturn false\n\t}\n\treturn true\n}\n\nfunc c(x int) bool {\n\tif !(x == 1) || x > 9 { return true }; return false\n}\n";
        let out = cleaned(src);
        assert!(out.contains("\treturn x > y && y != 0\n}"), "{out}");
        assert!(out.contains("\treturn !(x <= 3)\n}"), "{out}");
        assert!(out.contains("\treturn !(x == 1) || x > 9\n}"), "{out}");
        assert!(
            findings(&out).is_empty(),
            "second pass must be clean:\n{out}"
        );
    }

    #[test]
    fn guard_ladders_keep_their_last_rung() {
        let src = "package p\n\ntype P struct{ a, b int }\n\nfunc (p P) Equal(o P) bool {\n\tif p.a != o.a {\n\t\treturn false\n\t}\n\t// compared last because it is the slowest\n\tif p.b != o.b {\n\t\treturn false\n\t}\n\treturn true\n}\n\nfunc f(m map[int]int, x int) bool {\n\tif _, ok := m[x]; ok {\n\t\treturn true\n\t}\n\tif x > 0 {\n\t\treturn true\n\t}\n\treturn false\n}\n";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn locals_between_guards_continue_the_ladder() {
        for local in ["o := other.(Foo)", "var o = other.(Foo)"] {
            let src = format!(
                "package p\n\ntype Foo struct{{ a int }}\n\nfunc (f Foo) Equal(other any) bool {{\n\tif other == nil {{\n\t\treturn false\n\t}}\n\t{local}\n\tif f.a != o.a {{\n\t\treturn false\n\t}}\n\treturn true\n}}\n"
            );
            assert!(findings(&src).is_empty(), "{:?}", findings(&src));
        }
    }

    #[test]
    fn unrelated_work_ends_the_ladder() {
        for work in [
            "\twork()\n",
            "\twork()\n\tb := a\n\t_ = b\n",
            "\tfor i := 0; i < a; i++ {\n\t\twork()\n\t}\n",
            "\tif a < 5 {\n\t\twork()\n\t}\n",
        ] {
            let body = |tail: &str| {
                format!(
                    "package p\n\nfunc f(a int) bool {{\n\tif a < 0 {{\n\t\treturn false\n\t}}\n{work}\t{tail}\n}}\n\nfunc work() {{}}\n"
                )
            };
            assert_eq!(
                cleaned(&body("if a == 3 {\n\t\treturn true\n\t}\n\treturn false")),
                body("return a == 3")
            );
        }
    }

    #[test]
    fn suppression_directives_are_not_godoc_prose() {
        let parroting_lines = |directive: &str| -> Vec<usize> {
            findings(&format!(
                "package p\n\n{directive}// Sum returns the sum of values.\nfunc Sum(values []int) int {{\n\treturn len(values)\n}}\n"
            ))
            .iter()
            .filter(|f| f.rule_id == "docs/parroting-docstring")
            .map(|f| f.span.start_line)
            .collect()
        };
        assert_eq!(parroting_lines(""), [3]);
        for unrelated in ["typo/rule", "complexity/deep-nesting"] {
            let directive = format!("// codechisel-ignore-next-line {unrelated}\n");
            assert_eq!(parroting_lines(&directive), [4], "{unrelated}");
        }
        for matching in ["", " docs/parroting-docstring"] {
            let directive = format!("// codechisel-ignore-next-line{matching}\n");
            assert!(parroting_lines(&directive).is_empty(), "{matching:?}");
        }
    }

    #[test]
    fn only_a_preceding_boolean_guard_protects_the_tail() {
        for before in [
            "",
            "\twork()\n",
            "\tif a < 0 {\n\t\twork()\n\t}\n",
            "\tif a < 0 {\n\t\treturn false\n\t} else {\n\t\twork()\n\t}\n",
        ] {
            let body = |tail: &str| {
                format!(
                    "package p\n\nfunc f(a int) bool {{\n{before}\t{tail}\n}}\n\nfunc work() {{}}\n"
                )
            };
            assert_eq!(
                cleaned(&body("if a == 3 {\n\t\treturn true\n\t}\n\treturn false")),
                body("return a == 3")
            );
        }
    }

    #[test]
    fn only_thin_forwarding_wrappers_are_reported() {
        let flagged = |body: &str| {
            let src = format!(
                "package p\n\nfunc wrap(x T) T {{\n\treturn {body}\n}}\n\nvar _ = wrap(v)\n"
            );
            rules(&src).contains(&"abstraction/single-use-wrapper".to_string())
        };
        for thin in ["strings.ToUpper(x)", "x.Name()", "add(x.n, 1)"] {
            assert!(flagged(thin), "{thin}");
        }
        for logic in [
            "http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {\n\t\tx.ServeHTTP(w, r)\n\t})",
            "apply(func() {})",
            "strings.ToUpper(strings.TrimSpace(x))",
            "x.Lines().First()",
            "build(\n\t\tx,\n\t)",
        ] {
            assert!(!flagged(logic), "{logic}");
        }
    }

    #[test]
    fn keeps_boolean_branches_that_are_not_provably_equivalent() {
        let cases = [
            // Named bool types do not convert to the declared result type.
            "package p\ntype Flag bool\nfunc f(v Flag) bool {\n\tif v {\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n",
            "package p\nfunc f(v bool) bool {\n\tif !v {\n\t\treturn true\n\t}\n\treturn false\n}\n",
            "package p\nfunc f(m map[int]int) bool {\n\tif _, ok := m[1]; ok {\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n",
            "package p\nfunc f(x int) bool {\n\tif x > 0 {\n\t\t// positive inputs are always accepted\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n",
            "package p\nfunc f(x int) bool {\n\tif x > 0 {\n\t\treturn true\n\t}\n\t// zero is rejected for the partner API\n\treturn false\n}\n",
            "package p\nfunc f(x int) bool {\n\tif x > 0 &&\n\t\tx < 9 {\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n",
            "package p\nfunc f(x int) bool {\n\tif x == 0 {\n\t\treturn false\n\t} else if x > 0 {\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n",
            "package p\nfunc f(x int) bool {\n\tif x > 0 {\n\t\treturn true\n\t} else {\n\t\treturn true\n\t}\n}\n",
            "package p\nvar true = false\nfunc f(x int) bool {\n\tif x > 0 {\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n",
            "package p\nfunc f(x int) bool {\n\ttrue := x > 1\n\tif x > 0 {\n\t\treturn true\n\t}\n\treturn false\n}\n",
        ];
        for src in cases {
            let found = rules(src);
            assert!(
                !found.contains(&"expr/redundant-bool".to_string()),
                "{found:?}\n{src}"
            );
        }
    }

    #[test]
    fn removes_empty_else_blocks_including_chain_tails() {
        let src = "package p\n\nfunc f(x int) {\n\tif x > 0 {\n\t\twork()\n\t} else {\n\t}\n\tif x == 1 {\n\t\twork()\n\t} else if x == 2 {\n\t\twork()\n\t} else {}\n}\n\nfunc work() {}\n";
        let out = cleaned(src);
        assert_eq!(
            out,
            "package p\n\nfunc f(x int) {\n\tif x > 0 {\n\t\twork()\n\t}\n\tif x == 1 {\n\t\twork()\n\t} else if x == 2 {\n\t\twork()\n\t}\n}\n\nfunc work() {}\n"
        );
    }

    #[test]
    fn keeps_else_blocks_holding_comments() {
        let src = "package p\n\nfunc f(x int) {\n\tif x > 0 {\n\t\twork()\n\t} else {\n\t\t// nothing to do for negatives\n\t}\n\tif x > 1 {\n\t\twork()\n\t} /* keep */ else {}\n}\n\nfunc work() {}\n";
        assert!(rules(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn strips_comment_slop_but_preserves_directives_godoc_and_example_output() {
        let src = r#"//go:build linux

// ==========================================
// Request helpers
// ==========================================

// Package web serves pages.
package web

// #include <stdio.h>
// ==========
import "C"

import "fmt"

//go:generate stringer -type=Mode

// 🚀 Handler serves the index page.
// Check if the request is valid
func Handler(n int) int {
	// 🚀 Compute the total
	total := 0
	// Loop through the values
	for i := 0; i < n; i++ {
		total += i
	}
	//nolint:gomnd
	// TODO: cache the total
	return total
}

func ExampleHandler() {
	fmt.Println(Handler(3))
	// Output:
	// 🚀 3
	// ==========
}

// Config holds settings.
type Config struct {
	// 🚀 Name is shown in the UI.
	Name string
	// ==========
	hidden int
}
"#;
        let out = cleaned(src);
        for kept in [
            "//go:build linux",
            "// Package web serves pages.",
            "// #include <stdio.h>\n// ==========\nimport \"C\"",
            "//go:generate stringer -type=Mode",
            "// 🚀 Handler serves the index page.\n// Check if the request is valid\nfunc Handler",
            "//nolint:gomnd",
            "// TODO: cache the total",
            "// Output:\n\t// 🚀 3\n\t// ==========\n}",
            "// 🚀 Name is shown in the UI.",
        ] {
            assert!(out.contains(kept), "missing {kept:?} in:\n{out}");
        }
        for removed in [
            "// ==========================================",
            "// 🚀 Compute the total",
            "// Loop through the values",
            "\t// ==========\n\thidden",
        ] {
            assert!(!out.contains(removed), "kept {removed:?} in:\n{out}");
        }
        assert!(out.contains("// Request helpers\n"), "{out}");
        assert!(
            out.contains("\t// Compute the total\n\ttotal := 0"),
            "{out}"
        );
    }

    #[test]
    fn reports_go_tier2_diagnostics() {
        let src = r#"package p

// Sum returns the sum of values.
func Sum(values []int) (total int) {
	for _, v := range values {
		if v > 0 {
			switch {
			case v > 10:
				select {
				default:
					total += v
				}
			}
		}
	}
	return total
}

func abs(x int) int {
	return absValue(x)
}

func absValue(x int) int {
	res := x * x
	return res
}

func named(x int) (res int) {
	if x > 0 {
		res := x + 1
		return res
	}
	return 0
}

var _ = abs(1)
"#;
        let found = findings(src);
        let rules: Vec<&str> = found.iter().map(|f| f.rule_id.as_str()).collect();
        assert!(rules.contains(&"complexity/deep-nesting"), "{found:?}");
        assert!(rules.contains(&"docs/parroting-docstring"), "{found:?}");
        assert!(
            rules.contains(&"abstraction/single-use-wrapper"),
            "{found:?}"
        );
        let temps: Vec<_> = found
            .iter()
            .filter(|f| f.rule_id == "expr/single-use-return-temp")
            .collect();
        assert_eq!(temps.len(), 1, "{found:?}");
        assert!(temps[0].message.contains("`res`"));
        assert_eq!(temps[0].span.start_line, 24);
        assert!(found.iter().all(|f| f.edit.is_none()));
    }

    #[test]
    fn else_if_chains_do_not_deepen_nesting() {
        let mut src = String::from(
            "package p\n\nfunc classify(x int) int {\n\tif x == 0 {\n\t\treturn 0\n\t}",
        );
        for i in 1..200 {
            src.push_str(&format!(" else if x == {i} {{\n\t\treturn {i}\n\t}}"));
        }
        src.push_str("\n\treturn -1\n}\n");
        assert!(findings(&src).is_empty());
    }

    #[test]
    fn exports_cover_public_declarations_only() {
        let src = r#"package p

func Public[T any](v T) (T, error) { return v, nil }
func private() {}
func (s *Server) Start(port int) error { return nil }
func (s *Server) stop() {}

type (
	Server struct {
		// ==========
		Addr string
	}
	internal int
	Alias = Server
)

const MaxSize, minSize = 10, 1

var (
	Version string = "1"
	build   = "dev"
)
"#;
        let parsed = parse_source(src, Language::Go).unwrap();
        let exports = extract_public_exports(src, &parsed.tree, Language::Go);
        let sigs: Vec<(&str, &str)> = exports
            .iter()
            .map(|e| (e.kind.as_str(), e.signature.as_str()))
            .collect();
        assert_eq!(
            sigs,
            vec![
                ("const", "const MaxSize, minSize = 10, 1"),
                ("function", "func Public[T any](v T) (T, error)"),
                ("method", "func (*Server) Start(port int) error"),
                ("type", "type Alias = Server"),
                ("type", "type Server struct { Addr string }"),
                ("var", "var Version string"),
            ]
        );
    }

    #[test]
    fn utility_index_matches_go_helpers_but_never_test_files() {
        let dir = temp_repo("util");
        fs::create_dir_all(dir.join("internal/util")).unwrap();
        fs::write(
            dir.join("internal/util/strings.go"),
            "package util\n\nfunc FormatDate(s string) string { return s }\n",
        )
        .unwrap();
        fs::write(
            dir.join("internal/util/strings_test.go"),
            "package util\n\nfunc ParseDuration(s string) string { return s }\n",
        )
        .unwrap();
        fs::write(
            dir.join("report.go"),
            "package report\n\nfunc formatDate(s string) string { return s }\n\nfunc parseDuration(s string) string { return s }\n",
        )
        .unwrap();
        fs::write(dir.join("report.py"), "def format_date(s):\n    return s\n").unwrap();

        let scope = ScanScope::Paths(vec!["report.go".into(), "report.py".into()]);
        let report = scan_repo(&dir, &scope).unwrap();
        let go = &report.files[0];
        let dupes: Vec<_> = go
            .findings
            .iter()
            .filter(|f| f.rule_id == "duplication/reinvented-util")
            .collect();
        assert_eq!(dupes.len(), 1, "{:?}", go.findings);
        assert!(dupes[0].message.contains("internal/util/strings.go:3"));
        assert!(report.files[1].findings.is_empty(), "{:?}", report.files[1]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn go_slop_fixture_hits_every_rule_and_cleans_to_expected_output() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let scope = ScanScope::Paths(vec!["fixtures/go_slop/sample.go".into()]);
        let report = scan_repo(&root, &scope).unwrap();
        assert_eq!(report.files_scanned, 1);
        let found: Vec<&str> = report.files[0]
            .findings
            .iter()
            .map(|f| f.rule_id.as_str())
            .collect();
        for rule in [
            "comment/divider-banner",
            "comment/emoji-noise",
            "comment/narration",
            "expr/redundant-bool",
            "syntax/empty-block",
            "complexity/deep-nesting",
            "abstraction/single-use-wrapper",
            "docs/parroting-docstring",
            "expr/single-use-return-temp",
        ] {
            assert!(found.contains(&rule), "missing {rule}: {found:?}");
        }

        let dir = temp_repo("fixture");
        let original = fs::read_to_string(root.join("fixtures/go_slop/sample.go")).unwrap();
        fs::write(dir.join("sample.go"), original.replace("\r\n", "\n")).unwrap();
        let applied = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(applied.files_modified, 1, "{:?}", applied.files);
        let cleaned = fs::read_to_string(dir.join("sample.go")).unwrap();
        assert_eq!(
            cleaned,
            r#"package orders

import (
	"errors"
	"strconv"
	"strings"
)

// Order Helpers

// FormatCustomerName formats the customer name.
func FormatCustomerName(first string, last string) string {
	cleanFirst := strings.TrimSpace(first)
	cleanLast := strings.TrimSpace(last)
	result := cleanFirst + " " + cleanLast
	return result
}

// IsBulkOrder reports whether a quantity qualifies for bulk pricing.
func IsBulkOrder(quantity int) bool {
	return quantity >= 100
}

func hasCoupon(code string) bool {
	return len(code) > 0 && code != "NONE"
}

func normalizeCoupon(code string) string {
	return strings.ToUpper(code)
}

// ParseQuantity converts raw form input into a positive item count.
func ParseQuantity(raw string) (int, error) {
	qty, err := strconv.Atoi(raw)
	if err != nil {
		return 0, err
	}
	if qty <= 0 {
		return 0, errors.New("quantity must be positive")
	}
	return qty, nil
}

// ApplyCoupon returns the discounted total for a coupon code.
func ApplyCoupon(total float64, code string, member bool, items int) float64 {
	if hasCoupon(code) {
		if member {
			for i := 0; i < items; i++ {
				if normalizeCoupon(code) == "VIP" {
					total -= 1
				}
			}
		}
	}
	return total
}
"#
        );
        let second = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(second.total_edits, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_repo_rewrites_go_once_and_is_idempotent() {
        let dir = temp_repo("clean");
        let src = "package main\n\nimport \"fmt\"\n\n// ==========\n\nfunc positive(x int) bool {\n\t// Check if x is positive\n\tif x > 0 {\n\t\treturn true\n\t} else {\n\t\treturn false\n\t}\n}\n\nfunc main() {\n\tif positive(2) {\n\t\tfmt.Println(\"yes\")\n\t} else {\n\t}\n}\n";
        fs::write(dir.join("main.go"), src).unwrap();
        let first = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(first.files_modified, 1, "{:?}", first.files);
        assert_eq!(
            fs::read_to_string(dir.join("main.go")).unwrap(),
            "package main\n\nimport \"fmt\"\n\n\nfunc positive(x int) bool {\n\treturn x > 0\n}\n\nfunc main() {\n\tif positive(2) {\n\t\tfmt.Println(\"yes\")\n\t}\n}\n"
        );
        let second = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(second.total_edits, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redundant_else_flags_nontrivial_blocks_after_exit_and_skips_initializers() {
        let flagged = "package p\n\nfunc load(id string) string {\n\tif id == \"\" {\n\t\treturn \"\"\n\t} else {\n\t\tval := fetch(id)\n\t\treturn normalize(val)\n\t}\n}\n\nfunc nested(ok bool, x int) int {\n\tif !ok {\n\t\treturn 0\n\t} else {\n\t\tif x > 0 {\n\t\t\treturn x\n\t\t}\n\t}\n\treturn 1\n}\n\nfunc fetch(s string) string { return s }\nfunc normalize(s string) string { return s }\n";
        let hits: Vec<_> = findings(flagged)
            .into_iter()
            .filter(|f| f.rule_id == "control/redundant-else")
            .collect();
        assert_eq!(hits.len(), 2, "{hits:?}");

        let clean_cases = [
            // Symmetric single-statement else
            "package p\n\nfunc max(a, b int) int {\n\tif a > b {\n\t\treturn a\n\t} else {\n\t\treturn b\n\t}\n}\n",
            // Initializer variable is scoped across else; dropping else would not compile.
            "package p\n\nfunc lookup(m map[string]int, k string) int {\n\tif v, ok := m[k]; !ok {\n\t\treturn 0\n\t} else {\n\t\tscaled := v * 2\n\t\treturn scaled + 1\n\t}\n}\n",
            // else-if chain
            "package p\n\nfunc classify(x int) int {\n\tif x < 0 {\n\t\treturn -1\n\t} else if x == 0 {\n\t\treturn 0\n\t} else {\n\t\ty := x + 1\n\t\treturn y\n\t}\n}\n",
            // Empty else is handled by syntax/empty-block, not redundant-else
            "package p\n\nfunc empty(ok bool) {\n\tif !ok {\n\t\treturn\n\t} else {\n\t}\n}\n",
        ];
        for src in clean_cases {
            assert!(
                !rules(src).contains(&"control/redundant-else".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn wave_c_go_unreachable_identical_branches_and_bool_literal_compare() {
        let unreachable_src = "package p\n\nfunc f(x int) int {\n\treturn x\n\ty := x + 1\n\t_ = y\n}\n\nfunc withGoto(x int) int {\n\tif x < 0 {\n\t\tgoto done\n\t}\n\treturn x\ndone:\n\treturn 0\n\tdead := 1\n\t_ = dead\n}\n";
        let hits: Vec<_> = findings(unreachable_src)
            .into_iter()
            .filter(|f| f.rule_id == "control/unreachable-code")
            .collect();
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].span.start_line, 5);
        assert_eq!(hits[1].span.start_line, 16);

        let identical_src = "package p\n\nfunc f(ok bool, x int) int {\n\tif ok {\n\t\ty := x * 2\n\t\treturn y\n\t} else {\n\t\ty := x * 2\n\t\treturn y\n\t}\n}\n\nfunc commented(ok bool, x int) int {\n\tif ok {\n\t\t// branch a\n\t\treturn x\n\t} else {\n\t\treturn x\n\t}\n}\n\nfunc emptyStmts(ok bool) {\n\tif ok {\n\t\t;\n\t} else {\n\t\t;\n\t}\n}\n";
        let id_hits = rules(identical_src);
        assert_eq!(
            id_hits
                .iter()
                .filter(|r| *r == "control/identical-branches")
                .count(),
            1,
            "{id_hits:?}"
        );
        assert!(!id_hits.contains(&"control/redundant-else".to_string()));

        let dir = temp_repo("bool-cmp");
        let cmp_src = "package p\n\ntype S struct{}\n\nfunc f(a, b int, c bool, anyVal any, x S) bool {\n\tif (a > b) == true {\n\t\treturn (a < b) == false\n\t}\n\tif (x == S{}) == true {\n\t\treturn(a > b) == true\n\t}\n\tif anyVal == true || true == true {\n\t\treturn c && (a > 0 || b > 0) == true\n\t}\n\treturn false != (a == b)\n}\n";
        fs::write(dir.join("cmp.go"), cmp_src).unwrap();
        let first = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(first.total_edits, 6, "{:?}", first.files);
        assert_eq!(
            fs::read_to_string(dir.join("cmp.go")).unwrap(),
            "package p\n\ntype S struct{}\n\nfunc f(a, b int, c bool, anyVal any, x S) bool {\n\tif a > b {\n\t\treturn !(a < b)\n\t}\n\tif (x == S{}) {\n\t\treturn(a > b)\n\t}\n\tif anyVal == true || true == true {\n\t\treturn c && (a > 0 || b > 0)\n\t}\n\treturn a == b\n}\n"
        );
        let second = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(second.total_edits, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
