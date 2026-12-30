use codechisel_core::config::{KNOWN_RULES, known_rule, load_config};
use codechisel_core::history::{RunSource, record_clean};
use codechisel_core::model::{ScanScope, Tier};
use codechisel_core::{
    TOOL_VERSION, clean_repo_with_config, get_repo_conventions, scan_repo, verify_workspace,
    verify_workspace_with_timeout,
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
    let known_rule_ids: Vec<&str> = KNOWN_RULES.iter().map(|r| r.id).collect();
    let safe_rule_ids: Vec<&str> = KNOWN_RULES
        .iter()
        .filter(|r| r.tier == Tier::Safe)
        .map(|r| r.id)
        .collect();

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
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Explicit files or directories inside root (infers scope='paths' if scope is omitted)." },
                        "tier": { "type": "string", "enum": ["safe", "diagnostic"], "description": "Optional filter to report only Tier 1 ('safe') or Tier 2 ('diagnostic') findings." },
                        "rules": { "type": "array", "items": { "type": "string", "enum": &known_rule_ids }, "minItems": 1, "description": "Optional list of rule IDs to include (e.g. ['expr/redundant-bool'])." },
                        "include_clean_files": { "type": "boolean", "default": false, "description": "When false (default), omits scanned files with zero reported findings and no suppression warnings from `files` to keep responses compact while keeping `files_scanned` exact." }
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
                        "verify_command": { "type": "string", "description": "Optional shell command run after applying edits (requires --allow-exec); non-zero exit triggers automatic rollback." },
                        "rules": { "type": "array", "items": { "type": "string", "enum": &safe_rule_ids }, "minItems": 1, "description": "Optional list of Tier 1 safe rule IDs to apply (e.g. ['expr/redundant-bool'])." }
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
            },
            {
                "name": "explain_rule",
                "description": "Explain a CodeChisel rule's rationale, safety guards, examples, and supported languages. Omit rule_id to list every known rule.",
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
                        "rule_id": {
                            "type": "string",
                            "enum": &known_rule_ids,
                            "description": "Optional rule ID to explain (e.g. 'expr/redundant-bool'). Omit to list all known rules."
                        }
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
            reject_unknown_keys(
                &args,
                &[
                    "root",
                    "scope",
                    "base",
                    "paths",
                    "tier",
                    "rules",
                    "include_clean_files",
                ],
            )?;
            let root = resolve_root(&args, config)?;
            let scope = parse_scope(&args)?;
            let tier = parse_optional_tier(&args)?;
            let rules = parse_optional_rules(&args)?;
            let include_clean_files = match args.get("include_clean_files") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => {
                    return Err((
                        -32602,
                        "Invalid params: `include_clean_files` must be a boolean".to_string(),
                    ));
                }
            };
            Ok(match scan_repo(&root, &scope) {
                Ok(mut report) => {
                    report.filter_findings(tier, &rules);
                    if !include_clean_files {
                        report.strip_clean_files();
                    }
                    tool_json(&report)
                }
                Err(err) => tool_error(&err.to_string()),
            })
        }
        "clean_safe" => handle_clean_safe(&args, config),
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
        "explain_rule" => handle_explain_rule(&args),
        _ => Err((-32602, format!("Unknown tool: {name}"))),
    }
}

fn handle_clean_safe(
    args: &serde_json::Map<String, Value>,
    config: &McpConfig,
) -> Result<Value, (i32, String)> {
    reject_unknown_keys(
        args,
        &[
            "root",
            "scope",
            "base",
            "paths",
            "dry_run",
            "verify_command",
            "rules",
        ],
    )?;
    let root = resolve_root(args, config)?;
    let scope = parse_scope(args)?;
    let rules = parse_optional_safe_rules(args)?;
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
    let verify_cmd = parse_optional_string(args, "verify_command")?;
    if verify_cmd.is_some() && !config.allow_exec {
        return Ok(tool_error(
            "Shell command execution via `verify_command` is disabled by default. Restart the MCP server with `--allow-exec` to enable running verification commands.",
        ));
    }
    let mut file_config = match load_config(&root, None) {
        Ok(cfg) => cfg,
        Err(err) => return Ok(tool_error(&err.to_string())),
    };
    if !rules.is_empty() {
        file_config
            .restrict_safe_rules(&rules)
            .map_err(|err| (-32602, format!("Invalid params: {err}")))?;
    }
    let timeout = config
        .verify_timeout
        .unwrap_or_else(|| file_config.verify_timeout());
    let report = clean_repo_with_config(
        &root,
        &scope,
        !dry_run,
        verify_cmd.as_deref(),
        timeout,
        &file_config,
    );
    Ok(match report {
        Ok(report) => {
            // History is best effort: the cleanup has already succeeded.
            let _ = record_clean(&root, RunSource::Mcp, &report);
            tool_json(&report)
        }
        Err(err) => tool_error(&err.to_string()),
    })
}

