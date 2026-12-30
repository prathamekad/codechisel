use crate::lang::node_text;
use crate::model::{Finding, Language, Severity, Span, TextEdit, Tier, UtilitySymbol};
use crate::rules::{
    bool_literal_compare, empty_catch, has_descendant_kind, identical_branches, is_fail_callee,
    is_parroting_docstring, nesting_threshold, nodes_structurally_equal, normalize_symbol_name,
    redundant_else, safe_fix, standalone_line_span, unreachable_code, would_merge_adjacent_token,
};
use std::collections::HashMap;
use tree_sitter::Node;

pub fn check_py(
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

    // Iterative pre-order walk so deeply nested ASTs never overflow the stack.
    let mut stack = vec![(root, "", false, false)];
    let mut cursor = root.walk();
    while let Some((node, parent_kind, in_class, decorated)) = stack.pop() {
        let kind = node.kind();
        match kind {
            "try_statement" => {
                check_noop_try_except(file, source, node, findings);
                check_empty_except(file, source, node, findings);
            }
            "if_statement" => {
                check_redundant_bool_if(file, source, node, findings);
                check_empty_else_pass(file, source, node, findings);
                if !check_identical_branches(file, source, node, findings) {
                    check_redundant_else(file, node, findings);
                }
            }
            "block" => {
                check_redundant_pass(file, source, node, findings);
                check_unreachable_code(file, node, findings);
                check_single_use_return_temp(file, source, node, findings);
            }
            "comparison_operator" => {
                check_bool_literal_compare(file, source, node, parent_kind, findings);
            }
            "function_definition" => {
                check_deep_nesting(file, source, node, findings);
                check_parroting_py_docstring(file, source, node, findings);
                // A decorator such as `@functools.cache` adds behavior of its own.
                if !in_class && !decorated {
                    check_single_use_wrapper(file, source, node, &ident_counts, findings);
                }
                if !in_class {
                    check_reinvented_util(file, source, node, &util_map, findings);
                }
            }
            _ => {}
        }

        // Track the closest enclosing scope without walking back to the root.
        let child_in_class = match kind {
            "class_definition" => true,
            "function_definition" => false,
            _ => in_class,
        };
        let child_decorated = kind == "decorated_definition";
        let first = stack.len();
        stack.extend(
            node.named_children(&mut cursor)
                .map(|ch| (ch, kind, child_in_class, child_decorated)),
        );
        stack[first..].reverse();
    }
}

/// Tier 2 Diagnostic: Report no-op `try: ... except ...: raise`.
/// Kept in Tier 2 because unwrapping can corrupt multi-line triple-quoted string
/// indentation, drop traceback frames on `raise e`, or drop comments on `try:`.
fn check_noop_try_except(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.named_children(&mut cursor).collect();

    let mut except_clauses = Vec::new();
    for ch in children {
        match ch.kind() {
            "except_clause" => except_clauses.push(ch),
            "else_clause" | "finally_clause" | "except_group_clause" => return,
            _ => {}
        }
    }
    if except_clauses.len() != 1 {
        return;
    }
    let except = except_clauses[0];
    // Never flag Python 3.11+ `except*` (ExceptionGroup has different semantics).
    if node_text(except, source)
        .trim_start()
        .starts_with("except*")
    {
        return;
    }
    if has_any_comment(except) {
        return;
    }

    let mut ec = except.walk();
    let Some(except_body) = except.named_children(&mut ec).find(|n| n.kind() == "block") else {
        return;
    };

    let except_stmts = named_statements(except_body);
    if except_stmts.len() != 1 || except_stmts[0].kind() != "raise_statement" {
        return;
    }

    let raise_stmt = except_stmts[0];
    let is_bare_raise = raise_stmt.named_child_count() == 0;
    let is_matching_reraise = if raise_stmt.named_child_count() == 1 {
        let raised = node_text(raise_stmt.named_child(0).unwrap(), source).trim();
        extract_except_alias(except, source).as_deref() == Some(raised)
    } else {
        false
    };

    if !is_bare_raise && !is_matching_reraise {
        return;
    }

    findings.push(Finding {
        rule_id: "control/noop-try-catch".to_string(),
        tier: Tier::Diagnostic,
        severity: Severity::Medium,
        file: file.to_string(),
        span: Span::from_node(node),
        message: "No-op try/except only re-raises the exception unchanged.".to_string(),
        rationale: "Catching an exception solely to re-raise adds nesting; unwrap carefully while preserving multiline strings and traceback expectations.".to_string(),
        edit: None,
    });
}

fn extract_except_alias(except_clause: Node<'_>, source: &str) -> Option<String> {
    let mut c = except_clause.walk();
    for ch in except_clause.named_children(&mut c) {
        if ch.kind() == "as_pattern" {
            let mut ac = ch.walk();
            for sub in ch.named_children(&mut ac) {
                if sub.kind() == "as_pattern_target" {
                    return Some(node_text(sub, source).trim().to_string());
                }
            }
        }
    }
    None
}

