use codechisel_core::history::{RunSource, record_clean};
use codechisel_core::model::ScanScope;
use codechisel_core::{
    TOOL_VERSION, clean_repo, clean_repo_with_timeout, get_repo_conventions, scan_repo,
    verify_workspace, verify_workspace_with_timeout,
};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Debug, Clone)]
pub struct McpConfig {
    pub default_root: PathBuf,
    /// When true (set automatically when `--root` is passed to `codechisel mcp`), tool
    /// calls cannot escape `default_root` via their `root` argument.
    pub pin_root: bool,
    pub allow_exec: bool,
    /// `None` uses `[verify] timeout_secs` from the target root's `.codechisel.toml`,
    /// else 30 seconds, matching `codechisel clean` without `--verify-timeout`.
    pub verify_timeout: Option<Duration>,
}

impl McpConfig {
    pub fn new(default_root: PathBuf) -> Self {
        Self {
            default_root,
            pin_root: false,
            allow_exec: false,
            verify_timeout: None,
        }
    }
}

/// Runs the CodeChisel Model Context Protocol (MCP) server over stdio.
/// Stdout is strictly reserved for newline-delimited JSON-RPC 2.0 responses.
pub fn run_stdio_server(config: McpConfig) -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut reader = stdin.lock();
    serve_io_with_config(&mut reader, &mut stdout, &config)
}

pub fn serve_io<R: BufRead, W: Write + Send>(
    reader: &mut R,
    writer: &mut W,
    default_root: &Path,
) -> io::Result<()> {
    let cfg = McpConfig::new(default_root.to_path_buf());
    serve_io_with_config(reader, writer, &cfg)
}

pub fn serve_io_with_config<R: BufRead, W: Write + Send>(
    reader: &mut R,
    writer: &mut W,
    config: &McpConfig,
) -> io::Result<()> {
    let writer_lock = Mutex::new(writer);
    let mut raw_buf = Vec::new();

    thread::scope(|scope| -> io::Result<()> {
        loop {
            raw_buf.clear();
            let read = reader.read_until(b'\n', &mut raw_buf)?;
            if read == 0 {
                break;
            }

            // Strip optional UTF-8 BOM and trailing CR/LF without crashing on invalid UTF-8.
            let mut slice = raw_buf.as_slice();
            if slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
                slice = &slice[3..];
            }
            while matches!(slice.last(), Some(b'\n' | b'\r')) {
                slice = &slice[..slice.len() - 1];
            }

            let text = match std::str::from_utf8(slice) {
                Ok(s) => s.trim(),
                Err(err) => {
                    write_json_line(
                        &writer_lock,
                        &json_rpc_error(Value::Null, -32700, &format!("Invalid UTF-8: {err}")),
                    )?;
                    continue;
                }
            };
            if text.is_empty() {
                continue;
            }

            let parsed: Value = match serde_json::from_str(text) {
                Ok(v) => v,
                Err(err) => {
                    write_json_line(
                        &writer_lock,
                        &json_rpc_error(Value::Null, -32700, &format!("Parse error: {err}")),
                    )?;
                    continue;
                }
            };

            // Dispatch potentially slow shell-executing tool calls on a scoped thread
            // so `ping` and lightweight requests stay responsive concurrently.
            if is_potentially_blocking_call(&parsed, config.allow_exec) {
                let msg_owned = parsed;
                let w_ref = &writer_lock;
                scope.spawn(move || {
                    if let Some(resp) = handle_payload(&msg_owned, config) {
                        let _ = write_json_line(w_ref, &resp);
                    }
                });
            } else if let Some(resp) = handle_payload(&parsed, config) {
                write_json_line(&writer_lock, &resp)?;
            }
        }
        Ok(())
    })
}