fn handle_explain_rule(args: &serde_json::Map<String, Value>) -> Result<Value, (i32, String)> {
    reject_unknown_keys(args, &["rule_id"])?;
    let Some(raw_id) = args.get("rule_id") else {
        return Ok(tool_json(&KNOWN_RULES));
    };
    let Some(id) = raw_id.as_str() else {
        return Err((
            -32602,
            "Invalid params: `rule_id` must be a string".to_string(),
        ));
    };
    let Some(rule) = known_rule(id) else {
        let known = KNOWN_RULES
            .iter()
            .map(|r| r.id)
            .collect::<Vec<_>>()
            .join(", ");
        return Err((
            -32602,
            format!("Invalid params: unknown rule ID `{id}` (known rules: {known})"),
        ));
    };
    Ok(tool_json(rule))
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

fn parse_optional_tier(
    args: &serde_json::Map<String, Value>,
) -> Result<Option<Tier>, (i32, String)> {
    match args.get("tier") {
        None => Ok(None),
        Some(Value::String(s)) => match s.as_str() {
            "safe" => Ok(Some(Tier::Safe)),
            "diagnostic" => Ok(Some(Tier::Diagnostic)),
            other => Err((
                -32602,
                format!("Invalid params: unknown tier `{other}` (expected safe or diagnostic)"),
            )),
        },
        Some(_) => Err((
            -32602,
            "Invalid params: `tier` must be a string".to_string(),
        )),
    }
}

fn parse_optional_rule_strings(
    args: &serde_json::Map<String, Value>,
) -> Result<Vec<String>, (i32, String)> {
    let Some(raw) = args.get("rules") else {
        return Ok(Vec::new());
    };
    let Some(arr) = raw.as_array() else {
        return Err((
            -32602,
            "Invalid params: `rules` must be an array of strings".to_string(),
        ));
    };
    if arr.is_empty() {
        return Err((
            -32602,
            "Invalid params: `rules` array must not be empty".to_string(),
        ));
    }
    let mut rules = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(id) = item.as_str() else {
            return Err((
                -32602,
                "Invalid params: every entry in `rules` must be a string".to_string(),
            ));
        };
        rules.push(id.to_string());
    }
    Ok(rules)
}

fn parse_optional_rules(
    args: &serde_json::Map<String, Value>,
) -> Result<Vec<String>, (i32, String)> {
    let rules = parse_optional_rule_strings(args)?;
    for id in &rules {
        if known_rule(id).is_none() {
            let known = KNOWN_RULES
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
                .join(", ");
            return Err((
                -32602,
                format!("Invalid params: unknown rule ID `{id}` (known rules: {known})"),
            ));
        }
    }
    Ok(rules)
}

