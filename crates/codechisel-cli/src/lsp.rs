use codechisel_core::config::{ChiselConfig, IgnoreMatcher, load_config};
use codechisel_core::diff::normalize_rel_path;
use codechisel_core::lang::{parse_file, parse_source};
use codechisel_core::model::{
    Finding, Language, LanguageFamily, Severity, Span, SuppressionWarning, Tier, UtilitySymbol,
};
use codechisel_core::profiler::{
    header_macros_from_file, index_header_files_with, index_repo_utilities_with, is_header_file,
};
use codechisel_core::rules::{HeaderMacros, analyze_tree_in_repo, collect_suppression_warnings};
use codechisel_core::{TOOL_VERSION, is_safe_single_edit};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const MAX_CONTENT_LENGTH: usize = 32 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct LspPosition {
    line: u32,
    character: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct LspRange {
    start: LspPosition,
    end: LspPosition,
}

impl LspRange {
    const fn zero() -> Self {
        let origin = LspPosition {
            line: 0,
            character: 0,
        };
        Self {
            start: origin,
            end: origin,
        }
    }

    fn overlaps(self, other: Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

struct LineIndex<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source,
            line_starts,
        }
    }

    fn position(&self, byte_offset: usize) -> LspPosition {
        let clamped_offset = byte_offset.min(self.source.len());
        let line_idx = self
            .line_starts
            .partition_point(|&start| start <= clamped_offset)
            .saturating_sub(1);
        let line_start = self.line_starts[line_idx];
        let content_end = self.line_content_end(line_idx);
        let mut target = clamped_offset.min(content_end);
        while target > line_start && !self.source.is_char_boundary(target) {
            target -= 1;
        }
        let character = self.source[line_start..target].encode_utf16().count() as u32;
        LspPosition {
            line: line_idx as u32,
            character,
        }
    }

    fn line_content_end(&self, line_idx: usize) -> usize {
        let raw_end = match self.line_starts.get(line_idx + 1) {
            Some(&next_start) => next_start.saturating_sub(1),
            None => self.source.len(),
        };
        let bytes = self.source.as_bytes();
        let line_start = self.line_starts[line_idx];
        if raw_end > line_start && bytes[raw_end - 1] == b'\r' {
            raw_end - 1
        } else {
            raw_end
        }
    }

    fn range(&self, start_byte: usize, end_byte: usize) -> LspRange {
        let start = self.position(start_byte);
        let end = self.position(end_byte.max(start_byte));
        LspRange { start, end }
    }

    fn line_start(&self, line_idx: usize) -> Option<usize> {
        self.line_starts.get(line_idx).copied()
    }
}

struct DocumentState {
    text: String,
    version: Option<i64>,
    language: Language,
    path: PathBuf,
    file_label: String,
    findings: Vec<Finding>,
}

/// Repository header `#define`s, with each open header's unsaved text in place of its file,
/// so an edit to a header reaches the files that use it before it is saved.
#[derive(Default)]
struct HeaderIndex {
    /// Each header on disk, keyed by canonical path.
    on_disk: HashMap<PathBuf, HeaderMacros>,
    /// Open header documents, keyed like `on_disk`.
    overlays: HashMap<PathBuf, HeaderMacros>,
    merged: HeaderMacros,
}

impl HeaderIndex {
    /// Rebuilds `merged` from the per-header entries without reading any file. Returns
    /// `true` when it changed.
    fn merge(&mut self) -> bool {
        let on_disk = self
            .on_disk
            .iter()
            .filter(|(path, _)| !self.overlays.contains_key(*path))
            .map(|(_, macros)| macros);
        let merged = HeaderMacros::merge_all(on_disk.chain(self.overlays.values()));
        let changed = merged != self.merged;
        self.merged = merged;
        changed
    }
}

fn header_macros_from_text(text: &str) -> HeaderMacros {
    let mut macros = HeaderMacros::default();
    macros.add_header(text);
    macros
}

struct LspServer {
    root: Option<PathBuf>,
    config: ChiselConfig,
    ignore: IgnoreMatcher,
    utilities: Option<Vec<UtilitySymbol>>,
    /// Built on the first C or C++ document, so other workspaces never read headers.
    header_index: Option<HeaderIndex>,
    documents: HashMap<String, DocumentState>,
    initialized: bool,
    shutdown_requested: bool,
    last_config_error: Option<String>,
}

impl LspServer {
    fn new(cli_root: Option<PathBuf>) -> Self {
        let mut server = Self {
            root: cli_root.map(canonicalize_root),
            config: ChiselConfig::default(),
            ignore: IgnoreMatcher::default(),
            utilities: None,
            header_index: None,
            documents: HashMap::new(),
            initialized: false,
            shutdown_requested: false,
            last_config_error: None,
        };
        if let Err(message) = server.reload_config() {
            eprintln!("codechisel lsp: invalid config, using defaults: {message}");
        }
        server
    }

    /// Reloads `<root>/.codechisel.toml`, keeping the previous valid config if invalid.
    /// Returns `Ok(true)` when the active policy changed.
    fn reload_config(&mut self) -> Result<bool, String> {
        let Some(ref root) = self.root else {
            return Ok(false);
        };
        let next_config = load_config(root, None).map_err(|err| err.to_string())?;
        self.last_config_error = None;
        if next_config == self.config {
            return Ok(false);
        }
        self.ignore = next_config.ignore_matcher().unwrap_or_default();
        self.config = next_config;
        self.utilities = None;
        self.header_index = None;
        Ok(true)
    }

