use codechisel_core::TOOL_VERSION;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("codechisel-lsp-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let encoded: String = raw
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

struct LspClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl LspClient {
    fn spawn(root: Option<&Path>) -> Self {
        Self::spawn_in_dir(None, root)
    }

    fn spawn_in_dir(cwd: Option<&Path>, root: Option<&Path>) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_codechisel"));
        cmd.arg("lsp");
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        if let Some(root) = root {
            cmd.arg("--root").arg(root);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn codechisel lsp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, msg: &Value) {
        let body = serde_json::to_vec(msg).unwrap();
        self.send_raw(&body);
    }

    fn send_raw(&mut self, body: &[u8]) {
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "unexpected EOF waiting for LSP frame");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = Some(v.trim().parse().unwrap());
            }
        }
        let len = content_length.expect("missing Content-Length header in LSP response");
        let mut buf = vec![0u8; len];
        self.stdout.read_exact(&mut buf).unwrap();
        serde_json::from_slice(&buf).unwrap()
    }

    fn wait(mut self) -> ExitStatus {
        drop(self.stdin);
        self.child.wait().unwrap()
    }
}

#[test]
fn lsp_end_to_end_diagnostics_code_actions_and_lifecycle() {
    let ws = TempWorkspace::new("e2e");
    let root_uri = path_to_file_uri(ws.path());
    let mut client = LspClient::spawn(None);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "rootUri": root_uri,
            "capabilities": {}
        }
    }));
    let init_resp = client.recv();
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "CodeChisel");
    assert_eq!(init_resp["result"]["serverInfo"]["version"], TOOL_VERSION);
    assert_eq!(
        init_resp["result"]["capabilities"]["textDocumentSync"],
        json!({
            "openClose": true,
            "change": 1,
            "save": { "includeText": true }
        })
    );
    assert_eq!(
        init_resp["result"]["capabilities"]["codeActionProvider"],
        json!({ "codeActionKinds": ["quickfix"] })
    );

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    }));
    // Unknown notifications must be ignored silently.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/setTrace",
        "params": { "value": "verbose" }
    }));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeConfiguration",
        "params": {}
    }));

    // Unknown requests must return JSON-RPC -32601 Method not found.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "workspace/symbol",
        "params": { "query": "foo" }
    }));
    let unknown_resp = client.recv();
    assert_eq!(unknown_resp["id"], 2);
    assert_eq!(unknown_resp["error"]["code"], -32601);

    // Open TS document with non-ASCII chars before and on the Tier 1 line, plus Tier 2 empty catch.
    let ts_uri = path_to_file_uri(&ws.path().join("src/sample.ts"));
    let ts_text = "\
const s = \"é€😀\";
export function check(a: number, b: number): boolean {
  const tag = \"é€😀\"; if (a > b) { return true; } else { return false; }
}
export function parseSafe(raw: string) {
  try {
    return JSON.parse(raw);
  } catch (err) {
  }
  return null;
}
";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": ts_uri,
                "languageId": "typescript",
                "version": 1,
                "text": ts_text
            }
        }
    }));

    let pub_ts = client.recv();
    assert_eq!(pub_ts["method"], "textDocument/publishDiagnostics");
    assert_eq!(pub_ts["params"]["uri"], ts_uri);
    assert_eq!(pub_ts["params"]["version"], 1);

    let diags = pub_ts["params"]["diagnostics"].as_array().unwrap();
    let tier1 = diags
        .iter()
        .find(|d| d["code"] == "expr/redundant-bool")
        .expect("expected expr/redundant-bool diagnostic");
    let tier2 = diags
        .iter()
        .find(|d| d["code"] == "control/empty-catch")
        .expect("expected control/empty-catch diagnostic");

    assert_eq!(tier1["source"], "codechisel");
    assert_eq!(tier1["severity"], 2);
    // Line 2 (0-based): `  const tag = "é€😀"; ` is 22 UTF-16 code units (`é`=1, `€`=1, `😀`=2),
    // whereas in UTF-8 bytes it is 27 bytes; the 50-char `if` statement ends at 22 + 50 = 72.
    assert_eq!(tier1["range"]["start"]["line"], 2);
    assert_eq!(tier1["range"]["start"]["character"], 22);
    assert_eq!(tier1["range"]["end"]["line"], 2);
    assert_eq!(tier1["range"]["end"]["character"], 72);

    assert_eq!(tier2["source"], "codechisel");
    assert_eq!(tier2["severity"], 2);
    assert_eq!(tier2["range"]["start"]["line"], 7);

    // Code actions on Tier 1 finding: must include BOTH preferred auto-fix AND suppression.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": ts_uri },
            "range": tier1["range"],
            "context": { "diagnostics": [tier1] }
        }
    }));
    let ca_tier1 = client.recv();
    assert_eq!(ca_tier1["id"], 3);
    let actions1 = ca_tier1["result"].as_array().unwrap();
    assert_eq!(
        actions1.len(),
        2,
        "expected auto-fix + suppress: {actions1:?}"
    );

    let fix_action = actions1
        .iter()
        .find(|a| a["isPreferred"] == true)
        .expect("expected preferred Tier 1 auto-fix action");
    assert_eq!(fix_action["kind"], "quickfix");
    assert_eq!(fix_action["diagnostics"], json!([tier1]));
    let fix_edit = &fix_action["edit"]["changes"][&ts_uri][0];
    assert_eq!(fix_edit["newText"], "return a > b;");
    assert_eq!(fix_edit["range"], tier1["range"]);

    let suppress_action1 = actions1
        .iter()
        .find(|a| a["isPreferred"].is_null())
        .expect("expected suppression action");
    assert_eq!(
        suppress_action1["title"],
        "CodeChisel: Suppress `expr/redundant-bool` on this line"
    );
    assert_eq!(suppress_action1["kind"], "quickfix");
    assert_eq!(suppress_action1["diagnostics"], json!([tier1]));
    let sup_edit1 = &suppress_action1["edit"]["changes"][&ts_uri][0];
    assert_eq!(
        sup_edit1["range"],
        json!({
            "start": { "line": 2, "character": 0 },
            "end": { "line": 2, "character": 0 }
        })
    );
    assert_eq!(
        sup_edit1["newText"],
        "  // codechisel-ignore-next-line expr/redundant-bool -- <reason>\n"
    );

    // Code actions on Tier 2 finding: suppression ONLY (no auto-fix).
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": ts_uri },
            "range": tier2["range"],
            "context": { "diagnostics": [tier2], "only": ["quickfix"] }
        }
    }));
    let ca_tier2 = client.recv();
    assert_eq!(ca_tier2["id"], 4);
    let actions2 = ca_tier2["result"].as_array().unwrap();
    assert_eq!(
        actions2.len(),
        1,
        "Tier 2 must only offer suppress: {actions2:?}"
    );
    assert!(actions2[0]["isPreferred"].is_null());
    assert_eq!(
        actions2[0]["title"],
        "CodeChisel: Suppress `control/empty-catch` on this line"
    );
    assert_eq!(
        actions2[0]["edit"]["changes"][&ts_uri][0]["newText"],
        "  // codechisel-ignore-next-line control/empty-catch -- <reason>\n"
    );

    // Filtering with non-quickfix `context.only` returns empty array.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": ts_uri },
            "range": tier1["range"],
            "context": { "diagnostics": [], "only": ["source.organizeImports"] }
        }
    }));
    let ca_filtered = client.recv();
    assert_eq!(ca_filtered["id"], 5);
    assert_eq!(ca_filtered["result"], json!([]));

    // Open Python document -> suppression action must use `#` comment prefix.
    let py_uri = path_to_file_uri(&ws.path().join("src/sample.py"));
    let py_text = "\
def parse_int(raw: str):
    try:
        return int(raw)
    except ValueError:
        pass
    return None
