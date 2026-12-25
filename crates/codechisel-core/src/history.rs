//! Local, append-only cleanup history. Nothing in this module leaves the machine.

use crate::diff::git_worktree_root;
use crate::model::CleanReport;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Overrides the history file location.
pub const HISTORY_PATH_ENV: &str = "CODECHISEL_HISTORY_PATH";
const SECS_PER_DAY: u64 = 86_400;
const MAX_RECENT_RUNS: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunSource {
    Cli,
    Mcp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub timestamp_unix: u64,
    pub source: RunSource,
    pub repo_root: String,
    pub files_modified: usize,
    pub files_skipped: usize,
    pub total_edits: usize,
    pub lines_removed: usize,
    pub lines_added: usize,
    pub net_lines_saved: i64,
    pub bytes_saved: i64,
    pub rule_counts: BTreeMap<String, usize>,
    /// `None` when the run had no verification command.
    pub verify_passed: Option<bool>,
    pub rolled_back: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ImpactTotals {
    pub runs: usize,
    pub files_modified: usize,
    pub files_skipped: usize,
    pub total_edits: usize,
    pub lines_removed: usize,
    pub lines_added: usize,
    pub net_lines_saved: i64,
    pub bytes_saved: i64,
}

impl ImpactTotals {
    // Saturating: a damaged line can still parse and hold absurd numbers.
    fn add(&mut self, r: &HistoryRecord) {
        self.runs += 1;
        self.files_modified = self.files_modified.saturating_add(r.files_modified);
        self.files_skipped = self.files_skipped.saturating_add(r.files_skipped);
        self.total_edits = self.total_edits.saturating_add(r.total_edits);
        self.lines_removed = self.lines_removed.saturating_add(r.lines_removed);
        self.lines_added = self.lines_added.saturating_add(r.lines_added);
        self.net_lines_saved = self.net_lines_saved.saturating_add(r.net_lines_saved);
        self.bytes_saved = self.bytes_saved.saturating_add(r.bytes_saved);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RepoImpact {
    pub repo_root: String,
    #[serde(flatten)]
    pub totals: ImpactTotals,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StatsSummary {
    pub days: Option<u64>,
    pub repo: Option<String>,
    #[serde(flatten)]
    pub totals: ImpactTotals,
    /// Repositories where at least one cleanup stayed on disk.
    pub repos_touched: usize,
    pub verify_runs_passed: usize,
    pub auto_rollbacks: usize,
    /// Verification failed and at least one file could not be restored.
    pub incomplete_rollbacks: usize,
    pub rule_counts: BTreeMap<String, usize>,
    /// Most edits first.
    pub repos: Vec<RepoImpact>,
    /// Newest first, capped at 25.
    pub recent_runs: Vec<HistoryRecord>,
}

/// Per-user cache directory shared by hook state, history, and the dashboard.
pub fn cache_dir() -> PathBuf {
    let dir = |key| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    let cache = dir("LOCALAPPDATA");
    #[cfg(not(windows))]
    let cache = dir("XDG_CACHE_HOME").or_else(|| dir("HOME").map(|p| p.join(".cache")));
    cache.unwrap_or_else(env::temp_dir).join("codechisel")
}

pub fn history_path() -> PathBuf {
    env::var_os(HISTORY_PATH_ENV)
        .filter(|v| !v.is_empty())
        .map_or_else(|| cache_dir().join("history.jsonl"), PathBuf::from)
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Canonical repository path used as the history key: the Git worktree root when
/// `path` is inside one. Paths that no longer exist are only made absolute, so
/// history for a deleted repository can still be queried.
pub fn repo_key(path: &Path) -> String {
    let root = git_worktree_root(path)
        .or_else(|| fs::canonicalize(path).ok())
        .or_else(|| std::path::absolute(path).ok())
        .unwrap_or_else(|| path.to_path_buf());
    display_path(&root)
}

/// Drops the Windows verbatim prefix (`\\?\`) that `canonicalize` adds.
fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if cfg!(windows) {
        if let Some(share) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{share}");
        }
        if let Some(plain) = raw.strip_prefix(r"\\?\") {
            return plain.to_string();
        }
    }
    raw.into_owned()
}

/// Records an applied cleanup. Dry runs and runs that changed nothing are ignored.
/// Callers must not fail a cleanup because this returned an error.
pub fn record_clean(root: &Path, source: RunSource, report: &CleanReport) -> io::Result<()> {
    if report.dry_run || (report.files_modified == 0 && !report.rolled_back) {
        return Ok(());
    }
    let record = HistoryRecord {
        timestamp_unix: now_unix(),
        source,
        repo_root: repo_key(root),
        files_modified: report.files_modified,
        files_skipped: report
            .files
            .iter()
            .filter(|f| f.skipped_reason.is_some())
            .count(),
        total_edits: report.total_edits,
        lines_removed: report.lines_removed,
        lines_added: report.lines_added,
        net_lines_saved: report.net_lines_saved,
        bytes_saved: report.bytes_saved,
        rule_counts: report.rule_counts.clone(),
        // Applied runs always carry a verify result; only a command makes it evidence.
        verify_passed: report
            .verify
            .as_ref()
            .filter(|v| v.command.is_some())
            .map(|v| v.passed),
        rolled_back: report.rolled_back,
    };
    append_record(&history_path(), &record)
}

fn append_record(path: &Path, record: &HistoryRecord) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;

    let mut line = Vec::new();
    // Start a fresh line if an interrupted write left a partial one behind.
    if file.metadata()?.len() > 0 {
        let mut last = [0u8];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            line.push(b'\n');
        }
    }
    serde_json::to_writer(&mut line, record)?;
    line.push(b'\n');
    // A single append keeps concurrent CLI and MCP writers from interleaving.
    file.write_all(&line)
}

/// Reads every intact record. A missing file is empty history; damaged lines are ignored.
pub fn read_history(path: &Path) -> io::Result<Vec<HistoryRecord>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(bytes
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect())
}

