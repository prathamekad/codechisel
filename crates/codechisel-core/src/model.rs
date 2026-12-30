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
        }
    }

    pub fn family(self) -> LanguageFamily {
        match self {
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => LanguageFamily::JsTs,
            Self::Python => LanguageFamily::Python,
            Self::Go => LanguageFamily::Go,
            Self::Rust => LanguageFamily::Rust,
            Self::Java | Self::Kotlin => LanguageFamily::Jvm,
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