";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": py_uri,
                "languageId": "python",
                "version": 1,
                "text": py_text
            }
        }
    }));
    let pub_py = client.recv();
    let py_diags = pub_py["params"]["diagnostics"].as_array().unwrap();
    let py_catch = py_diags
        .iter()
        .find(|d| d["code"] == "control/empty-catch")
        .expect("expected Python control/empty-catch diagnostic");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": py_uri },
            "range": py_catch["range"],
            "context": { "diagnostics": [py_catch] }
        }
    }));
    let ca_py = client.recv();
    assert_eq!(ca_py["id"], 6);
    let py_actions = ca_py["result"].as_array().unwrap();
    assert_eq!(py_actions.len(), 1);
    assert_eq!(
        py_actions[0]["edit"]["changes"][&py_uri][0]["newText"],
        "    # codechisel-ignore-next-line control/empty-catch -- <reason>\n"
    );

    // Open file with syntax error -> fail-closed parse-error diagnostic and zero code actions.
    let broken_uri = path_to_file_uri(&ws.path().join("src/broken.ts"));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": broken_uri,
                "languageId": "typescript",
                "version": 1,
                "text": "export function broken( { return 1;\n"
            }
        }
    }));
    let pub_broken = client.recv();
    let broken_diags = pub_broken["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(broken_diags.len(), 1);
    assert_eq!(broken_diags[0]["severity"], 1);
    assert_eq!(broken_diags[0]["code"], "parse-error");
    assert_eq!(broken_diags[0]["source"], "codechisel");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": broken_uri },
            "range": broken_diags[0]["range"],
            "context": { "diagnostics": broken_diags }
        }
    }));
    let ca_broken = client.recv();
    assert_eq!(ca_broken["id"], 7);
    assert_eq!(ca_broken["result"], json!([]));

    // didChange to clean code clears diagnostics.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": ts_uri, "version": 2 },
            "contentChanges": [{
                "text": "export function check(a: number, b: number): boolean {\n  return a > b;\n}\n"
            }]
        }
    }));
    let pub_clean = client.recv();
    assert_eq!(pub_clean["method"], "textDocument/publishDiagnostics");
    assert_eq!(pub_clean["params"]["uri"], ts_uri);
    assert_eq!(pub_clean["params"]["version"], 2);
    assert_eq!(pub_clean["params"]["diagnostics"], json!([]));

    // didClose publishes empty diagnostics.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": py_uri } }
    }));
    let pub_closed = client.recv();
    assert_eq!(pub_closed["method"], "textDocument/publishDiagnostics");
    assert_eq!(pub_closed["params"]["uri"], py_uri);
    assert_eq!(pub_closed["params"]["diagnostics"], json!([]));

    // shutdown + exit -> clean exit code 0.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "shutdown"
    }));
    let shutdown_resp = client.recv();
    assert_eq!(shutdown_resp["id"], 8);
    assert!(shutdown_resp["result"].is_null());

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "exit"
    }));
    let status = client.wait();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn lsp_exit_without_shutdown_exits_with_code_one() {
    let mut client = LspClient::spawn(None);
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "exit"
    }));
    let status = client.wait();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn lsp_honors_config_ignore_utilities_crlf_and_did_save_reload() {
    let ws = TempWorkspace::new("workspace");
    ws.write(
        "src/utils/dates.ts",
        "export function formatIsoDate(d: Date): string {\n  return d.toISOString();\n}\n",
    );
    ws.write(".codechisel.toml", "ignore = [\"generated/**\"]\n");

    let mut client = LspClient::spawn(Some(ws.path()));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    let _ = client.recv();

    // Unsupported file (.md) publishes empty diagnostics.
    let md_uri = path_to_file_uri(&ws.path().join("README.md"));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": md_uri,
                "languageId": "markdown",
                "version": 1,
                "text": "# Readme\n"
            }
        }
    }));
    let pub_md = client.recv();
    assert_eq!(pub_md["params"]["diagnostics"], json!([]));

    // Ignored file publishes empty diagnostics.
    let gen_uri = path_to_file_uri(&ws.path().join("generated/auto.ts"));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": gen_uri,
                "languageId": "typescript",
                "version": 1,
                "text": "export function f(a: number, b: number) { if (a > b) { return true; } else { return false; } }\n"
            }
        }
    }));
    let pub_gen = client.recv();
    assert_eq!(pub_gen["params"]["diagnostics"], json!([]));

    // Reinvented utility + CRLF suppression line ending.
    let feat_uri = path_to_file_uri(&ws.path().join("src/features/report.ts"));
    let feat_text = "function formatIsoDate(d: Date): string {\r\n  return d.toISOString();\r\n}\r\nexport const a = formatIsoDate(new Date());\r\nexport const b = formatIsoDate(new Date());\r\n";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": feat_uri,
                "languageId": "typescript",
                "version": 1,
                "text": feat_text
            }
        }
    }));
    let pub_feat = client.recv();
    let feat_diags = pub_feat["params"]["diagnostics"].as_array().unwrap();
    let dup = feat_diags
        .iter()
        .find(|d| d["code"] == "duplication/reinvented-util")
        .expect("expected duplication/reinvented-util from indexed workspace utilities");

    // Suppression edit on CRLF file preserves `\r\n`.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": feat_uri },
            "range": dup["range"],
            "context": { "diagnostics": [dup] }
        }
    }));
    let ca_feat = client.recv();
    let feat_actions = ca_feat["result"].as_array().unwrap();
    assert_eq!(feat_actions.len(), 1);
    assert_eq!(
        feat_actions[0]["edit"]["changes"][&feat_uri][0]["newText"],
        "// codechisel-ignore-next-line duplication/reinvented-util -- <reason>\r\n"
    );

    // Disable the rule in `.codechisel.toml` and trigger `didSave` -> diagnostics update.
    ws.write(
        ".codechisel.toml",
        "ignore = [\"generated/**\"]\n\n[rules]\n\"duplication/reinvented-util\" = \"off\"\n",
    );
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didSave",
        "params": {
            "textDocument": { "uri": feat_uri },
            "text": feat_text
        }
    }));
    // Config changed so both open documents (`generated/auto.ts` and `src/features/report.ts`)
    // are republished in sorted URI order.
    let pub_reloaded_gen = client.recv();
    assert_eq!(pub_reloaded_gen["params"]["uri"], gen_uri);
    assert_eq!(pub_reloaded_gen["params"]["diagnostics"], json!([]));

    let pub_reloaded_feat = client.recv();
    assert_eq!(pub_reloaded_feat["params"]["uri"], feat_uri);
    assert_eq!(pub_reloaded_feat["params"]["diagnostics"], json!([]));

    client.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown" }));
    let _ = client.recv();
    client.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert_eq!(client.wait().code(), Some(0));
}

