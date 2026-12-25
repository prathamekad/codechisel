use crate::HookEvent;
use clap::ValueEnum;
use codechisel_core::diff::git_worktree_root;
use codechisel_core::model::{FileStatus, Finding, ScanReport, ScanScope, Tier};
use codechisel_core::scan_repo;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const MAX_HOOK_INPUT_BYTES: u64 = 1024 * 1024;
const MAX_REPORTED_FINDINGS: usize = 8;
const MESSAGE_LIMIT: usize = 200;
const REASON_LIMIT: usize = 2_000;

type Counts = BTreeMap<String, usize>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HookFormat {
    Antigravity,
    ClaudeCode,
}

/// Both hosts require a single JSON object even on invalid input or storage failure.
pub fn run_hook(reader: impl Read, mut writer: impl Write, event: HookEvent) -> io::Result<()> {
    let response = evaluate_hook(reader, event).unwrap_or_else(|| json!({}));
    writeln!(writer, "{response}")?;
    writer.flush()
}

fn evaluate_hook(reader: impl Read, event: HookEvent) -> Option<Value> {
    let mut raw = Vec::new();
    reader
        .take(MAX_HOOK_INPUT_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_HOOK_INPUT_BYTES {
        return None;
    }
    let payload: Value = serde_json::from_slice(&raw).ok()?;
    match event {
        HookEvent::Baseline {
            format: HookFormat::Antigravity,
        } if payload.get("invocationNum").is_some_and(|n| n != 0) => return None,
        HookEvent::Stop { .. } if should_skip_stop(&payload) => return None,
        _ => {}
    }

    let id = non_empty_str(&payload, "conversationId")
        .or_else(|| non_empty_str(&payload, "session_id"))?;
    let repo_root = resolve_workspace_root(&payload)?;
    let root_key = repo_root.to_string_lossy();
    let path = state_path(&payload, id, &root_key);
    let report = scan_repo(&repo_root, &ScanScope::GitDiff { base: None }).ok()?;
    let previous = read_state(&path, id, &root_key).ok()?;
    let (current, new) = compare_findings(&report, previous.as_ref());
    // Never interrupt if we cannot persist deduplication. A corrupt cache is
    // re-seeded silently instead of treating every finding as new.
    write_state(&path, id, &root_key, &current).ok()?;
    let HookEvent::Stop { format } = event else {
        return None;
    };
    if previous.is_none() || new.is_empty() {
        return None;
    }
    let decision = match format {
        HookFormat::Antigravity => "continue",
        HookFormat::ClaudeCode => "block",
    };
    Some(json!({"decision":decision, "reason":format_reason(&new)}))
}

fn should_skip_stop(payload: &Value) -> bool {
    payload["continuationActive"] == true
        || payload["stop_hook_active"] == true
        || payload["fullyIdle"] == false
        || ["backgroundTasks", "background_tasks"].iter().any(|&key| {
            payload[key] == true
                || payload[key]
                    .as_array()
                    .is_some_and(|tasks| !tasks.is_empty())
        })
        || payload["terminationReason"]
            .as_str()
            .is_some_and(|r| !r.is_empty() && r != "NO_TOOL_CALL")
}

fn non_empty_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_workspace_root(payload: &Value) -> Option<PathBuf> {
    let workspaces = payload["workspacePaths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for raw in non_empty_str(payload, "cwd").into_iter().chain(workspaces) {
        let Some(dir) = workspace_path(raw.trim()).filter(|p| p.is_dir()) else {
            continue;
        };
        if let Some(root) = git_worktree_root(&dir) {
            return Some(root);
        }
    }
    None
}

fn workspace_path(raw: &str) -> Option<PathBuf> {
    let Some(uri) = raw.strip_prefix("file://") else {
        return Some(PathBuf::from(raw));
    };
    if !uri.starts_with('/') {
        return None;
    }
    let mut bytes = uri.bytes();
    let mut decoded = Vec::with_capacity(uri.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            byte
        });
    }
    let path = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    if path.as_bytes().get(2..4) == Some(b":/") && path.as_bytes()[1].is_ascii_alphabetic() {
        return Some(PathBuf::from(&path[1..]));
    }
    Some(PathBuf::from(path))
}

fn cache_dir() -> PathBuf {
    let dir = |key| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    let cache = dir("LOCALAPPDATA");
    #[cfg(not(windows))]
    let cache = dir("XDG_CACHE_HOME").or_else(|| dir("HOME").map(|p| p.join(".cache")));
    cache
        .unwrap_or_else(env::temp_dir)
        .join("codechisel")
        .join("hooks")
}

fn state_path(payload: &Value, id: &str, repo_root: &str) -> PathBuf {
    let dir = non_empty_str(payload, "artifactDirectoryPath")
        .map(|p| Path::new(p).join("scratch"))
        .unwrap_or_else(cache_dir);
    // FNV-1a keeps arbitrary host IDs and repo paths out of filenames.
    let hash = id
        .bytes()
        .chain(std::iter::once(0))
        .chain(repo_root.bytes())
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    dir.join(format!(".codechisel_hook_{hash:016x}.json"))
}

fn read_state(path: &Path, id: &str, repo_root: &str) -> io::Result<Option<Counts>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(Counts::new())),
        Err(e) => return Err(e),
    };
    let Ok(mut state) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    if state["sessionId"] != id || state["repoRoot"] != repo_root {
        return Ok(None);
    }
    Ok(serde_json::from_value(state["seen"].take()).ok())
}

fn write_state(path: &Path, id: &str, repo_root: &str, seen: &Counts) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&tmp)?;
    let result = serde_json::to_writer(
        &mut file,
        &json!({"sessionId":id, "repoRoot":repo_root, "seen":seen}),
    );
    drop(file);
    if let Err(e) = result
        .map_err(io::Error::from)
        .and_then(|_| fs::rename(&tmp, path))
    {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    Ok(())
}

