use crate::error::{ChiselError, Result};
use crate::model::{ExportSignature, Finding, Language, LanguageFamily, Span, UtilitySymbol};
use crate::rules::HeaderMacros;
use crate::rules::c_rules::CAdapter;
use crate::rules::cpp_rules::CppAdapter;
use crate::rules::csharp_rules::CSharpAdapter;
use crate::rules::go_rules::GoAdapter;
use crate::rules::java_rules::JavaAdapter;
use crate::rules::kotlin_rules::KotlinAdapter;
use crate::rules::rust_rules::RustAdapter;
use crate::rules::{py_rules, ts_rules};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::{Node, Parser, Tree};

mod macro_mask;

/// How a language spells comments, so comment rules and the profiler stay grammar-agnostic.
#[derive(Debug, Clone, Copy)]
pub struct CommentSyntax {
    /// Tree-sitter node kinds that hold a comment.
    pub node_kinds: &'static [&'static str],
    pub line_prefixes: &'static [&'static str],
    pub block_delimiters: Option<(&'static str, &'static str)>,
    /// Conventional start of continuation lines inside a block comment (JSDoc ` * `).
    pub block_line_prefix: Option<&'static str>,
    /// Documentation comments are API surface (and may hold doctests), so they are never rewritten.
    pub doc_prefixes: &'static [&'static str],
    /// Tools read these comments, so a comment whose body starts with one is never rewritten.
    pub directive_prefixes: &'static [&'static str],
    /// A comment starting with one of these turns the rest of its contiguous comment run into
    /// data that tooling compares verbatim (Go example `// Output:` blocks).
    pub verbatim_markers: &'static [&'static str],
}

/// Everything the engine needs to know about one language. Supporting a new language means
/// implementing this trait in one module and adding a `REGISTRY` entry for its extensions.
pub trait LanguageAdapter: Sync {
    fn language(&self) -> Language;
    fn tree_sitter_language(&self) -> tree_sitter::Language;
    fn comment_syntax(&self) -> CommentSyntax;
    /// Unsorted public export signatures; a rewrite that changes them is aborted.
    fn extract_public_exports(&self, source: &str, root: Node<'_>) -> Vec<ExportSignature>;
    /// Language-specific AST rules. `existing_utils` only holds utilities from the same
    /// `LanguageFamily`.
    fn check_rules(
        &self,
        file: &str,
        source: &str,
        root: Node<'_>,
        existing_utils: &[UtilitySymbol],
        findings: &mut Vec<Finding>,
    );
    /// Like `check_rules`, with the `#define`s indexed from the repository's C and C++
    /// headers. Only the C and C++ adapters read them.
    fn check_rules_with_macros(
        &self,
        file: &str,
        source: &str,
        root: Node<'_>,
        existing_utils: &[UtilitySymbol],
        _header_macros: &HeaderMacros,
        findings: &mut Vec<Finding>,
    ) {
        self.check_rules(file, source, root, existing_utils, findings);
    }
    /// Node kinds counted as functions when profiling average function length.
    fn fn_node_kinds(&self) -> &'static [&'static str];
    /// `ExportSignature::kind` values the utility index treats as reusable functions.
    fn export_fn_kinds(&self) -> &'static [&'static str];
    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize>;
    /// 1-indexed lines of comments the language gives meaning beyond prose (such as GoDoc
    /// on exported declarations). Comment rules never edit them.
    fn protected_comment_lines(&self, _source: &str, _root: Node<'_>) -> BTreeSet<usize> {
        BTreeSet::new()
    }
}

struct Registration {
    extensions: &'static [&'static str],
    adapter: &'static dyn LanguageAdapter,
}

static REGISTRY: &[Registration] = &[
    Registration {
        extensions: &["ts", "mts", "cts"],
        adapter: &JsTsAdapter(Language::TypeScript),
    },
    Registration {
        extensions: &["tsx"],
        adapter: &JsTsAdapter(Language::Tsx),
    },
    Registration {
        extensions: &["js", "mjs", "cjs"],
        adapter: &JsTsAdapter(Language::JavaScript),
    },
    Registration {
        extensions: &["jsx"],
        adapter: &JsTsAdapter(Language::Jsx),
    },
    Registration {
        extensions: &["py", "pyi"],
        adapter: &PythonAdapter,
    },
    Registration {
        extensions: &["go"],
        adapter: &GoAdapter,
    },
    Registration {
        extensions: &["rs"],
        adapter: &RustAdapter,
    },
    Registration {
        extensions: &["java"],
        adapter: &JavaAdapter,
    },
    Registration {
        extensions: &["kt", "kts"],
        adapter: &KotlinAdapter,
    },
    Registration {
        extensions: &["c", "h"],
        adapter: &CAdapter,
    },
    Registration {
        extensions: &["cpp", "cc", "cxx", "hpp", "hh", "hxx"],
        adapter: &CppAdapter,
    },
    Registration {
        extensions: &["cs"],
        adapter: &CSharpAdapter,
    },
];