    fn reload_config_on_save<W: Write>(&mut self, writer: &mut W) -> io::Result<bool> {
        match self.reload_config() {
            Ok(changed) => Ok(changed),
            Err(message) => {
                if self.last_config_error.as_deref() != Some(message.as_str()) {
                    eprintln!("codechisel lsp: invalid config, keeping previous config: {message}");
                    self.last_config_error = Some(message.clone());
                    send_show_message(
                        writer,
                        2,
                        &format!(
                            "CodeChisel: invalid .codechisel.toml; keeping previous config: {message}"
                        ),
                    )?;
                }
                Ok(false)
            }
        }
    }

    fn ensure_utilities(&mut self) -> &[UtilitySymbol] {
        if self.utilities.is_none() {
            let indexed = match self.root {
                Some(ref root) => {
                    index_repo_utilities_with(root, &self.ignore, &self.config.profile.utility_dirs)
                }
                None => Vec::new(),
            };
            self.utilities = Some(indexed);
        }
        self.utilities.as_deref().unwrap_or(&[])
    }

    fn ensure_header_macros(&mut self) {
        if self.header_index.is_some() {
            return;
        }
        let on_disk = match self.root {
            Some(ref root) => index_header_files_with(root, &self.ignore)
                .into_iter()
                .collect(),
            None => HashMap::new(),
        };
        let mut index = HeaderIndex {
            on_disk,
            ..HeaderIndex::default()
        };
        for doc in self.documents.values() {
            if let Some(key) = self.header_key(&doc.path) {
                index
                    .overlays
                    .insert(key, header_macros_from_text(&doc.text));
            }
        }
        index.merge();
        self.header_index = Some(index);
    }

    fn header_macros(&self) -> Option<&HeaderMacros> {
        self.header_index.as_ref().map(|index| &index.merged)
    }

    /// Canonical index key for a workspace header the index reads, or `None` for any other
    /// path, so an ignored header never enters the index through its open buffer either.
    fn header_key(&self, path: &Path) -> Option<PathBuf> {
        if !is_header_file(path) {
            return None;
        }
        let rel = self.relative_path(path)?;
        if self.ignore.is_ignored(&rel) {
            return None;
        }
        Some(canonicalize_unsaved(path))
    }

    /// Replaces an open header's `#define`s with those of its unsaved text, or drops the
    /// overlay when `text` is `None`. Returns `true` when the merged index changed.
    fn overlay_header(&mut self, uri: &str, text: Option<&str>) -> bool {
        let Some(key) = uri_to_path(uri).and_then(|path| self.header_key(&path)) else {
            return false;
        };
        let Some(index) = self.header_index.as_mut() else {
            return false;
        };
        match text {
            Some(text) => {
                let macros = header_macros_from_text(text);
                if index.overlays.get(&key) == Some(&macros) {
                    return false;
                }
                index.overlays.insert(key, macros);
            }
            None => {
                if index.overlays.remove(&key).is_none() {
                    return false;
                }
            }
        }
        index.merge()
    }

    /// Re-reads one saved header from disk, if headers were indexed. Returns `true` when the
    /// merged index changed.
    fn refresh_header_macros_after_save(&mut self, uri: &str) -> bool {
        let Some(path) = uri_to_path(uri) else {
            return false;
        };
        let Some(key) = self.header_key(&path) else {
            return false;
        };
        let Some(index) = self.header_index.as_mut() else {
            return false;
        };
        index
            .on_disk
            .insert(key.clone(), header_macros_from_file(&key));
        index.merge()
    }

    fn handle_message<W: Write>(
        &mut self,
        msg: &Value,
        writer: &mut W,
    ) -> io::Result<ControlFlow<ExitCode>> {
        let Some(obj) = msg.as_object() else {
            write_frame(
                writer,
                &json_rpc_error(Value::Null, -32600, "Invalid Request: expected JSON object"),
            )?;
            return Ok(ControlFlow::Continue(()));
        };

        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            if !obj.contains_key("result") && !obj.contains_key("error") {
                write_frame(
                    writer,
                    &json_rpc_error(
                        id.unwrap_or(Value::Null),
                        -32600,
                        "Invalid Request: missing method",
                    ),
                )?;
            }
            return Ok(ControlFlow::Continue(()));
        };

        if method == "exit" {
            let code = if self.shutdown_requested {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            };
            return Ok(ControlFlow::Break(code));
        }

        if self.shutdown_requested {
            if let Some(req_id) = id {
                write_frame(
                    writer,
                    &json_rpc_error(req_id, -32600, "Invalid Request: server is shutting down"),
                )?;
            }
            return Ok(ControlFlow::Continue(()));
        }

        if !self.initialized && method != "initialize" {
            if let Some(req_id) = id {
                write_frame(
                    writer,
                    &json_rpc_error(req_id, -32002, "Server not initialized"),
                )?;
            }
            return Ok(ControlFlow::Continue(()));
        }

