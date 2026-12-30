use crate::lang::node_text;
use crate::model::{Finding, Language, Severity, Span, TextEdit, Tier, UtilitySymbol};
use crate::rules::{
    bool_literal_compare, empty_catch, has_descendant_kind, has_same_line_trailing_comment,
    identical_branches, is_fail_callee, is_parroting_docstring, nesting_threshold,
    nodes_structurally_equal, normalize_symbol_name, redundant_else, unreachable_code,
    would_merge_adjacent_token,
};
use std::collections::HashMap;
use tree_sitter::Node;

pub fn check_ts(
    file: &str,
    source: &str,
    root: Node<'_>,
    language: Language,
    existing_utils: &[UtilitySymbol],
    findings: &mut Vec<Finding>,
) {
    let ident_counts = count_identifiers(root, source);
    let util_map: HashMap<&str, &UtilitySymbol> = existing_utils
        .iter()
        .filter(|u| u.file != file && u.language.is_js_like() == language.is_js_like())
        .map(|u| (u.normalized_name.as_str(), u))
        .collect();

    // Tree-sitter searches from the root for parents and siblings. Carry their
    // context so branches (including local functions) stay linear to inspect.
    let mut stack: Vec<(Node<'_>, Option<Node<'_>>, Option<Node<'_>>)> = vec![(root, None, None)];
    let mut cursor = root.walk();
    while let Some((node, parent, previous)) = stack.pop() {
        let kind = node.kind();
        let parent_kind = parent.map_or("", |p| p.kind());
        match kind {
            "try_statement" => {
                check_noop_try_catch(file, source, node, findings);
                check_empty_catch(file, source, node, findings);
            }
            "if_statement" if parent_kind != "else_clause" => {
                check_ts_if(file, source, node, parent_kind, findings);
            }
            "statement_block" => {
                check_single_use_return_temp(file, source, node, findings);
                check_unreachable_code(file, node, findings);
            }
            "switch_case" | "switch_default" => {
                check_unreachable_code(file, node, findings);
            }
            "binary_expression" => {
                check_bool_literal_compare(file, source, node, parent, findings);
            }
            _ if is_function(kind) => {
                check_deep_nesting(file, source, node, findings);
                if kind == "function_declaration" {
                    if let Some(prev) = previous {
                        check_parroting_jsdoc(file, source, node, prev, findings);
                    }
                    if parent_kind != "export_statement" {
                        check_single_use_wrapper(file, source, node, &ident_counts, findings);
                    }
                    check_reinvented_util(file, source, node, &util_map, findings);
                }
            }
            _ => {}
        }

        let first = stack.len();
        let mut prev = None;
        for child in node.children(&mut cursor) {
            if child.is_named() {
                // An exported declaration's JSDoc precedes `export`, not `function`.
                let anchor = if kind == "export_statement" {
                    previous
                } else {
                    prev
                };
                stack.push((child, Some(node), anchor));
            }
            prev = Some(child);
        }
        stack[first..].reverse();
    }
}

fn check_ts_if(
    file: &str,
    source: &str,
    node: Node<'_>,
    parent_kind: &str,
    findings: &mut Vec<Finding>,
) {
    check_redundant_bool_if(file, source, node, findings);
    let identical = check_identical_branches(file, source, node, findings);
    // Only a statement list prevents dangling-else re-attachment or escaping a braceless outer statement.
    if matches!(
        parent_kind,
        "statement_block" | "program" | "switch_case" | "switch_default"
    ) {
        check_empty_else_block(file, source, node, findings);
        if !identical {
            check_redundant_else(file, node, findings);
        }
    }
}

/// Tier 2 Diagnostic: Report no-op `try { ... } catch (e) { throw e; }` blocks.
/// Kept in Tier 2 (never auto-unwrapped blindly) because unwrapping can alter
/// JS block scoping (`const` collisions/shadowing), braceless `if`, ASI, or template literals.
fn check_noop_try_catch(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if node.child_by_field_name("finalizer").is_some() {
        return;
    }
    let Some(handler) = node.child_by_field_name("handler") else {
        return;
    };
    let Some(param) = handler.child_by_field_name("parameter") else {
        return;
    };
    let Some(catch_body) = handler.child_by_field_name("body") else {
        return;
    };
    if has_any_comment(catch_body) {
        return;
    }

    let catch_stmts = named_statements(catch_body);
    if catch_stmts.len() != 1 || catch_stmts[0].kind() != "throw_statement" {
        return;
    }
    let Some(thrown_expr) = catch_stmts[0].named_child(0) else {
        return;
    };
    if thrown_expr.kind() != "identifier" {
        return;
    }

    let param_name = node_text(param, source).trim();
    let thrown_name = node_text(thrown_expr, source).trim();
    if param_name != thrown_name {
        return;
    }

    findings.push(Finding {
        rule_id: "control/noop-try-catch".to_string(),
        tier: Tier::Diagnostic,
        severity: Severity::Medium,
        file: file.to_string(),
        span: Span::from_node(node),
        message: "No-op try/catch only rethrows the caught error unchanged.".to_string(),
        rationale: "Catching an error solely to rethrow it adds nesting; unwrap manually after confirming block scoping and surrounding control flow.".to_string(),
        edit: None,
    });
}

fn try_ends_with_fail(try_node: Node<'_>, source: &str) -> bool {
    let Some(body) = try_node.child_by_field_name("body") else {
        return false;
    };
    let stmts = named_statements(body);
    let Some(last) = stmts.last().filter(|s| s.kind() == "expression_statement") else {
        return false;
    };
    let Some(call) = last
        .named_child(0)
        .filter(|n| n.kind() == "call_expression")
    else {
        return false;
    };
    call.child_by_field_name("function")
        .is_some_and(|callee| is_fail_callee(node_text(callee, source)))
}

/// Tier 2 Diagnostic: `catch (e) {}` / `catch {}` with no statements and no comment.
/// The `finally` block and `try { ... fail(...); } catch` expected-exception tests are skipped.
fn check_empty_catch(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if try_ends_with_fail(node, source) {
        return;
    }
    let Some(handler) = node.child_by_field_name("handler") else {
        return;
    };
    let Some(body) = handler.child_by_field_name("body") else {
        return;
    };
    if named_statements(body).is_empty()
        && !has_any_comment(handler)
        && !has_same_line_trailing_comment(source, handler.end_byte(), &["//", "/*"])
    {
        findings.push(empty_catch(file, handler));
    }
}

/// Statements after which control never reaches the next statement of the block.
const EXIT_KINDS: &[&str] = &[
    "return_statement",
    "throw_statement",
    "break_statement",
    "continue_statement",
];

/// Declarations that are hoisted or compile-time only, plus empty `;` statements, so
/// appearing after an exit in a block does not make them unreachable runtime code.
const NON_EXECUTABLE_AFTER_EXIT: &[&str] = &[
    "function_declaration",
    "generator_function_declaration",
    "function_signature",
    "type_alias_declaration",
    "interface_declaration",
    "ambient_declaration",
    "empty_statement",
];

/// Tier 2 Diagnostic: Report the first unreachable executable statement after an
/// unconditional exit (`return`, `throw`, `break`, `continue`) in a block or switch clause.
fn check_unreachable_code(file: &str, block: Node<'_>, findings: &mut Vec<Finding>) {
    let value_id = (block.kind() == "switch_case")
        .then(|| block.child_by_field_name("value").map(|v| v.id()))
        .flatten();
    let mut exited = false;
    for stmt in named_statements(block) {
        if value_id == Some(stmt.id()) {
            continue;
        }
        if !exited {
            exited = EXIT_KINDS.contains(&stmt.kind());
            continue;
        }
        if NON_EXECUTABLE_AFTER_EXIT.contains(&stmt.kind())
            || is_uninitialized_var_declaration(stmt)
        {
            continue;
        }
        findings.push(unreachable_code(file, stmt));
        return;
    }
}

/// Hoisted `var x;` / `var x: T;` declarations without any initializer have no runtime
/// statement effect where they sit; initialized `var x = 1;` and `let`/`const` still do.
fn is_uninitialized_var_declaration(stmt: Node<'_>) -> bool {
    if stmt.kind() != "variable_declaration" {
        return false;
    }
    let mut cursor = stmt.walk();
    let mut found_declarator = false;
    for child in stmt.named_children(&mut cursor) {
        if child.kind() == "variable_declarator" {
            found_declarator = true;
            if child.child_by_field_name("value").is_some() {
                return false;
            }
        }
    }
    found_declarator
}

/// Tier 2 Diagnostic: Report standalone two-way `if`/`else` whose branches execute identical code.
fn check_identical_branches(
    file: &str,
    source: &str,
    node: Node<'_>,
    findings: &mut Vec<Finding>,
) -> bool {
    let (Some(cons), Some(alt_clause)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return false;
    };
    if alt_clause.kind() != "else_clause" {
        return false;
    }
    let Some(alt_body) = named_statements(alt_clause).first().copied() else {
        return false;
    };
    if alt_body.kind() == "if_statement" {
        return false;
    }
    let cons_stmts = branch_statements(cons);
    let alt_stmts = branch_statements(alt_body);
    if cons_stmts.is_empty()
        || cons_stmts.iter().all(|s| s.kind() == "empty_statement")
        || !nodes_structurally_equal(&cons_stmts, &alt_stmts, source, &["comment"])
        || has_any_comment(cons)
        || has_any_comment(alt_clause)
    {
        return false;
    }
    findings.push(identical_branches(file, node));
    true
}

fn bool_literal_value(node: Node<'_>) -> Option<bool> {
    match unwrap_parens(node).kind() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Tier 1 Safe: Simplify redundant comparisons of provably boolean expressions against
/// `true` or `false` while preserving operator precedence.
fn check_bool_literal_compare(
    file: &str,
    source: &str,
    node: Node<'_>,
    parent: Option<Node<'_>>,
    findings: &mut Vec<Finding>,
) {
    if node.start_position().row != node.end_position().row {
        return;
    }
    let Some(op) = node
        .child_by_field_name("operator")
        .map(|o| node_text(o, source))
    else {
        return;
    };
    if !matches!(op, "===" | "!==" | "==" | "!=") {
        return;
    }
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    let (other, lit_val) = match (bool_literal_value(left), bool_literal_value(right)) {
        (Some(v), None) => (right, v),
        (None, Some(v)) => (left, v),
        (Some(_), Some(_)) | (None, None) => return,
    };
    let inner = unwrap_parens(other);
    if !is_guaranteed_bool_expr(inner, source) || has_any_comment(node) {
        return;
    }

    let keep_positive = matches!((op, lit_val), ("===" | "==", true) | ("!==" | "!=", false));
    let inner_text = node_text(inner, source).trim();
    let parent_kind = parent.map_or("", |p| p.kind());
    let mut replacement = format_ts_bool_replacement(
        inner,
        inner_text,
        keep_positive,
        parent,
        parent_kind,
        source,
    );
    if would_merge_adjacent_token(source, node, &replacement) {
        replacement = format!("({replacement})");
    }
    findings.push(bool_literal_compare(
        file,
        node,
        replacement,
        "The compared expression is already a guaranteed boolean; comparing it to `true` or `false` is redundant.",
    ));
}

fn format_ts_bool_replacement(
    inner: Node<'_>,
    inner_text: &str,
    keep_positive: bool,
    parent: Option<Node<'_>>,
    parent_kind: &str,
    source: &str,
) -> String {
    if keep_positive {
        let can_omit_parens = matches!(inner.kind(), "true" | "false")
            || parent_kind == "parenthesized_expression"
            || (!has_unparenthesized_in_operator(inner, source)
                && (matches!(
                    parent_kind,
                    "return_statement"
                        | "variable_declarator"
                        | "assignment_expression"
                        | "arguments"
                ) || (parent_kind == "expression_statement"
                    && !starts_with_unsafe_expr_stmt_token(inner_text))));
        return if can_omit_parens {
            inner_text.to_string()
        } else {
            format!("({inner_text})")
        };
    }
    let needs_outer_parens = matches!(
        parent_kind,
        "member_expression" | "call_expression" | "subscript_expression"
    ) || parent.is_some_and(|p| {
        p.kind() == "binary_expression"
            && p.child_by_field_name("operator")
                .is_some_and(|op| node_text(op, source) == "**")
    });
    if needs_outer_parens {
        format!("(!({inner_text}))")
    } else {
        format!("!({inner_text})")
    }
}

/// True when `root` contains a binary `in` operator outside parenthesized expressions,
/// blocks, and nested functions (so unwrapping parens inside a `for (...)` initializer
/// would trigger JS's `[~In]` parse restriction).
fn has_unparenthesized_in_operator(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if kind == "parenthesized_expression" || kind == "statement_block" || is_function(kind) {
            continue;
        }
        if kind == "binary_expression"
            && node
                .child_by_field_name("operator")
                .is_some_and(|op| node_text(op, source) == "in")
        {
            return true;
        }
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

/// True when an `expression_statement` starting directly with `text` would be parsed as a
/// block, declaration, or `let [` statement instead of an expression.
fn starts_with_unsafe_expr_stmt_token(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        return true;
    }
    let is_ident_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    ["function", "async", "class", "let"].iter().any(|kw| {
        trimmed
            .strip_prefix(kw)
            .is_some_and(|rest| !rest.chars().next().is_some_and(is_ident_char))
    })
}

/// A lone nested construct still earns a flatter `else`; any other single statement
/// reads as a symmetric two-way branch and is left alone.
const CONTROL_KINDS: &[&str] = &[
    "if_statement",
    "for_statement",
    "for_in_statement",
    "while_statement",
    "do_statement",
    "switch_statement",
    "try_statement",
];

/// Statements of a braced block, or the braceless statement itself.
fn branch_statements(branch: Node<'_>) -> Vec<Node<'_>> {
    if branch.kind() == "statement_block" {
        named_statements(branch)
    } else {
        vec![branch]
    }
}

/// Tier 2 Diagnostic: `if (c) { ...; return; } else { <2+ statements or nested control> }`.
/// Callers restrict to statement lists and skip `else if` members; chain heads and braceless
/// `else` bodies are skipped here.
fn check_redundant_else(file: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cons), Some(alt_clause)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let Some(alt_body) = named_statements(alt_clause)
        .first()
        .copied()
        .filter(|b| b.kind() == "statement_block")
    else {
        return;
    };
    let exits = branch_statements(cons)
        .last()
        .is_some_and(|last| EXIT_KINDS.contains(&last.kind()));
    if !exits {
        return;
    }
    let nontrivial = match named_statements(alt_body)[..] {
        [] => false,
        [only] => CONTROL_KINDS.contains(&only.kind()),
        _ => true,
    };
    if nontrivial {
        findings.push(redundant_else(file, alt_clause));
    }
}

/// Tier 1 Safe: Simplify `if (bool_expr) { return true; } else { return false; }`
/// ONLY when:
/// - Not part of an `else if` chain
/// - Zero comments anywhere inside the entire `if_statement`
/// - Condition is single-line and statically guaranteed boolean (no JS ASI or truthiness drift)
fn check_redundant_bool_if(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let Some(cond) = node.child_by_field_name("condition") else {
        return;
    };
    let Some(cons) = node.child_by_field_name("consequence") else {
        return;
    };
    // Require the `if` body to be a `{}` block or explicitly terminated by `;`.
    // Removing `else {}` after a braceless, semicolon-free statement (e.g. `if (a) run(1)`)
    // would let ASI join it with a following `(...)` or `[...]` line and change behavior.
    let cons_terminated = cons.kind() == "statement_block"
        || cons.kind() == "empty_statement"
        || ends_with_semicolon_token(cons);
    if !cons_terminated {
        return;
    }
    let Some(alt_clause) = node.child_by_field_name("alternative") else {
        return;
    };
    if alt_clause.kind() != "else_clause" {
        return;
    }
    let Some(alt_body) = alt_clause.named_child(0) else {
        return;
    };
    if alt_body.kind() == "if_statement" {
        return;
    }

    let Some(then_bool) = single_return_bool_literal(cons, source) else {
        return;
    };
    let Some(else_bool) = single_return_bool_literal(alt_body, source) else {
        return;
    };
    if then_bool == else_bool {
        return;
    }

    let inner_cond = unwrap_parens(cond);
    if !is_guaranteed_bool_expr(inner_cond, source) {
        return;
    }

    let cond_text = node_text(inner_cond, source).trim();
    if cond_text.contains('\n') || cond_text.contains('\r') {
        return;
    }
    // Only walk candidates, but protect the entire construct, including the gap before `else`.
    if has_any_comment(node) {
        return;
    }

    let replacement = if then_bool {
        format!("return {cond_text};")
    } else {
        format!("return !({cond_text});")
    };

    findings.push(Finding {
        rule_id: "expr/redundant-bool".to_string(),
        tier: Tier::Safe,
        severity: Severity::Low,
        file: file.to_string(),
        span: Span::from_node(node),
        message: format!("Simplify redundant boolean if/else to `{replacement}`."),
        rationale: "The condition is already a guaranteed boolean expression; branching solely to return true/false is boilerplate.".to_string(),
        edit: Some(TextEdit {
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            replacement,
            rule_id: "expr/redundant-bool".to_string(),
        }),
    });
}

/// Tier 1 Safe: Remove empty `else {}` blocks with zero statements and zero comments,
/// ONLY when the enclosing `if` is inside a braced block/program (never creating a dangling `else`).
fn check_empty_else_block(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let Some(cons) = node.child_by_field_name("consequence") else {
        return;
    };
    // Require the `if` body to be a `{}` block or explicitly terminated by `;`.
    // Removing `else {}` after a braceless, semicolon-free statement (e.g. `if (a) run(1)`)
    // would let ASI join it with a following `(...)` or `[...]` line and change behavior.
    let cons_terminated = cons.kind() == "statement_block"
        || cons.kind() == "empty_statement"
        || ends_with_semicolon_token(cons);
    if !cons_terminated {
        return;
    }
    let Some(alt_clause) = node.child_by_field_name("alternative") else {
        return;
    };
    if alt_clause.kind() != "else_clause" {
        return;
    }
    let Some(alt_body) = alt_clause.named_child(0) else {
        return;
    };
    if alt_body.kind() != "statement_block" {
        return;
    }
    if alt_body.named_child_count() > 0 || has_any_comment(alt_clause) {
        return;
    }

    // Do not erase comments located between `}` of the `if` body and `else`.
    if let Some(gap) = source.get(cons.end_byte()..alt_clause.start_byte())
        && (gap.contains("//") || gap.contains("/*"))
    {
        return;
    }

    findings.push(Finding {
        rule_id: "syntax/empty-block".to_string(),
        tier: Tier::Safe,
        severity: Severity::Low,
        file: file.to_string(),
        span: Span::from_node(alt_clause),
        message: "Remove empty `else {}` block.".to_string(),
        rationale: "An empty else branch has no runtime effect.".to_string(),
        edit: Some(TextEdit {
            start_byte: cons.end_byte(),
            end_byte: alt_clause.end_byte(),
            replacement: String::new(),
            rule_id: "syntax/empty-block".to_string(),
        }),
    });
}

/// Tier 2 Diagnostic: Flag consecutive `const res = expr; return res;` (untyped).
fn check_single_use_return_temp(
    file: &str,
    source: &str,
    block: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    let stmts = named_statements(block);
    if stmts.len() < 2 {
        return;
    }
    for pair in stmts.windows(2) {
        let decl = pair[0];
        let ret = pair[1];
        if decl.kind() != "lexical_declaration" || ret.kind() != "return_statement" {
            continue;
        }
        let mut dc = decl.walk();
        let declarators: Vec<Node<'_>> = decl
            .named_children(&mut dc)
            .filter(|n| n.kind() == "variable_declarator")
            .collect();
        if declarators.len() != 1 {
            continue;
        }
        let d = declarators[0];
        if d.child_by_field_name("type").is_some() {
            continue;
        }
        let Some(name_node) = d.child_by_field_name("name") else {
            continue;
        };
        if name_node.kind() != "identifier" {
            continue;
        }
        let Some(ret_expr) = ret.named_child(0) else {
            continue;
        };
        if ret_expr.kind() != "identifier" {
            continue;
        }

        let var_name = node_text(name_node, source);
        let ret_name = node_text(ret_expr, source);
        if var_name == ret_name {
            findings.push(Finding {
                rule_id: "expr/single-use-return-temp".to_string(),
                tier: Tier::Diagnostic,
                severity: Severity::Low,
                file: file.to_string(),
                span: Span::from_node(decl),
                message: format!(
                    "Variable `{var_name}` is assigned and immediately returned on the next line."
                ),
                rationale: "Returning the expression directly avoids unnecessary temporary variables unless the name adds domain clarity.".to_string(),
                edit: None,
            });
        }
    }
}

// The outer traversal starts one measurement at each of these boundaries;
// the measurement must stop at exactly the same boundaries.
fn is_function(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "function_expression"
            | "generator_function_declaration"
            | "generator_function"
            | "arrow_function"
            | "method_definition"
    )
}

/// Tier 2 Diagnostic: Flag deep control-flow nesting (>= 4) using an iterative stack.
fn check_deep_nesting(file: &str, source: &str, fn_node: Node<'_>, findings: &mut Vec<Finding>) {
    let Some(body) = fn_node.child_by_field_name("body") else {
        return;
    };
    let max_depth = measure_ts_nesting_iter(body);
    let threshold = nesting_threshold();
    if max_depth >= threshold {
        let name = fn_node
            .child_by_field_name("name")
            .map(|n| node_text(n, source))
            .unwrap_or("<anonymous>");
        findings.push(Finding {
            rule_id: "complexity/deep-nesting".to_string(),
            tier: Tier::Diagnostic,
            severity: Severity::Medium,
            file: file.to_string(),
            span: Span::from_node(fn_node),
            message: format!(
                "Function `{name}` reaches control-flow nesting depth {max_depth} (threshold: {threshold})."
            ),
            rationale: "Deeply nested branches can usually be flattened with early returns / guard clauses.".to_string(),
            edit: None,
        });
    }
}

fn measure_ts_nesting_iter(root: Node<'_>) -> usize {
    let mut max_d = 0usize;
    let mut stack = vec![(root, 0, false)];
    let mut cursor = root.walk();

    while let Some((node, depth, in_else)) = stack.pop() {
        let kind = node.kind();
        let next_depth = match kind {
            "if_statement" if in_else => depth,
            "if_statement" | "for_statement" | "for_in_statement" | "while_statement"
            | "do_statement" | "switch_statement" | "try_statement" => depth + 1,
            _ if is_function(kind) => continue,
            _ => depth,
        };

        if next_depth > max_d {
            max_d = next_depth;
        }

        for child in node.named_children(&mut cursor) {
            stack.push((child, next_depth, kind == "else_clause"));
        }
    }
    max_d
}

/// Tier 2 Diagnostic: Flag verbose JSDoc that merely restates function + parameter names.
fn check_parroting_jsdoc(
    file: &str,
    source: &str,
    fn_node: Node<'_>,
    prev: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    let Some(name_node) = fn_node.child_by_field_name("name") else {
        return;
    };
    let fn_name = node_text(name_node, source);

    if prev.kind() != "comment" {
        return;
    }
    let comment_text = node_text(prev, source);
    if !comment_text.starts_with("/**") {
        return;
    }

    let params = extract_ts_param_names(fn_node, source);
    if is_parroting_docstring(comment_text, fn_name, &params) {
        findings.push(Finding {
            rule_id: "docs/parroting-docstring".to_string(),
            tier: Tier::Diagnostic,
            severity: Severity::Low,
            file: file.to_string(),
            span: Span::from_node(prev),
            message: format!(
                "JSDoc for `{fn_name}` merely repeats its signature and parameter names."
            ),
            rationale:
                "Boilerplate docblocks that restate names/types add clutter and go stale quickly."
                    .to_string(),
            edit: None,
        });
    }
}

/// Kinds that make a forwarded call more than a pass-through.
const NON_THIN_KINDS: &[&str] = &[
    "call_expression",
    "new_expression",
    "arrow_function",
    "function_expression",
    "generator_function",
    "ternary_expression",
    "await_expression",
    "method_definition",
    "class",
];

/// A forwarded call is thin when it is one line and does nothing but pass values along.
/// Chained or nested calls and inline functions carry logic that the helper's name documents.
fn is_thin_call(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.kind() == "call_expression"
        && node.start_position().row == node.end_position().row
        && !node
            .children(&mut cursor)
            .any(|part| has_descendant_kind(part, NON_THIN_KINDS))
}

/// Tier 2 Diagnostic: Non-exported single-call wrapper function used at most once.
fn check_single_use_wrapper(
    file: &str,
    source: &str,
    fn_node: Node<'_>,
    ident_counts: &HashMap<String, usize>,
    findings: &mut Vec<Finding>,
) {
    let Some(name_node) = fn_node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source);
    let Some(body) = fn_node.child_by_field_name("body") else {
        return;
    };
    let stmts = named_statements(body);
    if stmts.len() != 1 || stmts[0].kind() != "return_statement" {
        return;
    }
    let Some(ret_expr) = stmts[0].named_child(0) else {
        return;
    };
    if !is_thin_call(ret_expr) {
        return;
    }

    let uses = ident_counts.get(name).copied().unwrap_or(0);
    if uses <= 2 {
        findings.push(Finding {
            rule_id: "abstraction/single-use-wrapper".to_string(),
            tier: Tier::Diagnostic,
            severity: Severity::Low,
            file: file.to_string(),
            span: Span::from_node(fn_node),
            message: format!(
                "Private helper `{name}` only forwards to a single call and is used at most once."
            ),
            rationale:
                "Single-use pass-through wrappers add indirection without isolating complexity."
                    .to_string(),
            edit: None,
        });
    }
}

