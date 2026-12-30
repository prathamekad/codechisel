use crate::lang::{
    CommentSyntax, LanguageAdapter, field_text, find_declaration_line, node_text, signature_text,
    signature_text_until,
};
use crate::model::{ExportSignature, Finding, Language, Span, UtilitySymbol};
use crate::rules::{
    NestingKinds, bool_literal_compare, check_deep_nesting, check_reinvented_util,
    count_identifiers, has_descendant_kind, identical_branches, nodes_structurally_equal,
    non_comment_named_children, parroting_doc, parrots_signature, redundant_else, safe_fix,
    single_use_return_temp, single_use_wrapper, span_covering, unreachable_code, utility_map,
    would_merge_adjacent_token,
};
use std::collections::HashMap;
use tree_sitter::Node;

const COMMENTS: &[&str] = &["line_comment", "block_comment"];

const RUST_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: COMMENTS,
    line_prefixes: &["//"],
    block_delimiters: Some(("/*", "*/")),
    block_line_prefix: None,
    // `////` is an ordinary comment in Rust, but treating it as documentation only
    // makes the comment rules more conservative.
    doc_prefixes: &["///", "//!", "/**", "/*!"],
    directive_prefixes: &[
        "SAFETY:",
        "clippy::",
        "rustfmt::",
        "allow(",
        "expect(",
        "cfg(",
    ],
    verbatim_markers: &[],
};

const RUST_NESTING: NestingKinds = NestingKinds {
    nesting: &[
        "if_expression",
        "for_expression",
        "while_expression",
        "loop_expression",
        "match_expression",
    ],
    if_kind: "if_expression",
    functions: &["function_item", "closure_expression"],
};

/// Expressions that end a statement when they start one, so a condition beginning with
/// one cannot move into statement position.
const BLOCK_LIKE: &[&str] = &[
    "block",
    "if_expression",
    "match_expression",
    "loop_expression",
    "while_expression",
    "for_expression",
    "unsafe_block",
    "async_block",
    "const_block",
    "gen_block",
    "try_block",
];

pub struct RustAdapter;

impl LanguageAdapter for RustAdapter {
    fn language(&self) -> Language {
        Language::Rust
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        tree_sitter_rust::LANGUAGE.into()
    }

    fn comment_syntax(&self) -> CommentSyntax {
        RUST_COMMENTS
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
        check_rust(file, source, root, existing_utils, findings);
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["function_item"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["function"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_declaration_line(source, "fn", name)
    }
}

/// Where an expression sits, carried down the walk because tree-sitter's `parent()`
/// searches from the root and long `else if` chains would make that quadratic.
#[derive(Clone, Copy)]
enum Slot<'a> {
    Other,
    /// Direct child of an `expression_statement` inside a block.
    Statement {
        stmt: Node<'a>,
        is_tail: bool,
        has_semicolon: bool,
        unit_block: bool,
    },
    /// Alternative of an `if`, which only inherits whether the chain head may lose its
    /// empty `else`.
    ElseBranch {
        head_allows_empty_else: bool,
    },
    /// `let` initializer: the condition's temporaries are dropped at the end of the `let`,
    /// right after the `if` would have dropped them.
    LetValue,
    /// Other positions that accept any expression without parentheses: `return` operands,
    /// closure bodies, and call arguments.
    Operand,
    /// Block whose value is always `()`: unit function bodies and loop bodies.
    UnitBody,
}

impl Slot<'_> {
    /// An `if` with an empty `else` always has type `()`, but the rule still only fires in
    /// statement position so it can never alter what a `let`, argument, or value-producing
    /// tail expression receives.
    fn allows_empty_else_removal(self) -> bool {
        match self {
            Slot::Statement {
                is_tail,
                has_semicolon,
                unit_block,
                ..
            } => !is_tail || has_semicolon || unit_block,
            Slot::ElseBranch {
                head_allows_empty_else,
            } => head_allows_empty_else,
            _ => false,
        }
    }
}

fn check_rust(
    file: &str,
    source: &str,
    root: Node<'_>,
    existing_utils: &[UtilitySymbol],
    findings: &mut Vec<Finding>,
) {
    let ctx = ItemContext {
        file,
        source,
        ident_counts: count_identifiers(root, source),
        util_map: utility_map(existing_utils, file),
    };
    ctx.check_items(root, findings);

    let mut stack = vec![(root, Slot::Other, "")];
    while let Some((node, slot, parent_kind)) = stack.pop() {
        let kind = node.kind();
        match kind {
            "if_expression" => {
                if slot.allows_empty_else_removal() {
                    check_empty_else(file, source, node, findings);
                }
                let is_else_branch = matches!(slot, Slot::ElseBranch { .. });
                if !is_else_branch {
                    check_redundant_bool(file, source, node, slot, findings);
                }
                let identical =
                    !is_else_branch && check_identical_branches(file, source, node, findings);
                if matches!(slot, Slot::Statement { .. }) && !identical {
                    check_redundant_else(file, node, slot, findings);
                }
            }
            "binary_expression" => {
                check_bool_literal_compare(file, source, node, parent_kind, findings);
            }
            "block" => {
                check_return_temp(file, source, node, findings);
                check_unreachable_code(file, node, findings);
            }
            "function_item" | "closure_expression" => {
                if let Some(body) = node.child_by_field_name("body") {
                    let name =
                        field_text(node, "name", source).unwrap_or_else(|| "<closure>".to_string());
                    check_deep_nesting(file, node, &name, body, &RUST_NESTING, findings);
                }
            }
            _ => {}
        }

        let children = non_comment_named_children(node, COMMENTS);
        let first = stack.len();
        for &child in &children {
            stack.push((
                child,
                child_slot(node, slot, child, &children, source),
                kind,
            ));
        }
        stack[first..].reverse();
    }
}

