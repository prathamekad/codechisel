#[cfg(feature = "native")]
pub mod config;
#[cfg(feature = "native")]
pub mod diff;
pub mod error;
#[cfg(feature = "native")]
pub mod history;
pub mod lang;
pub mod model;
#[cfg(feature = "native")]
pub mod profiler;
pub mod rewrite;
pub mod rules;
#[cfg(feature = "native")]
pub mod verify;

#[cfg(feature = "native")]
use crate::config::{ChiselConfig, load_config};
#[cfg(feature = "native")]
use crate::diff::discover_targets_with_ignore;
#[cfg(feature = "native")]
use crate::error::ChiselError;
use crate::error::Result;
use crate::lang::{extract_public_exports, parse_file, parse_source};
use crate::model::{CleanFileResult, Finding, Language, Span, Tier};
#[cfg(feature = "native")]
use crate::model::{
    CleanReport, FileReport, FileStatus, RepoConventions, ScanReport, ScanScope, TargetFile,
    UtilitySymbol, VerifyResult,
};
#[cfg(feature = "native")]
use crate::profiler::{
    index_header_macros_with, index_repo_utilities_with, profile_repository_with,
};
use crate::rewrite::apply_non_overlapping_edits;
#[cfg(feature = "native")]
use crate::rewrite::remap_changed_lines;
use crate::rewrite::unified_diff;
use crate::rules::analyze_parsed;
#[cfg(feature = "native")]
use crate::rules::{AnalysisOptions, HeaderMacros, analyze_tree_in_repo};
#[cfg(feature = "native")]
use crate::verify::{CommandOutcome, build_verify_result, diff_exports, run_verify_command};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(feature = "native")]
use std::fs;
#[cfg(feature = "native")]
use std::path::{Path, PathBuf};
#[cfg(feature = "native")]
use std::time::Duration;

pub const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Default `[thresholds] max_clean_passes`.
pub(crate) const MAX_CLEAN_PASSES: usize = 5;

/// Read-only scan of the repository or selected diff/paths. Never mutates files.
/// Applies `<root>/.codechisel.toml` when present and fails closed when it is invalid.
#[cfg(feature = "native")]
pub fn scan_repo(root: &Path, scope: &ScanScope) -> Result<ScanReport> {
    scan_repo_with_config(root, scope, &load_config(root, None)?)
}

/// Runs `f` over `items` across scoped worker threads with lock-free work-stealing when the
/// batch is large enough to amortize thread creation, returning results in exact input order
/// (and returning the lowest-index error deterministically on failure).
#[cfg(feature = "native")]
pub(crate) fn par_map_ordered<T, R, F>(items: &[T], f: F) -> Result<Vec<R>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> Result<R> + Sync,
{
    const PARALLEL_THRESHOLD: usize = 8;
    let workers = if items.len() < PARALLEL_THRESHOLD {
        1
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(items.len())
            .clamp(1, 16)
    };
    if workers <= 1 {
        return items.iter().map(f).collect();
    }

    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    // Cancel all indices strictly after the earliest failing index while still completing
    // earlier indices so the returned error is always the lowest-index error.
    let first_err_idx = std::sync::atomic::AtomicUsize::new(usize::MAX);
    let run_worker = || -> Vec<(usize, Result<R>)> {
        let mut local = Vec::new();
        loop {
            let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if idx >= items.len() || idx >= first_err_idx.load(std::sync::atomic::Ordering::Relaxed)
            {
                break;
            }
            let outcome = f(&items[idx]);
            if outcome.is_err() {
                first_err_idx.fetch_min(idx, std::sync::atomic::Ordering::Relaxed);
            }
            local.push((idx, outcome));
        }
        local
    };

    let mut panic_payload: Option<Box<dyn std::any::Any + Send>> = None;
    let mut indexed: Vec<(usize, Result<R>)> = Vec::with_capacity(items.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            match std::thread::Builder::new().spawn_scoped(scope, run_worker) {
                Ok(handle) => handles.push(handle),
                Err(_) => break,
            }
        }
        if handles.is_empty() {
            indexed.extend(run_worker());
            return;
        }
        for handle in handles {
            match handle.join() {
                Ok(batch) => indexed.extend(batch),
                Err(payload) if panic_payload.is_none() => panic_payload = Some(payload),
                Err(_) => {}
            }
        }
    });
    if let Some(payload) = panic_payload {
        std::panic::resume_unwind(payload);
    }

    indexed.sort_unstable_by_key(|(idx, _)| *idx);
    let mut out = Vec::with_capacity(indexed.len());
    for (_, item) in indexed {
        out.push(item?);
    }
    Ok(out)
}

#[cfg(feature = "native")]
fn scan_one_target(
    target: &TargetFile,
    existing_utils: &[UtilitySymbol],
    header_macros: &HeaderMacros,
    options: &AnalysisOptions,
    config: &ChiselConfig,
) -> Result<FileReport> {
    let Ok(source) = fs::read_to_string(&target.abs_path) else {
        return Ok(FileReport {
            path: target.rel_path.clone(),
            language: target.language,
            status: FileStatus::SkippedReadError,
            parse_errors: 0,
            parse_error_span: None,
            findings: Vec::new(),
            suppression_warnings: Vec::new(),
        });
    };

    let (language, parsed) = parse_file(&target.rel_path, &source, target.language)?;
    if parsed.parse_errors > 0 {
        return Ok(FileReport {
            path: target.rel_path.clone(),
            language,
            status: FileStatus::SkippedParseError,
            parse_errors: parsed.parse_errors,
            parse_error_span: parsed.first_error,
            findings: Vec::new(),
            suppression_warnings: Vec::new(),
        });
    }

    let mut findings = analyze_tree_in_repo(
        &target.rel_path,
        &source,
        &parsed,
        language,
        existing_utils,
        header_macros,
        options,
    );
    let mut suppression_warnings =
        rules::collect_suppression_warnings(&source, parsed.tree.root_node(), language);
    config.apply_rule_modes(&mut findings);
    if let Some(ref changed_lines) = target.changed_lines {
        findings.retain(|f| f.span.overlaps_lines(changed_lines));
        suppression_warnings.retain(|w| w.span.overlaps_lines(changed_lines));
    }

    Ok(FileReport {
        path: target.rel_path.clone(),
        language,
        status: FileStatus::Scanned,
        parse_errors: 0,
        parse_error_span: None,
        findings,
        suppression_warnings,
    })
}

