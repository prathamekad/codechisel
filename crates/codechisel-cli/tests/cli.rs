use codechisel_core::config::ChiselConfig;
use codechisel_core::model::Tier;
use codechisel_core::rules::catalog::KNOWN_RULES;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_codechisel"))
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn cli_scan_json_and_fail_on_findings() {
    let out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            workspace_root().to_str().unwrap(),
            "--format",
            "json",
            "--fail-on-findings",
            "fixtures/ts_slop/sample.ts",
        ])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["files_scanned"], 1);
    assert!(report["safe_fixable"].as_u64().unwrap() >= 5);
}

#[test]
fn cli_negative_controls_exit_zero_with_zero_findings() {
    let out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            workspace_root().to_str().unwrap(),
            "--format",
            "json",
            "--fail-on-findings",
            "fixtures/negative_controls",
        ])
        .output()
        .unwrap();

    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["total_findings"], 0);
}

#[test]
fn cli_mcp_subprocess_handles_real_stdio_session() {
    let mut child = Command::new(bin_path())
        .args(["mcp", "--root", workspace_root().to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"clean_safe","arguments":{"scope":"paths","paths":["fixtures/py_slop/sample.py"],"dry_run":true}}})
        )
        .unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "codechisel");
    let clean_text = lines[1]["result"]["content"][0]["text"].as_str().unwrap();
    let clean_json: Value = serde_json::from_str(clean_text).unwrap();
    assert_eq!(clean_json["dry_run"], true);
    assert_eq!(clean_json["files_modified"], 1);
    assert!(
        clean_json["files"][0]["diff"]
            .as_str()
            .unwrap()
            .contains("return token is not None")
    );
}