pub fn adapter_for(language: Language) -> &'static dyn LanguageAdapter {
    REGISTRY
        .iter()
        .map(|entry| entry.adapter)
        .find(|adapter| adapter.language() == language)
        .expect("every Language variant has a REGISTRY entry")
}

/// Expects a lowercase extension without the leading dot.
pub fn language_for_extension(ext: &str) -> Option<Language> {
    REGISTRY
        .iter()
        .find(|entry| entry.extensions.contains(&ext))
        .map(|entry| entry.adapter.language())
}

/// Every extension the engine parses (lowercase, without the dot), in registry order.
pub fn supported_extensions() -> impl Iterator<Item = &'static str> {
    REGISTRY
        .iter()
        .flat_map(|entry| entry.extensions.iter().copied())
}

const JS_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: &["comment"],
    line_prefixes: &["//"],
    block_delimiters: Some(("/*", "*/")),
    block_line_prefix: Some("*"),
    doc_prefixes: &["/**"],
    directive_prefixes: &[
        "@ts-",
        "eslint-",
        "prettier-",
        "biome-",
        "istanbul",
        "v8",
        "c8",
        "vite-ignore",
        "webpack",
    ],
    verbatim_markers: &[],
};

const PY_COMMENTS: CommentSyntax = CommentSyntax {
    node_kinds: &["comment"],
    line_prefixes: &["#"],
    block_delimiters: None,
    block_line_prefix: None,
    doc_prefixes: &[],
    directive_prefixes: &[
        "noqa", "type:", "pylint:", "pyright:", "pragma:", "fmt:", "isort:", "ruff:",
    ],
    verbatim_markers: &[],
};

struct JsTsAdapter(Language);

impl LanguageAdapter for JsTsAdapter {
    fn language(&self) -> Language {
        self.0
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        match self.0 {
            Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            _ => tree_sitter_javascript::LANGUAGE.into(),
        }
    }

    fn comment_syntax(&self) -> CommentSyntax {
        JS_COMMENTS
    }

    fn extract_public_exports(&self, source: &str, root: Node<'_>) -> Vec<ExportSignature> {
        extract_js_exports(source, root)
    }

    fn check_rules(
        &self,
        file: &str,
        source: &str,
        root: Node<'_>,
        existing_utils: &[UtilitySymbol],
        findings: &mut Vec<Finding>,
    ) {
        ts_rules::check_ts(file, source, root, self.0, existing_utils, findings);
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["function_declaration", "method_definition"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["function"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_declaration_line(source, "function", name)
    }
}

struct PythonAdapter;

impl LanguageAdapter for PythonAdapter {
    fn language(&self) -> Language {
        Language::Python
    }

    fn tree_sitter_language(&self) -> tree_sitter::Language {
        tree_sitter_python::LANGUAGE.into()
    }

    fn comment_syntax(&self) -> CommentSyntax {
        PY_COMMENTS
    }

    fn extract_public_exports(&self, source: &str, root: Node<'_>) -> Vec<ExportSignature> {
        extract_py_exports(source, root)
    }

    fn check_rules(
        &self,
        file: &str,
        source: &str,
        root: Node<'_>,
        existing_utils: &[UtilitySymbol],
        findings: &mut Vec<Finding>,
    ) {
        py_rules::check_py(
            file,
            source,
            root,
            Language::Python,
            existing_utils,
            findings,
        );
    }

    fn fn_node_kinds(&self) -> &'static [&'static str] {
        &["function_definition"]
    }

    fn export_fn_kinds(&self) -> &'static [&'static str] {
        &["def"]
    }

    fn find_symbol_line(&self, source: &str, name: &str) -> Option<usize> {
        find_declaration_line(source, "def", name)
    }
}