        let params = obj.get("params").unwrap_or(&Value::Null);
        match id {
            Some(req_id) => self.handle_request(req_id, method, params, writer)?,
            None => self.handle_notification(method, params, writer)?,
        }
        Ok(ControlFlow::Continue(()))
    }

    fn handle_request<W: Write>(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
        writer: &mut W,
    ) -> io::Result<()> {
        let response = match method {
            "initialize" => json_rpc_result(id, self.handle_initialize(params)),
            "shutdown" => {
                self.shutdown_requested = true;
                json_rpc_result(id, Value::Null)
            }
            "textDocument/codeAction" => json_rpc_result(id, self.handle_code_action(params)),
            _ => json_rpc_error(id, -32601, &format!("Method not found: {method}")),
        };
        write_frame(writer, &response)
    }

    fn handle_notification<W: Write>(
        &mut self,
        method: &str,
        params: &Value,
        writer: &mut W,
    ) -> io::Result<()> {
        match method {
            "initialized" => Ok(()),
            "textDocument/didOpen" => self.handle_did_open(params, writer),
            "textDocument/didChange" => self.handle_did_change(params, writer),
            "textDocument/didSave" => self.handle_did_save(params, writer),
            "textDocument/didClose" => self.handle_did_close(params, writer),
            _ => Ok(()),
        }
    }

    fn handle_initialize(&mut self, params: &Value) -> Value {
        self.initialized = true;
        if self.root.is_none() {
            self.root = extract_initialize_root(params).map(canonicalize_root);
            self.utilities = None;
            self.header_index = None;
            if let Err(message) = self.reload_config() {
                eprintln!("codechisel lsp: invalid config, using defaults: {message}");
            }
        }
        json!({
            "capabilities": {
                "textDocumentSync": {
                    "openClose": true,
                    "change": 1,
                    "save": {
                        "includeText": true
                    }
                },
                "codeActionProvider": {
                    "codeActionKinds": ["quickfix"]
                }
            },
            "serverInfo": {
                "name": "CodeChisel",
                "version": TOOL_VERSION
            }
        })
    }

    fn handle_did_open<W: Write>(&mut self, params: &Value, writer: &mut W) -> io::Result<()> {
        let Some(doc) = params.get("textDocument") else {
            return Ok(());
        };
        let Some(uri) = doc.get("uri").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(text) = doc.get("text").and_then(Value::as_str) else {
            return Ok(());
        };
        let version = doc.get("version").and_then(Value::as_i64);

        let Some(path) = uri_to_path(uri) else {
            self.documents.remove(uri);
            return publish_diagnostics(writer, uri, version, Vec::new());
        };
        let Some(language) = Language::from_path(&path) else {
            self.documents.remove(uri);
            return publish_diagnostics(writer, uri, version, Vec::new());
        };

        let file_label = self.file_label(&path);
        self.documents.insert(
            uri.to_string(),
            DocumentState {
                text: text.to_string(),
                version,
                language,
                path,
                file_label,
                findings: Vec::new(),
            },
        );
        if self.overlay_header(uri, Some(text)) {
            return self.republish_all_open_documents(writer);
        }
        self.analyze_and_publish(uri, writer)
    }

    fn handle_did_change<W: Write>(&mut self, params: &Value, writer: &mut W) -> io::Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let version = params
            .get("textDocument")
            .and_then(|td| td.get("version"))
            .and_then(Value::as_i64);
        let Some(new_text) = params
            .get("contentChanges")
            .and_then(Value::as_array)
            .and_then(|changes| changes.last())
            .and_then(|change| change.get("text"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };

        let Some(doc) = self.documents.get_mut(uri) else {
            return publish_diagnostics(writer, uri, version, Vec::new());
        };
        doc.text = new_text.to_string();
        doc.version = version;
        if self.overlay_header(uri, Some(new_text)) {
            return self.republish_all_open_documents(writer);
        }
        self.analyze_and_publish(uri, writer)
    }

    fn republish_all_open_documents<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        let mut open_uris: Vec<String> = self.documents.keys().cloned().collect();
        open_uris.sort();
        for open_uri in open_uris {
            self.analyze_and_publish(&open_uri, writer)?;
        }
        Ok(())
    }

    fn is_in_workspace(&self, uri: &str) -> bool {
        uri_to_path(uri).is_some_and(|path| self.relative_path(&path).is_some())
    }

    fn refresh_utilities_after_save(&mut self) -> bool {
        let prev = self.utilities.take();
        if self.documents.is_empty() {
            return false;
        }
        let current = self.ensure_utilities();
        match prev {
            Some(prev_utils) => !utilities_equal(&prev_utils, current),
            None => !current.is_empty(),
        }
    }

    fn handle_did_save<W: Write>(&mut self, params: &Value, writer: &mut W) -> io::Result<()> {
        let uri = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str);
        let saved_text = params.get("text").and_then(Value::as_str);
        let config_changed = self.reload_config_on_save(writer)?;

        if let (Some(uri), Some(text)) = (uri, saved_text)
            && let Some(doc) = self.documents.get_mut(uri)
        {
            doc.text = text.to_string();
        }

        if config_changed {
            return self.republish_all_open_documents(writer);
        }

        if let Some(uri) = uri.filter(|u| self.is_in_workspace(u)) {
            let utilities_changed = self.refresh_utilities_after_save();
            if self.refresh_header_macros_after_save(uri) || utilities_changed {
                return self.republish_all_open_documents(writer);
            }
        }

        if let Some(uri) = uri
            && self.documents.contains_key(uri)
        {
            self.analyze_and_publish(uri, writer)?;
        }
        Ok(())
    }

    fn handle_did_close<W: Write>(&mut self, params: &Value, writer: &mut W) -> io::Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        self.documents.remove(uri);
        publish_diagnostics(writer, uri, None, Vec::new())?;
        // Closing an unsaved header falls back to the text on disk.
        if self.overlay_header(uri, None) {
            return self.republish_all_open_documents(writer);
        }
        Ok(())
    }

    fn analyze_and_publish<W: Write>(&mut self, uri: &str, writer: &mut W) -> io::Result<()> {
        let Some((text, version, language, path)) = self.documents.get(uri).map(|doc| {
            (
                doc.text.clone(),
                doc.version,
                // Not `doc.language`: an edit can turn a `.h` file read as C++ back into C.
                Language::from_path(&doc.path).unwrap_or(doc.language),
                doc.path.clone(),
            )
        }) else {
            return Ok(());
        };

        let rel_path = self.relative_path(&path);
        if let Some(ref rel) = rel_path
            && self.ignore.is_ignored(rel)
        {
            if let Some(doc) = self.documents.get_mut(uri) {
                doc.findings.clear();
            }
            return publish_diagnostics(writer, uri, version, Vec::new());
        }

        let file_label = rel_path.unwrap_or_else(|| normalize_rel_path(&path.to_string_lossy()));
        let Ok((language, parsed)) = parse_file(&file_label, &text, language) else {
            if let Some(doc) = self.documents.get_mut(uri) {
                doc.findings.clear();
            }
            return publish_diagnostics(writer, uri, version, Vec::new());
        };

        if let Some(doc) = self.documents.get_mut(uri) {
            doc.language = language;
        }

        let index = LineIndex::new(&text);
        if parsed.parse_errors > 0 {
            if let Some(doc) = self.documents.get_mut(uri) {
                doc.findings.clear();
            }
            let diagnostic =
                parse_error_diagnostic(&index, parsed.parse_errors, parsed.first_error);
            return publish_diagnostics(writer, uri, version, vec![diagnostic]);
        }

        let options = self.config.analysis_options();
        self.ensure_utilities();
        if language.family() == LanguageFamily::CCpp {
            self.ensure_header_macros();
        }
        let empty_macros = HeaderMacros::default();
        let mut findings = analyze_tree_in_repo(
            &file_label,
            &text,
            &parsed,
            language,
            self.utilities.as_deref().unwrap_or(&[]),
            self.header_macros().unwrap_or(&empty_macros),
            &options,
        );
        self.config.apply_rule_modes(&mut findings);
        let warnings = collect_suppression_warnings(&text, parsed.tree.root_node(), language);

        let mut diagnostics = Vec::with_capacity(findings.len() + warnings.len());
        for finding in &findings {
            diagnostics.push(finding_to_diagnostic(&index, finding));
        }
        for warning in &warnings {
            diagnostics.push(warning_to_diagnostic(&index, warning));
        }

        if let Some(doc) = self.documents.get_mut(uri) {
            doc.file_label = file_label;
            doc.findings = findings;
        }
        publish_diagnostics(writer, uri, version, diagnostics)
    }

    fn relative_path(&self, file_path: &Path) -> Option<String> {
        let root = self.root.as_ref()?;
        path_relative_to_root(root, file_path)
    }

    fn file_label(&self, file_path: &Path) -> String {
        self.relative_path(file_path)
            .unwrap_or_else(|| normalize_rel_path(&file_path.to_string_lossy()))
    }

    fn handle_code_action(&mut self, params: &Value) -> Value {
        if !allows_quickfix(params) {
            return Value::Array(Vec::new());
        }
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Value::Array(Vec::new());
        };
        let Some(requested_range) = params
            .get("range")
            .and_then(|r| serde_json::from_value::<LspRange>(r.clone()).ok())
        else {
            return Value::Array(Vec::new());
        };
        if !self.documents.contains_key(uri) {
            return Value::Array(Vec::new());
        }

        self.ensure_utilities();
        if self
            .documents
            .get(uri)
            .is_some_and(|doc| doc.language.family() == LanguageFamily::CCpp)
        {
            self.ensure_header_macros();
        }
        let utilities = self.utilities.as_deref().unwrap_or(&[]);
        let empty_macros = HeaderMacros::default();
        let header_macros = self.header_macros().unwrap_or(&empty_macros);
        let Some(doc) = self.documents.get(uri) else {
            return Value::Array(Vec::new());
        };

        let index = LineIndex::new(&doc.text);
        let eol = if doc.text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let comment_prefix = if doc.language == Language::Python {
            "#"
        } else {
            "//"
        };
        let ctx = SuppressionContext {
            uri,
            doc,
            index: &index,
            utilities,
            header_macros,
            config: &self.config,
            comment_prefix,
            eol,
        };

        let mut actions = Vec::new();
        for finding in &doc.findings {
            let finding_range = index.range(finding.span.start_byte, finding.span.end_byte);
            if !finding_range.overlaps(requested_range) {
                continue;
            }
            let diagnostic = finding_to_diagnostic(&index, finding);
            if let Some(action) = build_autofix_action(uri, doc, &index, finding, &diagnostic) {
                actions.push(action);
            }
            if let Some(action) = build_suppression_action(&ctx, finding, &diagnostic) {
                actions.push(action);
            }
        }

        Value::Array(actions)
    }
}