#[cfg(feature = "native")]
pub fn scan_repo_with_config(
    root: &Path,
    scope: &ScanScope,
    config: &ChiselConfig,
) -> Result<ScanReport> {
    let ignore = config.ignore_matcher()?;
    let options = config.analysis_options();
    let (scope_label, targets) = discover_targets_with_ignore(root, scope, &ignore)?;
    let mut report = ScanReport {
        tool_version: TOOL_VERSION.to_string(),
        root: root.to_string_lossy().to_string(),
        scope: scope_label,
        files_scanned: 0,
        files_skipped: 0,
        total_findings: 0,
        safe_fixable: 0,
        diagnostics: 0,
        files: Vec::with_capacity(targets.len()),
    };
    if targets.is_empty() {
        return Ok(report);
    }
    let existing_utils = index_repo_utilities_with(root, &ignore, &config.profile.utility_dirs);
    let header_macros = header_macros_for(root, &ignore, &targets);
    let file_reports = par_map_ordered(&targets, |target| {
        scan_one_target(target, &existing_utils, &header_macros, &options, config)
    })?;

    for file in file_reports {
        record_file_report(&mut report, file);
    }

    Ok(report)
}

/// Header `#define`s matter only to C and C++ files, so other scopes never read headers.
#[cfg(feature = "native")]
fn header_macros_for(
    root: &Path,
    ignore: &crate::config::IgnoreMatcher,
    targets: &[TargetFile],
) -> HeaderMacros {
    if targets
        .iter()
        .any(|t| t.language.family() == crate::model::LanguageFamily::CCpp)
    {
        index_header_macros_with(root, ignore)
    } else {
        HeaderMacros::default()
    }
}

#[cfg(feature = "native")]
fn record_file_report(report: &mut ScanReport, file: FileReport) {
    if file.status != FileStatus::Scanned {
        report.files_skipped += 1;
        report.files.push(file);
        return;
    }
    report.files_scanned += 1;
    for f in &file.findings {
        report.total_findings += 1;
        match f.tier {
            Tier::Safe => report.safe_fixable += 1,
            Tier::Diagnostic => report.diagnostics += 1,
        }
    }
    report.files.push(file);
}

/// Applies Tier 1 provably behavior-preserving AST cleanups with transactional
/// rollback on write failure, spawn failure, or failed `--verify` checks.
/// Applies `<root>/.codechisel.toml` (including `[verify] timeout_secs`) when present.
#[cfg(feature = "native")]
pub fn clean_repo(
    root: &Path,
    scope: &ScanScope,
    apply: bool,
    verify_cmd: Option<&str>,
) -> Result<CleanReport> {
    let config = load_config(root, None)?;
    let timeout = config.verify_timeout();
    clean_repo_with_config(root, scope, apply, verify_cmd, timeout, &config)
}

/// Like [`clean_repo`], with an explicit timeout that overrides `[verify] timeout_secs`.
#[cfg(feature = "native")]
pub fn clean_repo_with_timeout(
    root: &Path,
    scope: &ScanScope,
    apply: bool,
    verify_cmd: Option<&str>,
    verify_timeout: Duration,
) -> Result<CleanReport> {
    let config = load_config(root, None)?;
    clean_repo_with_config(root, scope, apply, verify_cmd, verify_timeout, &config)
}

#[cfg(feature = "native")]
enum CleanOutcome {
    Unchanged,
    Skipped(CleanFileResult),
    Modified {
        result: CleanFileResult,
        pending_write: (PathBuf, String, Vec<u8>, Vec<u8>),
    },
}

