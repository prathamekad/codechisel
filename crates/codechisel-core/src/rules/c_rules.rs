use crate::lang::{
    CommentSyntax, LanguageAdapter, field_text, node_text, normalize_sig, signature_text,
    signature_text_until,
};
use crate::model::{ExportSignature, Finding, Language, Severity, Span, UtilitySymbol};
use crate::rules::HeaderMacros;
use crate::rules::cpp_rules::{
    BuiltinVars, collect_builtin_vars_except_macros, is_strictly_builtin_bool_with_pointers,
};
use crate::rules::header_macros::is_null_literal_body;
use crate::rules::java_rules::find_call_shaped_line;
use crate::rules::{
    NestingKinds, bool_literal_compare, check_deep_nesting, check_reinvented_util,
    count_identifiers, diagnostic, drop_edits_since, has_descendant_kind, identical_branches,
    nodes_structurally_equal, non_comment_named_children, parroting_doc, parrots_signature,
    redundant_else, safe_fix, single_use_return_temp, single_use_wrapper, span_covering,
    unreachable_code, utility_map, would_merge_adjacent_token,
};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

const COMMENT: &[&str] = &["comment"];

const C_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: COMMENT,
    line_prefixes: &["//"],
    block_delimiters: Some(("/*", "*/")),
    block_line_prefix: Some("*"),
    doc_prefixes: &["/**", "/*!"],
    directive_prefixes: &[
        "nolint",
        "clang-format",
        "clang-tidy",
        "cppcheck-suppress",
        "fallthrough",
        "falls through",
        "nosonar",
        "coverity",
        "lint",
        "lgtm",
        "flawfinder:",
        "scan-build",
        "pragma",
    ],
    verbatim_markers: &[],
};

const C_NESTING: NestingKinds = NestingKinds {
    nesting: &[
        "if_statement",
        "for_statement",
        "while_statement",
        "do_statement",
        "switch_statement",
    ],
    if_kind: "if_statement",
    functions: &[],
};

const REDUNDANT_BOOL_RATIONALE: &str = "Comparison and logical operators in C always yield `0` or `1`, so returning the condition directly is equivalent to branching on `true`/`false`.";

const REDUNDANT_BOOL_DIAG_RATIONALE: &str = "An operand is a macro whose expansion is not known to be a single value, or this header may be included from C++ where the comparison can be overloaded, so this redundant boolean branch is reported instead of auto-rewritten.";

const BOOL_LITERAL_COMPARE_RATIONALE: &str = "Comparison and logical operators in C always yield `0` or `1`, so comparing against `true` or `false` is redundant.";

const DOXYGEN_PRESERVE_MARKERS: &[&str] = &[
    "@see",
    "@throws",
    "@exception",
    "@deprecated",
    "@note",
    "@warning",
    "@pre",
    "@post",
    "@invariant",
    "\\see",
    "\\note",
    "\\warning",
    "\\deprecated",
    "`",
    "http://",
    "https://",
];

const NON_THIN_CALL_KINDS: &[&str] = &[
    "call_expression",
    "conditional_expression",
    "compound_statement",
];

/// `goto` and `switch` can enter a nested statement holding one of these.
const JUMP_TARGETS: &[&str] = &["labeled_statement", "case_statement"];

const UNEVALUATED_EXPR_KINDS: &[&str] = &[
    "sizeof_expression",
    "alignof_expression",
    "generic_expression",
];

pub struct CAdapter;

impl LanguageAdapter for CAdapter {
    fn language(&self) -> Language {
        Language::C
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        tree_sitter_c::LANGUAGE.into()
    }

    fn comment_syntax(&self) -> CommentSyntax {
        C_COMMENTS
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
        check_c(
            file,
            source,
            root,
            existing_utils,
            &HeaderMacros::default(),
            findings,
        );
    }

    fn check_rules_with_macros(
        &self,
        file: &str,
        source: &str,
        root: Node<'_>,
        existing_utils: &[UtilitySymbol],
        header_macros: &HeaderMacros,
        findings: &mut Vec<Finding>,
    ) {
        check_c(file, source, root, existing_utils, header_macros, findings);
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["function_definition"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["function"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_call_shaped_line(source, name)
    }
}

/// Where an `if_statement` sits, carried down the walk to avoid quadratic `parent()` walks
/// on long `else if` chains and to prevent dangling-else re-attachment.
#[derive(Clone, Copy)]
enum Slot {
    Statement,
    ElseBranch { head_allows_empty_else: bool },
    Other,
}

impl Slot {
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

/// What the boolean rules need to know about the code around an expression.
#[derive(Clone, Copy)]
struct BoolContext<'a> {
    file: &'a str,
    source: &'a str,
    bools_redefined: bool,
    operands: &'a OperandNames<'a>,
    /// Primitive and pointer locals of the enclosing function; collected for `.h` files only.
    header_vars: Option<&'a BuiltinVars<'a>>,
}

struct WalkFrame<'a> {
    node: Node<'a>,
    parent_kind: &'static str,
    slot: Slot,
    in_opaque: bool,
    /// Index into the per-function primitive locals.
    vars: Option<usize>,
}

fn check_c(
    file: &str,
    source: &str,
    root: Node<'_>,
    existing_utils: &[UtilitySymbol],
    header_macros: &HeaderMacros,
    findings: &mut Vec<Finding>,
) {
    let ident_counts = count_identifiers(root, source);
    let util_map = utility_map(existing_utils, file);
    let macros = function_macro_names(root, source);
    let operands = OperandNames::collect(root, source, header_macros);
    let bools_redefined = redefines_bool_macros(root, source)
        || header_macros.defines("true")
        || header_macros.defines("false");
    let is_header = is_header(file);

    let mut fn_vars: Vec<BuiltinVars<'_>> = Vec::new();
    let mut stack = vec![WalkFrame {
        node: root,
        parent_kind: "",
        slot: Slot::Other,
        in_opaque: false,
        vars: None,
    }];
    let mut cursor = root.walk();
    while let Some(mut frame) = stack.pop() {
        let node = frame.node;
        let kind = node.kind();
        if is_header && kind == "function_definition" {
            fn_vars.push(collect_builtin_vars_except_macros(
                node,
                source,
                header_macros,
            ));
            frame.vars = Some(fn_vars.len() - 1);
        }
        let ctx = BoolContext {
            file,
            source,
            bools_redefined,
            operands: &operands,
            header_vars: frame.vars.map(|idx| &fn_vars[idx]),
        };
        let first_finding = findings.len();

        match kind {
            "if_statement" => check_if_statement(&ctx, node, frame.slot, findings),
            "binary_expression" if !bools_redefined => {
                check_bool_literal_compare(&ctx, node, frame.parent_kind, findings);
            }
            "compound_statement" => {
                check_statement_pairs(&ctx, node, findings);
                check_unreachable_code(file, node, findings);
            }
            "case_statement" => {
                check_unreachable_code(file, node, findings);
            }
            "function_definition" => {
                check_function(file, source, node, &ident_counts, &util_map, findings);
            }
            _ => {}
        }
        if frame.in_opaque {
            drop_edits_since(findings, first_finding);
        }

        if is_doc_container(kind) {
            check_fn_docs(file, source, node, findings);
        }

        frame.in_opaque |= UNEVALUATED_EXPR_KINDS.contains(&kind)
            || is_macro_call(node, source, &macros, header_macros);
        push_children(&frame, &mut cursor, &mut stack);
    }
}

fn push_children<'a>(
    frame: &WalkFrame<'a>,
    cursor: &mut tree_sitter::TreeCursor<'a>,
    stack: &mut Vec<WalkFrame<'a>>,
) {
    let node = frame.node;
    let kind = node.kind();
    let alt_id = (kind == "if_statement")
        .then(|| node.child_by_field_name("alternative").map(|n| n.id()))
        .flatten();
    let case_val_id = (kind == "case_statement")
        .then(|| node.child_by_field_name("value").map(|n| n.id()))
        .flatten();
    let preproc_cond_id = matches!(kind, "preproc_if" | "preproc_elif")
        .then(|| node.child_by_field_name("condition").map(|n| n.id()))
        .flatten();

    let first = stack.len();
    for child in node.named_children(cursor) {
        let child_id = child.id();
        stack.push(WalkFrame {
            node: child,
            parent_kind: kind,
            slot: child_slot_for(kind, frame.slot, child_id, alt_id, case_val_id),
            in_opaque: frame.in_opaque || preproc_cond_id == Some(child_id),
            vars: frame.vars,
        });
    }
    stack[first..].reverse();
}