pub fn run_lsp(root: Option<PathBuf>) -> ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    match serve_io(stdin.lock(), stdout.lock(), root) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("codechisel lsp error: {err}");
            ExitCode::FAILURE
        }
    }
}

pub fn serve_io<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    cli_root: Option<PathBuf>,
) -> io::Result<ExitCode> {
    let mut server = LspServer::new(cli_root);
    loop {
        let body = match read_frame(&mut reader)? {
            ReadFrame::Eof => return Ok(ExitCode::SUCCESS),
            ReadFrame::Message(body) => body,
        };
        let msg: Value = match serde_json::from_slice(&body) {
            Ok(val) => val,
            Err(err) => {
                write_frame(
                    &mut writer,
                    &json_rpc_error(Value::Null, -32700, &format!("Parse error: {err}")),
                )?;
                continue;
            }
        };
        if let ControlFlow::Break(code) = server.handle_message(&msg, &mut writer)? {
            return Ok(code);
        }
    }
}

enum ReadFrame {
    Eof,
    Message(Vec<u8>),
}

fn read_header_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<usize> {
    buf.clear();
    let limit = (MAX_HEADER_LINE_BYTES + 1) as u64;
    let read = reader.by_ref().take(limit).read_until(b'\n', buf)?;
    if read > MAX_HEADER_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LSP header line exceeds size limit",
        ));
    }
    Ok(read)
}