fn child_slot<'a>(
    parent: Node<'a>,
    parent_slot: Slot<'a>,
    child: Node<'a>,
    siblings: &[Node<'a>],
    source: &str,
) -> Slot<'a> {
    let is_field = |field: &str| {
        parent
            .child_by_field_name(field)
            .is_some_and(|n| n.id() == child.id())
    };
    match parent.kind() {
        "block" if child.kind() == "expression_statement" => Slot::Statement {
            stmt: child,
            is_tail: siblings.last().is_some_and(|last| last.id() == child.id()),
            has_semicolon: child
                .child(child.child_count().saturating_sub(1))
                .is_some_and(|last| last.kind() == ";"),
            unit_block: matches!(parent_slot, Slot::UnitBody),
        },
        "expression_statement" => parent_slot,
        "if_expression" if is_field("alternative") => Slot::ElseBranch {
            head_allows_empty_else: parent_slot.allows_empty_else_removal(),
        },
        "else_clause" if child.kind() == "if_expression" => parent_slot,
        "let_declaration"
            if is_field("value") && parent.child_by_field_name("alternative").is_none() =>
        {
            Slot::LetValue
        }
        "return_expression" | "arguments" => Slot::Operand,
        "closure_expression" if is_field("body") => Slot::Operand,
        "for_expression" | "while_expression" | "loop_expression" if is_field("body") => {
            Slot::UnitBody
        }
        "function_item" if is_field("body") => {
            let unit = parent
                .child_by_field_name("return_type")
                .is_none_or(|ty| node_text(ty, source).trim() == "()");
            if unit { Slot::UnitBody } else { Slot::Other }
        }
        _ => Slot::Other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchForm {
    Return,
    Tail,
}

/// Tier 1 Safe: `if <cond> { return true; } else { return false; }` becomes
/// `return <cond>;`, and `if <cond> { true } else { false }` becomes `<cond>` where its
/// value is used. Rust requires `if` conditions to be `bool`, so the rewrite preserves
/// the type; the remaining rules (no `if let`, comparison/logical/literal conditions,
/// matching branch forms, no comments) keep the change mechanical and parse-stable.
fn check_redundant_bool(
    file: &str,
    source: &str,
    node: Node<'_>,
    slot: Slot<'_>,
    findings: &mut Vec<Finding>,
) {
    let (Some(cond), Some(cons), Some(alt)) = (
        node.child_by_field_name("condition"),
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let [alt_block] = non_comment_named_children(alt, COMMENTS)[..] else {
        return;
    };
    if alt_block.kind() != "block" {
        return;
    }
    let (Some((then_form, then_value)), Some((else_form, else_value))) =
        (branch_bool(cons, source), branch_bool(alt_block, source))
    else {
        return;
    };
    if then_form != else_form || then_value == else_value {
        return;
    }
    let inner = unwrap_parens(cond);
    if !is_provable_bool(inner, source) {
        return;
    }
    let cond_text = node_text(inner, source).trim();
    if cond_text.contains(['\n', '\r']) || has_descendant_kind(node, COMMENTS) {
        return;
    }
    let expr = if then_value {
        cond_text.to_string()
    } else {
        format!("!({cond_text})")
    };

    let (range, replacement) = match (then_form, slot) {
        (BranchForm::Return, Slot::Statement { stmt, .. }) => (
            (stmt.start_byte(), stmt.end_byte()),
            format!("return {expr};"),
        ),
        (BranchForm::Tail, Slot::LetValue) => ((node.start_byte(), node.end_byte()), expr),
        // An `if` drops its condition's temporaries before running a branch. A block tail
        // keeps them past the block's locals before edition 2024, and a call argument keeps
        // them for the whole call, so a `RefCell` borrow or `MutexGuard` would outlive the
        // `if`. Conditions that can create temporaries are left alone there.
        (
            BranchForm::Tail,
            Slot::Statement {
                is_tail: true,
                has_semicolon: false,
                ..
            },
        ) if !may_create_temporaries(inner, source)
            && (!then_value || !starts_with_block_like(inner)) =>
        {
            ((node.start_byte(), node.end_byte()), expr)
        }
        (BranchForm::Tail, Slot::Operand) if !may_create_temporaries(inner, source) => {
            ((node.start_byte(), node.end_byte()), expr)
        }
        _ => return,
    };

    findings.push(safe_fix(
        "expr/redundant-bool",
        file,
        Span::from_node(node),
        range,
        replacement.clone(),
        format!("Simplify redundant boolean if/else to `{replacement}`."),
        "The condition is already a `bool`; branching solely to produce true/false is boilerplate.",
    ));
}

fn branch_bool(block: Node<'_>, source: &str) -> Option<(BranchForm, bool)> {
    let [item] = non_comment_named_children(block, COMMENTS)[..] else {
        return None;
    };
    let (form, value) = match item.kind() {
        "boolean_literal" => (BranchForm::Tail, item),
        "return_expression" => (BranchForm::Return, item.named_child(0)?),
        "expression_statement" => {
            let ret = item.named_child(0)?;
            if ret.kind() != "return_expression" {
                return None;
            }
            (BranchForm::Return, ret.named_child(0)?)
        }
        _ => return None,
    };
    if value.kind() != "boolean_literal" {
        return None;
    }
    Some((form, node_text(value, source) == "true"))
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

fn is_provable_bool(node: Node<'_>, source: &str) -> bool {
    match node.kind() {
        "boolean_literal" => true,
        "binary_expression" => matches!(
            node.child_by_field_name("operator")
                .map(|op| node_text(op, source)),
            Some("==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||")
        ),
        "unary_expression" => node.child(0).is_some_and(|op| node_text(op, source) == "!"),
        _ => false,
    }
}

/// Expressions whose value becomes a temporary when used in a place context. A temporary
/// can be a `Ref`, `MutexGuard`, or `Cow` borrowing a local.
const VALUE_PRODUCING: &[&str] = &[
    "call_expression",
    "await_expression",
    "try_expression",
    "struct_expression",
    "array_expression",
    "tuple_expression",
];

/// Whether evaluating `condition` outside an `if` condition could create a temporary that
/// then lives past where the `if` would have dropped it. Values consumed directly
/// (`a.is_empty() && f(x)`) create none; a value used as a method receiver, field or index
/// base, `*`/`&` operand, or comparison operand (comparisons borrow both sides) does.
/// Macros, closures, and blocks are refused outright: `m!{..}` at the start of a statement
/// is parsed as a whole statement, and blocks hold their own statements.
fn may_create_temporaries(condition: Node<'_>, source: &str) -> bool {
    let mut stack = vec![(condition, false)];
    while let Some((node, place)) = stack.pop() {
        let kind = node.kind();
        if kind == "macro_invocation" || kind == "closure_expression" || BLOCK_LIKE.contains(&kind)
        {
            return true;
        }
        if place && VALUE_PRODUCING.contains(&kind) {
            return true;
        }
        let operator = node
            .child_by_field_name("operator")
            .map(|op| node_text(op, source));
        let place_child = |child: Node<'_>| match kind {
            "parenthesized_expression" => place,
            "field_expression" | "reference_expression" => node
                .child_by_field_name("value")
                .is_some_and(|value| value.id() == child.id()),
            "index_expression" => node
                .named_child(0)
                .is_some_and(|base| base.id() == child.id()),
            "unary_expression" => node.child(0).is_some_and(|op| node_text(op, source) == "*"),
            "binary_expression" => {
                matches!(operator, Some("==" | "!=" | "<" | "<=" | ">" | ">="))
            }
            _ => false,
        };
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            stack.push((child, place_child(child)));
        }
    }
    false
}

fn starts_with_block_like(node: Node<'_>) -> bool {
    let start = node.start_byte();
    let mut current = Some(node);
    while let Some(n) = current {
        if BLOCK_LIKE.contains(&n.kind()) {
            return true;
        }
        current = n.child(0).filter(|child| child.start_byte() == start);
    }
    false
}

/// Rust items (and outer attributes preceding them) declared inside a block are in scope
/// anywhere in the block, so they are never unreachable even when written after an early `return`.
const NON_EXEC_BLOCK_ITEMS: &[&str] = &[
    "attribute_item",
    "function_item",
    "struct_item",
    "union_item",
    "enum_item",
    "impl_item",
    "trait_item",
    "type_item",
    "const_item",
    "static_item",
    "use_declaration",
    "mod_item",
    "macro_definition",
    "extern_crate_declaration",
    "foreign_mod_item",
    "empty_statement",
];

/// Tier 2 Diagnostic: executable statement immediately following an unconditional exit
/// (`return`, `break`, `continue`) inside the same Rust block.
fn check_unreachable_code(file: &str, block: Node<'_>, findings: &mut Vec<Finding>) {
    let mut exited = false;
    for item in non_comment_named_children(block, COMMENTS) {
        if exited {
            if NON_EXEC_BLOCK_ITEMS.contains(&item.kind()) {
                continue;
            }
            findings.push(unreachable_code(file, item));
            return;
        }
        if is_rust_exit(item) {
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
    let [alt_block] = non_comment_named_children(alt, COMMENTS)[..] else {
        return false;
    };
    if cons.kind() != "block" || alt_block.kind() != "block" {
        return false;
    }
    let cons_items = non_comment_named_children(cons, COMMENTS);
    if cons_items.iter().all(|s| s.kind() == "empty_statement") {
        return false;
    }
    let alt_items = non_comment_named_children(alt_block, COMMENTS);
    if nodes_structurally_equal(&cons_items, &alt_items, source, COMMENTS)
        && !has_descendant_kind(cons, COMMENTS)
        && !has_descendant_kind(alt_block, COMMENTS)
    {
        findings.push(identical_branches(file, node));
        return true;
    }
    false
}

/// Strictly boolean expression in arbitrary expression context (unlike `if !x`, `!x` on an
/// integer or custom `Not` impl is not guaranteed `bool`, so `!` only passes when its operand
/// is itself strictly `bool`).
fn is_strictly_bool(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    while let Some(raw) = stack.pop() {
        let node = unwrap_parens(raw);
        match node.kind() {
            "boolean_literal" => {}
            "binary_expression" => {
                let op = node
                    .child_by_field_name("operator")
                    .map(|o| node_text(o, source));
                if !matches!(
                    op,
                    Some("==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||")
                ) {
                    return false;
                }
            }
            "unary_expression" if node.child(0).is_some_and(|op| node_text(op, source) == "!") => {
                let Some(operand) = node.child_by_field_name("value") else {
                    return false;
                };
                stack.push(operand);
            }
            _ => return false,
        }
    }
    true
}

/// True when `root` contains a `struct_expression` outside nested parens/blocks/closures,
/// which is forbidden unparenthesized inside `if` / `while` conditions in Rust.
fn has_unparenthesized_struct_literal(root: Node<'_>) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        match node.kind() {
            "struct_expression" => return true,
            "parenthesized_expression" | "block" | "closure_expression" => continue,
            _ => stack.extend(node.named_children(&mut cursor)),
        }
    }
    false
}

/// Tier 1 Safe: simplify `<strict-bool> == true` / `!= false` / `== false` / `!= true`.
/// Skips arbitrary identifiers/calls (which could implement `PartialEq<bool>`).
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
        ("boolean_literal", "boolean_literal") => return,
        ("boolean_literal", _) => (right, node_text(left, source) == "true"),
        (_, "boolean_literal") => (left, node_text(right, source) == "true"),
        _ => return,
    };
    let inner = unwrap_parens(other);
    if !is_strictly_bool(inner, source) {
        return;
    }
    let inner_text = node_text(inner, source).trim();
    if inner_text.contains(['\n', '\r']) {
        return;
    }
    let keep_positive = matches!((op, lit_val), ("==", true) | ("!=", false));
    let struct_in_header = matches!(parent_kind, "if_expression" | "while_expression")
        && has_unparenthesized_struct_literal(inner);
    let block_at_stmt_start =
        matches!(parent_kind, "expression_statement" | "block") && starts_with_block_like(inner);
    let safe_bare = !struct_in_header
        && !block_at_stmt_start
        && matches!(
            parent_kind,
            "parenthesized_expression"
                | "return_expression"
                | "let_declaration"
                | "assignment_expression"
                | "arguments"
                | "if_expression"
                | "while_expression"
                | "expression_statement"
                | "block"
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
        "The expression is already a `bool`; comparing it to `true`/`false` is redundant.",
    ));
}

