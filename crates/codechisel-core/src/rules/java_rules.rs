use crate::lang::{CommentSyntax, LanguageAdapter, field_text, node_text, signature_text_until};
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

const JAVA_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: COMMENTS,
    line_prefixes: &["//"],
    block_delimiters: Some(("/*", "*/")),
    block_line_prefix: Some("*"),
    doc_prefixes: &["/**"],
    directive_prefixes: JVM_DIRECTIVE_PREFIXES,
    verbatim_markers: &[],
};

const JAVA_NESTING: NestingKinds = NestingKinds {
    nesting: &[
        "if_statement",
        "for_statement",
        "enhanced_for_statement",
        "while_statement",
        "do_statement",
        "switch_expression",
        "try_statement",
        "try_with_resources_statement",
    ],
    if_kind: "if_statement",
    // Lambdas and anonymous classes are measured as functions of their own.
    functions: &["lambda_expression", "class_body"],
};

/// Statement lists: an `if` directly inside one can never capture a following `else`.
const STATEMENT_LISTS: &[&str] = &[
    "block",
    "constructor_body",
    "switch_block_statement_group",
    "program",
];

const TYPE_DECLARATIONS: &[&str] = &[
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
];

const REDUNDANT_BOOL_RATIONALE: &str = "Comparison, logical, and `instanceof` operators always yield a primitive `boolean`, so returning the condition is identical to returning the literals, including after autoboxing.";

const BOOL_LITERAL_COMPARE_RATIONALE: &str = "Comparison, logical, and `instanceof` operators always yield a primitive `boolean`, so comparing against `true` or `false` is redundant.";

const UNREACHABLE_SKIP_KINDS: &[&str] = &[
    "empty_statement",
    "class_declaration",
    "interface_declaration",
    "record_declaration",
    "enum_declaration",
];

pub struct JavaAdapter;

impl LanguageAdapter for JavaAdapter {
    fn language(&self) -> Language {
        Language::Java
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        tree_sitter_java::LANGUAGE.into()
    }