fn is_actionable_finding(finding: &Finding) -> bool {
    finding.tier == Tier::Safe
}

fn file_key(path: &str) -> String {
    // Unix filenames may contain the field separator.
    path.replace('%', "%25").replace('|', "%7C")
}

fn normalize_key_msg(message: &str) -> &str {
    // Preserve whitespace inside quoted literals, which can distinguish two fixes.
    message.trim()
}

fn compare_findings<'a>(
    report: &'a ScanReport,
    previous: Option<&Counts>,
) -> (Counts, Vec<&'a Finding>) {
    let mut current = Counts::new();
    let mut new = Vec::new();
    let mut skipped = HashSet::new();
    for file in &report.files {
        if file.status != FileStatus::Scanned {
            skipped.insert(file_key(&file.path));
            continue;
        }
        for f in file.findings.iter().filter(|f| is_actionable_finding(f)) {
            let key = format!(
                "{}|{}|{}",
                file_key(&f.file),
                f.rule_id,
                normalize_key_msg(&f.message)
            );
            let known = previous
                .and_then(|counts| counts.get(&key))
                .copied()
                .unwrap_or(0);
            let count = current.entry(key).or_default();
            *count += 1;
            if *count > known {
                new.push(f);
            }
        }
    }
    // A file that left the diff is clean; an unreadable one is unknown.
    if let Some(previous) = previous
        && !skipped.is_empty()
    {
        for (key, count) in previous {
            if key
                .split_once('|')
                .is_some_and(|(path, _)| skipped.contains(path))
            {
                current.insert(key.clone(), *count);
            }
        }
    }
    (current, new)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().nth(limit).is_none() {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(limit - 3).collect();
    short.push_str("...");
    short
}

fn format_reason(findings: &[&Finding]) -> String {
    let mut lines = vec![format!(
        "CodeChisel found {} new safe fix(es) in your git diff:",
        findings.len()
    )];
    for f in findings.iter().take(MAX_REPORTED_FINDINGS) {
        lines.push(format!(
            "  - {}:{} [SAFE-FIX] ({}) {}",
            f.file,
            f.span.start_line,
            f.rule_id,
            truncate(&f.message, MESSAGE_LIMIT)
        ));
    }
    if findings.len() > MAX_REPORTED_FINDINGS {
        lines.push(format!(
            "  ... and {} more",
            findings.len() - MAX_REPORTED_FINDINGS
        ));
    }
    const ADVICE: &str =
        "\nReview these changes with `clean_safe` or `codechisel clean` and re-run relevant tests.";
    truncate(&lines.join("\n"), REASON_LIMIT - ADVICE.len()) + ADVICE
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
        run_hook(
            Cursor::new(input.as_bytes()),
            &mut out,
            HookEvent::Stop { format },
        )
        .unwrap();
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
            "cwd": d, "artifactDirectoryPath": d, "conversationId": "guards",
            "continuationActive": true,
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        });
        assert_eq!(invoke(&p.to_string(), HookFormat::Antigravity), json!({}));

        let p2 = json!({
            "cwd": d, "artifactDirectoryPath": d, "conversationId": "guards",
            "stop_hook_active": true
        });
        assert_eq!(invoke(&p2.to_string(), HookFormat::ClaudeCode), json!({}));

        let p3 = json!({
            "cwd": d, "artifactDirectoryPath": d, "conversationId": "guards",
            "terminationReason": "USER_CANCELED",
            "fullyIdle": true
        });
        assert_eq!(invoke(&p3.to_string(), HookFormat::Antigravity), json!({}));

        let p4 = json!({
            "cwd": d, "artifactDirectoryPath": d, "conversationId": "guards",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        });
        assert_eq!(invoke(&p4.to_string(), HookFormat::Antigravity), json!({}));

        assert!(!d.join("scratch").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn hook_ignores_non_git_and_clean_diff_repos() {
        let non_git = temp_dir("nongit");
        fs::write(non_git.join("a.ts"), "// ==========\nexport const x = 1;\n").unwrap();
        let p =
            json!({ "cwd": non_git, "artifactDirectoryPath": non_git, "conversationId":"non-git" });
        assert_eq!(invoke(&p.to_string(), HookFormat::Antigravity), json!({}));
        let _ = fs::remove_dir_all(&non_git);

        let clean = temp_dir("clean");
        run_git(&clean, &["init", "-q", "-b", "main"]);
        fs::write(clean.join("a.ts"), "export const x = 1;\n").unwrap();
        run_git(&clean, &["add", "."]);
        run_git(&clean, &["commit", "-qm", "init"]);
        let p = json!({ "workspacePaths": [clean], "artifactDirectoryPath": clean, "conversationId":"clean" });
        assert_eq!(invoke(&p.to_string(), HookFormat::Antigravity), json!({}));
        let clean_root = git_worktree_root(&clean).unwrap();
        assert!(state_path(&p, "clean", &clean_root.to_string_lossy()).exists());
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

        // A clean diff resets counts so reintroduction triggers again.
        fs::write(repo.join("a.ts"), "export const x = 1;\n").unwrap();
        let after_clean = invoke(&payload.to_string(), HookFormat::Antigravity);
        assert_eq!(after_clean, json!({}));
        let repo_root = git_worktree_root(&repo).unwrap();
        let root_key = repo_root.to_string_lossy();
        assert_eq!(
            read_state(
                &state_path(&payload, "conv-123", &root_key),
                "conv-123",
                &root_key
            )
            .unwrap(),
            Some(Counts::new())
        );

        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&art);
        let _ = fs::remove_dir_all(&cc_art);
    }
}
