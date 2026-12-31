use crate::lang::{
    CommentSyntax, LanguageAdapter, node_text, signature_text, signature_text_until,
};
use crate::model::{ExportSignature, Finding, Language, Severity, Span, UtilitySymbol};
use crate::rules::HeaderMacros;
use crate::rules::c_rules::{bool_literal, function_macro_names, is_macro_call};
use crate::rules::java_rules::find_call_shaped_line;
use crate::rules::{
    NestingKinds, bool_literal_compare, check_deep_nesting, check_reinvented_util,
    count_identifiers, diagnostic, drop_edits_since, empty_catch, has_descendant_kind,
    has_same_line_trailing_comment, identical_branches, is_fail_callee, nodes_structurally_equal,
    non_comment_named_children, noop_try_catch, parroting_doc, parrots_signature, redundant_else,
    safe_fix, single_use_return_temp, single_use_wrapper, span_covering, unreachable_code,
    utility_map, would_merge_adjacent_token,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tree_sitter::Node;

const COMMENT: &[&str] = &["comment"];

const CPP_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: COMMENT,
    line_prefixes: &["//"],
    block_delimiters: Some(("/*", "*/")),
    block_line_prefix: Some("*"),
    doc_prefixes: &["/**", "/*!", "///", "//!"],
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
        "iwyu pragma:",
        "pragma",
    ],
    verbatim_markers: &[],
};

const CPP_NESTING: NestingKinds = NestingKinds {
    nesting: &[
        "if_statement",
        "for_statement",
        "for_range_loop",
        "while_statement",
        "do_statement",
        "switch_statement",
        "try_statement",
    ],
    if_kind: "if_statement",
    functions: &["lambda_expression"],
};

const STATEMENT_LISTS: &[&str] = &[
    "compound_statement",
    "case_statement",
    "translation_unit",
    "declaration_list",
];

const EXIT_KINDS: &[&str] = &[
    "return_statement",
    "co_return_statement",
    "throw_statement",
    "break_statement",
    "continue_statement",
    "goto_statement",
];

const CONTROL_KINDS: &[&str] = &[
    "if_statement",
    "for_statement",
    "for_range_loop",
    "while_statement",
    "do_statement",
    "switch_statement",
    "try_statement",
];

/// A name declared directly inside one of these goes out of scope where it ends.
const DECL_SCOPE_KINDS: &[&str] = &[
    "compound_statement",
    "if_statement",
    "for_statement",
    "for_range_loop",
    "while_statement",
    "switch_statement",
    "catch_clause",
];

const UNREACHABLE_SKIP_KINDS: &[&str] = &[
    "empty_statement",
    "type_definition",
    "alias_declaration",
    "using_declaration",
    "static_assert_declaration",
    "class_specifier",
    "struct_specifier",
    "enum_specifier",
];

/// `goto` and `switch` can enter a nested statement holding one of these.
const JUMP_TARGETS: &[&str] = &["labeled_statement", "case_statement"];

/// Conditional groups hold ordinary items; an include guard wraps a whole header in one.
const PREPROC_GROUPS: &[&str] = &[
    "preproc_if",
    "preproc_ifdef",
    "preproc_else",
    "preproc_elif",
    "preproc_elifdef",
    "preproc_elifndef",
];

const PRIMITIVE_TYPE_KEYWORDS: &[&str] = &[
    "bool",
    "char",
    "short",
    "int",
    "long",
    "float",
    "double",
    "wchar_t",
    "char8_t",
    "char16_t",
    "char32_t",
    "size_t",
    "ssize_t",
    "ptrdiff_t",
    "intptr_t",
    "uintptr_t",
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
];

const NON_THIN_KINDS: &[&str] = &[
    "call_expression",
    "lambda_expression",
    "conditional_expression",
    "compound_statement",
    "co_await_expression",
];

const DOC_PRESERVE_MARKERS: &[&str] = &[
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
    "\\throws",
    "\\exception",
    "\\note",
    "\\warning",
    "\\deprecated",
    "\\pre",
    "\\post",
    "\\invariant",
    "`",
    "http://",
    "https://",
];

const REDUNDANT_BOOL_RATIONALE: &str = "Built-in C++ comparison and logical operators over primitive operands always evaluate to `bool` in a `bool`-returning function, so returning the condition directly is equivalent.";

const REDUNDANT_BOOL_DIAG_RATIONALE: &str = "User-defined C++ operators or deduced return types can change types or overload resolution, so this redundant boolean branch is reported as a diagnostic instead of auto-rewritten.";

const BOOL_LITERAL_COMPARE_RATIONALE: &str = "Built-in C++ comparison and logical operators over primitive operands always evaluate to `bool`, so comparing against `true` or `false` is redundant.";

pub struct CppAdapter;

impl LanguageAdapter for CppAdapter {
    fn language(&self) -> Language {
        Language::Cpp
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        tree_sitter_cpp::LANGUAGE.into()
    }

    fn comment_syntax(&self) -> CommentSyntax {
        CPP_COMMENTS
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
        check_cpp(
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
        check_cpp(file, source, root, existing_utils, header_macros, findings);
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["function_definition"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["function", "static method"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_call_shaped_line(source, name)
    }
}

/// Where an `if` sits, carried down the walk so `else if` chains never need O(N) `parent()` climbs.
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

/// Primitive locals and parameters of one function, with the byte ranges where each is in
/// scope. Outside them the same name may be a member or global of a user-defined type.
pub(super) type PrimitiveVars<'a> = HashMap<&'a str, Vec<(usize, usize)>>;

struct FnScope<'a> {
    returns_bool: bool,
    primitive_vars: PrimitiveVars<'a>,
}

struct WalkFrame<'a> {
    node: Node<'a>,
    parent_kind: &'static str,
    slot: Slot,
    scope: Option<usize>,
    in_opaque: bool,
}

struct RuleContext<'a> {
    file: &'a str,
    source: &'a str,
    bools_redefined: bool,
    macros: HashSet<&'a str>,
    header_macros: &'a HeaderMacros,
}

fn check_cpp(
    file: &str,
    source: &str,
    root: Node<'_>,
    existing_utils: &[UtilitySymbol],
    header_macros: &HeaderMacros,
    findings: &mut Vec<Finding>,
) {
    let item_ctx = ItemContext {
        file,
        source,
        is_header: is_header_file(file),
        ident_counts: count_identifiers(root, source),
        util_map: utility_map(existing_utils, file),
    };
    item_ctx.check_containers(root, findings);

    let macros = function_macro_names(root, source);
    let ctx = RuleContext {
        file,
        source,
        bools_redefined: redefines_bool_macros(root, source)
            || ["true", "false", "bool"]
                .iter()
                .any(|name| header_macros.defines(name)),
        macros,
        header_macros,
    };
    let mut scopes: Vec<FnScope<'_>> = Vec::new();
    let mut stack = vec![WalkFrame {
        node: root,
        parent_kind: "",
        slot: Slot::Other,
        scope: None,
        in_opaque: false,
    }];
    let mut cursor = root.walk();

    while let Some(frame) = stack.pop() {
        let child_scope = enter_fn_scope(&ctx, frame.node, frame.scope, &mut scopes);
        let active_scope = child_scope.map(|idx| &scopes[idx]);
        let first_finding = findings.len();
        visit_node(&ctx, &frame, active_scope, findings);
        if frame.in_opaque {
            drop_edits_since(findings, first_finding);
        }
        push_walk_children(&ctx, frame, child_scope, &mut cursor, &mut stack);
    }
}

fn enter_fn_scope<'a>(
    ctx: &RuleContext<'a>,
    node: Node<'a>,
    current: Option<usize>,
    scopes: &mut Vec<FnScope<'a>>,
) -> Option<usize> {
    let source = ctx.source;
    match node.kind() {
        "function_definition" => {
            let scope = FnScope {
                returns_bool: fn_returns_explicit_bool(node, source),
                primitive_vars: collect_primitive_vars_except_macros(
                    node,
                    source,
                    ctx.header_macros,
                ),
            };
            scopes.push(scope);
            Some(scopes.len() - 1)
        }
        "lambda_expression" => {
            let scope = FnScope {
                returns_bool: lambda_returns_explicit_bool(node, source),
                primitive_vars: collect_primitive_vars_except_macros(
                    node,
                    source,
                    ctx.header_macros,
                ),
            };
            scopes.push(scope);
            Some(scopes.len() - 1)
        }
        // Members of a local class hide the enclosing function's locals.
        "class_specifier" | "struct_specifier" | "union_specifier" => None,
        _ => current,
    }
}

fn visit_node(
    ctx: &RuleContext<'_>,
    frame: &WalkFrame<'_>,
    scope: Option<&FnScope<'_>>,
    findings: &mut Vec<Finding>,
) {
    let node = frame.node;
    let kind = node.kind();
    match kind {
        "if_statement" => visit_if_statement(ctx, node, frame.slot, scope, findings),
        "binary_expression" if !ctx.bools_redefined => {
            check_bool_literal_compare(ctx, node, frame.parent_kind, scope, findings);
        }
        "try_statement" => {
            check_noop_try_catch(ctx.file, node, findings);
            check_empty_catch(ctx.file, ctx.source, node, findings);
        }
        "function_definition" | "lambda_expression" => {
            check_fn_nesting(ctx.file, ctx.source, node, findings);
        }
        "compound_statement" => {
            check_unreachable_code(ctx.file, node, findings);
            check_statement_pairs(ctx, node, scope, findings);
        }
        "case_statement" => {
            check_unreachable_code(ctx.file, node, findings);
            check_case_redundant_bool_tail(ctx, node, scope, findings);
        }
        _ => {}
    }
}

fn visit_if_statement(
    ctx: &RuleContext<'_>,
    node: Node<'_>,
    slot: Slot,
    scope: Option<&FnScope<'_>>,
    findings: &mut Vec<Finding>,
) {
    if slot.allows_empty_else_removal() {
        check_empty_else(ctx.file, ctx.source, node, findings);
    }
    let is_else_if = matches!(slot, Slot::ElseBranch { .. });
    let identical = !is_else_if && check_identical_branches(ctx.file, ctx.source, node, findings);
    if !is_else_if {
        check_redundant_bool_if(ctx, node, scope, findings);
    }
    if matches!(slot, Slot::Statement) && !identical {
        check_redundant_else(ctx.file, node, findings);
    }
}