#[cfg(feature = "native")]
fn clean_one_target(
    target: &TargetFile,
    existing_utils: &[UtilitySymbol],
    header_macros: &HeaderMacros,
    options: &AnalysisOptions,
    config: &ChiselConfig,
) -> Result<CleanOutcome> {
    let Ok(original_bytes) = fs::read(&target.abs_path) else {
        return Ok(CleanOutcome::Skipped(CleanFileResult::skipped(
            target.rel_path.clone(),
            true,
            "unreadable file".to_string(),
        )));
    };
    let Ok(original) = String::from_utf8(original_bytes.clone()) else {
        return Ok(CleanOutcome::Skipped(CleanFileResult::skipped(
            target.rel_path.clone(),
            true,
            "non-UTF-8 file".to_string(),
        )));
    };

    let (language, baseline_parsed) = parse_file(&target.rel_path, &original, target.language)?;
    if baseline_parsed.parse_errors > 0 {
        return Ok(CleanOutcome::Skipped(CleanFileResult::skipped(
            target.rel_path.clone(),
            true,
            format!(
                "fail-closed: {} syntax parse error(s) in source",
                baseline_parsed.parse_errors
            ),
        )));
    }
    let baseline_exports = extract_public_exports(&original, &baseline_parsed.tree, language);

    let mut current = original.clone();
    let mut current_changed_lines = target.changed_lines.clone();
    let mut rule_counts = BTreeMap::<String, usize>::new();

    for _pass in 0..config.thresholds.max_clean_passes {
        let parsed = parse_source(&current, language)?;
        if parsed.parse_errors > 0 {
            break;
        }
        let mut findings = analyze_tree_in_repo(
            &target.rel_path,
            &current,
            &parsed,
            language,
            existing_utils,
            header_macros,
            options,
        );
        config.apply_rule_modes(&mut findings);
        let safe_edits: Vec<_> = findings
            .into_iter()
            .filter(|f| f.tier == Tier::Safe)
            .filter(|f| {
                current_changed_lines
                    .as_ref()
                    .is_none_or(|lines| f.span.overlaps_lines(lines))
            })
            .filter_map(|f| f.edit)
            .collect();

        if safe_edits.is_empty() {
            break;
        }

        let (next, applied) = apply_non_overlapping_edits(&current, &safe_edits);
        if applied.is_empty() || next == current {
            break;
        }

        if let Some(ref lines) = current_changed_lines {
            current_changed_lines = Some(remap_changed_lines(&current, &next, lines));
        }
        current = next;
        for edit in applied {
            *rule_counts.entry(edit.rule_id.clone()).or_default() += 1;
        }
    }

    if current == original {
        return Ok(CleanOutcome::Unchanged);
    }
    if let Some(reason) = lone_carriage_return(&original) {
        return Ok(CleanOutcome::Skipped(CleanFileResult::skipped(
            target.rel_path.clone(),
            true,
            reason,
        )));
    }

    // Post-rewrite fail-closed safety gate: re-parse and verify public exports per file.
    // Skipped files never contaminate or roll back other cleanly verified files.
    let after_parsed = parse_source(&current, language)?;
    if after_parsed.parse_errors > 0 {
        return Ok(CleanOutcome::Skipped(CleanFileResult::skipped(
            target.rel_path.clone(),
            false,
            "aborted rewrite: resulting AST had parse errors (original kept untouched)".to_string(),
        )));
    }

    let after_exports = extract_public_exports(&current, &after_parsed.tree, language);
    let export_diffs = diff_exports(&target.rel_path, &baseline_exports, &after_exports);
    if !export_diffs.is_empty() {
        return Ok(CleanOutcome::Skipped(CleanFileResult::skipped(
            target.rel_path.clone(),
            false,
            format!(
                "aborted rewrite: public export signature changed ({})",
                export_diffs.join("; ")
            ),
        )));
    }

    let (diff, lines_removed, lines_added) = unified_diff(&target.rel_path, &original, &current);
    let result = CleanFileResult {
        path: target.rel_path.clone(),
        edits_applied: rule_counts.values().sum(),
        diff,
        exports_preserved: true,
        skipped_reason: None,
        rule_counts,
        lines_removed,
        lines_added,
        net_lines_saved: lines_removed as i64 - lines_added as i64,
        bytes_saved: original_bytes.len() as i64 - current.len() as i64,
    };
    Ok(CleanOutcome::Modified {
        result,
        pending_write: (
            target.abs_path.clone(),
            target.rel_path.clone(),
            original_bytes,
            current.into_bytes(),
        ),
    })
}

#[cfg(feature = "native")]
pub fn clean_repo_with_config(
    root: &Path,
    scope: &ScanScope,
    apply: bool,
    verify_cmd: Option<&str>,
    verify_timeout: Duration,
    config: &ChiselConfig,
) -> Result<CleanReport> {
    let ignore = config.ignore_matcher()?;
    let options = config.analysis_options();
    let (_scope_label, targets) = discover_targets_with_ignore(root, scope, &ignore)?;
    let existing_utils = index_repo_utilities_with(root, &ignore, &config.profile.utility_dirs);
    let header_macros = header_macros_for(root, &ignore, &targets);

    let outcomes = par_map_ordered(&targets, |target| {
        clean_one_target(target, &existing_utils, &header_macros, &options, config)
    })?;

    let mut file_results = Vec::new();
    let mut pending_writes: Vec<(PathBuf, String, Vec<u8>, Vec<u8>)> = Vec::new();
    for outcome in outcomes {
        match outcome {
            CleanOutcome::Unchanged => {}
            CleanOutcome::Skipped(result) => file_results.push(result),
            CleanOutcome::Modified {
                result,
                pending_write,
            } => {
                file_results.push(result);
                pending_writes.push(pending_write);
            }
        }
    }

    let mut rolled_back = false;
    let mut rollback_errors = Vec::new();
    let mut verify_result = None;
    let mut files_modified = pending_writes.len();

    if apply && !pending_writes.is_empty() {
        let mut written_snapshots: Vec<(PathBuf, String, Vec<u8>, Vec<u8>)> = Vec::new();
        for (abs_path, rel_path, orig_bytes, new_bytes) in &pending_writes {
            if let Err(source) = fs::write(abs_path, new_bytes) {
                // Transactional rollback of all previously written files before failing.
                let restore_errs = restore_snapshots(&written_snapshots);
                let extra = if restore_errs.is_empty() {
                    String::new()
                } else {
                    format!(" (rollback errors: {})", restore_errs.join("; "))
                };
                return Err(ChiselError::Io {
                    path: abs_path.clone(),
                    source: std::io::Error::new(source.kind(), format!("{source}{extra}")),
                });
            }
            written_snapshots.push((
                abs_path.clone(),
                rel_path.clone(),
                orig_bytes.clone(),
                new_bytes.clone(),
            ));
        }

        let cmd_outcome = match verify_cmd {
            Some(cmd) if !cmd.trim().is_empty() => {
                match run_verify_command(root, cmd, verify_timeout) {
                    Ok(outcome) => Some(outcome),
                    Err(err) => Some(CommandOutcome {
                        command: cmd.to_string(),
                        exit_code: None,
                        timed_out: false,
                        stdout: String::new(),
                        stderr: err.to_string(),
                    }),
                }
            }
            _ => None,
        };

        let vr = build_verify_result(true, Vec::new(), cmd_outcome);
        if !vr.passed {
            rollback_errors = restore_snapshots(&written_snapshots);
            rolled_back = rollback_errors.is_empty();
            files_modified = rollback_errors.len();
            // Claim impact only for files that still hold our output: a restored file has
            // none, and one edited externally during verification cannot be measured.
            for file in &mut file_results {
                let still_ours = written_snapshots.iter().any(|(abs, rel, _, written)| {
                    *rel == file.path && fs::read(abs).is_ok_and(|now| now == *written)
                });
                if !still_ours {
                    file.clear_impact();
                }
            }
        }
        verify_result = Some(vr);
    }

    let mut rule_counts = BTreeMap::<String, usize>::new();
    for (rule, count) in file_results.iter().flat_map(|f| &f.rule_counts) {
        *rule_counts.entry(rule.clone()).or_default() += count;
    }

    Ok(CleanReport {
        dry_run: !apply,
        files_modified,
        total_edits: rule_counts.values().sum(),
        rolled_back,
        rollback_errors,
        verify: verify_result,
        rule_counts,
        lines_removed: file_results.iter().map(|f| f.lines_removed).sum(),
        lines_added: file_results.iter().map(|f| f.lines_added).sum(),
        net_lines_saved: file_results.iter().map(|f| f.net_lines_saved).sum(),
        bytes_saved: file_results.iter().map(|f| f.bytes_saved).sum(),
        files: file_results,
    })
}