fn parse_content_length_header(line: &str) -> io::Result<Option<usize>> {
    let Some((name, value)) = line.split_once(':') else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed LSP header line",
        ));
    };
    if !name.trim().eq_ignore_ascii_case("content-length") {
        return Ok(None);
    }
    let len = value
        .trim()
        .parse::<usize>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header"))?;
    if len > MAX_CONTENT_LENGTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Content-Length {len} exceeds maximum {MAX_CONTENT_LENGTH}"),
        ));
    }
    Ok(Some(len))
}

fn read_frame<R: BufRead>(reader: &mut R) -> io::Result<ReadFrame> {
    let mut line_buf = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut header_count = 0usize;

    loop {
        let read = read_header_line(reader, &mut line_buf)?;
        if read == 0 {
            return if header_count == 0 {
                Ok(ReadFrame::Eof)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in LSP headers",
                ))
            };
        }
        let line = std::str::from_utf8(&line_buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 LSP header"))?
            .trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADERS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many LSP headers",
            ));
        }
        if let Some(len) = parse_content_length_header(line)? {
            if content_length.is_some_and(|prev| prev != len) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting Content-Length headers",
                ));
            }
            content_length = Some(len);
        }
    }

    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(ReadFrame::Message(body))
}

fn write_frame<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
    writer.write_all(&payload)?;
    writer.flush()
}

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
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

fn send_show_message<W: Write>(writer: &mut W, message_type: u8, message: &str) -> io::Result<()> {
    write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": {
                "type": message_type,
                "message": message
            }
        }),
    )
}

fn publish_diagnostics<W: Write>(
    writer: &mut W,
    uri: &str,
    version: Option<i64>,
    diagnostics: Vec<Value>,
) -> io::Result<()> {
    let params = match version {
        Some(v) => json!({
            "uri": uri,
            "version": v,
            "diagnostics": diagnostics
        }),
        None => json!({
            "uri": uri,
            "diagnostics": diagnostics
        }),
    };
    write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": params
        }),
    )
}

fn parse_error_diagnostic(
    index: &LineIndex<'_>,
    parse_errors: usize,
    first_error: Option<Span>,
) -> Value {
    let range = first_error
        .map(|span| index.range(span.start_byte, span.end_byte))
        .unwrap_or_else(LspRange::zero);
    json!({
        "range": range,
        "severity": 1,
        "code": "parse-error",
        "source": "codechisel",
        "message": format!("Syntax parse error ({parse_errors} error(s)); CodeChisel analysis skipped.")
    })
}

fn finding_to_diagnostic(index: &LineIndex<'_>, finding: &Finding) -> Value {
    let severity = if finding.tier == Tier::Safe
        || matches!(finding.severity, Severity::High | Severity::Medium)
    {
        2
    } else {
        3
    };
    json!({
        "range": index.range(finding.span.start_byte, finding.span.end_byte),
        "severity": severity,
        "code": finding.rule_id,
        "source": "codechisel",
        "message": finding.message
    })
}

fn warning_to_diagnostic(index: &LineIndex<'_>, warning: &SuppressionWarning) -> Value {
    json!({
        "range": index.range(warning.span.start_byte, warning.span.end_byte),
        "severity": 2,
        "code": "suppression/invalid",
        "source": "codechisel",
        "message": warning.message
    })
}

fn allows_quickfix(params: &Value) -> bool {
    let Some(only) = params
        .get("context")
        .and_then(|c| c.get("only"))
        .and_then(Value::as_array)
    else {
        return true;
    };
    only.iter()
        .filter_map(Value::as_str)
        .any(|kind| kind == "quickfix" || kind.starts_with("quickfix."))
}

struct SuppressionContext<'a> {
    uri: &'a str,
    doc: &'a DocumentState,
    index: &'a LineIndex<'a>,
    utilities: &'a [UtilitySymbol],
    header_macros: &'a HeaderMacros,
    config: &'a ChiselConfig,
    comment_prefix: &'a str,
    eol: &'a str,
}

fn build_autofix_action(
    uri: &str,
    doc: &DocumentState,
    index: &LineIndex<'_>,
    finding: &Finding,
    diagnostic: &Value,
) -> Option<Value> {
    if finding.tier != Tier::Safe {
        return None;
    }
    let edit = finding.edit.as_ref()?;
    if !is_safe_single_edit(&doc.text, doc.language, edit) {
        return None;
    }
    let edit_range = index.range(edit.start_byte, edit.end_byte);
    Some(json!({
        "title": format!("CodeChisel: {}", finding.message),
        "kind": "quickfix",
        "diagnostics": [diagnostic],
        "isPreferred": true,
        "edit": {
            "changes": {
                uri: [{
                    "range": edit_range,
                    "newText": edit.replacement
                }]
            }
        }
    }))
}

fn preceding_backslash_byte(source: &str, insert_byte: usize) -> Option<usize> {
    let before_nl = source.get(..insert_byte)?.strip_suffix('\n')?;
    let prev = before_nl.strip_suffix('\r').unwrap_or(before_nl);
    prev.ends_with('\\').then(|| prev.len() - 1)
}

fn suppression_is_effective(
    doc: &DocumentState,
    finding: &Finding,
    insert_byte: usize,
    insert_text: &str,
    utilities: &[UtilitySymbol],
    header_macros: &HeaderMacros,
    config: &ChiselConfig,
) -> bool {
    let Some((prefix, suffix)) = doc.text.split_at_checked(insert_byte) else {
        return false;
    };
    let mut candidate = String::with_capacity(doc.text.len() + insert_text.len());
    candidate.push_str(prefix);
    candidate.push_str(insert_text);
    candidate.push_str(suffix);

    let Ok(parsed) = parse_source(&candidate, doc.language) else {
        return false;
    };
    if parsed.parse_errors > 0 {
        return false;
    }
    if doc.language == Language::Python
        && let Some(bs) = preceding_backslash_byte(&candidate, insert_byte)
        && parsed
            .tree
            .root_node()
            .descendant_for_byte_range(bs, bs + 1)
            .is_none_or(|node| node.kind() != "comment")
    {
        return false;
    }

    let options = config.analysis_options();
    let mut after_findings = analyze_tree_in_repo(
        &doc.file_label,
        &candidate,
        &parsed,
        doc.language,
        utilities,
        header_macros,
        &options,
    );
    config.apply_rule_modes(&mut after_findings);
    let shifted_line = finding.span.start_line + 1;
    !after_findings
        .iter()
        .any(|f| f.rule_id == finding.rule_id && f.span.start_line == shifted_line)
}