/// `pass` or `...` as the only statement of a block.
fn is_placeholder_body(block: Node<'_>) -> bool {
    let [stmt] = named_statements(block)[..] else {
        return false;
    };
    match stmt.kind() {
        "pass_statement" => true,
        "expression_statement" => {
            stmt.named_child_count() == 1
                && stmt.named_child(0).is_some_and(|n| n.kind() == "ellipsis")
        }
        _ => false,
    }
}

/// Visual column width using Python's 8-column tab stops (matching `tree-sitter-python`).
fn leading_visual_indent(line: &str) -> usize {
    let mut col = 0;
    for b in line.bytes() {
        match b {
            b' ' => col += 1,
            b'\t' => col += 8 - (col % 8),
            _ => break,
        }
    }
    col
}

/// A trailing comment can sit outside the clause node: on the rest of its last line, or on
/// the following lines while they stay indented deeper than the `except` keyword.
fn has_trailing_comment(source: &str, clause: Node<'_>) -> bool {
    let rest = source.get(clause.end_byte()..).unwrap_or_default();
    let mut lines = rest.lines();
    if lines
        .next()
        .is_some_and(|line| line.trim_start_matches([' ', '\t', ';']).starts_with('#'))
    {
        return true;
    }
    let line_start = source[..clause.start_byte()]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let indent = leading_visual_indent(&source[line_start..clause.start_byte()]);
    lines
        .filter(|line| !line.trim().is_empty())
        .take_while(|line| leading_visual_indent(line) > indent)
        .any(|line| line.trim_start().starts_with('#'))
}

fn try_ends_with_fail(try_node: Node<'_>, source: &str) -> bool {
    let Some(body) = try_node.child_by_field_name("body") else {
        return false;
    };
    let stmts = named_statements(body);
    let Some(last) = stmts.last().filter(|s| s.kind() == "expression_statement") else {
        return false;
    };
    let Some(call) = last.named_child(0).filter(|n| n.kind() == "call") else {
        return false;
    };
    call.child_by_field_name("function")
        .is_some_and(|callee| is_fail_callee(node_text(callee, source)))
}

/// Tier 2 Diagnostic: `except ...: pass` / `except ...: ...` without any comment.
/// Expected-exception test blocks ending in `fail(...)` / `pytest.fail(...)` are skipped.
fn check_empty_except(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if try_ends_with_fail(node, source) {
        return;
    }
    let mut cursor = node.walk();
    let silent = node.named_children(&mut cursor).filter(|ch| {
        ch.kind() == "except_clause" && !has_any_comment(*ch) && !has_trailing_comment(source, *ch)
    });
    for except in silent {
        let mut ec = except.walk();
        let body = except.named_children(&mut ec).find(|n| n.kind() == "block");
        if body.is_some_and(is_placeholder_body) {
            findings.push(empty_catch(file, except));
        }
    }
}

/// Statements after which control never reaches the next statement of the block.
const EXIT_KINDS: &[&str] = &[
    "return_statement",
    "raise_statement",
    "break_statement",
    "continue_statement",
];

/// Tier 1 Safe: Remove standalone `pass` lines in blocks that already have at least one
/// other non-`pass` statement. Preserves sole `pass` blocks, inline comments, and
/// semicolon-joined statements.
fn check_redundant_pass(file: &str, source: &str, block: Node<'_>, findings: &mut Vec<Finding>) {
    let stmts = named_statements(block);
    if stmts.len() < 2 || !stmts.iter().any(|s| s.kind() != "pass_statement") {
        return;
    }
    for stmt in stmts {
        if stmt.kind() != "pass_statement" {
            continue;
        }
        let Some((line_start, line_end)) =
            standalone_line_span(source, stmt.start_byte(), stmt.end_byte())
        else {
            continue;
        };
        let prev_line_continues = source
            .get(..line_start)
            .and_then(|before| before.strip_suffix('\n'))
            .map(|before| before.strip_suffix('\r').unwrap_or(before))
            .is_some_and(|before| before.ends_with('\\'));
        if prev_line_continues {
            continue;
        }
        findings.push(safe_fix(
            "syntax/redundant-pass",
            file,
            Span::from_node(stmt),
            (line_start, line_end),
            String::new(),
            "Remove redundant `pass` statement.".to_string(),
            "A `pass` statement in a block with other executable statements has no runtime effect.",
        ));
    }
}

/// Tier 2 Diagnostic: Report the first unreachable executable statement after an
/// unconditional exit (`return`, `raise`, `break`, `continue`) inside a Python block.
/// Skips `pass_statement` so `return x\npass` is owned solely by `syntax/redundant-pass`.
fn check_unreachable_code(file: &str, block: Node<'_>, findings: &mut Vec<Finding>) {
    let mut exited = false;
    for stmt in named_statements(block) {
        if !exited {
            exited = EXIT_KINDS.contains(&stmt.kind());
            continue;
        }
        if stmt.kind() == "pass_statement" {
            continue;
        }
        findings.push(unreachable_code(file, stmt));
        return;
    }
}