#[cfg(feature = "native")]
fn restore_snapshots(snapshots: &[(PathBuf, String, Vec<u8>, Vec<u8>)]) -> Vec<String> {
    let mut errors = Vec::new();
    for (abs_path, rel_path, orig_bytes, written_bytes) in snapshots {
        if let Ok(current_bytes) = fs::read(abs_path)
            && current_bytes != *written_bytes
        {
            errors.push(format!(
                "{rel_path}: skipped rollback because file was modified externally while verification was running"
            ));
            continue;
        }
        if let Err(err) = fs::write(abs_path, orig_bytes) {
            errors.push(format!("{rel_path}: failed to restore ({err})"));
        }
    }
    errors
}

/// Runs syntax parse checks across scoped files and optionally executes a verification command.
/// Honors `ignore` and `[verify] timeout_secs` from `<root>/.codechisel.toml`.
#[cfg(feature = "native")]
pub fn verify_workspace(
    root: &Path,
    scope: &ScanScope,
    verify_cmd: Option<&str>,
) -> Result<VerifyResult> {
    let timeout = load_config(root, None)?.verify_timeout();
    verify_workspace_with_timeout(root, scope, verify_cmd, timeout)
}

#[cfg(feature = "native")]
pub fn verify_workspace_with_timeout(
    root: &Path,
    scope: &ScanScope,
    verify_cmd: Option<&str>,
    verify_timeout: Duration,
) -> Result<VerifyResult> {
    let ignore = load_config(root, None)?.ignore_matcher()?;
    let (_label, targets) = discover_targets_with_ignore(root, scope, &ignore)?;
    let mut syntax_ok = true;
    let mut errors = Vec::new();

    for target in targets {
        if let Ok(source) = fs::read_to_string(&target.abs_path) {
            let (_, parsed) = parse_file(&target.rel_path, &source, target.language)?;
            if parsed.parse_errors > 0 {
                syntax_ok = false;
                errors.push(format!(
                    "{}: {} syntax parse error(s)",
                    target.rel_path, parsed.parse_errors
                ));
            }
        }
    }

    let cmd_outcome = match verify_cmd {
        Some(cmd) if !cmd.trim().is_empty() => {
            match run_verify_command(root, cmd, verify_timeout) {
                Ok(outcome) => Some(outcome),
                Err(err) => Some(CommandOutcome {
                    command: cmd.to_string(),
                    exit_code: None,
                    timed_out: false,
                    stdout: String::new(),
                    stderr: err.to_string(),
                }),
            }
        }
        _ => None,
    };

    Ok(build_verify_result(syntax_ok, errors, cmd_outcome))
}

#[cfg(feature = "native")]
pub fn get_repo_conventions(root: &Path) -> Result<RepoConventions> {
    get_repo_conventions_with_config(root, &load_config(root, None)?)
}

#[cfg(feature = "native")]
pub fn get_repo_conventions_with_config(
    root: &Path,
    config: &ChiselConfig,
) -> Result<RepoConventions> {
    profile_repository_with(
        root,
        &config.ignore_matcher()?,
        &config.profile.utility_dirs,
    )
}

pub fn analyze_source_snippet(
    file: &str,
    source: &str,
    language: crate::model::Language,
) -> Result<Vec<Finding>> {
    let (language, parsed) = parse_file(file, source, language)?;
    if parsed.parse_errors > 0 {
        return Ok(Vec::new());
    }
    Ok(analyze_parsed(file, source, &parsed, language, &[]))
}

/// Result of [`clean_source_snippet`]: the findings on the original source, the cleaned
/// source, and the same per-file diff and impact fields `clean_repo` reports.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnippetCleanResult {
    pub language: Language,
    pub parse_errors: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error_span: Option<Span>,
    pub findings: Vec<Finding>,
    /// Equals the input when no edit applies or a safety gate rejected the rewrite.
    pub cleaned: String,
    #[serde(flatten)]
    pub file: CleanFileResult,
}