fn parse_optional_safe_rules(
    args: &serde_json::Map<String, Value>,
) -> Result<Vec<String>, (i32, String)> {
    let rules = parse_optional_rule_strings(args)?;
    for id in &rules {
        let Some(rule) = known_rule(id) else {
            let known = KNOWN_RULES
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
                .join(", ");
            return Err((
                -32602,
                format!("Invalid params: unknown rule ID `{id}` (known rules: {known})"),
            ));
        };
        if rule.tier != Tier::Safe {
            let safe = KNOWN_RULES
                .iter()
                .filter(|r| r.tier == Tier::Safe)
                .map(|r| r.id)
                .collect::<Vec<_>>()
                .join(", ");
            return Err((
                -32602,
                format!(
                    "Invalid params: rule `{id}` is Tier 2 (DIAGNOSTIC) and cannot be auto-fixed by `clean_safe` (Tier 1 safe rules: {safe})"
                ),
            ));
        }
    }
    Ok(rules)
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
         3. Call `repo_conventions` and address any high-signal Tier 2 diagnostics (empty catch/except, identical branches, no-op try/catch, redundant else, unreachable code, reinvented utilities, deep nesting, single-use wrappers, parroting docstrings) in the repository's own style—without changing runtime behavior or public exports.\n\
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

    fn call_tool(root: &Path, name: &str, arguments: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        });
        handle_message(&req, root).unwrap()
    }

    fn call_scan_slop(root: &Path, arguments: Value) -> Value {
        call_tool(root, "scan_slop", arguments)
    }

    fn unwrap_tool_json(resp: &Value) -> Value {
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn scan_slop_omits_clean_files_by_default_and_includes_when_requested() {
        let dir =
            std::env::temp_dir().join(format!("codechisel-mcp-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("clean.ts"), "export const value = 42;\n").unwrap();
        std::fs::write(
            dir.join("slop.ts"),
            "// ==========================================\nexport const ok = true;\n",
        )
        .unwrap();
        std::fs::write(dir.join("broken.ts"), "export function ( { @@@\n").unwrap();

        let compact = unwrap_tool_json(&call_scan_slop(&dir, json!({ "scope": "all" })));
        assert_eq!(compact["files_scanned"], 2);
        assert_eq!(compact["files_skipped"], 1);
        assert!(compact["total_findings"].as_u64().unwrap() >= 1);
        let compact_paths: Vec<&str> = compact["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert!(!compact_paths.contains(&"clean.ts"), "{compact_paths:?}");
        assert!(compact_paths.contains(&"slop.ts"), "{compact_paths:?}");
        assert!(compact_paths.contains(&"broken.ts"), "{compact_paths:?}");

        let full = unwrap_tool_json(&call_scan_slop(
            &dir,
            json!({ "scope": "all", "include_clean_files": true }),
        ));
        assert_eq!(full["files_scanned"], 2);
        assert_eq!(full["files_skipped"], 1);
        assert_eq!(full["total_findings"], compact["total_findings"]);
        let full_paths: Vec<&str> = full["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert!(full_paths.contains(&"clean.ts"), "{full_paths:?}");
        assert!(full_paths.contains(&"slop.ts"), "{full_paths:?}");
        assert!(full_paths.contains(&"broken.ts"), "{full_paths:?}");

        // Filtering away all findings from slop.ts also strips it in compact mode, while keeping broken.ts.
        let filtered_compact = unwrap_tool_json(&call_scan_slop(
            &dir,
            json!({ "scope": "all", "tier": "diagnostic" }),
        ));
        assert_eq!(filtered_compact["files_scanned"], 2);
        assert_eq!(filtered_compact["files_skipped"], 1);
        assert_eq!(filtered_compact["total_findings"], 0);
        let filtered_paths: Vec<&str> = filtered_compact["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert_eq!(filtered_paths, vec!["broken.ts"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_slop_filters_by_tier_and_rules_and_rejects_invalid_params() {
        let root = workspace_root();

        let all = unwrap_tool_json(&call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"] }),
        ));
        let all_safe = all["safe_fixable"].as_u64().unwrap();
        let all_diag = all["diagnostics"].as_u64().unwrap();
        assert!(all_safe > 0 && all_diag > 0, "{all}");

        let safe_only = unwrap_tool_json(&call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"], "tier": "safe" }),
        ));
        assert_eq!(safe_only["safe_fixable"], all_safe);
        assert_eq!(safe_only["diagnostics"], 0);
        assert_eq!(safe_only["total_findings"], all_safe);
        for f in safe_only["files"][0]["findings"].as_array().unwrap() {
            assert_eq!(f["tier"], "safe");
        }

        let diag_only = unwrap_tool_json(&call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"], "tier": "diagnostic" }),
        ));
        assert_eq!(diag_only["diagnostics"], all_diag);
        assert_eq!(diag_only["safe_fixable"], 0);
        assert_eq!(diag_only["total_findings"], all_diag);
        for f in diag_only["files"][0]["findings"].as_array().unwrap() {
            assert_eq!(f["tier"], "diagnostic");
        }

        let rules_only = unwrap_tool_json(&call_scan_slop(
            &root,
            json!({
                "paths": ["fixtures/ts_slop/sample.ts"],
                "rules": ["expr/redundant-bool", "comment/emoji-noise"]
            }),
        ));
        let rule_findings = rules_only["files"][0]["findings"].as_array().unwrap();
        assert_eq!(rule_findings.len(), 2, "{rules_only}");
        assert_eq!(rules_only["total_findings"], 2);
        let ids: Vec<&str> = rule_findings
            .iter()
            .map(|f| f["rule_id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"expr/redundant-bool"));
        assert!(ids.contains(&"comment/emoji-noise"));

        let bad_tier = call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"], "tier": "invalid" }),
        );
        assert_eq!(bad_tier["error"]["code"], -32602);

        let bad_tier_type = call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"], "tier": 1 }),
        );
        assert_eq!(bad_tier_type["error"]["code"], -32602);

        let bad_rule = call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"], "rules": ["unknown/rule"] }),
        );
        assert_eq!(bad_rule["error"]["code"], -32602);
        assert!(
            bad_rule["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown/rule")
        );

        let empty_rules = call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"], "rules": [] }),
        );
        assert_eq!(empty_rules["error"]["code"], -32602);

        let bad_include = call_scan_slop(
            &root,
            json!({ "paths": ["fixtures/ts_slop/sample.ts"], "include_clean_files": "yes" }),
        );
        assert_eq!(bad_include["error"]["code"], -32602);
    }

    #[test]
    fn tools_list_advertises_all_known_rule_ids_in_scan_slop_schema() {
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let resp = handle_message(&req, &workspace_root()).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            tool_names,
            vec![
                "scan_slop",
                "clean_safe",
                "repo_conventions",
                "verify_changes",
                "explain_rule"
            ]
        );

        let expected_all: Vec<&str> = KNOWN_RULES.iter().map(|r| r.id).collect();
        let expected_safe: Vec<&str> = KNOWN_RULES
            .iter()
            .filter(|r| r.tier == Tier::Safe)
            .map(|r| r.id)
            .collect();
        assert_eq!(expected_all.len(), 17);
        assert_eq!(expected_safe.len(), 7);

        let scan_slop = tools.iter().find(|t| t["name"] == "scan_slop").unwrap();
        let rule_enum: Vec<&str> = scan_slop["inputSchema"]["properties"]["rules"]["items"]["enum"]
            .as_array()
            .expect("scan_slop rules.items.enum")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(rule_enum, expected_all);
        assert!(rule_enum.contains(&"control/empty-catch"));
        assert!(rule_enum.contains(&"control/redundant-else"));
        assert!(
            scan_slop["inputSchema"]["properties"]["include_clean_files"]["description"]
                .as_str()
                .unwrap()
                .contains("omits scanned files with zero reported findings")
        );

        let clean_safe = tools.iter().find(|t| t["name"] == "clean_safe").unwrap();
        let clean_rule_enum: Vec<&str> = clean_safe["inputSchema"]["properties"]["rules"]["items"]
            ["enum"]
            .as_array()
            .expect("clean_safe rules.items.enum")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(clean_rule_enum, expected_safe);

        let explain_rule = tools.iter().find(|t| t["name"] == "explain_rule").unwrap();
        assert_eq!(explain_rule["annotations"]["readOnlyHint"], true);
        assert_eq!(explain_rule["annotations"]["destructiveHint"], false);
        assert_eq!(explain_rule["annotations"]["idempotentHint"], true);
        assert_eq!(explain_rule["annotations"]["openWorldHint"], false);
        let explain_rule_enum: Vec<&str> =
            explain_rule["inputSchema"]["properties"]["rule_id"]["enum"]
                .as_array()
                .expect("explain_rule rule_id.enum")
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
        assert_eq!(explain_rule_enum, expected_all);
    }

    #[test]
    fn explain_rule_lists_all_rules_explains_one_and_rejects_invalid_ids() {
        let root = workspace_root();

        let all = unwrap_tool_json(&call_tool(&root, "explain_rule", json!({})));
        let all_arr = all.as_array().expect("KNOWN_RULES array");
        assert_eq!(all_arr.len(), KNOWN_RULES.len());
        assert_eq!(all_arr.len(), 17);

        let one = unwrap_tool_json(&call_tool(
            &root,
            "explain_rule",
            json!({ "rule_id": "expr/redundant-bool" }),
        ));
        assert_eq!(one["id"], "expr/redundant-bool");
        assert_eq!(one["tier"], "safe");
        assert!(!one["safety_guards"].as_str().unwrap().is_empty(), "{one}");
        assert!(!one["example_before"].as_str().unwrap().is_empty(), "{one}");
        assert!(!one["example_after"].as_str().unwrap().is_empty(), "{one}");

        let unknown = call_tool(&root, "explain_rule", json!({ "rule_id": "bad/id" }));
        assert_eq!(unknown["error"]["code"], -32602);
        assert!(
            unknown["error"]["message"]
                .as_str()
                .unwrap()
                .contains("bad/id")
        );

        let empty = call_tool(&root, "explain_rule", json!({ "rule_id": "" }));
        assert_eq!(empty["error"]["code"], -32602);

        let non_string = call_tool(&root, "explain_rule", json!({ "rule_id": 42 }));
        assert_eq!(non_string["error"]["code"], -32602);

        let extra_key = call_tool(&root, "explain_rule", json!({ "unknown": true }));
        assert_eq!(extra_key["error"]["code"], -32602);
    }

    #[test]
    fn clean_safe_filters_rules_respects_config_and_rejects_invalid_params() {
        let dir =
            std::env::temp_dir().join(format!("codechisel-mcp-clean-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let source = concat!(
            "// ==========================================\n",
            "export function isAdult(age: number): boolean {\n",
            "  if (age >= 18) {\n",
            "    return true;\n",
            "  } else {\n",
            "    return false;\n",
            "  }\n",
            "}\n",
        );
        std::fs::write(dir.join("sample.ts"), source).unwrap();

        let applied = unwrap_tool_json(&call_tool(
            &dir,
            "clean_safe",
            json!({
                "paths": ["sample.ts"],
                "dry_run": false,
                "rules": ["comment/divider-banner"]
            }),
        ));
        assert_eq!(applied["files_modified"], 1, "{applied}");
        assert_eq!(applied["total_edits"], 1, "{applied}");
        assert_eq!(applied["rule_counts"]["comment/divider-banner"], 1);
        assert!(applied["rule_counts"].get("expr/redundant-bool").is_none());

        let after_first = std::fs::read_to_string(dir.join("sample.ts")).unwrap();
        assert!(!after_first.contains("=========="), "{after_first}");
        assert!(after_first.contains("if (age >= 18)"), "{after_first}");

        // Stricter .codechisel.toml policy (`diagnostic`) must still prevent auto-fix even when requested in `rules`.
        std::fs::write(
            dir.join(".codechisel.toml"),
            "[rules]\n\"expr/redundant-bool\" = \"diagnostic\"\n",
        )
        .unwrap();
        let downgraded = unwrap_tool_json(&call_tool(
            &dir,
            "clean_safe",
            json!({
                "paths": ["sample.ts"],
                "dry_run": false,
                "rules": ["expr/redundant-bool"]
            }),
        ));
        assert_eq!(downgraded["files_modified"], 0, "{downgraded}");
        assert_eq!(downgraded["total_edits"], 0, "{downgraded}");
        let after_downgrade = std::fs::read_to_string(dir.join("sample.ts")).unwrap();
        assert_eq!(after_downgrade, after_first);

        // Invalid `rules` must fail immediately with -32602 even before reading `.codechisel.toml`.
        std::fs::write(dir.join(".codechisel.toml"), "not valid toml = [[[").unwrap();

        let tier2 = call_tool(
            &dir,
            "clean_safe",
            json!({
                "paths": ["sample.ts"],
                "rules": ["control/empty-catch"]
            }),
        );
        assert_eq!(tier2["error"]["code"], -32602);
        assert!(
            tier2["error"]["message"]
                .as_str()
                .unwrap()
                .contains("control/empty-catch")
        );

        let unknown = call_tool(
            &dir,
            "clean_safe",
            json!({
                "paths": ["sample.ts"],
                "rules": ["bad/id"]
            }),
        );
        assert_eq!(unknown["error"]["code"], -32602);
        assert!(
            unknown["error"]["message"]
                .as_str()
                .unwrap()
                .contains("bad/id")
        );

        let empty = call_tool(
            &dir,
            "clean_safe",
            json!({
                "paths": ["sample.ts"],
                "rules": []
            }),
        );
        assert_eq!(empty["error"]["code"], -32602);

        let non_string_item = call_tool(
            &dir,
            "clean_safe",
            json!({
                "paths": ["sample.ts"],
                "rules": [123]
            }),
        );
        assert_eq!(non_string_item["error"]["code"], -32602);

        let non_array = call_tool(
            &dir,
            "clean_safe",
            json!({
                "paths": ["sample.ts"],
                "rules": "comment/divider-banner"
            }),
        );
        assert_eq!(non_array["error"]["code"], -32602);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