/// 1-indexed line of the first `{keyword} {name}` occurrence.
pub(crate) fn find_declaration_line(source: &str, keyword: &str, name: &str) -> Option<usize> {
    let pattern = format!("{keyword} {name}");
    source
        .lines()
        .position(|line| line.contains(&pattern))
        .map(|idx| idx + 1)
}

pub struct ParsedFile {
    pub tree: Tree,
    pub parse_errors: usize,
    /// Earliest error or missing node; `None` when `parse_errors` is zero.
    pub first_error: Option<Span>,
    /// C/C++ annotation macros blanked out for parsing only (see `macro_mask`). Non-zero
    /// only for a file that fails to parse as written and parses cleanly once they are
    /// masked; the tree's byte offsets and positions still match the original source.
    pub masked_macros: usize,
    /// Byte ranges of `source` that the masked macros cover, in source order. The tree has
    /// only whitespace there, so rules that must see every token (such as the line-number
    /// guard) read these slices of the original source.
    pub masked_ranges: Vec<(usize, usize)>,
}

pub fn parse_source(source: &str, language: Language) -> Result<ParsedFile> {
    let mut parser = Parser::new();
    parser
        .set_language(&adapter_for(language).tree_sitter_language())
        .map_err(|e| ChiselError::ParserInit {
            language: language.as_str().to_string(),
            message: e.to_string(),
        })?;

    let text = match language.family() {
        LanguageFamily::CCpp => mask_split_extern_c(source),
        _ => Cow::Borrowed(source),
    };
    let tree = parser
        .parse(text.as_ref(), None)
        .ok_or_else(|| ChiselError::ParserInit {
            language: language.as_str().to_string(),
            message: "tree-sitter returned no syntax tree".to_string(),
        })?;

    let (parse_errors, first_error) = find_parse_errors(tree.root_node());
    if parse_errors > 0
        && language.family() == LanguageFamily::CCpp
        && let Some((tree, masked_ranges)) = macro_mask::reparse(&mut parser, text.as_ref())
    {
        return Ok(ParsedFile {
            tree,
            parse_errors: 0,
            first_error: None,
            masked_macros: masked_ranges.len(),
            masked_ranges,
        });
    }
    Ok(ParsedFile {
        tree,
        parse_errors,
        first_error,
        masked_macros: 0,
        masked_ranges: Vec::new(),
    })
}

/// Parses `path`, resolving the `.h` ambiguity: a header registered as C is read as C++ when
/// C cannot parse it as well, or when it only parses by taking C++ keywords for identifiers.
/// Callers must use the returned language. A header that only parses as C with macros
/// masked is read as C++ when C++ parses it as written.
pub fn parse_file(path: &str, source: &str, language: Language) -> Result<(Language, ParsedFile)> {
    let parsed = parse_source(source, language)?;
    let is_ambiguous_header = language == Language::C
        && Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("h"));
    let parses_as_c =
        parsed.parse_errors == 0 && !names_cpp_keyword(parsed.tree.root_node(), source);
    if !is_ambiguous_header || (parses_as_c && parsed.masked_macros == 0) {
        return Ok((language, parsed));
    }
    let as_cpp = parse_source(source, Language::Cpp)?;
    let prefer_cpp = if parses_as_c {
        as_cpp.parse_errors == 0 && as_cpp.masked_macros == 0
    } else {
        as_cpp.parse_errors == 0 || as_cpp.parse_errors < parsed.parse_errors
    };
    if prefer_cpp {
        Ok((Language::Cpp, as_cpp))
    } else {
        Ok((language, parsed))
    }
}