/// Deletes the history file. Returns `false` if there was none.
pub fn reset_history(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn summarize(
    mut records: Vec<HistoryRecord>,
    days: Option<u64>,
    repo: Option<String>,
    now: u64,
) -> StatsSummary {
    let since = days.map_or(0, |d| now.saturating_sub(d.saturating_mul(SECS_PER_DAY)));
    records.retain(|r| {
        r.timestamp_unix >= since && repo.as_ref().is_none_or(|repo| r.repo_root == *repo)
    });

    let mut summary = StatsSummary {
        days,
        repo,
        ..StatsSummary::default()
    };
    let mut repos = BTreeMap::<&str, ImpactTotals>::new();
    for r in &records {
        summary.totals.add(r);
        repos.entry(&r.repo_root).or_default().add(r);
        summary.verify_runs_passed += usize::from(r.verify_passed == Some(true));
        summary.auto_rollbacks += usize::from(r.rolled_back);
        summary.incomplete_rollbacks +=
            usize::from(r.verify_passed == Some(false) && !r.rolled_back);
        for (rule, count) in &r.rule_counts {
            let total = summary.rule_counts.entry(rule.clone()).or_default();
            *total = total.saturating_add(*count);
        }
    }

    summary.repos_touched = repos.values().filter(|t| t.files_modified > 0).count();
    summary.repos = repos
        .into_iter()
        .map(|(root, totals)| RepoImpact {
            repo_root: root.to_string(),
            totals,
        })
        .collect();
    summary
        .repos
        .sort_by_key(|r| Reverse((r.totals.total_edits, r.totals.runs)));

    // Later lines win ties, so reverse before the stable sort.
    records.reverse();
    records.sort_by_key(|r| Reverse(r.timestamp_unix));
    records.truncate(MAX_RECENT_RUNS);
    summary.recent_runs = records;
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(timestamp_unix: u64, repo: &str, edits: usize) -> HistoryRecord {
        HistoryRecord {
            timestamp_unix,
            source: RunSource::Cli,
            repo_root: repo.to_string(),
            files_modified: 1,
            files_skipped: 0,
            total_edits: edits,
            lines_removed: edits,
            lines_added: 0,
            net_lines_saved: edits as i64,
            bytes_saved: 10,
            rule_counts: BTreeMap::from([("comment/narration".to_string(), edits)]),
            verify_passed: None,
            rolled_back: false,
        }
    }

    #[test]
    fn reader_skips_damaged_lines_and_append_recovers_from_a_partial_one() {
        let dir = env::temp_dir().join(format!("codechisel-history-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("nested/history.jsonl");

        append_record(&path, &record(1, "a", 1)).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b"garbage\n\xff\xfe\n{}\n\n{\"timestamp_unix\":2,\"sour");
        fs::write(&path, bytes).unwrap();
        append_record(&path, &record(3, "b", 2)).unwrap();

        let records = read_history(&path).unwrap();
        assert_eq!(records, [record(1, "a", 1), record(3, "b", 2)]);

        assert!(reset_history(&path).unwrap());
        assert!(!reset_history(&path).unwrap());
        assert!(read_history(&path).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_filters_ranks_and_separates_rollback_outcomes() {
        let now = 100 * SECS_PER_DAY;
        let mut passed = record(now - 1, "a", 2);
        passed.verify_passed = Some(true);
        let mut rolled_back = record(now - 2, "c", 0);
        rolled_back.files_modified = 0;
        rolled_back.verify_passed = Some(false);
        rolled_back.rolled_back = true;
        let mut incomplete = record(now - 3, "a", 1);
        incomplete.verify_passed = Some(false);
        let boundary = record(now - 7 * SECS_PER_DAY, "b", 5);
        let old = record(now - 7 * SECS_PER_DAY - 1, "b", 50);
        let all = vec![old, boundary, incomplete, rolled_back, passed.clone()];

        let week = summarize(all.clone(), Some(7), None, now);
        assert_eq!((week.totals.runs, week.totals.total_edits), (4, 8));
        assert_eq!(week.rule_counts["comment/narration"], 8);
        assert_eq!(week.repos_touched, 2);
        assert_eq!(week.verify_runs_passed, 1);
        assert_eq!(week.auto_rollbacks, 1);
        assert_eq!(week.incomplete_rollbacks, 1);
        let order: Vec<_> = week.repos.iter().map(|r| r.repo_root.as_str()).collect();
        assert_eq!(order, ["b", "a", "c"]);
        assert_eq!(week.recent_runs[0], passed);

        let only_b = summarize(all.clone(), None, Some("b".into()), now);
        assert_eq!((only_b.totals.runs, only_b.totals.total_edits), (2, 55));
        assert_eq!(summarize(all, Some(u64::MAX), None, now).totals.runs, 5);
    }

    #[test]
    fn absurd_but_parseable_numbers_do_not_overflow() {
        let mut huge = record(u64::MAX, "a", usize::MAX);
        huge.net_lines_saved = i64::MAX;
        huge.bytes_saved = i64::MIN;
        let summary = summarize(vec![huge.clone(), huge], None, None, 1);
        assert_eq!(summary.totals.total_edits, usize::MAX);
        assert_eq!(summary.totals.bytes_saved, i64::MIN);
    }
}