fn lsp_pos_to_byte(source: &str, pos: &Value) -> usize {
    let target_line = pos["line"].as_u64().unwrap() as usize;
    let target_utf16 = pos["character"].as_u64().unwrap() as usize;
    let mut line_start = 0usize;
    for _ in 0..target_line {
        let Some(rel_nl) = source[line_start..].find('\n') else {
            return source.len();
        };
        line_start += rel_nl + 1;
    }
    let mut utf16 = 0usize;
    for (offset, ch) in source[line_start..].char_indices() {
        if utf16 >= target_utf16 || ch == '\n' {
            return line_start + offset;
        }
        utf16 += ch.len_utf16();
    }
    source.len()
}

fn apply_lsp_edit(source: &str, edit: &Value) -> String {
    let start = lsp_pos_to_byte(source, &edit["range"]["start"]);
    let end = lsp_pos_to_byte(source, &edit["range"]["end"]);
    let new_text = edit["newText"].as_str().unwrap();
    format!("{}{}{}", &source[..start], new_text, &source[end..])
}

#[test]
fn lsp_indexes_header_macros_and_refreshes_them_when_a_header_is_saved() {
    let ws = TempWorkspace::new("header-macros");
    let header = ws.write("include/macros.h", "#define wrap(x) #x\n");
    let mut client = LspClient::spawn(Some(ws.path()));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    let _ = client.recv();

    let main_uri = path_to_file_uri(&ws.path().join("src/main.c"));
    let main_text = "\
#include <stdbool.h>
const char *wrapped(int a, int b) { return wrap((a > b) == true); }
bool plain(int a, int b) { return (a > b) == true; }
";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": main_uri,
                "languageId": "c",
                "version": 1,
                "text": main_text
            }
        }
    }));
    let lines_with = |publish: &Value, rule: &str| -> Vec<u64> {
        publish["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == rule)
            .map(|d| d["range"]["start"]["line"].as_u64().unwrap())
            .collect()
    };
    let opened = client.recv();
    assert_eq!(
        lines_with(&opened, "expr/bool-literal-compare"),
        vec![2],
        "{opened}"
    );

    // Once the header no longer defines `wrap`, its argument is ordinary code again.
    fs::write(&header, "#define unrelated 1\n").unwrap();
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didSave",
        "params": { "textDocument": { "uri": path_to_file_uri(&header) } }
    }));
    let republished = client.recv();
    assert_eq!(republished["params"]["uri"], main_uri);
    assert_eq!(
        lines_with(&republished, "expr/bool-literal-compare"),
        vec![1, 2],
        "{republished}"
    );

    client.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" }));
    let _ = client.recv();
    client.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert_eq!(client.wait().code(), Some(0));
}