fn push_walk_children<'a>(
    ctx: &RuleContext<'_>,
    frame: WalkFrame<'a>,
    child_scope: Option<usize>,
    cursor: &mut tree_sitter::TreeCursor<'a>,
    stack: &mut Vec<WalkFrame<'a>>,
) {
    let node = frame.node;
    let kind = node.kind();
    let child_opaque = frame.in_opaque
        || matches!(
            kind,
            "sizeof_expression" | "alignof_expression" | "decltype" | "requires_expression"
        )
        || is_macro_call(node, ctx.source, &ctx.macros, ctx.header_macros);
    let alternative_id = (kind == "if_statement")
        .then(|| node.child_by_field_name("alternative").map(|n| n.id()))
        .flatten();
    let case_val_id = (kind == "case_statement")
        .then(|| node.child_by_field_name("value").map(|n| n.id()))
        .flatten();
    let is_stmt_list = STATEMENT_LISTS.contains(&kind);

    let first = stack.len();
    for child in node.named_children(cursor) {
        let child_slot = if alternative_id == Some(child.id()) {
            Slot::ElseBranch {
                head_allows_empty_else: frame.slot.allows_empty_else_removal(),
            }
        } else if kind == "else_clause" {
            frame.slot
        } else if is_stmt_list && case_val_id != Some(child.id()) {
            Slot::Statement
        } else {
            Slot::Other
        };
        stack.push(WalkFrame {
            node: child,
            parent_kind: kind,
            slot: child_slot,
            scope: child_scope,
            in_opaque: child_opaque,
        });
    }
    stack[first..].reverse();
}

fn check_fn_nesting(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let name = if node.kind() == "lambda_expression" {
        "<lambda>".to_string()
    } else {
        extract_fn_name_for_display(node, source)
    };
    check_deep_nesting(file, node, &name, body, &CPP_NESTING, findings);
}

// ---------------------------------------------------------------------------
// Safety helpers: preprocessor, if constexpr, init-statements, primitive vars
// ---------------------------------------------------------------------------

fn is_if_constexpr(if_node: Node<'_>) -> bool {
    let mut cursor = if_node.walk();
    if_node
        .children(&mut cursor)
        .any(|ch| !ch.is_named() && matches!(ch.kind(), "constexpr" | "consteval"))
}

fn has_if_init_or_decl(if_node: Node<'_>) -> bool {
    let Some(cond) = if_node.child_by_field_name("condition") else {
        return false;
    };
    cond.child_by_field_name("initializer").is_some()
        || cond
            .child_by_field_name("value")
            .is_some_and(|v| v.kind() == "declaration")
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

fn redefines_bool_macros(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(n) = stack.pop() {
        let redefines = matches!(n.kind(), "preproc_def" | "preproc_function_def")
            && n.child_by_field_name("name")
                .is_some_and(|name| matches!(node_text(name, source), "true" | "false" | "bool"));
        if redefines {
            return true;
        }
        stack.extend(n.named_children(&mut cursor));
    }
    false
}

fn is_builtin_primitive_type(ty: Node<'_>, source: &str) -> bool {
    match ty.kind() {
        "primitive_type" => PRIMITIVE_TYPE_KEYWORDS.contains(&node_text(ty, source).trim()),
        "sized_type_specifier" => ty
            .child_by_field_name("type")
            .is_none_or(|inner| is_builtin_primitive_type(inner, source)),
        // Every `_t` name in the list is an integer or character type in `std` too.
        "qualified_identifier" => node_text(ty, source)
            .strip_prefix("std::")
            .is_some_and(|name| name.ends_with("_t") && PRIMITIVE_TYPE_KEYWORDS.contains(&name)),
        _ => false,
    }
}

fn plain_or_ref_ident<'a>(decl: Node<'_>, source: &'a str) -> Option<&'a str> {
    let target = if decl.kind() == "init_declarator" {
        decl.child_by_field_name("declarator")?
    } else {
        decl
    };
    match target.kind() {
        "identifier" => Some(node_text(target, source)),
        "reference_declarator" => {
            let children = non_comment_named_children(target, COMMENT);
            let [only] = children[..] else {
                return None;
            };
            (only.kind() == "identifier").then(|| node_text(only, source))
        }
        _ => None,
    }
}

fn collect_declarator_idents<'a>(decl: Node<'_>, source: &'a str, out: &mut HashSet<&'a str>) {
    let mut stack = vec![decl];
    let mut cursor = decl.walk();
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" => {
                out.insert(node_text(n, source));
            }
            "init_declarator"
            | "pointer_declarator"
            | "array_declarator"
            | "function_declarator" => {
                if let Some(inner) = n.child_by_field_name("declarator") {
                    stack.push(inner);
                }
            }
            "reference_declarator"
            | "parenthesized_declarator"
            | "structured_binding_declarator" => {
                stack.extend(n.named_children(&mut cursor));
            }
            _ => {}
        }
    }
}

/// Name declared by `*p`, `**p`, or `*const p`, with no array, function, or reference part.
fn pointer_ident<'a>(decl: Node<'_>, source: &'a str) -> Option<&'a str> {
    let mut target = if decl.kind() == "init_declarator" {
        decl.child_by_field_name("declarator")?
    } else {
        decl
    };
    if target.kind() != "pointer_declarator" {
        return None;
    }
    while target.kind() == "pointer_declarator" {
        target = target.child_by_field_name("declarator")?;
    }
    (target.kind() == "identifier").then(|| node_text(target, source))
}

/// Whether `Type *name;` is certainly a declaration. A statement such as `Foo *p;` with a
/// plain type name could also be `Foo` times `p`, so a local's base type must be a keyword or
/// tag, or the declaration must carry a qualifier. Parameters are never ambiguous.
fn is_unambiguous_pointer_decl(decl: Node<'_>, ty: Option<Node<'_>>) -> bool {
    let tagged = ty.is_some_and(|t| {
        matches!(
            t.kind(),
            "primitive_type"
                | "sized_type_specifier"
                | "struct_specifier"
                | "union_specifier"
                | "enum_specifier"
                | "class_specifier"
        )
    });
    let mut cursor = decl.walk();
    tagged
        || decl
            .children(&mut cursor)
            .any(|c| c.kind() == "type_qualifier")
}

/// Names declared in one function, sorted by whether they are certainly built-in.
#[derive(Default)]
struct CollectedVars<'a> {
    primitives: PrimitiveVars<'a>,
    pointers: PrimitiveVars<'a>,
    others: HashSet<&'a str>,
}

impl<'a> CollectedVars<'a> {
    /// Drops every name that is also declared with another kind anywhere in the function.
    fn into_builtin(self) -> BuiltinVars<'a> {
        let Self {
            mut primitives,
            mut pointers,
            others,
        } = self;
        let pointer_names: HashSet<&str> = pointers.keys().copied().collect();
        pointers.retain(|name, _| !others.contains(name) && !primitives.contains_key(name));
        primitives.retain(|name, _| !others.contains(name) && !pointer_names.contains(name));
        BuiltinVars {
            primitives,
            pointers,
        }
    }
}

/// Locals and parameters of one function whose type is a built-in arithmetic type or a
/// pointer, so no operator on them can be overloaded.
#[derive(Default)]
pub(super) struct BuiltinVars<'a> {
    pub(super) primitives: PrimitiveVars<'a>,
    pub(super) pointers: PrimitiveVars<'a>,
}

fn record_typed_declarator<'a>(
    ty: Option<Node<'_>>,
    declarator: Node<'_>,
    source: &'a str,
    scope_end: usize,
    pointer_decl_ok: bool,
    out: &mut CollectedVars<'a>,
) {
    let is_prim = ty.is_some_and(|t| is_builtin_primitive_type(t, source));
    let range = (declarator.start_byte(), scope_end);
    if is_prim && let Some(name) = plain_or_ref_ident(declarator, source) {
        out.primitives.entry(name).or_default().push(range);
    } else if let Some(name) = pointer_ident(declarator, source).filter(|_| pointer_decl_ok) {
        out.pointers.entry(name).or_default().push(range);
    } else {
        collect_declarator_idents(declarator, source, &mut out.others);
    }
}

fn record_parameter_list<'a>(
    params: Node<'_>,
    source: &'a str,
    scope_end: usize,
    out: &mut CollectedVars<'a>,
) {
    let mut cursor = params.walk();
    for param in params.named_children(&mut cursor) {
        if !matches!(
            param.kind(),
            "parameter_declaration" | "optional_parameter_declaration"
        ) {
            continue;
        }
        let Some(declarator) = param.child_by_field_name("declarator") else {
            continue;
        };
        record_typed_declarator(
            param.child_by_field_name("type"),
            declarator,
            source,
            scope_end,
            true,
            out,
        );
    }
}

fn record_local_declaration<'a>(
    decl: Node<'_>,
    source: &'a str,
    scope_end: usize,
    out: &mut CollectedVars<'a>,
) {
    let ty = decl.child_by_field_name("type");
    let pointer_decl_ok = is_unambiguous_pointer_decl(decl, ty);
    let mut cursor = decl.walk();
    for declarator in decl.children_by_field_name("declarator", &mut cursor) {
        record_typed_declarator(ty, declarator, source, scope_end, pointer_decl_ok, out);
    }
}

/// [`collect_primitive_vars`] without names that a repository header `#define`s as a
/// multi-token object-like macro, whose uses expand to something other than the variable.
pub(super) fn collect_primitive_vars_except_macros<'a>(
    fn_node: Node<'_>,
    source: &'a str,
    header_macros: &HeaderMacros,
) -> PrimitiveVars<'a> {
    let mut vars = collect_primitive_vars(fn_node, source);
    vars.retain(|name, _| !header_macros.is_multi_token(name));
    vars
}

/// [`collect_builtin_vars`] without names that a repository header `#define`s as a
/// multi-token object-like macro.
pub(super) fn collect_builtin_vars_except_macros<'a>(
    fn_node: Node<'_>,
    source: &'a str,
    header_macros: &HeaderMacros,
) -> BuiltinVars<'a> {
    let mut vars = collect_builtin_vars(fn_node, source);
    vars.primitives
        .retain(|name, _| !header_macros.is_multi_token(name));
    vars.pointers
        .retain(|name, _| !header_macros.is_multi_token(name));
    vars
}

pub(super) fn collect_primitive_vars<'a>(fn_node: Node<'_>, source: &'a str) -> PrimitiveVars<'a> {
    collect_builtin_vars(fn_node, source).primitives
}