/// Java, Kotlin, and Python end a line at a bare `\r`, but their tree-sitter grammars keep
/// it inside a `//` or `#` comment, so code after it would look like comment text to every
/// rule. Rewrites are refused for such files.
fn lone_carriage_return(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let index =
        (0..bytes.len()).find(|&i| bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n'))?;
    let line = bytes[..index].iter().filter(|&&b| b == b'\n').count() + 1;
    Some(format!(
        "fail-closed: line {line} has a carriage return without a line feed, which compilers may read as a line break the parser does not see"
    ))
}

/// Returns `true` when applying a single Tier 1 `edit` to `source` passes all fail-closed
/// rewrite safety gates: no bare `\r` line breaks, zero parse errors before and after,
/// and identical public export signatures.
pub fn is_safe_single_edit(
    source: &str,
    language: Language,
    edit: &crate::model::TextEdit,
) -> bool {
    if lone_carriage_return(source).is_some() {
        return false;
    }
    let Ok(before) = parse_source(source, language) else {
        return false;
    };
    if before.parse_errors > 0 {
        return false;
    }
    let (after_src, applied) = apply_non_overlapping_edits(source, std::slice::from_ref(edit));
    if applied.is_empty() || after_src == source {
        return false;
    }
    let Ok(after) = parse_source(&after_src, language) else {
        return false;
    };
    if after.parse_errors > 0 {
        return false;
    }
    extract_public_exports(source, &before.tree, language)
        == extract_public_exports(&after_src, &after.tree, language)
}

/// In-memory equivalent of a dry-run `clean_repo` on one file, with the same passes and
/// fail-closed gates but no repository utility index, filesystem, git, or processes.
pub fn clean_source_snippet(
    file: &str,
    source: &str,
    language: Language,
) -> Result<SnippetCleanResult> {
    let (language, baseline) = parse_file(file, source, language)?;
    let mut result = SnippetCleanResult {
        language,
        parse_errors: baseline.parse_errors,
        parse_error_span: (baseline.parse_errors > 0)
            .then(|| baseline.first_error.clone())
            .flatten(),
        findings: Vec::new(),
        cleaned: source.to_string(),
        file: CleanFileResult {
            path: file.to_string(),
            exports_preserved: true,
            ..CleanFileResult::default()
        },
    };
    if baseline.parse_errors > 0 {
        result.file.skipped_reason = Some(format!(
            "fail-closed: {} syntax parse error(s) in source",
            baseline.parse_errors
        ));
        return Ok(result);
    }
    result.findings = analyze_parsed(file, source, &baseline, language, &[]);
    let baseline_exports = extract_public_exports(source, &baseline.tree, language);

    let mut current = source.to_string();
    let mut rule_counts = BTreeMap::<String, usize>::new();
    for _pass in 0..MAX_CLEAN_PASSES {
        let parsed = parse_source(&current, language)?;
        if parsed.parse_errors > 0 {
            break;
        }
        let safe_edits: Vec<_> = analyze_parsed(file, &current, &parsed, language, &[])
            .into_iter()
            .filter(|f| f.tier == Tier::Safe)
            .filter_map(|f| f.edit)
            .collect();
        let (next, applied) = apply_non_overlapping_edits(&current, &safe_edits);
        if applied.is_empty() || next == current {
            break;
        }
        for edit in applied {
            *rule_counts.entry(edit.rule_id.clone()).or_default() += 1;
        }
        current = next;
    }
    if current == source {
        return Ok(result);
    }
    if let Some(reason) = lone_carriage_return(source) {
        result.file.skipped_reason = Some(reason);
        return Ok(result);
    }

    let after = parse_source(&current, language)?;
    if after.parse_errors > 0 {
        result.file.exports_preserved = false;
        result.file.skipped_reason = Some(
            "aborted rewrite: resulting AST had parse errors (original kept untouched)".to_string(),
        );
        return Ok(result);
    }
    let after_exports = extract_public_exports(&current, &after.tree, language);
    let export_diffs = diff_exports(file, &baseline_exports, &after_exports);
    if !export_diffs.is_empty() {
        result.file.exports_preserved = false;
        result.file.skipped_reason = Some(format!(
            "aborted rewrite: public export signature changed ({})",
            export_diffs.join("; ")
        ));
        return Ok(result);
    }

    let (diff, lines_removed, lines_added) = unified_diff(file, source, &current);
    result.file = CleanFileResult {
        path: file.to_string(),
        edits_applied: rule_counts.values().sum(),
        diff,
        exports_preserved: true,
        skipped_reason: None,
        rule_counts,
        lines_removed,
        lines_added,
        net_lines_saved: lines_removed as i64 - lines_added as i64,
        bytes_saved: source.len() as i64 - current.len() as i64,
    };
    result.cleaned = current;
    Ok(result)
}

/// Same contract as `verify::diff_exports`, which is unavailable without `native`.
#[cfg(not(feature = "native"))]
fn diff_exports(
    path: &str,
    before: &[crate::model::ExportSignature],
    after: &[crate::model::ExportSignature],
) -> Vec<String> {
    use std::collections::BTreeSet;
    let before: BTreeSet<_> = before.iter().collect();
    let after: BTreeSet<_> = after.iter().collect();
    let removed = before
        .difference(&after)
        .map(|e| format!("{path}: export changed or removed: {}", e.signature));
    let added = after
        .difference(&before)
        .map(|e| format!("{path}: unexpected export introduced: {}", e.signature));
    removed.chain(added).collect()
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;
    use crate::model::Language;
    use std::path::PathBuf;

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    #[test]
    fn preserves_concise_domain_docstrings() {
        let src = r#"
def timeout():
    """Timeout in milliseconds."""
    return 100

def get_user():
    """Get user from Redis cache."""
    return cache.get()
"#;
        let findings = analyze_source_snippet("domain.py", src, Language::Python).unwrap();
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != "docs/parroting-docstring"),
            "{findings:?}"
        );
    }

    #[test]
    fn preserves_non_ascii_docstrings_even_when_words_echo_the_signature() {
        assert!(!rules::is_parroting_docstring(
            "四捨五入。",
            "四捨五入",
            &[]
        ));
        assert!(!rules::is_parroting_docstring("Returns café.", "café", &[]));
    }

    #[test]
    fn parroting_docs_may_name_camel_case_parameters_verbatim() {
        for (file, src, language) in [
            (
                "users.ts",
                "/**\n * Gets the user.\n * @param userId - The user id\n */\nexport function getUser(userId: string) {\n  return db.find(userId);\n}\n",
                Language::TypeScript,
            ),
            (
                "Users.java",
                "class Users {\n    /**\n     * Finds the user.\n     *\n     * @param userId the user id\n     */\n    public static Object findUser(String userId) {\n        return null;\n    }\n}\n",
                Language::Java,
            ),
            (
                "Session.kt",
                "/**\n * Is expired.\n *\n * @param ageSeconds the age seconds\n * @return the is expired result\n */\nfun isExpired(ageSeconds: Long): Boolean {\n    return ageSeconds > 3600\n}\n",
                Language::Kotlin,
            ),
        ] {
            let findings = analyze_source_snippet(file, src, language).unwrap();
            assert!(
                findings
                    .iter()
                    .any(|f| f.rule_id == "docs/parroting-docstring"),
                "{file}: {findings:?}"
            );
        }
        let params = ["userId".to_string()];
        assert!(!rules::is_parroting_docstring(
            "Returns the user id, or zero for guests.",
            "getUserId",
            &params
        ));
    }

    #[test]
    fn emoji_stripping_never_turns_a_comment_into_a_directive_or_doc_comment() {
        for (file, src, language) in [
            (
                "a.go",
                "package p\n\n//🚀go:noinline\nfunc f() {}\n",
                Language::Go,
            ),
            (
                "e_test.go",
                "package p\n\nfunc ExampleF() {\n\tprintln(1)\n\t// 🚀 Output: 1\n}\n",
                Language::Go,
            ),
            (
                "a.ts",
                "// 🚀 @ts-ignore\nconst a: number = 1;\n",
                Language::TypeScript,
            ),
            ("a.py", "x = 1\n# 🚀 type: ignore\n", Language::Python),
            ("a.rs", "fn f() {\n    //🚀/ note\n}\n", Language::Rust),
        ] {
            let findings = analyze_source_snippet(file, src, language).unwrap();
            assert!(
                findings.iter().all(|f| f.rule_id != "comment/emoji-noise"),
                "{file}: {findings:?}"
            );
        }
        let control = analyze_source_snippet(
            "b.go",
            "package p\n\n// 🚀 Fetch the user\nfunc f() {}\n",
            Language::Go,
        )
        .unwrap();
        assert!(control.iter().any(|f| f.rule_id == "comment/emoji-noise"));
    }

    #[test]
    fn lone_carriage_returns_fail_closed_before_any_rewrite() {
        // javac ends the comment at `\r`, so `static` is live code that tree-sitter reads as
        // comment text, and deleting the "narration" line would delete the modifier.
        let java = "public class Cr {\n  // Initialize the counter\r  static\n  int count = 0;\n  // ==========\n}\n";
        let python = "# Initialize the total\rtotal = 0\n\n# ==========\nprint(total)\n";
        for (file, src, language) in [
            ("Cr.java", java, Language::Java),
            ("cr.py", python, Language::Python),
        ] {
            let result = clean_source_snippet(file, src, language).unwrap();
            assert_eq!(result.cleaned, src, "{file}");
            let reason = result.file.skipped_reason.unwrap_or_default();
            assert!(reason.contains("carriage return"), "{file}: {reason}");
        }

        let temp_dir =
            std::env::temp_dir().join(format!("codechisel-lone-cr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("Cr.java"), java).unwrap();
        let crlf = "// ==========\r\nexport const a = 1;\r\n";
        fs::write(temp_dir.join("crlf.ts"), crlf).unwrap();
        let report = clean_repo(&temp_dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(fs::read_to_string(temp_dir.join("Cr.java")).unwrap(), java);
        let skipped = report.files.iter().find(|f| f.path == "Cr.java").unwrap();
        assert!(
            skipped
                .skipped_reason
                .as_deref()
                .unwrap()
                .contains("line 2"),
            "{skipped:?}"
        );
        assert_eq!(
            fs::read_to_string(temp_dir.join("crlf.ts")).unwrap(),
            "export const a = 1;\r\n",
            "CRLF files still clean"
        );
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn empty_scope_skips_utility_indexing() {
        let root = workspace_root();
        profiler::INDEX_CALLS.set(0);
        let report = scan_repo(&root, &ScanScope::Paths(Vec::new())).unwrap();
        assert_eq!(profiler::INDEX_CALLS.get(), 0);
        assert_eq!(report.scope, "paths");
        assert!(report.files.is_empty());
        assert_eq!(report.files_scanned, 0);
        assert_eq!(report.files_skipped, 0);
        assert_eq!(report.total_findings, 0);
        assert_eq!(report.safe_fixable, 0);
        assert_eq!(report.diagnostics, 0);

        let scope = ScanScope::Paths(vec!["fixtures/ts_slop/sample.ts".into()]);
        profiler::HEADER_INDEX_CALLS.set(0);
        scan_repo(&root, &scope).unwrap();
        assert_eq!(profiler::INDEX_CALLS.get(), 1);
        assert_eq!(
            profiler::HEADER_INDEX_CALLS.get(),
            0,
            "a scope without C or C++ files never reads headers"
        );
    }

    #[test]
    fn scans_ts_slop_fixture_and_finds_tier1_and_tier2() {
        let root = workspace_root();
        let report = scan_repo(
            &root,
            &ScanScope::Paths(vec![PathBuf::from("fixtures/ts_slop/sample.ts")]),
        )
        .unwrap();

        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.files_skipped, 0);
        let rules: Vec<&str> = report.files[0]
            .findings
            .iter()
            .map(|f| f.rule_id.as_str())
            .collect();

        assert!(
            rules.contains(&"comment/divider-banner"),
            "rules: {rules:?}"
        );
        assert!(rules.contains(&"comment/narration"), "rules: {rules:?}");
        assert!(rules.contains(&"comment/emoji-noise"), "rules: {rules:?}");
        assert!(rules.contains(&"expr/redundant-bool"), "rules: {rules:?}");
        assert!(
            rules.contains(&"control/noop-try-catch"),
            "rules: {rules:?}"
        );
        assert!(rules.contains(&"syntax/empty-block"), "rules: {rules:?}");
        assert!(
            rules.contains(&"docs/parroting-docstring"),
            "rules: {rules:?}"
        );
        assert!(
            rules.contains(&"expr/single-use-return-temp"),
            "rules: {rules:?}"
        );
    }

    #[test]
    fn scans_py_slop_fixture_and_finds_tier1_and_tier2() {
        let root = workspace_root();
        let report = scan_repo(
            &root,
            &ScanScope::Paths(vec![PathBuf::from("fixtures/py_slop/sample.py")]),
        )
        .unwrap();

        assert_eq!(report.files_scanned, 1);
        let rules: Vec<&str> = report.files[0]
            .findings
            .iter()
            .map(|f| f.rule_id.as_str())
            .collect();

        assert!(
            rules.contains(&"comment/divider-banner"),
            "rules: {rules:?}"
        );
        assert!(rules.contains(&"comment/narration"), "rules: {rules:?}");
        assert!(rules.contains(&"comment/emoji-noise"), "rules: {rules:?}");
        assert!(rules.contains(&"expr/redundant-bool"), "rules: {rules:?}");
        assert!(
            rules.contains(&"control/noop-try-catch"),
            "rules: {rules:?}"
        );
        assert!(
            rules.contains(&"docs/parroting-docstring"),
            "rules: {rules:?}"
        );
        assert!(
            rules.contains(&"expr/single-use-return-temp"),
            "rules: {rules:?}"
        );
    }

    #[test]
    fn negative_controls_have_zero_findings() {
        let root = workspace_root();
        let report = scan_repo(
            &root,
            &ScanScope::Paths(vec![PathBuf::from("fixtures/negative_controls")]),
        )
        .unwrap();

        assert_eq!(report.files_scanned, 6);
        assert_eq!(
            report.total_findings, 0,
            "Negative controls must have 0 findings, got: {:#?}",
            report.files
        );
    }

    #[test]
    fn dry_run_clean_preserves_exports_and_produces_clean_idempotent_output() {
        let root = workspace_root();
        let temp_dir = std::env::temp_dir().join(format!("codechisel-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let ts_src = fs::read_to_string(root.join("fixtures/ts_slop/sample.ts")).unwrap();
        let py_src = fs::read_to_string(root.join("fixtures/py_slop/sample.py")).unwrap();
        fs::write(temp_dir.join("sample.ts"), &ts_src).unwrap();
        fs::write(temp_dir.join("sample.py"), &py_src).unwrap();

        let dry = clean_repo(&temp_dir, &ScanScope::All, false, None).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.files_modified, 2);
        assert_eq!(
            fs::read_to_string(temp_dir.join("sample.ts")).unwrap(),
            ts_src
        );

        let applied = clean_repo(&temp_dir, &ScanScope::All, true, None).unwrap();
        assert!(!applied.dry_run);
        assert!(!applied.rolled_back);
        assert_eq!(applied.files_modified, 2);

        let cleaned_ts = fs::read_to_string(temp_dir.join("sample.ts")).unwrap();
        let cleaned_py = fs::read_to_string(temp_dir.join("sample.py")).unwrap();
        assert!(
            cleaned_ts.contains("return age >= 18;"),
            "cleaned_ts:\n{cleaned_ts}"
        );
        assert!(!cleaned_ts.contains("🚀"), "cleaned_ts:\n{cleaned_ts}");
        assert!(
            !cleaned_ts.contains("=========="),
            "cleaned_ts:\n{cleaned_ts}"
        );
        // `noop-try-catch` is Tier 2 diagnostic — must NOT be auto-unwrapped.
        assert!(
            cleaned_ts.contains("catch (err)"),
            "cleaned_ts:\n{cleaned_ts}"
        );
        // Nested narration + empty else inside try ARE cleaned safely.
        assert!(
            !cleaned_ts.contains("// Validate parsed value"),
            "cleaned_ts:\n{cleaned_ts}"
        );
        assert!(!cleaned_ts.contains("else {"), "cleaned_ts:\n{cleaned_ts}");

        assert!(!cleaned_py.contains("✅"), "cleaned_py:\n{cleaned_py}");
        assert!(
            !cleaned_py.contains("# Loop through items"),
            "cleaned_py:\n{cleaned_py}"
        );
        assert!(
            cleaned_py.contains("except Exception"),
            "cleaned_py:\n{cleaned_py}"
        );

        let second = clean_repo(&temp_dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(second.files_modified, 0);
        assert_eq!(second.total_edits, 0);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn failed_verify_command_triggers_automatic_rollback() {
        let root = workspace_root();
        let temp_dir =
            std::env::temp_dir().join(format!("codechisel-rollback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let ts_src = fs::read_to_string(root.join("fixtures/ts_slop/sample.ts")).unwrap();
        fs::write(temp_dir.join("sample.ts"), &ts_src).unwrap();

        let fail_cmd = if cfg!(target_os = "windows") {
            "exit /b 1"
        } else {
            "exit 1"
        };
        let report = clean_repo(&temp_dir, &ScanScope::All, true, Some(fail_cmd)).unwrap();
        assert!(report.rolled_back);
        assert!(report.rollback_errors.is_empty());
        assert_eq!(report.files_modified, 0);
        assert!(!report.verify.as_ref().unwrap().passed);
        assert_eq!(
            fs::read_to_string(temp_dir.join("sample.ts")).unwrap(),
            ts_src
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn fail_closed_on_syntax_errors() {
        let temp_dir =
            std::env::temp_dir().join(format!("codechisel-syntax-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let broken = "export function broken( { return ;;\n";
        fs::write(temp_dir.join("broken.ts"), broken).unwrap();

        let report = scan_repo(&temp_dir, &ScanScope::All).unwrap();
        assert_eq!(report.files_skipped, 1);
        assert_eq!(report.files[0].status, FileStatus::SkippedParseError);

        let clean = clean_repo(&temp_dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(clean.files_modified, 0);
        assert_eq!(
            fs::read_to_string(temp_dir.join("broken.ts")).unwrap(),
            broken
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn detects_reinvented_utility_only_in_same_language_and_never_self() {
        let temp_dir = std::env::temp_dir().join(format!("codechisel-util-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(temp_dir.join("src/utils")).unwrap();
        fs::create_dir_all(temp_dir.join("src/features")).unwrap();

        fs::write(
            temp_dir.join("src/utils/date.ts"),
            "export function formatDate(d: Date): string { return d.toISOString(); }\n",
        )
        .unwrap();
        fs::write(
            temp_dir.join("src/features/report.ts"),
            "function formatDate(d: Date): string { return d.toISOString(); }\nexport const x = formatDate(new Date());\n",
        )
        .unwrap();
        // Python function with same normalized name + class method must NOT cross-match TS util.
        fs::write(
            temp_dir.join("src/features/report.py"),
            "def format_date(d):\n    return d.isoformat()\n\nclass Csv:\n    def format_date(self, d):\n        return str(d)\n",
        )
        .unwrap();

        // TS -> TS match works
        let ts_rep = scan_repo(
            &temp_dir,
            &ScanScope::Paths(vec![PathBuf::from("src/features/report.ts")]),
        )
        .unwrap();
        let ts_rules: Vec<&str> = ts_rep.files[0]
            .findings
            .iter()
            .map(|f| f.rule_id.as_str())
            .collect();
        assert!(ts_rules.contains(&"duplication/reinvented-util"));

        // Py must NOT match TS util
        let py_rep = scan_repo(
            &temp_dir,
            &ScanScope::Paths(vec![PathBuf::from("src/features/report.py")]),
        )
        .unwrap();
        assert!(py_rep.files[0].findings.is_empty());

        // Self via `./src/utils/date.ts` must NOT duplicate itself
        let self_rep = scan_repo(
            &temp_dir,
            &ScanScope::Paths(vec![PathBuf::from("./src/utils/date.ts")]),
        )
        .unwrap();
        assert!(self_rep.files[0].findings.is_empty());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn detects_deep_nesting_and_single_use_wrapper() {
        let src = r#"
function tinyWrap(x: number) {
  return Math.abs(x);
}

export function deepCheck(a: number, b: number, c: number, d: number) {
  if (a > 0) {
    if (b > 0) {
      if (c > 0) {
        if (d > 0) {
          return tinyWrap(a);
        }
      }
    }
  }
  return 0;
}
"#;
        let findings = analyze_source_snippet("app.ts", src, Language::TypeScript).unwrap();
        let rules: Vec<&str> = findings.iter().map(|f| f.rule_id.as_str()).collect();
        assert!(
            rules.contains(&"complexity/deep-nesting"),
            "rules: {rules:?}"
        );
        assert!(
            rules.contains(&"abstraction/single-use-wrapper"),
            "rules: {rules:?}"
        );
    }

    #[test]
    fn git_diff_scope_only_cleans_newly_changed_lines() {
        use std::process::Command;

        let temp_dir =
            std::env::temp_dir().join(format!("codechisel-gitdiff-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&temp_dir)
                .status()
                .expect("git must be installed");
            assert!(status.success(), "git {:?} failed", args);
        };

        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "core.autocrlf", "false"]);

        let legacy = "\
export function legacyCheck(n: number): boolean {
  // Check if n is positive
  if (n > 0) {
    return true;
  } else {
    return false;
  }
}
";
        fs::write(temp_dir.join("app.ts"), legacy).unwrap();
        git(&["add", "app.ts"]);
        git(&["commit", "-m", "initial legacy"]);

        let updated = format!(
            "{legacy}\nexport function newAiCheck(x: number): boolean {{\n  // Check if x is at least 10\n  if (x >= 10) {{\n    return true;\n  }} else {{\n    return false;\n  }}\n}}\n"
        );
        fs::write(temp_dir.join("app.ts"), &updated).unwrap();

        let report = clean_repo(&temp_dir, &ScanScope::GitDiff { base: None }, true, None).unwrap();
        assert_eq!(report.files_modified, 1);

        let final_src = fs::read_to_string(temp_dir.join("app.ts")).unwrap();
        assert!(final_src.contains("// Check if n is positive"));
        assert!(final_src.contains("if (n > 0)"));
        assert!(final_src.contains("return x >= 10;"));
        assert!(!final_src.contains("// Check if x is at least 10"));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn parallel_scan_and_clean_preserve_deterministic_order() {
        let items: Vec<usize> = (0..40).collect();
        let doubled = par_map_ordered(&items, |&n| Ok(n * 2)).unwrap();
        assert_eq!(doubled, (0..40).map(|n| n * 2).collect::<Vec<_>>());

        // On multi-item failure, returns the lowest-index error deterministically.
        let err = par_map_ordered(&items, |&n| {
            if n == 5 || n == 20 {
                Err(ChiselError::PathNotFound(PathBuf::from(format!("err-{n}"))))
            } else {
                Ok(n)
            }
        })
        .unwrap_err();
        assert!(err.to_string().contains("err-5"), "{err}");

        let temp_dir =
            std::env::temp_dir().join(format!("codechisel-parallel-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        for idx in 0..24 {
            let name = format!("f{idx:02}.ts");
            let content = format!(
                "// ==========================================\nexport function fn{idx}(x: number): boolean {{\n  if (x > {idx}) {{ return true; }} else {{ return false; }}\n}}\n"
            );
            fs::write(temp_dir.join(name), content).unwrap();
        }
        // Deeply nested AST across parallel worker threads must not overflow worker stacks.
        let deep = format!(
            "export function deep(x: number) {{\n{}return x;\n{}}}\n",
            "if (x > 0) {\n".repeat(400),
            "}\n".repeat(400)
        );
        fs::write(temp_dir.join("z_deep.ts"), deep).unwrap();

        let first = scan_repo(&temp_dir, &ScanScope::All).unwrap();
        let second = scan_repo(&temp_dir, &ScanScope::All).unwrap();
        assert_eq!(first.files_scanned, 25);
        assert_eq!(first.safe_fixable, 48);
        let paths_first: Vec<&str> = first.files.iter().map(|f| f.path.as_str()).collect();
        let paths_second: Vec<&str> = second.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths_first, paths_second);
        assert!(paths_first.windows(2).all(|w| w[0] < w[1]));

        let cleaned = clean_repo(&temp_dir, &ScanScope::All, true, None).unwrap();
        assert_eq!(cleaned.files_modified, 24);
        assert_eq!(cleaned.total_edits, 48);
        let cleaned_paths: Vec<&str> = cleaned.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(cleaned_paths, &paths_first[..24]);

        let rescan = scan_repo(&temp_dir, &ScanScope::All).unwrap();
        assert_eq!(rescan.safe_fixable, 0);

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