fn write_json_line<W: Write>(writer_lock: &Mutex<&mut W>, value: &Value) -> io::Result<()> {
    let serialized = serde_json::to_string(value).map_err(io::Error::other)?;
    let mut guard = writer_lock
        .lock()
        .map_err(|_| io::Error::other("stdout mutex poisoned"))?;
    writeln!(guard, "{serialized}")?;
    guard.flush()
}

fn is_potentially_blocking_call(val: &Value, allow_exec: bool) -> bool {
    if !allow_exec {
        return false;
    }
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.get("method").and_then(Value::as_str) != Some("tools/call") {
        return false;
    }
    let Some(args) = obj
        .get("params")
        .and_then(|p| p.get("arguments"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    args.contains_key("command") || args.contains_key("verify_command")
}

pub fn handle_payload(payload: &Value, config: &McpConfig) -> Option<Value> {
    match payload {
        Value::Object(_) => handle_single_message(payload, config),
        Value::Array(items) => {
            if items.is_empty() {
                return Some(json_rpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: empty batch",
                ));
            }
            let replies: Vec<Value> = items
                .iter()
                .filter_map(|item| handle_single_message(item, config))
                .collect();
            if replies.is_empty() {
                None
            } else {
                Some(Value::Array(replies))
            }
        }
        _ => Some(json_rpc_error(
            Value::Null,
            -32600,
            "Invalid Request: JSON-RPC message must be an object or batch array",
        )),
    }
}

pub fn handle_message(msg: &Value, default_root: &Path) -> Option<Value> {
    let cfg = McpConfig::new(default_root.to_path_buf());
    handle_payload(msg, &cfg)
}

fn handle_single_message(msg: &Value, config: &McpConfig) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(json_rpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON object",
        ));
    };

    // Validate `id` if present: MCP & JSON-RPC require string or number (never null/object/array).
    let req_id = if let Some(raw_id) = obj.get("id") {
        if raw_id.is_string() || raw_id.is_number() {
            Some(raw_id.clone())
        } else {
            return Some(json_rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: `id` must be a string or number",
            ));
        }
    } else {
        None
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(json_rpc_error(
            req_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: `jsonrpc` must be \"2.0\"",
        ));
    }

    // Ignore client responses to server-initiated messages (`result` or `error` without `method`).
    if !obj.contains_key("method") {
        if obj.contains_key("result") || obj.contains_key("error") {
            return None;
        }
        return Some(json_rpc_error(
            req_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: missing `method`",
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(json_rpc_error(
            req_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: `method` must be a string",
        ));
    };

    // A message without `id` is a JSON-RPC notification and must never produce a reply.
    let req_id = req_id?;

    let params = match obj.get("params") {
        None => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return Some(json_rpc_error(
                req_id,
                -32602,
                "Invalid params: `params` must be an object",
            ));
        }
    };

    let result = match method {
        "initialize" => Ok(handle_initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(handle_tools_list(config.allow_exec)),
        "tools/call" => handle_tools_call(&params, config),
        "prompts/list" => Ok(handle_prompts_list()),
        "prompts/get" => handle_prompts_get(&params),
        _ => Err((-32601, format!("Method not found: {method}"))),
    };

    Some(match result {
        Ok(val) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": val
        }),
        Err((code, message)) => json_rpc_error(req_id, code, &message),
    })
}

fn handle_initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let negotiated = match requested {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
        _ => DEFAULT_PROTOCOL_VERSION,
    };

    json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": { "listChanged": false },
            "prompts": { "listChanged": false }
        },
        "serverInfo": {
            "name": "codechisel",
            "version": TOOL_VERSION
        },
        "instructions": "CodeChisel removes AI-generated code bloat safely without altering logic. Prefer calling scan_slop first, then clean_safe (dry_run: true before applying), then repo_conventions for Tier 2 refactors, and finally verify_changes."
    })
}

