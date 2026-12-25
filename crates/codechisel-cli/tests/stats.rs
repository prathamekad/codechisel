use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

// Cleaning drops the banner and the narration line, and turns the 5-line boolean
// if/else into one line: 7 lines removed, 1 added.
const SLOP: &str = "// ==========\nexport function big(n: number): boolean {\n  // Check if n is at least 10\n  if (n >= 10) {\n    return true;\n  } else {\n    return false;\n  }\n}\n";
const CLEANED: &str = "export function big(n: number): boolean {\n  return n >= 10;\n}\n";

struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "codechisel-stats-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn history(&self) -> PathBuf {
        self.dir.join("cache/history.jsonl")
    }

    fn repo(&self, name: &str) -> PathBuf {
        let repo = self.dir.join(name);
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("a.ts"), SLOP).unwrap();
        repo
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_codechisel"));
        cmd.env("CODECHISEL_HISTORY_PATH", self.history());
        cmd
    }

    fn clean(&self, repo: &Path, extra: &[&str]) -> Output {
        self.command()
            .args(["clean", "--all", "--format", "json", "--root"])
            .arg(repo)
            .args(extra)
            .output()
            .unwrap()
    }

    fn stats(&self, args: &[&str]) -> String {
        let out = self.command().arg("stats").args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn stats_json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.stats(&[args, &["--format", "json"]].concat())).unwrap()
    }

    fn records(&self) -> Vec<Value> {
        fs::read_to_string(self.history())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn write_history(&self, lines: &[String]) {
        fs::create_dir_all(self.history().parent().unwrap()).unwrap();
        fs::write(self.history(), lines.join("\n") + "\n").unwrap();
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn parse(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap()
}

fn expected_rules() -> Value {
    json!({"comment/divider-banner": 1, "comment/narration": 1, "expr/redundant-bool": 1})
}

fn assert_exact_impact(v: &Value) {
    assert_eq!(v["rule_counts"], expected_rules(), "{v}");
    assert_eq!(v["lines_removed"], 7, "{v}");
    assert_eq!(v["lines_added"], 1, "{v}");
    assert_eq!(v["net_lines_saved"], 6, "{v}");
    assert_eq!(v["bytes_saved"], SLOP.len() - CLEANED.len(), "{v}");
}

fn line(timestamp: u64, repo: &str) -> String {
    json!({
        "timestamp_unix": timestamp, "source": "cli", "repo_root": repo,
        "files_modified": 1, "files_skipped": 0, "total_edits": 2,
        "lines_removed": 3, "lines_added": 1, "net_lines_saved": 2, "bytes_saved": 2048,
        "rule_counts": {"comment/narration": 2}, "verify_passed": null, "rolled_back": false
    })
    .to_string()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn applied_clean_reports_and_records_exact_impact_but_dry_run_records_nothing() {
    let sb = Sandbox::new("exact");
    let repo = sb.repo("app");
    fs::write(repo.join("bad.ts"), "function ( {{{\n").unwrap();

    let dry = parse(&sb.clean(&repo, &[]));
    assert_eq!(dry["dry_run"], true);
    assert_exact_impact(&dry);
    assert!(!sb.history().exists(), "dry runs must not be recorded");

    let applied = parse(&sb.clean(&repo, &["--apply", "--verify", "exit 0"]));
    assert_eq!(fs::read_to_string(repo.join("a.ts")).unwrap(), CLEANED);
    assert_exact_impact(&applied);
    assert_exact_impact(&applied["files"][0]);
    assert_eq!(applied["total_edits"], 3);

    // A second run finds nothing to change, so it is not a cleanup.
    sb.clean(&repo, &["--apply"]);
    let records = sb.records();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_exact_impact(r);
    assert_eq!(r["source"], "cli");
    assert_eq!(r["files_modified"], 1);
    assert_eq!(r["files_skipped"], 1);
    assert_eq!(r["total_edits"], 3);
    assert_eq!(r["verify_passed"], true);
    assert_eq!(r["rolled_back"], false);
    assert!(now().abs_diff(r["timestamp_unix"].as_u64().unwrap()) < 60);
    let root = r["repo_root"].as_str().unwrap();
    assert!(
        root.ends_with("app") && !root.starts_with(r"\\?\"),
        "{root}"
    );
}

#[test]
fn rollback_is_recorded_with_zero_impact() {
    let sb = Sandbox::new("rollback");
    let repo = sb.repo("app");
    let out = sb.clean(&repo, &["--apply", "--verify", "exit 1"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read_to_string(repo.join("a.ts")).unwrap(), SLOP);

    let records = sb.records();
    assert_eq!(records.len(), 1);
    let report = parse(&out);
    for v in [&report, &records[0]] {
        assert_eq!(v["rolled_back"], true);
        for key in [
            "files_modified",
            "total_edits",
            "lines_removed",
            "lines_added",
            "net_lines_saved",
            "bytes_saved",
        ] {
            assert_eq!(v[key], 0, "{key}: {v}");
        }
        assert_eq!(v["rule_counts"], json!({}));
    }
    assert_eq!(report["files"][0]["net_lines_saved"], 0);
    assert_eq!(records[0]["verify_passed"], false);

    let stats = sb.stats_json(&[]);
    assert_eq!(stats["auto_rollbacks"], 1);
    assert_eq!(stats["repos_touched"], 0);
    assert!(sb.stats(&[]).contains("rolled back"));
    sb.stats(&["--html"]);
}

#[test]
fn partial_rollback_counts_only_files_still_holding_our_output() {
    let sb = Sandbox::new("partial");
    let repo = sb.repo("app");
    fs::write(repo.join("b.ts"), SLOP).unwrap();
    // b.ts is rewritten during verification, so its remaining impact is unknowable.
    let out = sb.clean(
        &repo,
        &[
            "--apply",
            "--verify",
            "echo let userEdit = 42;> b.ts&& exit 1",
        ],
    );
    let report = parse(&out);
    assert_eq!(report["rolled_back"], false, "{report}");
    assert_eq!(report["files_modified"], 1);
    assert_eq!(report["total_edits"], 0);
    assert_eq!(report["bytes_saved"], 0);
    assert_eq!(fs::read_to_string(repo.join("a.ts")).unwrap(), SLOP);

    let stats = sb.stats_json(&[]);
    assert_eq!(stats["incomplete_rollbacks"], 1);
    assert_eq!(stats["auto_rollbacks"], 0);
}

#[test]
fn mcp_records_applied_runs_only() {
    let sb = Sandbox::new("mcp");
    let repo = sb.repo("app");
    let call = |id: u32, dry_run: bool| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name":"clean_safe","arguments":{"scope":"all","dry_run":dry_run}}})
        .to_string()
    };
    let mcp = |input: String| {
        let mut child = sb
            .command()
            .args(["mcp", "--root"])
            .arg(&repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{input}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        parse(&out)
    };

    mcp(call(1, true));
    assert!(!sb.history().exists());
    let reply = mcp(call(2, false));
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert_exact_impact(&serde_json::from_str(text).unwrap());

    let records = sb.records();
    assert_eq!(records.len(), 1);
    assert_exact_impact(&records[0]);
    assert_eq!(records[0]["source"], "mcp");
    assert_eq!(records[0]["verify_passed"], Value::Null);
}

#[test]
fn unwritable_history_never_fails_a_cleanup() {
    let sb = Sandbox::new("failopen");
    let repo = sb.repo("app");
    // The history's parent is a file, so neither the directory nor the log can exist.
    fs::write(sb.dir.join("cache"), "in the way").unwrap();
    let out = sb.clean(&repo, &["--apply"]);
    assert!(out.status.success());
    assert_exact_impact(&parse(&out));
    assert_eq!(fs::read_to_string(repo.join("a.ts")).unwrap(), CLEANED);
}

#[test]
fn days_repo_and_damaged_lines_filter_the_summary() {
    let sb = Sandbox::new("filters");
    let repo = sb.repo("app");
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(git.success());
    fs::create_dir_all(repo.join("src/deep")).unwrap();
    sb.clean(&repo, &["--apply"]);
    let recorded = fs::read_to_string(sb.history()).unwrap();

    let old = line(now() - 10 * 86_400, "/elsewhere/old");
    sb.write_history(&[
        old,
        "{\"timestamp_unix\": 12".into(),
        "not json".into(),
        recorded.trim().into(),
    ]);

    let all = sb.stats_json(&[]);
    assert_eq!((&all["runs"], &all["total_edits"]), (&json!(2), &json!(5)));
    assert_eq!(all["rule_counts"]["comment/narration"], 3);
    assert_eq!(all["repos"].as_array().unwrap().len(), 2);

    let week = sb.stats_json(&["--days", "7"]);
    assert_eq!(week["runs"], 1);
    assert_exact_impact(&week);
    assert_eq!(sb.stats_json(&["--days", "30"])["runs"], 2);

    // A subdirectory resolves to the worktree root the run was recorded under.
    let sub = repo.join("src/deep");
    let by_repo = sb.stats_json(&["--repo", sub.to_str().unwrap()]);
    assert_eq!(by_repo["runs"], 1);
    assert_exact_impact(&by_repo);
    let other = sb.dir.to_str().unwrap();
    assert_eq!(sb.stats_json(&["--repo", other])["runs"], 0);

    let text = sb.stats(&[]);
    for expected in ["all time", "2 clean runs", "-8 lines", "2.1 KB", "####"] {
        assert!(text.contains(expected), "missing {expected}:\n{text}");
    }
}

#[test]
fn empty_state_and_reset() {
    let sb = Sandbox::new("reset");
    assert!(sb.stats(&[]).contains("codechisel clean --apply"));
    assert!(sb.stats(&["--reset"]).contains("No local history"));

    sb.write_history(&[line(now(), "/r")]);
    assert_eq!(sb.stats_json(&[])["runs"], 1);
    assert!(sb.stats(&["--reset"]).contains("Cleared"));
    assert!(!sb.history().exists());
    assert_eq!(sb.stats_json(&[])["runs"], 0);

    // Reset clears everything, so a filter next to it must not look honoured.
    for args in [
        &["stats", "--reset", "--days", "7"][..],
        &["stats", "--open"],
        &["stats", "--days", "0"],
    ] {
        let out = sb.command().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn html_dashboard_is_self_contained_and_escapes_paths() {
    let sb = Sandbox::new("html");
    let evil = "/tmp/<script>alert(1)</script>\"&'";
    sb.write_history(&[line(now(), evil)]);

    let default = sb.stats(&["--html"]);
    let default = Path::new(default.trim());
    assert_eq!(default.file_name().unwrap(), "dashboard.html");
    assert_eq!(
        default.parent().unwrap(),
        std::path::absolute(sb.history()).unwrap().parent().unwrap()
    );

    let custom = sb.dir.join("reports/impact.html");
    sb.stats(&["--html", custom.to_str().unwrap()]);
    let html = fs::read_to_string(&custom).unwrap();
    for heading in [
        "Safe edits applied",
        "Net lines removed",
        "Bytes saved",
        "Safety record",
        "Edits by rule",
        "Impact by repository",
        "Recent cleanups",
    ] {
        assert!(html.contains(heading), "missing {heading}");
    }
    assert!(html.contains("2.0 KB") && html.contains("100.0%"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;&quot;&amp;&#39;"));
    for forbidden in ["<script", "http://", "https://", "<link", "@import", "url("] {
        assert!(!html.contains(forbidden), "found {forbidden}");
    }
}