/// Tier 2 Diagnostic: Newly written function duplicates an exported utility in the same language family.
fn check_reinvented_util(
    file: &str,
    source: &str,
    fn_node: Node<'_>,
    util_map: &HashMap<&str, &UtilitySymbol>,
    findings: &mut Vec<Finding>,
) {
    let Some(name_node) = fn_node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source);
    let norm = normalize_symbol_name(name);
    if norm.len() < 4 {
        return;
    }
    if let Some(existing) = util_map.get(norm.as_str()) {
        findings.push(Finding {
            rule_id: "duplication/reinvented-util".to_string(),
            tier: Tier::Diagnostic,
            severity: Severity::Medium,
            file: file.to_string(),
            span: Span::from_node(fn_node),
            message: format!(
                "Function `{name}` may duplicate existing utility `{}` in `{}:{}`.",
                existing.name, existing.file, existing.line
            ),
            rationale: "Reusing the repository's existing utility prevents drift and duplicate maintenance.".to_string(),
            edit: None,
        });
    }
}

fn extract_ts_param_names(fn_node: Node<'_>, source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let Some(params) = fn_node.child_by_field_name("parameters") else {
        return names;
    };
    let mut stack = vec![(params, false)];
    while let Some((n, direct_param)) = stack.pop() {
        if matches!(n.kind(), "required_parameter" | "optional_parameter") {
            if let Some(pat) = n.child_by_field_name("pattern")
                && pat.kind() == "identifier"
            {
                names.push(node_text(pat, source).to_string());
            }
        } else if n.kind() == "identifier" && direct_param {
            names.push(node_text(n, source).to_string());
        } else {
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                stack.push((ch, n == params));
            }
        }
    }
    names
}