fn handle_tools_list(allow_exec: bool) -> Value {
    let exec_note = if allow_exec {
        "Shell verification commands are enabled (--allow-exec)."
    } else {
        "Shell verification commands are disabled by default; start the server with `--allow-exec` to enable running test commands."
    };

    json!({
        "tools": [
            {
                "name": "scan_slop",
                "description": "Read-only AST scan for AI-generated code bloat (Tier 1 auto-cleanable noise and Tier 2 structural diagnostics). Scoped to git diff by default.",
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "root": { "type": "string", "description": "Repository root path (defaults to server root)." },
                        "scope": { "type": "string", "enum": ["git_diff", "all", "paths"], "default": "git_diff" },
                        "base": { "type": "string", "description": "Optional git base ref (e.g. 'main') when scope is 'git_diff'." },
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Explicit files or directories inside root (infers scope='paths' if scope is omitted)." }
                    }
                }
            },
            {
                "name": "clean_safe",
                "description": format!("Apply provably behavior-preserving Tier 1 AST cleanups (narration comments, divider banners, emoji prefixes, guaranteed-bool if/else, safe empty else blocks). Defaults to dry_run: true. {exec_note}"),
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "root": { "type": "string", "description": "Repository root path." },
                        "scope": { "type": "string", "enum": ["git_diff", "all", "paths"], "default": "git_diff" },
                        "base": { "type": "string", "description": "Optional git base ref when scope is 'git_diff'." },
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Explicit files or directories inside root (infers scope='paths' if scope is omitted)." },
                        "dry_run": { "type": "boolean", "default": true, "description": "When true, returns unified diffs without modifying files." },
                        "verify_command": { "type": "string", "description": "Optional shell command run after applying edits (requires --allow-exec); non-zero exit triggers automatic rollback." }
                    }
                }
            },
            {
                "name": "repo_conventions",
                "description": "Profile the repository's human coding conventions (comment ratio, average function size, quote/semicolon style) and index existing exported utilities to prevent reinventing helpers.",
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "root": { "type": "string", "description": "Repository root path." }
                    }
                }
            },
            {
                "name": "verify_changes",
                "description": format!("Verify AST syntax health across scoped files and optionally execute a shell test/typecheck command. {exec_note}"),
                "annotations": {
                    "readOnlyHint": !allow_exec,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": allow_exec
                },
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "root": { "type": "string", "description": "Repository root path." },
                        "scope": { "type": "string", "enum": ["git_diff", "all", "paths"], "default": "git_diff" },
                        "base": { "type": "string" },
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                        "command": { "type": "string", "description": "Optional shell test/typecheck command (requires --allow-exec)." }
                    }
                }
            }
        ]
    })
}