/// `namespace app { ... }` is valid C syntax for a function `app` returning a `namespace`.
fn names_cpp_keyword(root: Node<'_>, source: &str) -> bool {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "identifier" | "type_identifier")
            && matches!(
                node_text(node, source),
                "namespace" | "class" | "template" | "typename" | "using" | "operator" | "friend"
            )
        {
            return true;
        }
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

/// Headers shared with C++ open `extern "C" {` in one `#ifdef __cplusplus` group and close it
/// in another, which no grammar can nest. The two halves are blanked to spaces for parsing
/// only, so every byte offset still matches `source`.
fn mask_split_extern_c(source: &str) -> Cow<'_, str> {
    if !source.contains("__cplusplus") {
        return Cow::Borrowed(source);
    }
    let mut masks: Vec<(usize, usize)> = Vec::new();
    let mut group: Option<Vec<(usize, usize)>> = None;
    let mut pos = 0usize;
    for line in source.split_inclusive('\n') {
        let text = line.trim();
        let start = pos + (line.len() - line.trim_start().len());
        pos += line.len();
        if let Some(directive) = text.strip_prefix('#').map(str::trim_start) {
            if directive.starts_with("endif") {
                // A group holding both halves, or neither, already nests.
                masks.extend(
                    group
                        .take()
                        .filter(|found| found.len() == 1)
                        .into_iter()
                        .flatten(),
                );
            } else {
                let names_cplusplus = matches!(
                    directive.split_whitespace().collect::<String>().as_str(),
                    "ifdef__cplusplus" | "ifdefined(__cplusplus)" | "ifdefined__cplusplus"
                );
                group = names_cplusplus.then(Vec::new);
            }
        } else if let Some(found) = group.as_mut() {
            let code = text
                .find("//")
                .into_iter()
                .chain(text.find("/*"))
                .min()
                .map_or(text, |cut| text[..cut].trim_end());
            let squashed: String = code.split_whitespace().collect();
            if matches!(squashed.as_str(), "extern\"C\"{" | "}") {
                found.push((start, start + code.len()));
            } else if !code.is_empty() {
                group = None;
            }
        }
    }
    let pairs = pair_extern_c_halves(source, &masks);
    if pairs.is_empty() {
        return Cow::Borrowed(source);
    }
    let mut masked = source.to_string();
    for (start, end) in pairs {
        masked.replace_range(start..end, &" ".repeat(end - start));
    }
    Cow::Owned(masked)
}

/// Pairs each `}` half with the innermost `extern "C" {` half still open before it, so nested
/// splits pair inside out. A `}` with no open before it, or an open that nothing closes,
/// stays as written: masking only one half would unbalance braces the grammar currently sees.
fn pair_extern_c_halves(source: &str, halves: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    let mut open: Vec<(usize, usize)> = Vec::new();
    for &half in halves {
        if !source[half.0..].starts_with('}') {
            open.push(half);
        } else if let Some(opened) = open.pop() {
            pairs.extend([opened, half]);
        }
    }
    pairs
}

/// Number of error and missing nodes, and the span of the one that starts first. Walks
/// with an explicit stack, so deeply nested trees cannot overflow.
fn find_parse_errors(root: Node<'_>) -> (usize, Option<Span>) {
    if !root.has_error() {
        return (0, None);
    }
    let mut errors = 0;
    let mut first: Option<Node<'_>> = None;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            errors += 1;
            if first.is_none_or(|best| {
                (node.start_byte(), node.end_byte()) < (best.start_byte(), best.end_byte())
            }) {
                first = Some(node);
            }
            continue;
        }
        if node.has_error() {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        }
    }
    (errors, first.map(Span::from_node))
}

/// Extracts normalized public export signatures so verification can guarantee
/// cleanup never alters a file's external contract without falsely flagging
/// body-only cleanups inside `export default { ... }`.
pub fn extract_public_exports(
    source: &str,
    tree: &Tree,
    language: Language,
) -> Vec<ExportSignature> {
    let mut exports = adapter_for(language).extract_public_exports(source, tree.root_node());
    exports.sort();
    exports
}

