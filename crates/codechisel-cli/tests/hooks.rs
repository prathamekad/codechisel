use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const BANNER: &str = "// ==========\nexport const x = 1;\n";

struct Workspace(PathBuf);

impl Workspace {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("codechisel {label} {}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("work tree");
        fs::create_dir_all(&repo).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        fs::write(repo.join("a.ts"), BANNER).unwrap();
        Self(root)
    }

    fn repo(&self) -> PathBuf {
        self.0.join("work tree")
    }

    fn antigravity(&self, id: &str) -> Value {
        json!({"cwd": self.repo(), "artifactDirectoryPath": self.0, "conversationId": id})
    }

    fn run(&self, args: &[&str], payload: &Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_codechisel"))
            .current_dir(&self.0)
            .env("LOCALAPPDATA", &self.0)
            .env("XDG_CACHE_HOME", &self.0)
            .env("GIT_TRACE2_EVENT", self.0.join("git-trace"))
            .arg("hook")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if !payload.is_null() {
            writeln!(child.stdin.take().unwrap(), "{payload}").unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout.iter().filter(|&&b| b == b'\n').count(), 1);
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn stop(&self, payload: &Value) -> Value {
        self.run(&["stop"], payload)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn claude_session_without_artifacts_blocks_only_once() {
    let w = Workspace::new("claude");
    let payload = json!({"session_id":"s1", "cwd":w.repo(), "hook_event_name":"Stop", "stop_hook_active":false});
    let run = || w.run(&["stop", "--format", "claude-code"], &payload);
    assert_eq!(run()["decision"], "block");
    for _ in 0..3 {
        assert_eq!(run(), json!({}));
    }
    let cache = w.0.join("codechisel/hooks");
    let file = fs::read_dir(cache).unwrap().next().unwrap().unwrap().path();
    let state: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(state["sessionId"], "s1");
    assert_eq!(
        state["seen"].as_object().unwrap().values().next(),
        Some(&json!(1))
    );
}

#[test]
fn only_hook_parse_errors_fail_open() {
    let w = Workspace::new("args");
    for args in [
        &["--format", "invalid"][..],
        &["stop", "--format", "invalid"],
        &["bad"],
    ] {
        assert_eq!(w.run(args, &Value::Null), json!({}));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_codechisel"))
        .args(["scan", "--format", "invalid"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    for args in [&["hook", "--help"][..], &["hook", "stop", "--help"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_codechisel"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage:"), "{stdout}");
    }
}

#[test]
fn baseline_is_per_prompt_not_per_invocation() {
    let w = Workspace::new("turn");
    let mut ag = w.antigravity("a");
    ag["invocationNum"] = json!(0);
    assert_eq!(w.run(&["baseline"], &ag), json!({}));
    assert_eq!(w.stop(&ag), json!({}));
    let mut cc = json!({"session_id":"b", "cwd": w.repo(), "hook_event_name":"UserPromptSubmit"});
    assert_eq!(
        w.run(&["baseline", "--format", "claude-code"], &cc),
        json!({})
    );
    cc["hook_event_name"] = json!("Stop");
    let claude_stop = || w.run(&["stop", "--format", "claude-code"], &cc);
    assert_eq!(claude_stop(), json!({}));
    fs::write(w.repo().join("new.ts"), BANNER).unwrap();
    // Positive control: real Git invocation writes this trace. Mid-turn
    // baseline must not even run workspace discovery.
    let trace = w.0.join("git-trace");
    assert!(fs::metadata(&trace).unwrap().len() > 0);
    fs::remove_file(&trace).unwrap();
    ag["invocationNum"] = json!(1);
    assert_eq!(w.run(&["baseline"], &ag), json!({}));
    assert!(!trace.exists());
    for (result, decision) in [(w.stop(&ag), "continue"), (claude_stop(), "block")] {
        assert_eq!(result["decision"], decision);
        let reason = result["reason"].as_str().unwrap();
        assert!(reason.contains("new.ts") && !reason.contains("a.ts"));
    }
}

#[test]
fn interleaved_sessions_have_independent_files_and_fail_open_on_io_errors() {
    let w = Workspace::new("interleave");
    let a = w.antigravity("one/../../two");
    let b = w.antigravity("two");
    assert_eq!(w.stop(&a)["decision"], "continue");
    assert_eq!(w.stop(&b)["decision"], "continue");
    assert_eq!(w.stop(&a), json!({}));
    assert_eq!(w.stop(&b), json!({}));
    let scratch = w.0.join("scratch");
    let files: Vec<_> = fs::read_dir(&scratch)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 2);
    for file in files {
        let name = file.file_name().unwrap().to_str().unwrap();
        let hash = name
            .strip_prefix(".codechisel_hook_")
            .unwrap()
            .strip_suffix(".json")
            .unwrap();
        assert_eq!(hash.len(), 16);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
        fs::write(file, "{").unwrap();
    }
    assert_eq!(w.stop(&a), json!({}));
    fs::remove_dir_all(&scratch).unwrap();
    fs::write(scratch, "not a directory").unwrap();
    assert_eq!(w.stop(&b), json!({}));
    assert_eq!(w.stop(&json!({"cwd":w.repo()})), json!({}));
}

#[test]
fn counts_shrink_without_repeating_kept_or_shifted_findings() {
    let w = Workspace::new("counts");
    let p = w.antigravity("counts");
    let file = w.repo().join("a.ts");
    let two = format!("{BANNER}// ==========\nexport const y = 2;\n");
    fs::write(&file, &two).unwrap();
    assert_eq!(
        w.stop(&p)["reason"]
            .as_str()
            .unwrap()
            .matches("[SAFE-FIX]")
            .count(),
        2
    );
    for src in [BANNER.to_owned(), format!("\n\n{BANNER}")] {
        fs::write(&file, src).unwrap();
        assert_eq!(w.stop(&p), json!({}));
    }
    fs::write(&file, &two).unwrap();
    assert_eq!(
        w.stop(&p)["reason"]
            .as_str()
            .unwrap()
            .matches("[SAFE-FIX]")
            .count(),
        1
    );
    fs::remove_file(&file).unwrap();
    assert_eq!(w.stop(&p), json!({}));
    fs::write(file, BANNER).unwrap();
    assert_eq!(w.stop(&p)["decision"], "continue");
}

#[test]
fn skipped_files_retain_history_while_other_files_update() {
    let w = Workspace::new("skipped");
    let p = w.antigravity("skip");
    assert_eq!(w.stop(&p)["decision"], "continue");
    for broken in [&b"function f( {"[..], &[0xff]] {
        fs::write(w.repo().join("a.ts"), broken).unwrap();
        assert_eq!(w.stop(&p), json!({}));
        assert_eq!(w.run(&["baseline"], &p), json!({}));
        fs::write(w.repo().join("b.ts"), BANNER).unwrap();
        assert_eq!(w.stop(&p)["decision"], "continue");
        fs::remove_file(w.repo().join("b.ts")).unwrap();
        fs::write(w.repo().join("a.ts"), BANNER).unwrap();
        assert_eq!(w.stop(&p), json!({}));
    }
}

#[test]
fn workspace_fallback_decodes_file_uris_and_prefers_git() {
    let w = Workspace::new("uri");
    let path = w
        .repo()
        .to_str()
        .unwrap()
        .replace('\\', "/")
        .replace(' ', "%20");
    let uri = format!("file:///{}", path.trim_start_matches('/'));
    let mut p = w.antigravity("uri");
    p["cwd"] = json!(w.0);
    p["workspacePaths"] = json!([null, "~", "file:///%zz", w.0, uri]);
    assert_eq!(w.stop(&p)["decision"], "continue");
    p["cwd"] = json!("~/missing");
    p["conversationId"] = json!("tilde");
    assert_eq!(w.stop(&p)["decision"], "continue");
    p["cwd"] = json!(uri);
    p["workspacePaths"] = json!([]);
    p["conversationId"] = json!("first");
    assert_eq!(w.stop(&p)["decision"], "continue");
}

#[test]
fn background_tasks_do_not_consume_findings() {
    let w = Workspace::new("background");
    for key in ["background_tasks", "backgroundTasks"] {
        let mut p = w.antigravity(key);
        for busy in [json!([{"id":"x"}]), json!(true)] {
            p[key] = busy;
            assert_eq!(w.stop(&p), json!({}));
        }
        p[key] = json!([]);
        assert_eq!(w.stop(&p)["decision"], "continue");
    }
}

#[test]
fn diagnostics_are_visible_to_scan_but_never_interrupt_stop() {
    let w = Workspace::new("diagnostics");
    fs::write(
        w.repo().join("utils.ts"),
        "export function formatDate(date: Date) { return date.toISOString(); }\n",
    )
    .unwrap();
    fs::write(w.repo().join("a.ts"), "/** Formats a date. */\nexport function formatDate(date: Date) {\n  try { return date.toString(); } catch (err) { throw err; }\n}\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_codechisel"))
        .arg("scan")
        .current_dir(w.repo())
        .output()
        .unwrap();
    let scan = String::from_utf8(out.stdout).unwrap();
    for rule in [
        "control/noop-try-catch",
        "docs/parroting-docstring",
        "duplication/reinvented-util",
    ] {
        assert!(scan.contains(rule), "{scan}");
    }
    assert_eq!(w.stop(&w.antigravity("diagnostic")), json!({}));
}

#[test]
fn huge_unicode_literal_and_combined_reason_are_bounded() {
    let w = Workspace::new("limits");
    let source = |n| {
        format!(
            "export function f(x: string) {{ if (x === '{}') {{ return true; }} else {{ return false; }} }}\n",
            "界".repeat(n)
        )
    };
    fs::write(w.repo().join("a.ts"), source(102_400)).unwrap();
    let p = w.antigravity("limits");
    let result = w.stop(&p);
    let reason = result["reason"].as_str().unwrap();
    let message = reason
        .lines()
        .find_map(|line| line.split_once("(expr/redundant-bool) "))
        .unwrap()
        .1;
    assert!(message.ends_with("...") && message.chars().count() == 200);
    for i in 0..9 {
        fs::write(
            w.repo()
                .join(format!("another_long_name_for_this_file_{i}.ts")),
            source(300),
        )
        .unwrap();
    }
    let result = w.stop(&p);
    let reason = result["reason"].as_str().unwrap();
    assert!(reason.chars().count() <= 2_000 && reason.contains("界"));
}

#[test]
fn changing_cwd_within_repo_does_not_retrigger_baseline() {
    let w = Workspace::new("cwd-subdir");
    let pkg = w.repo().join("pkg");
    let sibling = w.repo().join("other");
    fs::create_dir_all(&pkg).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::remove_file(w.repo().join("a.ts")).unwrap();
    fs::write(pkg.join("a.ts"), BANNER).unwrap();

    let payload = |cwd: &std::path::Path, event: &str| json!({"session_id": "s-cwd", "cwd": cwd, "hook_event_name": event});

    assert_eq!(
        w.run(
            &["baseline", "--format", "claude-code"],
            &payload(&w.repo(), "UserPromptSubmit")
        ),
        json!({})
    );
    for dir in [&w.repo(), &pkg, &sibling, &w.repo(), &pkg] {
        assert_eq!(
            w.run(&["stop", "--format", "claude-code"], &payload(dir, "Stop")),
            json!({}),
            "unexpected block from {}",
            dir.display()
        );
    }

    fs::write(pkg.join("b.ts"), BANNER).unwrap();
    let res = w.run(&["stop", "--format", "claude-code"], &payload(&pkg, "Stop"));
    assert_eq!(res["decision"], "block");
    let reason = res["reason"].as_str().unwrap();
    assert!(
        reason.contains("pkg/b.ts") && !reason.contains("a.ts"),
        "{reason}"
    );
}

#[test]
fn separate_worktree_has_isolated_state_for_same_session() {
    let w = Workspace::new("worktree");
    let run_git = |dir: &std::path::Path, args: &[&str]| {
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "core.autocrlf=false",
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                ])
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap()
                .success()
        );
    };
    fs::write(w.repo().join("base.ts"), "export const base = 1;\n").unwrap();
    run_git(&w.repo(), &["add", "base.ts"]);
    run_git(&w.repo(), &["commit", "-qm", "init"]);

