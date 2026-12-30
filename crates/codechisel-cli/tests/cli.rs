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

#[test]
fn cli_scan_filters_by_tier_in_json_and_sarif() {
    let root = workspace_root();
    let run_scan = |extra_args: &[&str]| {
        let out = Command::new(bin_path())
            .args(["scan", "--root", root.to_str().unwrap()])
            .args(extra_args)
            .arg("fixtures/ts_slop/sample.ts")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    let all = run_scan(&["--format", "json"]);
    let all_safe = all["safe_fixable"].as_u64().unwrap();
    let all_diag = all["diagnostics"].as_u64().unwrap();
    assert!(all_safe > 0 && all_diag > 0, "{all}");

    let safe_json = run_scan(&["--format", "json", "--tier", "safe"]);
    assert_eq!(safe_json["files_scanned"], 1);
    assert_eq!(safe_json["files_skipped"], 0);
    assert_eq!(safe_json["total_findings"], all_safe);
    assert_eq!(safe_json["safe_fixable"], all_safe);
    assert_eq!(safe_json["diagnostics"], 0);
    let safe_findings = safe_json["files"][0]["findings"].as_array().unwrap();
    assert_eq!(safe_findings.len() as u64, all_safe);
    assert!(safe_findings.iter().all(|f| f["tier"] == "safe"));

    let diag_json = run_scan(&["--format", "json", "--tier", "diagnostic"]);
    assert_eq!(diag_json["files_scanned"], 1);
    assert_eq!(diag_json["files_skipped"], 0);
    assert_eq!(diag_json["total_findings"], all_diag);
    assert_eq!(diag_json["safe_fixable"], 0);
    assert_eq!(diag_json["diagnostics"], all_diag);
    let diag_findings = diag_json["files"][0]["findings"].as_array().unwrap();
    assert_eq!(diag_findings.len() as u64, all_diag);
    assert!(diag_findings.iter().all(|f| f["tier"] == "diagnostic"));

    let safe_sarif = run_scan(&["--format", "sarif", "--tier", "safe"]);
    let safe_results = safe_sarif["runs"][0]["results"].as_array().unwrap();
    assert_eq!(safe_results.len() as u64, all_safe);
    assert!(
        safe_results
            .iter()
            .all(|r| r["properties"]["tier"] == "safe")
    );
    let safe_rules = safe_sarif["runs"][0]["tool"]["driver"]["rules"]
        .as_array()
        .unwrap();
    assert!(!safe_rules.is_empty());
    assert!(safe_rules.iter().all(|r| r["properties"]["tier"] == "safe"));

    let diag_sarif = run_scan(&["--format", "sarif", "--tier", "diagnostic"]);
    let diag_results = diag_sarif["runs"][0]["results"].as_array().unwrap();
    assert_eq!(diag_results.len() as u64, all_diag);
    assert!(
        diag_results
            .iter()
            .all(|r| r["properties"]["tier"] == "diagnostic")
    );
    let diag_rules = diag_sarif["runs"][0]["tool"]["driver"]["rules"]
        .as_array()
        .unwrap();
    assert!(!diag_rules.is_empty());
    assert!(
        diag_rules
            .iter()
            .all(|r| r["properties"]["tier"] == "diagnostic")
    );
}

#[test]
fn cli_scan_filters_by_repeatable_rules_and_combined_tier() {
    let root = workspace_root();
    let out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            root.to_str().unwrap(),
            "--format",
            "json",
            "--rule",
            "expr/redundant-bool",
            "--rule",
            "comment/emoji-noise",
            "fixtures/ts_slop/sample.ts",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = report["files"][0]["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 2, "{report}");
    assert_eq!(report["total_findings"], 2);
    assert_eq!(report["safe_fixable"], 2);
    assert_eq!(report["diagnostics"], 0);
    let rule_ids: Vec<&str> = findings
        .iter()
        .map(|f| f["rule_id"].as_str().unwrap())
        .collect();
    assert!(rule_ids.contains(&"expr/redundant-bool"));
    assert!(rule_ids.contains(&"comment/emoji-noise"));

    // Combining --tier safe with one safe rule and one diagnostic rule keeps only the safe rule.
    let combined = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            root.to_str().unwrap(),
            "--format",
            "json",
            "--tier",
            "safe",
            "--rule",
            "expr/redundant-bool",
            "--rule",
            "control/noop-try-catch",
            "fixtures/ts_slop/sample.ts",
        ])
        .output()
        .unwrap();
    assert!(
        combined.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&combined.stderr)
    );
    let combined_report: Value = serde_json::from_slice(&combined.stdout).unwrap();
    let combined_findings = combined_report["files"][0]["findings"].as_array().unwrap();
    assert_eq!(combined_findings.len(), 1, "{combined_report}");
    assert_eq!(combined_findings[0]["rule_id"], "expr/redundant-bool");
    assert_eq!(combined_findings[0]["tier"], "safe");
    assert_eq!(combined_report["total_findings"], 1);
    assert_eq!(combined_report["safe_fixable"], 1);
    assert_eq!(combined_report["diagnostics"], 0);
}