fn extract_js_exports(source: &str, root: Node<'_>) -> Vec<ExportSignature> {
    let mut exports = Vec::new();
    let mut cursor = root.walk();

    for child in root.children(&mut cursor) {
        if child.kind() != "export_statement" {
            continue;
        }
        let is_default = has_default_token(child, source);

        if let Some(decl) = child.child_by_field_name("declaration") {
            let prefix = if is_default { "default " } else { "" };
            match decl.kind() {
                "function_declaration" | "generator_function_declaration" => {
                    let name = field_text(decl, "name", source).unwrap_or_default();
                    let params = field_text(decl, "parameters", source).unwrap_or_default();
                    let ret = field_text(decl, "return_type", source).unwrap_or_default();
                    exports.push(ExportSignature {
                        kind: format!("{prefix}function"),
                        name: name.clone(),
                        signature: normalize_sig(&format!("{prefix}function {name}{params}{ret}")),
                    });
                }
                "class_declaration" | "abstract_class_declaration" => {
                    let name = field_text(decl, "name", source).unwrap_or_default();
                    exports.push(ExportSignature {
                        kind: format!("{prefix}class"),
                        name: name.clone(),
                        signature: normalize_sig(&format!("{prefix}class {name}")),
                    });
                }
                "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
                    let name = field_text(decl, "name", source).unwrap_or_default();
                    exports.push(ExportSignature {
                        kind: decl.kind().to_string(),
                        name: name.clone(),
                        signature: normalize_sig(&format!("{} {name}", decl.kind())),
                    });
                }
                "lexical_declaration" | "variable_declaration" => {
                    let mut vc = decl.walk();
                    for item in decl.children(&mut vc) {
                        if item.kind() == "variable_declarator"
                            && let Some(name) = field_text(item, "name", source)
                        {
                            let ty = field_text(item, "type", source).unwrap_or_default();
                            exports.push(ExportSignature {
                                kind: "value".to_string(),
                                name: name.clone(),
                                signature: normalize_sig(&format!("export {name}{ty}")),
                            });
                        }
                    }
                }
                _ => {
                    exports.push(ExportSignature {
                        kind: format!("{prefix}{}", decl.kind()),
                        name: decl.kind().to_string(),
                        signature: format!("export {prefix}{}", decl.kind()),
                    });
                }
            }
        } else if is_default {
            // `export default <expr>` — record the exported shape/keys rather than
            // hashing method bodies so cleaning inside a default-exported object stays valid.
            let sig = extract_default_export_shape(child, source);
            exports.push(ExportSignature {
                kind: "default".to_string(),
                name: "default".to_string(),
                signature: sig,
            });
        } else {
            let text = strip_comments_in_sig(node_text(child, source));
            exports.push(ExportSignature {
                kind: "export".to_string(),
                name: normalize_sig(&text),
                signature: normalize_sig(&text),
            });
        }
    }

    exports
}

fn has_default_token(export_stmt: Node<'_>, source: &str) -> bool {
    let mut c = export_stmt.walk();
    for ch in export_stmt.children(&mut c) {
        if !ch.is_named() && node_text(ch, source) == "default" {
            return true;
        }
    }
    false
}

fn extract_default_export_shape(export_stmt: Node<'_>, source: &str) -> String {
    if let Some(val) = export_stmt.child_by_field_name("value") {
        return describe_js_export_value(val, source);
    }
    let mut c = export_stmt.walk();
    for ch in export_stmt.named_children(&mut c) {
        if ch.kind() != "comment" {
            return describe_js_export_value(ch, source);
        }
    }
    "export default".to_string()
}

fn describe_js_export_value(val: Node<'_>, source: &str) -> String {
    match val.kind() {
        "identifier" => format!("export default {}", node_text(val, source).trim()),
        "object" => {
            let mut keys = Vec::new();
            let mut c = val.walk();
            for ch in val.named_children(&mut c) {
                match ch.kind() {
                    "pair" | "method_definition" => {
                        if let Some(k) = ch
                            .child_by_field_name("key")
                            .or_else(|| ch.child_by_field_name("name"))
                        {
                            keys.push(node_text(k, source).trim().to_string());
                        }
                    }
                    "shorthand_property_identifier" => {
                        keys.push(node_text(ch, source).trim().to_string());
                    }
                    _ => {}
                }
            }
            keys.sort();
            format!("export default object{{{}}}", keys.join(","))
        }
        "function_expression" | "arrow_function" => {
            let params = field_text(val, "parameters", source)
                .or_else(|| field_text(val, "parameter", source))
                .unwrap_or_default();
            let ret = field_text(val, "return_type", source).unwrap_or_default();
            normalize_sig(&format!("export default fn{params}{ret}"))
        }
        "class" => {
            let name = field_text(val, "name", source).unwrap_or_default();
            normalize_sig(&format!("export default class {name}"))
        }
        other => format!("export default {other}"),
    }
}