/// Primitive and pointer locals and parameters of one function. A name declared with any
/// other type anywhere in the function, or with both kinds, is in neither map.
pub(super) fn collect_builtin_vars<'a>(fn_node: Node<'_>, source: &'a str) -> BuiltinVars<'a> {
    let mut out = CollectedVars::default();

    if let Some(params) = fn_parameter_list(fn_node) {
        record_parameter_list(params, source, fn_node.end_byte(), &mut out);
    }

    let mut stack: Vec<(Node<'_>, usize)> = fn_node
        .child_by_field_name("body")
        .map(|body| (body, body.end_byte()))
        .into_iter()
        .collect();
    let mut cursor = fn_node.walk();
    while let Some((n, outer_end)) = stack.pop() {
        let kind = n.kind();
        let scope_end = if DECL_SCOPE_KINDS.contains(&kind) {
            n.end_byte()
        } else {
            outer_end
        };
        match kind {
            "lambda_expression"
            | "function_definition"
            | "class_specifier"
            | "struct_specifier"
            | "union_specifier" => continue,
            "declaration" => record_local_declaration(n, source, scope_end, &mut out),
            "for_range_loop" => {
                if let Some(declarator) = n.child_by_field_name("declarator") {
                    record_typed_declarator(
                        n.child_by_field_name("type"),
                        declarator,
                        source,
                        scope_end,
                        true,
                        &mut out,
                    );
                }
            }
            "catch_clause" => {
                if let Some(params) = n.child_by_field_name("parameters") {
                    record_parameter_list(params, source, scope_end, &mut out);
                }
            }
            // A block-scope enumerator or `using ns::name;` can shadow a local.
            "enumerator" => {
                if let Some(name) = n.child_by_field_name("name") {
                    out.others.insert(node_text(name, source));
                }
            }
            "using_declaration" => {
                let text = node_text(n, source).trim_end_matches(';').trim_end();
                // `using enum E;` brings in names that are not visible here.
                if text.split_whitespace().nth(1) == Some("enum") {
                    return BuiltinVars::default();
                }
                out.others
                    .insert(text.rsplit([':', ' ']).next().unwrap_or(text));
            }
            _ => {}
        }
        stack.extend(
            n.named_children(&mut cursor)
                .map(|child| (child, scope_end)),
        );
    }

    out.into_builtin()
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

fn is_bool_binary_op(op: &str) -> bool {
    matches!(
        op,
        "==" | "!=" | "<" | "<=" | ">" | ">=" | "not_eq" | "&&" | "||" | "and" | "or"
    )
}

fn is_signed_number_literal(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "unary_expression" {
        return false;
    }
    let op_ok = node
        .child_by_field_name("operator")
        .is_some_and(|op| matches!(node_text(op, source), "+" | "-"));
    let arg_ok = node
        .child_by_field_name("argument")
        .is_some_and(|arg| unwrap_parens(arg).kind() == "number_literal");
    op_ok && arg_ok
}

fn is_builtin_bool_leaf(node: Node<'_>, source: &str, primitive_vars: &PrimitiveVars<'_>) -> bool {
    match node.kind() {
        "number_literal" | "char_literal" | "sizeof_expression" | "alignof_expression" => true,
        "true" | "false" => bool_literal(node, source).is_some(),
        "identifier" => primitive_vars
            .get(node_text(node, source))
            .is_some_and(|scopes| {
                let at = node.start_byte();
                scopes.iter().any(|&(start, end)| start <= at && at < end)
            }),
        "unary_expression" => is_signed_number_literal(node, source),
        _ => false,
    }
}

/// True ONLY for built-in comparison/logical/not expressions whose leaves are all literals,
/// `sizeof`/`alignof`, or locally proven primitive variables (never `<=>`, calls, member
/// accesses, subscripts, or potentially overloaded user types).
pub(super) fn is_strictly_builtin_cpp_bool(
    expr: Node<'_>,
    source: &str,
    primitive_vars: &PrimitiveVars<'_>,
) -> bool {
    is_strictly_builtin_bool_with_pointers(expr, source, primitive_vars, &|_| false)
}

/// [`is_strictly_builtin_cpp_bool`] that also accepts `==` and `!=` between operands that
/// `is_pointer_operand` proves are built-in pointers or null pointer constants, when at least
/// one side is such a pointer operand. C++ cannot overload an operator whose operands are all
/// pointers or built-in arithmetic types, so the comparison is built in.
pub(super) fn is_strictly_builtin_bool_with_pointers(
    expr: Node<'_>,
    source: &str,
    primitive_vars: &PrimitiveVars<'_>,
    is_pointer_operand: &dyn Fn(Node<'_>) -> bool,
) -> bool {
    let top = unwrap_parens(expr);
    if !is_comparison_or_logical_cpp(top, source) {
        return false;
    }
    let mut stack = vec![top];
    while let Some(raw) = stack.pop() {
        let node = unwrap_parens(raw);
        if is_builtin_bool_leaf(node, source, primitive_vars)
            || is_pointer_equality(node, source, primitive_vars, is_pointer_operand)
        {
            continue;
        }
        if !push_bool_expr_operands(node, source, &mut stack) {
            return false;
        }
    }
    true
}

fn is_pointer_equality(
    node: Node<'_>,
    source: &str,
    primitive_vars: &PrimitiveVars<'_>,
    is_pointer_operand: &dyn Fn(Node<'_>) -> bool,
) -> bool {
    if node.kind() != "binary_expression"
        || !node
            .child_by_field_name("operator")
            .is_some_and(|op| matches!(node_text(op, source), "==" | "!=" | "not_eq"))
    {
        return false;
    }
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left").map(unwrap_parens),
        node.child_by_field_name("right").map(unwrap_parens),
    ) else {
        return false;
    };
    let builtin = |n| is_pointer_operand(n) || is_builtin_bool_leaf(n, source, primitive_vars);
    (is_pointer_operand(left) || is_pointer_operand(right)) && builtin(left) && builtin(right)
}

fn push_bool_expr_operands<'a>(node: Node<'a>, source: &str, stack: &mut Vec<Node<'a>>) -> bool {
    match node.kind() {
        "binary_expression" => {
            let op_ok = node
                .child_by_field_name("operator")
                .is_some_and(|op| is_bool_binary_op(node_text(op, source)));
            let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) else {
                return false;
            };
            if !op_ok {
                return false;
            }
            stack.push(right);
            stack.push(left);
            true
        }
        "unary_expression" => {
            let op_ok = node
                .child_by_field_name("operator")
                .is_some_and(|op| matches!(node_text(op, source), "!" | "not"));
            let Some(arg) = node.child_by_field_name("argument") else {
                return false;
            };
            if !op_ok {
                return false;
            }
            stack.push(arg);
            true
        }
        _ => false,
    }
}

/// General comparison/logical/not shape (excluding `<=>`, bare identifiers, assignments,
/// and commas) used to emit Tier 2 diagnostics for `expr/redundant-bool`.
fn is_comparison_or_logical_cpp(expr: Node<'_>, source: &str) -> bool {
    let node = unwrap_parens(expr);
    let op = || {
        node.child_by_field_name("operator")
            .map(|o| node_text(o, source))
    };
    match node.kind() {
        "binary_expression" => op().is_some_and(is_bool_binary_op),
        "unary_expression" => matches!(op(), Some("!" | "not")),
        _ => false,
    }
}

fn trailing_return_is_bool(declarator: Node<'_>, source: &str) -> Option<bool> {
    let mut cursor = declarator.walk();
    let trailing = declarator
        .named_children(&mut cursor)
        .find(|ch| ch.kind() == "trailing_return_type")?;
    let td = trailing.named_child(0)?;
    if td.kind() != "type_descriptor" || td.child_by_field_name("declarator").is_some() {
        return Some(false);
    }
    Some(
        td.child_by_field_name("type")
            .is_some_and(|t| t.kind() == "primitive_type" && node_text(t, source).trim() == "bool"),
    )
}

fn fn_returns_explicit_bool(fn_node: Node<'_>, source: &str) -> bool {
    let Some(declarator) = fn_node.child_by_field_name("declarator") else {
        return false;
    };
    // Reject `bool* f()` and `bool& f()` where the top declarator wraps `function_declarator`.
    if declarator.kind() != "function_declarator" {
        return false;
    }
    if let Some(is_bool) = trailing_return_is_bool(declarator, source) {
        return is_bool;
    }
    fn_node
        .child_by_field_name("type")
        .is_some_and(|ty| ty.kind() == "primitive_type" && node_text(ty, source).trim() == "bool")
}

fn lambda_returns_explicit_bool(lambda: Node<'_>, source: &str) -> bool {
    let Some(declarator) = lambda.child_by_field_name("declarator") else {
        return false;
    };
    trailing_return_is_bool(declarator, source).unwrap_or(false)
}

// Tier 1 Safe: syntax/empty-block, expr/bool-literal-compare, expr/redundant-bool

fn check_empty_else(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if is_if_constexpr(node) {
        return;
    }
    let (Some(cons), Some(else_clause)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    if cons.kind() != "compound_statement" || else_clause.kind() != "else_clause" {
        return;
    }
    let is_empty = else_clause
        .named_child(0)
        .is_some_and(|b| b.kind() == "compound_statement" && b.named_child_count() == 0);
    // Subtree scans run last so long `else if` chains stay linear.
    if !is_empty || has_descendant_kind(else_clause, COMMENT) || has_preproc(node) {
        return;
    }
    let gap_has_comment = source
        .get(cons.end_byte()..else_clause.start_byte())
        .is_none_or(|gap| gap.contains("//") || gap.contains("/*"));
    if gap_has_comment {
        return;
    }
    findings.push(safe_fix(
        "syntax/empty-block",
        file,
        Span::from_node(else_clause),
        (cons.end_byte(), else_clause.end_byte()),
        String::new(),
        "Remove empty `else {}` block.".to_string(),
        "An empty else branch has no runtime effect.",
    ));
}

fn return_bool(stmt: Node<'_>, source: &str) -> Option<bool> {
    if stmt.kind() != "return_statement" {
        return None;
    }
    match non_comment_named_children(stmt, COMMENT)[..] {
        [val] => bool_literal(val, source),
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

fn check_bool_literal_compare(
    ctx: &RuleContext<'_>,
    node: Node<'_>,
    parent_kind: &str,
    scope: Option<&FnScope<'_>>,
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
    if !matches!(op, "==" | "!=" | "not_eq") {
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
    let empty_vars = PrimitiveVars::new();
    let primitive_vars = scope.map_or(&empty_vars, |s| &s.primitive_vars);
    if !is_strictly_builtin_cpp_bool(inner, ctx.source, primitive_vars) {
        return;
    }
    let keep_positive = matches!((op, lit_val), ("==", true) | ("!=" | "not_eq", false));
    let inner_text = node_text(inner, ctx.source).trim();
    let mut replacement = format_bool_literal_replacement(inner_text, keep_positive, parent_kind);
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

fn format_bool_literal_replacement(
    inner_text: &str,
    keep_positive: bool,
    parent_kind: &str,
) -> String {
    if !keep_positive {
        return format!("!({inner_text})");
    }
    let safe_bare = matches!(
        parent_kind,
        "parenthesized_expression"
            | "condition_clause"
            | "return_statement"
            | "init_declarator"
            | "assignment_expression"
            | "argument_list"
            | "expression_statement"
    );
    if safe_bare {
        inner_text.to_string()
    } else {
        format!("({inner_text})")
    }
}

fn emit_redundant_bool(
    ctx: &RuleContext<'_>,
    cond: Node<'_>,
    then_bool: bool,
    span: Span,
    form_label: &str,
    scope: Option<&FnScope<'_>>,
    findings: &mut Vec<Finding>,
) {
    let inner = unwrap_parens(cond);
    let cond_text = node_text(inner, ctx.source).trim();
    if cond_text.contains(['\n', '\r']) {
        return;
    }
    let is_safe = scope.is_some_and(|s| {
        s.returns_bool && is_strictly_builtin_cpp_bool(inner, ctx.source, &s.primitive_vars)
    });
    if is_safe {
        let replacement = if then_bool {
            format!("return {cond_text};")
        } else {
            format!("return !({cond_text});")
        };
        let range = (span.start_byte, span.end_byte);
        findings.push(safe_fix(
            "expr/redundant-bool",
            ctx.file,
            span,
            range,
            replacement.clone(),
            format!("Simplify redundant boolean {form_label} to `{replacement}`."),
            REDUNDANT_BOOL_RATIONALE,
        ));
    } else if is_comparison_or_logical_cpp(inner, ctx.source) {
        findings.push(diagnostic(
            "expr/redundant-bool",
            Severity::Low,
            ctx.file,
            span,
            format!(
                "Redundant boolean {form_label}; simplify to direct return if operands use built-in boolean operators and return type is `bool`."
            ),
            REDUNDANT_BOOL_DIAG_RATIONALE,
        ));
    }
}

fn check_redundant_bool_if(
    ctx: &RuleContext<'_>,
    node: Node<'_>,
    scope: Option<&FnScope<'_>>,
    findings: &mut Vec<Finding>,
) {
    if ctx.bools_redefined || is_if_constexpr(node) || has_if_init_or_decl(node) {
        return;
    }
    let (Some(cond_clause), Some(cons), Some(else_clause)) = (
        node.child_by_field_name("condition"),
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let (Some(cond), Some(alt_stmt)) = (
        cond_clause.child_by_field_name("value"),
        else_clause.named_child(0),
    ) else {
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
        scope,
        findings,
    );
}

fn is_bool_guard(stmt: Node<'_>, source: &str) -> bool {
    stmt.kind() == "if_statement"
        && stmt.child_by_field_name("alternative").is_none()
        && stmt
            .child_by_field_name("consequence")
            .is_some_and(|cons| branch_return_bool(cons, source).is_some())
}

fn check_statement_pairs(
    ctx: &RuleContext<'_>,
    block: Node<'_>,
    scope: Option<&FnScope<'_>>,
    findings: &mut Vec<Finding>,
) {
    let stmts = non_comment_named_children(block, COMMENT);
    let mut in_guard_ladder = false;
    for pair in stmts.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        match first.kind() {
            "if_statement" if !in_guard_ladder && !ctx.bools_redefined => {
                check_redundant_bool_tail(ctx, first, second, scope, findings);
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

fn check_case_redundant_bool_tail(
    ctx: &RuleContext<'_>,
    case_node: Node<'_>,
    scope: Option<&FnScope<'_>>,
    findings: &mut Vec<Finding>,
) {
    if ctx.bools_redefined {
        return;
    }
    let val_id = case_node.child_by_field_name("value").map(|n| n.id());
    let stmts: Vec<Node<'_>> = non_comment_named_children(case_node, COMMENT)
        .into_iter()
        .filter(|n| Some(n.id()) != val_id)
        .collect();
    let mut in_guard_ladder = false;
    for pair in stmts.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        if first.kind() == "if_statement" && !in_guard_ladder {
            check_redundant_bool_tail(ctx, first, second, scope, findings);
        }
        in_guard_ladder = match first.kind() {
            "declaration" => in_guard_ladder,
            _ => is_bool_guard(first, ctx.source),
        };
    }
}

fn check_redundant_bool_tail(
    ctx: &RuleContext<'_>,
    if_stmt: Node<'_>,
    ret: Node<'_>,
    scope: Option<&FnScope<'_>>,
    findings: &mut Vec<Finding>,
) {
    if if_stmt.child_by_field_name("alternative").is_some()
        || is_if_constexpr(if_stmt)
        || has_if_init_or_decl(if_stmt)
    {
        return;
    }
    let (Some(cond_clause), Some(cons)) = (
        if_stmt.child_by_field_name("condition"),
        if_stmt.child_by_field_name("consequence"),
    ) else {
        return;
    };
    let Some(cond) = cond_clause.child_by_field_name("value") else {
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
        scope,
        findings,
    );
}

// Tier 2 Diagnostics: return-temp, try/catch, identical-branches, redundant-else, unreachable

fn check_return_temp(
    file: &str,
    source: &str,
    decl: Node<'_>,
    ret: Node<'_>,
    findings: &mut Vec<Finding>,
) {
    if ret.kind() != "return_statement" || has_preproc(decl) || has_preproc(ret) {
        return;
    }
    let is_plain_auto = decl.child_by_field_name("type").is_some_and(|ty| {
        ty.kind() == "placeholder_type_specifier" && node_text(ty, source).trim() == "auto"
    });
    if !is_plain_auto || has_disqualifying_temp_specifier(decl, source) {
        return;
    }
    let mut cursor = decl.walk();
    let declarators: Vec<Node<'_>> = decl
        .children_by_field_name("declarator", &mut cursor)
        .collect();
    let [init] = declarators[..] else {
        return;
    };
    if init.kind() != "init_declarator" || init.child_by_field_name("value").is_none() {
        return;
    }
    let Some(name_node) = init
        .child_by_field_name("declarator")
        .filter(|d| d.kind() == "identifier")
    else {
        return;
    };
    let [returned] = non_comment_named_children(ret, COMMENT)[..] else {
        return;
    };
    let var_name = node_text(name_node, source);
    if returned.kind() == "identifier" && node_text(returned, source) == var_name {
        findings.push(single_use_return_temp(file, decl, var_name));
    }
}

fn has_disqualifying_temp_specifier(decl: Node<'_>, source: &str) -> bool {
    let mut cursor = decl.walk();
    decl.children(&mut cursor).any(|ch| match ch.kind() {
        "storage_class_specifier" => matches!(
            node_text(ch, source).trim(),
            "static" | "thread_local" | "extern"
        ),
        "type_qualifier" => matches!(node_text(ch, source).trim(), "volatile" | "constexpr"),
        _ => false,
    })
}

fn check_noop_try_catch(file: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    let mut cursor = node.walk();
    let clauses: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
    if clauses.iter().any(|c| c.kind() == "field_initializer_list") {
        return;
    }
    let catches: Vec<Node<'_>> = clauses
        .into_iter()
        .filter(|c| c.kind() == "catch_clause")
        .collect();
    let [catch] = catches[..] else {
        return;
    };
    if has_descendant_kind(catch, COMMENT) || has_preproc(catch) {
        return;
    }
    let Some(body) = catch.child_by_field_name("body") else {
        return;
    };
    let [stmt] = non_comment_named_children(body, COMMENT)[..] else {
        return;
    };
    // Only bare `throw;` preserves the dynamic exception type; `throw e;` slices derived types.
    if stmt.kind() == "throw_statement" && stmt.named_child_count() == 0 {
        findings.push(noop_try_catch(file, node));
    }
}

fn is_cpp_fail_callee(callee: &str) -> bool {
    let trimmed = callee.trim();
    is_fail_callee(trimmed)
        || trimmed == "FAIL"
        || trimmed.ends_with("::fail")
        || trimmed.ends_with("::FAIL")
        || trimmed.ends_with("->fail")
        || trimmed.ends_with("->FAIL")
        || trimmed.ends_with(".FAIL")
}

fn stmt_calls_fail(stmt: Node<'_>, source: &str) -> bool {
    let mut stack = vec![stmt];
    let mut cursor = stmt.walk();
    while let Some(n) = stack.pop() {
        if n.kind() == "call_expression"
            && n.child_by_field_name("function")
                .is_some_and(|f| is_cpp_fail_callee(node_text(f, source)))
        {
            return true;
        }
        stack.extend(n.named_children(&mut cursor));
    }
    false
}

fn try_ends_with_fail(try_node: Node<'_>, source: &str) -> bool {
    let Some(body) = try_node.child_by_field_name("body") else {
        return false;
    };
    let stmts = non_comment_named_children(body, COMMENT);
    stmts
        .last()
        .filter(|s| s.kind() == "expression_statement")
        .is_some_and(|last| stmt_calls_fail(*last, source))
}

fn check_empty_catch(file: &str, source: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if try_ends_with_fail(node, source) {
        return;
    }
    let mut cursor = node.walk();
    let silent = node.named_children(&mut cursor).filter(|clause| {
        clause.kind() == "catch_clause"
            && !has_descendant_kind(*clause, COMMENT)
            && !has_preproc(*clause)
            && !has_same_line_trailing_comment(source, clause.end_byte(), &["//", "/*"])
            && clause
                .child_by_field_name("body")
                .is_some_and(|body| non_comment_named_children(body, COMMENT).is_empty())
    });
    for catch in silent {
        findings.push(empty_catch(file, catch));
    }
}

fn branch_statements(branch: Node<'_>) -> Vec<Node<'_>> {
    if branch.kind() == "compound_statement" {
        non_comment_named_children(branch, COMMENT)
    } else {
        vec![branch]
    }
}

fn check_identical_branches(
    file: &str,
    source: &str,
    node: Node<'_>,
    findings: &mut Vec<Finding>,
) -> bool {
    if is_if_constexpr(node) || has_preproc(node) {
        return false;
    }
    let (Some(cons), Some(else_clause)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return false;
    };
    let Some(alt) = else_clause.named_child(0) else {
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
    if cons_stmts.is_empty()
        || cons_stmts.iter().all(|s| s.kind() == "empty_statement")
        || !nodes_structurally_equal(&cons_stmts, &alt_stmts, source, COMMENT)
        || has_descendant_kind(cons, COMMENT)
        || has_descendant_kind(else_clause, COMMENT)
    {
        return false;
    }
    findings.push(identical_branches(file, node));
    true
}

fn check_redundant_else(file: &str, node: Node<'_>, findings: &mut Vec<Finding>) {
    if is_if_constexpr(node) || has_if_init_or_decl(node) || has_preproc(node) {
        return;
    }
    let (Some(cons), Some(else_clause)) = (
        node.child_by_field_name("consequence"),
        node.child_by_field_name("alternative"),
    ) else {
        return;
    };
    let Some(alt_block) = else_clause
        .named_child(0)
        .filter(|b| b.kind() == "compound_statement")
    else {
        return;
    };
    let exits = branch_statements(cons)
        .last()
        .is_some_and(|last| EXIT_KINDS.contains(&last.kind()));
    if !exits {
        return;
    }
    let nontrivial = match non_comment_named_children(alt_block, COMMENT)[..] {
        [] => false,
        [only] => CONTROL_KINDS.contains(&only.kind()),
        _ => true,
    };
    if nontrivial {
        findings.push(redundant_else(file, else_clause));
    }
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

fn is_standalone_type_decl(stmt: Node<'_>) -> bool {
    stmt.kind() == "declaration"
        && stmt.child_by_field_name("declarator").is_none()
        && stmt.child_by_field_name("type").is_some_and(|t| {
            matches!(
                t.kind(),
                "class_specifier" | "struct_specifier" | "enum_specifier"
            )
        })
}

fn check_unreachable_code(file: &str, list: Node<'_>, findings: &mut Vec<Finding>) {
    // `return x; break;` is a defensive idiom that `switch` style guides ask for.
    let in_case = list.kind() == "case_statement";
    let case_val_id = in_case
        .then(|| list.child_by_field_name("value").map(|n| n.id()))
        .flatten();
    let mut exited = false;
    for stmt in non_comment_named_children(list, COMMENT) {
        if case_val_id == Some(stmt.id()) {
            continue;
        }
        let kind = stmt.kind();
        if kind == "labeled_statement" {
            exited = EXIT_KINDS.contains(&unwrap_labeled_stmt(stmt).kind());
        } else if kind == "case_statement"
            || kind.starts_with("preproc_")
            || (exited && has_descendant_kind(stmt, JUMP_TARGETS))
        {
            exited = false;
        } else if exited
            && !UNREACHABLE_SKIP_KINDS.contains(&kind)
            && !(in_case && kind == "break_statement")
            && !is_standalone_type_decl(stmt)
        {
            findings.push(unreachable_code(file, stmt));
            return;
        } else if EXIT_KINDS.contains(&kind) {
            exited = true;
        }
    }
}

// Container pass: docs/parroting-docstring, duplication/reinvented-util,
// abstraction/single-use-wrapper
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Namespace { in_anon_ns: bool },
    Class,
}

struct ItemContext<'a> {
    file: &'a str,
    source: &'a str,
    is_header: bool,
    ident_counts: HashMap<String, usize>,
    util_map: HashMap<&'a str, &'a UtilitySymbol>,
}

impl ItemContext<'_> {
    fn check_containers(&self, root: Node<'_>, findings: &mut Vec<Finding>) {
        let mut pending = vec![(root, ContainerKind::Namespace { in_anon_ns: false })];
        while let Some((container, kind)) = pending.pop() {
            self.scan_container(container, kind, &mut pending, findings);
        }
    }

    fn scan_container<'a>(
        &self,
        container: Node<'a>,
        container_kind: ContainerKind,
        pending: &mut Vec<(Node<'a>, ContainerKind)>,
        findings: &mut Vec<Finding>,
    ) {
        let mut docs: Vec<Node<'a>> = Vec::new();
        let mut cursor = container.walk();
        for item in container.named_children(&mut cursor) {
            if item.kind() == "comment" {
                update_doc_run(item, self.source, &mut docs);
                continue;
            }
            self.handle_container_item(item, container_kind, &docs, pending, findings);
            docs.clear();
        }
    }

    fn handle_container_item<'a>(
        &self,
        item: Node<'a>,
        container_kind: ContainerKind,
        docs: &[Node<'a>],
        pending: &mut Vec<(Node<'a>, ContainerKind)>,
        findings: &mut Vec<Finding>,
    ) {
        let inner = unwrap_template(item);
        match inner.kind() {
            kind if PREPROC_GROUPS.contains(&kind) => pending.push((inner, container_kind)),
            "function_definition" => {
                self.check_fn_item(inner, container_kind, docs, findings);
            }
            "namespace_definition" => {
                if let Some(body) = inner.child_by_field_name("body") {
                    let is_anon = inner.child_by_field_name("name").is_none();
                    let in_anon_ns = match container_kind {
                        ContainerKind::Namespace { in_anon_ns } => in_anon_ns || is_anon,
                        ContainerKind::Class => is_anon,
                    };
                    pending.push((body, ContainerKind::Namespace { in_anon_ns }));
                }
            }
            "linkage_specification" => {
                self.handle_linkage(inner, container_kind, docs, pending, findings);
            }
            "class_specifier" | "struct_specifier" => {
                if let Some(body) = inner.child_by_field_name("body") {
                    pending.push((body, ContainerKind::Class));
                }
            }
            "declaration" => {
                if let Some(ty) = inner.child_by_field_name("type")
                    && matches!(ty.kind(), "class_specifier" | "struct_specifier")
                    && let Some(body) = ty.child_by_field_name("body")
                {
                    pending.push((body, ContainerKind::Class));
                }
            }
            _ => {}
        }
    }

    fn handle_linkage<'a>(
        &self,
        linkage: Node<'a>,
        container_kind: ContainerKind,
        docs: &[Node<'a>],
        pending: &mut Vec<(Node<'a>, ContainerKind)>,
        findings: &mut Vec<Finding>,
    ) {
        let Some(body) = linkage.child_by_field_name("body") else {
            return;
        };
        match body.kind() {
            "declaration_list" => pending.push((body, container_kind)),
            "function_definition" => self.check_fn_item(body, container_kind, docs, findings),
            _ => {}
        }
    }

    fn check_fn_item(
        &self,
        fn_node: Node<'_>,
        container_kind: ContainerKind,
        docs: &[Node<'_>],
        findings: &mut Vec<Finding>,
    ) {
        let Some(info) = inspect_function(fn_node, self.source) else {
            return;
        };
        if !docs.is_empty() && !info.is_special {
            self.check_parroting_doc(fn_node, &info.name, docs, findings);
        }
        if info.is_special || info.name == "main" {
            return;
        }
        match container_kind {
            ContainerKind::Namespace { in_anon_ns } => {
                if !in_anon_ns
                    && !info.is_static
                    && !info.is_qualified
                    && !info.has_virtual_override
                {
                    check_reinvented_util(self.file, fn_node, &info.name, &self.util_map, findings);
                }
                if !self.is_header && !info.is_qualified && (info.is_static || in_anon_ns) {
                    self.check_single_use_wrapper(fn_node, &info.name, findings);
                }
            }
            ContainerKind::Class => {
                if info.is_static && !info.has_virtual_override {
                    check_reinvented_util(self.file, fn_node, &info.name, &self.util_map, findings);
                }
            }
        }
    }

    fn check_parroting_doc(
        &self,
        fn_node: Node<'_>,
        name: &str,
        docs: &[Node<'_>],
        findings: &mut Vec<Finding>,
    ) {
        let (Some(&first), Some(&last)) = (docs.first(), docs.last()) else {
            return;
        };
        let Some(prose) = extract_doxygen_prose(docs, self.source) else {
            return;
        };
        let params = extract_param_names(fn_node, self.source);
        if parrots_signature(&prose, name, &params) {
            findings.push(parroting_doc(self.file, span_covering(first, last), name));
        }
    }

    fn check_single_use_wrapper(&self, fn_node: Node<'_>, name: &str, findings: &mut Vec<Finding>) {
        let Some(body) = fn_node
            .child_by_field_name("body")
            .filter(|b| b.kind() == "compound_statement" && !has_preproc(*b))
        else {
            return;
        };
        let [ret] = non_comment_named_children(body, COMMENT)[..] else {
            return;
        };
        if ret.kind() != "return_statement" {
            return;
        }
        let [expr] = non_comment_named_children(ret, COMMENT)[..] else {
            return;
        };
        // One identifier is the declaration itself, the other the only call site.
        if is_thin_call(expr) && self.ident_counts.get(name) == Some(&2) {
            findings.push(single_use_wrapper(self.file, fn_node, name));
        }
    }
}

fn is_thin_call(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.kind() == "call_expression"
        && node.start_position().row == node.end_position().row
        && !node
            .children(&mut cursor)
            .any(|part| has_descendant_kind(part, NON_THIN_KINDS))
}

fn is_header_file(file: &str) -> bool {
    Path::new(file)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("h")
                || ext.eq_ignore_ascii_case("hpp")
                || ext.eq_ignore_ascii_case("hh")
                || ext.eq_ignore_ascii_case("hxx")
        })
}

fn is_line_doc(text: &str) -> bool {
    text.starts_with("///") && !text.starts_with("////")
}

fn is_block_doc(text: &str) -> bool {
    (text.starts_with("/**") && !text.starts_with("/***") && !text.starts_with("/**/"))
        || (text.starts_with("/*!") && !text.starts_with("/*!*/"))
}

fn update_doc_run<'a>(comment: Node<'a>, source: &str, docs: &mut Vec<Node<'a>>) {
    let text = node_text(comment, source);
    if is_line_doc(text) {
        let contiguous = docs.last().is_some_and(|prev| {
            is_line_doc(node_text(*prev, source))
                && comment.start_position().row <= prev.end_position().row + 1
        });
        if !contiguous {
            docs.clear();
        }
        docs.push(comment);
    } else if is_block_doc(text) {
        docs.clear();
        docs.push(comment);
    } else {
        docs.clear();
    }
}

fn extract_doxygen_prose(docs: &[Node<'_>], source: &str) -> Option<String> {
    let mut raw_lines = Vec::new();
    for &doc in docs {
        let text = node_text(doc, source);
        let lower = text.to_ascii_lowercase();
        if DOC_PRESERVE_MARKERS.iter().any(|m| lower.contains(m)) {
            return None;
        }
        if let Some(body) = text.strip_prefix("///") {
            raw_lines.push(clean_doxygen_line(body.trim()));
        } else {
            let body = text
                .strip_prefix("/**")
                .or_else(|| text.strip_prefix("/*!"))
                .and_then(|s| s.strip_suffix("*/"))?;
            for line in body.lines() {
                let stripped = line.trim().trim_start_matches('*').trim();
                raw_lines.push(clean_doxygen_line(stripped));
            }
        }
    }
    let prose: Vec<&str> = raw_lines
        .iter()
        .map(String::as_str)
        .filter(|l| !l.is_empty())
        .collect();
    if prose.is_empty() {
        None
    } else {
        Some(prose.join("\n"))
    }
}

fn clean_doxygen_line(line: &str) -> String {
    let stripped = line
        .strip_prefix("@brief")
        .or_else(|| line.strip_prefix("\\brief"))
        .or_else(|| line.strip_prefix("@param[in,out]"))
        .or_else(|| line.strip_prefix("\\param[in,out]"))
        .or_else(|| line.strip_prefix("@param[in]"))
        .or_else(|| line.strip_prefix("\\param[in]"))
        .or_else(|| line.strip_prefix("@param[out]"))
        .or_else(|| line.strip_prefix("\\param[out]"))
        .or_else(|| line.strip_prefix("@param"))
        .or_else(|| line.strip_prefix("\\param"))
        .or_else(|| line.strip_prefix("@returns"))
        .or_else(|| line.strip_prefix("\\returns"))
        .or_else(|| line.strip_prefix("@return"))
        .or_else(|| line.strip_prefix("\\return"))
        .unwrap_or(line);
    stripped.trim().to_string()
}

fn extract_param_names(fn_node: Node<'_>, source: &str) -> Vec<String> {
    let Some(params) = fn_parameter_list(fn_node) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut cursor = params.walk();
    for param in params.named_children(&mut cursor) {
        if !matches!(
            param.kind(),
            "parameter_declaration" | "optional_parameter_declaration"
        ) {
            continue;
        }
        let Some(decl) = param.child_by_field_name("declarator") else {
            continue;
        };
        if let Some(ident) = declarator_leaf_ident(decl, source) {
            names.push(ident.to_string());
        }
    }
    names
}

fn declarator_leaf_ident<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    loop {
        match node.kind() {
            "identifier" => return Some(node_text(node, source)),
            "init_declarator"
            | "pointer_declarator"
            | "array_declarator"
            | "function_declarator" => {
                node = node.child_by_field_name("declarator")?;
            }
            "reference_declarator" | "parenthesized_declarator" => {
                node = non_comment_named_children(node, COMMENT)
                    .into_iter()
                    .next()?;
            }
            _ => return None,
        }
    }
}

// Function inspection & public export extraction

struct FnInfo {
    name: String,
    is_static: bool,
    is_qualified: bool,
    is_special: bool,
    has_virtual_override: bool,
}

fn unwrap_template(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "template_declaration" {
        let mut cursor = node.walk();
        let next = node.named_children(&mut cursor).find(|c| {
            !matches!(
                c.kind(),
                "template_parameter_list" | "requires_clause" | "comment"
            )
        });
        let Some(inner) = next else {
            break;
        };
        node = inner;
    }
    node
}

fn find_function_declarator(fn_node: Node<'_>) -> Option<Node<'_>> {
    let mut cur = fn_node.child_by_field_name("declarator")?;
    loop {
        match cur.kind() {
            "function_declarator" => return Some(cur),
            "pointer_declarator" | "array_declarator" => {
                cur = cur.child_by_field_name("declarator")?;
            }
            "reference_declarator" | "parenthesized_declarator" => {
                cur = non_comment_named_children(cur, COMMENT)
                    .into_iter()
                    .next()?;
            }
            _ => return None,
        }
    }
}

fn fn_parameter_list(fn_node: Node<'_>) -> Option<Node<'_>> {
    if fn_node.kind() == "lambda_expression" {
        return fn_node
            .child_by_field_name("declarator")
            .and_then(|d| d.child_by_field_name("parameters"));
    }
    find_function_declarator(fn_node).and_then(|d| d.child_by_field_name("parameters"))
}

fn has_storage_class(node: Node<'_>, source: &str, keyword: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|ch| ch.kind() == "storage_class_specifier" && node_text(ch, source).trim() == keyword)
}

fn has_virtual_specifier(fn_decl: Node<'_>) -> bool {
    let mut cursor = fn_decl.walk();
    fn_decl
        .named_children(&mut cursor)
        .any(|ch| ch.kind() == "virtual_specifier")
}

fn extract_declarator_name(mut node: Node<'_>, source: &str) -> Option<(String, bool, bool)> {
    let mut is_qualified = false;
    loop {
        match node.kind() {
            "identifier" | "field_identifier" => {
                return Some((node_text(node, source).to_string(), is_qualified, false));
            }
            "destructor_name" | "operator_name" | "operator_cast" => {
                return Some((node_text(node, source).to_string(), is_qualified, true));
            }
            "template_function" | "template_method" => {
                node = node.child_by_field_name("name")?;
            }
            "qualified_identifier" => {
                is_qualified = true;
                node = node.child_by_field_name("name")?;
            }
            "parenthesized_declarator" => {
                node = non_comment_named_children(node, COMMENT)
                    .into_iter()
                    .next()?;
            }
            _ => return None,
        }
    }
}

fn inspect_function(fn_node: Node<'_>, source: &str) -> Option<FnInfo> {
    let fn_decl = find_function_declarator(fn_node)?;
    let inner_decl = fn_decl.child_by_field_name("declarator")?;
    let (name, is_qualified, special_name) = extract_declarator_name(inner_decl, source)?;
    // Constructors, destructors, and conversion operators have no return `type` field.
    let is_special = special_name || fn_node.child_by_field_name("type").is_none();
    Some(FnInfo {
        name,
        is_static: has_storage_class(fn_node, source, "static"),
        is_qualified,
        is_special,
        has_virtual_override: has_virtual_specifier(fn_decl),
    })
}

fn extract_fn_name_for_display(fn_node: Node<'_>, source: &str) -> String {
    inspect_function(fn_node, source)
        .map(|info| info.name)
        .unwrap_or_else(|| "<anonymous>".to_string())
}

enum ExportContainer<'a> {
    Namespace {
        node: Node<'a>,
        prefix: String,
    },
    Class {
        node: Node<'a>,
        owner: String,
        class_name: String,
        starts_public: bool,
    },
}

fn collect_exports(source: &str, root: Node<'_>, out: &mut Vec<ExportSignature>) {
    let mut pending = vec![ExportContainer::Namespace {
        node: root,
        prefix: String::new(),
    }];
    while let Some(container) = pending.pop() {
        match container {
            ExportContainer::Namespace { node, prefix } => {
                collect_namespace_exports(source, node, &prefix, &mut pending, out);
            }
            ExportContainer::Class {
                node,
                owner,
                class_name,
                starts_public,
            } => {
                collect_class_exports(
                    source,
                    node,
                    &owner,
                    &class_name,
                    starts_public,
                    &mut pending,
                    out,
                );
            }
        }
    }
}

fn qualify_cpp_name(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}::{name}")
    }
}

fn collect_namespace_exports<'a>(
    source: &str,
    container: Node<'a>,
    prefix: &str,
    pending: &mut Vec<ExportContainer<'a>>,
    out: &mut Vec<ExportSignature>,
) {
    let mut cursor = container.walk();
    for item in container.named_children(&mut cursor) {
        export_namespace_item(source, item, prefix, pending, out);
    }
}

fn export_namespace_item<'a>(
    source: &str,
    item: Node<'a>,
    prefix: &str,
    pending: &mut Vec<ExportContainer<'a>>,
    out: &mut Vec<ExportSignature>,
) {
    let inner = unwrap_template(item);
    match inner.kind() {
        kind if PREPROC_GROUPS.contains(&kind) => pending.push(ExportContainer::Namespace {
            node: inner,
            prefix: prefix.to_string(),
        }),
        "namespace_definition" => {
            let (Some(ns_name), Some(body)) = (
                inner.child_by_field_name("name"),
                inner.child_by_field_name("body"),
            ) else {
                return;
            };
            let next_prefix = qualify_cpp_name(prefix, node_text(ns_name, source).trim());
            pending.push(ExportContainer::Namespace {
                node: body,
                prefix: next_prefix,
            });
        }
        "linkage_specification" => {
            let Some(body) = inner.child_by_field_name("body") else {
                return;
            };
            if body.kind() == "declaration_list" {
                pending.push(ExportContainer::Namespace {
                    node: body,
                    prefix: prefix.to_string(),
                });
            } else if body.kind() == "function_definition" {
                export_free_function(source, item, body, prefix, out);
            }
        }
        "function_definition" => {
            export_free_function(source, item, inner, prefix, out);
        }
        "class_specifier" | "struct_specifier" | "enum_specifier" => {
            export_type_specifier(source, item, inner, prefix, pending, out);
        }
        "declaration" => {
            if let Some(ty) = inner.child_by_field_name("type")
                && matches!(
                    ty.kind(),
                    "class_specifier" | "struct_specifier" | "enum_specifier"
                )
            {
                export_type_specifier(source, item, ty, prefix, pending, out);
            }
        }
        "alias_declaration" => export_alias(source, item, inner, prefix, out),
        "type_definition" => export_typedef(source, inner, prefix, out),
        _ => {}
    }
}

fn export_free_function(
    source: &str,
    sig_node: Node<'_>,
    fn_node: Node<'_>,
    prefix: &str,
    out: &mut Vec<ExportSignature>,
) {
    let Some(info) = inspect_function(fn_node, source) else {
        return;
    };
    if info.is_static || info.is_special {
        return;
    }
    let end = fn_node
        .child_by_field_name("body")
        .map_or(sig_node.end_byte(), |b| b.start_byte());
    let sig = signature_text_until(sig_node, end, source, COMMENT);
    out.push(ExportSignature {
        kind: "function".to_string(),
        name: info.name,
        signature: if prefix.is_empty() {
            sig
        } else {
            format!("{prefix}::{sig}")
        },
    });
}

fn export_type_specifier<'a>(
    source: &str,
    sig_node: Node<'a>,
    spec: Node<'a>,
    prefix: &str,
    pending: &mut Vec<ExportContainer<'a>>,
    out: &mut Vec<ExportSignature>,
) {
    let Some(name_node) = spec.child_by_field_name("name") else {
        return;
    };
    let short_name = node_text(name_node, source).trim();
    let qualified = qualify_cpp_name(prefix, short_name);
    let kind = match spec.kind() {
        "class_specifier" => "class",
        "struct_specifier" => "struct",
        _ => "enum",
    };
    let body = spec.child_by_field_name("body");
    let end = body.map_or(sig_node.end_byte(), |b| b.start_byte());
    out.push(ExportSignature {
        kind: kind.to_string(),
        name: qualified.clone(),
        signature: signature_text_until(sig_node, end, source, COMMENT),
    });
    if matches!(spec.kind(), "class_specifier" | "struct_specifier")
        && let Some(body) = body
    {
        pending.push(ExportContainer::Class {
            node: body,
            owner: qualified,
            class_name: short_name.to_string(),
            starts_public: spec.kind() == "struct_specifier",
        });
    }
}

fn export_alias(
    source: &str,
    sig_node: Node<'_>,
    alias: Node<'_>,
    prefix: &str,
    out: &mut Vec<ExportSignature>,
) {
    let Some(name_node) = alias.child_by_field_name("name") else {
        return;
    };
    out.push(ExportSignature {
        kind: "alias".to_string(),
        name: qualify_cpp_name(prefix, node_text(name_node, source).trim()),
        signature: signature_text(sig_node, source, COMMENT),
    });
}

fn typedef_name<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    loop {
        match node.kind() {
            "type_identifier" | "identifier" => return Some(node_text(node, source).trim()),
            "pointer_declarator" | "array_declarator" | "function_declarator" => {
                node = node.child_by_field_name("declarator")?;
            }
            "reference_declarator" | "parenthesized_declarator" => {
                node = non_comment_named_children(node, COMMENT)
                    .into_iter()
                    .next()?;
            }
            _ => return None,
        }
    }
}

fn export_typedef(source: &str, typedef: Node<'_>, prefix: &str, out: &mut Vec<ExportSignature>) {
    let Some(decl) = typedef.child_by_field_name("declarator") else {
        return;
    };
    let Some(name) = typedef_name(decl, source) else {
        return;
    };
    out.push(ExportSignature {
        kind: "typedef".to_string(),
        name: qualify_cpp_name(prefix, name),
        signature: signature_text(typedef, source, COMMENT),
    });
}

fn collect_class_exports<'a>(
    source: &str,
    body: Node<'a>,
    owner: &str,
    class_name: &str,
    starts_public: bool,
    pending: &mut Vec<ExportContainer<'a>>,
    out: &mut Vec<ExportSignature>,
) {
    let mut is_public = starts_public;
    let mut cursor = body.walk();
    for member in body.named_children(&mut cursor) {
        if member.kind() == "access_specifier" {
            let text = node_text(member, source).trim();
            is_public = text.starts_with("public");
            continue;
        }
        if PREPROC_GROUPS.contains(&member.kind()) {
            pending.push(ExportContainer::Class {
                node: member,
                owner: owner.to_string(),
                class_name: class_name.to_string(),
                starts_public: is_public,
            });
            continue;
        }
        if !is_public {
            continue;
        }
        export_public_class_member(source, member, owner, class_name, pending, out);
    }
}

fn export_public_class_member<'a>(
    source: &str,
    member: Node<'a>,
    owner: &str,
    class_name: &str,
    pending: &mut Vec<ExportContainer<'a>>,
    out: &mut Vec<ExportSignature>,
) {
    let inner = unwrap_template(member);
    match inner.kind() {
        "function_definition" => {
            export_class_method(source, member, inner, owner, class_name, out);
        }
        "class_specifier" | "struct_specifier" | "enum_specifier" => {
            export_type_specifier(source, member, inner, owner, pending, out);
        }
        "field_declaration" | "declaration" => {
            if let Some(ty) = inner.child_by_field_name("type")
                && matches!(
                    ty.kind(),
                    "class_specifier" | "struct_specifier" | "enum_specifier"
                )
            {
                export_type_specifier(source, member, ty, owner, pending, out);
            }
        }
        "alias_declaration" => export_alias(source, member, inner, owner, out),
        "type_definition" => export_typedef(source, inner, owner, out),
        _ => {}
    }
}

fn export_class_method(
    source: &str,
    sig_node: Node<'_>,
    fn_node: Node<'_>,
    owner: &str,
    class_name: &str,
    out: &mut Vec<ExportSignature>,
) {
    let Some(info) = inspect_function(fn_node, source) else {
        return;
    };
    if info.is_special || info.name == class_name {
        return;
    }
    let kind = if info.is_static && !info.has_virtual_override {
        "static method"
    } else {
        "method"
    };
    let end = fn_node
        .child_by_field_name("body")
        .map_or(sig_node.end_byte(), |b| b.start_byte());
    let sig = signature_text_until(sig_node, end, source, COMMENT);
    out.push(ExportSignature {
        kind: kind.to_string(),
        name: info.name,
        signature: format!("{owner}: {sig}"),
    });
}

#[cfg(test)]
mod tests {
    use crate::analyze_source_snippet;
    use crate::lang::{extract_public_exports, parse_source};
    use crate::model::{Finding, Language, Tier, UtilitySymbol};
    use crate::rewrite::apply_non_overlapping_edits;
    use crate::rules::analyze_tree;

    fn findings_for(file: &str, src: &str) -> Vec<Finding> {
        let parsed = parse_source(src, Language::Cpp).unwrap();
        assert_eq!(parsed.parse_errors, 0, "fixture must parse:\n{src}");
        analyze_source_snippet(file, src, Language::Cpp).unwrap()
    }

    fn findings(src: &str) -> Vec<Finding> {
        findings_for("src/app.cpp", src)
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
        let reparsed = parse_source(&out, Language::Cpp).unwrap();
        assert_eq!(
            reparsed.parse_errors, 0,
            "cleaned output must parse:\n{out}"
        );
        out
    }

    #[test]
    fn rewrites_redundant_bool_only_for_provably_primitive_bool_functions() {
        let src = "\
bool is_positive(int a) {
    if (a > 0) {
        return true;
    } else {
        return false;
    }
}

bool not_equal_zero(const int& a, unsigned long b) {
    if (a != 0 && b >= 1) {
        return false;
    }
    return true;
}

auto trailing_bool(int x) -> bool {
    if (x > -1) return true;
    return false;
}
";
        let found = findings(src);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found
                .iter()
                .all(|f| f.tier == Tier::Safe && f.edit.is_some())
        );

        let out = cleaned(src);
        assert!(out.contains("    return a > 0;\n}"), "{out}");
        assert!(out.contains("    return !(a != 0 && b >= 1);\n}"), "{out}");
        assert!(out.contains("    return x > -1;\n}"), "{out}");
        assert!(findings(&out).is_empty(), "idempotent second pass:\n{out}");
    }

    #[test]
    fn user_type_and_auto_return_emit_tier2_diagnostic_not_safe_fix() {
        let src = "\
struct Box { int v; bool operator>(const Box& o) const; };

bool cmp_boxes(const Box& a, const Box& b) {
    if (a > b) {
        return true;
    } else {
        return false;
    }
}

auto deduced_ret(int a) {
    if (a > 0) {
        return true;
    } else {
        return false;
    }
}

bool shadowed_var(int a) {
    Box a{1};
    if (a > a) {
        return true;
    } else {
        return false;
    }
}
";
        let found = findings(src);
        assert_eq!(found.len(), 3, "{found:?}");
        for f in &found {
            assert_eq!(f.rule_id, "expr/redundant-bool");
            assert_eq!(f.tier, Tier::Diagnostic, "{f:?}");
            assert!(f.edit.is_none(), "must not auto-fix: {f:?}");
        }
    }

    #[test]
    fn spaceship_operator_is_never_flagged_as_boolean() {
        let src = "\
bool cmp(int a, int b) {
    if ((a <=> b) == 0) {
        return true;
    } else {
        return false;
    }
}
bool direct_spaceship(int a, int b) {
    if (a <=> b) {
        return true;
    } else {
        return false;
    }
}
";
        let found = findings(src);
        // `(a <=> b) == 0` has a non-builtin-bool inner `<=>` so must NOT be Safe-fixed.
        assert!(found.iter().all(|f| f.edit.is_none()), "{found:?}");
        // Bare `a <=> b` is NOT even a comparison/logical bool shape.
        assert_eq!(
            found
                .iter()
                .filter(|f| f.rule_id == "expr/redundant-bool")
                .count(),
            1,
            "{found:?}"
        );
    }

    #[test]
    fn guard_ladder_keeps_last_rung_and_persists_across_declarations() {
        let src = "\
bool check_all(int a, int b) {
    if (a < 0) return false;
    int doubled = a * 2;
    if (doubled > b) return false;
    return true;
}
";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn bool_literal_compare_rewrites_builtin_and_skips_user_types_and_unevaluated() {
        let src = "\
struct Num { bool operator>(const Num& o) const; };

bool f(int a, int b, Num ua, Num ub) {
    bool x = (a > b) == true;
    bool y = (a < b) != true;
    bool z = (a == b) not_eq false;
    bool u = (ua > ub) == true;
    bool lit = true == false;
    auto sz = sizeof((a > b) == true);
    return x && y && z && u && lit && sz > 0;
}
";
        let found = findings(src);
        let blc: Vec<_> = found
            .iter()
            .filter(|f| f.rule_id == "expr/bool-literal-compare")
            .collect();
        assert_eq!(blc.len(), 3, "{blc:?}");

        let out = cleaned(src);
        assert!(out.contains("bool x = a > b;"), "{out}");
        assert!(out.contains("bool y = !(a < b);"), "{out}");
        assert!(out.contains("bool z = a == b;"), "{out}");
        assert!(out.contains("bool u = (ua > ub) == true;"), "{out}");
        assert!(out.contains("bool lit = true == false;"), "{out}");
        assert!(out.contains("sizeof((a > b) == true)"), "{out}");
        assert_eq!(count(&out, "expr/bool-literal-compare"), 0, "{out}");
    }

    #[test]
    fn bool_macro_redefinition_disables_bool_rewrites() {
        let src = "\
#define true 1
bool f(int a) {
    if (a > 0) { return true; } else { return false; }
}
bool g(int a) {
    return (a > 0) == true;
}
";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn empty_else_removes_safe_empty_blocks_and_skips_dangling_and_constexpr() {
        let src = "\
void run();
void other();
void f(bool a, bool b) {
    if (a) {
        run();
    } else {
    }
    if (a) {
        run();
    } else if (b) {
        run();
    } else {}
    if constexpr (sizeof(int) == 4) {
        run();
    } else {}
    if (a) if (b) { run(); } else {} else { other(); }
    if (a) {
        run();
    } else {
        // intentionally empty
    }
}
";
        assert_eq!(count(src, "syntax/empty-block"), 2, "{:?}", findings(src));
        let out = cleaned(src);
        assert!(
            out.contains("if constexpr (sizeof(int) == 4) {\n        run();\n    } else {}"),
            "{out}"
        );
        assert!(
            out.contains("if (a) if (b) { run(); } else {} else { other(); }"),
            "{out}"
        );
        assert!(out.contains("// intentionally empty"), "{out}");
        assert_eq!(count(&out, "syntax/empty-block"), 0, "{out}");
    }

    #[test]
    fn if_constexpr_is_untouched_by_all_branch_rules() {
        let src = "\
void a();
template <typename T>
bool f() {
    if constexpr (sizeof(T) == 4) {
        return true;
    } else {
        return false;
    }
}
template <typename T>
void g() {
    if constexpr (sizeof(T) == 4) {
        a();
    } else {
        a();
    }
}
template <typename T>
void h() {
    if constexpr (sizeof(T) == 4) {
        return;
    } else {
        a();
        a();
    }
}
";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn empty_catch_and_noop_try_catch_respect_cpp_exception_semantics() {
        let src = "\
void work();
void fail(const char* msg);
struct MyErr {};

void catches() {
    try {
        work();
    } catch (...) {
    }
    try {
        work();
    } catch (const MyErr& e) {
    }
    try {
        work();
    } catch (...) {
        // intentionally ignored
    }
    try {
        work();
    } catch (...) {} // best effort
    try {
        work();
        fail(\"expected throw\");
    } catch (...) {}
}

void rethrows() {
    try {
        work();
    } catch (...) {
        throw;
    }
    try {
        work();
    } catch (const MyErr& e) {
        throw e;
    }
}

struct Ctor {
    int x;
    Ctor() try : x(1) {
        work();
    } catch (...) {
        throw;
    }
};
";
        assert_eq!(count(src, "control/empty-catch"), 2, "{:?}", findings(src));
        assert_eq!(
            count(src, "control/noop-try-catch"),
            1,
            "{:?}",
            findings(src)
        );
    }

    #[test]
    fn redundant_else_and_identical_branches() {
        let src = "\
int get();
void work();
int f(int x) {
    if (x < 0) {
        return -1;
    } else {
        work();
        return x;
    }
}
int init_if() {
    if (auto x = get(); x > 0) {
        return x;
    } else {
        work();
        return x;
    }
}
int dup(int x) {
    if (x > 0) {
        work();
        return 1;
    } else {
        work();
        return 1;
    }
}
";
        let found = findings(src);
        assert_eq!(count(src, "control/redundant-else"), 1, "{found:?}");
        assert_eq!(count(src, "control/identical-branches"), 1, "{found:?}");
    }

    #[test]
    fn unreachable_code_resets_on_goto_label_and_preprocessor() {
        let src = "\
void work();
int f(int x) {
    if (x == 0) {
        return 0;
        work();
    }
    goto done;
    return 1;
done:
    work();
    return 2;
#ifdef EXTRA
    work();
#endif
}
";
        let found = findings(src);
        assert_eq!(count(src, "control/unreachable-code"), 2, "{found:?}");
    }

    #[test]
    fn deep_nesting_measures_cpp_control_flow() {
        let src = "\
void deep(int n) {
    for (int i = 0; i < n; ++i) {
        while (n > 0) {
            if (n > 1) {
                try {
                    --n;
                } catch (...) {
                    // keep going
                }
            }
        }
    }
}
";
        assert_eq!(
            count(src, "complexity/deep-nesting"),
            1,
            "{:?}",
            findings(src)
        );
    }

    #[test]
    fn parroting_docstring_flags_boilerplate_and_keeps_contracts() {
        let src = "\
/// Gets the user.
int get_user(int user_id) {
    return user_id;
}

/**
 * @brief Finds the item.
 * @param item_id The item id.
 * @return The item.
 */
int find_item(int item_id) {
    return item_id;
}

/**
 * Loads the user.
 * @throws std::runtime_error when missing
 */
int load_user(int user_id) {
    return user_id;
}

/// Computes hash.
/// @note Must stay stable across platforms.
int compute_hash(int input) {
    return input;
}
";
        assert_eq!(
            count(src, "docs/parroting-docstring"),
            2,
            "{:?}",
            findings(src)
        );
    }

    #[test]
    fn single_use_return_temp_flags_auto_and_skips_explicit_types_and_refs() {
        let src = "\
struct Foo {};
Foo make();
int& get_ref();

Foo flagged() {
    auto res = make();
    return res;
}

Foo explicit_type() {
    Foo res = make();
    return res;
}

int& ref_auto() {
    auto& r = get_ref();
    return r;
}

Foo static_auto() {
    static auto cached = make();
    return cached;
}
";
        assert_eq!(
            count(src, "expr/single-use-return-temp"),
            1,
            "{:?}",
            findings(src)
        );
    }

    #[test]
    fn single_use_wrapper_checks_file_local_and_skips_headers() {
        let src = "\
int core(int x);
static int wrap_once(int x) {
    return core(x);
}
namespace {
int anon_wrap(int x) {
    return core(x);
}
}
int caller(int v) {
    return wrap_once(v) + anon_wrap(v);
}
";
        assert_eq!(
            count(src, "abstraction/single-use-wrapper"),
            2,
            "{:?}",
            findings(src)
        );
        let header_findings = findings_for("include/app.hpp", src);
        assert_eq!(
            header_findings
                .iter()
                .filter(|f| f.rule_id == "abstraction/single-use-wrapper")
                .count(),
            0,
            "{header_findings:?}"
        );
    }

    #[test]
    fn reinvented_util_and_public_exports() {
        let src = "\
namespace detail {
int format_date(int ts) { return ts; }
static int local_only(int x) { return x; }
class Parser {
    void secret() {}
public:
    Parser() {}
    ~Parser() {}
    bool operator==(const Parser&) const { return true; }
    static int format_date(int ts) { return ts; }
    void parse() {}
};
struct Point {
    int x;
    int norm() const { return x; }
};
using Id = int;
typedef long Epoch;
enum class Mode { Fast, Safe };
}
namespace {
int format_date(int ts) { return ts; }
}
";
        let parsed = parse_source(src, Language::Cpp).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let exports = extract_public_exports(src, &parsed.tree, Language::Cpp);
        let pairs: Vec<(&str, &str)> = exports
            .iter()
            .map(|e| (e.kind.as_str(), e.name.as_str()))
            .collect();
        assert!(pairs.contains(&("function", "format_date")), "{pairs:?}");
        assert!(!pairs.contains(&("function", "local_only")), "{pairs:?}");
        assert!(pairs.contains(&("class", "detail::Parser")), "{pairs:?}");
        assert!(
            pairs.contains(&("static method", "format_date")),
            "{pairs:?}"
        );
        assert!(pairs.contains(&("method", "parse")), "{pairs:?}");
        assert!(!pairs.iter().any(|(_, n)| *n == "secret"), "{pairs:?}");
        assert!(!pairs.iter().any(|(_, n)| *n == "Parser"), "{pairs:?}");
        assert!(!pairs.iter().any(|(_, n)| *n == "~Parser"), "{pairs:?}");
        assert!(pairs.contains(&("struct", "detail::Point")), "{pairs:?}");
        assert!(pairs.contains(&("method", "norm")), "{pairs:?}");
        assert!(pairs.contains(&("alias", "detail::Id")), "{pairs:?}");
        assert!(pairs.contains(&("typedef", "detail::Epoch")), "{pairs:?}");
        assert!(pairs.contains(&("enum", "detail::Mode")), "{pairs:?}");

        let utils = [UtilitySymbol {
            name: "formatDate".to_string(),
            normalized_name: "format_date".to_string(),
            file: "src/utils/dates.cpp".to_string(),
            line: 1,
            language: Language::Cpp,
        }];
        let found = analyze_tree("src/app.cpp", src, &parsed.tree, Language::Cpp, &utils);
        assert_eq!(
            found
                .iter()
                .filter(|f| f.rule_id == "duplication/reinvented-util")
                .count(),
            2,
            "free function + static method, skipping anonymous namespace: {found:?}"
        );
    }

    #[test]
    fn comment_directives_include_pragma_and_cpp_linters() {
        let src = "\
// NOLINT(modernize-use-auto)
// clang-format off
// pragma once
// 🚀 Compute sum
int add(int a, int b) {
    return a + b;
}
";
        let out = cleaned(src);
        assert!(out.contains("// NOLINT(modernize-use-auto)"), "{out}");
        assert!(out.contains("// clang-format off"), "{out}");
        assert!(out.contains("// pragma once"), "{out}");
        assert!(out.contains("// Compute sum"), "{out}");
    }

    #[test]
    fn deeply_nested_namespaces_and_classes_do_not_overflow_stack() {
        let depth = 500;
        let src = format!(
            "{}bool f(int x) {{ if (x > 0) {{ return true; }} else {{ return false; }} }}\n{}",
            (0..depth)
                .map(|i| format!("namespace N{i} {{\n"))
                .collect::<String>(),
            "}\n".repeat(depth)
        );
        let parsed = parse_source(&src, Language::Cpp).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let exports = extract_public_exports(&src, &parsed.tree, Language::Cpp);
        assert_eq!(exports.len(), 1);
        assert_eq!(count(&src, "expr/redundant-bool"), 1);
    }

    #[test]
    fn additional_edge_cases_for_bool_switch_templates_and_wrappers() {
        let src = "\
int core(int x);
int nested_call(int x);

bool bare_int_compare(int c) {
    return c == true;
}

int switch_unreachable(int x) {
    switch (x) {
    case 1:
        return 1;
        core(x);
    case 2:
        return 2;
        using Alias = int;
        static_assert(sizeof(Alias) > 0);
    default:
        return 0;
    }
}

/// Gets the item.
template <typename T>
T get_item(T item) {
    return item;
}

static int non_thin_nested(int x) {
    return core(nested_call(x));
}

static int non_thin_ternary(int x) {
    return x > 0 ? core(x) : 0;
}

int use_wrappers(int v) {
    return non_thin_nested(v) + non_thin_ternary(v);
}
";
        assert_eq!(
            count(src, "expr/bool-literal-compare"),
            0,
            "{:?}",
            findings(src)
        );
        assert_eq!(
            count(src, "control/unreachable-code"),
            1,
            "{:?}",
            findings(src)
        );
        assert_eq!(
            count(src, "docs/parroting-docstring"),
            1,
            "{:?}",
            findings(src)
        );
        assert_eq!(
            count(src, "abstraction/single-use-wrapper"),
            0,
            "{:?}",
            findings(src)
        );
    }

    #[test]
    fn primitive_locals_count_only_inside_their_scope() {
        let src = "\
struct S {
    Money x;
    bool after_block() {
        { int x = 0; use(x); }
        return (x == 1) == true;
    }
    bool after_loop() {
        for (int x = 0; x < 3; ++x) { use(x); }
        if (x == 1) { return true; }
        return false;
    }
    bool before_declaration() {
        bool r = (x == 1) == true;
        int x = 0;
        return r;
    }
    bool enumerator(int x) {
        { enum Local { x }; return (x == 1) == true; }
    }
    bool using_name(int x) {
        { using ns::x; return (x == 1) == true; }
    }
};
";
        assert!(
            findings(src).iter().all(|f| f.edit.is_none()),
            "{:?}",
            findings(src)
        );
        let inside = "\
bool f(int a) {
    for (int i = 0; i < a; ++i) {
        if ((i == a) == true) { return use(i); }
    }
    int n = 1, m = (n == a) == true;
    return m;
}
";
        assert_eq!(count(inside, "expr/bool-literal-compare"), 2);
    }

    #[test]
    fn uppercase_bool_macros_and_macro_arguments_are_left_alone() {
        let src = "\
#define str(x) #x
bool lt(int a, int b) {
    if (a < b) { return TRUE; }
    return FALSE;
}
bool eq(int a, int b) { return (a < b) == TRUE; }
bool leaf(int a) { return (a == 1 && TRUE) == true; }
void args(int a, int b) {
    puts(str((a < b) == true));
    REQUIRE((a < b) == true);
}
";
        assert!(findings(src).is_empty(), "{:?}", findings(src));
    }

    #[test]
    fn local_classes_requires_expressions_and_macro_calls_are_not_rewritten() {
        let src = "\
bool in_struct() {
    int x = 0;
    struct L { Money x; bool b = (x < 1) == true; };
    return L{}.b;
}
bool in_union() {
    int x = 0;
    union L { Money x; bool b = (x < 1) == true; };
    return L{}.b;
}
template <class T> bool in_requires(int x) {
    return requires (T x) { (x < 1) == true; };
}
void in_macro(int a, int b) {
    assert((a < b) == true);
    RUN([](int a, int b) -> bool { if (a < b) { return true; } else { return false; } });
    RUN([](int a, int b) -> bool { if (a < b) { a = 1; } else {} return a; });
}
";
        let found = findings(src);
        assert!(found.iter().all(|f| f.edit.is_none()), "{found:?}");
        let ok = "bool f(size_t a, uint32_t b) { if (a < b) { return true; } return false; }\n";
        assert_eq!(
            cleaned(ok),
            "bool f(size_t a, uint32_t b) { return a < b; }\n"
        );
    }

    #[test]
    fn std_integer_types_are_primitive_and_using_enum_hides_everything() {
        let ok = "bool f(std::size_t a, std::uint32_t b) { if (a < b) { return true; } return false; }\n";
        assert_eq!(
            cleaned(ok),
            "bool f(std::size_t a, std::uint32_t b) { return a < b; }\n"
        );
        let other = "bool f(std::string a, my::size_t b) { return (a == b) == true; }\n";
        assert!(findings(other).is_empty());
        let hidden = "bool f(int x) { using enum E; return (x < 1) == true; }\n";
        assert!(findings(hidden).is_empty());
    }
}