fn build_suppression_action(
    ctx: &SuppressionContext<'_>,
    finding: &Finding,
    diagnostic: &Value,
) -> Option<Value> {
    let target_line = finding.span.start_line.saturating_sub(1);
    let has_bom = target_line == 0 && ctx.doc.text.starts_with('\u{FEFF}');
    let insert_byte = if has_bom {
        '\u{FEFF}'.len_utf8()
    } else {
        ctx.index.line_start(target_line)?
    };
    let insert_pos = LspPosition {
        line: target_line as u32,
        character: u32::from(has_bom),
    };
    let indent = line_leading_indent(&ctx.doc.text, target_line);
    let new_text = format!(
        "{indent}{} codechisel-ignore-next-line {} -- <reason>{}",
        ctx.comment_prefix, finding.rule_id, ctx.eol
    );
    if !suppression_is_effective(
        ctx.doc,
        finding,
        insert_byte,
        &new_text,
        ctx.utilities,
        ctx.header_macros,
        ctx.config,
    ) {
        return None;
    }
    let insert_range = LspRange {
        start: insert_pos,
        end: insert_pos,
    };
    Some(json!({
        "title": format!("CodeChisel: Suppress `{}` on this line", finding.rule_id),
        "kind": "quickfix",
        "diagnostics": [diagnostic],
        "edit": {
            "changes": {
                ctx.uri: [{
                    "range": insert_range,
                    "newText": new_text
                }]
            }
        }
    }))
}

fn line_leading_indent(source: &str, zero_based_line: usize) -> &str {
    let raw_line = source.split('\n').nth(zero_based_line).unwrap_or("");
    let line = if zero_based_line == 0 {
        raw_line.strip_prefix('\u{FEFF}').unwrap_or(raw_line)
    } else {
        raw_line
    };
    let len = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &line[..len]
}

fn utilities_equal(a: &[UtilitySymbol], b: &[UtilitySymbol]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.name == y.name
                && x.normalized_name == y.normalized_name
                && x.file == y.file
                && x.line == y.line
                && x.language == y.language
        })
}