#[test]
fn cli_scan_unknown_rule_exits_one_with_known_rules_on_stderr() {
    let out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            workspace_root().to_str().unwrap(),
            "--rule",
            "unknown/rule",
            "fixtures/ts_slop/sample.ts",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("unknown/rule"), "{stderr}");
    assert!(stderr.contains("Known rules:"), "{stderr}");
    for rule in KNOWN_RULES {
        assert!(
            stderr.contains(rule.id),
            "stderr missing known rule {}: {stderr}",
            rule.id
        );
    }
}

#[test]
fn cli_scan_tier_filter_with_fail_on_findings_respects_filtered_results_and_parse_errors() {
    let id = std::process::id();
    let dir = std::env::temp_dir().join(format!("codechisel-cli-tier-fail-{id}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("safe_only.ts"),
        "// ==========================================\nexport const ok = true;\n",
    )
    .unwrap();
    std::fs::write(dir.join("broken.ts"), "export function ( { @@@\n").unwrap();

    // Only safe findings exist: filtering to --tier diagnostic leaves 0 findings -> exit 0.
    let safe_filtered = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            dir.to_str().unwrap(),
            "--tier",
            "diagnostic",
            "--fail-on-findings",
            "safe_only.ts",
        ])
        .output()
        .unwrap();
    assert!(
        safe_filtered.status.success(),
        "expected exit 0, got {:?}; stderr: {}",
        safe_filtered.status.code(),
        String::from_utf8_lossy(&safe_filtered.stderr)
    );

    // Broken file (parse error) must still fail closed with exit 2 even when filtered.
    let broken_filtered = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            dir.to_str().unwrap(),
            "--tier",
            "diagnostic",
            "--fail-on-findings",
            "broken.ts",
        ])
        .output()
        .unwrap();
    assert_eq!(
        broken_filtered.status.code(),
        Some(2),
        "expected exit 2 on parse error, stdout: {}, stderr: {}",
        String::from_utf8_lossy(&broken_filtered.stdout),
        String::from_utf8_lossy(&broken_filtered.stderr)
    );

    // SARIF output with --tier diagnostic --fail-on-findings on a repo with a safe-only file
    // and a SkippedParseError file must exit 2 with empty rules/results, executionSuccessful: false,
    // and preserved toolExecutionNotifications.
    let sarif_filtered = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            dir.to_str().unwrap(),
            "--all",
            "--format",
            "sarif",
            "--tier",
            "diagnostic",
            "--fail-on-findings",
        ])
        .output()
        .unwrap();
    assert_eq!(
        sarif_filtered.status.code(),
        Some(2),
        "expected exit 2 for SARIF with skipped parse error, stderr: {}",
        String::from_utf8_lossy(&sarif_filtered.stderr)
    );
    let sarif: Value = serde_json::from_slice(&sarif_filtered.stdout).unwrap();
    let run = &sarif["runs"][0];
    assert_eq!(run["tool"]["driver"]["rules"], json!([]));
    assert_eq!(run["results"], json!([]));
    let invocation = &run["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], false);
    let notifications = invocation["toolExecutionNotifications"]
        .as_array()
        .expect("expected preserved toolExecutionNotifications");
    assert_eq!(notifications.len(), 1, "{sarif}");
    assert_eq!(
        notifications[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "broken.ts"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_scan_empty_rule_exits_one_and_contradictory_tier_rule_exits_zero() {
    let root = workspace_root();

    let empty_rule = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            root.to_str().unwrap(),
            "--rule",
            "",
            "fixtures/ts_slop/sample.ts",
        ])
        .output()
        .unwrap();
    assert_eq!(empty_rule.status.code(), Some(1));
    assert!(
        empty_rule.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&empty_rule.stdout)
    );
    let stderr = String::from_utf8(empty_rule.stderr).unwrap();
    assert!(
        stderr.contains("error:") && stderr.contains("Known rules:"),
        "expected error on stderr, got: {stderr}"
    );

    let contradictory = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            root.to_str().unwrap(),
            "--format",
            "json",
            "--tier",
            "safe",
            "--rule",
            "control/empty-catch",
            "--fail-on-findings",
            "fixtures/ts_slop/sample.ts",
        ])
        .output()
        .unwrap();
    assert!(
        contradictory.status.success(),
        "expected exit 0, got {:?}; stderr: {}",
        contradictory.status.code(),
        String::from_utf8_lossy(&contradictory.stderr)
    );
    let report: Value = serde_json::from_slice(&contradictory.stdout).unwrap();
    assert_eq!(report["total_findings"], 0);
    assert_eq!(report["safe_fixable"], 0);
    assert_eq!(report["diagnostics"], 0);
}

