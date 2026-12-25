use clap::ValueEnum;
use codechisel_core::model::{Finding, ScanScope, Tier};
use codechisel_core::scan_repo;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAX_HOOK_INPUT_BYTES: u64 = 1024 * 1024;
const MAX_REPORTED_FINDINGS: usize = 8;
const HIGH_SIGNAL_DIAGNOSTICS: &[&str] = &[
    "control/noop-try-catch",
    "duplication/reinvented-util",
    "docs/parroting-docstring",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HookFormat {
    Antigravity,
    ClaudeCode,
}

#[derive(Debug)]
struct StopHookState {
    conversation_id: String,
    last_fingerprint: String,
}

/// Executes the fail-open CodeChisel `Stop` hook for AI coding agents.
/// Always emits a single JSON line and returns `Ok(())` so broken hook input
/// or non-git workspaces never block the user's session.
pub fn run_stop_hook<R: Read, W: Write>(
    reader: R,
    mut writer: W,
    format: HookFormat,
) -> std::io::Result<()> {
    let response = evaluate_stop_hook(reader, format).unwrap_or_else(|| json!({}));
    writeln!(writer, "{response}")?;
    writer.flush()
}

fn evaluate_stop_hook<R: Read>(reader: R, format: HookFormat) -> Option<Value> {
    let mut raw = Vec::new();
    reader
        .take(MAX_HOOK_INPUT_BYTES)
        .read_to_end(&mut raw)
        .ok()?;
    let text = std::str::from_utf8(&raw).ok()?.trim();
    if text.is_empty() {
        return None;
    }

    let payload: Value = serde_json::from_str(text).ok()?;
    let obj = payload.as_object()?;

    // Anti-loop & non-interruption guards (Antigravity camelCase + Claude Code snake_case).
    if obj.get("continuationActive").and_then(Value::as_bool) == Some(true)
        || obj.get("stop_hook_active").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    if obj.get("fullyIdle").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    if let Some(reason) = obj.get("terminationReason").and_then(Value::as_str)
        && !reason.is_empty()
        && reason != "NO_TOOL_CALL"
    {
        return None;
    }

    let cwd = resolve_hook_cwd(obj)?;
    if !cwd.is_dir() {
        return None;
    }

    let report = scan_repo(&cwd, &ScanScope::GitDiff { base: None }).ok()?;
    let mut actionable: Vec<&Finding> = Vec::new();
    for file in &report.files {
        for finding in &file.findings {
            if is_actionable_finding(finding) {
                actionable.push(finding);
            }
        }
    }

    let state_ctx = resolve_state_context(obj);

    if actionable.is_empty() {
        if let Some((ref path, ref conv_id)) = state_ctx {
            clear_state_if_matching(path, conv_id);
        }
        return None;
    }

    let fingerprint = fingerprint_findings(&actionable);
    if let Some((ref path, ref conv_id)) = state_ctx {
        if read_state(path)
            .is_some_and(|s| s.conversation_id == *conv_id && s.last_fingerprint == fingerprint)
        {
            return None;
        }
        write_state(
            path,
            &StopHookState {
                conversation_id: conv_id.clone(),
                last_fingerprint: fingerprint,
            },
        );
    }

    let reason = format_reason(&actionable);
    let decision = match format {
        HookFormat::Antigravity => "continue",
        HookFormat::ClaudeCode => "block",
    };
    Some(json!({
        "decision": decision,
        "reason": reason
    }))
}

fn is_actionable_finding(finding: &Finding) -> bool {
    finding.tier == Tier::Safe || HIGH_SIGNAL_DIAGNOSTICS.contains(&finding.rule_id.as_str())
}

fn non_empty_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_hook_cwd(obj: &serde_json::Map<String, Value>) -> Option<PathBuf> {
    if let Some(cwd) = non_empty_str(obj, "cwd") {
        return Some(PathBuf::from(cwd));
    }
    let first_ws = obj
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(PathBuf::from(first_ws))
}

fn resolve_state_context(obj: &serde_json::Map<String, Value>) -> Option<(PathBuf, String)> {
    let artifact_dir = non_empty_str(obj, "artifactDirectoryPath")?;
    let conv_id = non_empty_str(obj, "conversationId")?;
    let path = Path::new(artifact_dir)
        .join("scratch")
        .join(".codechisel_stop_state.json");
    Some((path, conv_id.to_string()))
}

fn read_state(path: &Path) -> Option<StopHookState> {
    let text = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    Some(StopHookState {
        conversation_id: val.get("conversationId")?.as_str()?.to_string(),
        last_fingerprint: val.get("lastFingerprint")?.as_str()?.to_string(),
    })
}

fn write_state(path: &Path, state: &StopHookState) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let val = json!({
        "conversationId": state.conversation_id,
        "lastFingerprint": state.last_fingerprint
    });
    if let Ok(json_text) = serde_json::to_string(&val) {
        let _ = fs::write(path, json_text);
    }
}