fn child_slot_for(
    parent_kind: &str,
    parent_slot: Slot,
    child_id: usize,
    alt_id: Option<usize>,
    case_val_id: Option<usize>,
) -> Slot {
    if alt_id == Some(child_id) {
        return Slot::ElseBranch {
            head_allows_empty_else: parent_slot.allows_empty_else_removal(),
        };
    }
    match parent_kind {
        "else_clause" => parent_slot,
        "compound_statement" => Slot::Statement,
        "case_statement" if case_val_id != Some(child_id) => Slot::Statement,
        _ => Slot::Other,
    }
}

fn check_if_statement(
    ctx: &BoolContext<'_>,
    node: Node<'_>,
    slot: Slot,
    findings: &mut Vec<Finding>,
) {
    if slot.allows_empty_else_removal() {
        check_empty_else(ctx.file, ctx.source, node, findings);
    }
    let is_else_if = matches!(slot, Slot::ElseBranch { .. });
    let identical = !is_else_if && check_identical_branches(ctx.file, ctx.source, node, findings);
    if !is_else_if && !ctx.bools_redefined {
        check_redundant_bool_if(ctx, node, findings);
    }
    if matches!(slot, Slot::Statement) && !identical {
        check_redundant_else(ctx.file, node, findings);
    }
}

fn check_function(
    file: &str,
    source: &str,
    node: Node<'_>,
    ident_counts: &HashMap<String, usize>,
    util_map: &HashMap<&str, &UtilitySymbol>,
    findings: &mut Vec<Finding>,
) {
    let name = fn_definition_name(node, source);
    if let Some(body) = node.child_by_field_name("body") {
        let display_name = name.as_deref().unwrap_or("<anonymous>");
        check_deep_nesting(file, node, display_name, body, &C_NESTING, findings);
    }
    let Some(name) = name else {
        return;
    };
    if is_static(node, source) {
        check_single_use_wrapper(file, node, &name, ident_counts, findings);
    } else if name != "main" {
        check_reinvented_util(file, node, &name, util_map, findings);
    }
}

fn has_preproc(node: Node<'_>) -> bool {
    let mut stack = vec![node];
    let mut cursor = node.walk();
    while let Some(n) = stack.pop() {
        if n.kind().starts_with("preproc_") {
            return true;
        }
        stack.extend(n.children(&mut cursor));
    }
    false
}

/// Detects `#define true`, `#define false`, `#undef true`, `#undef false`, which invalidate
/// assumptions about `true`/`false` literals.
fn redefines_bool_macros(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if is_bool_macro_directive(node, source) {
            return true;
        }
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

fn is_bool_macro_directive(node: Node<'_>, source: &str) -> bool {
    match node.kind() {
        "preproc_def" | "preproc_function_def" => node
            .child_by_field_name("name")
            .is_some_and(|n| matches!(node_text(n, source).trim(), "true" | "false")),
        "preproc_call" => {
            let is_def_or_undef = node
                .child_by_field_name("directive")
                .and_then(|d| node_text(d, source).trim().strip_prefix('#'))
                .is_some_and(|d| matches!(d.trim(), "undef" | "define"));
            if !is_def_or_undef {
                return false;
            }
            node.child_by_field_name("argument")
                .and_then(|a| node_text(a, source).split_whitespace().next())
                .is_some_and(|tok| {
                    let ident = tok.split('(').next().unwrap_or(tok);
                    matches!(ident, "true" | "false")
                })
        }
        _ => false,
    }
}

fn is_static(node: Node<'_>, source: &str) -> bool {
    has_storage_class(node, source, "static")
}

fn has_storage_class(node: Node<'_>, source: &str, keyword: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|child| {
        child.kind() == "storage_class_specifier" && node_text(child, source).trim() == keyword
    })
}

fn has_disallowed_temp_specifier(decl: Node<'_>, source: &str) -> bool {
    let mut cursor = decl.walk();
    decl.children(&mut cursor).any(|child| match child.kind() {
        "storage_class_specifier" => matches!(
            node_text(child, source).trim(),
            "static" | "extern" | "_Thread_local" | "thread_local"
        ),
        "type_qualifier" => node_text(child, source).trim() == "volatile",
        _ => false,
    })
}

fn fn_definition_name(fn_def: Node<'_>, source: &str) -> Option<String> {
    fn_def
        .child_by_field_name("declarator")
        .and_then(|d| declarator_name(d, source))
}

fn declarator_name(mut node: Node<'_>, source: &str) -> Option<String> {
    loop {
        match node.kind() {
            "identifier" | "type_identifier" => {
                return Some(node_text(node, source).to_string());
            }
            "init_declarator"
            | "function_declarator"
            | "pointer_declarator"
            | "array_declarator" => {
                node = node.child_by_field_name("declarator")?;
            }
            "parenthesized_declarator" | "attributed_declarator" => {
                node = unwrap_wrapper_declarator(node)?;
            }
            _ => return None,
        }
    }
}

fn unwrap_wrapper_declarator(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find(|c| {
        !matches!(
            c.kind(),
            "comment" | "attribute_declaration" | "attribute_specifier" | "ms_call_modifier"
        )
    })
}

/// Returns the `function_declarator` directly binding the declared identifier, distinguishing
/// function prototypes (`int *foo(int)`) from function pointer variables (`int (*fp)(int)`).
fn innermost_function_declarator(mut node: Node<'_>) -> Option<Node<'_>> {
    let mut last_fn: Option<Node<'_>> = None;
    loop {
        match node.kind() {
            "identifier" | "type_identifier" => return last_fn,
            "function_declarator" => {
                last_fn = Some(node);
                node = node.child_by_field_name("declarator")?;
            }
            "pointer_declarator" | "array_declarator" => {
                last_fn = None;
                node = node.child_by_field_name("declarator")?;
            }
            "init_declarator" => {
                node = node.child_by_field_name("declarator")?;
            }
            "parenthesized_declarator" | "attributed_declarator" => {
                node = unwrap_wrapper_declarator(node)?;
            }
            _ => return None,
        }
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

/// The grammar also parses `TRUE` and `FALSE` as literals, but those are ordinary macros that a
/// header may define as anything (`-1` is common), so only the lowercase spellings count.
pub(super) fn bool_literal(node: Node<'_>, source: &str) -> Option<bool> {
    match node_text(node, source) {
        "true" if node.kind() == "true" => Some(true),
        "false" if node.kind() == "false" => Some(false),
        _ => None,
    }
}

/// Names of function-like macros defined in this file.
pub(super) fn function_macro_names<'a>(root: Node<'_>, source: &'a str) -> HashSet<&'a str> {
    let mut names = HashSet::new();
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if node.kind() == "preproc_function_def"
            && let Some(name) = node.child_by_field_name("name")
        {
            names.insert(node_text(name, source));
        }
        stack.extend(node.named_children(&mut cursor));
    }
    names
}

/// A macro can stringify or decompose its arguments (`assert(x)`, `REQUIRE(a == b)`), so their
/// spelling is observable. Macros from other files are recognized by an all-caps or
/// assert-like name, or by the repository header index.
pub(super) fn is_macro_call(
    node: Node<'_>,
    source: &str,
    macros: &HashSet<&str>,
    header_macros: &HeaderMacros,
) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    let Some(callee) = node
        .child_by_field_name("function")
        .filter(|callee| callee.kind() == "identifier")
    else {
        return false;
    };
    let name = node_text(callee, source);
    macros.contains(name)
        || header_macros.is_opaque(name)
        || is_all_caps(name)
        || name.to_ascii_lowercase().contains("assert")
}

fn is_all_caps(name: &str) -> bool {
    name.contains(|c: char| c.is_ascii_uppercase())
        && !name.contains(|c: char| c.is_ascii_lowercase())
}

/// Which names in this file stand for one value. A macro such as `#define B 1 || c` regroups
/// the expression around it, so a comparison that uses it may not be a boolean at all.
#[derive(Default)]
struct OperandNames<'a> {
    single_value: HashSet<&'a str>,
    regrouping: HashSet<&'a str>,
    /// Names this file `#define`s to anything but a built-in null pointer constant.
    non_null: HashSet<&'a str>,
    header_macros: Option<&'a HeaderMacros>,
}

impl<'a> OperandNames<'a> {
    fn collect(root: Node<'_>, source: &'a str, header_macros: &'a HeaderMacros) -> Self {
        let mut names = Self {
            header_macros: Some(header_macros),
            ..Self::default()
        };
        let mut stack = vec![root];
        let mut cursor = root.walk();
        while let Some(node) = stack.pop() {
            let name = || {
                node.child_by_field_name("name")
                    .map(|n| node_text(n, source))
            };
            match node.kind() {
                "enumerator" => names.single_value.extend(name()),
                "preproc_def" => {
                    let value = node
                        .child_by_field_name("value")
                        .map(|v| node_text(v, source).trim());
                    if value.is_some_and(is_single_value_body) {
                        names.single_value.extend(name());
                    } else {
                        names.regrouping.extend(name());
                    }
                    if !value.is_some_and(is_null_literal_body) {
                        names.non_null.extend(name());
                    }
                }
                "preproc_function_def" => {
                    names.regrouping.extend(name());
                    names.non_null.extend(name());
                }
                _ => {}
            }
            stack.extend(node.named_children(&mut cursor));
        }
        names
    }