#[test]
fn cli_hook_stop_detects_diff_slop_and_deduplicates() {
    let id = std::process::id();
    let repo = std::env::temp_dir().join(format!("codechisel-cli-hook-repo-{id}"));
    let art = std::env::temp_dir().join(format!("codechisel-cli-hook-art-{id}"));
    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&art);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&art).unwrap();

    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
            ])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    };

    git(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.ts"), "export const x = 1;\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    std::fs::write(repo.join("a.ts"), "// ==========\nexport const x = 1;\n").unwrap();

    let payload = json!({
        "cwd": repo.to_str().unwrap(),
        "artifactDirectoryPath": art.to_str().unwrap(),
        "conversationId": "cli-hook-conv",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    })
    .to_string();

    let run_once = || {
        let mut child = Command::new(bin_path())
            .args(["hook", "stop"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    let first = run_once();
    assert_eq!(first["decision"], "continue");
    assert!(
        first["reason"]
            .as_str()
            .unwrap()
            .contains("comment/divider-banner")
    );

    let second = run_once();
    assert_eq!(second, json!({}));

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&art);
}

#[test]
fn cli_explain_lists_all_rules_in_text_and_json() {
    let text_out = Command::new(bin_path()).args(["explain"]).output().unwrap();
    assert!(
        text_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let stdout = String::from_utf8(text_out.stdout).unwrap();
    assert!(stdout.contains("Tier 1 (SAFE-FIX)"));
    assert!(stdout.contains("Tier 2 (DIAGNOSTIC)"));
    assert!(stdout.contains("Run `codechisel explain <rule-id>`"));
    for rule in KNOWN_RULES {
        assert!(
            stdout.contains(rule.id),
            "explain text missing rule {}",
            rule.id
        );
    }

    let json_out = Command::new(bin_path())
        .args(["explain", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let rules: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let arr = rules.as_array().unwrap();
    assert_eq!(arr.len(), KNOWN_RULES.len());
    for (entry, expected) in arr.iter().zip(KNOWN_RULES.iter()) {
        assert_eq!(entry["id"], expected.id);
    }
}

#[test]
fn cli_explain_safe_rule_in_text_and_json() {
    let text_out = Command::new(bin_path())
        .args(["explain", "expr/redundant-bool"])
        .output()
        .unwrap();
    assert!(
        text_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let stdout = String::from_utf8(text_out.stdout).unwrap();
    assert!(stdout.contains("expr/redundant-bool"));
    assert!(stdout.contains("Tier 1 (SAFE-FIX)"));
    assert!(stdout.contains("Safety guards"));
    assert!(stdout.contains("Before:"));
    assert!(stdout.contains("After:"));
    assert!(stdout.contains(".codechisel.toml"));
    assert!(stdout.contains("\"expr/redundant-bool\" = \"off\""));
    assert!(stdout.contains("# \"expr/redundant-bool\" = \"diagnostic\""));
    assert!(stdout.contains("(place on or directly above the line reported by `codechisel scan`)"));
    assert!(stdout.contains("// codechisel-ignore-next-line expr/redundant-bool -- <reason>"));
    assert!(stdout.contains("# codechisel-ignore-next-line expr/redundant-bool -- <reason>"));

    let json_out = Command::new(bin_path())
        .args(["explain", "expr/redundant-bool", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let rule: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(rule["id"], "expr/redundant-bool");
    assert_eq!(rule["tier"], "safe");
    assert!(rule["safety_guards"].as_str().unwrap().len() > 10);
    assert!(rule["example_before"].as_str().unwrap().contains("return"));
    assert!(rule["example_after"].as_str().unwrap().contains("return"));
}

#[test]
fn cli_explain_diagnostic_rule_never_suggests_safe() {
    let out = Command::new(bin_path())
        .args(["explain", "complexity/deep-nesting"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Tier 2 (DIAGNOSTIC)"));
    assert!(stdout.contains("\"complexity/deep-nesting\" = \"off\""));
    let toml_section = stdout
        .split("Configure in .codechisel.toml")
        .nth(1)
        .unwrap()
        .split("Suppress inline")
        .next()
        .unwrap();
    assert!(
        !toml_section.contains("\"safe\""),
        "Tier 2 rule must not suggest \"safe\": {toml_section}"
    );
}

#[test]
fn cli_explain_config_snippet_can_be_pasted_as_is() {
    for rule in KNOWN_RULES {
        let out = Command::new(bin_path())
            .args(["explain", rule.id])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", rule.id);
        let stdout = String::from_utf8(out.stdout).unwrap();
        let snippet: String = stdout
            .split_once("Configure in .codechisel.toml")
            .unwrap()
            .1
            .split_once("Suppress inline")
            .unwrap()
            .0
            .lines()
            .map(|line| format!("{}\n", line.trim()))
            .collect();

        let config = ChiselConfig::from_toml_str(&snippet, Path::new(".codechisel.toml"))
            .unwrap_or_else(|err| panic!("{}: {err}\n{snippet}", rule.id));
        assert!(config.rule_mode(rule.id).is_some(), "{snippet}");

        let alternative = format!("# \"{}\" = \"diagnostic\"", rule.id);
        assert_eq!(
            snippet.contains(&alternative),
            rule.tier == Tier::Safe,
            "{snippet}"
        );
        // Swapping the live line for the commented alternative is also valid.
        if rule.tier == Tier::Safe {
            let swapped = snippet
                .replace(&format!("\"{}\" = \"off\"\n", rule.id), "")
                .replace(&alternative, alternative.trim_start_matches("# "));
            ChiselConfig::from_toml_str(&swapped, Path::new(".codechisel.toml"))
                .unwrap_or_else(|err| panic!("{}: {err}\n{swapped}", rule.id));
        }
    }
}

#[test]
fn cli_explain_unknown_rule_exits_one_with_known_rules_on_stderr() {
    let out = Command::new(bin_path())
        .args(["explain", "unknown/rule"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("unknown/rule"));
    assert!(stderr.contains("Known rules:"));
    for rule in KNOWN_RULES {
        assert!(
            stderr.contains(rule.id),
            "stderr missing known rule {}: {stderr}",
            rule.id
        );
    }
}

#[test]
fn cli_scan_text_footer_reports_skipped_files_and_rule_breakdown() {
    let sample_out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            workspace_root().to_str().unwrap(),
            "fixtures/ts_slop/sample.ts",
        ])
        .output()
        .unwrap();
    assert!(sample_out.status.success());
    let sample_stdout = String::from_utf8(sample_out.stdout).unwrap();
    assert!(sample_stdout.contains("Summary: "));
    assert!(sample_stdout.contains("Rules: "));

    let id = std::process::id();
    let dir = std::env::temp_dir().join(format!("codechisel-cli-footer-skip-{id}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("broken.ts"), "export function ( { @@@\n").unwrap();

    let skip_out = Command::new(bin_path())
        .args(["scan", "--root", dir.to_str().unwrap(), "broken.ts"])
        .output()
        .unwrap();
    assert!(skip_out.status.success());
    let skip_stdout = String::from_utf8(skip_out.stdout).unwrap();
    assert!(
        skip_stdout.contains("first at line 1, col "),
        "expected parse error location in skipped line, got:\n{skip_stdout}"
    );
    assert!(
        skip_stdout.contains("; 1 file(s) skipped."),
        "expected skipped count in footer, got:\n{skip_stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