    fn comment_syntax(&self) -> CommentSyntax {
        JAVA_COMMENTS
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
        check_java(file, source, root, existing_utils, findings);
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["method_declaration", "constructor_declaration"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["static method"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_call_shaped_line(source, name)
    }
}

/// 1-indexed line of the first non-comment line containing ` name(`.
pub(crate) fn find_call_shaped_line(source: &str, name: &str) -> Option<usize> {
    let pattern = format!(" {name}(");
    source
        .lines()
        .position(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("//") && !trimmed.starts_with('*') && line.contains(&pattern)
        })
        .map(|idx| idx + 1)
}

/// Where an `if` sits, carried down the walk because `parent()` lookups are quadratic on
/// long `else if` chains.
#[derive(Clone, Copy)]
enum Slot {
    /// Direct child of a statement list.
    Statement,
    /// Alternative of an `if`; inherits whether the chain head may lose its empty `else`.
    ElseBranch {
        head_allows_empty_else: bool,
    },
    Other,
}

impl Slot {
    /// Removing `else {}` from an `if` that is itself the braceless body of an outer `if`
    /// would let the outer `else` re-attach to it.
    fn allows_empty_else_removal(self) -> bool {
        match self {
            Slot::Statement => true,
            Slot::ElseBranch {
                head_allows_empty_else,
            } => head_allows_empty_else,
            Slot::Other => false,
        }
    }
}

fn check_java(
    file: &str,
    source: &str,
    root: Node<'_>,
    existing_utils: &[UtilitySymbol],
    findings: &mut Vec<Finding>,
) {
    let util_map = utility_map(existing_utils, file);
    let mut stack = vec![(root, "", Slot::Other)];
    let mut cursor = root.walk();
    while let Some((node, parent_kind, slot)) = stack.pop() {
        let kind = node.kind();
        match kind {
            "if_statement" => {
                if slot.allows_empty_else_removal() {
                    check_empty_else(file, source, node, findings);
                }
                let identical = !matches!(slot, Slot::ElseBranch { .. })
                    && check_identical_branches(file, source, node, findings);
                if !matches!(slot, Slot::ElseBranch { .. }) {
                    check_redundant_bool_if(file, source, node, findings);
                }
                if matches!(slot, Slot::Statement) && !identical {
                    check_redundant_else(file, node, findings);
                }
            }
            "binary_expression" => {
                check_bool_literal_compare(file, source, node, parent_kind, findings);
            }
            "try_statement" => {
                check_noop_try_catch(file, source, node, findings);
                check_empty_catch(file, source, node, findings);
            }
            "try_with_resources_statement" => check_empty_catch(file, source, node, findings),
            "method_declaration" | "constructor_declaration" | "lambda_expression" => {
                check_function(file, source, node, &util_map, findings);
            }
            _ => {}
        }
        if matches!(
            kind,
            "block" | "constructor_body" | "switch_block_statement_group"
        ) {
            check_unreachable_code(file, node, findings);
        }
        if STATEMENT_LISTS.contains(&kind) {
            check_statement_pairs(file, source, node, findings);
        }
        if matches!(
            kind,
            "class_body" | "interface_body" | "enum_body_declarations"
        ) {
            check_member_docs(file, source, node, findings);
        }

        let alternative = (kind == "if_statement")
            .then(|| node.child_by_field_name("alternative"))
            .flatten();
        let first = stack.len();
        for child in node.named_children(&mut cursor) {
            let child_slot = if alternative.is_some_and(|alt| alt.id() == child.id()) {
                Slot::ElseBranch {
                    head_allows_empty_else: slot.allows_empty_else_removal(),
                }
            } else if STATEMENT_LISTS.contains(&kind) {
                Slot::Statement
            } else {
                Slot::Other
            };
            stack.push((child, kind, child_slot));
        }
        stack[first..].reverse();
    }
}

fn check_function(
    file: &str,
    source: &str,
    node: Node<'_>,
    util_map: &HashMap<&str, &UtilitySymbol>,
    findings: &mut Vec<Finding>,
) {
    let name = field_text(node, "name", source).unwrap_or_else(|| "<lambda>".to_string());
    if let Some(body) = node.child_by_field_name("body") {
        check_deep_nesting(file, node, &name, body, &JAVA_NESTING, findings);
    }
    // Instance methods belong to their type and may implement a contract, so only static
    // methods can be replaced by a shared helper.
    if has_modifier(node, "static") {
        check_reinvented_util(file, node, &name, util_map, findings);
    }
}

fn has_modifier(decl: Node<'_>, keyword: &str) -> bool {
    let mut cursor = decl.walk();
    let Some(modifiers) = decl
        .children(&mut cursor)
        .find(|child| child.kind() == "modifiers")
    else {
        return false;
    };
    let mut inner = modifiers.walk();
    modifiers
        .children(&mut inner)
        .any(|token| !token.is_named() && token.kind() == keyword)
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

/// Java 16+ pattern-matching `instanceof` (`x instanceof String s`, `x instanceof Point(int a, int b)`)
/// introduces flow-scoped pattern variables whose visibility changes when wrapped in `!`,
/// stripped of `== true`, or moved out of an `if` condition.
fn is_pattern_instanceof(node: Node<'_>) -> bool {
    node.kind() == "instanceof_expression"
        && (node.named_child_count() != 2
            || node.child_by_field_name("name").is_some()
            || node.child_by_field_name("pattern").is_some())
}

fn has_pattern_instanceof(root: Node<'_>) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if is_pattern_instanceof(node) {
            return true;
        }
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

/// Only operators whose result is always a primitive `boolean` qualify. A bare `Boolean`
/// variable or call could be null or a distinct boxed instance, which `return flag;`
/// would pass through to a `Boolean`/`Object` return type unchanged.
fn is_provable_bool(cond: Node<'_>, source: &str) -> bool {
    let node = unwrap_parens(cond);
    if has_pattern_instanceof(node) {
        return false;
    }
    let operator = || {
        node.child_by_field_name("operator")
            .map(|op| node_text(op, source))
    };
    match node.kind() {
        "true" | "false" | "instanceof_expression" => true,
        "binary_expression" => matches!(
            operator(),
            Some("==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||")
        ),
        "unary_expression" => operator() == Some("!"),
        _ => false,
    }
}

fn bool_literal(node: Node<'_>) -> Option<bool> {
    match node.kind() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn return_bool(stmt: Node<'_>) -> Option<bool> {
    if stmt.kind() != "return_statement" || stmt.named_child_count() != 1 {
        return None;
    }
    bool_literal(stmt.named_child(0)?)
}

/// Tier 1 Safe: simplify `(a > b) == true` / `(a > b) != false` when the non-literal
/// operand is provably a primitive `boolean`. Preserves operator precedence via parent context.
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
    let (lit_val, other) = match (bool_literal(left), bool_literal(right)) {
        (Some(_), Some(_)) => return,
        (Some(val), None) => (val, right),
        (None, Some(val)) => (val, left),
        (None, None) => return,
    };
    let inner = unwrap_parens(other);
    if bool_literal(inner).is_some() || !is_provable_bool(inner, source) {
        return;
    }
    let keep_positive = (op == "==" && lit_val) || (op == "!=" && !lit_val);
    let inner_text = node_text(inner, source).trim();
    let mut replacement = if !keep_positive {
        format!("!({inner_text})")
    } else if matches!(
        parent_kind,
        "parenthesized_expression"
            | "return_statement"
            | "variable_declarator"
            | "assignment_expression"
            | "argument_list"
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

/// `return true;` alone or as the only statement of a block.
fn branch_return_bool(branch: Node<'_>) -> Option<bool> {
    if branch.kind() != "block" {
        return return_bool(branch);
    }
    match non_comment_named_children(branch, COMMENTS)[..] {
        [stmt] => return_bool(stmt),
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
        format!("return {text};")
    } else {
        format!("return !({text});")
    })
}

/// Tier 1 Safe: `if (<cond>) { return true; } else { return false; }` becomes
/// `return <cond>;`. Skips `else if` chain members, comments, and multi-line conditions.
fn check_redundant_bool_if(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cond), Some(cons), Some(alt)) = (
        node.child_by_field_name("condition"),
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let (Some(then_bool), Some(else_bool)) = (branch_return_bool(cons), branch_return_bool(alt))
    else {
        return;
    };
    if then_bool == else_bool || has_descendant_kind(node, COMMENTS) {
        return;
    }
    let Some(replacement) = bool_return(source, cond, then_bool) else {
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

/// Tier 1 Safe: drop an empty `else {}` when the enclosing chain head sits in a statement
/// list. Comments inside the branch or before `else` keep it.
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

/// Adjacent statement pairs: `if (c) return true; return false;` (Tier 1) and
/// `T x = expr; return x;` (Tier 2).
fn check_statement_pairs(file: &str, source: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    let stmts = non_comment_named_children(list, COMMENTS);
    let mut in_guard_ladder = false;
    for pair in stmts.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        match first.kind() {
            "if_statement" if !in_guard_ladder => {
                check_redundant_bool_tail(file, source, first, second, findings);
            }
            "local_variable_declaration" => {
                check_return_temp(file, source, first, second, findings);
            }
            _ => {}
        }
        in_guard_ladder = match first.kind() {
            "local_variable_declaration" => in_guard_ladder,
            _ => is_bool_guard(first),
        };
    }
}

/// A guard ladder (`equals()`, multi-step predicates) reads best with every rung alike, so
/// its last `if`/`return` pair is left alone. A ladder starts at a boolean guard and continues
/// through further guards and local declarations (such as casts) between them; any other statement ends it.
fn is_bool_guard(stmt: Node<'_>) -> bool {
    stmt.kind() == "if_statement"
        && stmt.child_by_field_name("alternative").is_none()
        && stmt
            .child_by_field_name("consequence")
            .is_some_and(|cons| branch_return_bool(cons).is_some())
}

fn check_redundant_bool_tail(
    file: &str,
    source: &str,
    if_stmt: Node<'_>,
    ret: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    if if_stmt.child_by_field_name("alternative").is_some() {
        return;
    }
    let (Some(cond), Some(cons)) = (
        if_stmt.child_by_field_name("condition"),
        if_stmt.child_by_field_name("consequence"),
    ) else {
        return;
    };
    let (Some(then_bool), Some(after_bool)) = (branch_return_bool(cons), return_bool(ret)) else {
        return;
    };
    if then_bool == after_bool || has_descendant_kind(if_stmt, COMMENTS) {
        return;
    }
    // The merged rewrite deletes everything between the two statements.
    let gap_is_blank = source
        .get(if_stmt.end_byte()..ret.start_byte())
        .is_some_and(|gap| gap.trim().is_empty());
    if !gap_is_blank {
        return;
    }
    let Some(replacement) = bool_return(source, cond, then_bool) else {
        return;
    };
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

/// Tier 2 Diagnostic: the local is a single declarator returned on the next statement.
fn check_return_temp(
    file: &str,
    source: &str,
    decl: Node<'_>,
    ret: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    if ret.kind() != "return_statement" {
        return;
    }
    let mut cursor = decl.walk();
    let declarators: Vec<Node<'_>> = decl
        .children_by_field_name("declarator", &mut cursor)
        .collect();
    let [declarator] = declarators[..] else {
        return;
    };
    if declarator.child_by_field_name("value").is_none() {
        return;
    }
    let (Some(name), Some(returned)) = (declarator.child_by_field_name("name"), ret.named_child(0))
    else {
        return;
    };
    if returned.kind() != "identifier" || node_text(returned, source) != node_text(name, source) {
        return;
    }
    findings.push(single_use_return_temp(file, decl, node_text(name, source)));
}

/// Tier 2 Diagnostic: `try { ... } catch (E e) { throw e; }` with a single catch and no
/// `finally`. Unwrapping by hand may still change checked-exception declarations.
fn check_noop_try_catch(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let mut cursor = node.walk();
    let clauses: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
    if clauses.iter().any(|c| c.kind() == "finally_clause") {
        return;
    }
    let catches: Vec<Node<'_>> = clauses
        .into_iter()
        .filter(|c| c.kind() == "catch_clause")
        .collect();
    let [catch] = catches[..] else {
        return;
    };
    let mut inner = catch.walk();
    let param = catch
        .named_children(&mut inner)
        .find(|c| c.kind() == "catch_formal_parameter")
        .and_then(|p| p.child_by_field_name("name"));
    let (Some(param), Some(body)) = (param, catch.child_by_field_name("body")) else {
        return;
    };
    if has_descendant_kind(body, COMMENTS) {
        return;
    }
    let [throw] = non_comment_named_children(body, COMMENTS)[..] else {
        return;
    };
    let rethrows_param = throw.kind() == "throw_statement"
        && throw.named_child(0).is_some_and(|thrown| {
            thrown.kind() == "identifier" && node_text(thrown, source) == node_text(param, source)
        });
    if rethrows_param {
        findings.push(noop_try_catch(file, node));
    }
}

fn try_ends_with_fail(try_node: Node<'_>, source: &str) -> bool {
    let Some(body) = try_node.child_by_field_name("body") else {
        return false;
    };
    let stmts = non_comment_named_children(body, COMMENTS);
    let Some(last) = stmts.last().filter(|s| s.kind() == "expression_statement") else {
        return false;
    };
    let Some(call) = last
        .named_child(0)
        .filter(|n| n.kind() == "method_invocation")
    else {
        return false;
    };
    call.child_by_field_name("name")
        .is_some_and(|name| is_fail_callee(node_text(name, source)))
}

/// Tier 2 Diagnostic: `catch (E e) {}` with no statements and no comment. `finally` blocks
/// and `try { ... fail(...); } catch` expected-exception tests are never inspected.
fn check_empty_catch(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if try_ends_with_fail(node, source) {
        return;
    }
    let mut cursor = node.walk();
    let silent = node.named_children(&mut cursor).filter(|clause| {
        clause.kind() == "catch_clause"
            && !has_descendant_kind(*clause, COMMENTS)
            && !has_same_line_trailing_comment(source, clause.end_byte(), &["//", "/*"])
            && clause
                .child_by_field_name("body")
                .is_some_and(|body| non_comment_named_children(body, COMMENTS).is_empty())
    });
    for catch in silent {
        findings.push(empty_catch(file, catch));
    }
}

/// Statements after which control never reaches the next statement of the block.
const EXIT_KINDS: &[&str] = &[
    "return_statement",
    "throw_statement",
    "break_statement",
    "continue_statement",
    "yield_statement",
];

/// A lone nested construct still earns a flatter `else`; any other single statement
/// reads as a symmetric two-way branch and is left alone.
const CONTROL_KINDS: &[&str] = &[
    "if_statement",
    "for_statement",
    "enhanced_for_statement",
    "while_statement",
    "do_statement",
    "switch_expression",
    "switch_statement",
    "try_statement",
    "try_with_resources_statement",
    "synchronized_statement",
];

/// Statements of a braced block, or the braceless statement itself.
fn branch_statements(branch: Node<'_>) -> Vec<Node<'_>> {
    if branch.kind() == "block" {
        non_comment_named_children(branch, COMMENTS)
    } else {
        vec![branch]
    }
}

/// Tier 2 Diagnostic: report the first unreachable executable statement directly after an
/// unconditional exit in a block or switch statement group.
fn check_unreachable_code(file: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    let mut exited = false;
    for stmt in non_comment_named_children(list, COMMENTS) {
        let kind = stmt.kind();
        if kind == "switch_label" {
            exited = false;
        } else if exited && !UNREACHABLE_SKIP_KINDS.contains(&kind) {
            findings.push(unreachable_code(file, stmt));
            return;
        } else if EXIT_KINDS.contains(&kind) {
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
    findings: &mut Vec<Finding>,
) -> bool {
    let (Some(cons), Some(alt)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return false;
    };
    if alt.kind() == "if_statement"
        || cons.kind() == "empty_statement"
        || alt.kind() == "empty_statement"
    {
        return false;
    }
    let cons_stmts = branch_statements(cons);
    let alt_stmts = branch_statements(alt);
    if cons_stmts.iter().all(|s| s.kind() == "empty_statement")
        || !nodes_structurally_equal(&cons_stmts, &alt_stmts, source, COMMENTS)
        || has_descendant_kind(cons, COMMENTS)
        || has_descendant_kind(alt, COMMENTS)
    {
        return false;
    }
    findings.push(identical_branches(file, node));
    true
}

/// Tier 2 Diagnostic: `if (c) { ...; return; } else { <2+ statements or nested control> }`.
/// Callers restrict to statement lists and skip `else if` members; chain heads and braceless
/// `else` bodies are skipped here.
fn check_redundant_else(file: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cons), Some(alt)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    if alt.kind() != "block" {
        return;
    }
    let exits = branch_statements(cons)
        .last()
        .is_some_and(|last| EXIT_KINDS.contains(&last.kind()));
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

/// Tier 2 Diagnostic: Javadoc on a method or constructor that only restates its signature.
fn check_member_docs(file: &str, source: &str, body: Node<'_>, findings: &mut Vec<Finding>) {
    let mut cursor = body.walk();
    let mut previous: Option<Node<'_>> = None;
    for member in body.named_children(&mut cursor) {
        let doc = previous.replace(member);
        if !matches!(
            member.kind(),
            "method_declaration" | "constructor_declaration"
        ) {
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
    let Some(params) = decl.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut cursor = params.walk();
    params
        .named_children(&mut cursor)
        .filter_map(|param| {
            param.child_by_field_name("name").or_else(|| {
                // `String... rest` keeps its name inside a `variable_declarator`.
                let mut inner = param.walk();
                param
                    .named_children(&mut inner)
                    .find(|c| c.kind() == "variable_declarator")
                    .and_then(|d| d.child_by_field_name("name"))
            })
        })
        .map(|name| node_text(name, source).to_string())
        .collect()
}

/// Public and protected types and members (interface members are implicitly public).
/// Signatures stop where a body starts, so cleanups inside bodies never read as API changes.
/// Nested type bodies are queued rather than recursed into, so deep nesting cannot
/// overflow the stack.
fn collect_exports(source: &str, root: Node<'_>, out: &mut Vec<ExportSignature>) {
    let mut pending = vec![(root, String::new(), false)];
    while let Some((container, owner, in_interface)) = pending.pop() {
        collect_body_exports(source, container, &owner, in_interface, &mut pending, out);
    }
}

fn collect_body_exports<'a>(
    source: &str,
    container: Node<'a>,
    owner: &str,
    in_interface: bool,
    pending: &mut Vec<(Node<'a>, String, bool)>,
    out: &mut Vec<ExportSignature>,
) {
    let visible = |decl: Node<'_>| {
        if in_interface {
            !has_modifier(decl, "private")
        } else {
            has_modifier(decl, "public") || has_modifier(decl, "protected")
        }
    };
    let mut cursor = container.walk();
    for decl in container.named_children(&mut cursor) {
        let kind = decl.kind();
        if kind == "enum_body_declarations" {
            pending.push((decl, owner.to_string(), false));
            continue;
        }
        if kind == "enum_constant" {
            if let Some(name) = field_text(decl, "name", source) {
                out.push(ExportSignature {
                    kind: "enum constant".to_string(),
                    signature: format!("{owner}.{name}"),
                    name,
                });
            }
            continue;
        }
        let is_type = TYPE_DECLARATIONS.contains(&kind);
        let is_member = matches!(
            kind,
            "method_declaration"
                | "constructor_declaration"
                | "compact_constructor_declaration"
                | "annotation_type_element_declaration"
        );
        if !(is_type || is_member) || !visible(decl) {
            continue;
        }
        let name = field_text(decl, "name", source).unwrap_or_default();
        let body = decl.child_by_field_name("body");
        let end = body.map_or(decl.end_byte(), |b| b.start_byte());
        let signature = signature_text_until(decl, end, source, COMMENTS);
        if is_member {
            let member_kind = match kind {
                "method_declaration" if has_modifier(decl, "static") => "static method",
                "method_declaration" | "annotation_type_element_declaration" => "method",
                _ => "constructor",
            };
            out.push(ExportSignature {
                kind: member_kind.to_string(),
                name,
                signature: format!("{owner}: {signature}"),
            });
            continue;
        }
        let qualified = if owner.is_empty() {
            name
        } else {
            format!("{owner}.{name}")
        };
        out.push(ExportSignature {
            kind: kind.trim_end_matches("_declaration").to_string(),
            name: qualified.clone(),
            signature,
        });
        if let Some(body) = body {
            let interface_like = matches!(
                kind,
                "interface_declaration" | "annotation_type_declaration"
            );
            pending.push((body, qualified, interface_like));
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
        let parsed = parse_source(src, Language::Java).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet("src/App.java", src, Language::Java).unwrap()
    }

    fn rules(src: &str) -> Vec<String> {
        findings(src).into_iter().map(|f| f.rule_id).collect()
    }

    fn cleaned(src: &str) -> String {
        let edits: Vec<_> = findings(src).into_iter().filter_map(|f| f.edit).collect();
        let (out, _) = apply_non_overlapping_edits(src, &edits);
        let reparsed = parse_source(&out, Language::Java).unwrap();
        assert_eq!(
            reparsed.parse_errors, 0,
            "cleaned output must parse:\n{out}"
        );
        out
    }

    fn class(body: &str) -> String {
        format!("class A {{\n{body}\n}}\n")
    }

    #[test]
    fn deeply_nested_public_types_do_not_overflow_the_stack() {
        let depth = 5_000;
        let src = format!(
            "{}public static boolean f(int x) {{ if (x > 0) {{ return true; }} else {{ return false; }} }}\n{}",
            (0..depth)
                .map(|i| format!("public class C{i} {{\n"))
                .collect::<String>(),
            "}\n".repeat(depth)
        );
        let parsed = parse_source(&src, Language::Java).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let exports = extract_public_exports(&src, &parsed.tree, Language::Java);
        assert_eq!(exports.len(), depth + 1);
        assert!(rules(&src).contains(&"expr/redundant-bool".to_string()));
    }

    #[test]
    fn rewrites_provable_boolean_returns() {
        let src = class(
            "    boolean a(int x, int y) {\n        if (x > y && y != 0) {\n            return true;\n        } else {\n            return false;\n        }\n    }\n    Boolean b(Object o) {\n        if (o instanceof String) return false;\n        return true;\n    }\n    boolean c(boolean f) {\n        if (!f) { return true; } else { return false; }\n    }",
        );
        let out = cleaned(&src);
        assert!(
            out.contains("        return x > y && y != 0;\n    }"),
            "{out}"
        );
        assert!(
            out.contains("        return !(o instanceof String);\n    }"),
            "{out}"
        );
        assert!(out.contains("        return !f;\n    }"), "{out}");
        assert!(
            findings(&out).is_empty(),
            "second pass must be clean:\n{out}"
        );
    }

    #[test]
    fn guard_ladders_keep_their_last_rung() {
        let src = class(
            "    int a, b;\n    @Override\n    public boolean equals(Object o) {\n        if (this == o) return true;\n        if (!(o instanceof A)) return false;\n        if (a != ((A) o).a) return false;\n        // compared last because it is the slowest\n        if (b != ((A) o).b) return false;\n        return true;\n    }\n    boolean braced(int x, int y) {\n        if (x < 0) {\n            return true;\n        }\n        if (y > 0) {\n            return true;\n        }\n        return false;\n    }",
        );
        assert!(findings(&src).is_empty(), "{:?}", findings(&src));
    }

    #[test]
    fn locals_between_guards_continue_the_ladder() {
        let src = class(
            "    int a;\n    @Override\n    public boolean equals(Object other) {\n        if (!(other instanceof A)) return false;\n        A o = (A) other;\n        if (a != o.a) return false;\n        return true;\n    }",
        );
        assert!(findings(&src).is_empty(), "{:?}", findings(&src));
    }

    #[test]
    fn unrelated_work_ends_the_ladder() {
        for work in [
            "        run();\n",
            "        run();\n        int b = a;\n",
            "        for (int i = 0; i < a; i++) run();\n",
            "        if (a < 5) run();\n",
        ] {
            let body = |tail: &str| {
                class(&format!(
                    "    boolean f(int a) {{\n        if (a < 0) return false;\n{work}        {tail}\n    }}"
                ))
            };
            assert_eq!(
                cleaned(&body("if (a == 3) return true;\n        return false;")),
                body("return a == 3;")
            );
        }
    }

    #[test]
    fn only_a_preceding_boolean_guard_protects_the_tail() {
        for before in [
            "",
            "        run();\n",
            "        if (a < 0) run();\n",
            "        if (a < 0) throw new IllegalArgumentException();\n",
            "        if (a < 0) return false; else run();\n",
        ] {
            let body = |tail: &str| {
                class(&format!(
                    "    boolean f(int a) {{\n{before}        {tail}\n    }}"
                ))
            };
            assert_eq!(
                cleaned(&body("if (a == 3) return true;\n        return false;")),
                body("return a == 3;")
            );
        }
    }

    #[test]
    fn keeps_boolean_branches_that_are_not_provably_primitive() {
        let cases = [
            // A boxed `Boolean` could be null or a distinct instance.
            "    Object f(Boolean flag) {\n        if (flag) {\n            return true;\n        } else {\n            return false;\n        }\n    }",
            "    boolean f(java.util.List<String> xs) {\n        if (xs.isEmpty()) return true;\n        return false;\n    }",
            "    boolean f(int x) {\n        if (x > 0) {\n            // positive inputs are always accepted\n            return true;\n        } else {\n            return false;\n        }\n    }",
            "    boolean f(int x) {\n        if (x > 0) return true;\n        // documented fallthrough\n        return false;\n    }",
            "    boolean f(int x) {\n        if (x > 0) {\n            return true;\n        } else if (x < -5) {\n            return true;\n        } else {\n            return false;\n        }\n    }",
            "    boolean f(int a, int b) {\n        if (a > 0\n                && b > 0) {\n            return true;\n        } else {\n            return false;\n        }\n    }",
        ];
        for body in cases {
            let src = class(body);
            assert!(
                !rules(&src).contains(&"expr/redundant-bool".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn removes_empty_else_only_where_no_else_can_reattach() {
        let src = class(
            "    void f(boolean a, boolean b) {\n        if (a) {\n            run();\n        } else {\n        }\n        if (a) run(); else {}\n        if (a) {\n            run();\n        } else if (b) {\n            run();\n        } else {}\n    }\n    void run() {}",
        );
        let out = cleaned(&src);
        assert!(
            !out.contains("else {}") && !out.contains("} else {\n        }"),
            "{out}"
        );
        assert!(out.contains("} else if (b) {"), "{out}");

        // The inner `else {}` keeps the outer `else` bound to the outer `if`.
        let dangling = class(
            "    void f(boolean a, boolean b) {\n        if (a) if (b) { run(); } else {} else { other(); }\n    }\n    void run() {}\n    void other() {}",
        );
        assert!(!rules(&dangling).contains(&"syntax/empty-block".to_string()));

        let commented = class(
            "    void f(boolean a) {\n        if (a) {\n            run();\n        } else {\n            // intentionally nothing\n        }\n    }\n    void run() {}",
        );
        assert!(!rules(&commented).contains(&"syntax/empty-block".to_string()));
    }

    #[test]
    fn comment_rules_preserve_javadoc_and_tool_directives() {
        let src = "\
// ==========
public class A {
    /** 🚀 Fast path. */
    // noinspection ConstantConditions
    //CHECKSTYLE:OFF
    // @formatter:off
    // NOSONAR
    // language=SQL
    //region Helpers
    // 🚀 Compute the value
    public int f(int x) {
        // Initialize the counter
        int count = 0;
        return count + x;
    }
}
";
        let found = rules(src);
        assert_eq!(
            found.iter().filter(|r| r.starts_with("comment/")).count(),
            3,
            "{found:?}"
        );
        let out = cleaned(src);
        for kept in [
            "/** 🚀 Fast path. */",
            "// noinspection ConstantConditions",
            "//CHECKSTYLE:OFF",
            "// @formatter:off",
            "// NOSONAR",
            "// language=SQL",
            "//region Helpers",
        ] {
            assert!(out.contains(kept), "lost {kept:?}:\n{out}");
        }
        assert!(out.contains("    // Compute the value\n"), "{out}");
        assert!(!out.contains("// Initialize the counter"), "{out}");
        assert!(!out.contains("=========="), "{out}");
    }

    #[test]
    fn diagnostics_cover_docs_temps_try_and_nesting() {
        let src = class(
            "    /**\n     * Is adult.\n     *\n     * @param age the age\n     * @return the is adult result\n     */\n    boolean isAdult(int age) {\n        boolean adult = age >= 18;\n        return adult;\n    }\n    /**\n     * Loads the user.\n     *\n     * @throws java.io.IOException when the disk fails\n     */\n    void loadUser() throws java.io.IOException {\n        try {\n            read();\n        } catch (java.io.IOException e) {\n            throw e;\n        }\n    }\n    void read() throws java.io.IOException {}\n    int deep(int a) {\n        for (int i = 0; i < a; i++) {\n            while (a > 0) {\n                if (a > 1) {\n                    try {\n                        a--;\n                    } finally {\n                        a++;\n                    }\n                }\n            }\n        }\n        return a;\n    }",
        );
        let found = findings(&src);
        let ids: Vec<&str> = found.iter().map(|f| f.rule_id.as_str()).collect();
        assert_eq!(
            ids.iter()
                .filter(|r| **r == "docs/parroting-docstring")
                .count(),
            1,
            "@throws keeps the second Javadoc: {ids:?}"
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
            class(&format!(
                "    void f() {{\n        try {{\n            run();\n        }}{tail}\n    }}\n    void run() {{}}\n    void log(Exception e) {{}}"
            ))
        };
        for (tail, expected) in [
            (" catch (Exception e) {\n        }", 1),
            (
                " catch (IllegalStateException e) {} catch (RuntimeException e) {}",
                2,
            ),
            (" catch (Exception e) {\n        } finally {\n        }", 1),
            (
                " catch (Exception e) {\n            // expected: best effort\n        }",
                0,
            ),
            (" catch (Exception ignored) { /* best effort */ }", 0),
            (" catch (Exception e) {} // best effort", 0),
            (" catch (Exception e) {\n            log(e);\n        }", 0),
            (" finally {\n        }", 0),
        ] {
            let src = wrap(tail);
            assert_eq!(count(&src, "control/empty-catch"), expected, "{src}");
        }
        let expected_err_test = class(
            "    void testThrows() {\n        try {\n            run();\n            org.junit.Assert.fail(\"expected\");\n        } catch (IllegalStateException e) {\n        }\n    }\n    void run() {}",
        );
        assert_eq!(count(&expected_err_test, "control/empty-catch"), 0);
        let resources = class(
            "    void f(java.io.File p) {\n        try (var in = new java.io.FileInputStream(p)) {\n            in.read();\n        } catch (java.io.IOException e) {\n        }\n    }",
        );
        assert_eq!(count(&resources, "control/empty-catch"), 1, "{resources}");
    }

    #[test]
    fn redundant_else_flags_only_nontrivial_else_after_exit() {
        let wrap = |body: &str| {
            class(&format!(
                "    int f(int x, int[] xs) {{\n{body}\n        return 0;\n    }}\n    void run(int x) {{}}"
            ))
        };
        for flagged in [
            "        if (x == 0) {\n            return -1;\n        } else {\n            int y = x * 2;\n            run(y);\n        }",
            "        if (x < 0) {\n            throw new IllegalArgumentException();\n        } else {\n            run(x);\n            run(x);\n        }",
            "        for (int v : xs) {\n            if (v == 0) {\n                run(v);\n                continue;\n            } else {\n                run(v);\n                run(x);\n            }\n        }",
            "        while (x > 0) {\n            if (x > 3) break; else {\n                run(x);\n                x--;\n            }\n        }",
            "        if (x == 0) {\n            return 1;\n        } else {\n            for (int v : xs) {\n                run(v);\n            }\n        }",
        ] {
            assert_eq!(
                count(&wrap(flagged), "control/redundant-else"),
                1,
                "{flagged}"
            );
        }
        for kept in [
            "        if (x > 0) {\n            return 1;\n        } else {\n            return 2;\n        }",
            "        if (x > 0) return 1; else run(x);",
            "        if (x > 1) {\n            return 1;\n        } else if (x > 0) {\n            run(x);\n            run(x);\n        } else {\n            run(x);\n            run(x);\n        }",
            "        if (x > 0) {\n            return 1;\n        } else {\n        }",
            "        if (x > 0) {\n            run(x);\n        } else {\n            run(x);\n            run(x);\n        }",
            // Braceless outer control-flow statements cannot drop `else` without escaping scope.
            "        if (x > 0)\n            if (x > 1) {\n                return 1;\n            } else {\n                run(x);\n                run(x);\n            }",
            "        for (int v : xs)\n            if (v == 0) {\n                continue;\n            } else {\n                run(v);\n                run(x);\n            }",
            // Braceless `else` body is not a block.
            "        if (x == 0) return 1; else for (int v : xs) { run(v); }",
        ] {
            assert_eq!(count(&wrap(kept), "control/redundant-else"), 0, "{kept}");
        }
    }

    #[test]
    fn exports_cover_visible_types_and_members_but_not_bodies() {
        let src = "\
package p;
public class Api<T> extends Base implements Runnable {
    public static String slug(String s) { return s; }
    protected Api(T t) { }
    void hidden() { }
    private int secret() { return 1; }
    public void run() { }
    public enum Mode { FAST, SLOW }
    public record Pair(int a, int b) { }
}
interface Shape { double area(); private void helper() { } }
class Internal { public void exposed() { } }
";
        let parsed = parse_source(src, Language::Java).unwrap();
        let exports = extract_public_exports(src, &parsed.tree, Language::Java);
        let names: Vec<(&str, &str)> = exports
            .iter()
            .map(|e| (e.kind.as_str(), e.name.as_str()))
            .collect();
        for expected in [
            ("class", "Api"),
            ("static method", "slug"),
            ("constructor", "Api"),
            ("method", "run"),
            ("enum", "Api.Mode"),
            ("enum constant", "FAST"),
            ("record", "Api.Pair"),
        ] {
            assert!(names.contains(&expected), "{expected:?} missing: {names:?}");
        }
        for hidden in ["hidden", "secret", "Shape", "helper", "Internal", "exposed"] {
            assert!(
                names.iter().all(|(_, n)| *n != hidden),
                "{hidden} leaked: {names:?}"
            );
        }
        let slug = exports.iter().find(|e| e.name == "slug").unwrap();
        assert_eq!(slug.signature, "Api: public static String slug(String s)");

        let edited = src.replace("{ return s; }", "{ /* note */ return s + \"\"; }");
        let reparsed = parse_source(&edited, Language::Java).unwrap();
        assert_eq!(
            exports,
            extract_public_exports(&edited, &reparsed.tree, Language::Java)
        );
    }

    #[test]
    fn bool_literal_compare_rewrites_provable_booleans_and_preserves_precedence() {
        let src = class(
            "    boolean a(int x, int y) {\n        return (x > y) == true;\n    }\n    boolean b(int x, int y) {\n        return (x > y) == false;\n    }\n    boolean c(Object x) {\n        return false != (x instanceof String);\n    }\n    boolean d(boolean c, boolean a, boolean b) {\n        boolean r = c && (a || b) == true;\n        return r;\n    }\n    void e(int x, int y) {\n        boolean flag = (x > y) == true;\n        flag = true == (x > y);\n        if ((x > y) == true) {\n            take((x > y) != true);\n        }\n        take(flag);\n    }\n    void take(boolean v) {}",
        );
        let out = cleaned(&src);
        assert!(out.contains("        return x > y;\n    }"), "{out}");
        assert!(out.contains("        return !(x > y);\n    }"), "{out}");
        assert!(
            out.contains("        return x instanceof String;\n    }"),
            "{out}"
        );
        assert!(
            out.contains("        boolean r = c && (a || b);\n"),
            "{out}"
        );
        assert!(out.contains("        boolean flag = x > y;\n"), "{out}");
        assert!(out.contains("        flag = x > y;\n"), "{out}");
        assert!(out.contains("        if (x > y) {\n"), "{out}");
        assert!(out.contains("            take(!(x > y));\n"), "{out}");
        assert_eq!(
            count(&out, "expr/bool-literal-compare"),
            0,
            "second pass must be clean:\n{out}"
        );
    }

    #[test]
    fn bool_literal_compare_skips_unprovable_commented_and_multiline() {
        let cases = [
            // Boxed `Boolean` may be null or affect overload / `var` inference.
            "    boolean f(Boolean flag) { return flag == true; }",
            "    boolean f(Boolean flag) { return false != flag; }",
            "    boolean f(A other) { return other.flag == true; }\n    Boolean flag;",
            "    boolean f(java.util.List<String> xs) { return xs.isEmpty() == false; }",
            "    boolean f(int a, int b) {\n        return (a > b) /* keep */ == true;\n    }",
            "    boolean f(int a, int b) {\n        return (a > b)\n            == true;\n    }",
        ];
        for body in cases {
            let src = class(body);
            assert_eq!(count(&src, "expr/bool-literal-compare"), 0, "{src}");
        }
    }

    #[test]
    fn unreachable_code_reports_once_per_tail_and_skips_decls_and_switch_labels() {
        let wrap = |body: &str| {
            class(&format!(
                "    int f(int x, int[] xs) {{\n{body}\n    }}\n    void run(int x) {{}}"
            ))
        };
        for flagged in [
            "        return 1;\n        run(x);\n        run(x + 1);",
            "        throw new IllegalStateException();\n        int y = 1;\n        return y;",
            "        for (int v : xs) {\n            break;\n            run(v);\n            run(x);\n        }\n        return 0;",
            "        for (int v : xs) {\n            continue;\n            run(v);\n        }\n        return 0;",
            "        switch (x) {\n            case 1:\n                return 1;\n                run(x);\n            case 2:\n                return 2;\n            default:\n                return 0;\n        }",
            "        return 1;\n        class Local {}\n        run(x);",
        ] {
            let src = wrap(flagged);
            assert_eq!(count(&src, "control/unreachable-code"), 1, "{src}");
        }

        for kept in [
            "        return 1;\n        ;",
            "        return 1;\n        class Local {}\n        interface I {}\n        record R(int a) {}\n        enum E { A }",
            "        switch (x) {\n            case 1:\n                return 1;\n            case 2:\n                break;\n            default:\n                return 0;\n        }\n        return 0;",
        ] {
            let src = wrap(kept);
            assert_eq!(count(&src, "control/unreachable-code"), 0, "{src}");
        }
    }

    #[test]
    fn identical_branches_flags_standalone_if_else_without_redundant_else_overlap() {
        let wrap = |body: &str| {
            class(&format!(
                "    int f(boolean a, boolean b, int x) {{\n{body}\n        return 0;\n    }}\n    void run(int x) {{}}"
            ))
        };

        let identical_basic = wrap(
            "        if (a) {\n            run(x);\n            return 1;\n        } else {\n            run(x);\n            return 1;\n        }",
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

        let identical_braceless = wrap("        if (a) return 1; else return 1;");
        assert_eq!(
            count(&identical_braceless, "control/identical-branches"),
            1,
            "{identical_braceless}"
        );

        for kept in [
            // `else if` chain head and members are skipped.
            "        if (a) {\n            return 1;\n        } else if (b) {\n            return 2;\n        } else {\n            return 2;\n        }",
            // Commented branches are skipped.
            "        if (a) {\n            // keep separate\n            return 1;\n        } else {\n            return 1;\n        }",
            "        if (a) {\n            return 1;\n        } else {\n            /* keep */\n            return 1;\n        }",
            // Empty branches are skipped.
            "        if (a) {\n        } else {\n        }",
            // Different branches are skipped.
            "        if (a) {\n            return 1;\n        } else {\n            return 2;\n        }",
        ] {
            let src = wrap(kept);
            assert_eq!(count(&src, "control/identical-branches"), 0, "{src}");
        }
    }

    #[test]
    fn bool_literal_compare_preserves_token_boundary_on_return() {
        let src = class("    boolean f(int a, int b) {\n        return(a > b) == true;\n    }");
        let out = cleaned(&src);
        assert!(out.contains("        return(a > b);\n    }"), "{out}");
        assert_eq!(count(&out, "expr/bool-literal-compare"), 0, "{out}");
    }

    #[test]
    fn bool_literal_compare_skips_pattern_instanceof_and_literal_vs_literal() {
        let cases = [
            "    boolean f(Object x) {\n        if ((x instanceof String s) == true) {\n            String s = \"other\";\n            return s.isEmpty();\n        }\n        return false;\n    }",
            "    boolean f(Object x) {\n        if (((x instanceof String s) && s.length() > 0) == true) {\n            return true;\n        }\n        return false;\n    }",
            "    record Point(int a, int b) {}\n    boolean f(Object x) {\n        return (x instanceof Point(int a, int b)) == true;\n    }",
            "    boolean f() { return true == true; }",
            "    boolean f() { return false == false; }",
        ];
        for body in cases {
            let src = class(body);
            assert_eq!(count(&src, "expr/bool-literal-compare"), 0, "{src}");
        }
    }

    #[test]
    fn unreachable_code_flags_constructor_body_and_switch_yield() {
        let ctor = class(
            "    A(int x) {\n        return;\n        run(x);\n    }\n    void run(int x) {}",
        );
        assert_eq!(count(&ctor, "control/unreachable-code"), 1, "{ctor}");

        let switch_yield = class(
            "    int f(int x) {\n        return switch (x) {\n            case 1 -> {\n                yield 1;\n                run(x);\n            }\n            default -> 0;\n        };\n    }\n    void run(int x) {}",
        );
        assert_eq!(
            count(&switch_yield, "control/unreachable-code"),
            1,
            "{switch_yield}"
        );
    }

    #[test]
    fn identical_branches_skips_all_empty_statement_blocks() {
        let src = class("    void f(boolean ok) {\n        if (ok) { ; } else { ; }\n    }");
        assert_eq!(count(&src, "control/identical-branches"), 0, "{src}");
    }
}