/// Tier 2 Diagnostic: Report standalone two-way `if`/`else` whose branches execute identical code.
fn check_identical_branches(
    file: &str,
    source: &str,
    node: Node<'_>,
    findings: &mut Vec<Finding>,
) -> bool {
    let mut c = node.walk();
    let clauses: Vec<Node<'_>> = node.named_children(&mut c).collect();
    if clauses.iter().any(|ch| ch.kind() == "elif_clause") {
        return false;
    }
    let Some(&else_clause) = clauses.iter().find(|ch| ch.kind() == "else_clause") else {
        return false;
    };
    let (Some(cons), Some(alt_body)) = (
        node.child_by_field_name("consequence"),
        else_clause.child_by_field_name("body"),
    ) else {
        return false;
    };
    let cons_stmts = named_statements(cons);
    let alt_stmts = named_statements(alt_body);
    if cons_stmts.is_empty()
        || cons_stmts.iter().all(|s| s.kind() == "pass_statement")
        || !nodes_structurally_equal(&cons_stmts, &alt_stmts, source, &["comment"])
    {
        return false;
    }
    let has_branch_comment = clauses.iter().any(|ch| ch.kind() == "comment")
        || has_any_comment(cons)
        || has_any_comment(else_clause)
        || has_trailing_comment(source, else_clause);
    if has_branch_comment {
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

/// Tier 1 Safe: Simplify non-chained comparisons of provably boolean Python expressions
/// against `True` or `False` while preserving operator precedence.
fn check_bool_literal_compare(
    file: &str,
    source: &str,
    node: Node<'_>,
    parent_kind: &str,
    findings: &mut Vec<Finding>,
) {
    if node.start_position().row != node.end_position().row || has_any_comment(node) {
        return;
    }
    let mut operands = Vec::new();
    let mut ops = Vec::new();
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.is_named() {
            operands.push(ch);
        } else {
            ops.push(node_text(ch, source).trim());
        }
    }
    if operands.len() != 2 {
        return;
    }
    let op = match ops.as_slice() {
        ["=="] => "==",
        ["!="] => "!=",
        ["is"] => "is",
        ["is not"] | ["is", "not"] => "is not",
        _ => return,
    };
    let (other, lit_val) = match (
        bool_literal_value(operands[0]),
        bool_literal_value(operands[1]),
    ) {
        (Some(v), None) => (operands[1], v),
        (None, Some(v)) => (operands[0], v),
        (Some(_), Some(_)) | (None, None) => return,
    };
    let inner = unwrap_parens(other);
    if !is_provably_py_bool(inner, source) {
        return;
    }

    let keep_positive = matches!(
        (op, lit_val),
        ("==" | "is", true) | ("!=" | "is not", false)
    );
    let inner_text = node_text(inner, source).trim();
    let mut replacement = format_py_bool_replacement(inner, inner_text, keep_positive, parent_kind);
    if would_merge_adjacent_token(source, node, &replacement) {
        replacement = format!("({replacement})");
    }
    findings.push(bool_literal_compare(
        file,
        node,
        replacement,
        "The compared expression is guaranteed by Python semantics to evaluate to a strict `bool`; comparing it to `True` or `False` is redundant.",
    ));
}

fn format_py_bool_replacement(
    inner: Node<'_>,
    inner_text: &str,
    keep_positive: bool,
    parent_kind: &str,
) -> String {
    let bare_context = matches!(
        parent_kind,
        "parenthesized_expression"
            | "return_statement"
            | "assignment"
            | "if_statement"
            | "elif_clause"
            | "while_statement"
            | "argument_list"
            | "expression_statement"
    );
    if keep_positive {
        return if bare_context || matches!(inner.kind(), "true" | "false") {
            inner_text.to_string()
        } else {
            format!("({inner_text})")
        };
    }
    if bare_context {
        format!("not ({inner_text})")
    } else {
        format!("(not ({inner_text}))")
    }
}

/// A lone nested construct still earns a flatter `else`; any other single statement
/// reads as a symmetric two-way branch and is left alone. A lone `if` is absent on
/// purpose: `else:` around a single `if` is a longhand `elif` chain.
const CONTROL_KINDS: &[&str] = &[
    "for_statement",
    "while_statement",
    "try_statement",
    "with_statement",
    "match_statement",
];

/// Tier 2 Diagnostic: `if c: ...; return` followed by an `else:` holding two or more
/// statements or one nested loop/`try`/`with`/`match`. `elif` chains, including the
/// longhand `else:` + lone `if`, are skipped.
fn check_redundant_else(file: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let mut c = node.walk();
    let clauses: Vec<Node<'_>> = node.named_children(&mut c).collect();
    if clauses.iter().any(|ch| ch.kind() == "elif_clause") {
        return;
    }
    let else_clause = clauses.iter().find(|ch| ch.kind() == "else_clause");
    let (Some(&else_clause), Some(cons)) = (else_clause, node.child_by_field_name("consequence"))
    else {
        return;
    };
    let exits = named_statements(cons)
        .last()
        .is_some_and(|last| EXIT_KINDS.contains(&last.kind()));
    let Some(body) = else_clause.child_by_field_name("body").filter(|_| exits) else {
        return;
    };
    let nontrivial = match named_statements(body)[..] {
        [] => false,
        [only] => CONTROL_KINDS.contains(&only.kind()),
        _ => true,
    };
    if nontrivial {
        findings.push(redundant_else(file, else_clause));
    }
}

/// Tier 1 Safe (when strictly `bool` and single-line) / Tier 2 Diagnostic (for rich comparisons):
/// In Python, `<, <=, >, >=, ==, !=` can return non-bool types (e.g. NumPy `np.bool_`,
/// pandas Series, SQLAlchemy expressions). Only `True`/`False`, `not`, `is`/`is not`,
/// and `in`/`not in` (and `and`/`or` over them) on a single line are provably `bool`.
fn check_redundant_bool_if(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let mut c = node.walk();
    let mut else_clause = None;
    for ch in node.named_children(&mut c) {
        if ch.kind() == "elif_clause" {
            return;
        }
        if ch.kind() == "else_clause" {
            else_clause = Some(ch);
        }
    }
    let Some(else_node) = else_clause else {
        return;
    };
    let Some(cond) = node.child_by_field_name("condition") else {
        return;
    };
    let Some(cons) = node.child_by_field_name("consequence") else {
        return;
    };
    let Some(alt_body) = else_node.child_by_field_name("body") else {
        return;
    };

    let Some(then_bool) = single_return_bool_literal(cons) else {
        return;
    };
    let Some(else_bool) = single_return_bool_literal(alt_body) else {
        return;
    };
    if then_bool == else_bool {
        return;
    }

    let inner_cond = unwrap_parens(cond);
    let cond_text = node_text(inner_cond, source).trim();
    let is_single_line = !cond_text.contains('\n') && !cond_text.contains('\r');

    let safe = is_single_line && is_provably_py_bool(inner_cond, source);
    // Only walk the whole statement for a candidate edit or diagnostic.
    if (!safe && !is_comparison_expr(inner_cond)) || has_any_comment(node) {
        return;
    }

    if safe {
        let replacement = if then_bool {
            format!("return {cond_text}")
        } else {
            format!("return not ({cond_text})")
        };

        findings.push(Finding {
            rule_id: "expr/redundant-bool".to_string(),
            tier: Tier::Safe,
            severity: Severity::Low,
            file: file.to_string(),
            span: Span::from_node(node),
            message: format!("Simplify redundant boolean if/else to `{replacement}`."),
            rationale:
                "The condition is guaranteed by Python semantics to evaluate to a strict `bool`."
                    .to_string(),
            edit: Some(TextEdit {
                start_byte: node.start_byte(),
                end_byte: node.end_byte(),
                replacement,
                rule_id: "expr/redundant-bool".to_string(),
            }),
        });
    } else {
        findings.push(Finding {
            rule_id: "expr/redundant-bool".to_string(),
            tier: Tier::Diagnostic,
            severity: Severity::Low,
            file: file.to_string(),
            span: Span::from_node(node),
            message: "Redundant boolean if/else; simplify to `return bool(...)` or direct return if operands always produce `bool`.".to_string(),
            rationale: "Python rich comparisons (`<`, `>`, `==`, etc.) can return custom non-bool objects (such as NumPy scalars), so this is reported as a diagnostic instead of auto-rewritten.".to_string(),
            edit: None,
        });
    }
}

/// Tier 1 Safe: Remove `else:\n    pass` when the else clause contains only `pass`
/// and no comments precede or sit inside the `else:` block.
fn check_empty_else_pass(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let mut c = node.walk();
    let Some(else_node) = node
        .named_children(&mut c)
        .find(|n| n.kind() == "else_clause")
    else {
        return;
    };
    let Some(body) = else_node.child_by_field_name("body") else {
        return;
    };
    let stmts = named_statements(body);
    if stmts.len() != 1 || stmts[0].kind() != "pass_statement" {
        return;
    }

    // Ensure the `else:` header line itself has no trailing comment (e.g. `else: # pragma: no cover`).
    if let Some(else_text) = source.get(else_node.start_byte()..else_node.end_byte())
        && else_text.contains('#')
    {
        return;
    }

    let Some((ls, le)) = standalone_line_span(source, else_node.start_byte(), else_node.end_byte())
    else {
        return;
    };
    if has_any_comment(else_node) {
        return;
    }

    findings.push(Finding {
        rule_id: "syntax/empty-block".to_string(),
        tier: Tier::Safe,
        severity: Severity::Low,
        file: file.to_string(),
        span: Span::from_node(else_node),
        message: "Remove no-op `else: pass` branch.".to_string(),
        rationale: "An else branch containing only `pass` has no runtime effect.".to_string(),
        edit: Some(TextEdit {
            start_byte: ls,
            end_byte: le,
            replacement: String::new(),
            rule_id: "syntax/empty-block".to_string(),
        }),
    });
}

/// Tier 2 Diagnostic: Flag consecutive `x = expr` immediately followed by `return x`.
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
        let first = pair[0];
        let second = pair[1];
        if first.kind() != "expression_statement" || second.kind() != "return_statement" {
            continue;
        }
        let Some(assign) = first.named_child(0) else {
            continue;
        };
        if assign.kind() != "assignment" {
            continue;
        }
        if assign.child_by_field_name("type").is_some() {
            continue;
        }
        let Some(left) = assign.child_by_field_name("left") else {
            continue;
        };
        if left.kind() != "identifier" {
            continue;
        }
        let Some(ret_expr) = second.named_child(0) else {
            continue;
        };
        if ret_expr.kind() != "identifier" {
            continue;
        }

        let var_name = node_text(left, source);
        let ret_name = node_text(ret_expr, source);
        if var_name == ret_name {
            findings.push(Finding {
                rule_id: "expr/single-use-return-temp".to_string(),
                tier: Tier::Diagnostic,
                severity: Severity::Low,
                file: file.to_string(),
                span: Span::from_node(first),
                message: format!(
                    "Variable `{var_name}` is assigned and immediately returned on the next line."
                ),
                rationale: "Returning the expression directly avoids unnecessary temporary variables unless the name clarifies intent.".to_string(),
                edit: None,
            });
        }
    }
}

