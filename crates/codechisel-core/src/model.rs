use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Python,
    Go,
    Rust,
    Java,
    Kotlin,
    C,
    Cpp,
    CSharp,
}

/// Languages whose code can call each other's utilities, so duplicate-utility
/// detection never suggests a helper the current file cannot import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanguageFamily {
    JsTs,
    Python,
    Go,
    Rust,
    /// Java and Kotlin call each other's code directly on the JVM.
    Jvm,
    /// C and C++ share headers and C-linkage utilities.
    CCpp,
    CSharp,
}

impl Language {
    /// Extensions are registered once, next to each language's adapter, in `lang::REGISTRY`.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        crate::lang::language_for_extension(&ext)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Jsx => "jsx",
            Self::Python => "python",
            Self::Go => "go",
            Self::Rust => "rust",
            Self::Java => "java",
            Self::Kotlin => "kotlin",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::CSharp => "csharp",
        }
    }

    pub fn family(self) -> LanguageFamily {
        match self {
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => LanguageFamily::JsTs,
            Self::Python => LanguageFamily::Python,
            Self::Go => LanguageFamily::Go,
            Self::Rust => LanguageFamily::Rust,
            Self::Java | Self::Kotlin => LanguageFamily::Jvm,
            Self::C | Self::Cpp => LanguageFamily::CCpp,
            Self::CSharp => LanguageFamily::CSharp,
        }
    }

    pub fn is_js_like(self) -> bool {
        self.family() == LanguageFamily::JsTs
    }

    pub fn tree_sitter_language(self) -> tree_sitter::Language {
        crate::lang::adapter_for(self).tree_sitter_language()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// Deterministic, provably behavior-preserving AST cleanup.
    Safe,
    /// Evidence-backed structural finding for guided refactoring.
    Diagnostic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

impl Span {
    pub fn from_node(node: tree_sitter::Node<'_>) -> Self {
        let start = node.start_position();
        let end = node.end_position();
        Self {
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            start_line: start.row + 1,
            start_col: start.column + 1,
            end_line: end.row + 1,
            end_col: end.column + 1,
        }
    }

    pub fn overlaps_lines(&self, changed: &BTreeSet<usize>) -> bool {
        (self.start_line..=self.end_line).any(|line| changed.contains(&line))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub start_byte: usize,
    pub end_byte: usize,
    pub replacement: String,
    pub rule_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub rule_id: String,
    pub tier: Tier,
    pub severity: Severity,
    pub file: String,
    pub span: Span,
    pub message: String,
    pub rationale: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit: Option<TextEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressionWarning {
    pub span: Span,
    pub unknown_tokens: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Scanned,
    SkippedParseError,
    SkippedReadError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileReport {
    pub path: String,
    pub language: Language,
    pub status: FileStatus,
    pub parse_errors: usize,
    /// Where the first parse error is, for files with `SkippedParseError` status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error_span: Option<Span>,
    pub findings: Vec<Finding>,
    /// Non-suppressing warnings for unknown or malformed rule tokens in `codechisel-ignore*` directives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppression_warnings: Vec<SuppressionWarning>,
}

#[derive(Debug, Clone)]
pub enum ScanScope {
    GitDiff { base: Option<String> },
    Paths(Vec<PathBuf>),
    All,
}

#[derive(Debug, Clone)]
pub struct TargetFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub language: Language,
    pub changed_lines: Option<BTreeSet<usize>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub tool_version: String,
    pub root: String,
    pub scope: String,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub total_findings: usize,
    pub safe_fixable: usize,
    pub diagnostics: usize,
    pub files: Vec<FileReport>,
}

impl ScanReport {
    pub fn filter_findings(&mut self, tier: Option<Tier>, rules: &[String]) {
        if tier.is_none() && rules.is_empty() {
            return;
        }
        self.total_findings = 0;
        self.safe_fixable = 0;
        self.diagnostics = 0;
        for file in &mut self.files {
            file.findings.retain(|f| {
                tier.is_none_or(|t| f.tier == t)
                    && (rules.is_empty() || rules.iter().any(|r| r == &f.rule_id))
            });
            for f in &file.findings {
                self.total_findings += 1;
                match f.tier {
                    Tier::Safe => self.safe_fixable += 1,
                    Tier::Diagnostic => self.diagnostics += 1,
                }
            }
        }
    }

    pub fn strip_clean_files(&mut self) {
        self.files.retain(|file| {
            file.status != FileStatus::Scanned
                || !file.findings.is_empty()
                || !file.suppression_warnings.is_empty()
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExportSignature {
    pub kind: String,
    pub name: String,
    pub signature: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CleanFileResult {
    pub path: String,
    pub edits_applied: usize,
    pub diff: String,
    pub exports_preserved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    /// Impact fields describe edits that are (or, in a dry run, would be) on disk.
    /// A rolled-back file keeps its `diff` and `edits_applied` but has zero impact.
    #[serde(default)]
    pub rule_counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub lines_removed: usize,
    #[serde(default)]
    pub lines_added: usize,
    #[serde(default)]
    pub net_lines_saved: i64,
    #[serde(default)]
    pub bytes_saved: i64,
}

impl CleanFileResult {
    pub fn skipped(path: String, exports_preserved: bool, reason: String) -> Self {
        Self {
            path,
            exports_preserved,
            skipped_reason: Some(reason),
            ..Self::default()
        }
    }

    pub fn clear_impact(&mut self) {
        self.rule_counts.clear();
        self.lines_removed = 0;
        self.lines_added = 0;
        self.net_lines_saved = 0;
        self.bytes_saved = 0;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub passed: bool,
    pub syntax_ok: bool,
    pub exports_preserved: bool,
    pub export_diffs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_snippet: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanReport {
    pub dry_run: bool,
    pub files_modified: usize,
    pub total_edits: usize,
    pub rolled_back: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollback_errors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyResult>,
    #[serde(default)]
    pub rule_counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub lines_removed: usize,
    #[serde(default)]
    pub lines_added: usize,
    #[serde(default)]
    pub net_lines_saved: i64,
    #[serde(default)]
    pub bytes_saved: i64,
    pub files: Vec<CleanFileResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtilitySymbol {
    pub name: String,
    pub normalized_name: String,
    pub file: String,
    pub line: usize,
    pub language: Language,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConventions {
    pub root: String,
    pub files_sampled: usize,
    pub avg_comment_ratio: f64,
    pub avg_function_lines: f64,
    pub js_semicolon_rate: Option<f64>,
    pub js_quote_style: Option<String>,
    pub existing_utils: Vec<UtilitySymbol>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_finding(rule_id: &str, tier: Tier) -> Finding {
        Finding {
            rule_id: rule_id.to_string(),
            tier,
            severity: Severity::Low,
            file: "a.ts".to_string(),
            span: Span {
                start_byte: 0,
                end_byte: 1,
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
            },
            message: "msg".to_string(),
            rationale: "why".to_string(),
            edit: None,
        }
    }

    fn sample_report() -> ScanReport {
        ScanReport {
            tool_version: "1.0.0".to_string(),
            root: ".".to_string(),
            scope: "all".to_string(),
            files_scanned: 2,
            files_skipped: 1,
            total_findings: 3,
            safe_fixable: 2,
            diagnostics: 1,
            files: vec![
                FileReport {
                    path: "clean.ts".to_string(),
                    language: Language::TypeScript,
                    status: FileStatus::Scanned,
                    parse_errors: 0,
                    parse_error_span: None,
                    findings: Vec::new(),
                    suppression_warnings: Vec::new(),
                },
                FileReport {
                    path: "slop.ts".to_string(),
                    language: Language::TypeScript,
                    status: FileStatus::Scanned,
                    parse_errors: 0,
                    parse_error_span: None,
                    findings: vec![
                        sample_finding("expr/redundant-bool", Tier::Safe),
                        sample_finding("comment/emoji-noise", Tier::Safe),
                        sample_finding("control/noop-try-catch", Tier::Diagnostic),
                    ],
                    suppression_warnings: Vec::new(),
                },
                FileReport {
                    path: "broken.ts".to_string(),
                    language: Language::TypeScript,
                    status: FileStatus::SkippedParseError,
                    parse_errors: 1,
                    parse_error_span: None,
                    findings: Vec::new(),
                    suppression_warnings: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn filter_findings_recomputes_counts_and_preserves_file_totals() {
        let mut report = sample_report();
        report.filter_findings(None, &[]);
        assert_eq!(report.total_findings, 3);
        assert_eq!(report.safe_fixable, 2);
        assert_eq!(report.diagnostics, 1);

        report.filter_findings(Some(Tier::Safe), &["expr/redundant-bool".to_string()]);
        assert_eq!(report.files_scanned, 2);
        assert_eq!(report.files_skipped, 1);
        assert_eq!(report.total_findings, 1);
        assert_eq!(report.safe_fixable, 1);
        assert_eq!(report.diagnostics, 0);
        assert_eq!(report.files[1].findings.len(), 1);
        assert_eq!(report.files[1].findings[0].rule_id, "expr/redundant-bool");
    }

    #[test]
    fn strip_clean_files_keeps_skipped_and_findings_and_preserves_counts() {
        let mut report = sample_report();
        report.files[0]
            .suppression_warnings
            .push(SuppressionWarning {
                span: Span {
                    start_byte: 0,
                    end_byte: 10,
                    start_line: 1,
                    start_col: 1,
                    end_line: 1,
                    end_col: 11,
                },
                unknown_tokens: vec!["typo/rule".to_string()],
                message: "Unknown rule ID `typo/rule`".to_string(),
            });
        report.strip_clean_files();
        assert_eq!(report.files_scanned, 2);
        assert_eq!(report.files_skipped, 1);
        assert_eq!(report.total_findings, 3);
        let paths: Vec<&str> = report.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["clean.ts", "slop.ts", "broken.ts"]);

        let mut no_warn = sample_report();
        no_warn.strip_clean_files();
        let paths: Vec<&str> = no_warn.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["slop.ts", "broken.ts"]);
    }
}
