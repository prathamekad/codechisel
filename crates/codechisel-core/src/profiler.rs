use crate::diff::walk_directory;
use crate::error::{ChiselError, Result};
use crate::lang::{extract_public_exports, parse_source};
use crate::model::{RepoConventions, UtilitySymbol};
use crate::rules::normalize_symbol_name;
use std::fs;
use std::path::Path;
use tree_sitter::Node;

const MAX_PROFILE_FILES: usize = 400;

/// Profiles repository coding conventions and indexes existing exported utility
/// functions so AI agents can match the repo's real human style and avoid reinventing helpers.
pub fn profile_repository(root: &Path) -> Result<RepoConventions> {
    let canonical_root =
        fs::canonicalize(root).map_err(|_| ChiselError::PathNotFound(root.to_path_buf()))?;
    let files = walk_directory(&canonical_root, &canonical_root)?;
    let mut files_sampled = 0usize;
    let mut total_comment_lines = 0usize;
    let mut total_code_lines = 0usize;
    let mut total_fn_lines = 0usize;
    let mut total_fns = 0usize;

    let mut js_stmts_with_semi = 0usize;
    let mut js_stmts_total = 0usize;
    let mut single_quotes = 0usize;
    let mut double_quotes = 0usize;

    let mut existing_utils = Vec::new();

    for target in files.into_iter().take(MAX_PROFILE_FILES) {
        let Ok(source) = fs::read_to_string(&target.abs_path) else {
            continue;
        };
        let Ok(parsed) = parse_source(&source, target.language) else {
            continue;
        };
        if parsed.parse_errors > 0 {
            continue;
        }
        files_sampled += 1;

        for line in source.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if (target.language.is_js_like()
                && (t.starts_with("//") || t.starts_with("/*") || t.starts_with('*')))
                || (!target.language.is_js_like() && t.starts_with('#'))
            {
                total_comment_lines += 1;
            } else {
                total_code_lines += 1;
            }
        }

        collect_fn_stats(parsed.tree.root_node(), &mut total_fns, &mut total_fn_lines);

        if target.language.is_js_like() {
            collect_js_style(
                &source,
                &mut js_stmts_with_semi,
                &mut js_stmts_total,
                &mut single_quotes,
                &mut double_quotes,
            );
        }

        if is_utility_module_path(&target.rel_path) {
            for exp in extract_public_exports(&source, &parsed.tree, target.language) {
                if matches!(exp.kind.as_str(), "function" | "def") && !exp.name.is_empty() {
                    let line = find_symbol_line(&source, &exp.name).unwrap_or(1);
                    existing_utils.push(UtilitySymbol {
                        normalized_name: normalize_symbol_name(&exp.name),
                        name: exp.name,
                        file: target.rel_path.clone(),
                        line,
                        language: target.language,
                    });
                }
            }
        }
    }

    let avg_comment_ratio = if total_code_lines > 0 {
        round2(total_comment_lines as f64 / total_code_lines as f64)
    } else {
        0.0
    };
    let avg_function_lines = if total_fns > 0 {
        round2(total_fn_lines as f64 / total_fns as f64)
    } else {
        0.0
    };
    let js_semicolon_rate = if js_stmts_total > 0 {
        Some(round2(js_stmts_with_semi as f64 / js_stmts_total as f64))
    } else {
        None
    };
    let js_quote_style = if single_quotes + double_quotes > 0 {
        Some(if single_quotes >= double_quotes {
            "single".to_string()
        } else {
            "double".to_string()
        })
    } else {
        None
    };

    existing_utils.sort_by(|a, b| a.file.cmp(&b.file).then(a.name.cmp(&b.name)));

    Ok(RepoConventions {
        root: root.to_string_lossy().to_string(),
        files_sampled,
        avg_comment_ratio,
        avg_function_lines,
        js_semicolon_rate,
        js_quote_style,
        existing_utils,
    })
}

pub fn index_repo_utilities(root: &Path) -> Vec<UtilitySymbol> {
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let Ok(files) = walk_directory(&canonical_root, &canonical_root) else {
        return Vec::new();
    };
    let mut utils = Vec::new();

    for target in files.into_iter().take(MAX_PROFILE_FILES) {
        if !is_utility_module_path(&target.rel_path) {
            continue;
        }
        let Ok(source) = fs::read_to_string(&target.abs_path) else {
            continue;
        };
        let Ok(parsed) = parse_source(&source, target.language) else {
            continue;
        };
        if parsed.parse_errors > 0 {
            continue;
        }
        for exp in extract_public_exports(&source, &parsed.tree, target.language) {
            if matches!(exp.kind.as_str(), "function" | "def") && !exp.name.is_empty() {
                let line = find_symbol_line(&source, &exp.name).unwrap_or(1);
                utils.push(UtilitySymbol {
                    normalized_name: normalize_symbol_name(&exp.name),
                    name: exp.name,
                    file: target.rel_path.clone(),
                    line,
                    language: target.language,
                });
            }
        }
    }
    utils
}

fn is_utility_module_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.split('/').any(|seg| {
        seg.contains("util")
            || seg.contains("helper")
            || seg == "common"
            || seg == "shared"
            || seg == "lib"
    })
}

fn collect_fn_stats(root: Node<'_>, total_fns: &mut usize, total_lines: &mut usize) {
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if matches!(
            n.kind(),
            "function_declaration" | "method_definition" | "function_definition"
        ) {
            *total_fns += 1;
            let lines = n.end_position().row.saturating_sub(n.start_position().row) + 1;
            *total_lines += lines;
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
}

fn collect_js_style(
    source: &str,
    with_semi: &mut usize,
    total: &mut usize,
    single_q: &mut usize,
    double_q: &mut usize,
) {
    for line in source.lines() {
        let t = line.trim();
        if t.starts_with("import ") || t.starts_with("const ") || t.starts_with("return ") {
            *total += 1;
            if t.ends_with(';') {
                *with_semi += 1;
            }
        }
        *single_q += t.matches('\'').count();
        *double_q += t.matches('"').count();
    }
}

fn find_symbol_line(source: &str, name: &str) -> Option<usize> {
    let pat_fn = format!("function {name}");
    let pat_def = format!("def {name}");
    source.lines().enumerate().find_map(|(idx, line)| {
        if line.contains(&pat_fn) || line.contains(&pat_def) {
            Some(idx + 1)
        } else {
            None
        }
    })
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}