fn handle_tools_call(params: &Value, config: &McpConfig) -> Result<Value, (i32, String)> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((-32602, "Invalid params: missing tool `name`".to_string()));
    };

    let args = match params.get("arguments") {
        None => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err((
                -32602,
                "Invalid params: `arguments` must be an object".to_string(),
            ));
        }
    };

    match name {
        "scan_slop" => {
            reject_unknown_keys(&args, &["root", "scope", "base", "paths"])?;
            let root = resolve_root(&args, config)?;
            let scope = parse_scope(&args)?;
            Ok(match scan_repo(&root, &scope) {
                Ok(report) => tool_json(&report),
                Err(err) => tool_error(&err.to_string()),
            })
        }
        "clean_safe" => {
            reject_unknown_keys(
                &args,
                &[
                    "root",
                    "scope",
                    "base",
                    "paths",
                    "dry_run",
                    "verify_command",
                ],
            )?;
            let root = resolve_root(&args, config)?;
            let scope = parse_scope(&args)?;
            let dry_run = match args.get("dry_run") {
                None => true,
                Some(Value::Bool(b)) => *b,
                Some(_) => {
                    return Err((
                        -32602,
                        "Invalid params: `dry_run` must be a boolean".to_string(),
                    ));
                }
            };
            let verify_cmd = parse_optional_string(&args, "verify_command")?;
            if verify_cmd.is_some() && !config.allow_exec {
                return Ok(tool_error(
                    "Shell command execution via `verify_command` is disabled by default. Restart the MCP server with `--allow-exec` to enable running verification commands.",
                ));
            }
            let apply = !dry_run;
            let verify_cmd = verify_cmd.as_deref();
            let report = match config.verify_timeout {
                Some(timeout) => clean_repo_with_timeout(&root, &scope, apply, verify_cmd, timeout),
                None => clean_repo(&root, &scope, apply, verify_cmd),
            };
            Ok(match report {
                Ok(report) => {
                    // History is best effort: the cleanup has already succeeded.
                    let _ = record_clean(&root, RunSource::Mcp, &report);
                    tool_json(&report)
                }
                Err(err) => tool_error(&err.to_string()),
            })
        }
        "repo_conventions" => {
            reject_unknown_keys(&args, &["root"])?;
            let root = resolve_root(&args, config)?;
            Ok(match get_repo_conventions(&root) {
                Ok(conv) => tool_json(&conv),
                Err(err) => tool_error(&err.to_string()),
            })
        }
        "verify_changes" => {
            reject_unknown_keys(&args, &["root", "scope", "base", "paths", "command"])?;
            let root = resolve_root(&args, config)?;
            let scope = parse_scope(&args)?;
            let cmd = parse_optional_string(&args, "command")?;
            if cmd.is_some() && !config.allow_exec {
                return Ok(tool_error(
                    "Shell command execution via `command` is disabled by default. Restart the MCP server with `--allow-exec` to enable running verification commands.",
                ));
            }
            let result = match config.verify_timeout {
                Some(timeout) => {
                    verify_workspace_with_timeout(&root, &scope, cmd.as_deref(), timeout)
                }
                None => verify_workspace(&root, &scope, cmd.as_deref()),
            };
            Ok(match result {
                Ok(res) => tool_json(&res),
                Err(err) => tool_error(&err.to_string()),
            })
        }
        _ => Err((-32602, format!("Unknown tool: {name}"))),
    }
}

fn reject_unknown_keys(
    args: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), (i32, String)> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err((-32602, format!("Invalid params: unknown argument `{key}`")));
        }
    }
    Ok(())
}

fn parse_optional_string(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, (i32, String)> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(s.clone()))
            }
        }
        Some(_) => Err((-32602, format!("Invalid params: `{key}` must be a string"))),
    }
}

fn resolve_root(
    args: &serde_json::Map<String, Value>,
    config: &McpConfig,
) -> Result<PathBuf, (i32, String)> {
    let Some(requested) = parse_optional_string(args, "root")? else {
        return Ok(config.default_root.clone());
    };
    let req_path = PathBuf::from(&requested);
    if !config.pin_root {
        return Ok(req_path);
    }

    let pinned_canon = std::fs::canonicalize(&config.default_root).map_err(|e| {
        (
            -32602,
            format!(
                "Invalid params: pinned server root `{}` is unavailable: {e}",
                config.default_root.display()
            ),
        )
    })?;
    let candidate = if req_path.is_absolute() {
        req_path
    } else {
        pinned_canon.join(req_path)
    };
    let candidate_canon = std::fs::canonicalize(&candidate).map_err(|e| {
        (
            -32602,
            format!("Invalid params: root `{requested}` cannot be resolved: {e}"),
        )
    })?;
    if !candidate_canon.starts_with(&pinned_canon) {
        return Err((
            -32602,
            format!("Invalid params: root `{requested}` escapes pinned server root"),
        ));
    }
    Ok(candidate_canon)
}