#[test]
fn cli_clean_rule_filter_applies_only_selected_tier1_rules_and_respects_config() {
    let dir =
        std::env::temp_dir().join(format!("codechisel-cli-clean-rule-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("app.ts"),
        "// ==========================================\nexport function isBig(x: number): boolean {\n  if (x > 10) {\n    return true;\n  } else {\n    return false;\n  }\n}\n",
    )
    .unwrap();

    // Selecting only comment/divider-banner leaves expr/redundant-bool untouched.
    let single = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            dir.to_str().unwrap(),
            "--all",
            "--rule",
            "comment/divider-banner",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        single.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&single.stderr)
    );
    let report: Value = serde_json::from_slice(&single.stdout).unwrap();
    assert_eq!(report["total_edits"], 1);
    let rule_counts = report["files"][0]["rule_counts"].as_object().unwrap();
    assert_eq!(
        rule_counts.get("comment/divider-banner"),
        Some(&Value::from(1))
    );
    assert!(!rule_counts.contains_key("expr/redundant-bool"));

    // Respects stricter `.codechisel.toml` (`diagnostic` or `off`) even when passed to `--rule`,
    // while multiple `--rule` flags apply the remaining enabled Tier 1 rules.
    std::fs::write(
        dir.join(".codechisel.toml"),
        "[rules]\n\"expr/redundant-bool\" = \"diagnostic\"\n\"comment/divider-banner\" = \"off\"\n",
    )
    .unwrap();
    let downgraded = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            dir.to_str().unwrap(),
            "--all",
            "--rule",
            "expr/redundant-bool",
            "--rule",
            "comment/divider-banner",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(downgraded.status.success());
    let report: Value = serde_json::from_slice(&downgraded.stdout).unwrap();
    assert_eq!(report["total_edits"], 0);

    // Tier 2 and unknown rule IDs exit 1 with empty stdout and a clear stderr error.
    for (rule_id, expected) in [
        ("control/empty-catch", "Tier 2 (DIAGNOSTIC)"),
        ("not/a-rule", "unknown rule ID"),
        ("", "unknown rule ID"),
    ] {
        let bad = Command::new(bin_path())
            .args([
                "clean",
                "--root",
                dir.to_str().unwrap(),
                "--all",
                "--rule",
                rule_id,
            ])
            .output()
            .unwrap();
        assert_eq!(bad.status.code(), Some(1), "rule={rule_id}");
        assert!(bad.stdout.is_empty(), "rule={rule_id}");
        let stderr = String::from_utf8(bad.stderr).unwrap();
        assert!(stderr.contains(expected), "rule={rule_id}, stderr={stderr}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_init_and_check_config_round_trip_and_reject_invalid_configs() {
    let dir = std::env::temp_dir().join(format!("codechisel-cli-init-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();

    // Missing config: check-config succeeds and reports defaults.
    let defaults = Command::new(bin_path())
        .args(["check-config", "--root", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(defaults.status.success());
    assert!(
        String::from_utf8(defaults.stdout)
            .unwrap()
            .contains("built-in defaults")
    );

    // Dry-run init prints valid TOML without creating .codechisel.toml.
    let dry = Command::new(bin_path())
        .args(["init", "--root", dir.to_str().unwrap(), "--dry-run"])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let dry_out = String::from_utf8(dry.stdout).unwrap();
    assert!(dry_out.contains("deep_nesting = 4"));
    assert!(dry_out.contains("cargo test"));
    assert!(!dir.join(".codechisel.toml").exists());

    // Write .codechisel.toml, refuse overwrite without --force, succeed with --force.
    let init = Command::new(bin_path())
        .args(["init", "--root", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(dir.join(".codechisel.toml").exists());

    let refuse = Command::new(bin_path())
        .args(["init", "--root", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(refuse.status.code(), Some(1));
    assert!(
        String::from_utf8(refuse.stderr)
            .unwrap()
            .contains("already exists")
    );

    let forced = Command::new(bin_path())
        .args(["init", "--root", dir.to_str().unwrap(), "--force"])
        .output()
        .unwrap();
    assert!(forced.status.success());

    // check-config --format json validates the generated file cleanly.
    let checked = Command::new(bin_path())
        .args([
            "check-config",
            "--root",
            dir.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(checked.status.success());
    let parsed: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert!(parsed["path"].as_str().is_some());
    assert_eq!(parsed["config"]["thresholds"]["deep_nesting"], 4);

    // Invalid config exits 1 with empty stdout and clear stderr diagnostic.
    std::fs::write(
        dir.join(".codechisel.toml"),
        "[rules]\n\"typo/rule\" = \"off\"\n",
    )
    .unwrap();
    let invalid = Command::new(bin_path())
        .args(["check-config", "--root", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    assert!(invalid.stdout.is_empty());
    assert!(
        String::from_utf8(invalid.stderr)
            .unwrap()
            .contains("unknown rule ID")
    );

    // `init --force` recovers cleanly over an invalid `.codechisel.toml`.
    let recovered = Command::new(bin_path())
        .args(["init", "--root", dir.to_str().unwrap(), "--force"])
        .output()
        .unwrap();
    assert!(recovered.status.success());

    // Explicit `--config` succeeds on valid file and exits 1 on missing file.
    let explicit_cfg = dir.join("custom.toml");
    std::fs::write(&explicit_cfg, "[thresholds]\ndeep_nesting = 5\n").unwrap();
    let explicit_ok = Command::new(bin_path())
        .args([
            "check-config",
            "--root",
            dir.to_str().unwrap(),
            "--config",
            explicit_cfg.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(explicit_ok.status.success());
    let explicit_missing = Command::new(bin_path())
        .args([
            "check-config",
            "--root",
            dir.to_str().unwrap(),
            "--config",
            dir.join("missing.toml").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(explicit_missing.status.code(), Some(1));

    // Missing root and regular-file root fail closed on both check-config and init.
    let missing_root = dir.join("no-such-dir");
    let bad_root = Command::new(bin_path())
        .args(["check-config", "--root", missing_root.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(bad_root.status.code(), Some(1));

    let file_as_root = dir.join("Cargo.toml");
    let file_root_check = Command::new(bin_path())
        .args(["check-config", "--root", file_as_root.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(file_root_check.status.code(), Some(1));
    let file_root_init = Command::new(bin_path())
        .args([
            "init",
            "--root",
            file_as_root.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_eq!(file_root_init.status.code(), Some(1));

    // Directory named `.codechisel.toml` is refused even with --force.
    std::fs::remove_file(dir.join(".codechisel.toml")).unwrap();
    std::fs::create_dir(dir.join(".codechisel.toml")).unwrap();
    let dir_target = Command::new(bin_path())
        .args(["init", "--root", dir.to_str().unwrap(), "--force"])
        .output()
        .unwrap();
    assert_eq!(dir_target.status.code(), Some(1));
    assert!(
        String::from_utf8(dir_target.stderr)
            .unwrap()
            .contains("non-regular file")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_scan_surfaces_invalid_suppression_warnings_in_text_and_json() {
    let dir = std::env::temp_dir().join(format!(
        "codechisel-cli-suppression-warn-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("app.ts"),
        "// codechisel-ignore-next-line typo/rule\nexport const ok = 1;\n",
    )
    .unwrap();

    let text = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            dir.to_str().unwrap(),
            "--all",
            "--fail-on-findings",
        ])
        .output()
        .unwrap();
    assert!(
        text.status.success(),
        "suppression warnings must not trigger --fail-on-findings; status={:?}",
        text.status.code()
    );
    let stdout = String::from_utf8(text.stdout).unwrap();
    assert!(
        stdout.contains("[WARNING]") && stdout.contains("typo/rule"),
        "{stdout}"
    );
    assert!(stdout.contains("1 suppression warning(s)"), "{stdout}");

    let json = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            dir.to_str().unwrap(),
            "--all",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(json.status.success());
    let report: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(report["total_findings"], 0);
    let warnings = report["files"][0]["suppression_warnings"]
        .as_array()
        .unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0]["unknown_tokens"],
        serde_json::json!(["typo/rule"])
    );

    let _ = std::fs::remove_dir_all(&dir);
}