fn is_rust_exit(item: Node<'_>) -> bool {
    let expr = if item.kind() == "expression_statement" {
        item.named_child(0)
    } else {
        Some(item)
    };
    expr.is_some_and(|e| {
        matches!(
            e.kind(),
            "return_expression" | "break_expression" | "continue_expression"
        )
    })
}

fn ends_with_semicolon(node: Node<'_>) -> bool {
    node.child(node.child_count().saturating_sub(1))
        .is_some_and(|last| last.kind() == ";")
}

/// Tier 2 Diagnostic: unnecessary `else` wrapping multi-statement or nested logic after a
/// statement-position `if` that unconditionally exits via `return`, `break`, or `continue`.
/// Skips value-producing tail `if/else` expressions and unterminated `else` tails whose
/// unwrapping would break Rust syntax or types.
fn check_redundant_else(file: &str, node: Node<'_>, slot: Slot<'_>, findings: &mut Vec<Finding>) {
    let Slot::Statement {
        is_tail,
        has_semicolon,
        unit_block,
        ..
    } = slot
    else {
        return;
    };
    let (Some(cons), Some(alt)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let [alt_block] = non_comment_named_children(alt, COMMENTS)[..] else {
        return;
    };
    if alt_block.kind() != "block" {
        return;
    }
    let cons_items = non_comment_named_children(cons, COMMENTS);
    if !cons_items.last().is_some_and(|item| is_rust_exit(*item)) {
        return;
    }
    let alt_items = non_comment_named_children(alt_block, COMMENTS);
    let Some(&last_alt) = alt_items.last() else {
        return;
    };
    let safe_to_unwrap = if !is_tail {
        matches!(last_alt.kind(), "expression_statement" | "let_declaration")
    } else if !has_semicolon && unit_block {
        true
    } else {
        ends_with_semicolon(last_alt)
            || last_alt.kind() == "let_declaration"
            || is_rust_exit(last_alt)
    };
    if !safe_to_unwrap {
        return;
    }
    let non_trivial = alt_items.len() >= 2
        || alt_items.first().is_some_and(|item| {
            let expr = if item.kind() == "expression_statement" {
                item.named_child(0)
            } else {
                Some(*item)
            };
            expr.is_some_and(|e| RUST_NESTING.nesting.contains(&e.kind()))
        });
    if non_trivial {
        findings.push(redundant_else(file, alt));
    }
}

/// Tier 1 Safe: drop a comment-free `else {}` whose `if` chain stands in statement position.
fn check_empty_else(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cons), Some(alt)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let is_empty_block = alt.named_child_count() == 1
        && alt
            .named_child(0)
            .is_some_and(|block| block.kind() == "block" && block.named_child_count() == 0);
    if !is_empty_block {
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

/// Tier 2 Diagnostic: `let x = expr;` immediately followed by `return x;`.
///
/// The tail form `let x = expr; x` is never reported. Before edition 2024, temporaries in
/// a block's tail expression outlive the block's locals, so inlining `expr` there can hold
/// a `RefCell` borrow or `MutexGuard` longer than the `let` did and fail to compile or
/// deadlock.
fn check_return_temp(file: &str, source: &str, block: Node<'_>, findings: &mut Vec<Finding>) {
    let items = non_comment_named_children(block, COMMENTS);
    for pair in items.windows(2) {
        let (decl, ret) = (pair[0], pair[1]);
        if decl.kind() != "let_declaration"
            || decl.child_by_field_name("type").is_some()
            || decl.child_by_field_name("alternative").is_some()
            || decl.child_by_field_name("value").is_none()
            || non_comment_named_children(decl, COMMENTS)
                .iter()
                .any(|n| n.kind() == "mutable_specifier")
        {
            continue;
        }
        let Some(pattern) = decl
            .child_by_field_name("pattern")
            .filter(|p| p.kind() == "identifier")
        else {
            continue;
        };
        let name = node_text(pattern, source);
        let ret_expr = match ret.kind() {
            "expression_statement" => ret.named_child(0),
            "return_expression" => Some(ret),
            _ => None,
        };
        let returns_name = ret_expr
            .filter(|r| r.kind() == "return_expression")
            .and_then(|r| r.named_child(0))
            .is_some_and(|value| value.kind() == "identifier" && node_text(value, source) == name);
        if returns_name {
            findings.push(single_use_return_temp(file, decl, name));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemScope {
    /// Free items at the crate root or inside a `mod`.
    Module,
    /// Items inside `impl` or `trait` blocks.
    Associated,
}

struct ItemContext<'a> {
    file: &'a str,
    source: &'a str,
    ident_counts: HashMap<String, usize>,
    util_map: HashMap<&'a str, &'a UtilitySymbol>,
}

impl ItemContext<'_> {
    /// Nested `mod`, `impl`, and `trait` bodies are queued rather than recursed into, so
    /// deeply nested modules cannot overflow the stack.
    fn check_items(&self, root: Node<'_>, findings: &mut Vec<Finding>) {
        let mut pending = vec![(root, ItemScope::Module, false)];
        while let Some((container, scope, in_test)) = pending.pop() {
            let mut docs = Vec::new();
            let mut attrs = Vec::new();
            let mut cursor = container.walk();
            for item in container.named_children(&mut cursor) {
                match item.kind() {
                    "line_comment" | "block_comment" => {
                        if is_outer_doc(node_text(item, self.source)) {
                            docs.push(item);
                        }
                        continue;
                    }
                    "attribute_item" => {
                        attrs.push(item);
                        continue;
                    }
                    "function_item" => {
                        self.check_fn(item, scope, in_test, &docs, &attrs, findings);
                    }
                    "mod_item" => {
                        if let Some(body) = item.child_by_field_name("body") {
                            let test_mod = attrs.iter().any(|a| is_cfg_test(*a, self.source));
                            pending.push((body, ItemScope::Module, in_test || test_mod));
                        }
                    }
                    "impl_item" | "trait_item" => {
                        if let Some(body) = item.child_by_field_name("body") {
                            pending.push((body, ItemScope::Associated, in_test));
                        }
                    }
                    _ => {}
                }
                docs.clear();
                attrs.clear();
            }
        }
    }

    fn check_fn(
        &self,
        func: Node<'_>,
        scope: ItemScope,
        in_test: bool,
        docs: &[Node<'_>],
        attrs: &[Node<'_>],
        findings: &mut Vec<Finding>,
    ) {
        let Some(name) = field_text(func, "name", self.source) else {
            return;
        };
        if !docs.is_empty() {
            self.check_parroting_doc(func, &name, docs, findings);
        }
        if scope != ItemScope::Module {
            return;
        }
        if !in_test {
            check_reinvented_util(self.file, func, &name, &self.util_map, findings);
        }
        if attrs.is_empty() && !has_visibility(func) && name != "main" {
            self.check_single_use_wrapper(func, &name, findings);
        }
    }

    /// Tier 2 Diagnostic: private free function whose body only forwards one thin call and that
    /// is called once in this file.
    fn check_single_use_wrapper(&self, func: Node<'_>, name: &str, findings: &mut Vec<Finding>) {
        let Some(body) = func.child_by_field_name("body") else {
            return;
        };
        let [item] = non_comment_named_children(body, COMMENTS)[..] else {
            return;
        };
        let forwarded = match item.kind() {
            "call_expression" => Some(item),
            "return_expression" => item.named_child(0),
            "expression_statement" => item
                .named_child(0)
                .filter(|ret| ret.kind() == "return_expression")
                .and_then(|ret| ret.named_child(0)),
            _ => None,
        };
        // One identifier is the declaration itself, the other the only call site.
        if forwarded.is_some_and(is_thin_call) && self.ident_counts.get(name) == Some(&2) {
            findings.push(single_use_wrapper(self.file, func, name));
        }
    }

    /// Tier 2 Diagnostic: `///` docs that only restate the function and parameter names.
    /// Sections (`# Errors`, `# Panics`, `# Safety`, `# Examples`), code spans, and links
    /// document contracts the signature cannot, so their presence skips the check.
    fn check_parroting_doc(
        &self,
        func: Node<'_>,
        name: &str,
        docs: &[Node<'_>],
        findings: &mut Vec<Finding>,
    ) {
        let (Some(first), Some(last)) = (docs.first(), docs.last()) else {
            return;
        };
        let mut prose = Vec::new();
        for doc in docs {
            let Some(body) = node_text(*doc, self.source).strip_prefix("///") else {
                return;
            };
            let body = body.trim();
            if body.starts_with('#') || body.contains(['`', '[']) {
                return;
            }
            prose.push(body);
        }
        let params = param_names(func, self.source);
        if parrots_signature(&prose.join("\n"), name, &params) {
            findings.push(parroting_doc(self.file, span_covering(*first, *last), name));
        }
    }
}

/// Kinds that make a forwarded call more than a pass-through. Macro arguments are unparsed
/// tokens, so a nested macro counts as a nested call.
const NON_THIN_KINDS: &[&str] = &[
    "call_expression",
    "macro_invocation",
    "closure_expression",
    "block",
    "match_block",
    "try_expression",
    "await_expression",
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

fn param_names(func: Node<'_>, source: &str) -> Vec<String> {
    let Some(params) = func.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut cursor = params.walk();
    params
        .named_children(&mut cursor)
        .filter_map(|param| param.child_by_field_name("pattern"))
        .filter(|pattern| pattern.kind() == "identifier")
        .map(|pattern| node_text(pattern, source).to_string())
        .collect()
}

fn is_outer_doc(text: &str) -> bool {
    (text.starts_with("///") && !text.starts_with("////"))
        || (text.starts_with("/**") && !text.starts_with("/***") && !text.starts_with("/**/"))
}

fn is_cfg_test(attr: Node<'_>, source: &str) -> bool {
    let compact: String = node_text(attr, source)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    compact.starts_with("#[cfg(")
        && ["(test)", "(test,", ",test)", ",test,"]
            .iter()
            .any(|pattern| compact.contains(pattern))
}

fn has_visibility(item: Node<'_>) -> bool {
    let mut cursor = item.walk();
    item.named_children(&mut cursor)
        .any(|child| child.kind() == "visibility_modifier")
}

/// Items carrying any visibility modifier, with module paths. The modifier stays in each
/// signature so narrowing `pub` to `pub(crate)` registers as a change. Function, impl, and
/// trait bodies are cut off so cleanups inside them never read as contract changes. Nested
/// modules are queued rather than recursed into so deep nesting cannot overflow the stack.
fn collect_exports(source: &str, root: Node<'_>, out: &mut Vec<ExportSignature>) {
    let mut pending = vec![(root, String::new())];
    while let Some((container, path)) = pending.pop() {
        collect_module_exports(source, container, &path, &mut pending, out);
    }
}

fn collect_module_exports<'a>(
    source: &str,
    container: Node<'a>,
    path: &str,
    nested: &mut Vec<(Node<'a>, String)>,
    out: &mut Vec<ExportSignature>,
) {
    let mut push = |kind: &str, name: String, signature: String| {
        out.push(ExportSignature {
            kind: kind.to_string(),
            name,
            signature: format!("{path}{signature}"),
        });
    };

    let mut cfg_test = false;
    let mut cursor = container.walk();
    for item in container.named_children(&mut cursor) {
        match item.kind() {
            "attribute_item" => {
                cfg_test |= is_cfg_test(item, source);
                continue;
            }
            "line_comment" | "block_comment" => continue,
            _ => {}
        }
        // Test-only items exist in no build that callers link against.
        if std::mem::take(&mut cfg_test) {
            continue;
        }
        let name = field_text(item, "name", source).unwrap_or_default();
        match item.kind() {
            "mod_item" => {
                if let Some(body) = item.child_by_field_name("body") {
                    nested.push((body, format!("{path}{name}::")));
                }
            }
            "impl_item" if item.child_by_field_name("trait").is_none() => {
                for (method, signature) in inherent_methods(item, source) {
                    push("method", method, signature);
                }
            }
            _ if !has_visibility(item) => {}
            "function_item" => push("function", name, item_head(item, source)),
            "trait_item" => push("trait", name, trait_signature(item, source)),
            "use_declaration" => {
                let signature = signature_text(item, source, COMMENTS);
                push("use", signature.clone(), signature);
            }
            kind @ ("struct_item" | "enum_item" | "union_item" | "type_item" | "const_item"
            | "static_item") => push(
                kind.trim_end_matches("_item"),
                name,
                signature_text(item, source, COMMENTS),
            ),
            _ => {}
        }
    }
}

fn item_head(item: Node<'_>, source: &str) -> String {
    let end = item
        .child_by_field_name("body")
        .map_or(item.end_byte(), |body| body.start_byte());
    signature_text_until(item, end, source, COMMENTS)
}

fn inherent_methods(item: Node<'_>, source: &str) -> Vec<(String, String)> {
    let Some(body) = item.child_by_field_name("body") else {
        return Vec::new();
    };
    let impl_head = item_head(item, source);
    non_comment_named_children(body, COMMENTS)
        .into_iter()
        .filter(|method| method.kind() == "function_item" && has_visibility(*method))
        .map(|method| {
            (
                field_text(method, "name", source).unwrap_or_default(),
                format!("{impl_head}: {}", item_head(method, source)),
            )
        })
        .collect()
}

/// Trait methods carry no visibility of their own but are part of the trait's contract.
fn trait_signature(item: Node<'_>, source: &str) -> String {
    let mut signature = item_head(item, source);
    let Some(body) = item.child_by_field_name("body") else {
        return signature;
    };
    for member in non_comment_named_children(body, COMMENTS) {
        let member_signature = if member.kind() == "function_item" {
            item_head(member, source)
        } else {
            signature_text(member, source, COMMENTS)
        };
        signature.push_str("; ");
        signature.push_str(&member_signature);
    }
    signature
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
        let parsed = parse_source(src, Language::Rust).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet("src/app.rs", src, Language::Rust).unwrap()
    }

    fn rules(src: &str) -> Vec<String> {
        findings(src).into_iter().map(|f| f.rule_id).collect()
    }

    fn cleaned(src: &str) -> String {
        let edits: Vec<_> = findings(src).into_iter().filter_map(|f| f.edit).collect();
        let (out, _) = apply_non_overlapping_edits(src, &edits);
        let reparsed = parse_source(&out, Language::Rust).unwrap();
        assert_eq!(
            reparsed.parse_errors, 0,
            "cleaned output must parse:\n{out}"
        );
        out
    }

    fn temp_repo(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("codechisel-rust-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keeps_condition_temporaries_scoped_to_the_if() {
        // Tail and argument positions would keep `c.borrow()` alive past the `if`
        // (E0597 before edition 2024, or a second borrow panicking inside `set`).
        let src = r#"use std::cell::RefCell;

fn tail(c: &RefCell<i32>) -> bool {
    if *c.borrow() > 0 { true } else { false }
}

fn arg(c: &RefCell<i32>) {
    set(c, if *c.borrow() > 0 { true } else { false });
}

fn returned(c: &RefCell<i32>) -> bool {
    return if *c.borrow() > 0 { true } else { false }
}

fn braced_macro(x: i32) -> bool {
    if id!{x} == 1 { true } else { false }
}

fn compared_call(c: &RefCell<String>) -> bool {
    if label(c) == "a" { true } else { false }
}
"#;
        assert!(
            !rules(src).contains(&"expr/redundant-bool".to_string()),
            "{:?}",
            findings(src)
        );

        let src = r#"fn local(c: &std::cell::RefCell<i32>, n: i32) -> bool {
    let ok = if *c.borrow() > 0 { true } else { false };
    if *c.borrow() > n {
        return true;
    } else {
        return false;
    }
}

fn plain(n: i32) -> bool {
    if n > 0 { true } else { false }
}

fn consumed(v: &[i32], flags: &std::collections::HashMap<String, bool>, k: &str) -> bool {
    if v[0] > 1 && flags.contains_key(k) { true } else { false }
}
"#;
        let out = cleaned(src);
        assert!(out.contains("let ok = *c.borrow() > 0;"), "{out}");
        assert!(out.contains("return *c.borrow() > n;"), "{out}");
        assert!(out.contains("    n > 0\n}"), "{out}");
        assert!(
            out.contains("    v[0] > 1 && flags.contains_key(k)\n}"),
            "{out}"
        );
    }

    #[test]
    fn deeply_nested_modules_do_not_overflow_the_stack() {
        let depth = 5_000;
        let src = format!(
            "{}pub fn inner() -> bool {{ if 1 > 0 {{ true }} else {{ false }} }}\n{}",
            "pub mod m {\n".repeat(depth),
            "}\n".repeat(depth)
        );
        let parsed = parse_source(&src, Language::Rust).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let exports = extract_public_exports(&src, &parsed.tree, Language::Rust);
        assert_eq!(exports.len(), 1);
        assert!(exports[0].signature.starts_with(&"m::".repeat(depth)));
        assert!(rules(&src).contains(&"expr/redundant-bool".to_string()));
    }

    #[test]
    fn rewrites_return_and_tail_boolean_forms() {
        let src = r#"fn a(x: i32) -> bool {
    if x > 0 {
        return true;
    } else {
        return false;
    }
}

fn b(x: i32) -> bool {
    if x % 2 == 0 && x != 4 { true } else { false }
}

fn c(x: i32) -> bool {
    let ok = if (x < 3) { false } else { true };
    ok
}

fn d(xs: &[i32]) -> usize {
    xs.iter().filter(|x| if **x > 1 { true } else { false }).count()
}

fn e(x: i32) -> bool {
    take(if !(x == 1) || x > 9 { true } else { false })
}

fn take(v: bool) -> bool {
    v
}
"#;
        let out = cleaned(src);
        for expected in [
            "fn a(x: i32) -> bool {\n    return x > 0;\n}",
            "fn b(x: i32) -> bool {\n    x % 2 == 0 && x != 4\n}",
            "let ok = !(x < 3);",
            "filter(|x| **x > 1)",
            "take(!(x == 1) || x > 9)",
        ] {
            assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
        }
        assert!(
            findings(&out).iter().all(|f| f.edit.is_none()),
            "second pass must be clean:\n{out}"
        );
    }

    #[test]
    fn keeps_boolean_branches_that_are_unsafe_or_unprovable() {
        let cases = [
            "fn f(o: Option<i32>) -> bool { if let Some(v) = o { true } else { false } }",
            "fn f(o: Option<i32>) -> bool { if let Some(v) = o && v > 1 { true } else { false } }",
            "fn f(flag: bool) -> bool { if flag { true } else { false } }",
            "fn f(x: i32) -> bool { if is_big(x) { return true; } else { return false; } }",
            "fn f(x: i32) -> bool { if x > 0 { return true; } else { false } }",
            "fn f(x: i32) -> bool { if x > 0 { true } else { true } }",
            "fn f(x: i32) -> bool { if x > 0 {\n    // positive inputs are accepted\n    true\n} else { false } }",
            "fn f(x: i32) -> bool { if x > 0\n    && x < 9 { true } else { false } }",
            "fn f(x: i32) -> bool { if x == 0 { false } else if x > 0 { true } else { false } }",
            "fn f(x: i32) -> u8 { let v = if x > 0 { true } else { false } as u8; v }",
            "fn f(x: i32) { if x > 0 { true } else { false }; }",
            "fn f(x: i32) -> bool { let v: bool = if x > 0 { return true; } else { return false; }; v }",
            "fn f(x: i32) -> bool { if match x { 0 => 1, _ => 2 } == 1 { true } else { false } }",
            "fn f(x: i32) -> bool { m!(if x > 0 { true } else { false }) }",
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
    fn removes_empty_else_only_in_statement_position() {
        let src = r#"fn unit(x: i32) {
    if x > 0 {
        work();
    } else {}
    for i in 0..x {
        if i > 2 {
            work();
        } else {
        }
    }
    if x == 1 {
        work();
    } else if x == 2 {
        work();
    } else {}
}

fn value(x: i32) -> () {
    let kept = if x > 0 { work(); } else {};
    call(if x > 1 { work(); } else {});
    let block = { if x > 2 { work(); } else {} };
    kept
}

fn work() {}
fn call(_: ()) {}
"#;
        let out = cleaned(src);
        assert!(out.contains("        work();\n    }\n    for i"), "{out}");
        assert!(
            out.contains("            work();\n        }\n    }"),
            "{out}"
        );
        assert!(
            out.contains("    } else if x == 2 {\n        work();\n    }\n}"),
            "{out}"
        );
        assert!(
            out.contains("let kept = if x > 0 { work(); } else {};"),
            "{out}"
        );
        assert!(out.contains("call(if x > 1 { work(); } else {});"), "{out}");
        assert!(
            out.contains("let block = { if x > 2 { work(); } else {} };"),
            "{out}"
        );
    }

    #[test]
    fn keeps_else_blocks_holding_comments() {
        let src = "fn f(x: i32) {\n    if x > 0 {\n        g();\n    } else {\n        // negative inputs are ignored on purpose\n    }\n    if x > 1 {\n        g();\n    } /* keep */ else {}\n}\nfn g() {}\n";
        assert!(rules(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn strips_comment_slop_but_never_doc_comments_or_safety_notes() {
        let src = r#"//! 🚀 Crate docs stay untouched.
//! ==========

// ==========================================
// Parsing helpers
// ==========================================

/// 🚀 Parses the header.
/// Check if the header is valid
/// ```
/// assert_eq!("🚀 ok".len(), 7);
/// ```
pub fn parse(raw: &str) -> usize {
    // 🚀 Count the bytes
    let n = raw.len();
    // Check if n is large
    if n > 10 {
        // SAFETY: the pointer comes from a live slice.
        let _p = unsafe { *raw.as_ptr() };
    }
    // TODO: support UTF-16 input
    // clippy::cast_possible_truncation is fine here
    n
}
"#;
        let out = cleaned(src);
        for kept in [
            "//! 🚀 Crate docs stay untouched.\n//! ==========\n",
            "/// 🚀 Parses the header.\n/// Check if the header is valid\n/// ```\n/// assert_eq!(\"🚀 ok\".len(), 7);\n/// ```\n",
            "// SAFETY: the pointer comes from a live slice.",
            "// TODO: support UTF-16 input",
            "// clippy::cast_possible_truncation is fine here",
            "// Parsing helpers\n",
            "    // Count the bytes\n",
        ] {
            assert!(out.contains(kept), "missing {kept:?} in:\n{out}");
        }
        for removed in [
            "// ==========================================",
            "// 🚀 Count the bytes",
            "// Check if n is large",
        ] {
            assert!(!out.contains(removed), "kept {removed:?} in:\n{out}");
        }
    }

    #[test]
    fn reports_rust_tier2_diagnostics() {
        let src = r#"/// Returns the sum of values.
pub fn sum(values: &[i32]) -> i32 {
    let mut total = 0;
    for v in values {
        if *v > 0 {
            match v {
                1 => {
                    while total < 10 {
                        total += 1;
                    }
                }
                _ => {}
            }
        }
    }
    total
}

/// Returns the sum of values.
///
/// # Panics
/// Panics when `values` overflows.
pub fn checked_sum(values: &[i32]) -> i32 {
    values.iter().sum()
}

fn wrap(x: i32) -> i32 {
    absolute(x)
}

fn absolute(x: i32) -> i32 {
    let r = x.abs();
    return r;
}

fn guarded(cell: &std::cell::RefCell<i32>) -> i32 {
    let value = *cell.borrow();
    value
}

fn typed(x: i32) -> i64 {
    let r: i64 = x.into();
    return r;
}

pub fn caller() -> i32 {
    wrap(1)
}
"#;
        let found = findings(src);
        let count = |rule: &str| found.iter().filter(|f| f.rule_id == rule).count();
        assert_eq!(count("complexity/deep-nesting"), 1, "{found:?}");
        assert_eq!(count("docs/parroting-docstring"), 1, "{found:?}");
        assert_eq!(count("abstraction/single-use-wrapper"), 1, "{found:?}");
        let temps: Vec<_> = found
            .iter()
            .filter(|f| f.rule_id == "expr/single-use-return-temp")
            .collect();
        assert_eq!(temps.len(), 1, "{found:?}");
        assert!(temps[0].message.contains("`r`"));
        assert_eq!(temps[0].span.start_line, 32);
        assert!(found.iter().all(|f| f.edit.is_none()));
    }

    #[test]
    fn only_thin_forwarding_wrappers_are_reported() {
        let flagged = |body: &str| {
            let src = format!(
                "fn wrap(x: T) -> T {{\n    {body}\n}}\n\npub fn caller() {{\n    wrap(v);\n}}\n"
            );
            rules(&src).contains(&"abstraction/single-use-wrapper".to_string())
        };
        for thin in [
            "x.to_uppercase()",
            "absolute(x)",
            "return parse::<u8>(&x.raw);",
        ] {
            assert!(flagged(thin), "{thin}");
        }
        for logic in [
            "x.lines().map(|l| l.trim()).collect::<Vec<_>>().join(\" \")",
            "PathBuf::from(x).parent().unwrap().to_path_buf()",
            "x.trim().to_uppercase()",
            "Some(absolute(x))",
            "apply(|| x)",
            "log(format!(\"{x}\"))",
            "pick(if x { 1 } else { 2 })",
            "pick(match x { _ => 1 })",
            "absolute(x?)",
            "x.inner?.name()",
            "absolute(x.await)",
            "build(\n        x,\n    )",
        ] {
            assert!(!flagged(logic), "{logic}");
        }
    }

    #[test]
    fn symbol_only_docs_are_not_parroting() {
        let src = "/// %S\nfn fmt_second() {}\n\n/// Read a u32.\nfn read_u32() {}\n";
        let found = findings(src);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.contains("`read_u32`"), "{found:?}");
    }

    #[test]
    fn closures_and_else_if_chains_are_measured_separately() {
        let src = r#"fn outer(x: i32) -> i32 {
    if x == 0 { 0 } else if x == 1 { 1 } else if x == 2 { 2 } else if x == 3 { 3 } else { 4 }
}

fn holder(x: i32) {
    if x > 0 {
        let f = |y: i32| {
            if y > 0 { if y > 1 { if y > 2 { if y > 3 { return; } } } }
        };
        f(x);
    }
}
"#;
        let found = findings(src);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.contains("`<closure>`"), "{found:?}");
    }

    #[test]
    fn exports_keep_visibility_paths_and_skip_bodies_and_tests() {
        let src = r#"pub fn public(x: i32) -> bool { if x > 0 { true } else { false } }
pub(crate) fn internal() {}
fn private() {}
pub async unsafe fn modifiers<T: Clone>(t: T) -> T where T: Copy { t }

pub struct Point {
    // ==========
    pub x: i32,
    y: i32,
}

pub enum Shape { Circle, Square }
pub trait Area { fn area(&self) -> f64 { 0.0 } type Unit; }
pub type Meters = f64;
pub const LIMIT: usize = 10;
pub static NAME: &str = "n";
pub use std::fmt::Display;

impl Point {
    pub fn new() -> Self { Point { x: 0, y: 0 } }
    fn hidden(&self) {}
}

pub mod geo {
    pub fn distance() -> f64 { 0.0 }
}

#[cfg(test)]
mod tests {
    pub fn helper() {}
}
"#;
        let parsed = parse_source(src, Language::Rust).unwrap();
        let exports = extract_public_exports(src, &parsed.tree, Language::Rust);
        let sigs: Vec<(&str, &str)> = exports
            .iter()
            .map(|e| (e.kind.as_str(), e.signature.as_str()))
            .collect();
        assert_eq!(
            sigs,
            vec![
                ("const", "pub const LIMIT: usize = 10;"),
                ("enum", "pub enum Shape { Circle, Square }"),
                ("function", "geo::pub fn distance() -> f64"),
                ("function", "pub(crate) fn internal()"),
                (
                    "function",
                    "pub async unsafe fn modifiers<T: Clone>(t: T) -> T where T: Copy"
                ),
                ("function", "pub fn public(x: i32) -> bool"),
                ("method", "impl Point: pub fn new() -> Self"),
                ("static", "pub static NAME: &str = \"n\";"),
                ("struct", "pub struct Point { pub x: i32, y: i32, }"),
                ("trait", "pub trait Area; fn area(&self) -> f64; type Unit;"),
                ("type", "pub type Meters = f64;"),
                ("use", "pub use std::fmt::Display;"),
            ]
        );
    }

    #[test]
    fn utility_index_matches_rust_helpers_outside_tests_and_impls() {
        let dir = temp_repo("util");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("tests")).unwrap();
        fs::write(
            dir.join("src/string_utils.rs"),
            "pub fn format_date(s: &str) -> String { s.into() }\n\npub struct Fmt;\nimpl Fmt { pub fn parse_duration(&self) {} }\n\n#[cfg(test)]\nmod tests {\n    pub fn slugify_title() {}\n}\n",
        )
        .unwrap();
        fs::write(dir.join("tests/common.rs"), "pub fn load_fixture() {}\n").unwrap();
        fs::write(
            dir.join("src/report.rs"),
            "fn format_date(s: &str) -> String { s.into() }\nfn parse_duration() {}\nfn slugify_title() {}\nfn load_fixture() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/report.go"),
            "package report\n\nfunc formatDate(s string) string { return s }\n",
        )
        .unwrap();

        let scope = ScanScope::Paths(vec!["src/report.rs".into(), "src/report.go".into()]);
        let report = scan_repo(&dir, &scope).unwrap();
        let go = &report.files[0];
        let rust = &report.files[1];
        assert!(go.findings.is_empty(), "{:?}", go.findings);
        let dupes: Vec<_> = rust
            .findings
            .iter()
            .filter(|f| f.rule_id == "duplication/reinvented-util")
            .collect();
        assert_eq!(dupes.len(), 1, "{:?}", rust.findings);
        assert!(dupes[0].message.contains("src/string_utils.rs:1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rust_slop_fixture_hits_every_rule_and_cleans_to_expected_output() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let scope = ScanScope::Paths(vec!["fixtures/rust_slop/sample.rs".into()]);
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
        let original = fs::read_to_string(root.join("fixtures/rust_slop/sample.rs")).unwrap();
        fs::write(dir.join("sample.rs"), original.replace("\r\n", "\n")).unwrap();
        let applied = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(applied.files_modified, 1, "{:?}", applied.files);
        let cleaned = fs::read_to_string(dir.join("sample.rs")).unwrap();
        assert_eq!(
            cleaned,
            r#"// Inventory Helpers

use std::collections::HashMap;

/// Formats the item label.
pub fn format_item_label(name: &str, sku: &str) -> String {
    let clean_name = name.trim();
    let clean_sku = sku.trim();
    let label = format!("{clean_name} ({clean_sku})");
    return label;
}

pub fn is_low_stock(count: u32) -> bool {
    return count < 5;
}

fn has_reorder_flag(flags: &HashMap<String, bool>, sku: &str) -> bool {
    flags.contains_key(sku) && flags[sku]
}

fn normalize_sku(sku: &str) -> String {
    sku.to_uppercase()
}

pub fn restock_total(levels: &[u32], flags: &HashMap<String, bool>, sku: &str) -> u32 {
    let mut total = 0;
    for level in levels {
        if *level < 10 {
            if has_reorder_flag(flags, sku) {
                for _ in 0..*level {
                    if normalize_sku(sku).starts_with('A') {
                        total += 1;
                    }
                }
            }
        }
    }
    total
}
"#
        );
        let second = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(second.total_edits, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_repo_rewrites_rust_once_and_is_idempotent() {
        let dir = temp_repo("clean");
        let src = "// ==========\n\nfn positive(x: i32) -> bool {\n    // Check if x is positive\n    if x > 0 {\n        return true;\n    } else {\n        return false;\n    }\n}\n\nfn main() {\n    if positive(2) {\n        println!(\"yes\");\n    } else {\n    }\n}\n";
        fs::write(dir.join("main.rs"), src).unwrap();
        let first = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(first.files_modified, 1, "{:?}", first.files);
        assert_eq!(
            fs::read_to_string(dir.join("main.rs")).unwrap(),
            "\nfn positive(x: i32) -> bool {\n    return x > 0;\n}\n\nfn main() {\n    if positive(2) {\n        println!(\"yes\");\n    }\n}\n"
        );
        let second = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(second.total_edits, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redundant_else_flags_statement_blocks_after_exit_and_skips_value_expressions() {
        let flagged = "\
fn load(id: Option<&str>) -> String {
    if id.is_none() {
        return String::new();
    } else {
        let raw = id.unwrap();
        return raw.trim().to_string();
    }
}

fn loop_nested(items: &[i32]) -> i32 {
    let mut sum = 0;
    for &x in items {
        if x < 0 {
            continue;
        } else {
            if x > 10 {
                sum += x;
            }
        }
    }
    sum
}
";
        let hits: Vec<_> = findings(flagged)
            .into_iter()
            .filter(|f| f.rule_id == "control/redundant-else")
            .collect();
        assert_eq!(hits.len(), 2, "{hits:?}");

        let clean_cases = [
            // Symmetric single-statement else
            "fn max(a: i32, b: i32) -> i32 {\n    if a > b {\n        return a;\n    } else {\n        return b;\n    }\n}\n",
            // Expression-position `let x = if ... else ...` requires `else`
            "fn pick(flag: bool) -> i32 {\n    let v = if flag {\n        return 0;\n    } else {\n        let a = 1;\n        a + 2\n    };\n    v\n}\n",
            // else-if chain
            "fn classify(x: i32) -> i32 {\n    if x < 0 {\n        return -1;\n    } else if x == 0 {\n        return 0;\n    } else {\n        let y = x + 1;\n        return y;\n    }\n}\n",
            // Empty else is handled by syntax/empty-block
            "fn empty(ok: bool) {\n    if !ok {\n        return;\n    } else {\n    }\n}\n",
            // Value-producing tail `if/else` in function, closure, or block expression
            "fn tail_val(a: bool) -> i32 {\n    if a { return 1; } else { let x = 2; x }\n}\n",
            "fn closure_val() {\n    let _c = |a: bool| {\n        if a { return 1; } else { let x = 2; x }\n    };\n}\n",
            "fn block_val(a: bool) -> i32 {\n    let v = { if a { return 1; } else { let x = 2; x } };\n    v\n}\n",
            // Semicolon-terminated `if/else;` discarding an unterminated expression
            "fn semi_discard(a: bool) {\n    if a { return; } else { let x = 2; compute(x) };\n}\n",
            // Non-tail `if/else` whose `else` ends in an unterminated expression
            "fn non_tail_unterminated(a: bool) {\n    if a { return; } else { let x = 2; side_effect(x) }\n    after();\n}\n",
        ];
        for src in clean_cases {
            assert!(
                !rules(src).contains(&"control/redundant-else".to_string()),
                "{src}"
            );
        }
    }

    #[test]
    fn wave_c_rust_unreachable_identical_branches_and_bool_literal_compare() {
        let unreachable_src = "\
fn f(x: i32) -> i32 {
    return x;
    let dead = x + 1;
    dead
}

fn with_item(x: i32) -> i32 {
    return helper(x);
    #[inline]
    fn helper(v: i32) -> i32 { v + 1 }
    union U { a: u32, b: f32 }
}
";
        let hits: Vec<_> = findings(unreachable_src)
            .into_iter()
            .filter(|f| f.rule_id == "control/unreachable-code")
            .collect();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].span.start_line, 3);

        let identical_src = "\
fn f(ok: bool, x: i32) -> i32 {
    if ok {
        let y = x * 2;
        return y;
    } else {
        let y = x * 2;
        return y;
    }
}

fn commented(ok: bool, x: i32) -> i32 {
    if ok {
        // branch a
        x
    } else {
        x
    }
}

fn empty_stmts(ok: bool) {
    if ok {
        ;
    } else {
        ;
    }
}
";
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
        let cmp_src = "\
#[derive(PartialEq)]
struct Foo {}

fn f(a: i32, b: i32, c: bool, flag: bool, bits: u32, x: Foo) -> bool {
    if (a > b) == true {
        return (a < b) == false;
    }
    if (x == Foo {}) == true {
        return(a > b) == true;
    }
    ({ 1 } == 1) == true;
    if flag == true || true == true || (!bits == 0) == false {
        return c && (a > 0 || b > 0) == true;
    }
    false != (a == b)
}
";
        fs::write(dir.join("cmp.rs"), cmp_src).unwrap();
        let first = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(first.total_edits, 8, "{:?}", first.files);
        assert_eq!(
            fs::read_to_string(dir.join("cmp.rs")).unwrap(),
            "\
#[derive(PartialEq)]
struct Foo {}

fn f(a: i32, b: i32, c: bool, flag: bool, bits: u32, x: Foo) -> bool {
    if a > b {
        return !(a < b);
    }
    if (x == Foo {}) {
        return(a > b);
    }
    ({ 1 } == 1);
    if flag == true || true == true || !(!bits == 0) {
        return c && (a > 0 || b > 0);
    }
    a == b
}
"
        );
        let second = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(second.total_edits, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