#[test]
fn lsp_reflects_unsaved_header_edits_without_a_save() {
    let ws = TempWorkspace::new("header-overlay");
    let header = ws.write("include/macros.h", "#define wrap(x) #x\n");
    let mut client = LspClient::spawn(Some(ws.path()));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    let _ = client.recv();

    let main_uri = path_to_file_uri(&ws.path().join("src/main.c"));
    let header_uri = path_to_file_uri(&header);
    let main_text = "\
#include <stdbool.h>
const char *wrapped(int a, int b) { return wrap((a > b) == true); }
bool plain(int a, int b) { return (a > b) == true; }
";
    let open = |uri: &str, text: &str| {
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": uri, "languageId": "c", "version": 1, "text": text }
            }
        })
    };
    let compare_lines = |publish: &Value| -> Vec<u64> {
        publish["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "expr/bool-literal-compare")
            .map(|d| d["range"]["start"]["line"].as_u64().unwrap())
            .collect()
    };
    let next_for_main = |client: &mut LspClient| loop {
        let msg = client.recv();
        if msg["params"]["uri"] == main_uri {
            return msg;
        }
    };

    client.send(&open(&main_uri, main_text));
    assert_eq!(compare_lines(&next_for_main(&mut client)), vec![2]);

    // The open buffer no longer defines `wrap`, though the file on disk still does.
    client.send(&open(&header_uri, "#define unrelated 1\n"));
    assert_eq!(compare_lines(&next_for_main(&mut client)), vec![1, 2]);

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": header_uri, "version": 2 },
            "contentChanges": [{ "text": "#define wrap(x) #x\n" }]
        }
    }));
    assert_eq!(compare_lines(&next_for_main(&mut client)), vec![2]);

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": header_uri, "version": 3 },
            "contentChanges": [{ "text": "#define other 1\n" }]
        }
    }));
    assert_eq!(compare_lines(&next_for_main(&mut client)), vec![1, 2]);

    // Closing without saving falls back to the file on disk.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": header_uri } }
    }));
    assert_eq!(compare_lines(&next_for_main(&mut client)), vec![2]);

    client.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" }));
    let _ = client.recv();
    client.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert_eq!(client.wait().code(), Some(0));
}