fn clear_state_if_matching(path: &Path, conv_id: &str) {
    if read_state(path).is_some_and(|s| s.conversation_id == conv_id) {
        let _ = fs::remove_file(path);
    }
}

fn fingerprint_findings(findings: &[&Finding]) -> String {
    let mut entries: Vec<String> = findings
        .iter()
        .map(|f| {
            format!(
                "{}|{}|{}|{}",
                f.file, f.span.start_line, f.rule_id, f.message
            )
        })
        .collect();
    entries.sort();

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            hash ^= u64::from(b'\n');
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        for byte in entry.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

fn format_reason(findings: &[&Finding]) -> String {
    let safe_count = findings.iter().filter(|f| f.tier == Tier::Safe).count();
    let diag_count = findings.len() - safe_count;

    let mut lines = vec![format!(
        "CodeChisel detected {} actionable finding(s) in your git diff ({safe_count} safe-fixable, {diag_count} high-signal diagnostic):",
        findings.len()
    )];
    for f in findings.iter().take(MAX_REPORTED_FINDINGS) {
        let tier_label = match f.tier {
            Tier::Safe => "SAFE-FIX",
            Tier::Diagnostic => "DIAGNOSTIC",
        };
        lines.push(format!(
            "  - {}:{} [{tier_label}] ({}) {}",
            f.file, f.span.start_line, f.rule_id, f.message
        ));
    }
    if findings.len() > MAX_REPORTED_FINDINGS {
        lines.push(format!(
            "  ... and {} more",
            findings.len() - MAX_REPORTED_FINDINGS
        ));
    }
    lines.push(
        "Run `clean_safe` (or `codechisel clean --apply`) for safe fixes, review the high-signal diagnostics without changing behavior, and re-run relevant tests before finishing."
            .to_string(),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "codechisel-hook-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_git(dir: &Path, args: &[&str]) {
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
            .current_dir(dir)
            .status()
            .expect("git must be installed");
        assert!(status.success(), "git {:?} failed", args);
    }

    fn invoke(input: &str, format: HookFormat) -> Value {
        let mut out = Vec::new();
        run_stop_hook(Cursor::new(input.as_bytes()), &mut out, format).unwrap();
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn hook_fails_open_on_invalid_or_empty_input() {
        assert_eq!(invoke("", HookFormat::Antigravity), json!({}));
        assert_eq!(invoke("{not json", HookFormat::Antigravity), json!({}));
        assert_eq!(invoke("42", HookFormat::Antigravity), json!({}));
    }

    #[test]
    fn hook_respects_anti_loop_and_non_interruption_guards() {
        let d = temp_dir("guards");
        run_git(&d, &["init", "-q", "-b", "main"]);
        fs::write(d.join("a.ts"), "// ==========\nexport const x = 1;\n").unwrap();

        let p = json!({
            "cwd": d.to_str().unwrap(),
            "continuationActive": true,
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        });
        assert_eq!(invoke(&p.to_string(), HookFormat::Antigravity), json!({}));

        let p2 = json!({
            "cwd": d.to_str().unwrap(),
            "stop_hook_active": true
        });
        assert_eq!(invoke(&p2.to_string(), HookFormat::ClaudeCode), json!({}));

        let p3 = json!({
            "cwd": d.to_str().unwrap(),
            "terminationReason": "USER_CANCELED",
            "fullyIdle": true
        });
        assert_eq!(invoke(&p3.to_string(), HookFormat::Antigravity), json!({}));

        let p4 = json!({
            "cwd": d.to_str().unwrap(),
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        });
        assert_eq!(invoke(&p4.to_string(), HookFormat::Antigravity), json!({}));

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn hook_ignores_non_git_and_clean_diff_repos() {
        let non_git = temp_dir("nongit");
        fs::write(non_git.join("a.ts"), "// ==========\nexport const x = 1;\n").unwrap();
        let p = json!({ "cwd": non_git.to_str().unwrap() });
        assert_eq!(invoke(&p.to_string(), HookFormat::Antigravity), json!({}));
        let _ = fs::remove_dir_all(&non_git);

        let clean = temp_dir("clean");
        run_git(&clean, &["init", "-q", "-b", "main"]);
        fs::write(clean.join("a.ts"), "export const x = 1;\n").unwrap();
        run_git(&clean, &["add", "."]);
        run_git(&clean, &["commit", "-qm", "init"]);
        let p = json!({ "workspacePaths": [clean.to_str().unwrap()] });
        assert_eq!(invoke(&p.to_string(), HookFormat::Antigravity), json!({}));
        let _ = fs::remove_dir_all(&clean);
    }

    #[test]
    fn hook_blocks_once_per_fingerprint_and_supports_both_formats() {
        let repo = temp_dir("slop");
        let art = temp_dir("artifacts");
        run_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.ts"), "export const x = 1;\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-qm", "init"]);
        fs::write(repo.join("a.ts"), "// ==========\nexport const x = 1;\n").unwrap();

        let payload = json!({
            "cwd": repo.to_str().unwrap(),
            "artifactDirectoryPath": art.to_str().unwrap(),
            "conversationId": "conv-123",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        });

        let first = invoke(&payload.to_string(), HookFormat::Antigravity);
        assert_eq!(first["decision"], "continue");
        assert!(
            first["reason"]
                .as_str()
                .unwrap()
                .contains("comment/divider-banner")
        );
        assert_eq!(first.as_object().unwrap().len(), 2);

        // Second invocation with identical findings and conversation ID is deduplicated.
        let second = invoke(&payload.to_string(), HookFormat::Antigravity);
        assert_eq!(second, json!({}));

        // Claude Code format emits `decision: "block"` (isolated artifact dir).
        let cc_art = temp_dir("artifacts-cc");
        let cc_payload = json!({
            "cwd": repo.to_str().unwrap(),
            "artifactDirectoryPath": cc_art.to_str().unwrap(),
            "conversationId": "conv-456"
        });
        let cc = invoke(&cc_payload.to_string(), HookFormat::ClaudeCode);
        assert_eq!(cc["decision"], "block");
        assert!(cc["reason"].as_str().unwrap().contains("a.ts"));

        // Cleaning the file clears the state file cleanly on the next run.
        fs::write(repo.join("a.ts"), "export const x = 1;\n").unwrap();
        let after_clean = invoke(&payload.to_string(), HookFormat::Antigravity);
        assert_eq!(after_clean, json!({}));
        assert!(
            !art.join("scratch")
                .join(".codechisel_stop_state.json")
                .exists()
        );

        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&art);
        let _ = fs::remove_dir_all(&cc_art);
    }
}
