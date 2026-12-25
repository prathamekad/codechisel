use crate::OutputFormat;
use crate::dashboard;
use clap::Args;
use codechisel_core::history::{
    HistoryRecord, RunSource, StatsSummary, history_path, now_unix, read_history, repo_key,
    reset_history, summarize,
};
use std::fmt::Write;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const TOP_ROWS: usize = 10;
const RECENT_ROWS: usize = 5;
const BAR_WIDTH: usize = 24;

#[derive(Args)]
pub struct StatsArgs {
    /// Only include runs from the last N days (default: all time).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    days: Option<u64>,
    /// Only include runs in this repository.
    #[arg(long, value_name = "PATH")]
    repo: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
    /// Write a self-contained HTML dashboard and print its path
    /// (default: `dashboard.html` next to the local history file).
    #[arg(long, value_name = "PATH", conflicts_with = "format")]
    html: Option<Option<PathBuf>>,
    /// Open the generated dashboard in the default browser.
    #[arg(long, requires = "html")]
    open: bool,
    /// Delete all local history.
    #[arg(long, conflicts_with_all = ["days", "repo", "format", "html"])]
    reset: bool,
}

pub fn run_stats(args: &StatsArgs) -> Result<(), String> {
    let history = history_path();
    let describe = |action: &str, path: &Path, err: io::Error| {
        format!("could not {action} {}: {err}", path.display())
    };

    if args.reset {
        let existed = reset_history(&history).map_err(|e| describe("clear", &history, e))?;
        if existed {
            println!("Cleared local history: {}", history.display());
        } else {
            println!("No local history to clear.");
        }
        return Ok(());
    }

    let records = read_history(&history).map_err(|e| describe("read", &history, e))?;
    let now = now_unix();
    let summary = summarize(records, args.days, args.repo.as_deref().map(repo_key), now);

    if let Some(target) = &args.html {
        let target = target
            .clone()
            .unwrap_or_else(|| history.with_file_name("dashboard.html"));
        let target = std::path::absolute(&target).unwrap_or(target);
        target
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&target, dashboard::render(&summary, now)))
            .map_err(|e| describe("write", &target, e))?;
        println!("{}", target.display());
        if args.open
            && let Err(err) = open_in_browser(&target)
        {
            eprintln!("warning: could not open a browser: {err}");
        }
        return Ok(());
    }

    match args.format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&summary).unwrap()),
        OutputFormat::Text => print!("{}", render_text(&summary)),
    }
    Ok(())
}