#[test]
fn lsp_protocol_lifecycle_errors_and_unopened_code_action() {
    let ws = TempWorkspace::new("lifecycle");
    let mut client = LspClient::spawn(Some(ws.path()));

    // Pre-initialize notification (non-exit) must be dropped silently.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": path_to_file_uri(&ws.path().join("src/early.ts")),
                "languageId": "typescript",
                "version": 1,
                "text": "export const x = (1 > 0) === true;\n"
            }
        }
    }));

    // Pre-initialize request must return -32002.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "textDocument/codeAction",
        "params": {}
    }));
    let pre_init_err = client.recv();
    assert_eq!(pre_init_err["id"], 1);
    assert_eq!(pre_init_err["error"]["code"], -32002);

    // Malformed JSON frame returns -32700 and server recovers cleanly.
    client.send_raw(b"{broken json");
    let parse_err = client.recv();
    assert_eq!(parse_err["id"], Value::Null);
    assert_eq!(parse_err["error"]["code"], -32700);

    // Server recovers and handles initialize normally.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    let init_resp = client.recv();
    assert_eq!(init_resp["id"], 2);
    assert!(init_resp["result"]["capabilities"].is_object());

    // codeAction on an unopened document returns [].
    let ghost_uri = path_to_file_uri(&ws.path().join("src/unopened.ts"));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": ghost_uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 10 }
            },
            "context": { "diagnostics": [] }
        }
    }));
    let unopened_resp = client.recv();
    assert_eq!(unopened_resp["id"], 3);
    assert_eq!(unopened_resp["result"], json!([]));

    // shutdown succeeds; post-shutdown request must return -32600.
    client.send(&json!({ "jsonrpc": "2.0", "id": 4, "method": "shutdown" }));
    let shutdown_resp = client.recv();
    assert_eq!(shutdown_resp["id"], 4);
    assert!(shutdown_resp["result"].is_null());

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "textDocument/codeAction",
        "params": {}
    }));
    let post_shutdown_err = client.recv();
    assert_eq!(post_shutdown_err["id"], 5);
    assert_eq!(post_shutdown_err["error"]["code"], -32600);

    client.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert_eq!(client.wait().code(), Some(0));
}