fn count_identifiers(root: Node<'_>, source: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "identifier" {
            *counts.entry(node_text(n, source).to_string()).or_insert(0) += 1;
        } else {
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                stack.push(ch);
            }
        }
    }
    counts
}

fn named_statements<'a>(block: Node<'a>) -> Vec<Node<'a>> {
    let mut cursor = block.walk();
    block
        .named_children(&mut cursor)
        .filter(|n| n.kind() != "comment")
        .collect()
}

fn has_any_comment(node: Node<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "comment" {
            return true;
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
    false
}

fn single_return_bool_literal(node: Node<'_>, source: &str) -> Option<bool> {
    let stmt = if node.kind() == "statement_block" {
        let stmts = named_statements(node);
        if stmts.len() != 1 {
            return None;
        }
        stmts[0]
    } else {
        node
    };
    if stmt.kind() != "return_statement" {
        return None;
    }
    let expr = stmt.named_child(0)?;
    match expr.kind() {
        "true" => Some(true),
        "false" => Some(false),
        _ => match node_text(expr, source).trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
    }
}

fn unwrap_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        if let Some(inner) = node.named_child(0) {
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn ends_with_semicolon_token(node: Node<'_>) -> bool {
    let mut idx = node.child_count();
    while idx > 0 {
        idx -= 1;
        if let Some(ch) = node.child(idx) {
            if ch.kind() == "comment" {
                continue;
            }
            return ch.kind() == ";";
        }
    }
    false
}

fn is_guaranteed_bool_expr(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    while let Some(raw) = stack.pop() {
        let node = unwrap_parens(raw);
        match node.kind() {
            "true" | "false" => {}
            "unary_expression" => {
                let is_not = node
                    .child_by_field_name("operator")
                    .is_some_and(|op| node_text(op, source) == "!");
                if !is_not {
                    return false;
                }
            }
            "binary_expression" => {
                let op = node
                    .child_by_field_name("operator")
                    .map(|o| node_text(o, source))
                    .unwrap_or("");
                match op {
                    "===" | "!==" | "==" | "!=" | "<" | "<=" | ">" | ">=" | "instanceof" | "in" => {
                    }
                    "&&" | "||" => {
                        let (Some(l), Some(r)) = (
                            node.child_by_field_name("left"),
                            node.child_by_field_name("right"),
                        ) else {
                            return false;
                        };
                        stack.push(r);
                        stack.push(l);
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use crate::lang::parse_source;
    use crate::model::Language;
    use crate::{analyze_source_snippet, clean_source_snippet};

    #[test]
    fn only_thin_forwarding_wrappers_are_reported() {
        let flagged = |body: &str| {
            let src = format!(
                "async function wrap(x: any) {{\n  return {body};\n}}\nexport const y = wrap(1);\n"
            );
            let parsed = parse_source(&src, Language::TypeScript).unwrap();
            assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
            analyze_source_snippet("src/app.ts", &src, Language::TypeScript)
                .unwrap()
                .iter()
                .any(|f| f.rule_id == "abstraction/single-use-wrapper")
        };
        for thin in ["Math.abs(x)", "x.trim()", "send(x.id, { retry: true })"] {
            assert!(flagged(thin), "{thin}");
        }
        for logic in [
            "x.split(\",\").map(Number).join(\" \")",
            "Math.abs(Number(x))",
            "wrapAsync(() => x)",
            "wrapAsync(function () {})",
            "wrapAsync(function* () {})",
            "format(new Date(x))",
            "send(x ? 1 : 2)",
            "send(await x)",
            "register({ get() { return x; } })",
            "register(class { id = 1; })",
            "send({\n    id: x,\n  })",
        ] {
            assert!(!flagged(logic), "{logic}");
        }
    }

    fn count(src: &str, rule: &str) -> usize {
        let parsed = parse_source(src, Language::TypeScript).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet("src/app.ts", src, Language::TypeScript)
            .unwrap()
            .iter()
            .filter(|f| f.rule_id == rule)
            .count()
    }

    #[test]
    fn empty_catch_flags_only_silent_handlers() {
        for flagged in [
            "export function f() {\n  try {\n    run();\n  } catch (err) {\n  }\n}\n",
            "export function f() {\n  try {\n    run();\n  } catch {}\n}\n",
            "export function f() {\n  try {\n    run();\n  } catch (err) {} finally {\n    done();\n  }\n}\n",
        ] {
            assert_eq!(count(flagged, "control/empty-catch"), 1, "{flagged}");
        }
        for kept in [
            "export function f() {\n  try {\n    run();\n  } catch (err) {\n    // expected: optional feature\n  }\n}\n",
            "export function f() {\n  try {\n    run();\n  } catch { /* best effort */ }\n}\n",
            "export function f() {\n  try {\n    run();\n  } catch (err) {} // intentionally ignored\n}\n",
            "export function f() {\n  try {\n    run();\n    assert.fail(\"expected throw\");\n  } catch (err) {}\n}\n",
            "export function f() {\n  try {\n    run();\n  } catch (err) {\n    log(err);\n  }\n}\n",
            "export function f() {\n  try {\n    run();\n  } finally {\n  }\n}\n",
            "export function f() {\n  try {\n    run();\n  } catch (err) {\n    throw err;\n  }\n}\n",
        ] {
            assert_eq!(count(kept, "control/empty-catch"), 0, "{kept}");
        }
    }

    #[test]
    fn redundant_else_flags_only_nontrivial_else_after_exit() {
        let wrap =
            |body: &str| format!("export function f(x: number, xs: number[]) {{\n{body}\n}}\n");
        for flagged in [
            "  if (!x) {\n    return null;\n  } else {\n    const y = x * 2;\n    return y + 1;\n  }",
            "  if (x < 0) {\n    throw new Error(\"neg\");\n  } else {\n    run(x);\n    run(x);\n  }",
            "  for (const v of xs) {\n    if (v) {\n      log(v);\n      continue;\n    } else {\n      run(v);\n      run(x);\n    }\n  }",
            "  while (x) {\n    if (x > 3) break; else {\n      run(x);\n      x--;\n    }\n  }",
            "  if (!x) {\n    return;\n  } else {\n    for (const v of xs) {\n      run(v);\n    }\n  }",
            "  if (!x) {\n    return;\n  } else {\n    if (xs.length) {\n      run(x);\n    }\n  }",
        ] {
            assert_eq!(
                count(&wrap(flagged), "control/redundant-else"),
                1,
                "{flagged}"
            );
        }
        for kept in [
            // Symmetric one-statement branches read as a two-way choice.
            "  if (x) {\n    return 1;\n  } else {\n    return 2;\n  }",
            "  if (x) return 1; else run(x);",
            // `else if` chains.
            "  if (x > 1) {\n    return 1;\n  } else if (x > 0) {\n    run(x);\n    run(x);\n  } else {\n    run(x);\n    run(x);\n  }",
            // Empty `else` belongs to `syntax/empty-block`.
            "  if (x) {\n    return 1;\n  } else {\n  }",
            // The `if` branch does not exit.
            "  if (x) {\n    run(x);\n  } else {\n    run(x);\n    run(x);\n  }",
            "  if (x) {\n    if (xs.length) return;\n  } else {\n    run(x);\n    run(x);\n  }",
            // Braceless outer control-flow statements would lose their scope if `else` were dropped.
            "  for (const v of xs)\n    if (v < 0) {\n      continue;\n    } else {\n      run(v);\n      run(x);\n    }",
            // Braceless `else` body is not a block.
            "  if (!x) return; else for (const v of xs) { run(v); }",
        ] {
            assert_eq!(count(&wrap(kept), "control/redundant-else"), 0, "{kept}");
        }
    }

    #[test]
    fn unreachable_code_flags_once_per_tail_and_skips_hoisted_declarations() {
        for (src, expected) in [
            (
                "export function f(x: number) {\n  return x;\n  const a = 1;\n  const b = 2;\n}\n",
                1,
            ),
            (
                "export function f(x: number) {\n  throw new Error('boom');\n  console.log(x);\n}\n",
                1,
            ),
            (
                "export function f(xs: number[]) {\n  for (const x of xs) {\n    if (x > 0) {\n      break;\n      log(x);\n    }\n    continue;\n    log(x);\n  }\n}\n",
                2,
            ),
            (
                "export function f(x: number) {\n  switch (x) {\n    case 1:\n      return 10;\n      log(x);\n    case 2:\n      break;\n    default:\n      throw new Error('x');\n      cleanup();\n  }\n}\n",
                2,
            ),
            // Hoisted function followed by an actual executable statement still flags the dead statement.
            (
                "export function f() {\n  return helper();\n  function helper() { return 1; }\n  const dead = 2;\n}\n",
                1,
            ),
            // Hoisted declarations and empty statements are skipped.
            (
                "export function f() {\n  return helper();\n  function helper() { return 1; }\n  function* gen() { yield 1; }\n  type T = number;\n  interface I { a: number; }\n  declare const ext: number;\n  var hoisted: number;\n  ;\n}\n",
                0,
            ),
            // Initialized `var` and uninitialized `let` are still unreachable.
            ("export function f() {\n  return 1;\n  var x = 1;\n}\n", 1),
            (
                "export function f() {\n  return 1;\n  var a, b = 1;\n}\n",
                1,
            ),
            (
                "export function f() {\n  return 1;\n  let x: number;\n}\n",
                1,
            ),
            // Switch case with only a value and a clean exit is not flagged.
            (
                "export function f(x: number) {\n  switch (x) {\n    case 1:\n      return 1;\n    default:\n      return 2;\n  }\n}\n",
                0,
            ),
        ] {
            assert_eq!(count(src, "control/unreachable-code"), expected, "{src}");
        }
    }

    #[test]
    fn identical_branches_skips_chains_comments_and_suppresses_redundant_else() {
        for flagged in [
            "export function f(vip: boolean, price: number) {\n  if (vip) {\n    return price * 0.9;\n  } else {\n    return price * 0.9;\n  }\n}\n",
            "export function f(ok: boolean, x: number) {\n  if (ok) {\n    const y = x + 1;\n    return y;\n  } else {\n    const y = x + 1;\n    return y;\n  }\n}\n",
            "export function f(ok: boolean) {\n  if (ok) return 1; else return 1;\n}\n",
            "export function f(ok: boolean) {\n  if (ok) {\n    return true;\n  } else {\n    return true;\n  }\n}\n",
        ] {
            assert_eq!(count(flagged, "control/identical-branches"), 1, "{flagged}");
            assert_eq!(count(flagged, "control/redundant-else"), 0, "{flagged}");
        }
        for kept in [
            // Different code.
            "export function f(vip: boolean, price: number) {\n  if (vip) {\n    return price * 0.8;\n  } else {\n    return price * 0.9;\n  }\n}\n",
            // `else if` chain head and member are skipped.
            "export function f(a: boolean, b: boolean) {\n  if (a) {\n    return 1;\n  } else if (b) {\n    return 1;\n  } else {\n    return 1;\n  }\n}\n",
            // Commented branches are preserved.
            "export function f(ok: boolean) {\n  if (ok) {\n    // primary path\n    return 1;\n  } else {\n    return 1;\n  }\n}\n",
            "export function f(ok: boolean) {\n  if (ok) {\n    return 1;\n  } else {\n    // fallback path\n    return 1;\n  }\n}\n",
            // Empty branches belong to `syntax/empty-block`, not identical branches.
            "export function f(ok: boolean) {\n  if (ok) {\n  } else {\n  }\n}\n",
            "export function f(ok: boolean) {\n  if (ok) ; else ;\n}\n",
            // ASI splits `return\n 1` into `return;` + `1`, structurally distinct from `return 1`.
            "export function f(cond: boolean) {\n  if (cond) {\n    const f = () => { return\n 1 };\n  } else {\n    const f = () => { return 1 };\n  }\n}\n",
        ] {
            assert_eq!(count(kept, "control/identical-branches"), 0, "{kept}");
        }
    }

    #[test]
    fn bool_literal_compare_rewrites_safely_and_is_idempotent() {
        for (before, expected_after) in [
            (
                "export function isAdult(age: number): boolean {\n  return (age >= 18) === true;\n}\n",
                "export function isAdult(age: number): boolean {\n  return age >= 18;\n}\n",
            ),
            (
                "export function isMinor(age: number): boolean {\n  return (age >= 18) === false;\n}\n",
                "export function isMinor(age: number): boolean {\n  return !(age >= 18);\n}\n",
            ),
            (
                "export function check(a: number, b: number): boolean {\n  return true !== (a < b);\n}\n",
                "export function check(a: number, b: number): boolean {\n  return !(a < b);\n}\n",
            ),
            (
                "export function check(a: number, b: number): boolean {\n  return false !== (a === b);\n}\n",
                "export function check(a: number, b: number): boolean {\n  return a === b;\n}\n",
            ),
            (
                "export function check(x: unknown): boolean {\n  return (!x) == true;\n}\n",
                "export function check(x: unknown): boolean {\n  return !x;\n}\n",
            ),
            // Precedence preservation inside `&&`.
            (
                "export function check(c: boolean, a: number, b: number): boolean {\n  return c && (a > 0 || b > 0) === true;\n}\n",
                "export function check(c: boolean, a: number, b: number): boolean {\n  return c && (a > 0 || b > 0);\n}\n",
            ),
            (
                "export function check(c: boolean, a: number, b: number): boolean {\n  return c && (a > 0 || b > 0) === false;\n}\n",
                "export function check(c: boolean, a: number, b: number): boolean {\n  return c && !(a > 0 || b > 0);\n}\n",
            ),
            // Nested comparisons converge cleanly across passes.
            (
                "export function check(a: number, b: number): boolean {\n  return ((a > b) === true) === false;\n}\n",
                "export function check(a: number, b: number): boolean {\n  return !(a > b);\n}\n",
            ),
            // Token-merging guard keeps parens when adjacent to a keyword like `return`.
            (
                "export function check(a: number, b: number): boolean {\n  return(a > b) === true;\n}\n",
                "export function check(a: number, b: number): boolean {\n  return(a > b);\n}\n",
            ),
            // `for`-loop `[~In]` restriction keeps parens around unparenthesized `in`.
            (
                "export function check(obj: object) {\n  for (let x = ('a' in obj) === true; x; x = false) {}\n}\n",
                "export function check(obj: object) {\n  for (let x = ('a' in obj); x; x = false) {}\n}\n",
            ),
            (
                "export function check(obj: object) {\n  let x = false;\n  for (x = ('a' in obj) === true; x; x = false) {}\n}\n",
                "export function check(obj: object) {\n  let x = false;\n  for (x = ('a' in obj); x; x = false) {}\n}\n",
            ),
            // `expression_statement` leading keywords/braces keep outer parens.
            (
                "(function() {} instanceof Function) === true;\n",
                "(function() {} instanceof Function);\n",
            ),
            (
                "(async function() {} instanceof Function) === true;\n",
                "(async function() {} instanceof Function);\n",
            ),
            (
                "(class {} instanceof Function) === true;\n",
                "(class {} instanceof Function);\n",
            ),
            ("(let[0] > 1) === true;\n", "(let[0] > 1);\n"),
        ] {
            let res = clean_source_snippet("src/app.ts", before, Language::TypeScript).unwrap();
            assert!(
                res.findings
                    .iter()
                    .any(|f| f.rule_id == "expr/bool-literal-compare"),
                "expected finding for:\n{before}"
            );
            assert_eq!(res.cleaned, expected_after, "before:\n{before}");
            let second =
                clean_source_snippet("src/app.ts", &res.cleaned, Language::TypeScript).unwrap();
            assert_eq!(second.cleaned, expected_after, "not idempotent:\n{before}");
            assert_eq!(
                count(&res.cleaned, "expr/bool-literal-compare"),
                0,
                "remaining finding after clean:\n{}",
                res.cleaned
            );
        }

        // Negative controls: non-provable bools, literal-vs-literal, comments, multiline.
        for kept in [
            "export function f(x: any) {\n  return x === true;\n}\n",
            "export function f(x: boolean) {\n  return x === false;\n}\n",
            "export function f() {\n  return true === true;\n}\n",
            "export function f() {\n  return false === false;\n}\n",
            "export function f(x: number) {\n  return isValid(x) === true;\n}\n",
            "export function f(a: any, b: any) {\n  return (a || b) === true;\n}\n",
            "export function f(a: number, b: number) {\n  return (a > b) /* keep */ === true;\n}\n",
            "export function f(a: number, b: number) {\n  return (\n    a > b\n  ) === true;\n}\n",
        ] {
            assert_eq!(count(kept, "expr/bool-literal-compare"), 0, "{kept}");
        }
    }
}