fn open_in_browser(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        // The path travels in a quoted variable so `&` or `%` in a folder name is never
        // parsed by cmd. The empty first argument is the window title `start` expects.
        let mut cmd = Command::new("cmd");
        cmd.raw_arg(r#"/D /C start "" "%CODECHISEL_DASHBOARD%""#)
            .env("CODECHISEL_DASHBOARD", path);
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut cmd = Command::new(opener);
        cmd.arg(path);
        cmd
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

fn render_text(s: &StatsSummary) -> String {
    let mut out = String::new();
    let _ = write_text(&mut out, s);
    out
}

fn write_text(out: &mut String, s: &StatsSummary) -> std::fmt::Result {
    let t = &s.totals;
    writeln!(
        out,
        "codechisel stats | {} | {} | {}",
        period(s),
        s.repo
            .as_deref()
            .map_or_else(|| "all repos".to_string(), printable),
        count(t.runs, "clean run")
    )?;
    if t.runs == 0 {
        return writeln!(
            out,
            "\nNo cleanups recorded here yet. Run `codechisel clean --apply` to clean your current diff."
        );
    }

    writeln!(out, "\nImpact")?;
    writeln!(out, "  Safe edits applied    {}", t.total_edits)?;
    writeln!(
        out,
        "  Net lines removed     {} lines ({} removed, {} added)",
        line_change(t.net_lines_saved),
        t.lines_removed,
        t.lines_added
    )?;
    writeln!(
        out,
        "  Bytes saved           {}",
        human_bytes(t.bytes_saved)
    )?;
    writeln!(
        out,
        "  Files cleaned         {} (counted once per run)",
        t.files_modified
    )?;
    writeln!(out, "  Repos touched         {}", s.repos_touched)?;

    writeln!(out, "\nSafety")?;
    writeln!(out, "  --verify runs passed  {}", s.verify_runs_passed)?;
    writeln!(out, "  Auto-rollbacks        {}", s.auto_rollbacks)?;
    if s.incomplete_rollbacks > 0 {
        writeln!(out, "  Incomplete rollbacks  {}", s.incomplete_rollbacks)?;
    }
    writeln!(out, "  Files safely skipped  {}", t.files_skipped)?;

    let rules = ranked_rules(s);
    if let Some(&(_, max)) = rules.first() {
        writeln!(out, "\nTop rules")?;
        let top = &rules[..rules.len().min(TOP_ROWS)];
        let names: Vec<String> = top.iter().map(|(rule, _)| printable(rule)).collect();
        let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
        for (name, (_, n)) in names.iter().zip(top) {
            let filled = (*n as u128 * BAR_WIDTH as u128 / max as u128) as usize;
            writeln!(
                out,
                "  {name:<width$}  {:<BAR_WIDTH$}  {n}",
                "#".repeat(filled.max(1))
            )?;
        }
    }

    writeln!(out, "\nTop repos")?;
    for r in s.repos.iter().take(TOP_ROWS) {
        writeln!(
            out,
            "  {} | {} | {} | {} lines",
            printable(&r.repo_root),
            count(r.totals.runs, "run"),
            count(r.totals.total_edits, "edit"),
            line_change(r.totals.net_lines_saved)
        )?;
    }

    writeln!(out, "\nRecent runs (UTC)")?;
    for r in s.recent_runs.iter().take(RECENT_ROWS) {
        writeln!(
            out,
            "  {} | {} | {} | {} | {} | {} lines | {}",
            format_utc(r.timestamp_unix),
            source_label(r.source),
            printable(&r.repo_root),
            count(r.files_modified, "file"),
            count(r.total_edits, "edit"),
            line_change(r.net_lines_saved),
            Outcome::of(r).label()
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    NotVerified,
    Verified,
    RolledBack,
    RollbackIncomplete,
}

impl Outcome {
    pub fn of(r: &HistoryRecord) -> Self {
        match (r.rolled_back, r.verify_passed) {
            (true, _) => Self::RolledBack,
            (false, Some(true)) => Self::Verified,
            (false, Some(false)) => Self::RollbackIncomplete,
            (false, None) => Self::NotVerified,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NotVerified => "no --verify",
            Self::Verified => "verified",
            Self::RolledBack => "rolled back",
            Self::RollbackIncomplete => "rollback incomplete",
        }
    }
}

pub fn source_label(source: RunSource) -> &'static str {
    match source {
        RunSource::Cli => "CLI",
        RunSource::Mcp => "MCP",
    }
}

pub fn period(s: &StatsSummary) -> String {
    match s.days {
        None => "all time".to_string(),
        Some(1) => "last day".to_string(),
        Some(n) => format!("last {n} days"),
    }
}

pub fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// Non-zero rules, most edits first.
pub fn ranked_rules(s: &StatsSummary) -> Vec<(&str, usize)> {
    let mut rules: Vec<_> = s
        .rule_counts
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(rule, n)| (rule.as_str(), *n))
        .collect();
    rules.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    rules
}

/// Signed change in line count: saving 12 lines reads `-12`.
pub fn line_change(net_saved: i64) -> String {
    match net_saved {
        0 => "0".to_string(),
        n if n > 0 => format!("-{n}"),
        n => format!("+{}", n.unsigned_abs()),
    }
}

pub fn human_bytes(bytes: i64) -> String {
    let sign = if bytes < 0 { "-" } else { "" };
    let abs = bytes.unsigned_abs();
    match abs {
        0..1_024 => format!("{sign}{abs} B"),
        1_024..1_048_576 => format!("{sign}{:.1} KB", abs as f64 / 1_024.0),
        _ => format!("{sign}{:.1} MB", abs as f64 / 1_048_576.0),
    }
}

/// `YYYY-MM-DD HH:MM` in UTC, using the standard days-to-civil conversion.
pub fn format_utc(unix: u64) -> String {
    let (days, secs) = (unix / 86_400, unix % 86_400);
    let z = days + 719_468; // Days since 0000-03-01.
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = era * 400 + yoe + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        secs / 3_600,
        secs % 3_600 / 60
    )
}

/// Keeps escape sequences in a folder name from reaching the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_dates_bytes_and_line_changes_exactly() {
        for (unix, expected) in [
            (0, "1970-01-01 00:00"),
            (951_782_399, "2000-02-28 23:59"),
            (951_782_400, "2000-02-29 00:00"),
            (1_709_251_200, "2024-03-01 00:00"),
            (1_798_761_599, "2026-12-31 23:59"),
            (4_107_542_400, "2100-03-01 00:00"),
        ] {
            assert_eq!(format_utc(unix), expected);
        }
        format_utc(u64::MAX);

        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1_023), "1023 B");
        assert_eq!(human_bytes(1_536), "1.5 KB");
        assert_eq!(human_bytes(-2_097_152), "-2.0 MB");
        human_bytes(i64::MIN);

        assert_eq!(line_change(12), "-12");
        assert_eq!(line_change(0), "0");
        assert_eq!(line_change(-3), "+3");
    }

    #[test]
    fn terminal_text_drops_control_characters() {
        assert_eq!(printable("a\u{1b}[31m\nb"), "a?[31m?b");
    }
}