    /// Whether `name` may regroup the expression around it: a function-like or multi-token
    /// macro from this file or a repository header.
    fn regroups(&self, name: &str) -> bool {
        self.regrouping.contains(name) || self.header_macros.is_some_and(|m| m.is_opaque(name))
    }

    /// Whether `NULL` or `nullptr` is the built-in null pointer constant: no macro in this file
    /// or a repository header defines it to anything else.
    fn is_builtin_null(&self, name: &str) -> bool {
        !self.non_null.contains(name)
            && !self.header_macros.is_some_and(|m| m.defines_non_null(name))
    }

    /// Whether every name in `expr` stands for one value. An all-caps name this file does not
    /// define is assumed to be a macro with an unknown body.
    fn are_single_values(&self, expr: Node<'_>, source: &str) -> bool {
        let mut stack = vec![expr];
        let mut cursor = expr.walk();
        while let Some(node) = stack.pop() {
            let is_known = match node.kind() {
                "identifier" => {
                    let name = node_text(node, source);
                    let looks_like_macro = name.len() > 1 && is_all_caps(name);
                    !self.regroups(name) && (!looks_like_macro || self.single_value.contains(name))
                }
                "true" | "false" => bool_literal(node, source).is_some(),
                // The grammar reads `NULL` as a literal, but a file may still redefine it.
                "null" => !self.regroups(node_text(node, source)),
                _ => true,
            };
            if !is_known {
                return false;
            }
            stack.extend(node.named_children(&mut cursor));
        }
        true
    }
}

/// A number, optionally signed, or one fully parenthesized expression.
pub(super) fn is_single_value_body(body: &str) -> bool {
    let digits = body.trim_start_matches(['+', '-']);
    if body.len() - digits.len() <= 1
        && digits.starts_with(|c: char| c.is_ascii_digit())
        && digits
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.')
    {
        return true;
    }
    if !body.starts_with('(') || body.contains(['"', '\'', '/']) {
        return false;
    }
    let mut depth = 0usize;
    for (at, c) in body.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            return at + 1 == body.len();
        }
    }
    false
}

/// In C, comparison, logical `&&`/`||`, and unary `!` always produce `0` or `1`, whereas
/// bare identifiers, calls, assignments, commas, and bitwise expressions may hold arbitrary integers.
fn is_provable_c_bool(cond: Node<'_>, source: &str) -> bool {
    let node = unwrap_parens(cond);
    let operator = || {
        node.child_by_field_name("operator")
            .map(|op| node_text(op, source))
    };
    match node.kind() {
        "binary_expression" => matches!(
            operator(),
            Some("==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||")
        ),
        "unary_expression" => operator() == Some("!"),
        _ => false,
    }
}

/// Beyond being a boolean shape, no operand may be a macro that regroups the expression. A
/// `.h` file that parses as C may also be included from C++, where `a == b` can call an
/// overloaded operator, so headers need operands that are locally proven primitive, or
/// pointers compared with `==` or `!=`.
fn is_rewritable_c_bool(ctx: &BoolContext<'_>, cond: Node<'_>) -> bool {
    is_provable_c_bool(cond, ctx.source)
        && ctx.operands.are_single_values(cond, ctx.source)
        && (!is_header(ctx.file)
            || ctx.header_vars.is_some_and(|vars| {
                let is_pointer_operand = |node: Node<'_>| is_pointer_operand(ctx, vars, node);
                is_strictly_builtin_bool_with_pointers(
                    cond,
                    ctx.source,
                    &vars.primitives,
                    &is_pointer_operand,
                )
            }))
}

/// A pointer local or parameter in scope at `node`, or `NULL` / `nullptr` when every macro in
/// this file or a repository header that defines it gives it a null literal body. Any other
/// body, even one value such as `(make_null())`, may be a C++ object with its own `==`.
fn is_pointer_operand(ctx: &BoolContext<'_>, vars: &BuiltinVars<'_>, node: Node<'_>) -> bool {
    let text = node_text(node, ctx.source);
    match node.kind() {
        "identifier" => vars.pointers.get(text).is_some_and(|scopes| {
            let at = node.start_byte();
            scopes.iter().any(|&(start, end)| start <= at && at < end)
        }),
        "null" => matches!(text, "NULL" | "nullptr") && ctx.operands.is_builtin_null(text),
        _ => false,
    }
}

fn is_header(file: &str) -> bool {
    file.to_ascii_lowercase().ends_with(".h")
}

/// If `node` is `!x` where `x` is itself provably boolean, returns the unwrapped text of `x`.
fn unwrap_provable_not(node: Node<'_>, source: &str) -> Option<String> {
    let inner = unwrap_parens(node);
    if inner.kind() != "unary_expression" {
        return None;
    }
    let is_not = inner
        .child_by_field_name("operator")
        .is_some_and(|op| node_text(op, source) == "!");
    if !is_not {
        return None;
    }
    let arg = unwrap_parens(inner.child_by_field_name("argument")?);
    is_provable_c_bool(arg, source).then(|| node_text(arg, source).trim().to_string())
}

fn return_bool(stmt: Node<'_>, source: &str) -> Option<bool> {
    if stmt.kind() != "return_statement" {
        return None;
    }
    match non_comment_named_children(stmt, COMMENT)[..] {
        [expr] => bool_literal(expr, source),
        _ => None,
    }
}

fn branch_return_bool(branch: Node<'_>, source: &str) -> Option<bool> {
    if branch.kind() != "compound_statement" {
        return return_bool(branch, source);
    }
    match non_comment_named_children(branch, COMMENT)[..] {
        [stmt] => return_bool(stmt, source),
        _ => None,
    }
}

/// Tier 1 when the condition is provably `0` or `1`, Tier 2 when it only looks boolean.
fn emit_redundant_bool(
    ctx: &BoolContext<'_>,
    cond: Node<'_>,
    then_bool: bool,
    span: Span,
    form: &str,
    findings: &mut Vec<Finding>,
) {
    let inner = unwrap_parens(cond);
    let text = node_text(inner, ctx.source).trim();
    if text.contains(['\n', '\r']) || !is_provable_c_bool(inner, ctx.source) {
        return;
    }
    if !is_rewritable_c_bool(ctx, inner) {
        findings.push(diagnostic(
            "expr/redundant-bool",
            Severity::Low,
            ctx.file,
            span,
            format!(
                "Redundant boolean {form}; simplify to a direct return if every operand is a plain value."
            ),
            REDUNDANT_BOOL_DIAG_RATIONALE,
        ));
        return;
    }
    let value = if then_bool {
        text.to_string()
    } else {
        unwrap_provable_not(inner, ctx.source).unwrap_or_else(|| format!("!({text})"))
    };
    let replacement = format!("return {value};");
    let range = (span.start_byte, span.end_byte);
    findings.push(safe_fix(
        "expr/redundant-bool",
        ctx.file,
        span,
        range,
        replacement.clone(),
        format!("Simplify redundant boolean {form} to `{replacement}`."),
        REDUNDANT_BOOL_RATIONALE,
    ));
}

/// Tier 1 Safe: drop comment-free empty `else {}` when `consequence` is a braced block in a
/// safe statement-list slot and no preprocessor directives appear inside the `if_statement`.
fn check_empty_else(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cons), Some(alt_clause)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    if cons.kind() != "compound_statement" || alt_clause.kind() != "else_clause" {
        return;
    }
    let is_empty_block = alt_clause.named_child_count() == 1
        && alt_clause
            .named_child(0)
            .is_some_and(|b| b.kind() == "compound_statement" && b.named_child_count() == 0);
    if !is_empty_block || has_descendant_kind(alt_clause, COMMENT) || has_preproc(node) {
        return;
    }
    let gap_has_comment = source
        .get(cons.end_byte()..alt_clause.start_byte())
        .is_none_or(|gap| gap.contains("//") || gap.contains("/*"));
    if gap_has_comment {
        return;
    }
    findings.push(safe_fix(
        "syntax/empty-block",
        file,
        Span::from_node(alt_clause),
        (cons.end_byte(), alt_clause.end_byte()),
        String::new(),
        "Remove empty `else {}` block.".to_string(),
        "An empty else branch has no runtime effect.",
    ));
}