fn parse_scope(args: &serde_json::Map<String, Value>) -> Result<ScanScope, (i32, String)> {
    let explicit_scope = match args.get("scope") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err((
                -32602,
                "Invalid params: `scope` must be a string".to_string(),
            ));
        }
    };

    let has_paths = args.contains_key("paths");
    let base = parse_optional_string(args, "base")?;

    let effective_scope = match explicit_scope {
        Some(s @ ("git_diff" | "all" | "paths")) => s,
        Some(other) => {
            return Err((
                -32602,
                format!(
                    "Invalid params: unknown scope `{other}` (expected git_diff, all, or paths)"
                ),
            ));
        }
        None if has_paths => "paths",
        None => "git_diff",
    };

    match effective_scope {
        "all" => {
            if has_paths || base.is_some() {
                return Err((
                    -32602,
                    "Invalid params: `paths` and `base` cannot be combined with scope='all'"
                        .to_string(),
                ));
            }
            Ok(ScanScope::All)
        }
        "paths" => {
            if base.is_some() {
                return Err((
                    -32602,
                    "Invalid params: `base` cannot be combined with scope='paths'".to_string(),
                ));
            }
            let Some(raw_paths) = args.get("paths") else {
                return Err((
                    -32602,
                    "Invalid params: `paths` array is required when scope is 'paths'".to_string(),
                ));
            };
            let Some(arr) = raw_paths.as_array() else {
                return Err((
                    -32602,
                    "Invalid params: `paths` must be an array of strings".to_string(),
                ));
            };
            if arr.is_empty() {
                return Err((
                    -32602,
                    "Invalid params: `paths` array must not be empty".to_string(),
                ));
            }
            let mut paths = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err((
                        -32602,
                        "Invalid params: every entry in `paths` must be a string".to_string(),
                    ));
                };
                if s.trim().is_empty() {
                    return Err((
                        -32602,
                        "Invalid params: `paths` entries must not be empty".to_string(),
                    ));
                }
                paths.push(PathBuf::from(s));
            }
            Ok(ScanScope::Paths(paths))
        }
        "git_diff" => {
            if has_paths {
                return Err((
                    -32602,
                    "Invalid params: `paths` cannot be combined with scope='git_diff'".to_string(),
                ));
            }
            Ok(ScanScope::GitDiff { base })
        }
        _ => unreachable!(),
    }
}

fn handle_prompts_list() -> Value {
    json!({
        "prompts": [
            {
                "name": "deslop-diff",
                "description": "Guided workflow to clean AI-generated bloat from the current diff while preserving behavior and matching repo conventions.",
                "arguments": [
                    {
                        "name": "base",
                        "description": "Optional git base branch or commit (defaults to uncommitted working-tree diff).",
                        "required": false
                    }
                ]
            }
        ]
    })
}

fn handle_prompts_get(params: &Value) -> Result<Value, (i32, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    if name != "deslop-diff" {
        return Err((-32602, format!("Unknown prompt: {name}")));
    }
    let base = params
        .get("arguments")
        .and_then(|a| a.get("base"))
        .and_then(Value::as_str);
    let scope_hint = match base {
        Some(b) => format!("with `scope: \"git_diff\"` and `base: \"{b}\"`"),
        None => "with `scope: \"git_diff\"`".to_string(),
    };

    let prompt_text = format!(
        "Clean AI-generated bloat from the current diff without altering core logic or public contracts:\n\
         1. Call `scan_slop` {scope_hint} to identify Tier 1 (safe auto-fixable) and Tier 2 (structural diagnostic) findings.\n\
         2. Call `clean_safe` {scope_hint} with `dry_run: true` to review the deterministic Tier 1 diff, then apply with `dry_run: false`.\n\
         3. Call `repo_conventions` and address any high-signal Tier 2 diagnostics (no-op try/catch, reinvented utilities, deep nesting, single-use wrappers, parroting docstrings) in the repository's own style—without changing runtime behavior or public exports.\n\
         4. Call `verify_changes` (and run the project's test/typecheck suite) to confirm zero regressions."
    );

    Ok(json!({
        "description": "Clean AI-generated code bloat safely while preserving logic.",
        "messages": [
            {
                "role": "user",
                "content": {
                    "type": "text",
                    "text": prompt_text
                }
            }
        ]
    }))
}