/// Tier 2 Diagnostic: Flag deep control-flow nesting (>= 4) using an iterative stack.
fn check_deep_nesting(file: &str, source: &str, fn_node: Node<'_>, findings: &mut Vec<Finding>) {
    let Some(body) = fn_node.child_by_field_name("body") else {
        return;
    };
    let max_depth = measure_py_nesting_iter(body);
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
            rationale: "Deeply nested Python blocks are easier to read when flattened with guard clauses.".to_string(),
            edit: None,
        });
    }
}

fn measure_py_nesting_iter(root: Node<'_>) -> usize {
    let mut max_d = 0usize;
    let mut stack = vec![(root, 0)];
    let mut cursor = root.walk();

    while let Some((node, depth)) = stack.pop() {
        let next_depth = match node.kind() {
            "if_statement" | "for_statement" | "while_statement" | "try_statement"
            | "with_statement" | "match_statement" => depth + 1,
            "function_definition" | "class_definition" => continue,
            _ => depth,
        };
        if next_depth > max_d {
            max_d = next_depth;
        }
        for child in node.named_children(&mut cursor) {
            stack.push((child, next_depth));
        }
    }
    max_d
}

/// Tier 2 Diagnostic: Flag docstrings that merely echo function and parameter names.
fn check_parroting_py_docstring(
    file: &str,
    source: &str,
    fn_node: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    let Some(name_node) = fn_node.child_by_field_name("name") else {
        return;
    };
    let fn_name = node_text(name_node, source);
    let Some(body) = fn_node.child_by_field_name("body") else {
        return;
    };
    let stmts = named_statements(body);
    let Some(first) = stmts.first() else { return };
    if first.kind() != "expression_statement" {
        return;
    }
    let Some(str_node) = first.named_child(0) else {
        return;
    };
    if str_node.kind() != "string" {
        return;
    }

    let doc_text = node_text(str_node, source);
    let params = extract_py_param_names(fn_node, source);
    if is_parroting_docstring(doc_text, fn_name, &params) {
        findings.push(Finding {
            rule_id: "docs/parroting-docstring".to_string(),
            tier: Tier::Diagnostic,
            severity: Severity::Low,
            file: file.to_string(),
            span: Span::from_node(str_node),
            message: format!(
                "Docstring for `{fn_name}` merely repeats its name and parameter names."
            ),
            rationale: "Placeholder docstrings that restate the signature add noise without documenting behavior or contracts.".to_string(),
            edit: None,
        });
    }
}