/// Tier 1 Safe: `if (<cond>) { return true; } else { return false; }` becomes `return <cond>;`.
fn check_redundant_bool_if(ctx: &BoolContext<'_>, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cond), Some(cons), Some(alt_clause)) = (
        node.child_by_field_name("condition"),
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let [alt_stmt] = non_comment_named_children(alt_clause, COMMENT)[..] else {
        return;
    };
    let (Some(then_bool), Some(else_bool)) = (
        branch_return_bool(cons, ctx.source),
        branch_return_bool(alt_stmt, ctx.source),
    ) else {
        return;
    };
    if then_bool == else_bool || has_descendant_kind(node, COMMENT) || has_preproc(node) {
        return;
    }
    emit_redundant_bool(
        ctx,
        cond,
        then_bool,
        Span::from_node(node),
        "if/else",
        findings,
    );
}

/// Tier 1 Safe: simplify `<provable-bool> == true` / `!= false` / `== false` / `!= true`.
fn check_bool_literal_compare(
    ctx: &BoolContext<'_>,
    node: Node<'_>,
    parent_kind: &str,
    findings: &mut Vec<Finding>,
) {
    let (Some(left), Some(op_node), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("operator"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    let op = node_text(op_node, ctx.source);
    if !matches!(op, "==" | "!=") {
        return;
    }
    let (lit_val, other) = match (
        bool_literal(left, ctx.source),
        bool_literal(right, ctx.source),
    ) {
        (Some(_), Some(_)) | (None, None) => return,
        (Some(val), None) => (val, right),
        (None, Some(val)) => (val, left),
    };
    // Subtree scans run last so long operator chains without a literal stay linear.
    if node.start_position().row != node.end_position().row
        || has_descendant_kind(node, COMMENT)
        || has_preproc(node)
    {
        return;
    }
    let inner = unwrap_parens(other);
    if bool_literal(inner, ctx.source).is_some() || !is_rewritable_c_bool(ctx, inner) {
        return;
    }
    let keep_positive = (op == "==" && lit_val) || (op == "!=" && !lit_val);
    let inner_text = node_text(inner, ctx.source).trim();
    let safe_bare = matches!(
        parent_kind,
        "parenthesized_expression"
            | "return_statement"
            | "init_declarator"
            | "assignment_expression"
            | "argument_list"
    );
    let (expr, needs_parens) = if keep_positive {
        (inner_text.to_string(), true)
    } else if let Some(unwrapped) = unwrap_provable_not(inner, ctx.source) {
        (unwrapped, true)
    } else {
        (format!("!({inner_text})"), false)
    };
    let mut replacement = if needs_parens && !safe_bare {
        format!("({expr})")
    } else {
        expr
    };
    if would_merge_adjacent_token(ctx.source, node, &replacement) {
        replacement = format!("({replacement})");
    }
    findings.push(bool_literal_compare(
        ctx.file,
        node,
        replacement,
        BOOL_LITERAL_COMPARE_RATIONALE,
    ));
}

/// Adjacent statement pairs in a `compound_statement`:
/// `if (cond) return true; return false;` (Tier 1) and `T x = expr; return x;` (Tier 2).
fn check_statement_pairs(ctx: &BoolContext<'_>, block: Node<'_>, findings: &mut Vec<Finding>) {
    let stmts = non_comment_named_children(block, COMMENT);
    let mut in_guard_ladder = false;
    for pair in stmts.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        match first.kind() {
            "if_statement" if !ctx.bools_redefined && !in_guard_ladder => {
                check_redundant_bool_tail(ctx, first, second, findings);
            }
            "declaration" => {
                check_return_temp(ctx.file, ctx.source, first, second, findings);
            }
            _ => {}
        }
        in_guard_ladder = match first.kind() {
            "declaration" => in_guard_ladder,
            _ => is_bool_guard(first, ctx.source),
        };
    }
}

fn is_bool_guard(stmt: Node<'_>, source: &str) -> bool {
    stmt.kind() == "if_statement"
        && stmt.child_by_field_name("alternative").is_none()
        && stmt
            .child_by_field_name("consequence")
            .is_some_and(|cons| branch_return_bool(cons, source).is_some())
}

fn check_redundant_bool_tail(
    ctx: &BoolContext<'_>,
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
    let (Some(then_bool), Some(after_bool)) = (
        branch_return_bool(cons, ctx.source),
        return_bool(ret, ctx.source),
    ) else {
        return;
    };
    if then_bool == after_bool
        || has_descendant_kind(if_stmt, COMMENT)
        || has_descendant_kind(ret, COMMENT)
        || has_preproc(if_stmt)
        || has_preproc(ret)
    {
        return;
    }
    let gap_is_blank = ctx
        .source
        .get(if_stmt.end_byte()..ret.start_byte())
        .is_some_and(|gap| gap.trim().is_empty());
    if !gap_is_blank {
        return;
    }
    emit_redundant_bool(
        ctx,
        cond,
        then_bool,
        span_covering(if_stmt, ret),
        "if/return",
        findings,
    );
}

/// Tier 2 Diagnostic: `T var = expr;` immediately followed by `return var;`.
fn check_return_temp(
    file: &str,
    source: &str,
    decl: Node<'_>,
    ret: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    if ret.kind() != "return_statement"
        || has_preproc(decl)
        || has_preproc(ret)
        || has_disallowed_temp_specifier(decl, source)
    {
        return;
    }
    let mut cursor = decl.walk();
    let declarators: Vec<Node<'_>> = decl
        .children_by_field_name("declarator", &mut cursor)
        .collect();
    let [init] = declarators[..] else {
        return;
    };
    if init.kind() != "init_declarator" {
        return;
    }
    let Some(var) = init
        .child_by_field_name("declarator")
        .filter(|d| d.kind() == "identifier")
    else {
        return;
    };
    if init
        .child_by_field_name("value")
        .is_none_or(|v| v.kind() == "initializer_list")
    {
        return;
    }
    let [returned] = non_comment_named_children(ret, COMMENT)[..] else {
        return;
    };
    let name = node_text(var, source);
    if returned.kind() == "identifier" && node_text(returned, source) == name {
        findings.push(single_use_return_temp(file, decl, name));
    }
}

fn is_c_exit(kind: &str) -> bool {
    matches!(
        kind,
        "return_statement" | "break_statement" | "continue_statement" | "goto_statement"
    )
}

fn is_empty_stmt(node: Node<'_>) -> bool {
    node.kind() == "empty_statement"
        || (node.kind() == "expression_statement"
            && non_comment_named_children(node, COMMENT).is_empty())
}

fn is_unreachable_skip(stmt: Node<'_>) -> bool {
    is_empty_stmt(stmt)
        || matches!(
            stmt.kind(),
            "type_definition" | "struct_specifier" | "enum_specifier" | "union_specifier"
        )
}

fn unwrap_labeled_stmt(mut stmt: Node<'_>) -> Node<'_> {
    while stmt.kind() == "labeled_statement" {
        let mut cursor = stmt.walk();
        let Some(inner) = stmt
            .named_children(&mut cursor)
            .find(|c| c.kind() != "statement_identifier" && !COMMENT.contains(&c.kind()))
        else {
            break;
        };
        stmt = inner;
    }
    stmt
}

/// Tier 2 Diagnostic: first unreachable executable statement after an unconditional exit
/// in a `compound_statement` or `case_statement`.
fn check_unreachable_code(file: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    let in_case = list.kind() == "case_statement";
    let value_id = in_case
        .then(|| list.child_by_field_name("value").map(|v| v.id()))
        .flatten();
    let mut exited = false;
    let mut reported = false;
    for stmt in non_comment_named_children(list, COMMENT) {
        if value_id == Some(stmt.id()) {
            continue;
        }
        let kind = stmt.kind();
        if kind == "case_statement" || kind.starts_with("preproc_") {
            exited = false;
            reported = false;
            continue;
        }
        if kind == "labeled_statement" {
            exited = is_c_exit(unwrap_labeled_stmt(stmt).kind());
            reported = false;
            continue;
        }
        if exited {
            if has_descendant_kind(stmt, JUMP_TARGETS) {
                exited = false;
                reported = false;
                continue;
            }
            // `return x; break;` is a defensive idiom that `switch` style guides ask for.
            let is_case_break = in_case && kind == "break_statement";
            if !reported && !is_case_break && !is_unreachable_skip(stmt) {
                findings.push(unreachable_code(file, stmt));
                reported = true;
            }
            continue;
        }
        if is_c_exit(kind) {
            exited = true;
        }
    }
}

fn branch_statements(branch: Node<'_>) -> Vec<Node<'_>> {
    if branch.kind() == "compound_statement" {
        non_comment_named_children(branch, COMMENT)
    } else {
        vec![branch]
    }
}

/// Tier 2 Diagnostic: standalone two-way `if`/`else` with structurally identical non-empty
/// comment-free branches. Checks structural equality before scanning subtrees for comments
/// so long chains stay O(N).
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
    let [alt] = non_comment_named_children(alt_clause, COMMENT)[..] else {
        return false;
    };
    if alt.kind() == "if_statement" || is_empty_stmt(cons) || is_empty_stmt(alt) {
        return false;
    }
    let cons_stmts = branch_statements(cons);
    let alt_stmts = branch_statements(alt);
    if cons_stmts.is_empty()
        || cons_stmts.iter().all(|s| is_empty_stmt(*s))
        || !nodes_structurally_equal(&cons_stmts, &alt_stmts, source, COMMENT)
        || has_descendant_kind(cons, COMMENT)
        || has_descendant_kind(alt_clause, COMMENT)
        || has_preproc(node)
    {
        return false;
    }
    findings.push(identical_branches(file, node));
    true
}

/// Tier 2 Diagnostic: unnecessary `else { ... }` after an `if` branch that unconditionally exits.
fn check_redundant_else(file: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let (Some(cons), Some(alt_clause)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let [alt] = non_comment_named_children(alt_clause, COMMENT)[..] else {
        return;
    };
    if alt.kind() != "compound_statement" {
        return;
    }
    let exits = branch_statements(cons)
        .last()
        .is_some_and(|last| is_c_exit(last.kind()));
    if !exits {
        return;
    }
    let alt_stmts = non_comment_named_children(alt, COMMENT);
    let non_trivial = match alt_stmts[..] {
        [] => false,
        [only] => C_NESTING.nesting.contains(&only.kind()),
        _ => true,
    };
    if non_trivial && !has_preproc(node) {
        findings.push(redundant_else(file, alt_clause));
    }
}

fn is_thin_call(node: Node<'_>) -> bool {
    if node.kind() != "call_expression" || node.start_position().row != node.end_position().row {
        return false;
    }
    let mut cursor = node.walk();
    !node
        .children(&mut cursor)
        .any(|part| has_descendant_kind(part, NON_THIN_CALL_KINDS))
}

/// Tier 2 Diagnostic: `static` helper in a `.c` file whose body only returns one thin call
/// and that is referenced once in this translation unit. Skips `.h` headers because callers
/// live in other translation units.
fn check_single_use_wrapper(
    file: &str,
    fn_node: Node<'_>,
    name: &str,
    ident_counts: &HashMap<String, usize>,
    findings: &mut Vec<Finding>,
) {
    if is_header(file) || name == "main" {
        return;
    }
    let Some(body) = fn_node.child_by_field_name("body") else {
        return;
    };
    if has_preproc(body) {
        return;
    }
    let [stmt] = non_comment_named_children(body, COMMENT)[..] else {
        return;
    };
    if stmt.kind() != "return_statement" {
        return;
    }
    let [expr] = non_comment_named_children(stmt, COMMENT)[..] else {
        return;
    };
    if is_thin_call(expr) && ident_counts.get(name) == Some(&2) {
        findings.push(single_use_wrapper(file, fn_node, name));
    }
}

fn is_doc_container(kind: &str) -> bool {
    matches!(
        kind,
        "translation_unit"
            | "declaration_list"
            | "preproc_if"
            | "preproc_ifdef"
            | "preproc_else"
            | "preproc_elif"
            | "preproc_elifdef"
            | "preproc_elifndef"
    )
}

/// Tier 2 Diagnostic: `/** ... */` or `/*! ... */` comment directly before a
/// `function_definition` that only restates its signature.
fn check_fn_docs(file: &str, source: &str, container: Node<'_>, findings: &mut Vec<Finding>) {
    let mut cursor = container.walk();
    let mut previous: Option<Node<'_>> = None;
    for child in container.named_children(&mut cursor) {
        let doc = previous.replace(child);
        if child.kind() != "function_definition" {
            continue;
        }
        let Some(doc) = doc.filter(|d| d.kind() == "comment") else {
            continue;
        };
        let (Some(prose), Some(name)) = (
            c_doc_prose(node_text(doc, source)),
            fn_definition_name(child, source),
        ) else {
            continue;
        };
        let params = param_names(child, source);
        if parrots_signature(&prose, &name, &params) {
            findings.push(parroting_doc(file, Span::from_node(doc), &name));
        }
    }
}

fn c_doc_prose(raw: &str) -> Option<String> {
    if raw.starts_with("/***") || raw == "/**/" || raw == "/*!*/" {
        return None;
    }
    let body = raw
        .strip_prefix("/**")
        .or_else(|| raw.strip_prefix("/*!"))?
        .strip_suffix("*/")?;
    let lower = body.to_ascii_lowercase();
    if DOXYGEN_PRESERVE_MARKERS.iter().any(|m| lower.contains(m)) {
        return None;
    }
    let lines: Vec<&str> = body
        .lines()
        .map(strip_doxygen_line_prefix)
        .filter(|line| !line.is_empty())
        .collect();
    Some(lines.join("\n"))
}

fn strip_doxygen_line_prefix(line: &str) -> &str {
    let trimmed = line.trim().trim_start_matches('*').trim();
    for tag in ["@brief", "\\brief"] {
        if let Some(rest) = trimmed
            .get(..tag.len())
            .filter(|head| head.eq_ignore_ascii_case(tag))
            .and_then(|_| trimmed.get(tag.len()..))
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return rest.trim();
        }
    }
    trimmed
}

fn param_names(fn_def: Node<'_>, source: &str) -> Vec<String> {
    let Some(fn_decl) = fn_def
        .child_by_field_name("declarator")
        .and_then(innermost_function_declarator)
    else {
        return Vec::new();
    };
    let Some(params) = fn_decl.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut cursor = params.walk();
    params
        .named_children(&mut cursor)
        .filter_map(|param| match param.kind() {
            "parameter_declaration" => param
                .child_by_field_name("declarator")
                .and_then(|d| declarator_name(d, source)),
            "identifier" => Some(node_text(param, source).to_string()),
            _ => None,
        })
        .collect()
}

/// Top-level (and `linkage_specification` / header-guard) public C exports: non-`static`
/// functions, prototypes, globals, named `struct`/`enum`/`union` types, and `typedef`s.
fn collect_exports(source: &str, root: Node<'_>, out: &mut Vec<ExportSignature>) {
    let mut pending = vec![root];
    let mut cursor = root.walk();
    while let Some(item) = pending.pop() {
        match item.kind() {
            "translation_unit" | "declaration_list" | "preproc_if" | "preproc_ifdef"
            | "preproc_else" | "preproc_elif" | "preproc_elifdef" | "preproc_elifndef" => {
                let first = pending.len();
                pending.extend(item.named_children(&mut cursor));
                pending[first..].reverse();
            }
            "linkage_specification" => {
                if let Some(body) = item.child_by_field_name("body") {
                    pending.push(body);
                }
            }
            "function_definition" => export_function_definition(source, item, out),
            "declaration" => export_declaration(source, item, out),
            "struct_specifier" | "enum_specifier" | "union_specifier" => {
                export_tag_specifier(source, item, out);
            }
            "type_definition" => export_type_definition(source, item, out),
            _ => {}
        }
    }
}

fn export_function_definition(source: &str, item: Node<'_>, out: &mut Vec<ExportSignature>) {
    if is_static(item, source) {
        return;
    }
    let Some(name) = fn_definition_name(item, source) else {
        return;
    };
    let end = item
        .child_by_field_name("body")
        .map_or(item.end_byte(), |b| b.start_byte());
    let signature = signature_text_until(item, end, source, COMMENT);
    out.push(ExportSignature {
        kind: "function".to_string(),
        name,
        signature,
    });
}

fn export_declaration(source: &str, item: Node<'_>, out: &mut Vec<ExportSignature>) {
    if is_static(item, source) {
        return;
    }
    if let Some(ty) = item.child_by_field_name("type")
        && matches!(
            ty.kind(),
            "struct_specifier" | "enum_specifier" | "union_specifier"
        )
        && ty.child_by_field_name("body").is_some()
    {
        export_tag_specifier(source, ty, out);
    }
    let mut cursor = item.walk();
    let declarators: Vec<Node<'_>> = item
        .children_by_field_name("declarator", &mut cursor)
        .collect();
    let Some(&first_decl) = declarators.first() else {
        return;
    };
    let prefix = signature_text_until(item, first_decl.start_byte(), source, COMMENT);
    for decl in declarators {
        let Some(name) = declarator_name(decl, source) else {
            continue;
        };
        let is_proto =
            decl.kind() != "init_declarator" && innermost_function_declarator(decl).is_some();
        let inner_decl = if decl.kind() == "init_declarator" {
            decl.child_by_field_name("declarator").unwrap_or(decl)
        } else {
            decl
        };
        let decl_sig = signature_text(inner_decl, source, COMMENT);
        let signature = normalize_sig(&format!("{prefix} {decl_sig}"));
        out.push(ExportSignature {
            // Prototypes stay out of `export_fn_kinds`, or a header would make its own
            // definition look like a duplicate utility.
            kind: if is_proto { "prototype" } else { "var" }.to_string(),
            name,
            signature,
        });
    }
}

fn export_tag_specifier(source: &str, item: Node<'_>, out: &mut Vec<ExportSignature>) {
    let Some(name) = field_text(item, "name", source) else {
        return;
    };
    let kind = item.kind().trim_end_matches("_specifier");
    let signature = signature_text(item, source, COMMENT);
    out.push(ExportSignature {
        kind: kind.to_string(),
        name,
        signature,
    });
}

fn export_type_definition(source: &str, item: Node<'_>, out: &mut Vec<ExportSignature>) {
    let signature = signature_text(item, source, COMMENT);
    let mut cursor = item.walk();
    for decl in item.children_by_field_name("declarator", &mut cursor) {
        if let Some(name) = declarator_name(decl, source) {
            out.push(ExportSignature {
                kind: "typedef".to_string(),
                name,
                signature: signature.clone(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::analyze_source_snippet;
    use crate::lang::{extract_public_exports, parse_source};
    use crate::model::{Finding, Language, UtilitySymbol};
    use crate::rewrite::apply_non_overlapping_edits;
    use crate::rules::analyze_tree;

    fn findings_at(file: &str, src: &str) -> Vec<Finding> {
        let parsed = parse_source(src, Language::C).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet(file, src, Language::C).unwrap()
    }

    fn findings(src: &str) -> Vec<Finding> {
        findings_at("src/app.c", src)
    }

    fn rules(src: &str) -> Vec<String> {
        findings(src).into_iter().map(|f| f.rule_id).collect()
    }

    fn count(src: &str, rule: &str) -> usize {
        rules(src).iter().filter(|r| *r == rule).count()
    }

    fn cleaned(src: &str) -> String {
        let edits: Vec<_> = findings(src).into_iter().filter_map(|f| f.edit).collect();
        let (out, _) = apply_non_overlapping_edits(src, &edits);
        let reparsed = parse_source(&out, Language::C).unwrap();
        assert_eq!(
            reparsed.parse_errors, 0,
            "cleaned output must parse:\n{out}"
        );
        assert!(
            findings(&out).into_iter().all(|f| f.edit.is_none()),
            "second pass must be idempotent:\n{out}"
        );
        out
    }

    #[test]
    fn empty_else_removed_only_when_safe_and_preproc_free() {
        let src = "\
void f(int a, int b) {
    if (a) {
        run();
    } else {
    }
    if (a) {
        run();
    } else if (b) {
        run();
    } else {}
    switch (a) {
        case 1:
            if (b) {
                run();
            } else {}
            break;
        default:
            break;
    }
}
";
        let out = cleaned(src);
        assert_eq!(
            out,
            "\
void f(int a, int b) {
    if (a) {
        run();
    }
    if (a) {
        run();
    } else if (b) {
        run();
    }
    switch (a) {
        case 1:
            if (b) {
                run();
            }
            break;
        default:
            break;
    }
}
"
        );
        assert_eq!(count(&out, "syntax/empty-block"), 0);

        for kept in [
            // Braceless outer `if`: dropping inner `else {}` re-attaches outer `else`.
            "void f(int a, int b) { if (a) if (b) { run(); } else {} else { other(); } }\n",
            // Braceless consequence is skipped.
            "void f(int a) { if (a) run(); else {} }\n",
            // Commented empty else or gap comment.
            "void f(int a) { if (a) { run(); } else { /* keep */ } }\n",
            "void f(int a) { if (a) { run(); } /* keep */ else {} }\n",
            // Preprocessor directive inside `if_statement`.
            "void f(int a) { if (a) {\n#ifdef DEBUG\n    log();\n#endif\n    run();\n} else {} }\n",
        ] {
            assert_eq!(count(kept, "syntax/empty-block"), 0, "{kept}");
        }
    }

    #[test]
    fn redundant_bool_rewrites_if_else_and_linear_tail() {
        let src = "\
#include <stdbool.h>
bool a(int x, int y) {
    if (x > y && y != 0) {
        return true;
    } else {
        return false;
    }
}
bool b(int x) {
    if (x == 0) return false;
    else return true;
}
bool c(int x, int y) {
    if (!(x < y)) {
        return false;
    } else {
        return true;
    }
}
bool d(int flag) {
    if (!flag) {
        return false;
    } else {
        return true;
    }
}
bool e(int x) {
    if (x > 0) {
        return true;
    }
    return false;
}
bool f(int x) {
    if (x != 0) return false;
    return true;
}
";
        let out = cleaned(src);
        assert!(out.contains("    return x > y && y != 0;\n}"), "{out}");
        assert!(out.contains("    return !(x == 0);\n}"), "{out}");
        assert!(out.contains("    return x < y;\n}"), "{out}");
        assert!(out.contains("    return !(!flag);\n}"), "{out}");
        assert!(out.contains("    return x > 0;\n}"), "{out}");
        assert!(out.contains("    return !(x != 0);\n}"), "{out}");
        assert_eq!(count(&out, "expr/redundant-bool"), 0);
    }

    #[test]
    fn redundant_bool_skips_unprovable_macros_preproc_and_ladders() {
        let cases = [
            // Bare int flag could hold 42; returning it directly is not guaranteed 0/1.
            "#include <stdbool.h>\nint f(int flag) { if (flag) return true; else return false; }\n",
            // Integer 1/0 returns are never rewritten.
            "int f(int x) { if (x > 0) return 1; else return 0; }\n",
            // Function call, bitwise, assignment, comma are not provably bool.
            "#include <stdbool.h>\nbool f(int a, int b) { if (check(a)) return true; else return false; }\n",
            "#include <stdbool.h>\nbool f(int a, int b) { if (a & b) return true; else return false; }\n",
            "#include <stdbool.h>\nbool f(int a, int b) { if ((a = b)) return true; else return false; }\n",
            "#include <stdbool.h>\nbool f(int a, int b) { if (a, b > 0) return true; else return false; }\n",
            // Macro redefinition of `true` / `false`.
            "#define true 1\nint f(int x) { if (x > 0) return true; else return false; }\n",
            "#undef false\nint f(int x) { if (x > 0) return true; else return false; }\n",
            // Guard ladder keeps its last rung (including across local declarations).
            "#include <stdbool.h>\nbool eq(int a, int b, int c, int d) {\n    if (a != b) return false;\n    int tmp = c + 1;\n    if (tmp != d) return false;\n    return true;\n}\n",
            // Preprocessor inside if/else.
            "#include <stdbool.h>\nbool f(int x) {\n    if (x > 0) {\n#ifdef LOG\n        log();\n#endif\n        return true;\n    } else {\n        return false;\n    }\n}\n",
            // Commented or multi-line condition or `else if`.
            "#include <stdbool.h>\nbool f(int x, int y) { if (x > 0\n && y > 0) return true; else return false; }\n",
            "#include <stdbool.h>\nbool f(int x) { if (x > 0) { /* why */ return true; } else { return false; } }\n",
            "#include <stdbool.h>\nbool f(int x) { if (x > 10) return true; else if (x > 0) return true; else return false; }\n",
        ];
        for src in cases {
            assert_eq!(count(src, "expr/redundant-bool"), 0, "{src}");
        }
    }

    #[test]
    fn guard_ladder_resets_after_unrelated_statement() {
        let src = "\
#include <stdbool.h>
bool f(int a, int b) {
    if (a < 0) return false;
    run();
    if (b == 3) return true;
    return false;
}
";
        let out = cleaned(src);
        assert!(out.contains("    run();\n    return b == 3;\n}"), "{out}");
    }

    #[test]
    fn bool_literal_compare_rewrites_and_preserves_precedence_and_tokens() {
        let src = "\
#include <stdbool.h>
bool a(int x, int y) {
    return (x > y) == true;
}
bool b(int x, int y) {
    return (x > y) == false;
}
bool c(int x, int y) {
    return(x > y) == true;
}
bool d(bool c, bool a, bool b) {
    bool r = c && (a || b) == true;
    return r;
}
void e(int x, int y) {
    bool flag = (x > y) == true;
    flag = true == (x > y);
    if ((x > y) != false) {
        take((x > y) != true);
    }
    take(flag);
}
bool g(int x, int y) {
    return (!(x > y)) == false;
}
";
        let out = cleaned(src);
        assert!(out.contains("    return x > y;\n}"), "{out}");
        assert!(out.contains("    return !(x > y);\n}"), "{out}");
        assert!(out.contains("    return(x > y);\n}"), "{out}");
        assert!(out.contains("    bool r = c && (a || b);\n"), "{out}");
        assert!(out.contains("    bool flag = x > y;\n"), "{out}");
        assert!(out.contains("    flag = x > y;\n"), "{out}");
        assert!(out.contains("    if (x > y) {\n"), "{out}");
        assert!(out.contains("        take(!(x > y));\n"), "{out}");
        assert_eq!(count(&out, "expr/bool-literal-compare"), 0);
    }

    #[test]
    fn bool_literal_compare_skips_sizeof_macros_literals_and_unprovable() {
        let cases = [
            "#include <stdbool.h>\nint f(int a, int b) { return sizeof((a > b) == true); }\n",
            "#include <stdbool.h>\nint f(int a, int b) { return _Generic((a > b) == true, int: 1, default: 0); }\n",
            "#include <stdbool.h>\nbool f(void) { return true == true; }\n",
            "#include <stdbool.h>\nbool f(void) { return false != true; }\n",
            "#include <stdbool.h>\nbool f(int flag) { return flag == true; }\n",
            "#include <stdbool.h>\nbool f(int a) { return check(a) == false; }\n",
            "#define true 1\nint f(int a, int b) { return (a > b) == true; }\n",
            "#include <stdbool.h>\nbool f(int a, int b) { return (a > b) /* keep */ == true; }\n",
            "#include <stdbool.h>\nbool f(int a, int b) { return (a > b)\n    == true; }\n",
            "#if (1 > 0) == true\nint x;\n#endif\n",
        ];
        for src in cases {
            assert_eq!(count(src, "expr/bool-literal-compare"), 0, "{src}");
        }
    }

    #[test]
    fn deep_nesting_flags_threshold_and_keeps_else_if_flat() {
        let deep = "\
int deep(int a) {
    for (int i = 0; i < a; i++) {
        while (a > 0) {
            if (a > 1) {
                switch (a) {
                    case 2:
                        a--;
                        break;
                    default:
                        break;
                }
            }
        }
    }
    return a;
}
";
        assert_eq!(count(deep, "complexity/deep-nesting"), 1);

        let chain = "\
int chain(int x) {
    if (x == 1) {
        return 1;
    } else if (x == 2) {
        return 2;
    } else if (x == 3) {
        return 3;
    } else if (x == 4) {
        return 4;
    } else if (x == 5) {
        return 5;
    }
    return 0;
}
";
        assert_eq!(count(chain, "complexity/deep-nesting"), 0);
    }

    #[test]
    fn identical_branches_flags_standalone_and_suppresses_redundant_else() {
        let identical = "\
int f(int a, int x) {
    if (a) {
        run(x);
        return 1;
    } else {
        run(x);
        return 1;
    }
}
";
        assert_eq!(count(identical, "control/identical-branches"), 1);
        assert_eq!(count(identical, "control/redundant-else"), 0);

        let braceless = "int f(int a) { if (a) return 1; else return 1; }\n";
        assert_eq!(count(braceless, "control/identical-branches"), 1);

        for kept in [
            "int f(int a, int b) { if (a) return 1; else if (b) return 2; else return 2; }\n",
            "void f(int a) { if (a) {} else {} }\n",
            "void f(int a) { if (a) { ; } else { ; } }\n",
            "int f(int a) { if (a) { /* keep */ return 1; } else { return 1; } }\n",
            "int f(int a) { if (a) {\n#ifdef X\n    return 1;\n#endif\n} else {\n#ifdef X\n    return 1;\n#endif\n} }\n",
        ] {
            assert_eq!(count(kept, "control/identical-branches"), 0, "{kept}");
        }
    }

    #[test]
    fn redundant_else_flags_nontrivial_else_after_exit() {
        for flagged in [
            "int f(int x) { if (x == 0) { return -1; } else { int y = x * 2; run(y); } return 0; }\n",
            "void f(int x) { for (int i = 0; i < x; i++) { if (i == 0) continue; else { run(i); run(x); } } }\n",
            "void f(int x) { if (x == 0) { goto done; } else { for (int i = 0; i < x; i++) { run(i); } } done: return; }\n",
        ] {
            assert_eq!(count(flagged, "control/redundant-else"), 1, "{flagged}");
        }

        for kept in [
            "int f(int x) { if (x > 0) { return 1; } else { return 2; } }\n",
            "int f(int x) { if (x > 0) return 1; else if (x < 0) { run(x); run(x); } else { run(x); run(x); } return 0; }\n",
            "void f(int x) { if (x > 0) if (x > 1) { return; } else { run(x); run(x); } }\n",
            "int f(int x) { if (x == 0) { return 1; } else {\n#ifdef FOO\n run(x);\n#endif\n run(x); } return 0; }\n",
        ] {
            assert_eq!(count(kept, "control/redundant-else"), 0, "{kept}");
        }
    }

    #[test]
    fn unreachable_code_resets_on_labels_cases_and_preproc() {
        for flagged in [
            "int f(int x) { return 1; run(x); run(x + 1); }\n",
            "void f(int x) { while (x > 0) { break; run(x); } }\n",
            "int f(int x) { switch (x) { case 1: return 1; run(x); default: return 0; } }\n",
            "int f(int x) { return 1; typedef int T; struct S { int a; }; run(x); }\n",
        ] {
            assert_eq!(count(flagged, "control/unreachable-code"), 1, "{flagged}");
        }

        for kept in [
            "int f(int x) { if (x) goto cleanup; return 0; cleanup: run(x); return 1; }\n",
            "int f(int x) { return 1; ; typedef int T; struct S { int a; }; }\n",
            "int f(int x) { switch (x) { case 1: return 1; case 2: break; default: return 0; } return 0; }\n",
            "int f(int x) {\n#ifdef FAST\n    return 1;\n#endif\n    return x;\n}\n",
            "int f(int x) { return 1;\n#ifdef EXTRA\n    run(x);\n#endif\n}\n",
            "int f(int x) { if (x) goto fail; return 1; { fail: run(x); } return 0; }\n",
            "int f(int x) { switch (x) { case 1: return 1; break; default: return 0; } }\n",
        ] {
            assert_eq!(count(kept, "control/unreachable-code"), 0, "{kept}");
        }
    }

    #[test]
    fn parroting_docstring_flags_boilerplate_and_keeps_doxygen_markers() {
        let src = "\
/**
 * Gets the user.
 * @param user_id the user id
 * @return the user
 */
int get_user(int user_id) {
    return user_id;
}

/*!
 * @brief Gets the count.
 */
int get_count(void) {
    return 0;
}

/**
 * Gets the user.
 * @note Must be called while holding the global mutex.
 */
int get_user_safe(int user_id) {
    return user_id;
}

/**
 * Gets the user.
 * \\warning Returns NULL on allocation failure.
 */
int get_user_checked(int user_id) {
    return user_id;
}

/**
 * Gets the user using `lookup_table`.
 */
int get_user_fast(int user_id) {
    return user_id;
}
";
        assert_eq!(
            count(src, "docs/parroting-docstring"),
            2,
            "{:?}",
            rules(src)
        );
    }

    #[test]
    fn single_use_wrapper_skips_headers_and_complex_forwards() {
        let flagged = "\
static int wrap_add(int a, int b) {
    return add_impl(a, b);
}
int compute(int x, int y) {
    return wrap_add(x, y);
}
";
        assert_eq!(count(flagged, "abstraction/single-use-wrapper"), 1);

        // Static inline helpers in `.h` headers are called from other translation units.
        let header_findings = findings_at("include/math.h", flagged);
        assert!(
            header_findings
                .iter()
                .all(|f| f.rule_id != "abstraction/single-use-wrapper"),
            "{header_findings:?}"
        );

        for kept in [
            // Non-static function is part of external linkage.
            "int wrap_add(int a, int b) { return add_impl(a, b); }\nint compute(int x, int y) { return wrap_add(x, y); }\n",
            // Called twice.
            "static int wrap_add(int a, int b) { return add_impl(a, b); }\nint compute(int x) { return wrap_add(x, 1) + wrap_add(x, 2); }\n",
            // Nested call.
            "static int wrap_add(int a, int b) { return add_impl(norm(a), b); }\nint compute(int x, int y) { return wrap_add(x, y); }\n",
            // Ternary expression.
            "static int wrap_add(int a, int b) { return add_impl(a > 0 ? a : 0, b); }\nint compute(int x, int y) { return wrap_add(x, y); }\n",
            // GNU statement expression.
            "static int wrap_add(int a) { return add_impl(({ int t = a + 1; t; })); }\nint compute(int x) { return wrap_add(x); }\n",
        ] {
            assert_eq!(count(kept, "abstraction/single-use-wrapper"), 0, "{kept}");
        }
    }

    #[test]
    fn single_use_return_temp_skips_storage_qualifiers_pointers_arrays_and_multi() {
        let flagged = "\
int compute(int x) {
    int res = x * 2;
    return res;
}
";
        assert_eq!(count(flagged, "expr/single-use-return-temp"), 1);

        for kept in [
            "int f(int x) { static int res = 1; return res; }\n",
            "int f(int x) { extern int res; return res; }\n",
            "int f(int x) { volatile int res = x; return res; }\n",
            "int f(int x) { thread_local int res = 1; return res; }\n",
            "int *f(int *p) { int *res = p; return res; }\n",
            "int *f(void) { int arr[4] = { 0 }; return arr; }\n",
            "int f(void) { int a = 1, b = 2; return b; }\n",
            "struct P { int x; int y; };\nstruct P f(void) { struct P p = { 1, 2 }; return p; }\n",
            "int f(int x) {\n    int res = x;\n#ifdef FAST\n    res = 0;\n#endif\n    return res;\n}\n",
        ] {
            assert_eq!(count(kept, "expr/single-use-return-temp"), 0, "{kept}");
        }
    }

    #[test]
    fn reinvented_util_matches_non_static_functions_and_skips_static_and_main() {
        let utils = [UtilitySymbol {
            name: "format_date".to_string(),
            normalized_name: "format_date".to_string(),
            file: "src/utils/dates.c".to_string(),
            line: 1,
            language: Language::C,
        }];
        let src = "\
static int format_date_private(void) { return 0; }
static int format_date(void) { return 0; }
int main(void) { return format_date() + format_date_private(); }
int formatDate(int ts) { return ts; }
";
        let parsed = parse_source(src, Language::C).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let found = analyze_tree("src/app.c", src, &parsed.tree, Language::C, &utils);
        let dupes: Vec<_> = found
            .iter()
            .filter(|f| f.rule_id == "duplication/reinvented-util")
            .collect();
        assert_eq!(dupes.len(), 1, "{found:?}");
        assert!(dupes[0].message.contains("formatDate"));
    }

    #[test]
    fn comment_rules_preserve_c_directives_and_doc_comments() {
        let src = "\
// ==========
/** 🚀 Public doc. */
/*! 🚀 Qt-style doc. */
// NOLINT(readability-magic-numbers)
// clang-format off
/* FALLTHROUGH */
// pragma optimize
// 🚀 Compute the sum
int f(int x) {
    // Initialize the counter
    int count = 0;
    return count + x;
}
";
        let out = cleaned(src);
        for kept in [
            "/** 🚀 Public doc. */",
            "/*! 🚀 Qt-style doc. */",
            "// NOLINT(readability-magic-numbers)",
            "// clang-format off",
            "/* FALLTHROUGH */",
            "// pragma optimize",
        ] {
            assert!(out.contains(kept), "lost {kept:?}:\n{out}");
        }
        assert!(out.contains("// Compute the sum\n"), "{out}");
        assert!(!out.contains("// Initialize the counter"), "{out}");
        assert!(!out.contains("=========="), "{out}");
    }

    #[test]
    fn exports_cover_public_symbols_and_ignore_static_and_bodies() {
        let src = "\
#ifndef API_H
#define API_H
extern \"C\" {
    int api_init(int flags);
}
struct Point { int x; int y; };
enum Color { RED, GREEN };
union Value { int i; float f; };
typedef unsigned long usize_t;
int global_count = 0;
int (*callback)(int) = 0;
int *make_buf(int n) { return 0; }
static int hidden_fn(void) { return 1; }
static int hidden_var = 2;
#endif
";
        let parsed = parse_source(src, Language::C).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let exports = extract_public_exports(src, &parsed.tree, Language::C);
        let pairs: Vec<(&str, &str)> = exports
            .iter()
            .map(|e| (e.kind.as_str(), e.name.as_str()))
            .collect();
        for expected in [
            ("prototype", "api_init"),
            ("struct", "Point"),
            ("enum", "Color"),
            ("union", "Value"),
            ("typedef", "usize_t"),
            ("var", "global_count"),
            ("var", "callback"),
            ("function", "make_buf"),
        ] {
            assert!(pairs.contains(&expected), "{expected:?} missing: {pairs:?}");
        }
        for hidden in ["hidden_fn", "hidden_var"] {
            assert!(
                pairs.iter().all(|(_, n)| *n != hidden),
                "{hidden} leaked: {pairs:?}"
            );
        }

        let edited = src.replace("{ return 0; }", "{ /* changed */ return 1; }");
        let reparsed = parse_source(&edited, Language::C).unwrap();
        assert_eq!(
            exports,
            extract_public_exports(&edited, &reparsed.tree, Language::C)
        );
    }

    #[test]
    fn find_symbol_line_and_deep_else_if_chain_stay_iterative() {
        use crate::lang::LanguageAdapter;

        let src = "// int helper(int x)\nint helper(int x) { return x; }\n";
        assert_eq!(super::CAdapter.find_symbol_line(src, "helper"), Some(2));

        let depth = 500;
        let mut chain = String::from("void f(int x) {\n    if (x == 0) { run(); }\n");
        for i in 1..depth {
            chain.push_str(&format!("    else if (x == {i}) {{ run(); }}\n"));
        }
        chain.push_str("    else {}\n}\n");
        let out = cleaned(&chain);
        assert!(!out.contains("else {}"), "trailing empty else removed");
    }

    #[test]
    fn uppercase_bool_macros_and_macro_arguments_are_left_alone() {
        let src = "\
#define str(x) #x
int lt(int a, int b) {
    if (a < b) {
        return TRUE;
    }
    return FALSE;
}
int eq(int a, int b) {
    return (a < b) == TRUE;
}
void args(int a, int b) {
    puts(str((a < b) == true));
    REQUIRE((a < b) == true);
}
";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
        let call = "int f(int a) { return use((a < 1) == true); }\n";
        assert_eq!(cleaned(call), "int f(int a) { return use(a < 1); }\n");
    }

    #[test]
    fn headers_need_locally_proven_primitive_operands() {
        let src = "\
static inline int same(Vec a, Vec b) { return (a == b) == true; }
static inline int differ(Vec a, Vec b) {
    if (a == b) { return false; }
    return true;
}
";
        let in_header = findings_at("inc/vec.h", src);
        assert_eq!(in_header.len(), 1, "{in_header:?}");
        assert!(in_header[0].edit.is_none(), "{in_header:?}");
        assert_eq!(count(src, "expr/bool-literal-compare"), 1);
        assert_eq!(count(src, "expr/redundant-bool"), 1);
        let ints = "static inline int lt(size_t a, uint32_t b) { return (a < b) == true; }\n";
        assert_eq!(findings_at("inc/vec.h", ints).len(), 1);
    }

    #[test]
    fn operands_that_may_be_regrouping_macros_are_reported_not_rewritten() {
        let src = "\
#define B 1 || c
#define LIMIT 10
#define NEG (-1)
#define PAIR (1) + (2)
enum { ST_OK };
int compare(int a, int c) { return a < B == true; }
int pair(int a) { return (a < PAIR) == true; }
int unknown(int a) { if (a < MAX_LEN) { return true; } return false; }
int known(int a) { if (a == ST_OK || a > NEG || a < LIMIT) { return true; } return false; }
int one_letter(int N) { return (N < 3) == true; }
";
        let found = findings(src);
        let fixed: Vec<usize> = found
            .iter()
            .filter(|f| f.edit.is_some())
            .map(|f| f.span.start_line)
            .collect();
        assert_eq!(fixed, [9, 10], "{found:?}");
        let reported: Vec<usize> = found
            .iter()
            .filter(|f| f.edit.is_none())
            .map(|f| f.span.start_line)
            .collect();
        assert_eq!(reported, [8], "{found:?}");
    }

    #[test]
    fn no_rule_rewrites_code_inside_a_macro_call() {
        let src = "\
void f(int a, int b) {
    assert((a < b) == true);
    RUN({ if (a < b) { g(); } else {} });
    RUN({ if (a < b) { return true; } return false; });
}
";
        let parsed = parse_source(src, Language::C).unwrap();
        let found = analyze_tree("src/app.c", src, &parsed.tree, Language::C, &[]);
        assert!(found.iter().all(|f| f.edit.is_none()), "{found:?}");
    }

    #[test]
    fn comment_line_after_a_line_continuation_is_kept() {
        for eol in ["\n", "\r\n"] {
            let src = "#define M(a) \\\n  a; \\\n  /* x */ \\\n// ==============\nint z;\n"
                .replace('\n', eol);
            assert!(findings(&src).is_empty(), "{:?}", findings(&src));
        }
        assert_eq!(
            count(
                "int y;\n// ==============\nint z;\n",
                "comment/divider-banner"
            ),
            1
        );
    }
}
