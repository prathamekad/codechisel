//! Renders the offline HTML dashboard. Every dynamic string goes through `escape`.

use crate::stats::{
    Outcome, count, format_utc, human_bytes, line_change, period, ranked_rules, source_label,
};
use codechisel_core::history::StatsSummary;
use std::fmt::{self, Write};

const STYLE: &str = include_str!("dashboard.css");

pub fn render(s: &StatsSummary, now: u64) -> String {
    let mut out = String::new();
    let _ = write_page(&mut out, s, now);
    out
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn write_page(out: &mut String, s: &StatsSummary, now: u64) -> fmt::Result {
    let scope = s.repo.as_deref().unwrap_or("all repositories");
    // The policy blocks scripts and every network load even if escaping ever regressed.
    write!(
        out,
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>CodeChisel impact</title>
<style>
{STYLE}</style>
</head>
<body>
<header>
<h1>CodeChisel impact</h1>
<p>{} in {}. {} recorded. Generated {} UTC from local history.</p>
</header>
<main>
"#,
        capitalize(&period(s)),
        escape(scope),
        count(s.totals.runs, "clean run"),
        format_utc(now)
    )?;

    if s.totals.runs == 0 {
        out.push_str(
            "<section class=\"empty\"><h2>No cleanups recorded here yet</h2>\
             <p>Run <code>codechisel clean --apply</code> to clean your current diff, \
             then generate this page again.</p></section>\n",
        );
    } else {
        write_kpis(out, s)?;
        write_rules(out, s)?;
        write_repos(out, s)?;
        write_recent(out, s)?;
    }
    out.push_str("</main>\n</body>\n</html>\n");
    Ok(())
}

fn write_kpis(out: &mut String, s: &StatsSummary) -> fmt::Result {
    let t = &s.totals;
    let mut safety = format!(
        "{}, {} skipped",
        count(s.auto_rollbacks, "auto-rollback"),
        count(t.files_skipped, "file")
    );
    if s.incomplete_rollbacks > 0 {
        write!(
            safety,
            ", {}",
            count(s.incomplete_rollbacks, "incomplete rollback")
        )?;
    }
    let passes = if s.verify_runs_passed == 1 {
        "verify pass"
    } else {
        "verify passes"
    };
    let cards = [
        (
            "Safe edits applied",
            t.total_edits.to_string(),
            "",
            format!(
                "{} cleaned across {}",
                count(t.files_modified, "file"),
                count(s.repos_touched, "repo")
            ),
        ),
        (
            "Net lines removed",
            line_change(t.net_lines_saved),
            "lines",
            format!("{} removed, {} added", t.lines_removed, t.lines_added),
        ),
        (
            "Bytes saved",
            human_bytes(t.bytes_saved),
            "",
            format!("{} bytes exactly", t.bytes_saved),
        ),
        (
            "Safety record",
            s.verify_runs_passed.to_string(),
            passes,
            safety,
        ),
    ];
    out.push_str("<dl class=\"kpis\">\n");
    for (label, value, unit, detail) in cards {
        writeln!(
            out,
            "<div><dt>{label}</dt><dd><strong>{value}</strong> {unit}</dd><dd class=\"dim\">{detail}</dd></div>"
        )?;
    }
    out.push_str("</dl>\n");
    Ok(())
}

fn write_rules(out: &mut String, s: &StatsSummary) -> fmt::Result {
    let rules = ranked_rules(s);
    out.push_str("<section>\n<h2>Edits by rule</h2>\n");
    let Some(&(_, max)) = rules.first() else {
        out.push_str("<p class=\"dim\">No edits stayed applied in this period.</p>\n</section>\n");
        return Ok(());
    };
    let total: f64 = rules.iter().map(|&(_, n)| n as f64).sum();
    out.push_str(
        "<table class=\"rules\">\n<thead><tr><th>Rule</th><th class=\"bar\"></th>\
         <th class=\"n\">Edits</th><th class=\"n\">Share</th></tr></thead>\n<tbody>\n",
    );
    for (rule, n) in rules {
        writeln!(
            out,
            "<tr><td><code>{}</code></td><td class=\"bar\"><i style=\"width:{:.2}%\"></i></td><td class=\"n\">{n}</td><td class=\"n dim\">{:.1}%</td></tr>",
            escape(rule),
            n as f64 * 100.0 / max as f64,
            n as f64 * 100.0 / total
        )?;
    }
    out.push_str("</tbody>\n</table>\n</section>\n");
    Ok(())
}

fn write_repos(out: &mut String, s: &StatsSummary) -> fmt::Result {
    out.push_str(
        "<section>\n<h2>Impact by repository</h2>\n<div class=\"scroll\"><table>\n\
         <thead><tr><th>Repository</th><th class=\"n\">Runs</th><th class=\"n\">Files cleaned</th>\
         <th class=\"n\">Edits</th><th class=\"n\">Net lines</th><th class=\"n\">Bytes saved</th></tr></thead>\n<tbody>\n",
    );
    for r in &s.repos {
        let t = &r.totals;
        writeln!(
            out,
            "<tr><td>{}<span class=\"path\">{}</span></td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td></tr>",
            escape(repo_name(&r.repo_root)),
            escape(&r.repo_root),
            t.runs,
            t.files_modified,
            t.total_edits,
            line_change(t.net_lines_saved),
            human_bytes(t.bytes_saved)
        )?;
    }
    out.push_str("</tbody>\n</table></div>\n</section>\n");
    Ok(())
}

fn write_recent(out: &mut String, s: &StatsSummary) -> fmt::Result {
    out.push_str("<section>\n<h2>Recent cleanups</h2>\n");
    if s.totals.runs > s.recent_runs.len() {
        writeln!(
            out,
            "<p class=\"dim\">Latest {} of {} runs.</p>",
            s.recent_runs.len(),
            s.totals.runs
        )?;
    }
    out.push_str(
        "<div class=\"scroll\"><table>\n<thead><tr><th>Time (UTC)</th><th>Source</th><th>Repository</th>\
         <th class=\"n\">Files</th><th class=\"n\">Edits</th><th class=\"n\">Net lines</th><th>Result</th></tr></thead>\n<tbody>\n",
    );
    for r in &s.recent_runs {
        let outcome = Outcome::of(r);
        let class = match outcome {
            Outcome::NotVerified => "badge",
            Outcome::Verified => "badge ok",
            Outcome::RolledBack => "badge warn",
            Outcome::RollbackIncomplete => "badge bad",
        };
        writeln!(
            out,
            "<tr><td class=\"time\">{}</td><td>{}</td><td title=\"{}\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td><span class=\"{class}\">{}</span></td></tr>",
            format_utc(r.timestamp_unix),
            source_label(r.source),
            escape(&r.repo_root),
            escape(repo_name(&r.repo_root)),
            r.files_modified,
            r.total_edits,
            line_change(r.net_lines_saved),
            outcome.label()
        )?;
    }
    out.push_str("</tbody>\n</table></div>\n</section>\n");
    Ok(())
}

fn repo_name(root: &str) -> &str {
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    root.trim_end_matches(separators)
        .rsplit(separators)
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(root)
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_ascii_uppercase())
        .into_iter()
        .chain(chars)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use codechisel_core::history::{HistoryRecord, RunSource, summarize};
    use std::collections::BTreeMap;

    #[test]
    fn hostile_paths_and_rule_ids_are_escaped_everywhere() {
        let payload = r#"/x/"><script>alert('1')</script>&"#;
        let record = HistoryRecord {
            timestamp_unix: 1,
            source: RunSource::Mcp,
            repo_root: payload.to_string(),
            files_modified: 1,
            files_skipped: 0,
            total_edits: 1,
            lines_removed: 1,
            lines_added: 0,
            net_lines_saved: 1,
            bytes_saved: 1,
            rule_counts: BTreeMap::from([(payload.to_string(), 1)]),
            verify_passed: Some(true),
            rolled_back: false,
        };
        let html = render(
            &summarize(vec![record], None, Some(payload.to_string()), 2),
            2,
        );
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("alert('1')"), "{html}");
        let safe = "/x/&quot;&gt;&lt;script&gt;alert(&#39;1&#39;)&lt;/script&gt;&amp;";
        // Header scope, rule row, repository path, and recent-run tooltip.
        assert_eq!(html.matches(safe).count(), 4, "{html}");
    }

    #[test]
    fn repo_names_fall_back_to_the_full_path() {
        assert_eq!(repo_name("/home/me/app"), "app");
        assert_eq!(repo_name("/"), "/");
        #[cfg(windows)]
        assert_eq!(repo_name(r"C:\Projects\app"), "app");
    }
}
