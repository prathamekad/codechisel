use crate::error::{ChiselError, Result};
use crate::model::{ExportSignature, Language};
use tree_sitter::{Node, Parser, Tree};

pub struct ParsedFile {
    pub tree: Tree,
    pub parse_errors: usize,
}

pub fn parse_source(source: &str, language: Language) -> Result<ParsedFile> {
    let mut parser = Parser::new();
    parser
        .set_language(&language.tree_sitter_language())
        .map_err(|e| ChiselError::ParserInit {
            language: language.as_str().to_string(),
            message: e.to_string(),
        })?;

    let tree = parser
        .parse(source, None)
        .ok_or_else(|| ChiselError::ParserInit {
            language: language.as_str().to_string(),
            message: "tree-sitter returned no syntax tree".to_string(),
        })?;

    let parse_errors = count_parse_errors(tree.root_node());
    Ok(ParsedFile { tree, parse_errors })
}

fn count_parse_errors(root: Node<'_>) -> usize {
    if !root.has_error() {
        return 0;
    }
    let mut errors = 0;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            errors += 1;
            continue;
        }
        if node.has_error() {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        }
    }
    errors
}

/// Extracts normalized public export signatures so verification can guarantee
/// cleanup never alters a file's external contract without falsely flagging
/// body-only cleanups inside `export default { ... }`.
pub fn extract_public_exports(
    source: &str,
    tree: &Tree,
    language: Language,
) -> Vec<ExportSignature> {
    let mut exports = if language.is_js_like() {
        extract_js_exports(source, tree.root_node())
    } else {
        extract_py_exports(source, tree.root_node())
    };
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

fn normalize_sig(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}