fn tool_json<T: serde::Serialize>(value: &T) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    #[test]
    fn mcp_stdio_end_to_end_session_and_hardening() {
        let root = workspace_root();
        let input = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!([{"jsonrpc":"2.0","id":2,"method":"ping"},{"jsonrpc":"2.0","id":3,"method":"tools/list"}]),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"scan_slop","arguments":{"paths":["fixtures/ts_slop/sample.ts"]}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"unknown_tool","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"scan_slop","arguments":{"scope":"typo"}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"deslop-diff"}})
        );

        let mut reader = Cursor::new(input.as_bytes());
        let mut out_buf = Vec::new();
        serve_io(&mut reader, &mut out_buf, &root).unwrap();

        let output = String::from_utf8(out_buf).unwrap();
        let responses: Vec<Value> = output
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        assert_eq!(responses.len(), 6);
        // Bogus version must negotiate to supported default, not echo "1999-01-01".
        assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
        // Batch returns array of 2 replies.
        assert!(responses[1].is_array());
        assert_eq!(responses[1].as_array().unwrap().len(), 2);
        // `paths` without `scope` infers `paths` cleanly.
        assert_eq!(responses[2]["result"]["isError"], false);
        // Unknown tool returns JSON-RPC -32602.
        assert_eq!(responses[3]["error"]["code"], -32602);
        // Misspelled scope returns JSON-RPC -32602 instead of falling back to git_diff.
        assert_eq!(responses[4]["error"]["code"], -32602);
        assert!(
            responses[5]["result"]["messages"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("scan_slop")
        );
    }

    #[test]
    fn mcp_survives_invalid_utf8_and_handles_bom_and_exec_guard() {
        let root = workspace_root();
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"\xef\xbb\xbf{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n",
        );
        raw.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":{\"x\":\"\xff\"}}\n",
        );
        raw.extend_from_slice(b"42\n");
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"notifications/x\"}\n");
        raw.extend_from_slice(
            br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"verify_changes","arguments":{"paths":["fixtures/ts_slop/sample.ts"],"command":"echo hi"}}}"#,
        );
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":\"alive\",\"method\":\"ping\"}\n");

        let mut reader = Cursor::new(raw);
        let mut out_buf = Vec::new();
        serve_io(&mut reader, &mut out_buf, &root).unwrap();

        let output = String::from_utf8(out_buf).unwrap();
        let responses: Vec<Value> = output
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        assert_eq!(responses.len(), 6);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[1]["error"]["code"], -32700);
        assert_eq!(responses[2]["error"]["code"], -32600);
        assert_eq!(responses[3]["error"]["code"], -32601);
        assert_eq!(responses[4]["result"]["isError"], true);
        assert!(
            responses[4]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("--allow-exec")
        );
        assert_eq!(responses[5]["id"], "alive");
    }

    #[test]
    fn verify_timeout_defaults_to_the_root_config_and_an_explicit_flag_wins() {
        let dir =
            std::env::temp_dir().join(format!("codechisel-mcp-timeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".codechisel.toml"), "[verify]\ntimeout_secs = 1\n").unwrap();
        std::fs::write(dir.join("a.js"), "export const a = 1;\n").unwrap();
        let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify_changes","arguments":{
            "paths": ["a.js"],
            "command": "node -e \"setTimeout(() => {}, 2500)\"",
        }}});
        let run = |verify_timeout| {
            let config = McpConfig {
                allow_exec: true,
                verify_timeout,
                ..McpConfig::new(dir.clone())
            };
            let response = handle_payload(&call, &config).unwrap();
            let text = response["result"]["content"][0]["text"].as_str().unwrap();
            serde_json::from_str::<Value>(text).unwrap()
        };

        let from_config = run(None);
        assert_eq!(from_config["timed_out"], true, "{from_config}");
        let explicit = run(Some(Duration::from_secs(30)));
        assert_eq!(explicit["passed"], true, "{explicit}");
        assert!(explicit.get("timed_out").is_none(), "{explicit}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