#[test]
fn lsp_gates_unsafe_autofix_and_verifies_suppressions() {
    let ws = TempWorkspace::new("safety");
    let mut client = LspClient::spawn(Some(ws.path()));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    let _ = client.recv();

    // Bare `\r` fails closed for Tier 1 auto-fix via `is_safe_single_edit`.
    let cr_uri = path_to_file_uri(&ws.path().join("src/bare_cr.ts"));
    let cr_text = "// note\rconst hidden = 1;\nexport function check(a: number, b: number): boolean {\n  if (a > b) { return true; } else { return false; }\n}\n";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": cr_uri,
                "languageId": "typescript",
                "version": 1,
                "text": cr_text
            }
        }
    }));
    let pub_cr = client.recv();
    let cr_diag = pub_cr["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "expr/redundant-bool")
        .expect("expected expr/redundant-bool diagnostic");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": cr_uri },
            "range": cr_diag["range"],
            "context": { "diagnostics": [cr_diag] }
        }
    }));
    let ca_cr = client.recv();
    let cr_actions = ca_cr["result"].as_array().unwrap();
    assert!(
        cr_actions.iter().all(|a| a["isPreferred"].is_null()),
        "bare \\r document must omit Tier 1 auto-fix: {cr_actions:?}"
    );

    // UTF-8 BOM on line 0: suppression inserts at { line: 0, character: 1 } after `\u{FEFF}`
    // and cleanly clears the diagnostic on round-trip.
    let bom_uri = path_to_file_uri(&ws.path().join("src/bom.ts"));
    let bom_text = "\u{FEFF}export const flag = (1 > 0) === true;\n";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": bom_uri,
                "languageId": "typescript",
                "version": 1,
                "text": bom_text
            }
        }
    }));
    let pub_bom = client.recv();
    let bom_diag = pub_bom["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "expr/bool-literal-compare")
        .expect("expected expr/bool-literal-compare diagnostic on BOM line 0");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": bom_uri },
            "range": bom_diag["range"],
            "context": { "diagnostics": [bom_diag] }
        }
    }));
    let ca_bom = client.recv();
    let bom_suppress = ca_bom["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["isPreferred"].is_null())
        .expect("expected verified BOM suppression action");
    let bom_edit = &bom_suppress["edit"]["changes"][&bom_uri][0];
    assert_eq!(
        bom_edit["range"],
        json!({
            "start": { "line": 0, "character": 1 },
            "end": { "line": 0, "character": 1 }
        })
    );
    let bom_updated = apply_lsp_edit(bom_text, bom_edit);
    assert!(bom_updated.starts_with('\u{FEFF}'));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": bom_uri, "version": 2 },
            "contentChanges": [{ "text": bom_updated }]
        }
    }));
    let pub_bom_after = client.recv();
    assert_eq!(pub_bom_after["params"]["diagnostics"], json!([]));

    // JSX child expression: suppression comment would become JSX text and not suppress,
    // so the server must omit the suppression action.
    let jsx_uri = path_to_file_uri(&ws.path().join("src/view.tsx"));
    let jsx_text = "export function View({ a, b }: { a: number; b: number }) {\n  return (\n    <div>\n      {(a > b) === true}\n    </div>\n  );\n}\n";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": jsx_uri,
                "languageId": "typescriptreact",
                "version": 1,
                "text": jsx_text
            }
        }
    }));
    let pub_jsx = client.recv();
    let jsx_diag = pub_jsx["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "expr/bool-literal-compare")
        .expect("expected expr/bool-literal-compare in JSX");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": jsx_uri },
            "range": jsx_diag["range"],
            "context": { "diagnostics": [jsx_diag] }
        }
    }));
    let ca_jsx = client.recv();
    let jsx_actions = ca_jsx["result"].as_array().unwrap();
    assert!(
        jsx_actions.iter().all(|a| a["isPreferred"] == true),
        "ineffective JSX suppression must be omitted: {jsx_actions:?}"
    );

    // Python backslash line continuation: inserting a `#` line would break syntax,
    // so the server must omit the suppression action.
    let py_uri = path_to_file_uri(&ws.path().join("src/cont.py"));
    let py_text = "def check(a: bool, b: object) -> bool:\n    return a and \\\n        (b is None) == True\n";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": py_uri,
                "languageId": "python",
                "version": 1,
                "text": py_text
            }
        }
    }));
    let pub_py = client.recv();
    let py_diag = pub_py["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "expr/bool-literal-compare")
        .expect("expected expr/bool-literal-compare in Python continuation");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": py_uri },
            "range": py_diag["range"],
            "context": { "diagnostics": [py_diag] }
        }
    }));
    let ca_py = client.recv();
    let py_actions = ca_py["result"].as_array().unwrap();
    assert!(
        py_actions.iter().all(|a| a["isPreferred"] == true),
        "broken Python backslash-continuation suppression must be omitted: {py_actions:?}"
    );

    // Suppression round-trip on `} else {}` with CRLF and non-ASCII text clears diagnostic.
    let else_uri = path_to_file_uri(&ws.path().join("src/empty_else.ts"));
    let else_text = "export function pick(a: boolean): string {\r\n  const label = \"é€😀\";\r\n  if (a) {\r\n    return label;\r\n  } else {}\r\n  return \"\";\r\n}\r\n";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": else_uri,
                "languageId": "typescript",
                "version": 1,
                "text": else_text
            }
        }
    }));
    let pub_else = client.recv();
    let else_diag = pub_else["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "syntax/empty-block")
        .expect("expected syntax/empty-block on `} else {}`");

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": else_uri },
            "range": else_diag["range"],
            "context": { "diagnostics": [else_diag] }
        }
    }));
    let ca_else = client.recv();
    let else_actions = ca_else["result"].as_array().unwrap();
    let else_suppress = else_actions
        .iter()
        .find(|a| a["isPreferred"].is_null())
        .expect("expected verified suppression action on `} else {}`");
    let else_edit = &else_suppress["edit"]["changes"][&else_uri][0];
    assert!(else_edit["newText"].as_str().unwrap().ends_with("\r\n"));
    let else_updated = apply_lsp_edit(else_text, else_edit);

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": else_uri, "version": 2 },
            "contentChanges": [{ "text": else_updated }]
        }
    }));
    let pub_else_after = client.recv();
    assert_eq!(pub_else_after["params"]["diagnostics"], json!([]));

    client.send(&json!({ "jsonrpc": "2.0", "id": 7, "method": "shutdown" }));
    let _ = client.recv();
    client.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert_eq!(client.wait().code(), Some(0));
}