/// Kinds that make a forwarded call more than a pass-through.
const NON_THIN_KINDS: &[&str] = &[
    "call",
    "lambda",
    "list_comprehension",
    "set_comprehension",
    "dictionary_comprehension",
    "generator_expression",
    "conditional_expression",
    "await",
];

/// A forwarded call is thin when it is one line and does nothing but pass values along.
/// Chained or nested calls and inline functions carry logic that the helper's name documents.
fn is_thin_call(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.kind() == "call"
        && node.start_position().row == node.end_position().row
        && !node
            .children(&mut cursor)
            .any(|part| has_descendant_kind(part, NON_THIN_KINDS))
}

/// Tier 2 Diagnostic: Private single-call module helper used at most once (skips class methods).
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
    if !name.starts_with('_') || name.starts_with("__") {
        return;
    }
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
            rationale: "Single-use pass-through wrappers add indirection without isolating logic."
                .to_string(),
            edit: None,
        });
    }
}

/// Tier 2 Diagnostic: Top-level function duplicates an existing Python utility in the repo.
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
            rationale:
                "Reusing the repository's existing utility avoids duplicate implementations."
                    .to_string(),
            edit: None,
        });
    }
}

fn extract_py_param_names(fn_node: Node<'_>, source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let Some(params) = fn_node.child_by_field_name("parameters") else {
        return names;
    };
    let mut c = params.walk();
    for ch in params.named_children(&mut c) {
        match ch.kind() {
            "identifier" => names.push(node_text(ch, source).to_string()),
            "typed_parameter" | "default_parameter" | "typed_default_parameter" => {
                if let Some(id) = ch.named_child(0)
                    && id.kind() == "identifier"
                {
                    names.push(node_text(id, source).to_string());
                }
            }
            _ => {}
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
    let mut c = block.walk();
    block
        .named_children(&mut c)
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

fn single_return_bool_literal(block: Node<'_>) -> Option<bool> {
    let stmts = named_statements(block);
    if stmts.len() != 1 || stmts[0].kind() != "return_statement" {
        return None;
    }
    let expr = stmts[0].named_child(0)?;
    match expr.kind() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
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

/// Only expressions guaranteed by Python's data model to always produce `bool`:
/// literals, `not`, `is`/`is not`, `in`/`not in` (non-chained), and `and`/`or` over them.
/// Iterative so deeply chained `or`/`and` conditions never overflow the call stack.
fn is_provably_py_bool(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    while let Some(raw) = stack.pop() {
        let node = unwrap_parens(raw);
        match node.kind() {
            "true" | "false" | "not_operator" => {}
            "comparison_operator" => {
                // Collect unnamed operator tokens; reject chained comparisons (e.g. `a is b == c`).
                let mut ops = Vec::new();
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if !ch.is_named() {
                        ops.push(node_text(ch, source).trim());
                    }
                }
                if !matches!(
                    ops.as_slice(),
                    ["is"] | ["is not"] | ["is", "not"] | ["in"] | ["not in"] | ["not", "in"]
                ) {
                    return false;
                }
            }
            "boolean_operator" => {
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
    true
}

fn is_comparison_expr(node: Node<'_>) -> bool {
    let node = unwrap_parens(node);
    matches!(node.kind(), "comparison_operator" | "boolean_operator")
}

#[cfg(test)]
mod tests {
    use crate::lang::parse_source;
    use crate::model::Language;
    use crate::{analyze_source_snippet, clean_source_snippet};

    #[test]
    fn only_thin_forwarding_wrappers_are_reported() {
        let wrapper_reported = |src: &str| {
            let parsed = parse_source(src, Language::Python).unwrap();
            assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
            analyze_source_snippet("app.py", src, Language::Python)
                .unwrap()
                .iter()
                .any(|f| f.rule_id == "abstraction/single-use-wrapper")
        };
        let flagged = |body: &str| {
            wrapper_reported(&format!(
                "async def _wrap(x):\n    return {body}\n\n\ny = _wrap(1)\n"
            ))
        };
        for thin in ["abs(x)", "x.strip()", "send(x.id, retry=True)"] {
            assert!(flagged(thin), "{thin}");
        }
        for logic in [
            "x.strip().lower()",
            "abs(int(x))",
            "sorted(x, key=lambda i: i.id)",
            "sum(i.n for i in x)",
            "tuple([i.n for i in x])",
            "send(1 if x else 2)",
            "send(await x)",
            "send(\n        x,\n    )",
        ] {
            assert!(!flagged(logic), "{logic}");
        }
        for (decorator, expected) in [("", true), ("@functools.cache\n", false)] {
            let src = format!("{decorator}def _load(x):\n    return read(x)\n\n\ny = _load(1)\n");
            assert_eq!(wrapper_reported(&src), expected, "{src}");
        }
    }

    fn count(src: &str, rule: &str) -> usize {
        let parsed = parse_source(src, Language::Python).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet("app.py", src, Language::Python)
            .unwrap()
            .iter()
            .filter(|f| f.rule_id == rule)
            .count()
    }

    #[test]
    fn empty_except_flags_only_silent_handlers() {
        let wrap = |handlers: &str| {
            format!("def f():\n    try:\n        run()\n{handlers}\n    return 1\n")
        };
        for (handlers, expected) in [
            ("    except KeyError:\n        pass", 1),
            ("    except (KeyError, ValueError) as e:\n        ...", 1),
            (
                "    except KeyError:\n        pass\n    except ValueError:\n        pass",
                2,
            ),
            ("    except:\n        pass\n    finally:\n        pass", 1),
            // `#` inside a string literal in the header is not a comment.
            ("    except ERRORS[\"#404\"]:\n        pass", 1),
            // PEP 654 `except*` without a comment also silently swallows errors.
            ("    except* ValueError:\n        pass", 1),
            ("    except* ValueError:  # expected\n        pass", 0),
            // Comments document an intentional swallow.
            ("    except KeyError:  # expected\n        pass", 0),
            (
                "    except KeyError:\n        # expected: optional key\n        pass",
                0,
            ),
            ("    except KeyError:\n        pass  # expected", 0),
            ("    except KeyError:\n        pass\n        # expected", 0),
            // Mixed tabs and spaces use Python's 8-column tab stops.
            ("    except KeyError:\n        pass\n\t# expected", 0),
            ("    except KeyError: pass  # expected", 0),
            // Real handling, re-raise, and `finally` are never flagged.
            ("    except KeyError:\n        log()", 0),
            ("    except KeyError:\n        log()\n        pass", 0),
            ("    except KeyError:\n        raise", 0),
            ("    finally:\n        pass", 0),
        ] {
            let src = wrap(handlers);
            assert_eq!(count(&src, "control/empty-catch"), expected, "{src}");
        }
        let expected_err_test = "def test_raises():\n    try:\n        run()\n        pytest.fail(\"expected\")\n    except ValueError:\n        pass\n";
        assert_eq!(count(expected_err_test, "control/empty-catch"), 0);
    }

    #[test]
    fn redundant_else_flags_only_nontrivial_else_after_exit() {
        let wrap = |body: &str| format!("def f(x, xs):\n{body}\n");
        for flagged in [
            "    if not x:\n        return None\n    else:\n        y = x * 2\n        return y + 1",
            "    if x < 0:\n        raise ValueError(x)\n    else:\n        run(x)\n        run(x)",
            "    for v in xs:\n        if v:\n            log(v)\n            continue\n        else:\n            run(v)\n            run(x)",
            "    while x:\n        if x > 3:\n            break\n        else:\n            run(x)\n            x -= 1",
            "    if not x:\n        return\n    else:\n        for v in xs:\n            run(v)",
            "    if not x:\n        return\n    else:\n        with open(x) as fh:\n            run(fh)",
            "    if not x:\n        return\n    else:\n        if xs:\n            run(x)\n        run(x)",
        ] {
            assert_eq!(
                count(&wrap(flagged), "control/redundant-else"),
                1,
                "{flagged}"
            );
        }
        for kept in [
            "    if x:\n        return 1\n    else:\n        return 2",
            "    if x:\n        return 1\n    else:\n        run(x)",
            "    if x > 1:\n        return 1\n    elif x > 0:\n        run(x)\n        run(x)\n    else:\n        run(x)\n        run(x)",
            "    if x:\n        return 1\n    else:\n        pass",
            "    if x:\n        run(x)\n    else:\n        run(x)\n        run(x)",
            "    if x:\n        if xs:\n            return\n    else:\n        run(x)\n        run(x)",
            // `else:` around a lone `if` is a longhand `elif` chain.
            "    if not x:\n        return\n    else:\n        if xs:\n            run(x)\n            run(x)",
            // `for ... else` is not an `if`.
            "    for v in xs:\n        return v\n    else:\n        run(x)\n        run(x)",
        ] {
            assert_eq!(count(&wrap(kept), "control/redundant-else"), 0, "{kept}");
        }
    }

    #[test]
    fn redundant_pass_removes_only_safe_standalone_lines_and_is_idempotent() {
        for (before, expected_after) in [
            (
                "def greet(name: str) -> str:\n    msg = f'hi {name}'\n    pass\n    return msg\n",
                "def greet(name: str) -> str:\n    msg = f'hi {name}'\n    return msg\n",
            ),
            (
                "def f(x):\n    pass\n    y = x + 1\n    pass\n    return y\n",
                "def f(x):\n    y = x + 1\n    return y\n",
            ),
            ("class C:\n    x = 1\n    pass\n", "class C:\n    x = 1\n"),
        ] {
            let res = clean_source_snippet("app.py", before, Language::Python).unwrap();
            assert!(
                res.findings
                    .iter()
                    .any(|f| f.rule_id == "syntax/redundant-pass"),
                "expected finding for:\n{before}"
            );
            assert_eq!(res.cleaned, expected_after, "before:\n{before}");
            let second = clean_source_snippet("app.py", &res.cleaned, Language::Python).unwrap();
            assert_eq!(second.cleaned, expected_after, "not idempotent:\n{before}");
            assert_eq!(
                count(&res.cleaned, "syntax/redundant-pass"),
                0,
                "remaining finding after clean:\n{}",
                res.cleaned
            );
        }

        // Negative controls: sole pass, all-pass block, inline comments, semicolon-joined lines.
        for kept in [
            "def f():\n    pass\n",
            "class C:\n    pass\n",
            "def f(x):\n    if x:\n        work()\n    else:\n        pass\n",
            "def f():\n    try:\n        work()\n    except ValueError:\n        pass\n",
            "def f():\n    pass\n    pass\n",
            "def f():\n    work()\n    pass  # keep me\n",
            "def f(c):\n    if c: pass; work()\n",
            "def f():\n    pass; x = 1\n",
            // Backslash line continuation immediately preceding `pass` must not be broken.
            "def f():\n    x = 1\n    \\\n    pass\ny = 2\n",
        ] {
            assert_eq!(count(kept, "syntax/redundant-pass"), 0, "{kept}");
        }
    }

    #[test]
    fn unreachable_code_flags_once_per_block_and_skips_pass() {
        for (src, expected) in [
            ("def f(x):\n    return x\n    y = 1\n    z = 2\n", 1),
            ("def f(x):\n    raise ValueError(x)\n    log(x)\n", 1),
            (
                "def f(xs):\n    for x in xs:\n        if x > 0:\n            break\n            log(x)\n        continue\n        log(x)\n",
                2,
            ),
            // `pass` after return is skipped so `syntax/redundant-pass` owns it, while a following stmt still fires.
            ("def f():\n    return 1\n    pass\n    x = 2\n", 1),
            ("def f():\n    return 1\n    pass\n", 0),
            // Module-level statements are not checked.
            ("x = 1\ny = 2\n", 0),
        ] {
            assert_eq!(count(src, "control/unreachable-code"), expected, "{src}");
        }
    }

    #[test]
    fn identical_branches_skips_elif_comments_and_suppresses_redundant_else() {
        for flagged in [
            "def f(vip, price):\n    if vip:\n        return price * 0.9\n    else:\n        return price * 0.9\n",
            "def f(ok, x):\n    if ok:\n        y = x + 1\n        return y\n    else:\n        y = x + 1\n        return y\n",
            "def f(ok):\n    if ok:\n        return True\n    else:\n        return True\n",
        ] {
            assert_eq!(count(flagged, "control/identical-branches"), 1, "{flagged}");
            assert_eq!(count(flagged, "control/redundant-else"), 0, "{flagged}");
        }
        for kept in [
            "def f(vip, price):\n    if vip:\n        return price * 0.8\n    else:\n        return price * 0.9\n",
            "def f(a, b):\n    if a:\n        return 1\n    elif b:\n        return 1\n    else:\n        return 1\n",
            "def f(ok):\n    if ok:\n        # primary\n        return 1\n    else:\n        return 1\n",
            "def f(ok):\n    if ok:\n        return 1  # branch a\n    else:\n        return 1\n",
            "def f(ok):\n    if ok:\n        return 1\n    else:\n        return 1  # branch b\n",
            "def f(ok):\n    if ok:\n        pass\n    else:\n        pass\n",
            // Distinct indentation changes which `if` owns `bar()`.
            "def f(cond, outer, a):\n    if cond:\n        if outer:\n            if a:\n                foo()\n            bar()\n    else:\n        if outer:\n            if a:\n                foo()\n                bar()\n",
        ] {
            assert_eq!(count(kept, "control/identical-branches"), 0, "{kept}");
        }
    }

    #[test]
    fn bool_literal_compare_rewrites_provable_bools_only_and_is_idempotent() {
        for (before, expected_after) in [
            (
                "def f(x):\n    return (x is None) == True\n",
                "def f(x):\n    return x is None\n",
            ),
            (
                "def f(x):\n    return (x is None) == False\n",
                "def f(x):\n    return not (x is None)\n",
            ),
            (
                "def f(x, items):\n    return (x in items) is not False\n",
                "def f(x, items):\n    return x in items\n",
            ),
            (
                "def f(x):\n    return False != (not x)\n",
                "def f(x):\n    return not x\n",
            ),
            (
                "def f(x):\n    if (x is not None) is False:\n        return 1\n",
                "def f(x):\n    if not (x is not None):\n        return 1\n",
            ),
            // Precedence preservation inside `and`.
            (
                "def f(c, x, y):\n    return c and (x is None or y is None) == True\n",
                "def f(c, x, y):\n    return c and (x is None or y is None)\n",
            ),
            (
                "def f(c, x, y):\n    return c and (x is None or y is None) == False\n",
                "def f(c, x, y):\n    return c and (not (x is None or y is None))\n",
            ),
            // Token-merging guards around adjacent keywords.
            (
                "def f(x):\n    return(x is None) == True\n",
                "def f(x):\n    return(x is None)\n",
            ),
            (
                "def f(x):\n    return(x is None) == False\n",
                "def f(x):\n    return(not (x is None))\n",
            ),
            (
                "def f(x, y):\n    return True == (x is None)and y\n",
                "def f(x, y):\n    return (x is None)and y\n",
            ),
            (
                "def f(x):\n    if(x is None) == True:\n        return 1\n",
                "def f(x):\n    if(x is None):\n        return 1\n",
            ),
        ] {
            let res = clean_source_snippet("app.py", before, Language::Python).unwrap();
            assert!(
                res.findings
                    .iter()
                    .any(|f| f.rule_id == "expr/bool-literal-compare"),
                "expected finding for:\n{before}"
            );
            assert_eq!(res.cleaned, expected_after, "before:\n{before}");
            let second = clean_source_snippet("app.py", &res.cleaned, Language::Python).unwrap();
            assert_eq!(second.cleaned, expected_after, "not idempotent:\n{before}");
            assert_eq!(
                count(&res.cleaned, "expr/bool-literal-compare"),
                0,
                "remaining finding after clean:\n{}",
                res.cleaned
            );
        }

        // Negative controls: chained comparisons, rich comparisons, literal-vs-literal, identifiers, calls, comments, multiline.
        for kept in [
            "def f(a, b):\n    return a == b == True\n",
            "def f(x):\n    return x is None == True\n",
            "def f():\n    return True == True\n",
            "def f():\n    return False == False\n",
            "def f(a, b):\n    return (a > b) == True\n",
            "def f(a, b):\n    return (a == b) == False\n",
            "def f(flag):\n    return flag == True\n",
            "def f(x):\n    return is_valid(x) is True\n",
            "def f(x):\n    return (\n        x is None\n    ) == True\n",
        ] {
            assert_eq!(count(kept, "expr/bool-literal-compare"), 0, "{kept}");
        }
    }
}
