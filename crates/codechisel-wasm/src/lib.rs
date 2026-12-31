//! Browser bindings for the pure in-memory CodeChisel engine.
//!
//! Every export takes a file name or extension (`"app.ts"`, `".py"`, `"tsx"`) so any
//! language `codechisel-core` maps from a path works without changes here, and returns
//! a JSON string. Nothing here touches the filesystem, git, or child processes.

#[cfg(target_arch = "wasm32")]
mod libc_shim;

use codechisel_core::lang::parse_file;
use codechisel_core::model::{Finding, Language, Tier};
use codechisel_core::rules::{analyze_tree, collect_suppression_warnings};
use codechisel_core::{TOOL_VERSION, clean_source_snippet};
use serde_json::{Map, Value, json};
use std::path::Path;
use wasm_bindgen::prelude::*;

/// Read-only scan: findings plus tier counts.
#[wasm_bindgen]
pub fn scan_snippet(language: &str, source: &str) -> Result<String, JsError> {
    scan_json(language, source).map_err(|err| JsError::new(&err))
}

/// Tier 1 safe clean: findings, cleaned source, unified diff, and lines/bytes saved.
#[wasm_bindgen]
pub fn clean_snippet(language: &str, source: &str) -> Result<String, JsError> {
    clean_json(language, source).map_err(|err| JsError::new(&err))
}

#[wasm_bindgen]
pub fn engine_version() -> String {
    TOOL_VERSION.to_string()
}

pub fn scan_json(language: &str, source: &str) -> Result<String, String> {
    let (file, language) = resolve_language(language)?;
    let (language, parsed) = parse_file(&file, source, language).map_err(|err| err.to_string())?;
    let (findings, suppression_warnings) = if parsed.parse_errors > 0 {
        (Vec::new(), Vec::new())
    } else {
        (
            analyze_tree(&file, source, &parsed.tree, language, &[]),
            collect_suppression_warnings(source, parsed.tree.root_node(), language),
        )
    };
    let mut report = summary(language, &findings);
    report.insert("path".into(), json!(file));
    report.insert("parse_errors".into(), json!(parsed.parse_errors));
    if parsed.parse_errors > 0
        && let Some(err_span) = parsed.first_error
    {
        report.insert("parse_error_span".into(), json!(err_span));
    }
    report.insert("findings".into(), json!(findings));
    if !suppression_warnings.is_empty() {
        report.insert("suppression_warnings".into(), json!(suppression_warnings));
    }
    Ok(Value::Object(report).to_string())
}

pub fn clean_json(language: &str, source: &str) -> Result<String, String> {
    let (file, language) = resolve_language(language)?;
    let result = clean_source_snippet(&file, source, language).map_err(|err| err.to_string())?;
    let mut report = match json!(result) {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    report.extend(summary(result.language, &result.findings));
    Ok(Value::Object(report).to_string())
}

/// Accepts a file name (`handler.ts`), a dotted extension (`.ts`), or a bare one (`ts`).
pub fn resolve_language(name: &str) -> Result<(String, Language), String> {
    let name = name.trim();
    let file = match name.strip_prefix('.') {
        Some(ext) => format!("snippet.{ext}"),
        None if name.contains('.') => name.to_string(),
        None => format!("snippet.{name}"),
    };
    Language::from_path(Path::new(&file))
        .map(|language| (file, language))
        .ok_or_else(|| format!("unsupported language or file extension: {name:?}"))
}

fn summary(language: Language, findings: &[Finding]) -> Map<String, Value> {
    let safe = findings.iter().filter(|f| f.tier == Tier::Safe).count();
    Map::from_iter([
        ("language".into(), json!(language.as_str())),
        ("total_findings".into(), json!(findings.len())),
        ("safe_fixable".into(), json!(safe)),
        ("diagnostics".into(), json!(findings.len() - safe)),
    ])
}