fn extract_py_exports(source: &str, root: Node<'_>) -> Vec<ExportSignature> {
    let mut exports = Vec::new();
    let mut cursor = root.walk();

    for child in root.children(&mut cursor) {
        let target = if child.kind() == "decorated_definition" {
            child.child_by_field_name("definition").unwrap_or(child)
        } else {
            child
        };

        match target.kind() {
            "function_definition" => {
                if let Some(name) = field_text(target, "name", source)
                    && !name.starts_with('_')
                {
                    let params = field_text(target, "parameters", source).unwrap_or_default();
                    let ret = field_text(target, "return_type", source)
                        .map(|r| format!(" -> {r}"))
                        .unwrap_or_default();
                    exports.push(ExportSignature {
                        kind: "def".to_string(),
                        name: name.clone(),
                        signature: normalize_sig(&format!("def {name}{params}{ret}")),
                    });
                }
            }
            "class_definition" => {
                if let Some(name) = field_text(target, "name", source)
                    && !name.starts_with('_')
                {
                    let bases = field_text(target, "superclasses", source).unwrap_or_default();
                    exports.push(ExportSignature {
                        kind: "class".to_string(),
                        name: name.clone(),
                        signature: normalize_sig(&format!("class {name}{bases}")),
                    });
                }
            }
            "expression_statement" => {
                if let Some(assign) = target.named_child(0)
                    && assign.kind() == "assignment"
                    && let Some(left) = assign.child_by_field_name("left")
                    && node_text(left, source).trim() == "__all__"
                {
                    let rhs = assign
                        .child_by_field_name("right")
                        .map(|r| node_text(r, source))
                        .unwrap_or_default();
                    exports.push(ExportSignature {
                        kind: "__all__".to_string(),
                        name: "__all__".to_string(),
                        signature: normalize_sig(rhs),
                    });
                }
            }
            _ => {}
        }
    }

    exports
}

pub fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

pub fn field_text(node: Node<'_>, field: &str, source: &str) -> Option<String> {
    node.child_by_field_name(field)
        .map(|n| node_text(n, source).to_string())
}