#[test]
fn lsp_relative_root_ignores_unsaved_files_refreshes_utils_and_keeps_valid_config() {
    let ws = TempWorkspace::new("relative_and_live");
    ws.write(".codechisel.toml", "ignore = [\"generated/**\"]\n");

    // Spawn with relative `--root .` inside the temporary workspace directory.
    let mut client = LspClient::spawn_in_dir(Some(ws.path()), Some(Path::new(".")));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    let _ = client.recv();

    // Unsaved file URI (never written to disk) under `generated/` must be ignored.
    let unsaved_ignored_uri = path_to_file_uri(&ws.path().join("generated/unsaved.ts"));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": unsaved_ignored_uri,
                "languageId": "typescript",
                "version": 1,
                "text": "export function f(a: number, b: number) { if (a > b) { return true; } else { return false; } }\n"
            }
        }
    }));
    let pub_ignored = client.recv();
    assert_eq!(pub_ignored["params"]["uri"], unsaved_ignored_uri);
    assert_eq!(pub_ignored["params"]["diagnostics"], json!([]));

    // Open feature file before `src/utils/dates.ts` exists -> no reinvented-util yet.
    let feat_uri = path_to_file_uri(&ws.path().join("src/features/report.ts"));
    let feat_text = "function formatIsoDate(d: Date): string {\n  return d.toISOString();\n}\nexport const a = formatIsoDate(new Date());\nexport const b = formatIsoDate(new Date());\n";
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": feat_uri,
                "languageId": "typescript",
                "version": 1,
                "text": feat_text
            }
        }
    }));
    let pub_before_util = client.recv();
    assert_eq!(pub_before_util["params"]["diagnostics"], json!([]));

    // Add a new exported helper in `src/utils/dates.ts` and notify via `didSave`.
    let util_path = ws.write(
        "src/utils/dates.ts",
        "export function formatIsoDate(d: Date): string {\n  return d.toISOString();\n}\n",
    );
    let util_uri = path_to_file_uri(&util_path);
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didSave",
        "params": {
            "textDocument": { "uri": util_uri }
        }
    }));
    // Utilities changed -> open documents republished in sorted URI order.
    let pub_after_util_ignored = client.recv();
    assert_eq!(pub_after_util_ignored["params"]["uri"], unsaved_ignored_uri);
    assert_eq!(pub_after_util_ignored["params"]["diagnostics"], json!([]));

    let pub_after_util_feat = client.recv();
    assert_eq!(pub_after_util_feat["params"]["uri"], feat_uri);
    let after_diags = pub_after_util_feat["params"]["diagnostics"]
        .as_array()
        .unwrap();
    assert!(
        after_diags
            .iter()
            .any(|d| d["code"] == "duplication/reinvented-util"),
        "didSave must refresh workspace utilities: {after_diags:?}"
    );

    // Corrupt `.codechisel.toml` during live session -> server retains previous valid config
    // (still ignoring `generated/**`) and emits `window/showMessage` warning (`type: 2`).
    let cfg_path = ws.write(".codechisel.toml", "ignore = [unclosed\n");
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didSave",
        "params": {
            "textDocument": { "uri": path_to_file_uri(&cfg_path) }
        }
    }));
    let show_msg = client.recv();
    assert_eq!(show_msg["method"], "window/showMessage");
    assert_eq!(show_msg["params"]["type"], 2);
    assert!(
        show_msg["params"]["message"]
            .as_str()
            .unwrap()
            .contains(".codechisel.toml")
    );

    // Re-trigger analysis on the ignored file to confirm previous valid ignore rules were retained.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": unsaved_ignored_uri, "version": 2 },
            "contentChanges": [{
                "text": "export function g(a: number, b: number) { if (a > b) { return true; } else { return false; } }\n"
            }]
        }
    }));
    let pub_still_ignored = client.recv();
    assert_eq!(pub_still_ignored["params"]["uri"], unsaved_ignored_uri);
    assert_eq!(pub_still_ignored["params"]["diagnostics"], json!([]));

    client.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" }));
    let _ = client.recv();
    client.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert_eq!(client.wait().code(), Some(0));
}

#[test]
fn lsp_header_language_is_resolved_again_after_every_edit() {
    let ws = TempWorkspace::new("header_language");
    let mut client = LspClient::spawn(Some(ws.path()));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "capabilities": {} }
    }));
    let _ = client.recv();

    let uri = path_to_file_uri(&ws.path().join("gate.h"));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": uri,
                "languageId": "c",
                "version": 1,
                "text": "class Gate {\npublic:\n    int level;\n};\n"
            }
        }
    }));
    assert_eq!(client.recv()["params"]["diagnostics"], json!([]));

    // `new` is an ordinary name in C but a keyword in C++.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": "int swap(int old, int new);\n// ==========\nint level;\n" }]
        }
    }));
    let update = client.recv();
    let codes: Vec<&Value> = update["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| &d["code"])
        .collect();
    assert_eq!(codes, ["comment/divider-banner"]);
}