fn canonicalize_root(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

fn extract_initialize_root(params: &Value) -> Option<PathBuf> {
    if let Some(uri) = params
        .get("workspaceFolders")
        .and_then(Value::as_array)
        .and_then(|folders| folders.first())
        .and_then(|folder| folder.get("uri"))
        .and_then(Value::as_str)
        && let Some(path) = uri_to_path(uri)
    {
        return Some(path);
    }
    if let Some(uri) = params.get("rootUri").and_then(Value::as_str)
        && let Some(path) = uri_to_path(uri)
    {
        return Some(path);
    }
    params
        .get("rootPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = strip_file_scheme(uri)?;
    let (authority, raw_path) = split_file_authority(rest)?;
    let decoded_path = percent_decode_utf8(raw_path)?;

    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        let decoded_host = percent_decode_utf8(authority)?;
        return Some(PathBuf::from(format!("//{decoded_host}{decoded_path}")));
    }

    let trimmed = strip_windows_leading_slash(&decoded_path);
    Some(PathBuf::from(trimmed))
}

fn strip_file_scheme(uri: &str) -> Option<&str> {
    let prefix = uri.get(..7)?;
    if prefix.eq_ignore_ascii_case("file://") {
        Some(&uri[7..])
    } else {
        None
    }
}

fn split_file_authority(rest: &str) -> Option<(&str, &str)> {
    if rest.starts_with('/') {
        return Some(("", rest));
    }
    let slash = rest.find('/')?;
    Some((&rest[..slash], &rest[slash..]))
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_value(*bytes.get(i + 1)?)?;
            let lo = hex_value(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn strip_windows_leading_slash(path: &str) -> &str {
    let bytes = path.as_bytes();
    let is_drive = bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\');
    if is_drive { &path[1..] } else { path }
}

fn path_relative_to_root(root: &Path, file_path: &Path) -> Option<String> {
    if let Ok(rel) = file_path.strip_prefix(root) {
        return Some(normalize_rel_path(&rel.to_string_lossy()));
    }
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_file = canonicalize_unsaved(file_path);
    if let Ok(rel) = canon_file.strip_prefix(&canon_root) {
        return Some(normalize_rel_path(&rel.to_string_lossy()));
    }
    strip_comparable_prefix(&canon_root, &canon_file)
        .or_else(|| strip_comparable_prefix(root, file_path))
}

/// `canonicalize` fails for a file that is not on disk yet, so this resolves the nearest
/// folder that exists. Otherwise a workspace opened through a symlink or a Windows short name
/// would not recognize its own unsaved files.
fn canonicalize_unsaved(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(resolved) = std::fs::canonicalize(ancestor)
            && let Ok(rest) = path.strip_prefix(ancestor)
        {
            // Joining an empty path would add a trailing separator.
            return if rest.as_os_str().is_empty() {
                resolved
            } else {
                resolved.join(rest)
            };
        }
    }
    path.to_path_buf()
}

fn strip_comparable_prefix(root: &Path, file_path: &Path) -> Option<String> {
    let norm_root = canonical_comparable_path(root);
    let norm_file = canonical_comparable_path(file_path);
    let stripped = norm_file
        .strip_prefix(norm_root.as_str())?
        .strip_prefix('/')?;
    Some(normalize_rel_path(stripped))
}

/// Normalizes slashes, `\\?\UNC\` / `\\?\` verbatim prefixes, and Windows drive-letter
/// casing so unsaved in-memory URIs (which editors like VS Code emit with lowercase `c:`)
/// still match a canonical Windows workspace root.
fn canonical_comparable_path(path: &Path) -> String {
    let replaced = path.to_string_lossy().replace('\\', "/");
    if replaced
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("//?/unc/"))
    {
        return format!("//{}", &replaced[8..])
            .trim_end_matches('/')
            .to_string();
    }
    let without_verbatim = replaced
        .strip_prefix("//?/")
        .unwrap_or(replaced.as_str())
        .trim_end_matches('/');
    let mut chars = without_verbatim.chars();
    let first = chars.next();
    let second = chars.next();
    if let (Some(drive), Some(':')) = (first, second)
        && drive.is_ascii_alphabetic()
    {
        let mut out = String::with_capacity(without_verbatim.len());
        out.push(drive.to_ascii_lowercase());
        out.push(':');
        out.push_str(chars.as_str());
        return out;
    }
    without_verbatim.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(value: &Value) -> Vec<u8> {
        let mut buf = Vec::new();
        write_frame(&mut buf, value).unwrap();
        buf
    }

    #[test]
    fn decodes_windows_and_posix_file_uris() {
        assert_eq!(
            uri_to_path("file:///C:/dir/a%20b.ts"),
            Some(PathBuf::from("C:/dir/a b.ts"))
        );
        assert_eq!(
            uri_to_path("file:///c%3A/foo/bar%20baz.ts"),
            Some(PathBuf::from("c:/foo/bar baz.ts"))
        );
        assert_eq!(
            uri_to_path("file:///C:%5Cdir%5Capp.ts"),
            Some(PathBuf::from("C:\\dir\\app.ts"))
        );
        assert_eq!(
            uri_to_path("file:///C:/caf%C3%A9/app.ts"),
            Some(PathBuf::from("C:/café/app.ts"))
        );
        assert_eq!(
            uri_to_path("file:///tmp/app.py"),
            Some(PathBuf::from("/tmp/app.py"))
        );
        assert_eq!(
            uri_to_path("file://localhost/tmp/app.py"),
            Some(PathBuf::from("/tmp/app.py"))
        );
        assert_eq!(
            uri_to_path("file://server/share/mod.go"),
            Some(PathBuf::from("//server/share/mod.go"))
        );
        assert_eq!(uri_to_path("https://example.com/app.ts"), None);
        assert_eq!(uri_to_path("untitled:Untitled-1"), None);
        assert_eq!(uri_to_path("file:///broken%ZZ.ts"), None);
    }

    #[test]
    fn converts_utf8_byte_offsets_to_utf16_positions() {
        let src = "const s = \"é€😀\";\r\nreturn a > b;\r\n";
        let index = LineIndex::new(src);

        let after_quote = src.find('é').unwrap();
        assert_eq!(
            index.position(after_quote),
            LspPosition {
                line: 0,
                character: 11
            }
        );

        let after_e_acute = src.find('€').unwrap();
        assert_eq!(
            index.position(after_e_acute),
            LspPosition {
                line: 0,
                character: 12
            }
        );

        let after_euro = src.find('😀').unwrap();
        assert_eq!(
            index.position(after_euro),
            LspPosition {
                line: 0,
                character: 13
            }
        );

        let after_emoji = after_euro + '😀'.len_utf8();
        assert_eq!(
            index.position(after_emoji),
            LspPosition {
                line: 0,
                character: 15
            }
        );

        // Byte offset landing on `\n` of a `\r\n` pair stays at end of line content.
        let lf_offset = src.find('\n').unwrap();
        assert_eq!(
            index.position(lf_offset),
            LspPosition {
                line: 0,
                character: 17
            }
        );

        let line1_start = src.find("return").unwrap();
        assert_eq!(
            index.position(line1_start),
            LspPosition {
                line: 1,
                character: 0
            }
        );

        // EOF after trailing `\r\n` maps to start of final empty line.
        assert_eq!(
            index.position(src.len()),
            LspPosition {
                line: 2,
                character: 0
            }
        );

        // LineIndex::range converts byte spans to UTF-16 ranges.
        let range = index.range(line1_start, line1_start + 6);
        assert_eq!(
            range,
            LspRange {
                start: LspPosition {
                    line: 1,
                    character: 0
                },
                end: LspPosition {
                    line: 1,
                    character: 6
                }
            }
        );
    }

    #[test]
    fn range_overlap_handles_cursors_and_selections() {
        let diag = LspRange {
            start: LspPosition {
                line: 3,
                character: 2,
            },
            end: LspPosition {
                line: 3,
                character: 20,
            },
        };
        let cursor_inside = LspRange {
            start: LspPosition {
                line: 3,
                character: 10,
            },
            end: LspPosition {
                line: 3,
                character: 10,
            },
        };
        let cursor_edge = LspRange {
            start: LspPosition {
                line: 3,
                character: 2,
            },
            end: LspPosition {
                line: 3,
                character: 2,
            },
        };
        let cursor_before = LspRange {
            start: LspPosition {
                line: 3,
                character: 1,
            },
            end: LspPosition {
                line: 3,
                character: 1,
            },
        };
        let next_line = LspRange {
            start: LspPosition {
                line: 4,
                character: 0,
            },
            end: LspPosition {
                line: 4,
                character: 5,
            },
        };
        let spanning = LspRange {
            start: LspPosition {
                line: 2,
                character: 0,
            },
            end: LspPosition {
                line: 5,
                character: 0,
            },
        };

        assert!(diag.overlaps(cursor_inside));
        assert!(diag.overlaps(cursor_edge));
        assert!(diag.overlaps(spanning));
        assert!(!diag.overlaps(cursor_before));
        assert!(!diag.overlaps(next_line));
    }

    #[test]
    fn frame_reader_rejects_oversized_content_length_and_headers() {
        let huge = format!("Content-Length: {}\r\n\r\n", MAX_CONTENT_LENGTH + 1);
        let mut cursor = Cursor::new(huge.into_bytes());
        let err = read_frame(&mut cursor).err().expect("must reject >32 MB");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let long_header = format!("X-Test: {}\r\n\r\n", "a".repeat(MAX_HEADER_LINE_BYTES + 16));
        let mut cursor = Cursor::new(long_header.into_bytes());
        let err = read_frame(&mut cursor)
            .err()
            .expect("must reject oversized header line");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn exit_status_depends_on_prior_shutdown() {
        let exit_only = frame(&json!({ "jsonrpc": "2.0", "method": "exit" }));
        let mut out = Vec::new();
        let code = serve_io(Cursor::new(exit_only), &mut out, None).unwrap();
        assert_eq!(code, ExitCode::from(1));

        let mut clean = frame(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "capabilities": {} }
        }));
        clean.extend(frame(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" }),
        ));
        clean.extend(frame(&json!({ "jsonrpc": "2.0", "method": "exit" })));
        let mut out = Vec::new();
        let code = serve_io(Cursor::new(clean), &mut out, None).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[test]
    fn windows_drive_casing_and_unc_roots_match_relative_paths() {
        let rel = path_relative_to_root(
            Path::new("C:/Projects/demo"),
            Path::new("c:/Projects/demo/src/app.ts"),
        );
        assert_eq!(rel.as_deref(), Some("src/app.ts"));

        let unc_rel = path_relative_to_root(
            Path::new(r"\\?\UNC\server\share\repo"),
            Path::new("//server/share/repo/src/mod.go"),
        );
        assert_eq!(unc_rel.as_deref(), Some("src/mod.go"));
    }

    #[test]
    fn extract_initialize_root_prefers_workspace_folders_over_deprecated_fields() {
        let params = json!({
            "workspaceFolders": [{ "uri": "file:///tmp/ws-folder", "name": "ws" }],
            "rootUri": "file:///tmp/legacy-root-uri",
            "rootPath": "/tmp/legacy-root-path"
        });
        assert_eq!(
            extract_initialize_root(&params),
            Some(PathBuf::from("/tmp/ws-folder"))
        );

        let fallback = json!({
            "rootUri": "file:///tmp/legacy-root-uri",
            "rootPath": "/tmp/legacy-root-path"
        });
        assert_eq!(
            extract_initialize_root(&fallback),
            Some(PathBuf::from("/tmp/legacy-root-uri"))
        );
    }

    #[test]
    fn pre_initialize_post_shutdown_and_malformed_json_errors() {
        fn read_all_frames(bytes: &[u8]) -> Vec<Value> {
            let mut cursor = Cursor::new(bytes);
            let mut messages = Vec::new();
            while let ReadFrame::Message(body) = read_frame(&mut cursor).unwrap() {
                messages.push(serde_json::from_slice(&body).unwrap());
            }
            messages
        }

        let mut input = Vec::new();
        // Pre-initialize notification is dropped silently.
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {}
        })));
        // Pre-initialize request returns -32002.
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "shutdown"
        })));
        // Malformed JSON frame returns -32700 and server recovers cleanly.
        let bad_body = b"{not valid json";
        input.extend(format!("Content-Length: {}\r\n\r\n", bad_body.len()).into_bytes());
        input.extend(bad_body);
        // Valid initialize succeeds after malformed JSON.
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "capabilities": {} }
        })));
        // Shutdown succeeds.
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "shutdown"
        })));
        // Post-shutdown request returns -32600.
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/codeAction",
            "params": {}
        })));
        input.extend(frame(&json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut out = Vec::new();
        let code = serve_io(Cursor::new(input), &mut out, None).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);

        let responses = read_all_frames(&out);
        assert_eq!(responses.len(), 5, "unexpected responses: {responses:?}");
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["error"]["code"], -32002);
        assert_eq!(responses[1]["id"], Value::Null);
        assert_eq!(responses[1]["error"]["code"], -32700);
        assert_eq!(responses[2]["id"], 2);
        assert!(responses[2]["result"]["capabilities"].is_object());
        assert_eq!(responses[3]["id"], 3);
        assert!(responses[3]["result"].is_null());
        assert_eq!(responses[4]["id"], 4);
        assert_eq!(responses[4]["error"]["code"], -32600);
    }

    #[test]
    fn unsaved_files_match_a_root_opened_through_an_alias() {
        let base =
            std::env::temp_dir().join(format!("codechisel-lsp-alias-{}", std::process::id()));
        let (real, alias) = (base.join("real"), base.join("alias"));
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        // A junction, unlike a symlink, needs no special rights on Windows.
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .args([&alias, &real])
                .output()
                .unwrap()
                .status
                .success()
        );

        let root = canonicalize_root(alias.clone());
        let unsaved = path_relative_to_root(&root, &alias.join("generated/new.ts"));
        let outside = path_relative_to_root(&root, &base.join("other/new.ts"));

        #[cfg(windows)]
        std::fs::remove_dir(&alias).unwrap();
        #[cfg(unix)]
        std::fs::remove_file(&alias).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(unsaved.as_deref(), Some("generated/new.ts"));
        assert_eq!(outside, None);
    }
}