fn strip_comments_in_sig(text: &str) -> String {
    text.lines()
        .map(|line| {
            if let Some(idx) = line.find("//") {
                &line[..idx]
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn normalize_sig(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whitespace-normalized source of `node` with every comment blanked out, so a comment
/// cleanup inside a declaration never reads as a signature change.
pub(crate) fn signature_text(node: Node<'_>, source: &str, comment_kinds: &[&str]) -> String {
    signature_text_until(node, node.end_byte(), source, comment_kinds)
}

/// `signature_text` truncated at byte `end`, typically where a body starts, so edits inside
/// the body never read as a signature change.
pub(crate) fn signature_text_until(
    node: Node<'_>,
    end: usize,
    source: &str,
    comment_kinds: &[&str],
) -> String {
    let mut text = String::new();
    let mut pos = node.start_byte();
    let mut stack = vec![node];
    let mut cursor = node.walk();
    while let Some(n) = stack.pop() {
        if n.start_byte() >= end {
            continue;
        }
        if comment_kinds.contains(&n.kind()) {
            text.push_str(source.get(pos..n.start_byte()).unwrap_or(""));
            text.push(' ');
            pos = n.end_byte();
            continue;
        }
        let first = stack.len();
        stack.extend(n.children(&mut cursor));
        stack[first..].reverse();
    }
    text.push_str(source.get(pos..end.max(pos)).unwrap_or(""));
    normalize_sig(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn all_languages() -> Vec<Language> {
        let all = [
            Language::TypeScript,
            Language::Tsx,
            Language::JavaScript,
            Language::Jsx,
            Language::Python,
            Language::Go,
            Language::Rust,
            Language::Java,
            Language::Kotlin,
            Language::C,
            Language::Cpp,
            Language::CSharp,
        ];
        for language in all {
            // Fails to compile when a variant is added, so `all` cannot silently fall behind.
            match language {
                Language::TypeScript
                | Language::Tsx
                | Language::JavaScript
                | Language::Jsx
                | Language::Python
                | Language::Go
                | Language::Rust
                | Language::Java
                | Language::Kotlin
                | Language::C
                | Language::Cpp
                | Language::CSharp => {}
            }
        }
        all.to_vec()
    }

    #[test]
    fn every_language_has_exactly_one_registry_entry() {
        for language in all_languages() {
            let entries = REGISTRY
                .iter()
                .filter(|entry| entry.adapter.language() == language)
                .count();
            assert_eq!(entries, 1, "{language:?}");
            assert!(parse_source("", language).is_ok(), "{language:?}");
        }
    }

    #[test]
    fn first_error_points_at_the_earliest_parse_error() {
        let valid = parse_source("const a = 1;\n", Language::TypeScript).unwrap();
        assert_eq!(valid.parse_errors, 0);
        assert_eq!(valid.first_error, None);

        let src = "const a = 1;\n  )\nconst b = 2;\n)\n";
        let broken = parse_source(src, Language::TypeScript).unwrap();
        assert!(broken.parse_errors >= 2, "{}", broken.parse_errors);
        let span = broken.first_error.expect("broken source has a location");
        assert_eq!((span.start_line, span.start_col), (2, 3));
    }

    #[test]
    fn extensions_round_trip_through_the_registry() {
        for entry in REGISTRY {
            for ext in entry.extensions {
                let path = format!("dir/file.{}", ext.to_ascii_uppercase());
                assert_eq!(
                    Language::from_path(Path::new(&path)),
                    Some(entry.adapter.language())
                );
            }
        }
        assert_eq!(Language::from_path(Path::new("notes.txt")), None);
        assert_eq!(Language::from_path(Path::new("Makefile")), None);
    }

    const OPEN: &str = "#ifdef __cplusplus\nextern \"C\" {\n#endif\n";
    const CLOSE: &str = "#ifdef __cplusplus\n}\n#endif\n";

    fn masked_lines(source: &str) -> Vec<String> {
        let masked = mask_split_extern_c(source);
        assert_eq!(masked.len(), source.len(), "offsets must not move");
        masked.lines().map(|line| line.trim().to_string()).collect()
    }

    #[test]
    fn split_extern_c_masks_a_paired_open_and_close() {
        let source = format!("{OPEN}int f(void);\n{CLOSE}");
        let lines = masked_lines(&source);
        assert_eq!(lines[1], "");
        assert_eq!(lines[3], "int f(void);");
        assert_eq!(lines[5], "");
        let parsed = parse_source(&source, Language::C).unwrap();
        assert_eq!(parsed.parse_errors, 0);
    }

    #[test]
    fn split_extern_c_masks_every_sequential_pair() {
        let source = format!("{OPEN}int f(void);\n{CLOSE}{OPEN}int g(void);\n{CLOSE}");
        let masked = mask_split_extern_c(&source);
        assert!(!masked.contains("extern"), "{masked}");
        assert!(!masked.contains('}'), "{masked}");
    }

    #[test]
    fn split_extern_c_pairs_nested_halves_inside_out() {
        let source = format!("{OPEN}{OPEN}int f(void);\n{CLOSE}{CLOSE}");
        let masked = mask_split_extern_c(&source);
        assert!(!masked.contains("extern"), "{masked}");
        assert!(!masked.contains('}'), "{masked}");
        let source = format!("{OPEN}{OPEN}int f(void);\n{CLOSE}");
        let lines = masked_lines(&source);
        assert_eq!(lines[1], "extern \"C\" {", "outer orphan open stays");
        assert_eq!(lines[4], "", "inner open pairs with the close");
    }

    #[test]
    fn masked_ranges_cover_the_masked_macro_text() {
        let src = "void f() LOCKS_EXCLUDED(mu_) {}\n";
        let parsed = parse_source(src, Language::Cpp).unwrap();
        assert_eq!(parsed.masked_macros, parsed.masked_ranges.len());
        let texts: Vec<&str> = parsed
            .masked_ranges
            .iter()
            .map(|&(s, e)| &src[s..e])
            .collect();
        assert_eq!(texts, ["LOCKS_EXCLUDED(mu_)"]);
        let clean = parse_source("int x;\n", Language::C).unwrap();
        assert!(clean.masked_ranges.is_empty());
    }

    #[test]
    fn split_extern_c_leaves_a_close_before_an_open() {
        let source = format!("{CLOSE}int f(void);\n{OPEN}");
        assert!(matches!(mask_split_extern_c(&source), Cow::Borrowed(_)));
    }

    #[test]
    fn split_extern_c_leaves_unpaired_halves() {
        let open_only = format!("{OPEN}int f(void);\n");
        assert!(matches!(mask_split_extern_c(&open_only), Cow::Borrowed(_)));
        let close_only = format!("int f(void);\n{CLOSE}");
        assert!(matches!(mask_split_extern_c(&close_only), Cow::Borrowed(_)));
    }

    #[test]
    fn split_extern_c_masks_only_the_matched_pair_among_strays() {
        let source = format!("{CLOSE}{OPEN}int f(void);\n{CLOSE}{OPEN}");
        let lines = masked_lines(&source);
        assert_eq!(lines[1], "}", "leading stray close stays");
        assert_eq!(lines[4], "", "paired open is masked");
        assert_eq!(lines[8], "", "paired close is masked");
        assert_eq!(lines[11], "extern \"C\" {", "trailing orphan open stays");
    }
}