    let wt2 = w.0.join("wt2");
    run_git(
        &w.repo(),
        &["worktree", "add", "-q", wt2.to_str().unwrap(), "-b", "wt2"],
    );

    let payload = |cwd: &std::path::Path, event: &str| json!({"session_id": "s-wt", "cwd": cwd, "hook_event_name": event});

    // Baseline main worktree (has existing slop in a.ts).
    assert_eq!(
        w.run(
            &["baseline", "--format", "claude-code"],
            &payload(&w.repo(), "UserPromptSubmit")
        ),
        json!({})
    );

    // Visit clean second worktree, then return to main worktree: neither blocks.
    assert_eq!(
        w.run(&["stop", "--format", "claude-code"], &payload(&wt2, "Stop")),
        json!({})
    );
    assert_eq!(
        w.run(
            &["stop", "--format", "claude-code"],
            &payload(&w.repo(), "Stop")
        ),
        json!({})
    );

    // New slop in second worktree at the same relative path (`a.ts`) IS caught.
    fs::write(wt2.join("a.ts"), BANNER).unwrap();
    let res = w.run(&["stop", "--format", "claude-code"], &payload(&wt2, "Stop"));
    assert_eq!(res["decision"], "block");
    assert!(res["reason"].as_str().unwrap().contains("a.ts"));
}

#[test]
fn broken_config_fails_open_and_valid_config_is_honored() {
    let w = Workspace::new("config");
    let config = w.repo().join(".codechisel.toml");
    fs::write(&config, "[rules\n\"comment/divider-banner\" = ").unwrap();
    for format in ["antigravity", "claude-code"] {
        let payload = w.antigravity(&format!("broken-{format}"));
        assert_eq!(
            w.run(&["baseline", "--format", format], &payload),
            json!({})
        );
        assert_eq!(w.run(&["stop", "--format", format], &payload), json!({}));
    }

    fs::write(&config, "[rules]\n\"comment/divider-banner\" = \"off\"\n").unwrap();
    assert_eq!(w.stop(&w.antigravity("rule-off")), json!({}));

    // The same session reports the banner once the config no longer hides it, so the empty
    // responses above came from the config rather than from a clean diff.
    fs::write(&config, "").unwrap();
    assert_eq!(
        w.stop(&w.antigravity("broken-antigravity"))["decision"],
        "continue"
    );
}
