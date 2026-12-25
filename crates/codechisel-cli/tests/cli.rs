use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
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
