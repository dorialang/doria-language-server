use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use doriac::build_plan::UnsafePolicy;
use doriac::builtins::Builtin;
use doriac::diagnostics::{
    prepare_diagnostics, Diagnostic, DiagnosticFix, DiagnosticSeverity, DiagnosticSource,
    FixApplicability, FixEdit, LabelRole,
};
use doriac::incremental::{CompilationSession, IncrementalFacts};
use doriac::lexer::{Token, TokenKind};
use doriac::names::{
    CompilationContext, Edition, GlobalSymbolKind, PackageIdentity, SourceIdentity,
};
use doriac::source::{SourceId, Span};
use doriac::syntax::CompletionContext;
use doriac::testing::SourceSemanticContext;

mod analysis;
mod baton_discovery;
mod compiler_known_types;
mod file_uri;
mod project;
mod workspace_graph;
mod workspace_index;

use analysis::{
    documentation_comment_template, AnalysisSnapshot, ImportCandidate, MissingCallable,
    MissingCallableTarget, SemanticCompletion, SemanticImport,
};
use baton_discovery::{baton_project_root, DiscoveryRequest, ProjectDiscovery};
use doriac::string_surface::{self, StringMemberKind};
use file_uri::file_uri_to_path;
use project::{ProjectDocument, SourceEditPolicy};
use workspace_graph::{
    analyze_open_graph, analyze_project_graph, project_contains_source, GraphDocument, OpenSource,
};
use workspace_index::{
    IndexedEdit, IndexedLocation, OpenDocumentIndex, ParameterLocations, SupertypeCandidate,
    TypeViewpoint,
};

/// The workspace command an editor's new-type dialog uses to list the types
/// the new declaration may extend and implement.
const SUPERTYPE_CANDIDATES_COMMAND: &str = "doria.supertypeCandidates";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const BUILTINS: &[Builtin] = &[
    Builtin::Panic,
    Builtin::ReadLine,
    Builtin::Sprintf,
    Builtin::Printf,
    Builtin::ReadFile,
    Builtin::WriteFile,
    Builtin::AppendFile,
    Builtin::WriteStderr,
    Builtin::ReadFileBytes,
    Builtin::WriteFileBytes,
    Builtin::AppendFileBytes,
    Builtin::ReadStdinBytes,
    Builtin::WriteStdoutBytes,
    Builtin::WriteStderrBytes,
];

pub fn toolchain_version() -> &'static str {
    doriac::TOOLCHAIN_VERSION
}

pub fn run_cli<I, S>(arguments: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let arguments = arguments
        .into_iter()
        .map(|argument| argument.as_ref().to_string())
        .collect::<Vec<_>>();
    match arguments.as_slice() {
        [argument] if argument == "--version" || argument == "-V" => {
            println!(
                "doria-lsp {} (Doria {})",
                SERVER_VERSION,
                toolchain_version()
            );
            ExitCode::SUCCESS
        }
        [argument, format] if argument == "--version" && format == "--json" => {
            println!(
                "{}",
                json!({
                    "schema": 1,
                    "component": "doria-lsp",
                    "version": SERVER_VERSION,
                    "toolchainVersion": toolchain_version(),
                    "compilerCommit": doriac::BUILD_COMMIT,
                })
            );
            ExitCode::SUCCESS
        }
        [argument] if argument == "--help" || argument == "-h" => {
            println!(
                "doria-lsp [--version [--json]]\n\nWithout arguments, starts the Doria language server over stdio."
            );
            ExitCode::SUCCESS
        }
        [argument, ..] => {
            eprintln!("unknown argument: {argument}");
            ExitCode::from(2)
        }
        [] => match run_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("{message}");
                ExitCode::FAILURE
            }
        },
    }
}

#[derive(Debug, Clone)]
struct Document {
    text: String,
    version: Option<i64>,
    analysis: AnalysisSnapshot,
    source_id: SourceId,
    source_identity: SourceIdentity,
    display_path: String,
}

impl Document {
    #[cfg(test)]
    fn new(uri: &str, text: String, version: Option<i64>) -> Self {
        Self::with_context(uri, text, version, CompilationContext::standalone(uri))
    }

    fn with_context(
        uri: &str,
        text: String,
        version: Option<i64>,
        context: CompilationContext,
    ) -> Self {
        Self::with_source_context(
            uri,
            text,
            version,
            SourceSemanticContext::standalone(context),
        )
    }

    fn with_source_context(
        uri: &str,
        text: String,
        version: Option<i64>,
        source_context: SourceSemanticContext,
    ) -> Self {
        let source_identity = source_context.compilation.source.clone();
        let analysis = AnalysisSnapshot::analyze_with_source_context(uri, &text, source_context);
        Self {
            text,
            version,
            analysis,
            source_id: SourceId::default(),
            source_identity,
            display_path: uri.to_string(),
        }
    }

    fn from_graph(graph: GraphDocument, version: Option<i64>) -> Self {
        Self {
            text: graph.text,
            version,
            analysis: graph.analysis,
            source_id: graph.source_id,
            source_identity: graph.source_identity,
            display_path: graph.display_path,
        }
    }
}

#[derive(Debug, Clone)]
struct WorkspaceRoot {
    uri: String,
    package: String,
}

#[derive(Default)]
struct Server {
    documents: HashMap<String, Document>,
    project_documents: HashMap<String, Document>,
    workspace_roots: Vec<WorkspaceRoot>,
    workspace_sessions: HashMap<String, CompilationSession>,
    projects: HashMap<String, ProjectDocument>,
    source_edit_policies: HashMap<String, SourceEditPolicy>,
    baton_override: Option<String>,
    supports_dynamic_watching: bool,
    /// The client accepts an InsertReplaceEdit, so it can choose between
    /// inserting before and replacing the rest of a name.
    supports_insert_replace: bool,
    project_discovery: ProjectDiscovery,
    project_status_messages: HashMap<String, String>,
    project_watcher_registrations: HashMap<String, String>,
    published_diagnostics: HashMap<String, Value>,
    source_uris: HashMap<String, String>,
    incremental_facts: HashMap<String, IncrementalFacts>,
    include_edges: HashMap<String, Vec<(SourceIdentity, SourceIdentity)>>,
    document_index: OpenDocumentIndex,
}

pub fn run_stdio() -> Result<(), String> {
    let stdout = io::stdout();
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut server = Server::default();

    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = io::BufReader::new(stdin.lock());
        loop {
            let message = read_message(&mut reader);
            let finished = matches!(message, Ok(None) | Err(_));
            if sender.send(message).is_err() || finished {
                break;
            }
        }
    });

    loop {
        match receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(Some(body))) => {
                let message = serde_json::from_slice::<Value>(&body)
                    .map_err(|error| format!("failed to parse LSP message: {error}"))?;
                if !server.handle_message(message, &mut writer)? {
                    break;
                }
                writer
                    .flush()
                    .map_err(|error| format!("failed to flush LSP response: {error}"))?;
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if server.poll_project_discovery(&mut writer)? {
                    writer.flush().map_err(|error| {
                        format!("failed to flush project discovery updates: {error}")
                    })?;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    Ok(())
}

pub fn byte_offset_to_position(text: &str, offset: usize) -> LspPosition {
    let clamped = offset.min(text.len());
    let mut line = 0_u32;
    let mut character = 0_u32;

    for (byte_index, ch) in text.char_indices() {
        if byte_index >= clamped {
            break;
        }

        if ch == '\n' {
            line += 1;
            character = 0;
        } else {
            character += ch.len_utf16() as u32;
        }
    }

    LspPosition { line, character }
}

pub fn position_to_byte_offset(text: &str, line: u32, character: u32) -> usize {
    let mut current_line = 0_u32;
    let mut current_character = 0_u32;

    for (byte_index, ch) in text.char_indices() {
        if current_line == line && current_character >= character {
            return byte_index;
        }

        if ch == '\n' {
            if current_line == line {
                return byte_index;
            }
            current_line += 1;
            current_character = 0;
            continue;
        }

        if current_line == line {
            let next_character = current_character + ch.len_utf16() as u32;
            if next_character > character {
                return byte_index;
            }
            current_character = next_character;
        }
    }

    text.len()
}

pub fn diagnostics_for_document(uri: &str, text: &str) -> Vec<Value> {
    let snapshot = AnalysisSnapshot::analyze(uri, text);
    diagnostics_to_lsp(uri, text, snapshot.diagnostics())
}

fn diagnostics_to_lsp(uri: &str, text: &str, diagnostics: &[Diagnostic]) -> Vec<Value> {
    prepare_diagnostics(diagnostics)
        .iter()
        .map(|diagnostic| diagnostic_to_lsp(uri, text, diagnostic))
        .collect()
}

pub fn code_actions_for_document(uri: &str, text: &str) -> Vec<Value> {
    prepare_diagnostics(AnalysisSnapshot::analyze(uri, text).diagnostics())
        .iter()
        .flat_map(|diagnostic| {
            diagnostic
                .fixes
                .iter()
                .filter_map(move |fix| code_action_for_fix(uri, text, diagnostic, fix))
        })
        .collect()
}

fn code_action_for_fix(
    uri: &str,
    text: &str,
    diagnostic: &Diagnostic,
    fix: &DiagnosticFix,
) -> Option<Value> {
    if fix.applicability != FixApplicability::MachineApplicable
        || fix
            .edits
            .iter()
            .any(|edit| !matches!(&edit.source, DiagnosticSource::Current))
        || edits_overlap(&fix.edits)
    {
        return None;
    }
    let mut changes = serde_json::Map::new();
    for edit in &fix.edits {
        let lsp_edit = json!({
            "range": span_to_range(text, edit.span),
            "newText": edit.replacement,
        });
        changes
            .entry(uri.to_string())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("code-action change is always an array")
            .push(lsp_edit);
    }

    Some(json!({
        "title": fix.title,
        "kind": "quickfix",
        "diagnostics": [diagnostic_to_lsp(uri, text, diagnostic)],
        "isPreferred": true,
        "edit": {
            "changes": changes,
        },
    }))
}

fn edits_overlap(edits: &[FixEdit]) -> bool {
    let mut spans = edits.iter().map(|edit| edit.span).collect::<Vec<_>>();
    spans.sort_by_key(|span| (span.start, span.end));
    spans.windows(2).any(|pair| {
        pair[1].start < pair[0].end
            || (pair[0].start == pair[0].end
                && pair[1].start == pair[1].end
                && pair[0].start == pair[1].start)
    })
}

impl Server {
    fn handle_message<W: Write>(&mut self, message: Value, writer: &mut W) -> Result<bool, String> {
        self.poll_project_discovery(writer)?;
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return Ok(true);
        };

        let id = message.get("id").cloned();
        match method {
            "initialize" => {
                self.supports_insert_replace = message
                    .get("params")
                    .and_then(|params| {
                        params.pointer(
                        "/capabilities/textDocument/completion/completionItem/insertReplaceSupport",
                    )
                    })
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.supports_dynamic_watching = message
                    .get("params")
                    .and_then(|params| params.get("capabilities"))
                    .and_then(|capabilities| capabilities.get("workspace"))
                    .and_then(|workspace| workspace.get("didChangeWatchedFiles"))
                    .and_then(|watching| watching.get("dynamicRegistration"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.baton_override = message
                    .get("params")
                    .and_then(|params| params.get("initializationOptions"))
                    .and_then(|options| options.get("batonPath"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .map(str::to_string);
                self.configure_workspace_roots(message.get("params"));
                self.schedule_all_project_refreshes(Duration::ZERO);
                if let Some(id) = id {
                    send_response(writer, id, initialize_result())?;
                }
            }
            "initialized" if self.supports_dynamic_watching => register_project_watchers(writer)?,
            "initialized" => {}
            "shutdown" => {
                if let Some(id) = id {
                    send_response(writer, id, Value::Null)?;
                }
            }
            "exit" => return Ok(false),
            "textDocument/didOpen" => self.did_open(message.get("params"), writer)?,
            "textDocument/didChange" => self.did_change(message.get("params"), writer)?,
            "textDocument/didSave" => self.did_save(message.get("params"), writer)?,
            "textDocument/didClose" => self.did_close(message.get("params"), writer)?,
            "workspace/didChangeWorkspaceFolders" => {
                self.did_change_workspace_folders(message.get("params"), writer)?
            }
            "workspace/didChangeWatchedFiles" => {
                self.did_change_watched_files(message.get("params"))
            }
            "workspace/executeCommand" => {
                let command = message
                    .get("params")
                    .and_then(|params| params.get("command"))
                    .and_then(Value::as_str);
                if command == Some("doria.refreshProject") {
                    self.schedule_all_project_refreshes(Duration::ZERO);
                    if let Some(id) = id {
                        send_response(writer, id, Value::Null)?;
                    }
                } else if command == Some(SUPERTYPE_CANDIDATES_COMMAND) {
                    if let Some(id) = id {
                        match self.supertype_candidates(message.get("params")) {
                            Ok(candidates) => send_response(writer, id, candidates)?,
                            Err(error) => send_error(writer, id, -32602, error)?,
                        }
                    }
                } else if let Some(id) = id {
                    send_error(
                        writer,
                        id,
                        -32602,
                        "unknown Doria workspace command".to_string(),
                    )?;
                }
            }
            "textDocument/completion" => {
                if let Some(id) = id {
                    let completion = with_markdown(self.completion(message.get("params")));
                    send_response(writer, id, completion)?;
                }
            }
            "textDocument/hover" => {
                if let Some(id) = id {
                    let hover = self.hover(message.get("params"));
                    send_response(writer, id, hover.unwrap_or(Value::Null))?;
                }
            }
            "textDocument/signatureHelp" => {
                if let Some(id) = id {
                    send_response(writer, id, self.signature_help(message.get("params")))?;
                }
            }
            "textDocument/onTypeFormatting" => {
                if let Some(id) = id {
                    send_response(writer, id, self.on_type_formatting(message.get("params")))?;
                }
            }
            "textDocument/codeAction" => {
                if let Some(id) = id {
                    let actions = self.code_actions(message.get("params"));
                    send_response(writer, id, actions)?;
                }
            }
            "textDocument/references" => {
                if let Some(id) = id {
                    send_response(writer, id, self.references(message.get("params")))?;
                }
            }
            "textDocument/documentSymbol" => {
                if let Some(id) = id {
                    send_response(writer, id, self.document_symbols(message.get("params")))?;
                }
            }
            "workspace/symbol" => {
                if let Some(id) = id {
                    send_response(writer, id, self.workspace_symbols(message.get("params")))?;
                }
            }
            "textDocument/definition" => {
                if let Some(id) = id {
                    send_response(writer, id, self.definition(message.get("params")))?;
                }
            }
            "textDocument/implementation" => {
                if let Some(id) = id {
                    send_response(writer, id, self.implementation(message.get("params")))?;
                }
            }
            "textDocument/rename" => {
                if let Some(id) = id {
                    send_response(writer, id, self.rename(message.get("params")))?;
                }
            }
            "textDocument/semanticTokens/full" => {
                if let Some(id) = id {
                    send_response(writer, id, self.semantic_tokens(message.get("params")))?;
                }
            }
            _ => {
                if let Some(id) = id {
                    send_error(
                        writer,
                        id,
                        -32601,
                        format!("method `{method}` is not supported"),
                    )?;
                }
            }
        }

        Ok(true)
    }

    fn did_open<W: Write>(&mut self, params: Option<&Value>, writer: &mut W) -> Result<(), String> {
        let Some(text_document) = params.and_then(|params| params.get("textDocument")) else {
            return Ok(());
        };
        let Some(uri) = text_document.get("uri").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(text) = text_document.get("text").and_then(Value::as_str) else {
            return Ok(());
        };
        let version = text_document.get("version").and_then(Value::as_i64);

        let document = self.document_from_text(uri, text.to_string(), version);
        self.documents.insert(uri.to_string(), document);
        self.adopt_document_project(uri);
        self.reanalyze_documents();
        self.publish_all_diagnostics(writer)
    }

    /// Discover the Baton project a document belongs to when no workspace root
    /// covers it — for example when the editor opened a folder of several
    /// projects, or a file from outside the opened folder. Without this the
    /// document is analysed alongside the open buffers only, and every name
    /// declared in an unopened file of its project is reported as unknown.
    ///
    /// A workspace root that already lies inside a Baton project is discovered
    /// from that root, which also covers the members of a Baton workspace, so
    /// documents under it need nothing more.
    fn adopt_document_project(&mut self, uri: &str) {
        let Some(directory) =
            file_uri_to_path(uri).and_then(|path| path.parent().map(Path::to_path_buf))
        else {
            return;
        };
        let Some(project) = baton_project_root(&directory) else {
            return;
        };
        let project_uri = normalize_root_uri(&file_uri::path_to_file_uri(&project));
        if self
            .workspace_roots
            .iter()
            .any(|root| root.uri == project_uri)
        {
            return;
        }
        let covered = self
            .workspace_roots
            .iter()
            .filter(|root| uri_is_within(uri, &root.uri))
            .any(|root| {
                file_uri_to_path(&root.uri)
                    .and_then(|root| baton_project_root(&root))
                    .is_some()
            });
        if covered {
            return;
        }
        self.workspace_roots.push(WorkspaceRoot {
            package: tooling_package_name("workspace", &project_uri),
            uri: project_uri.clone(),
        });
        self.workspace_roots
            .sort_by(|left, right| left.uri.cmp(&right.uri));
        self.schedule_project_refresh(&project_uri, Duration::ZERO);
    }

    fn on_type_formatting(&self, params: Option<&Value>) -> Value {
        let Some(params) = params else {
            return json!([]);
        };
        if params.get("ch").and_then(Value::as_str) != Some("\n") {
            return json!([]);
        }
        let Some(uri) = params
            .get("textDocument")
            .and_then(|document| document.get("uri"))
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(document) = self.documents.get(uri) else {
            return json!([]);
        };
        let Some(line) = params
            .get("position")
            .and_then(|position| position.get("line"))
            .and_then(Value::as_u64)
        else {
            return json!([]);
        };
        let Some(character) = params
            .get("position")
            .and_then(|position| position.get("character"))
            .and_then(Value::as_u64)
        else {
            return json!([]);
        };
        let offset = position_to_byte_offset(&document.text, line as u32, character as u32);
        documentation_comment_edits(&document.text, offset)
            .into_iter()
            .map(|edit| {
                json!({
                    "range": span_to_range(&document.text, edit.span),
                    "newText": edit.new_text,
                })
            })
            .collect()
    }

    fn did_change<W: Write>(
        &mut self,
        params: Option<&Value>,
        writer: &mut W,
    ) -> Result<(), String> {
        let Some(params) = params else {
            return Ok(());
        };
        let Some(text_document) = params.get("textDocument") else {
            return Ok(());
        };
        let Some(uri) = text_document.get("uri").and_then(Value::as_str) else {
            return Ok(());
        };
        let version = text_document.get("version").and_then(Value::as_i64);
        let Some(changes) = params.get("contentChanges").and_then(Value::as_array) else {
            return Ok(());
        };
        let Some(text) = changes
            .last()
            .and_then(|change| change.get("text"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };

        let document = self.document_from_text(uri, text.to_string(), version);
        self.documents.insert(uri.to_string(), document);
        self.reanalyze_documents();
        self.publish_all_diagnostics(writer)
    }

    fn did_save<W: Write>(&mut self, params: Option<&Value>, writer: &mut W) -> Result<(), String> {
        let Some(text_document) = params.and_then(|params| params.get("textDocument")) else {
            return Ok(());
        };
        let Some(uri) = text_document.get("uri").and_then(Value::as_str) else {
            return Ok(());
        };

        if let Some(text) = params
            .and_then(|params| params.get("text"))
            .and_then(Value::as_str)
        {
            let version = self
                .documents
                .get(uri)
                .and_then(|document| document.version);
            let document = self.document_from_text(uri, text.to_string(), version);
            self.documents.insert(uri.to_string(), document);
        }

        self.reanalyze_documents();
        self.publish_all_diagnostics(writer)
    }

    fn did_close<W: Write>(
        &mut self,
        params: Option<&Value>,
        writer: &mut W,
    ) -> Result<(), String> {
        let Some(text_document) = params.and_then(|params| params.get("textDocument")) else {
            return Ok(());
        };
        let Some(uri) = text_document.get("uri").and_then(Value::as_str) else {
            return Ok(());
        };

        self.documents.remove(uri);
        self.reanalyze_documents();
        self.publish_all_diagnostics(writer)
    }

    fn prepared_document_diagnostics(&self, uri: &str) -> Vec<Diagnostic> {
        // Cause identities are graph-local. Publication and actions must prepare
        // the same groups independently, before projecting them to editor ranges.
        if let Some(groups) = self.document_index.diagnostic_groups(uri) {
            return groups
                .iter()
                .flat_map(|group| prepare_diagnostics(group))
                .collect();
        }
        self.document(uri)
            .map(|document| prepare_diagnostics(document.analysis.diagnostics()))
            .unwrap_or_default()
    }

    fn publish_diagnostics<W: Write>(&mut self, uri: &str, writer: &mut W) -> Result<(), String> {
        let Some(document) = self.document(uri) else {
            return Ok(());
        };

        let mut diagnostics = Vec::new();
        for diagnostic in self.prepared_document_diagnostics(uri) {
            let value = self.graph_diagnostic_to_lsp(uri, &diagnostic);
            if !diagnostics.contains(&value) {
                diagnostics.push(value);
            }
        }
        let mut params = json!({
            "uri": uri,
            "diagnostics": diagnostics,
        });

        if let Some(version) = document.version {
            params["version"] = json!(version);
        }

        if self.published_diagnostics.get(uri) == Some(&params) {
            return Ok(());
        }
        send_notification(writer, "textDocument/publishDiagnostics", params.clone())?;
        self.published_diagnostics.insert(uri.to_string(), params);
        Ok(())
    }

    fn publish_all_diagnostics<W: Write>(&mut self, writer: &mut W) -> Result<(), String> {
        let mut uris = self
            .all_documents()
            .map(|(uri, _)| uri.clone())
            .collect::<Vec<_>>();
        uris.sort();
        let active = uris.iter().cloned().collect::<HashSet<_>>();
        let mut removed = self
            .published_diagnostics
            .keys()
            .filter(|uri| !active.contains(*uri))
            .cloned()
            .collect::<Vec<_>>();
        removed.sort();
        for uri in removed {
            send_notification(
                writer,
                "textDocument/publishDiagnostics",
                json!({ "uri": uri, "diagnostics": [] }),
            )?;
            self.published_diagnostics.remove(&uri);
        }
        for uri in uris {
            self.publish_diagnostics(&uri, writer)?;
        }
        Ok(())
    }

    fn graph_diagnostic_to_lsp(&self, uri: &str, diagnostic: &Diagnostic) -> Value {
        let selected = diagnostic
            .labels
            .iter()
            .enumerate()
            .find(|(_, label)| label.role == LabelRole::Primary)
            .or_else(|| diagnostic.labels.iter().enumerate().next());
        let primary_span = selected.map_or(diagnostic.span, |(_, label)| label.span);
        let primary_uri = selected
            .and_then(|(_, label)| self.diagnostic_location_uri(uri, &label.source, label.span))
            .unwrap_or_else(|| uri.to_string());
        let message = diagnostic_message(diagnostic);
        let text = self
            .document(&primary_uri)
            .map_or("", |document| document.text.as_str());
        let mut value = json!({
            "range": span_to_range(text, primary_span),
            "severity": lsp_severity(diagnostic.severity),
            "code": diagnostic.code,
            "source": "doriac",
            "message": message,
            "codeDescription": diagnostic.documentation.as_ref().and_then(|docs| {
                docs.url.as_ref().map(|url| json!({ "href": url }))
            }),
        });
        value["data"] = json!({
            "kind": diagnostic.kind.as_str(),
            "developmentOnly": diagnostic.development_only,
            "causeId": diagnostic.cause_id,
            "fixes": diagnostic.fixes.iter().map(|fix| json!({
                "title": fix.title,
                "applicability": fix.applicability.as_str(),
                "edits": fix.edits.iter().filter_map(|edit| {
                    let edit_uri = self.diagnostic_location_uri(uri, &edit.source, edit.span)?;
                    if !self.source_is_editable(&edit_uri) {
                        return None;
                    }
                    let edit_text = self.document(&edit_uri)?.text.as_str();
                    Some(json!({
                        "uri": edit_uri,
                        "range": span_to_range(edit_text, edit.span),
                        "newText": edit.replacement,
                    }))
                }).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        });
        if let Some((edit_uri, edit)) = diagnostic.fixes.iter().find_map(|fix| {
            let [edit] = fix.edits.as_slice() else {
                return None;
            };
            if fix.applicability != FixApplicability::MachineApplicable {
                return None;
            }
            self.diagnostic_location_uri(uri, &edit.source, edit.span)
                .map(|edit_uri| (edit_uri, edit))
        }) {
            if let Some(edit_text) = self
                .source_is_editable(&edit_uri)
                .then(|| self.document(&edit_uri))
                .flatten()
                .map(|document| &document.text)
            {
                value["data"]["fix"] = json!({
                    "uri": edit_uri,
                    "range": span_to_range(edit_text, edit.span),
                    "newText": edit.replacement,
                });
            }
        }
        let related = diagnostic
            .labels
            .iter()
            .enumerate()
            .filter(|(index, _)| selected.map(|(selected, _)| selected) != Some(*index))
            .filter_map(|(_, label)| {
                let related_uri = self.diagnostic_location_uri(uri, &label.source, label.span)?;
                let related_text = self.document(&related_uri)?.text.as_str();
                Some(json!({
                    "location": {
                        "uri": related_uri,
                        "range": span_to_range(related_text, label.span),
                    },
                    "message": label.message,
                }))
            })
            .collect::<Vec<_>>();
        if !related.is_empty() {
            value["relatedInformation"] = Value::Array(related);
        }
        value
    }

    fn graph_code_action(
        &self,
        uri: &str,
        diagnostic: &Diagnostic,
        fix: &DiagnosticFix,
    ) -> Option<Value> {
        if fix.applicability != FixApplicability::MachineApplicable {
            return None;
        }
        let mut edits_by_uri = HashMap::<String, Vec<&FixEdit>>::new();
        for edit in &fix.edits {
            let edit_uri = self.diagnostic_location_uri(uri, &edit.source, edit.span)?;
            if !self.source_is_editable(&edit_uri) {
                return None;
            }
            self.document(&edit_uri)?;
            edits_by_uri.entry(edit_uri).or_default().push(edit);
        }
        if edits_by_uri.values().any(|edits| {
            edits_overlap(&edits.iter().map(|edit| (*edit).clone()).collect::<Vec<_>>())
        }) {
            return None;
        }
        let mut changes = serde_json::Map::new();
        for (edit_uri, edits) in edits_by_uri {
            let text = &self.document(&edit_uri)?.text;
            changes.insert(
                edit_uri,
                Value::Array(
                    edits
                        .into_iter()
                        .map(|edit| {
                            json!({
                                "range": span_to_range(text, edit.span),
                                "newText": edit.replacement,
                            })
                        })
                        .collect(),
                ),
            );
        }
        Some(json!({
            "title": fix.title,
            "kind": "quickfix",
            "diagnostics": [self.graph_diagnostic_to_lsp(uri, diagnostic)],
            "isPreferred": true,
            "edit": { "changes": changes },
        }))
    }

    fn diagnostic_location_uri(
        &self,
        current_uri: &str,
        source: &DiagnosticSource,
        span: Span,
    ) -> Option<String> {
        match source {
            DiagnosticSource::Current => Some(current_uri.to_string()),
            DiagnosticSource::Path(path) => self
                .source_uris
                .get(path)
                .cloned()
                .or_else(|| path.contains("://").then(|| path.clone()))
                .or_else(|| self.source_uri_in_current_package(current_uri, span.source)),
            DiagnosticSource::Unavailable => {
                self.source_uri_in_current_package(current_uri, span.source)
            }
        }
    }

    fn source_uri_in_current_package(
        &self,
        current_uri: &str,
        source_id: SourceId,
    ) -> Option<String> {
        let package = &self
            .document(current_uri)?
            .analysis
            .compilation_context()
            .package;
        self.all_documents().find_map(|(uri, document)| {
            (document.source_id == source_id
                && document.analysis.compilation_context().package == *package)
                .then(|| uri.clone())
        })
    }

    fn hover(&self, params: Option<&Value>) -> Option<Value> {
        let params = params?;
        let uri = params
            .get("textDocument")
            .and_then(|text_document| text_document.get("uri"))
            .and_then(Value::as_str)?;
        let line = params
            .get("position")
            .and_then(|position| position.get("line"))
            .and_then(Value::as_u64)? as u32;
        let character = params
            .get("position")
            .and_then(|position| position.get("character"))
            .and_then(Value::as_u64)? as u32;
        let document = self.document(uri)?;
        let offset = position_to_byte_offset(&document.text, line, character);
        if let Some(hover) = self
            .document_index
            .composed_presentation(uri)
            .and_then(|view| view.hover(offset))
        {
            return Some(json!({
                "contents": { "kind": "markdown", "value": hover.markdown },
                "range": span_to_range(&document.text, hover.span),
            }));
        }
        if let Some(hover) = document.analysis.namespace_hover_at_offset(offset) {
            return Some(json!({
                "contents": {
                    "kind": "markdown",
                    "value": hover.markdown,
                },
                "range": span_to_range(&document.text, hover.span),
            }));
        }
        let indexed = self.document_index.hover(uri, offset);
        if let Some(locations) = self
            .document_index
            .property_accessor_definitions(uri, offset)
            .or_else(|| self.document_index.contract_definitions(uri, offset))
        {
            // Call-site compiler substitutions take precedence over authored generic origins.
            if let Some(hover) = document.analysis.semantic_hover_at_offset(offset) {
                return Some(json!({
                    "contents": { "kind": "markdown", "value": hover.markdown },
                    "range": span_to_range(&document.text, hover.span),
                }));
            }
            let descriptions = locations
                .iter()
                .filter_map(|location| {
                    self.document(&location.uri)?
                        .analysis
                        .hover_at_offset(location.span.start)
                        .map(|hover| hover.markdown)
                })
                .collect::<Vec<_>>();
            if !descriptions.is_empty() {
                return Some(
                    json!({ "contents": { "kind": "markdown", "value": descriptions.join("\n\n---\n\n") } }),
                );
            }
        }
        if let Some(hover) = document.analysis.hover_at_offset(offset) {
            let mut markdown = hover.markdown;
            if let Some(added) = indexed
                .as_ref()
                .and_then(|indexed| indexed.beyond(&markdown))
            {
                markdown.push_str("\n\n---\n\n");
                markdown.push_str(&added);
            }
            return Some(json!({
                "contents": {
                    "kind": "markdown",
                    "value": markdown,
                },
                "range": span_to_range(&document.text, hover.span),
            }));
        }
        if let Some(hover) = indexed {
            return Some(json!({
                "contents": {
                    "kind": "markdown",
                    "value": hover.markdown,
                },
                "range": span_to_range(&document.text, hover.span),
            }));
        }
        hover_at_offset_with_analysis(&document.text, offset, &document.analysis)
    }

    fn signature_help(&self, params: Option<&Value>) -> Value {
        let Some((uri, document, offset)) = self.uri_document_and_offset(params) else {
            return Value::Null;
        };
        let help = self
            .document_index
            .composed_presentation(&uri)
            .and_then(|view| view.signatures(offset))
            .or_else(|| document.analysis.signature_help_at_offset(offset))
            .or_else(|| {
                let recovered =
                    AnalysisSnapshot::recover_incomplete_call_source(&uri, &document.text, offset)?;
                self.analyze_temporary_project_overlay(&uri, &recovered)
                    .unwrap_or_else(|| AnalysisSnapshot::analyze(&uri, &recovered))
                    .signature_help_at_offset(offset)
            });
        let Some(help) = help else {
            return Value::Null;
        };
        json!({
            "signatures": help.iter().map(|signature| {
                let mut information = json!({
                    "label": signature.label,
                    "activeParameter": signature.active_parameter,
                });
                if let Some(documentation) = &signature.documentation {
                    information["documentation"] = json!({
                        "kind": "markdown",
                        "value": documentation,
                    });
                }
                information
            }).collect::<Vec<_>>(),
            "activeSignature": 0,
            "activeParameter": help[0].active_parameter,
        })
    }

    fn completion(&self, params: Option<&Value>) -> Value {
        let Some((uri, document, offset)) = self.uri_document_and_offset(params) else {
            return completion_items();
        };
        // `:` and `>` are trigger characters only so that `::` and `->` open
        // completion. A lone `:` (a return type) or `>` (a comparison or a
        // generic close) opens nothing.
        let trigger = params
            .and_then(|params| params.get("context"))
            .filter(|context| context.get("triggerKind").and_then(Value::as_u64) == Some(2))
            .and_then(|context| context.get("triggerCharacter"))
            .and_then(Value::as_str);
        let before = &document.text[..offset];
        if (trigger == Some(":") && !before.ends_with("::"))
            || (trigger == Some(">") && !before.ends_with("->"))
        {
            return json!({ "isIncomplete": false, "items": [] });
        }
        let graph = self.document_index.graph_for(&uri);
        if let Some(completions) = document
            .analysis
            .compiler_test_import_completions_at_offset(&document.text, offset)
        {
            return semantic_completion_items(completions);
        }
        if let Some(context) = attribute_completion_context(&document.text, offset) {
            let completions = match context {
                AttributeCompletionContext::Name => self.document_index.attribute_completions(&uri),
                AttributeCompletionContext::Arguments {
                    attribute,
                    positional_count,
                    supplied_names,
                    named_started,
                } => self.document_index.attribute_argument_completions(
                    &uri,
                    &attribute,
                    positional_count,
                    &supplied_names,
                    named_started,
                ),
            };
            return indexed_completion_items(completions);
        }
        if let Some(completions) = self
            .document_index
            .composed_presentation(&uri)
            .and_then(|view| view.completions(offset))
        {
            return semantic_completion_items(completions);
        }
        let mut hierarchy_context = document.analysis.hierarchy_context_at_offset(offset);
        let contract_context = contract_completion_context(&document.text, offset);
        if let Some((kind, 0)) =
            contract_context.filter(|(kind, _)| *kind != GlobalSymbolKind::Class)
        {
            return indexed_completion_items(self.document_index.contract_completions(&uri, kind));
        }
        if matches!(contract_context, Some((GlobalSymbolKind::Class, 0)))
            || (contract_context.is_none() && extends_completion_context(&document.text, offset))
        {
            let mut recovered = document.text.clone();
            recovered.insert_str(offset, "__DoriaCompletionParent {}");
            let recovered = Some(
                self.analyze_temporary_project_overlay(&uri, &recovered)
                    .unwrap_or_else(|| {
                        AnalysisSnapshot::analyze_with_context(
                            &uri,
                            &recovered,
                            document.analysis.compilation_context().clone(),
                        )
                    }),
            );
            let recovered_namespace = recovered
                .as_ref()
                .and_then(|analysis| analysis.global_symbols().namespace.clone());
            let recovered_imports = recovered
                .as_ref()
                .map(|analysis| {
                    analysis
                        .global_symbols()
                        .imports
                        .iter()
                        .map(|import| (import.target.clone(), import.alias.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            return indexed_completion_items(self.document_index.open_class_completions(
                &uri,
                hierarchy_context.as_ref(),
                current_class_name_before_extends(&document.text, offset).as_deref(),
                recovered_namespace.as_deref(),
                &recovered_imports,
            ));
        }
        if parent_completion_context(&document.text, offset) {
            if let Some(completions) = document.analysis.static_completions_at_offset(offset) {
                return semantic_completion_items(completions);
            }
            let mut recovered = document.text.clone();
            recovered.insert_str(offset, "__doria_completion();");
            let analysis = self.analyze_temporary_project_overlay(&uri, &recovered);
            if let Some(completions) = analysis
                .as_ref()
                .and_then(|analysis| analysis.static_completions_at_offset(offset))
            {
                return semantic_completion_items(completions);
            }
            if hierarchy_context.is_none() {
                hierarchy_context =
                    analysis.and_then(|analysis| analysis.hierarchy_context_at_offset(offset));
            }
            return indexed_completion_items(hierarchy_context.as_ref().map_or_else(
                Vec::new,
                |context| {
                    graph.map_or_else(Vec::new, |graph| {
                        self.document_index.parent_completions(graph, context)
                    })
                },
            ));
        }
        if override_completion_context(&document.text, offset) {
            if let Some(context) = hierarchy_context
                .as_ref()
                .filter(|context| context.method.is_none())
            {
                let completions = graph.map_or_else(Vec::new, |graph| {
                    self.document_index.override_completions(graph, context)
                });
                if !completions.is_empty() {
                    return indexed_completion_items(completions);
                }
            }
        }
        if named_argument_completion_context(&document.text, offset) {
            if let Some(completions) = self
                .document_index
                .composed_presentation(&uri)
                .and_then(|view| view.named_arguments(offset))
            {
                return semantic_completion_items(completions);
            }
            if let Some(recovered) =
                AnalysisSnapshot::recover_incomplete_call_source(&uri, &document.text, offset)
            {
                let analysis = self
                    .analyze_temporary_project_overlay(&uri, &recovered)
                    .unwrap_or_else(|| {
                        AnalysisSnapshot::analyze_with_context(
                            &uri,
                            &recovered,
                            document.analysis.compilation_context().clone(),
                        )
                    });
                if let Some(completions) = analysis
                    .named_argument_completions_at_offset(offset)
                    .filter(|completions| !completions.is_empty())
                {
                    return semantic_completion_items(completions);
                }
            }
            if let Some(completions) = document
                .analysis
                .named_argument_completions_at_offset(offset)
                .filter(|completions| !completions.is_empty())
            {
                return semantic_completion_items(completions);
            }
        }
        // The compiler's parser says what may be written at the cursor and
        // which keywords it accepts there.
        let at = doriac::syntax::completion_context(&uri, &document.text, offset);
        let start = at.replace.start;
        let end = offset
            + document.text[offset..]
                .chars()
                .take_while(|character| is_identifier_character(*character))
                .map(char::len_utf8)
                .sum::<usize>();
        let names = match &at.context {
            CompletionContext::None => return json!({ "isIncomplete": false, "items": [] }),
            CompletionContext::Member => {
                return self.member_access_completions(&uri, document, start, end, offset);
            }
            CompletionContext::Static { .. } => {
                return self.static_access_completions(&uri, document, start, end, offset);
            }
            CompletionContext::Variable => {
                return self.variable_completions(&uri, document, start, end, offset);
            }
            CompletionContext::NamespacePath {
                qualifier,
                declarations_allowed,
            } => {
                return indexed_completion_items(self.document_index.namespace_path_completions(
                    &uri,
                    qualifier,
                    *declarations_allowed,
                ));
            }
            CompletionContext::TopLevel
            | CompletionContext::Statement { .. }
            | CompletionContext::Expression {
                after_operand: false,
            } => CompletionNames::All,
            CompletionContext::MemberDeclaration => CompletionNames::Types,
            CompletionContext::Type {
                new_expression: true,
                ..
            } => CompletionNames::Classes,
            CompletionContext::Type { .. } => CompletionNames::Types,
            CompletionContext::Expression {
                after_operand: true,
            }
            | CompletionContext::DeclarationName
            | CompletionContext::DirectiveKey
            | CompletionContext::Continuation => CompletionNames::None,
        };
        let mut items = Vec::new();
        if names != CompletionNames::None {
            items = self.name_completions(&uri, document, offset, &at, end, contract_context);
            items.retain(|item| names.admits(item));
        }
        let mut labels = items
            .iter()
            .filter_map(|item| item.get("label").and_then(Value::as_str))
            .map(str::to_string)
            .collect::<HashSet<_>>();
        items.extend(
            at.keywords
                .iter()
                .filter(|keyword| labels.insert((*keyword).to_string()))
                .map(|keyword| keyword_completion_item(keyword)),
        );
        json!({ "isIncomplete": false, "items": items })
    }

    /// The names, but no keywords, valid where no receiver precedes the
    /// cursor: types, functions, constants, locals, and the declarations and
    /// imports of the project and of the document being typed.
    fn name_completions(
        &self,
        uri: &str,
        document: &Document,
        offset: usize,
        at: &doriac::syntax::CursorCompletion,
        end: usize,
        contract_context: Option<(GlobalSymbolKind, usize)>,
    ) -> Vec<Value> {
        let mut items = name_completion_items(&document.analysis, offset);
        let mut labels = items
            .iter()
            .filter_map(|item| item.get("label").and_then(Value::as_str))
            .map(str::to_string)
            .collect::<HashSet<_>>();
        if let Some((kind, depth)) = contract_context.filter(|(_, depth)| *depth > 0) {
            for name in contract_argument_type_parameters(&document.text, offset, kind, depth) {
                if labels.insert(name.clone()) {
                    items.push(
                        json!({ "label": name, "kind": 25, "detail": "Doria type parameter" }),
                    );
                }
            }
        }
        // While a declaration or statement is being typed the file does not
        // parse, and the index has none of its declarations or imports.
        // Its own classes, interfaces, enums, and functions, and the names
        // it imports, come from the smallest repair the compiler parser
        // accepts.
        if doriac::parse_source(uri, document.text.as_str()).is_err() {
            let placeholder = match at.context {
                // `new` takes a class and its arguments.
                CompletionContext::Type {
                    new_expression: true,
                    ..
                } => "__DoriaCompletionType()",
                CompletionContext::Type { .. } => "__DoriaCompletionType",
                _ => COMPLETION_PLACEHOLDER,
            };
            if let Some(source) =
                repaired_completion_source(uri, &document.text, at.replace.start, end, placeholder)
            {
                let analysis = self.analyze_completion_source(uri, document, &source);
                for declaration in &analysis.global_symbols().declarations {
                    if declaration.name_span.source != analysis.source_id()
                        || !labels.insert(declaration.source_name.clone())
                    {
                        continue;
                    }
                    let hover = analysis.hover_at_offset(declaration.name_span.start);
                    let candidate = workspace_index::declaration_completion(
                        declaration,
                        hover.map(|hover| hover.markdown),
                    );
                    items.push(json!({
                        "label": candidate.label,
                        "kind": candidate.kind,
                        "detail": candidate.detail,
                        "documentation": candidate.documentation,
                    }));
                }
                for candidate in self
                    .document_index
                    .import_completions(analysis.global_symbols(), analysis.source_id())
                {
                    if labels.insert(candidate.label.clone()) {
                        items.push(json!({
                            "label": candidate.label,
                            "kind": candidate.kind,
                            "detail": candidate.detail,
                            "documentation": candidate.documentation,
                        }));
                    }
                }
            }
        }
        for candidate in self.document_index.completions(uri) {
            if labels.insert(candidate.label.clone()) {
                items.push(json!({
                    "label": candidate.label,
                    "kind": candidate.kind,
                    "detail": candidate.detail,
                    "documentation": candidate.documentation,
                    "insertText": candidate.insert_text,
                    "insertTextFormat": if candidate.snippet { 2 } else { 1 },
                }));
            }
        }
        items
    }

    /// Analyze a repaired copy of `document` with the same project and source
    /// context the document itself is analyzed with.
    fn analyze_completion_source(
        &self,
        uri: &str,
        document: &Document,
        source: &str,
    ) -> AnalysisSnapshot {
        self.analyze_temporary_project_overlay(uri, source)
            .unwrap_or_else(|| {
                document
                    .analysis
                    .source_semantic_context()
                    .cloned()
                    .map_or_else(
                        || {
                            AnalysisSnapshot::analyze_with_context(
                                uri,
                                source,
                                document.analysis.compilation_context().clone(),
                            )
                        },
                        |source_context| {
                            AnalysisSnapshot::analyze_with_source_context(
                                uri,
                                source,
                                source_context,
                            )
                        },
                    )
            })
    }

    /// After `->` or `?->` only the receiver's members are valid, so this never
    /// falls back to keywords or global names. While a member is being typed
    /// the statement is unfinished, so the compiler analyzes the smallest
    /// repair its parser accepts.
    fn member_access_completions(
        &self,
        uri: &str,
        document: &Document,
        start: usize,
        end: usize,
        offset: usize,
    ) -> Value {
        let text = &document.text;
        if let Some(completions) = document.analysis.member_completions_at_offset(offset) {
            return replacing_completion_items(
                completions,
                text,
                PartialName {
                    start,
                    cursor: offset,
                    end,
                },
                self.supports_insert_replace,
            );
        }
        // A compiler-owned expectation chain takes a call, not a property.
        if let Some(source) = repaired_completion_source(
            uri,
            text,
            start,
            end,
            &format!("{COMPLETION_PLACEHOLDER}()"),
        ) {
            if let Some(completions) = self
                .analyze_completion_source(uri, document, &source)
                .assertion_completions_at_offset(start)
            {
                return replacing_completion_items(
                    completions,
                    text,
                    PartialName {
                        start,
                        cursor: offset,
                        end,
                    },
                    self.supports_insert_replace,
                );
            }
        }
        if let Some(source) =
            repaired_completion_source(uri, text, start, end, COMPLETION_PLACEHOLDER)
        {
            if let Some(completions) = self
                .analyze_completion_source(uri, document, &source)
                .member_completions_at_offset(start)
            {
                return replacing_completion_items(
                    completions,
                    text,
                    PartialName {
                        start,
                        cursor: offset,
                        end,
                    },
                    self.supports_insert_replace,
                );
            }
        }
        incomplete_completion_items()
    }

    /// After `::` only static members, enum cases, and trait-adaptation targets
    /// are valid. Each production that can follow `::` is tried in turn, and
    /// the compiler parser decides which one the surrounding code is.
    fn static_access_completions(
        &self,
        uri: &str,
        document: &Document,
        start: usize,
        end: usize,
        offset: usize,
    ) -> Value {
        let text = &document.text;
        if let Some(completions) = document.analysis.static_completions_at_offset(offset) {
            return replacing_completion_items(
                completions,
                text,
                PartialName {
                    start,
                    cursor: offset,
                    end,
                },
                self.supports_insert_replace,
            );
        }
        let productions = [
            COMPLETION_PLACEHOLDER.to_string(),
            // A match arm: `Suit::| => ...`.
            format!("{COMPLETION_PLACEHOLDER} => 0"),
            // A trait adaptation: `Trait::| as alias;`.
            format!("{COMPLETION_PLACEHOLDER} as {COMPLETION_PLACEHOLDER}_alias"),
        ];
        for production in productions {
            let Some(source) = repaired_completion_source(uri, text, start, end, &production)
            else {
                continue;
            };
            if let Some(completions) = self
                .analyze_completion_source(uri, document, &source)
                .static_completions_at_offset(start)
            {
                return replacing_completion_items(
                    completions,
                    text,
                    PartialName {
                        start,
                        cursor: offset,
                        end,
                    },
                    self.supports_insert_replace,
                );
            }
        }
        incomplete_completion_items()
    }

    /// A `$` name is a variable, so only the variables visible at the cursor
    /// are offered.
    fn variable_completions(
        &self,
        uri: &str,
        document: &Document,
        start: usize,
        end: usize,
        offset: usize,
    ) -> Value {
        let text = &document.text;
        let repaired;
        let analysis = if doriac::parse_source(uri, text.as_str()).is_ok() {
            &document.analysis
        } else if let Some(source) =
            repaired_completion_source(uri, text, start, end, &format!("${COMPLETION_PLACEHOLDER}"))
        {
            repaired = self.analyze_completion_source(uri, document, &source);
            &repaired
        } else {
            return incomplete_completion_items();
        };
        let mut variables = analysis
            .local_completions_at_offset(start)
            .into_iter()
            .map(|local| (local.label, local.detail))
            .collect::<Vec<_>>();
        if let Some(context) = analysis
            .hierarchy_context_at_offset(start)
            .filter(|context| context.method.is_some_and(|method| !method.is_static))
        {
            if !variables.iter().any(|(label, _)| label == "$this") {
                variables.insert(
                    0,
                    (
                        "$this".to_string(),
                        format!("{} $this", context.class.qualified_name),
                    ),
                );
            }
        }
        if variables.is_empty() {
            return incomplete_completion_items();
        }
        let name = PartialName {
            start,
            cursor: offset,
            end,
        };
        json!({
            "isIncomplete": false,
            "items": variables
                .into_iter()
                .map(|(label, detail)| json!({
                    "textEdit": name.edit(text, &label, self.supports_insert_replace),
                    "label": label,
                    "kind": 6,
                    "detail": detail,
                    "filterText": label,
                }))
                .collect::<Vec<_>>(),
        })
    }

    fn references(&self, params: Option<&Value>) -> Value {
        let Some((uri, document, offset)) = self.uri_document_and_offset(params) else {
            return json!([]);
        };
        let include_declaration = params
            .and_then(|params| params.get("context"))
            .and_then(|context| context.get("includeDeclaration"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if let Some(parameter) = self.document_index.parameter_locations(&uri, offset) {
            let mut locations = Vec::new();
            for declaration in &parameter.declarations {
                locations.extend(
                    self.declared_references(
                        &declaration.uri,
                        declaration.span.start,
                        include_declaration,
                    )
                    .unwrap_or_default(),
                );
            }
            if include_declaration {
                locations.extend(parameter.declarations);
            }
            locations.extend(parameter.uses);
            locations.extend(parameter.labels);
            return self.navigation_locations(workspace_index::unique_locations(locations));
        }
        if let Some(locations) = self.declared_references(&uri, offset, include_declaration) {
            return self.navigation_locations(locations);
        }
        Value::Array(
            document
                .analysis
                .reference_spans_at_offset(offset, include_declaration)
                .into_iter()
                .map(|span| json!({ "uri": &uri, "range": span_to_range(&document.text, span) }))
                .collect(),
        )
    }

    /// The references of the declaration, import or member at `offset`.
    fn declared_references(
        &self,
        uri: &str,
        offset: usize,
        include_declaration: bool,
    ) -> Option<Vec<IndexedLocation>> {
        self.document_index
            .composition_references(uri, offset, include_declaration)
            .or_else(|| {
                self.document_index
                    .contract_references(uri, offset, include_declaration)
            })
            .or_else(|| {
                let target = self.document_index.target_at(uri, offset)?;
                Some(self.document_index.references(&target, include_declaration))
            })
    }

    fn document_symbols(&self, params: Option<&Value>) -> Value {
        let Some(uri) = params
            .and_then(|params| params.get("textDocument"))
            .and_then(|document| document.get("uri"))
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(document) = self.document(uri) else {
            return json!([]);
        };
        test_document_symbols(&document.analysis, &document.text)
    }

    /// The types a declaration about to be created at `uri` may extend and
    /// implement, and the words the lexer reserves, for an editor's
    /// new-type dialog. `development` says whether the file's directory is
    /// mapped by `autoload-dev`.
    fn supertype_candidates(&self, params: Option<&Value>) -> Result<Value, String> {
        let argument = params
            .and_then(|params| params.get("arguments"))
            .and_then(Value::as_array)
            .and_then(|arguments| arguments.first())
            .ok_or("doria.supertypeCandidates needs one argument object")?;
        let uri = argument
            .get("uri")
            .and_then(Value::as_str)
            .ok_or("doria.supertypeCandidates needs the new file's `uri`")?;
        let development = argument
            .get("development")
            .and_then(Value::as_bool)
            .ok_or("doria.supertypeCandidates needs `development` as a boolean")?;
        let namespace = argument
            .get("namespace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty());
        let path = file_uri_to_path(uri).ok_or_else(|| format!("`{uri}` is not a file URI"))?;
        // The file does not exist yet; its directory does.
        let path = path
            .parent()
            .and_then(|directory| directory.canonicalize().ok())
            .zip(path.file_name())
            .map_or(path.clone(), |(directory, name)| directory.join(name));
        let keywords = doriac::lexer::KEYWORDS;
        let Some((graph, placement)) = self.document_index.placement_for(&path) else {
            return Ok(json!({
                "package": Value::Null,
                "classes": [],
                "interfaces": [],
                "keywords": keywords,
            }));
        };
        let visible_packages = if development {
            &placement.development_visible
        } else {
            &placement.main_visible
        };
        let candidates = self.document_index.supertype_candidates(&TypeViewpoint {
            graph,
            package: &placement.package,
            visible_packages,
            namespace,
        });
        let entries = |candidates: Vec<SupertypeCandidate>| {
            candidates
                .into_iter()
                .map(|candidate| {
                    json!({
                        "label": candidate.label,
                        "qualifiedName": candidate.qualified_name,
                        "typeParameters": candidate.type_parameters,
                    })
                })
                .collect::<Vec<_>>()
        };
        Ok(json!({
            "package": placement.package,
            "classes": entries(candidates.classes),
            "interfaces": entries(candidates.interfaces),
            "keywords": keywords,
        }))
    }

    fn workspace_symbols(&self, params: Option<&Value>) -> Value {
        let query = params
            .and_then(|params| params.get("query"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        Value::Array(
            self.document_index
                .test_symbols(query)
                .into_iter()
                .filter_map(|symbol| {
                    let document = self.document(&symbol.uri)?;
                    Some(json!({
                        "name": symbol.name,
                        "kind": if symbol.suite { 3 } else { 12 },
                        "location": {
                            "uri": symbol.uri,
                            "range": span_to_range(&document.text, symbol.span),
                        },
                    }))
                })
                .collect(),
        )
    }

    fn definition(&self, params: Option<&Value>) -> Value {
        let Some((uri, document, offset)) = self.uri_document_and_offset(params) else {
            return Value::Null;
        };
        if let Some(locations) = self
            .document_index
            .property_accessor_definitions(&uri, offset)
            .or_else(|| self.document_index.contract_definitions(&uri, offset))
        {
            return self.navigation_locations(locations);
        }
        if let Some(location) = self.document_index.definition(&uri, offset) {
            let Some(target_document) = self.document(&location.uri) else {
                return Value::Null;
            };
            return json!({
                "uri": location.uri,
                "range": span_to_range(&target_document.text, location.span),
            });
        }
        let Some(span) = document.analysis.declaration_span_at_offset(offset) else {
            return self
                .document_index
                .parameter_locations(&uri, offset)
                .map_or(Value::Null, |parameter| {
                    self.navigation_locations(parameter.declarations)
                });
        };
        json!({
            "uri": uri,
            "range": span_to_range(&document.text, span),
        })
    }

    fn navigation_locations(&self, locations: Vec<IndexedLocation>) -> Value {
        Value::Array(locations.into_iter().filter_map(|location| {
            let document = self.document(&location.uri)?;
            Some(json!({ "uri": location.uri, "range": span_to_range(&document.text, location.span) }))
        }).collect())
    }

    fn implementation(&self, params: Option<&Value>) -> Value {
        let Some((uri, _, offset)) = self.uri_document_and_offset(params) else {
            return Value::Null;
        };
        self.navigation_locations(self.document_index.contract_implementations(&uri, offset))
    }

    fn rename(&self, params: Option<&Value>) -> Value {
        let Some((uri, document, offset)) = self.uri_document_and_offset(params) else {
            return Value::Null;
        };
        let Some(new_name) = params
            .and_then(|params| params.get("newName"))
            .and_then(Value::as_str)
        else {
            return Value::Null;
        };
        if let Some(parameter) = self.document_index.parameter_locations(&uri, offset) {
            return self
                .parameter_rename_edits(parameter, new_name)
                .map_or(Value::Null, |edits| self.rename_workspace_edit(edits));
        }
        match self.declared_rename_edits(&uri, offset, new_name) {
            Ok(Some(edits)) => return self.rename_workspace_edit(edits),
            Err(()) => return Value::Null,
            Ok(None) => {}
        }
        let Some(edits) = document.analysis.rename_edits_at_offset(offset, new_name) else {
            return Value::Null;
        };
        let edits = edits
            .into_iter()
            .map(|(span, replacement)| {
                json!({
                    "range": span_to_range(&document.text, span),
                    "newText": replacement,
                })
            })
            .collect::<Vec<_>>();
        if edits.is_empty() {
            Value::Null
        } else {
            let mut changes = serde_json::Map::new();
            changes.insert(uri, Value::Array(edits));
            json!({ "changes": changes })
        }
    }

    /// The edits that rename a parameter wherever the project names it,
    /// together with the property a constructor parameter declares.
    fn parameter_rename_edits(
        &self,
        parameter: ParameterLocations,
        new_name: &str,
    ) -> Option<Vec<IndexedEdit>> {
        let name = new_name.strip_prefix('$').unwrap_or(new_name);
        if parameter.fixed || !workspace_index::is_identifier(name) {
            return None;
        }
        let mut edits = Vec::new();
        for declaration in &parameter.declarations {
            edits.extend(
                self.declared_rename_edits(&declaration.uri, declaration.span.start, name)
                    .ok()?
                    .unwrap_or_default(),
            );
        }
        let variables = parameter.declarations.into_iter().chain(parameter.uses);
        edits.extend(variables.map(|location| IndexedEdit {
            uri: location.uri,
            span: location.span,
            replacement: format!("${name}"),
        }));
        edits.extend(parameter.labels.into_iter().map(|location| IndexedEdit {
            uri: location.uri,
            span: location.span,
            replacement: name.to_string(),
        }));
        Some(edits)
    }

    /// The edits that rename the declaration, import or member at `offset`:
    /// `None` when none is there, and an error when it cannot be renamed.
    fn declared_rename_edits(
        &self,
        uri: &str,
        offset: usize,
        new_name: &str,
    ) -> Result<Option<Vec<IndexedEdit>>, ()> {
        if let Some(edits) = self
            .document_index
            .composition_rename_edits(uri, offset, new_name)?
        {
            return Ok(Some(edits));
        }
        if self
            .document_index
            .contract_rename_requires_family(uri, offset)
        {
            return Err(());
        }
        let Some(target) = self.document_index.target_at(uri, offset) else {
            return Ok(None);
        };
        self.document_index
            .rename(&target, new_name)
            .map(Some)
            .ok_or(())
    }

    fn rename_workspace_edit(&self, mut edits: Vec<IndexedEdit>) -> Value {
        edits.sort_by(|left, right| {
            (&left.uri, left.span.start, left.span.end).cmp(&(
                &right.uri,
                right.span.start,
                right.span.end,
            ))
        });
        edits.dedup_by(|left, right| left.uri == right.uri && left.span == right.span);
        let mut changes = serde_json::Map::new();
        for edit in edits {
            if !self.source_is_editable(&edit.uri) {
                return Value::Null;
            }
            let Some(target_document) = self.document(&edit.uri) else {
                return Value::Null;
            };
            let Some(source) = target_document.text.get(edit.span.start..edit.span.end) else {
                return Value::Null;
            };
            let replacement = if source.starts_with('$') && !edit.replacement.starts_with('$') {
                format!("${}", edit.replacement)
            } else {
                edit.replacement
            };
            changes.entry(edit.uri).or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut().expect("workspace rename changes are arrays")
                .push(json!({ "range": span_to_range(&target_document.text, edit.span), "newText": replacement }));
        }
        json!({ "changes": changes })
    }

    fn semantic_tokens(&self, params: Option<&Value>) -> Value {
        let Some(uri) = params
            .and_then(|params| params.get("textDocument"))
            .and_then(|text_document| text_document.get("uri"))
            .and_then(Value::as_str)
        else {
            return json!({ "data": [] });
        };
        let Some(document) = self.document(uri) else {
            return json!({ "data": [] });
        };

        let mut data = Vec::new();
        let mut previous_line = 0;
        let mut previous_start = 0;
        for (span, token_type, token_modifiers) in document.analysis.semantic_token_spans() {
            let start = byte_offset_to_position(&document.text, span.start);
            let end = byte_offset_to_position(&document.text, span.end);
            if start.line != end.line {
                continue;
            }
            let delta_line = start.line - previous_line;
            let delta_start = if delta_line == 0 {
                start.character - previous_start
            } else {
                start.character
            };
            data.extend([
                delta_line,
                delta_start,
                end.character - start.character,
                token_type,
                token_modifiers,
            ]);
            previous_line = start.line;
            previous_start = start.character;
        }
        json!({ "data": data })
    }

    fn uri_document_and_offset<'a>(
        &'a self,
        params: Option<&Value>,
    ) -> Option<(String, &'a Document, usize)> {
        let params = params?;
        let uri = params
            .get("textDocument")
            .and_then(|text_document| text_document.get("uri"))
            .and_then(Value::as_str)?;
        let line = params
            .get("position")
            .and_then(|position| position.get("line"))
            .and_then(Value::as_u64)? as u32;
        let character = params
            .get("position")
            .and_then(|position| position.get("character"))
            .and_then(Value::as_u64)? as u32;
        let document = self.document(uri)?;
        let offset = position_to_byte_offset(&document.text, line, character);
        Some((uri.to_string(), document, offset))
    }

    fn code_actions(&self, params: Option<&Value>) -> Value {
        let Some(uri) = params
            .and_then(|params| params.get("textDocument"))
            .and_then(|text_document| text_document.get("uri"))
            .and_then(Value::as_str)
        else {
            return json!([]);
        };
        let Some(document) = self.document(uri) else {
            return json!([]);
        };
        if !self.source_is_editable(uri) {
            return json!([]);
        }

        let mut actions = Vec::new();
        for diagnostic in self.prepared_document_diagnostics(uri) {
            for fix in &diagnostic.fixes {
                if let Some(action) = self.graph_code_action(uri, &diagnostic, fix) {
                    if !actions.contains(&action) {
                        actions.push(action);
                    }
                }
            }
        }
        if let Some(offset) = code_action_offset(params, &document.text) {
            let mut import_candidates = document
                .analysis
                .import_candidate_at_offset(&document.source_identity, offset)
                .into_iter()
                .collect::<Vec<_>>();
            if import_candidates.is_empty() {
                if let Some(reference) = document.analysis.unresolved_short_import_at_offset(
                    &document.text,
                    &document.source_identity,
                    offset,
                ) {
                    import_candidates.extend(
                        self.document_index
                            .import_candidates(uri, &reference.spelling, reference.role)
                            .into_iter()
                            .filter_map(|candidate| {
                                document.analysis.import_candidate_for_target(
                                    &document.source_identity,
                                    candidate.target,
                                    reference.span,
                                    Some(candidate.class_like),
                                )
                            }),
                    );
                }
            }
            for candidate in import_candidates {
                if let Some(action) = import_code_action(uri, document, &candidate) {
                    actions.push(action);
                }
            }
            if let Some(callable) = document.analysis.missing_callable_at_offset(offset) {
                if let Some(action) = self.missing_callable_code_action(uri, document, callable) {
                    actions.push(action);
                }
            }
        }
        Value::Array(actions)
    }

    fn missing_callable_code_action(
        &self,
        uri: &str,
        document: &Document,
        callable: &MissingCallable,
    ) -> Option<Value> {
        let (destination_uri, destination, edit_span, replacement, title) = match &callable.target {
            MissingCallableTarget::Function => {
                let edit_span = trailing_whitespace_span(&document.text);
                let replacement =
                    render_missing_function(&document.text, edit_span.start, callable);
                (
                    uri.to_string(),
                    document,
                    edit_span,
                    replacement,
                    format!("Generate function `{}`", callable.name),
                )
            }
            MissingCallableTarget::Method {
                class_name,
                is_static,
            } => {
                let (destination_uri, destination, declaration_span) =
                    self.class_declaration_document(document, class_name)?;
                if !self.source_is_editable(&destination_uri) {
                    return None;
                }
                let close = class_closing_brace(&destination.text, declaration_span)?;
                let edit_span =
                    Span::new(trailing_whitespace_start(&destination.text, close), close);
                let replacement = render_missing_method(
                    &destination.text,
                    declaration_span,
                    edit_span.start,
                    close,
                    callable,
                    *is_static,
                );
                (
                    destination_uri,
                    destination,
                    edit_span,
                    replacement,
                    format!("Generate method `{}`", callable.name),
                )
            }
        };

        let has_diagnostic =
            self.prepared_document_diagnostics(uri)
                .into_iter()
                .any(|diagnostic| {
                    matches!(diagnostic.code, "E0304" | "E0309")
                        && spans_overlap(diagnostic.span, callable.name_span)
                });
        if !has_diagnostic {
            return None;
        }
        let mut changes = serde_json::Map::new();
        changes.insert(
            destination_uri,
            json!([{
                "range": span_to_range(&destination.text, edit_span),
                "newText": replacement,
            }]),
        );
        Some(json!({
            "title": title,
            "kind": "refactor.rewrite",
            "edit": { "changes": changes },
        }))
    }

    fn class_declaration_document<'a>(
        &'a self,
        current: &Document,
        class_name: &str,
    ) -> Option<(String, &'a Document, Span)> {
        let imported_target = current
            .analysis
            .semantic_imports(&current.source_identity)
            .into_iter()
            .find(|import| import.alias == class_name)
            .map(|import| import.target);
        let class_name = imported_target.as_deref().unwrap_or(class_name);
        let current_package = &current.analysis.compilation_context().package;
        let mut exact = Vec::new();
        let mut short = Vec::new();
        for (uri, document) in self.all_documents() {
            if document.analysis.compilation_context().package != *current_package {
                continue;
            }
            for declaration in document
                .analysis
                .global_symbols()
                .declarations
                .iter()
                .filter(|declaration| {
                    declaration.kind == GlobalSymbolKind::Class
                        && declaration.source_identity == document.source_identity
                })
            {
                let Some(class_span) = document
                    .analysis
                    .class_declaration_span(&declaration.source_name)
                else {
                    continue;
                };
                let candidate = (uri.clone(), document, class_span);
                if declaration.qualified_name == class_name {
                    exact.push(candidate);
                } else if declaration.source_name == class_name
                    || declaration
                        .qualified_name
                        .strip_suffix(class_name)
                        .is_some_and(|prefix| prefix.ends_with('\\'))
                {
                    short.push(candidate);
                }
            }
        }
        let mut candidates = if exact.is_empty() { short } else { exact };
        (candidates.len() == 1).then(|| candidates.remove(0))
    }

    fn configure_workspace_roots(&mut self, params: Option<&Value>) {
        let mut uris = params
            .and_then(|params| params.get("workspaceFolders"))
            .and_then(Value::as_array)
            .map(|folders| {
                folders
                    .iter()
                    .filter_map(|folder| folder.get("uri").and_then(Value::as_str))
                    .map(normalize_root_uri)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if uris.is_empty() {
            if let Some(uri) = params
                .and_then(|params| params.get("rootUri"))
                .and_then(Value::as_str)
            {
                uris.push(normalize_root_uri(uri));
            }
        }
        uris.sort();
        uris.dedup();
        self.workspace_roots = uris
            .into_iter()
            .map(|uri| WorkspaceRoot {
                package: tooling_package_name("workspace", &uri),
                uri,
            })
            .collect();
        self.reanalyze_documents();
    }

    fn did_change_workspace_folders<W: Write>(
        &mut self,
        params: Option<&Value>,
        writer: &mut W,
    ) -> Result<(), String> {
        let Some(event) = params.and_then(|params| params.get("event")) else {
            return Ok(());
        };
        if let Some(removed) = event.get("removed").and_then(Value::as_array) {
            let removed = removed
                .iter()
                .filter_map(|folder| folder.get("uri").and_then(Value::as_str))
                .map(normalize_root_uri)
                .collect::<std::collections::HashSet<_>>();
            for root in &removed {
                self.project_discovery.cancel(root);
                self.projects.remove(root);
                self.project_status_messages.remove(root);
                self.replace_project_watchers(root, None, writer)?;
            }
            self.workspace_roots
                .retain(|root| !removed.contains(&root.uri));
        }
        if let Some(added) = event.get("added").and_then(Value::as_array) {
            for uri in added
                .iter()
                .filter_map(|folder| folder.get("uri").and_then(Value::as_str))
                .map(normalize_root_uri)
            {
                if self.workspace_roots.iter().any(|root| root.uri == uri) {
                    continue;
                }
                self.workspace_roots.push(WorkspaceRoot {
                    package: tooling_package_name("workspace", &uri),
                    uri,
                });
            }
        }
        self.workspace_roots
            .sort_by(|left, right| left.uri.cmp(&right.uri));
        self.schedule_all_project_refreshes(Duration::ZERO);
        self.reanalyze_documents();
        self.publish_all_diagnostics(writer)
    }

    fn did_change_watched_files(&mut self, params: Option<&Value>) {
        let Some(changes) = params
            .and_then(|params| params.get("changes"))
            .and_then(Value::as_array)
        else {
            return;
        };
        let mut roots = HashSet::new();
        for change in changes {
            let Some(uri) = change.get("uri").and_then(Value::as_str) else {
                continue;
            };
            if !project_file_change_requires_refresh(uri) {
                continue;
            }
            for root in &self.workspace_roots {
                let supplied_root = self.projects.get(&root.uri).is_some_and(|project| {
                    project.packages.iter().any(|package| {
                        let package_uri = file_uri::path_to_file_uri(&package.root);
                        uri_is_within(uri, &package_uri)
                    })
                });
                if uri_is_within(uri, &root.uri) || supplied_root {
                    roots.insert(root.uri.clone());
                }
            }
        }
        for root in roots {
            self.schedule_project_refresh(&root, Duration::from_millis(150));
        }
    }

    fn schedule_all_project_refreshes(&mut self, delay: Duration) {
        let roots = self
            .workspace_roots
            .iter()
            .map(|root| root.uri.clone())
            .collect::<Vec<_>>();
        for root in roots {
            self.schedule_project_refresh(&root, delay);
        }
    }

    fn schedule_project_refresh(&mut self, root_uri: &str, delay: Duration) {
        let Some(root_path) = file_uri_to_path(root_uri) else {
            return;
        };
        self.project_discovery.schedule(
            DiscoveryRequest {
                root_uri: root_uri.to_string(),
                root_path,
                baton_override: self.baton_override.clone(),
            },
            delay,
        );
    }

    fn poll_project_discovery<W: Write>(&mut self, writer: &mut W) -> Result<bool, String> {
        let updates = self.project_discovery.poll();
        if updates.is_empty() {
            return Ok(false);
        }
        let mut messages = Vec::new();
        for update in updates {
            match update.result {
                Ok(project) => {
                    self.replace_project_watchers(&update.root_uri, Some(&project), writer)?;
                    self.projects.insert(update.root_uri.clone(), project);
                    self.project_status_messages.remove(&update.root_uri);
                }
                Err(message) => {
                    self.projects.remove(&update.root_uri);
                    self.replace_project_watchers(&update.root_uri, None, writer)?;
                    let bounded = message.chars().take(500).collect::<String>();
                    let changed =
                        self.project_status_messages.get(&update.root_uri) != Some(&bounded);
                    if changed {
                        self.project_status_messages
                            .insert(update.root_uri.clone(), bounded.clone());
                        messages.extend(project_discovery_failure_notices(
                            &update.root_uri,
                            &bounded,
                        ));
                    }
                }
            }
        }
        self.reanalyze_documents();
        self.publish_all_diagnostics(writer)?;
        for (method, params) in messages {
            send_notification(writer, method, params)?;
        }
        Ok(true)
    }

    fn replace_project_watchers<W: Write>(
        &mut self,
        root_uri: &str,
        project: Option<&ProjectDocument>,
        writer: &mut W,
    ) -> Result<(), String> {
        if !self.supports_dynamic_watching {
            return Ok(());
        }
        if let Some(registration_id) = self.project_watcher_registrations.remove(root_uri) {
            send_message(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": format!("unregister-{registration_id}"),
                    "method": "client/unregisterCapability",
                    "params": {
                        "unregisterations": [{
                            "id": registration_id,
                            "method": "workspace/didChangeWatchedFiles"
                        }]
                    }
                }),
            )?;
        }
        let Some(project) = project else {
            return Ok(());
        };

        let registration_id = format!("doria-project-{:016x}", stable_hash(root_uri));
        let mut package_roots = project
            .packages
            .iter()
            .map(|package| file_uri::path_to_file_uri(&package.root))
            .collect::<Vec<_>>();
        package_roots.sort();
        package_roots.dedup();
        let mut watchers = package_roots
            .into_iter()
            .map(|base_uri| {
                json!({
                    "globPattern": { "baseUri": base_uri, "pattern": "**/*.doria" },
                    "kind": 7
                })
            })
            .collect::<Vec<_>>();
        let project_root = file_uri::path_to_file_uri(project.project_root());
        for pattern in [".doria/build/**", "build/.baton/**"] {
            watchers.push(json!({
                "globPattern": { "baseUri": project_root.clone(), "pattern": pattern },
                "kind": 7
            }));
        }
        send_message(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": format!("register-{registration_id}"),
                "method": "client/registerCapability",
                "params": {
                    "registrations": [{
                        "id": registration_id.clone(),
                        "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": { "watchers": watchers }
                    }]
                }
            }),
        )?;
        self.project_watcher_registrations
            .insert(root_uri.to_string(), registration_id);
        Ok(())
    }

    fn compilation_context(&self, uri: &str) -> CompilationContext {
        let (_, package, relative_path) = self.graph_location(uri);
        CompilationContext {
            edition: Edition::Doria2026,
            package: PackageIdentity::Named(package.clone()),
            source: SourceIdentity(format!("{package}:{relative_path}")),
            unsafe_policy: UnsafePolicy::Allow,
        }
    }

    fn document_from_text(&self, uri: &str, text: String, version: Option<i64>) -> Document {
        if let Some(source_context) = self
            .document(uri)
            .and_then(|document| document.analysis.source_semantic_context())
            .cloned()
        {
            return Document::with_source_context(uri, text, version, source_context);
        }
        Document::with_context(uri, text, version, self.compilation_context(uri))
    }

    fn analyze_temporary_project_overlay(
        &self,
        target_uri: &str,
        target_text: &str,
    ) -> Option<AnalysisSnapshot> {
        let mut snapshots = Vec::new();
        for root in &self.workspace_roots {
            let Some(project) = self.projects.get(&root.uri) else {
                continue;
            };
            if !project_contains_source(project, target_uri) {
                continue;
            }
            let sources = self
                .documents
                .iter()
                .map(|(uri, document)| {
                    (
                        uri.as_str(),
                        workspace_relative_source(uri, &root.uri),
                        if uri == target_uri {
                            target_text
                        } else {
                            document.text.as_str()
                        },
                    )
                })
                .collect::<Vec<_>>();
            let open_sources = sources
                .iter()
                .map(|(uri, relative_path, text)| OpenSource {
                    uri,
                    relative_path: relative_path.clone(),
                    text,
                })
                .collect::<Vec<_>>();
            for (_, plan) in project.analysis_plans() {
                let mut session = CompilationSession::default();
                let Ok(mut graph) =
                    analyze_project_graph(project, &plan, &open_sources, &mut session)
                else {
                    continue;
                };
                if let Some(document) = graph.documents.remove(target_uri) {
                    snapshots.push(document.analysis);
                }
            }
        }
        if !snapshots.is_empty() {
            return AnalysisSnapshot::merge_recovered_compositions(snapshots);
        }
        // Manifest-free workspaces still have explicit indexed graph membership.
        // Reuse that boundary for recovery instead of dropping imports by checking
        // the edited file alone or merging independent example programs.
        if self.projects.values().any(|project| {
            project_contains_source(project, target_uri)
                || project.packages.iter().any(|package| {
                    uri_is_within(target_uri, &file_uri::path_to_file_uri(&package.root))
                })
        }) {
            return None;
        }
        let graph_id = self.document_index.graph_for(target_uri)?;
        let PackageIdentity::Named(package) = &self
            .document(target_uri)?
            .analysis
            .compilation_context()
            .package
        else {
            return None;
        };
        let mut sources = self
            .documents
            .iter()
            .filter(|(uri, _)| self.document_index.graph_for(uri) == Some(graph_id))
            .map(|(uri, document)| {
                (
                    uri.as_str(),
                    self.graph_location(uri).2,
                    if uri == target_uri {
                        target_text
                    } else {
                        document.text.as_str()
                    },
                )
            })
            .collect::<Vec<_>>();
        sources.sort_by_key(|(uri, _, _)| *uri);
        let open_sources = sources
            .iter()
            .map(|(uri, relative_path, text)| OpenSource {
                uri,
                relative_path: relative_path.clone(),
                text,
            })
            .collect::<Vec<_>>();
        analyze_open_graph(package, &open_sources, &mut CompilationSession::default())
            .ok()?
            .documents
            .remove(target_uri)
            .map(|document| document.analysis)
    }

    fn reanalyze_documents(&mut self) {
        self.project_documents.clear();
        let mut document_index = OpenDocumentIndex::default();
        self.source_edit_policies.clear();
        self.source_uris.clear();
        self.incremental_facts.clear();
        self.include_edges.clear();

        let mut active_groups = HashSet::new();
        let mut consumed = HashSet::new();
        let projects = self
            .workspace_roots
            .iter()
            .filter_map(|root| {
                self.projects
                    .get(&root.uri)
                    .cloned()
                    .map(|project| (root.uri.clone(), project))
            })
            .collect::<Vec<_>>();
        for (root_uri, project) in projects {
            // The project graph selects inventory members by canonical path;
            // lexical root filtering would drop buffers opened through symlinks.
            let sources = self
                .documents
                .iter()
                .map(|(uri, document)| (uri.clone(), document.text.clone()))
                .collect::<Vec<_>>();
            let open_sources = sources
                .iter()
                .map(|(uri, text)| OpenSource {
                    uri,
                    relative_path: workspace_relative_source(uri, &root_uri),
                    text,
                })
                .collect::<Vec<_>>();
            for (member, plan) in project.analysis_plans() {
                let group = format!("project:{root_uri}:{member}");
                active_groups.insert(group.clone());
                let session = self.workspace_sessions.entry(group.clone()).or_default();
                let Ok(graph) = analyze_project_graph(&project, &plan, &open_sources, session)
                else {
                    continue;
                };
                self.source_uris.extend(graph.source_uris);
                self.incremental_facts
                    .insert(group.clone(), graph.incremental);
                self.include_edges
                    .insert(group.clone(), graph.include_edges);
                document_index.add_package_placements(&group, graph.packages);
                for (uri, graph_document) in graph.documents {
                    document_index.add_document(&group, &uri, &graph_document.analysis);
                    if consumed.contains(&uri) || self.project_documents.contains_key(&uri) {
                        continue;
                    }
                    self.source_edit_policies
                        .insert(uri.clone(), graph_document.edit_policy);
                    if let Some(version) = self.documents.get(&uri).map(|document| document.version)
                    {
                        consumed.insert(uri.clone());
                        self.documents
                            .insert(uri, Document::from_graph(graph_document, version));
                    } else {
                        self.project_documents
                            .insert(uri, Document::from_graph(graph_document, None));
                    }
                }
            }
        }

        let mut groups = HashMap::<String, (String, Vec<(String, String, String)>)>::new();
        for (uri, document) in &self.documents {
            if consumed.contains(uri) {
                continue;
            }
            let (group, package, relative_path) = self.graph_location(uri);
            // An IDE workspace is not a compilation target. Keep independent
            // programs out of the shared fallback package, including its index.
            let (group, package) = if document.analysis.is_self_contained_program() {
                (
                    format!("standalone:{uri}"),
                    tooling_package_name("standalone", uri),
                )
            } else if self.projects.contains_key(&group) {
                (format!("partial:{group}"), package)
            } else {
                (group, package)
            };
            groups
                .entry(group)
                .or_insert_with(|| (package, Vec::new()))
                .1
                .push((uri.clone(), relative_path, document.text.clone()));
        }
        for (_, sources) in groups.values_mut() {
            sources.sort_by(|left, right| left.0.cmp(&right.0));
        }

        for (group, (package, sources)) in groups {
            active_groups.insert(group.clone());
            let open_sources = sources
                .iter()
                .map(|(uri, relative_path, text)| OpenSource {
                    uri,
                    relative_path: relative_path.clone(),
                    text,
                })
                .collect::<Vec<_>>();
            let session = self.workspace_sessions.entry(group.clone()).or_default();
            match analyze_open_graph(&package, &open_sources, session) {
                Ok(graph) => {
                    self.source_uris.extend(graph.source_uris);
                    self.incremental_facts
                        .insert(group.clone(), graph.incremental);
                    self.include_edges
                        .insert(group.clone(), graph.include_edges);
                    for (uri, graph_document) in graph.documents {
                        document_index.add_document(&group, &uri, &graph_document.analysis);
                        let Some(document) = self.documents.get_mut(&uri) else {
                            continue;
                        };
                        document.analysis = graph_document.analysis;
                        document.source_id = graph_document.source_id;
                        document.source_identity = graph_document.source_identity;
                        document.display_path = graph_document.display_path;
                        self.source_edit_policies
                            .insert(uri, SourceEditPolicy::Editable);
                    }
                }
                Err(failure) => {
                    self.source_uris.extend(failure.source_uris);
                    for (uri, relative_path, _) in &sources {
                        let display_path = format!("{package}:{relative_path}");
                        let context = CompilationContext {
                            edition: Edition::Doria2026,
                            package: PackageIdentity::Named(package.clone()),
                            source: SourceIdentity(display_path.clone()),
                            unsafe_policy: UnsafePolicy::Allow,
                        };
                        let Some(document) = self.documents.get_mut(uri) else {
                            continue;
                        };
                        let mut analysis = document
                            .analysis
                            .source_semantic_context()
                            .cloned()
                            .map_or_else(
                                || {
                                    AnalysisSnapshot::analyze_with_context(
                                        &display_path,
                                        &document.text,
                                        context,
                                    )
                                },
                                |source_context| {
                                    AnalysisSnapshot::analyze_with_source_context(
                                        &display_path,
                                        &document.text,
                                        source_context,
                                    )
                                },
                            );
                        analysis.extend_diagnostics(
                            failure
                                .diagnostics
                                .iter()
                                .filter(|diagnostic| {
                                    diagnostic_targets_path(diagnostic, &display_path)
                                        || !diagnostic.labels.iter().any(|label| {
                                            matches!(label.source, DiagnosticSource::Path(_))
                                        })
                                })
                                .cloned()
                                .collect(),
                        );
                        document.analysis = analysis;
                        document_index.add_document(&group, uri, &document.analysis);
                        document.source_id = SourceId::default();
                        document.source_identity = SourceIdentity(display_path.clone());
                        document.display_path = display_path.clone();
                        self.source_uris.insert(display_path, uri.clone());
                        self.source_edit_policies
                            .insert(uri.clone(), SourceEditPolicy::Editable);
                    }
                }
            }
        }
        self.workspace_sessions
            .retain(|group, _| active_groups.contains(group));
        self.document_index = document_index.finish();
    }

    fn graph_location(&self, uri: &str) -> (String, String, String) {
        if let Some(root) = self
            .workspace_roots
            .iter()
            .filter(|root| uri_is_within(uri, &root.uri))
            .max_by_key(|root| root.uri.len())
        {
            return (
                root.uri.clone(),
                root.package.clone(),
                workspace_relative_source(uri, &root.uri),
            );
        }
        let package = tooling_package_name("standalone", uri);
        (
            format!("standalone:{uri}"),
            package,
            format!("document-{:016x}.doria", stable_hash(uri)),
        )
    }

    #[cfg(test)]
    fn rebuild_document_index(&mut self) {
        let index =
            OpenDocumentIndex::rebuild(self.all_documents().map(|(uri, document)| {
                (self.graph_location(uri).0, uri.as_str(), &document.analysis)
            }));
        self.document_index = index;
    }

    fn document(&self, uri: &str) -> Option<&Document> {
        self.documents
            .get(uri)
            .or_else(|| self.project_documents.get(uri))
    }

    fn all_documents(&self) -> impl Iterator<Item = (&String, &Document)> {
        self.documents.iter().chain(self.project_documents.iter())
    }

    fn source_is_editable(&self, uri: &str) -> bool {
        self.source_edit_policies
            .get(uri)
            .copied()
            .unwrap_or(SourceEditPolicy::Editable)
            == SourceEditPolicy::Editable
    }
}

fn normalize_root_uri(uri: &str) -> String {
    uri.trim_end_matches('/').to_string()
}

/// What to tell the person when project discovery fails for a root.
///
/// Every failure is logged. When the root belongs to a Baton project, the
/// server can only analyse the buffers that are open, so every name declared in
/// an unopened file is reported as unknown. That must never pass as an ordinary
/// compiler error: it is raised as a visible warning that states the cause, its
/// consequence, and the remedy. A root outside any Baton project is ordinary
/// standalone editing and only gets the log line.
fn project_discovery_failure_notices(root_uri: &str, message: &str) -> Vec<(&'static str, Value)> {
    // Baton's and the resolver's messages may or may not end in a sentence.
    let sentence = message.trim_end().trim_end_matches('.');
    let mut notices = vec![(
        "window/logMessage",
        json!({
            "type": 3,
            "message": format!(
                "Doria project discovery unavailable for {root_uri}: {sentence}. Open documents remain available in partial-project mode."
            ),
        }),
    )];
    let project = file_uri_to_path(root_uri).and_then(|path| baton_project_root(&path));
    if let Some(project) = project {
        let fix = if cfg!(windows) && is_wsl_share_path(&project) {
            // A Windows process reaches a WSL project only through the
            // \\wsl.localhost share, where Windows cannot run Baton.
            "The project is inside WSL and this language server runs on Windows, so Baton cannot run in the project. Open the project in an editor that runs the language server inside WSL (PhpStorm 2026.3 or later, or VS Code connected to WSL), with doria-lsp and baton installed in that distribution."
        } else {
            "After fixing it, refresh the project (JetBrains IDEs: Tools | Refresh Doria Project); a change to PATH or DORIA_BATON_PATH takes effect once the editor restarts."
        };
        notices.push((
            "window/showMessage",
            json!({
                "type": 2,
                "message": format!(
                    "Doria could not load the Baton project at {}, so names declared in files that are not open are reported as unknown. {sentence}. {fix}",
                    project.display()
                ),
            }),
        ));
    }
    notices
}

/// Whether `path` is on the share Windows exposes a WSL distribution through,
/// `\\wsl.localhost\<distribution>\...` or the older `\\wsl$\...`.
fn is_wsl_share_path(path: &std::path::Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = text
        .strip_prefix("\\\\?\\UNC\\")
        .map_or(text.clone(), |rest| format!("\\\\{rest}"));
    let lower = text.to_ascii_lowercase();
    lower.starts_with("\\\\wsl.localhost\\") || lower.starts_with("\\\\wsl$\\")
}

fn uri_is_within(uri: &str, root: &str) -> bool {
    uri == root
        || uri
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn code_action_offset(params: Option<&Value>, text: &str) -> Option<usize> {
    let start = params?.get("range")?.get("start")?;
    Some(position_to_byte_offset(
        text,
        start.get("line")?.as_u64()? as u32,
        start.get("character")?.as_u64()? as u32,
    ))
}

fn import_code_action(
    uri: &str,
    document: &Document,
    candidate: &ImportCandidate,
) -> Option<Value> {
    let mut imports = document
        .analysis
        .semantic_imports(&document.source_identity);
    if candidate.requires_import {
        imports.push(SemanticImport {
            target: candidate.target.clone(),
            alias: candidate.alias.clone(),
            class_like: candidate.class_like,
        });
    }
    sort_imports(&mut imports);
    imports.dedup_by(|left, right| left.target == right.target && left.alias == right.alias);

    let import_block = render_import_block(&imports, source_newline(&document.text));
    let import_edit = import_section_edit(&document.text, &import_block)?;
    let mut edits = Vec::new();
    if document.text[candidate.reference_span.start..candidate.reference_span.end]
        != candidate.alias
    {
        edits.push(json!({
            "range": span_to_range(&document.text, candidate.reference_span),
            "newText": candidate.alias,
        }));
    }
    if document.text[import_edit.span.start..import_edit.span.end] != import_edit.new_text {
        edits.push(json!({
            "range": span_to_range(&document.text, import_edit.span),
            "newText": import_edit.new_text,
        }));
    }

    let mut changes = serde_json::Map::new();
    changes.insert(uri.to_string(), Value::Array(edits));
    Some(json!({
        "title": format!("Use import for {}", candidate.target),
        "kind": "quickfix",
        "isPreferred": true,
        "edit": {
            "changes": changes,
        },
    }))
}

fn trailing_whitespace_span(text: &str) -> Span {
    Span::new(text.trim_end_matches(char::is_whitespace).len(), text.len())
}

fn trailing_whitespace_start(text: &str, end: usize) -> usize {
    text[..end].trim_end_matches(char::is_whitespace).len()
}

fn class_closing_brace(text: &str, declaration: Span) -> Option<usize> {
    let tokens = doriac::lex_source("generated-method.doria", text).ok()?;
    let opening = tokens.iter().position(|token| {
        token.kind == TokenKind::LeftBrace && token.span.start >= declaration.start
    })?;
    let mut depth = 0_usize;
    for token in &tokens[opening..] {
        match token.kind {
            TokenKind::LeftBrace => depth += 1,
            TokenKind::RightBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(token.span.start);
                }
            }
            _ => {}
        }
    }
    None
}

fn class_opening_brace(text: &str, declaration: Span) -> Option<usize> {
    doriac::lex_source("generated-method.doria", text)
        .ok()?
        .into_iter()
        .find(|token| token.kind == TokenKind::LeftBrace && token.span.start >= declaration.start)
        .map(|token| token.span.start)
}

fn render_missing_function(text: &str, insertion: usize, callable: &MissingCallable) -> String {
    let newline = source_newline(text);
    let prefix = if text[..insertion].trim().is_empty() {
        String::new()
    } else {
        format!("{newline}{newline}")
    };
    format!(
        "{prefix}{}{}",
        render_callable(callable, false, "", "    ", newline),
        newline,
    )
}

fn render_missing_method(
    text: &str,
    declaration: Span,
    insertion: usize,
    close: usize,
    callable: &MissingCallable,
    is_static: bool,
) -> String {
    let newline = source_newline(text);
    let close_indent = line_indent(text, close);
    let member_indent = inferred_member_indent(text, declaration, insertion, close_indent);
    let indent_unit = member_indent
        .strip_prefix(close_indent)
        .filter(|indent| !indent.is_empty())
        .unwrap_or("    ");
    let body_start = class_opening_brace(text, declaration)
        .map(|brace| brace + 1)
        .unwrap_or(declaration.start);
    let body_has_members = !text[body_start..insertion].trim().is_empty();
    let separator = if body_has_members {
        format!("{newline}{newline}")
    } else {
        newline.to_string()
    };
    format!(
        "{separator}{}{newline}{close_indent}",
        render_callable(callable, is_static, &member_indent, indent_unit, newline),
    )
}

fn render_callable(
    callable: &MissingCallable,
    is_static: bool,
    indent: &str,
    indent_unit: &str,
    newline: &str,
) -> String {
    let parameters = callable
        .parameters
        .iter()
        .map(|parameter| format!("{} ${}", parameter.ty, parameter.name))
        .collect::<Vec<_>>()
        .join(", ");
    let static_modifier = if is_static { "static " } else { "" };
    let body = if callable.return_type == "void" {
        String::new()
    } else {
        format!("{indent}{indent_unit}return null;{newline}")
    };
    format!(
        "{indent}{static_modifier}function {}({parameters}): {}{newline}{indent}{{{newline}{body}{indent}}}",
        callable.name, callable.return_type,
    )
}

fn line_indent(text: &str, offset: usize) -> &str {
    let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let line = &text[line_start..offset];
    &line[..line
        .find(|character: char| !matches!(character, ' ' | '\t'))
        .unwrap_or(line.len())]
}

fn inferred_member_indent<'a>(
    text: &'a str,
    declaration: Span,
    insertion: usize,
    close_indent: &'a str,
) -> String {
    text[declaration.start..insertion]
        .lines()
        .filter_map(|line| {
            let content = line.trim();
            if content.is_empty() || matches!(content, "{" | "}") {
                return None;
            }
            let indent = &line[..line
                .find(|character: char| !matches!(character, ' ' | '\t'))
                .unwrap_or(line.len())];
            (indent.len() > close_indent.len() && indent.starts_with(close_indent))
                .then(|| indent.to_string())
        })
        .min_by_key(String::len)
        .unwrap_or_else(|| format!("{close_indent}    "))
}

fn sort_imports(imports: &mut [SemanticImport]) {
    imports.sort_by(|left, right| {
        (!left.class_like)
            .cmp(&!right.class_like)
            .then_with(|| left.target.to_lowercase().cmp(&right.target.to_lowercase()))
            .then_with(|| left.target.cmp(&right.target))
            .then_with(|| left.alias.cmp(&right.alias))
    });
}

fn render_import_block(imports: &[SemanticImport], newline: &str) -> String {
    let mut lines = Vec::new();
    let mut previous_class_like = imports.first().map(|import| import.class_like);
    for import in imports {
        if previous_class_like.is_some_and(|class_like| class_like != import.class_like) {
            lines.push(String::new());
        }
        let final_segment = import.target.rsplit('\\').next().unwrap_or(&import.target);
        if import.alias == final_segment {
            lines.push(format!("use {};", import.target));
        } else {
            lines.push(format!("use {} as {};", import.target, import.alias));
        }
        previous_class_like = Some(import.class_like);
    }
    lines.join(newline)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportSectionEdit {
    span: Span,
    new_text: String,
}

fn import_section_edit(text: &str, import_block: &str) -> Option<ImportSectionEdit> {
    let program = doriac::parse_source("import-action.doria", text.to_string()).ok()?;
    let newline = source_newline(text);
    if let (Some(first), Some(last)) = (program.imports.first(), program.imports.last()) {
        if program.imports.windows(2).any(|pair| {
            text[pair[0].span.end..pair[1].span.start]
                .chars()
                .any(|character| !character.is_whitespace())
        }) {
            return None;
        }
        let end = following_whitespace_end(text, last.span.end);
        return Some(ImportSectionEdit {
            span: Span::new(first.span.start, end),
            new_text: format!("{import_block}{newline}{newline}"),
        });
    }

    let start = program
        .namespace
        .as_ref()
        .map_or(0, |namespace| namespace.semicolon_span.end);
    let end = following_whitespace_end(text, start);
    let prefix = if program.namespace.is_some() {
        format!("{newline}{newline}")
    } else {
        String::new()
    };
    Some(ImportSectionEdit {
        span: Span::new(start, end),
        new_text: format!("{prefix}{import_block}{newline}{newline}"),
    })
}

fn following_whitespace_end(text: &str, start: usize) -> usize {
    text[start..]
        .char_indices()
        .find_map(|(relative, character)| (!character.is_whitespace()).then_some(start + relative))
        .unwrap_or(text.len())
}

fn source_newline(text: &str) -> &str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentationCommentEdit {
    span: Span,
    new_text: String,
}

fn documentation_comment_edits(text: &str, offset: usize) -> Vec<DocumentationCommentEdit> {
    let Some(trigger) = documentation_comment_trigger(text, offset) else {
        return Vec::new();
    };
    let tags = if trigger.documentation {
        documentation_comment_template(text, trigger.comment_start, offset)
            .map(|template| template.tags)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };

    if trigger.before_enter {
        let replacement_end = same_line_comment_end(text, offset).unwrap_or(offset);
        let mut lines = vec![trigger.opener.to_string(), format!("{} * ", trigger.indent)];
        if !tags.is_empty() {
            lines.push(format!("{} *", trigger.indent));
            lines.extend(tags.iter().map(|tag| format!("{} * {tag}", trigger.indent)));
        }
        lines.push(format!("{} */", trigger.indent));
        return vec![DocumentationCommentEdit {
            span: Span::new(trigger.comment_start, replacement_end),
            new_text: lines.join(newline),
        }];
    }

    let mut edits = Vec::new();
    if !trigger.current_line_has_star {
        edits.push(DocumentationCommentEdit {
            span: Span::new(offset, offset),
            new_text: " * ".to_string(),
        });
    }
    if let Some(close_start) = following_comment_close(text, offset) {
        if !tags.is_empty() {
            let mut inserted = vec![format!("{} *", trigger.indent)];
            inserted.extend(tags.iter().map(|tag| format!("{} * {tag}", trigger.indent)));
            edits.push(DocumentationCommentEdit {
                span: Span::new(close_start, close_start),
                new_text: format!("{}{newline}", inserted.join(newline)),
            });
        }
    } else {
        let mut inserted = Vec::new();
        if !tags.is_empty() {
            inserted.push(format!("{} *", trigger.indent));
            inserted.extend(tags.iter().map(|tag| format!("{} * {tag}", trigger.indent)));
        }
        inserted.push(format!("{} */", trigger.indent));
        edits.push(DocumentationCommentEdit {
            span: Span::new(offset, offset),
            new_text: format!("{newline}{}", inserted.join(newline)),
        });
    }
    edits
}

#[derive(Debug)]
struct DocumentationCommentTrigger<'a> {
    comment_start: usize,
    opener: &'a str,
    indent: &'a str,
    documentation: bool,
    before_enter: bool,
    current_line_has_star: bool,
}

fn documentation_comment_trigger(
    text: &str,
    offset: usize,
) -> Option<DocumentationCommentTrigger<'_>> {
    if offset > text.len() || !text.is_char_boundary(offset) {
        return None;
    }
    let current_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let current_prefix = &text[current_start..offset];
    if let Some((indent, opener)) = comment_opener(current_prefix) {
        return Some(DocumentationCommentTrigger {
            comment_start: current_start + indent.len(),
            opener,
            indent,
            documentation: opener == "/**",
            before_enter: true,
            current_line_has_star: false,
        });
    }

    let previous_end = current_start.checked_sub(1)?;
    let previous_start = text[..previous_end]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let previous_line = text[previous_start..previous_end].trim_end_matches('\r');
    let (indent, opener) = comment_opener(previous_line)?;
    let current_trimmed = current_prefix.trim();
    if !current_trimmed.is_empty() && current_trimmed != "*" {
        return None;
    }
    Some(DocumentationCommentTrigger {
        comment_start: previous_start + indent.len(),
        opener,
        indent,
        documentation: opener == "/**",
        before_enter: false,
        current_line_has_star: current_trimmed == "*",
    })
}

fn comment_opener(line: &str) -> Option<(&str, &str)> {
    let indent_end = line.find(|character: char| !matches!(character, ' ' | '\t'))?;
    let indent = &line[..indent_end];
    let opener = line[indent_end..].trim_end();
    matches!(opener, "/*" | "/**").then_some((indent, opener))
}

fn same_line_comment_end(text: &str, offset: usize) -> Option<usize> {
    let line_end = text[offset..]
        .find(['\r', '\n'])
        .map_or(text.len(), |relative| offset + relative);
    let suffix = &text[offset..line_end];
    let leading = suffix.len() - suffix.trim_start().len();
    let after_whitespace = &suffix[leading..];
    after_whitespace
        .strip_prefix("*/")
        .filter(|rest| rest.trim().is_empty())
        .map(|_| offset + leading + 2)
}

fn following_comment_close(text: &str, offset: usize) -> Option<usize> {
    let mut line_start = text[offset..]
        .find('\n')
        .map(|relative| offset + relative + 1)?;
    while line_start <= text.len() {
        let line_end = text[line_start..]
            .find('\n')
            .map_or(text.len(), |relative| line_start + relative);
        let line = text[line_start..line_end].trim_end_matches('\r');
        if line.trim().is_empty() {
            line_start = line_end.saturating_add(1);
            continue;
        }
        return (line.trim() == "*/").then_some(line_start);
    }
    None
}

fn stable_hash(value: &str) -> u64 {
    value.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn tooling_package_name(kind: &str, identity: &str) -> String {
    format!("tooling/{kind}-{:016x}", stable_hash(identity))
}

fn workspace_relative_source(uri: &str, root: &str) -> String {
    uri.strip_prefix(root)
        .unwrap_or(uri)
        .trim_start_matches('/')
        .split(['?', '#'])
        .next()
        .filter(|path| !path.is_empty())
        .unwrap_or("document.doria")
        .to_string()
}

fn diagnostic_targets_path(diagnostic: &Diagnostic, path: &str) -> bool {
    diagnostic
        .labels
        .iter()
        .any(|label| matches!(&label.source, DiagnosticSource::Path(source) if source == path))
}

fn initialize_result() -> Value {
    json!({
        "capabilities": {
            "textDocumentSync": {
                "openClose": true,
                "change": 1,
                "save": {
                    "includeText": false
                }
            },
            "completionProvider": {
                "triggerCharacters": ["$", ">", ":"]
            },
            "hoverProvider": true,
            "definitionProvider": true,
            "implementationProvider": true,
            "signatureHelpProvider": {
                "triggerCharacters": ["(", ","]
            },
            "documentOnTypeFormattingProvider": {
                "firstTriggerCharacter": "\n"
            },
            "referencesProvider": true,
            "documentSymbolProvider": true,
            "workspaceSymbolProvider": true,
            "renameProvider": true,
            "semanticTokensProvider": {
                "legend": {
                    "tokenTypes": ["variable", "type", "enumMember", "function", "keyword", "namespace", "string"],
                    "tokenModifiers": ["declaration"]
                },
                "full": true
            },
            "codeActionProvider": true,
            "executeCommandProvider": {
                "commands": ["doria.refreshProject", SUPERTYPE_CANDIDATES_COMMAND]
            },
            "workspace": {
                "workspaceFolders": {
                    "supported": true,
                    "changeNotifications": true
                }
            }
        },
        "serverInfo": {
            "name": "doria-lsp",
            "version": doriac::TOOLCHAIN_VERSION
        }
    })
}

/// Every keyword and every name valid where no receiver precedes the cursor,
/// for a request that names no position.
fn completion_items() -> Value {
    let mut items = name_completion_list();
    items.extend(
        doriac::lexer::KEYWORDS
            .iter()
            .map(|keyword| keyword_completion_item(keyword)),
    );
    json!({
        "isIncomplete": false,
        "items": items,
    })
}

/// The item for a keyword the compiler accepts at the cursor. A keyword that
/// names a type is offered as that type.
fn keyword_completion_item(keyword: &str) -> Value {
    if BUILT_IN_TYPES.contains(&keyword) {
        return type_completion_item(keyword);
    }
    let mut item = json!({
        "label": keyword,
        "kind": 14,
        "detail": "Doria keyword",
    });
    match keyword {
        "resource" => {
            item["kind"] = json!(25);
            item["detail"] = json!("Reserved Doria type name");
        }
        "borrow" => {
            item["documentation"] = json!(hover_description(&TokenKind::Borrow));
        }
        "unsafe" => {
            item["documentation"] = json!(hover_description(&TokenKind::Unsafe));
        }
        "extern" => {
            item["documentation"] = json!(hover_description(&TokenKind::Extern));
        }
        "declare" => {
            item["documentation"] = json!(hover_description(&TokenKind::Declare));
        }
        "fn" => {
            item["detail"] = json!("Doria arrow-closure keyword");
            item["documentation"] = json!("Declares an arrow closure. Parameters are explicitly typed and the return type is inferred from the expression body. Enclosing locals must be listed explicitly in a `with` clause. The compiler checks closure signatures, captures, ownership, invocation mode, checked effects, and escape.");
        }
        "with" => {
            item["detail"] = json!("Doria closure-capture keyword");
            item["documentation"] = json!("Introduces an explicit closure capture list. A bare capture is readonly, `writable` requests exclusive writable access, and `take` transfers ownership. The compiler validates capture names, modes, ownership, lifetimes, and escape.");
        }
        "once" => {
            item["detail"] = json!("Doria function-type invocation modifier");
            item["documentation"] = json!("Marks a structural function type as consuming and one-shot. Calling a value of this type consumes the function value. The compiler infers and enforces closure invocation modes.");
        }
        "parameter" => {
            item["detail"] = json!("Doria constructor-parameter role");
            item["documentation"] = json!("Declares a constructor-only input. It remains in the constructor signature and body but creates no property or object storage.");
        }
        _ => {}
    }
    item
}

/// The item for a built-in type name.
fn type_completion_item(ty: &str) -> Value {
    let mut item = json!({
        "label": ty,
        "kind": 25,
        "detail": "Doria type",
    });
    if let Some(documentation) = integer_type_description(ty) {
        item["detail"] = json!("implemented Doria integer type");
        item["documentation"] = json!(documentation);
    }
    if let Some(documentation) = scalar_runtime_type_description(ty) {
        item["detail"] = json!("implemented Doria scalar type");
        item["documentation"] = json!(documentation);
    }
    if let Some(documentation) = shared_ownership_type_description(ty) {
        item["detail"] = json!("compiler-known Doria shared-ownership type");
        item["documentation"] = json!(documentation);
    }
    if item["documentation"].is_null() {
        if let Some(documentation) = core_type_description(ty) {
            item["documentation"] = json!(documentation);
        }
    }
    item
}

/// The names, but no keywords, valid where no receiver precedes the cursor:
/// types and global functions. Members such as `toString`, `length`, and
/// `share` belong to a receiver, so they are offered only after `->`, where
/// the receiver's type decides which apply. A built-in type that the lexer
/// reads as a keyword, such as `int`, is offered only where the compiler
/// accepts that keyword.
fn name_completion_list() -> Vec<Value> {
    let integer_conversions = [
        ("Int::from", "int (the int64 alias)"),
        ("Int8::from", "int8"),
        ("Int16::from", "int16"),
        ("Int32::from", "int32"),
        ("Int64::from", "int64"),
        ("UInt8::from", "uint8"),
        ("UInt16::from", "uint16"),
        ("UInt32::from", "uint32"),
        ("UInt64::from", "uint64"),
    ];

    let mut items = BUILT_IN_TYPES
        .into_iter()
        .filter(|ty| doriac::lexer::keyword_kind(ty).is_none())
        .map(type_completion_item)
        .collect::<Vec<_>>();
    items.extend(compiler_known_types::contracts().map(|name| {
        let kind = compiler_known_types::completion_kind(name);
        json!({
            "label": name,
            "kind": kind,
            "detail": if kind == 8 {
                "compiler-known Doria interface"
            } else {
                "compiler-known Doria enum"
            },
            "documentation": compiler_known_types::contract_documentation(name),
        })
    }));
    items.extend(BUILTINS.iter().copied().map(|builtin| {
        json!({
            "label": builtin.name(),
            "kind": 3,
            "detail": builtin.signature(),
            "documentation": builtin_documentation_with_effects(builtin),
        })
    }));
    items.extend(compiler_known_types::names().map(|name| {
        json!({
            "label": name,
            "kind": compiler_known_types::completion_kind(&name),
            "detail": "compiler-known Doria standard-library type",
            "documentation": compiler_known_types::documentation(&name),
        })
    }));
    items.extend(integer_conversions.into_iter().map(|(label, target)| {
        json!({
            "label": label,
            "kind": 3,
            "detail": "Doria integer conversion intrinsic",
            "documentation": format!(
                "Compiler-known explicit conversion to `{target}`. Accepts one integer or C boundary value, such as a `CLong`, and panics when the value is out of range."
            ),
        })
    }));
    items.extend(
        string_surface::members(StringMemberKind::Companion)
            .filter(|method| method.is_executable())
            .map(|method| {
                json!({
                    "label": method.spelling(),
                    "kind": 3,
                    "detail": method.signature(),
                    "documentation": method.documentation,
                })
            }),
    );
    items.extend([
        json!({
            "label": "Int::toFloat",
            "kind": 3,
            "detail": "Doria scalar conversion intrinsic",
            "documentation": "Converts canonical `int`/`int64` to canonical `float`/`float64` with IEEE 754 round-to-nearest, ties-to-even. This conversion does not panic.",
        }),
        json!({
            "label": "Float::toInt",
            "kind": 3,
            "detail": "Doria scalar conversion intrinsic",
            "documentation": "Truncates canonical `float`/`float64` toward zero to canonical `int`/`int64`; NaN, infinity, and out-of-range values panic.",
        }),
    ]);
    items
}

/// A member name no Doria program can declare, used to stand in for the name
/// being typed so that the compiler can analyze the unfinished expression.
const COMPLETION_PLACEHOLDER: &str = "__doria_completion";

/// Which names, besides the keywords the compiler accepts, a completion
/// context admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionNames {
    /// Any name: an expression or statement may start here.
    All,
    /// Names of types: a class, interface, enum, record, or built-in type.
    Types,
    /// Classes, the only types `new` constructs.
    Classes,
    /// No names: only keywords may follow.
    None,
}

impl CompletionNames {
    fn admits(self, item: &Value) -> bool {
        match self {
            Self::All => true,
            Self::Types => is_type_item(item, false),
            Self::Classes => is_type_item(item, true),
            Self::None => false,
        }
    }
}

/// Whether a general-list item names a type usable at a type site: a class,
/// interface, enum, record, or built-in type, but not a reserved name. After
/// `new`, a class or a copied value such as a C struct.
fn is_type_item(item: &Value, new_expression: bool) -> bool {
    let kind = item["kind"].as_u64().unwrap_or_default();
    if new_expression {
        return matches!(kind, 7 | 22) && !names_unconstructible_type(item);
    }
    matches!(kind, 7 | 8 | 13 | 22 | 25)
        && item["detail"].as_str() != Some("Reserved Doria type name")
}

/// Whether an item names a compiler-known type, such as `Duration`, that only
/// the standard library builds.
fn names_unconstructible_type(item: &Value) -> bool {
    let label = item["label"].as_str().unwrap_or_default();
    let named = item["detail"]
        .as_str()
        .and_then(|detail| detail.split('`').nth(1))
        .unwrap_or_default();
    [label, named]
        .into_iter()
        .any(|name| compiler_known_types::is_constructible(name) == Some(false))
}

/// Built-in scalar, collection, region and shared-ownership type names. None is a
/// class that `new` constructs.
const BUILT_IN_TYPES: [&str; 32] = [
    "void",
    "int",
    "int8",
    "int16",
    "int32",
    "int64",
    "uint8",
    "uint16",
    "uint32",
    "uint64",
    "float",
    "float32",
    "float64",
    "string",
    "bool",
    "mixed",
    "List",
    "Dictionary",
    "Set",
    "SortedDictionary",
    "SortedSet",
    "PriorityQueue",
    "Deque",
    "ArrayRegion",
    "WritableArrayRegion",
    "Bytes",
    "SharedReference",
    "WeakReference",
    "WritableSharedReference",
    "WritableWeakReference",
    "ReadonlySharedReferenceAccess",
    "WritableSharedReferenceAccess",
];

/// Replace the partial name `start..end` with `insertion` and finish the
/// statement it sits in, choosing the smallest repair the compiler parser
/// accepts: the text as it is, then a terminating `;`, then an empty body for
/// a declaration header, then the brackets the statement still has open, then
/// the same with the rest of the line dropped.
/// Returns `None` when no repair parses, for example when an unrelated part
/// of the file is broken.
fn repaired_completion_source(
    path: &str,
    text: &str,
    start: usize,
    end: usize,
    insertion: &str,
) -> Option<String> {
    let before = text.get(..start)?;
    let after = text.get(end..)?;
    let closers = unclosed_statement_groups(path, before);
    let rest_of_file = &after[after.find('\n').unwrap_or(after.len())..];
    let mut candidates = vec![
        format!("{before}{insertion}{after}"),
        format!("{before}{insertion};{after}"),
        // A declaration header still missing its body, such as a return type.
        format!("{before}{insertion} {{}}{after}"),
    ];
    if !closers.is_empty() {
        candidates.push(format!("{before}{insertion}{closers};{after}"));
    }
    candidates.push(format!("{before}{insertion}{closers};{rest_of_file}"));
    candidates
        .into_iter()
        .find(|candidate| doriac::parse_source(path, candidate.as_str()).is_ok())
}

/// The closing brackets for the parentheses and square brackets opened, and
/// not yet closed, since the innermost open block.
fn unclosed_statement_groups(path: &str, before: &str) -> String {
    let Ok(tokens) = doriac::lex_source(path, before) else {
        return String::new();
    };
    let mut open = Vec::new();
    for token in &tokens {
        match token.kind {
            TokenKind::LeftParen => open.push(')'),
            TokenKind::LeftBracket => open.push(']'),
            TokenKind::LeftBrace => open.push('}'),
            TokenKind::RightParen | TokenKind::RightBracket | TokenKind::RightBrace => {
                open.pop();
            }
            _ => {}
        }
    }
    let statement = open
        .iter()
        .rposition(|closer| *closer == '}')
        .map_or(&open[..], |block| &open[block + 1..]);
    statement.iter().rev().collect()
}

/// The name a completion request sits in: `start..end` is the whole
/// identifier, and the cursor may be anywhere inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PartialName {
    start: usize,
    cursor: usize,
    end: usize,
}

impl PartialName {
    /// The edit that puts `new_text` in place of the name. A client that
    /// accepts an InsertReplaceEdit gets both ranges and applies its own
    /// insert-or-replace choice (JetBrains: Enter inserts, Tab replaces);
    /// any other client replaces the whole name, so choosing `toString` at
    /// `to|Str` never leaves `Str` behind.
    fn edit(self, text: &str, new_text: &str, insert_replace: bool) -> Value {
        let replace = span_to_range(text, Span::new(self.start, self.end));
        if insert_replace {
            json!({
                "newText": new_text,
                "insert": span_to_range(text, Span::new(self.start, self.cursor)),
                "replace": replace,
            })
        } else {
            json!({ "range": replace, "newText": new_text })
        }
    }
}

/// Items that put their label in place of `name`, so every client filters
/// and edits them the same way.
fn replacing_completion_items(
    completions: Vec<SemanticCompletion>,
    text: &str,
    name: PartialName,
    insert_replace: bool,
) -> Value {
    if completions.is_empty() {
        return incomplete_completion_items();
    }
    let items = completions
        .into_iter()
        .map(|completion| {
            json!({
                "textEdit": name.edit(text, &completion.label, insert_replace),
                "label": completion.label,
                "kind": completion.kind,
                "detail": completion.detail,
                "documentation": completion.documentation,
                "filterText": completion.label,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "isIncomplete": false,
        "items": items,
    })
}

/// Nothing valid is known yet at this site. Marking the list incomplete makes
/// the client ask again on the next keystroke instead of filtering an
/// unrelated list.
fn incomplete_completion_items() -> Value {
    json!({
        "isIncomplete": true,
        "items": [],
    })
}

fn semantic_completion_items(completions: Vec<SemanticCompletion>) -> Value {
    let items = completions
        .into_iter()
        .map(|completion| {
            json!({
                "label": completion.label,
                "kind": completion.kind,
                "detail": completion.detail,
                "documentation": completion.documentation,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "isIncomplete": false,
        "items": items,
    })
}

fn indexed_completion_items(completions: Vec<workspace_index::IndexedCompletion>) -> Value {
    let items = completions
        .into_iter()
        .map(|completion| {
            json!({
                "label": completion.label,
                "kind": completion.kind,
                "detail": completion.detail,
                "documentation": completion.documentation,
                "insertText": completion.insert_text,
                "insertTextFormat": if completion.snippet { 2 } else { 1 },
            })
        })
        .collect::<Vec<_>>();
    json!({
        "isIncomplete": false,
        "items": items,
    })
}

/// Marks each item's documentation as the Markdown it is written in; a client
/// shows a bare string as it stands.
fn with_markdown(mut completion: Value) -> Value {
    for item in completion["items"].as_array_mut().into_iter().flatten() {
        if let Some(documentation) = item["documentation"].as_str() {
            item["documentation"] = json!({ "kind": "markdown", "value": documentation });
        }
    }
    completion
}

fn contract_completion_context(
    text: &str,
    offset: usize,
) -> Option<(doriac::names::GlobalSymbolKind, usize)> {
    use doriac::lexer::TokenKind;
    let source = doriac::source::SourceFile::new("<completion>", text.get(..offset)?);
    let tokens = doriac::lexer::Lexer::new(&source).lex().ok()?;
    let mut closed = 0_usize;
    let mut open = 0;
    for (index, token) in tokens.iter().enumerate().rev() {
        match token.kind {
            TokenKind::Greater => closed += 1,
            TokenKind::ShiftRight => closed += 2,
            TokenKind::Less => {
                if closed == 0 {
                    open += 1;
                } else {
                    closed -= 1;
                }
            }
            TokenKind::Uses => return Some((doriac::names::GlobalSymbolKind::Trait, open)),
            TokenKind::Implements => {
                return Some((doriac::names::GlobalSymbolKind::Interface, open))
            }
            TokenKind::Extends => {
                return tokens[..index]
                    .iter()
                    .rev()
                    .find_map(|token| match token.kind {
                        TokenKind::Interface => {
                            Some(Some((doriac::names::GlobalSymbolKind::Interface, open)))
                        }
                        TokenKind::Class => {
                            Some(Some((doriac::names::GlobalSymbolKind::Class, open)))
                        }
                        _ => None,
                    })
                    .flatten()
            }
            TokenKind::LeftBrace | TokenKind::RightBrace | TokenKind::Semicolon => return None,
            _ => {}
        }
    }
    None
}

fn contract_argument_type_parameters(
    text: &str,
    offset: usize,
    kind: GlobalSymbolKind,
    depth: usize,
) -> Vec<String> {
    // Recover an unfinished declaration with the compiler parser; type parameter
    // names come from its AST, never from splitting the header in the editor.
    let parsed = doriac::parse_source("<completion>", text).or_else(|_| {
        let prefix = &text[..offset];
        let tokens = doriac::lex_source("<completion>", prefix)?;
        let placeholder = tokens
            .iter()
            .rev()
            .find_map(|token| match &token.kind {
                TokenKind::Eof => None,
                TokenKind::Identifier(_) => Some(""),
                _ => Some("__DoriaCompletionType"),
            })
            .unwrap_or("__DoriaCompletionType");
        let suffix = if kind == GlobalSymbolKind::Trait {
            "; }"
        } else {
            " {}"
        };
        doriac::parse_source(
            "<completion>",
            format!("{prefix}\n{placeholder}{}{suffix}", ">".repeat(depth)),
        )
    });
    let Ok(program) = parsed else {
        return Vec::new();
    };
    program
        .items
        .iter()
        .filter_map(|item| match item {
            doriac::ast::Item::Class(declaration) => {
                Some((declaration.span, &declaration.type_params))
            }
            doriac::ast::Item::Interface(declaration) => {
                Some((declaration.span, &declaration.type_params))
            }
            doriac::ast::Item::Trait(declaration) => {
                Some((declaration.span, &declaration.type_params))
            }
            _ => None,
        })
        .filter(|(span, _)| span.start <= offset && offset <= span.end)
        .flat_map(|(_, parameters)| parameters.iter().map(|parameter| parameter.name.clone()))
        .collect()
}

fn extends_completion_context(text: &str, offset: usize) -> bool {
    let prefix = text.get(..offset).unwrap_or_default();
    let line = prefix.rsplit_once('\n').map_or(prefix, |(_, line)| line);
    let Some((before, after)) = line.rsplit_once("extends") else {
        return false;
    };
    let boundary = before
        .chars()
        .last()
        .is_none_or(|character| !is_identifier_character(character));
    boundary
        && !after.contains('{')
        && after.chars().all(|character| {
            is_identifier_character(character)
                || matches!(character, '\\' | '<' | '>' | ',' | ' ' | '\t')
        })
}

fn current_class_name_before_extends(text: &str, offset: usize) -> Option<String> {
    let prefix = text.get(..offset)?;
    let tokens = doriac::lex_source("<completion>".to_string(), prefix.to_string()).ok()?;
    tokens
        .windows(2)
        .rev()
        .find_map(|window| match (&window[0].kind, &window[1].kind) {
            (TokenKind::Class, TokenKind::Identifier(name)) => Some(name.clone()),
            _ => None,
        })
}

fn parent_completion_context(text: &str, offset: usize) -> bool {
    text.get(..offset)
        .is_some_and(|prefix| prefix.trim_end().ends_with("parent::"))
}

fn override_completion_context(text: &str, offset: usize) -> bool {
    let prefix = text.get(..offset).unwrap_or_default();
    let line = prefix
        .rsplit_once('\n')
        .map_or(prefix, |(_, line)| line)
        .trim();
    line.is_empty() || "override".starts_with(line)
}

fn named_argument_completion_context(text: &str, offset: usize) -> bool {
    let Some(prefix) = text.get(..offset) else {
        return false;
    };
    let segment = prefix
        .rsplit_once(['(', ','])
        .map_or(prefix, |(_, segment)| segment)
        .trim();
    segment.is_empty() || segment.chars().all(is_identifier_character)
}

fn is_identifier_character(character: char) -> bool {
    character == '_' || character.is_ascii_alphanumeric()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttributeCompletionContext {
    Name,
    Arguments {
        attribute: String,
        positional_count: usize,
        supplied_names: HashSet<String>,
        named_started: bool,
    },
}

fn attribute_completion_context(text: &str, offset: usize) -> Option<AttributeCompletionContext> {
    let prefix = text.get(..offset)?;
    let source = doriac::source::SourceFile::with_id(
        SourceId::default(),
        "<attribute-completion>",
        prefix.to_string(),
    );
    let tokens = doriac::lexer::Lexer::new(&source).lex().ok()?;
    let open = tokens
        .iter()
        .rposition(|token| token.kind == TokenKind::AttributeOpen)?;
    let mut application_start = open + 1;
    let mut paren_depth = 0_usize;
    for (index, token) in tokens.iter().enumerate().skip(application_start) {
        match token.kind {
            TokenKind::LeftParen => paren_depth += 1,
            TokenKind::RightParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::RightBracket if paren_depth == 0 => return None,
            TokenKind::Comma if paren_depth == 0 => application_start = index + 1,
            _ => {}
        }
    }

    let application_tokens = tokens
        .get(application_start..)
        .unwrap_or_default()
        .iter()
        .filter(|token| token.kind != TokenKind::Eof)
        .collect::<Vec<_>>();
    let Some(left_paren) = application_tokens
        .iter()
        .position(|token| token.kind == TokenKind::LeftParen)
    else {
        return Some(AttributeCompletionContext::Name);
    };
    let name_tokens = &application_tokens[..left_paren];
    let first = name_tokens.first()?.span.start;
    let last = name_tokens.last()?.span.end;
    let attribute = prefix.get(first..last)?.to_string();

    let mut positional_count = 0_usize;
    let mut supplied_names = HashSet::new();
    let mut named_started = false;
    let mut argument_tokens = Vec::<&Token>::new();
    let mut depth = 1_usize;
    for token in application_tokens.iter().skip(left_paren + 1) {
        match token.kind {
            TokenKind::LeftParen | TokenKind::LeftBracket | TokenKind::LeftBrace => depth += 1,
            TokenKind::RightParen | TokenKind::RightBracket | TokenKind::RightBrace => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            TokenKind::Comma if depth == 1 => {
                record_attribute_argument(
                    &argument_tokens,
                    &mut positional_count,
                    &mut supplied_names,
                    &mut named_started,
                    true,
                );
                argument_tokens.clear();
            }
            _ => argument_tokens.push(token),
        }
    }
    record_attribute_argument(
        &argument_tokens,
        &mut positional_count,
        &mut supplied_names,
        &mut named_started,
        false,
    );
    if !matches!(
        argument_tokens.as_slice(),
        [] | [Token {
            kind: TokenKind::Identifier(_),
            ..
        }]
    ) {
        return None;
    }
    Some(AttributeCompletionContext::Arguments {
        attribute,
        positional_count,
        supplied_names,
        named_started,
    })
}

fn record_attribute_argument(
    tokens: &[&Token],
    positional_count: &mut usize,
    supplied_names: &mut HashSet<String>,
    named_started: &mut bool,
    complete: bool,
) {
    if tokens.is_empty() {
        return;
    }
    if let [Token {
        kind: TokenKind::Identifier(name),
        ..
    }, Token {
        kind: TokenKind::Colon,
        ..
    }, ..] = tokens
    {
        supplied_names.insert(name.clone());
        *named_started = true;
    } else if (complete
        || !matches!(
            tokens,
            [Token {
                kind: TokenKind::Identifier(_),
                ..
            }]
        ))
        && !*named_started
    {
        *positional_count += 1;
    }
}

/// The names valid where no receiver precedes the cursor, with the locals in
/// scope at `offset`.
fn name_completion_items(analysis: &AnalysisSnapshot, offset: usize) -> Vec<Value> {
    let mut items = name_completion_list();
    items.extend(
        analysis
            .local_completions_at_offset(offset)
            .into_iter()
            .map(|completion| {
                json!({
                    "label": completion.label,
                    "kind": 6,
                    "detail": completion.detail,
                })
            }),
    );
    items
}

fn scalar_runtime_type_description(name: &str) -> Option<&'static str> {
    match name {
        "float" => {
            Some("Implemented canonical IEEE 754 binary64 scalar type; exact alias of `float64`.")
        }
        "float64" => Some("Implemented IEEE 754 binary64 scalar type; exact alias of `float`."),
        "float32" => Some("Implemented distinct IEEE 754 binary32 scalar type."),
        "bool" => Some(
            "Implemented Copy scalar type with runtime locals, parameters, returns, calls, and short-circuit operators.",
        ),
        _ => None,
    }
}

fn shared_ownership_type_description(name: &str) -> Option<&'static str> {
    match name {
        "SharedReference" => Some(
            "`SharedReference<T>` is a non-thread-safe owning move value for a readonly shared class allocation, including an interface view. `SharedReference<I> $owner = shared new Concrete()` uses checked nominal conformance without wrapper covariance. Ownership is duplicated only by explicit `share()`. It never converts to the writable family; readonly shared collection, scalar, string, and `mixed` payload execution remain unsupported.",
        ),
        "WeakReference" => Some(
            "`WeakReference<T>` is a non-thread-safe non-owning move value created from `SharedReference<T>`. `acquire()` returns `?SharedReference<T>` while the payload is alive and `null` after final strong release, preserving an interface payload's exact view. It never crosses ownership families.",
        ),
        "WritableSharedReference" => Some(
            "`WritableSharedReference<T>` is a non-thread-safe owning move value in the writable shared family. Ownership is duplicated only by explicit `share()`; payload access requires a lifetime-owning object obtained with `acquireReadonlyAccess()` or `acquireWritableAccess()`. It never converts to `SharedReference<T>`. Class, interface, generic class, typed-array, List, Dictionary, Set, and Bytes payloads execute; scalar, string, and `mixed` composition remain deferred.",
        ),
        "WritableWeakReference" => Some(
            "`WritableWeakReference<T>` is the non-thread-safe non-owning move value for the writable family. `acquire()` returns `?WritableSharedReference<T>` while the payload is alive, preserving its interface view when T is an interface, and never crosses into the readonly family.",
        ),
        "ReadonlySharedReferenceAccess" => Some(
            "`ReadonlySharedReferenceAccess<T>` is a non-thread-safe owned move value holding a readonly lease and keeping a writable-family payload alive for its full lifetime. It forwards readonly class/interface requirements and supported collection access. Borrowed payload views cannot outlive the lease. It cannot be shared, weakened, copied, or converted between families.",
        ),
        "WritableSharedReferenceAccess" => Some(
            "`WritableSharedReferenceAccess<T>` is a non-thread-safe owned move value holding an exclusive writable lease, including for interface payloads. Its binding must be `writable` to mutate through it; borrowed payload views cannot outlive the lease. It cannot be shared, weakened, copied, or converted between families.",
        ),
        _ => None,
    }
}

fn integer_type_description(name: &str) -> Option<&'static str> {
    match name {
        "int" => {
            Some("Implemented signed 64-bit integer type. `int` is an exact alias for `int64`.")
        }
        "int8" => Some("Implemented signed 8-bit integer type."),
        "int16" => Some("Implemented signed 16-bit integer type."),
        "int32" => Some("Implemented signed 32-bit integer type."),
        "int64" => {
            Some("Implemented signed 64-bit integer type; the same canonical type as `int`.")
        }
        "uint8" => Some("Implemented unsigned 8-bit integer type."),
        "uint16" => Some("Implemented unsigned 16-bit integer type."),
        "uint32" => Some("Implemented unsigned 32-bit integer type."),
        "uint64" => Some("Implemented unsigned 64-bit integer type."),
        _ => None,
    }
}

#[cfg(test)]
fn hover_at_offset(text: &str, offset: usize) -> Option<Value> {
    let analysis = AnalysisSnapshot::analyze("<lsp>", text);
    hover_at_offset_with_analysis(text, offset, &analysis)
}

fn hover_at_offset_with_analysis(
    text: &str,
    offset: usize,
    analysis: &AnalysisSnapshot,
) -> Option<Value> {
    if let Some(hover) = analysis.hover_at_offset(offset) {
        return Some(json!({
            "contents": {
                "kind": "markdown",
                "value": hover.markdown,
            },
            "range": span_to_range(text, hover.span),
        }));
    }

    let tokens = doriac::lex_source("<lsp>", text.to_string()).ok()?;
    let token_index = tokens.iter().position(|token| {
        !matches!(token.kind, TokenKind::Eof)
            && token.span.start <= offset
            && offset < token.span.end
    })?;
    let token = &tokens[token_index];
    if let Some(hover) = AnalysisSnapshot::namespace_part_hover(&tokens, token_index) {
        return Some(json!({
            "contents": { "kind": "markdown", "value": hover.markdown },
            "range": span_to_range(text, hover.span),
        }));
    }
    if let Some((description, span)) = compiler_known_type_hover_at(&tokens, token_index) {
        return Some(json!({
            "contents": {
                "kind": "markdown",
                "value": description,
            },
            "range": span_to_range(text, span),
        }));
    }
    let description = contextual_word_hover_at(&tokens, token_index)
        .map(ToOwned::to_owned)
        .or_else(|| intrinsic_companion_hover_at(&tokens, token_index))
        .or_else(|| compiler_builtin_hover_at(&tokens, token_index))
        .or_else(|| integer_conversion_hover_at(&tokens, token_index).map(ToOwned::to_owned))
        .or_else(|| builtin_method_hover_at(&tokens, token_index))
        .or_else(|| hover_description(&token.kind).map(ToOwned::to_owned))?;

    Some(json!({
        "contents": {
            "kind": "markdown",
            "value": description,
        },
        "range": span_to_range(text, token.span),
    }))
}

/// Words that mean something only where they stand: `struct` and `union`
/// after `extern "C"`, and the key and value of a `declare` directive.
fn contextual_word_hover_at(tokens: &[Token], token_index: usize) -> Option<&'static str> {
    let preceding = |distance: usize| {
        token_index
            .checked_sub(distance)
            .map(|index| &tokens[index].kind)
    };
    match &tokens[token_index].kind {
        TokenKind::Identifier(name)
            if matches!(preceding(2), Some(TokenKind::Extern)) && name == "struct" =>
        {
            Some("Declares a C struct: named fields, laid out by the C rules of the target. A value is copied like a number. Without a body it is an incomplete type, used only behind a pointer.")
        }
        TokenKind::Identifier(name)
            if matches!(preceding(2), Some(TokenKind::Extern)) && name == "union" =>
        {
            Some("Declares a C union: members that share one storage, laid out by the C rules of the target. Reading a member needs an unsafe context.")
        }
        TokenKind::Unsafe if matches!(preceding(2), Some(TokenKind::Declare)) => Some(
            "The file's policy for unsafe code: `\"deny\"` or `\"allow\"`. A package that denies unsafe code cannot be relaxed by one of its files.",
        ),
        _ => None,
    }
}

fn compiler_builtin_hover_at(tokens: &[Token], token_index: usize) -> Option<String> {
    let TokenKind::Identifier(name) = &tokens.get(token_index)?.kind else {
        return None;
    };
    let builtin = Builtin::from_name(name)?;
    Some(format!(
        "```doria\n{}\n```\n\n{}",
        builtin.signature(),
        builtin_documentation_with_effects(builtin)
    ))
}

fn compiler_known_type_hover_at(tokens: &[Token], token_index: usize) -> Option<(String, Span)> {
    if token_index < 6 {
        return None;
    }
    let segment = &tokens[token_index - 6..=token_index];
    let [Token {
        kind: TokenKind::Identifier(root),
        ..
    }, Token {
        kind: TokenKind::Backslash,
        ..
    }, Token {
        kind: TokenKind::Identifier(standard),
        ..
    }, Token {
        kind: TokenKind::Backslash,
        ..
    }, Token {
        kind: TokenKind::Identifier(module),
        ..
    }, Token {
        kind: TokenKind::Backslash,
        ..
    }, Token {
        kind: TokenKind::Identifier(name),
        ..
    }] = segment
    else {
        return None;
    };
    if root != "Doria" || standard != "Std" {
        return None;
    }
    let qualified = format!("Doria\\Std\\{module}\\{name}");
    let documentation = compiler_known_types::documentation(&qualified)?;
    Some((
        format!("```doria\n{qualified}\n```\n\n{documentation}"),
        Span::new(segment[0].span.start, segment[6].span.end),
    ))
}

fn builtin_documentation(builtin: Builtin) -> &'static str {
    match builtin {
        Builtin::Panic => {
            "Terminates execution with a fatal panic, a call path, and status 101. Panics are not checked errors and are not catchable."
        }
        Builtin::ReadLine => {
            "Writes and flushes the prompt, then reads one UTF-8 line. Returns `null` only at EOF and `\"\"` for a blank line. I/O and invalid UTF-8 failures are checked errors."
        }
        Builtin::Sprintf => {
            "Formats values with a compile-time-checked literal format string without performing I/O."
        }
        Builtin::Printf => {
            "Writes a compile-time-checked format with no added newline. Output failure is a checked I/O error."
        }
        Builtin::ReadFile => {
            "Reads a complete UTF-8 text file. I/O and invalid UTF-8 failures are distinct checked errors."
        }
        Builtin::WriteFile => {
            "Creates or truncates a UTF-8 text file and writes exact bytes. Failure is a checked I/O error."
        }
        Builtin::AppendFile => {
            "Creates or appends exact UTF-8 bytes. Failure is a checked I/O error."
        }
        Builtin::WriteStderr => {
            "Writes exact UTF-8 bytes to stderr without adding a newline. Failure is a checked I/O error."
        }
        Builtin::ReadFileBytes => {
            "Reads a whole file as raw bytes without UTF-8 validation. Failure is a checked I/O error."
        }
        Builtin::WriteFileBytes => {
            "Creates or truncates a file with exact bytes. Failure is a checked I/O error."
        }
        Builtin::AppendFileBytes => {
            "Creates or appends exact bytes. Failure is a checked I/O error."
        }
        Builtin::ReadStdinBytes => {
            "Reads all standard input as raw bytes, returning empty `Bytes` at EOF. Failure is a checked I/O error."
        }
        Builtin::WriteStdoutBytes => {
            "Writes exact bytes to standard output. Failure is a checked I/O error."
        }
        Builtin::WriteStderrBytes => {
            "Writes exact bytes to standard error. Failure is a checked I/O error."
        }
    }
}

fn builtin_documentation_with_effects(builtin: Builtin) -> String {
    let mut documentation = builtin_documentation(builtin).to_string();
    let ambient = builtin.ambient_error_types();
    if !ambient.is_empty() {
        documentation.push_str("\n\n**Ambient I/O:**\n\n");
        documentation.push_str(
            &ambient
                .iter()
                .map(|effect| format!("- `{effect}`"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        documentation.push_str(
            "\n\nThese checked runtime outcomes propagate without requiring source `throws`.",
        );
    }
    documentation
}

fn intrinsic_companion_hover_at(tokens: &[Token], token_index: usize) -> Option<String> {
    if token_index < 2 || !matches!(tokens[token_index - 1].kind, TokenKind::DoubleColon) {
        return None;
    }
    let TokenKind::Identifier(companion) = &tokens[token_index - 2].kind else {
        return None;
    };
    let TokenKind::Identifier(method) = &tokens[token_index].kind else {
        return None;
    };
    if token_index >= 3 && matches!(tokens[token_index - 3].kind, TokenKind::Backslash) {
        return None;
    }
    analysis::companion_member_hover(companion, method)
}

struct BuiltinMethod {
    name: &'static str,
    signature: &'static str,
    documentation: &'static str,
}

const SHARED_OWNERSHIP_METHODS: &[BuiltinMethod] = &[
    BuiltinMethod {
        name: "share",
        signature: "function share(): SharedReference<T> | WritableSharedReference<T>",
        documentation: "Creates one additional owner in the receiver's existing shared-ownership family.",
    },
    BuiltinMethod {
        name: "createWeakReference",
        signature: "function createWeakReference(): WeakReference<T> | WritableWeakReference<T>",
        documentation: "Creates a non-owning reference in the receiver's existing shared-ownership family.",
    },
    BuiltinMethod {
        name: "acquire",
        signature: "function acquire(): ?SharedReference<T> | ?WritableSharedReference<T>",
        documentation: "Attempts to create a strong owner from a weak reference without changing ownership families. Returns `null` after the payload has been destroyed.",
    },
    BuiltinMethod {
        name: "acquireReadonlyAccess",
        signature: "function acquireReadonlyAccess(): ReadonlySharedReferenceAccess<T>",
        documentation: "Acquires owned readonly access to a writable shared payload. Multiple readonly accesses may coexist.",
    },
    BuiltinMethod {
        name: "acquireWritableAccess",
        signature: "function acquireWritableAccess(): WritableSharedReferenceAccess<T>",
        documentation: "Acquires owned exclusive writable access to a writable shared payload.",
    },
];

fn builtin_method_hover_at(tokens: &[Token], token_index: usize) -> Option<String> {
    if token_index == 0
        || !matches!(
            tokens[token_index - 1].kind,
            TokenKind::Arrow | TokenKind::QuestionArrow
        )
    {
        return None;
    }
    let TokenKind::Identifier(name) = &tokens[token_index].kind else {
        return None;
    };
    let method = SHARED_OWNERSHIP_METHODS
        .iter()
        .find(|method| method.name == name)?;
    Some(format!(
        "```doria\n{}\n```\n\n{}",
        method.signature, method.documentation
    ))
}

fn integer_conversion_hover_at(tokens: &[Token], token_index: usize) -> Option<&'static str> {
    let TokenKind::Identifier(name) = &tokens[token_index].kind else {
        return None;
    };

    if let Some(description) = integer_conversion_description(name) {
        return Some(description);
    }

    if token_index < 2 {
        return None;
    }
    if !matches!(tokens[token_index - 1].kind, TokenKind::DoubleColon) {
        return None;
    }

    let TokenKind::Identifier(companion) = &tokens[token_index - 2].kind else {
        return None;
    };
    match (companion.as_str(), name.as_str()) {
        ("Int", "toFloat") => cross_kind_conversion_description("Int::toFloat"),
        ("Float", "toInt") => cross_kind_conversion_description("Float::toInt"),
        (_, "from") => integer_conversion_description(companion),
        _ => None,
    }
}

fn cross_kind_conversion_description(name: &str) -> Option<&'static str> {
    match name {
        "Int::toFloat" => Some(
            "`Int::toFloat(value)` converts canonical `int`/`int64` to canonical `float`/`float64` using IEEE 754 round-to-nearest, ties-to-even, without panicking.",
        ),
        "Float::toInt" => Some(
            "`Float::toInt(value)` truncates canonical `float`/`float64` toward zero to canonical `int`/`int64`; NaN, infinity, and out-of-range values panic.",
        ),
        _ => None,
    }
}

fn integer_conversion_description(companion: &str) -> Option<&'static str> {
    match companion {
        "Int" => Some(
            "`Int::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `int`, the exact `int64` alias. Out-of-range conversion panics.",
        ),
        "Int8" => Some(
            "`Int8::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `int8`. Out-of-range conversion panics.",
        ),
        "Int16" => Some(
            "`Int16::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `int16`. Out-of-range conversion panics.",
        ),
        "Int32" => Some(
            "`Int32::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `int32`. Out-of-range conversion panics.",
        ),
        "Int64" => Some(
            "`Int64::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `int64`, the same canonical type as `int`. Out-of-range conversion panics.",
        ),
        "UInt8" => Some(
            "`UInt8::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `uint8`. Out-of-range conversion panics.",
        ),
        "UInt16" => Some(
            "`UInt16::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `uint16`. Out-of-range conversion panics.",
        ),
        "UInt32" => Some(
            "`UInt32::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `uint32`. Out-of-range conversion panics.",
        ),
        "UInt64" => Some(
            "`UInt64::from(value)` explicitly converts one integer or C boundary value, such as a `CLong`, to `uint64`. Out-of-range conversion panics.",
        ),
        _ => None,
    }
}

/// The compiler's documentation of `Bytes` and the typed regions.
fn region_type_description(name: &str) -> Option<&'static str> {
    use doriac::types::{ByteRegionKind, ResolvedType};
    let ty = match ByteRegionKind::from_array_source_name(name) {
        // The text is the same for every element type.
        Some(kind) => ResolvedType::ArrayRegion(kind, Box::new(ResolvedType::Bool)),
        None => doriac::byte_intrinsics::type_from_source_name(name)?,
    };
    doriac::byte_intrinsics::type_documentation(&ty)
}

/// What the types a program names without an import are for.
pub(crate) fn core_type_description(name: &str) -> Option<&'static str> {
    match name {
        "mixed" => Some(
            "The dynamic boundary type: a boxed runtime value that accepts any type but rejects every operation until narrowed with the exact `is` type-test operator or an exact `match` type-binding pattern. `?mixed` adds nullability.",
        ),
        "Error" => Some(
            "`interface Error` is the compiler-known checked-error contract. Nominal conformance, including through an Error subinterface, requires an externally accessible readonly stored `string $message`. Subinterfaces participate in throws coverage, ordered catches, and typed toThrow inspectors while preserving concrete Error identity.",
        ),
        "Displayable" => Some(
            "`interface Displayable` requires exactly `function toString(): string`. Concrete, constrained, erased, inherited, and narrowed views use the same canonical display in interpolation, echo, string-anchored concatenation, and `%s`, with no implicit string assignment or argument conversion.",
        ),
        "List" => Some(
            "`List<T>` is the growable, insertion-ordered sequence: `add`, `insertAt`, `removeAt`, `pop`, `get` (`?T`, `null` when the index is out of range), `contains`, `first`/`last`, and the `count`/`isEmpty` properties. An owned move type.",
        ),
        "Dictionary" => Some(
            "`Dictionary<K, V>` is the insertion-ordered map: `get` (`?V`), `set`, `remove` (`?V`), `containsKey`, `containsValue`, `clear`, the foreach-only `keys`/`values` projections, and `count`/`isEmpty`. Keys require `Hashable`; nullable keys do not inherit payload conformance. An owned move type.",
        ),
        "Set" => Some(
            "`Set<T>` is the insertion-ordered unique-element collection: `Set::from`, `add`, `remove`, `contains`, `union`/`intersect`/`difference`, and `count`/`isEmpty`. Elements require `Hashable`. An owned move type.",
        ),
        "SortedDictionary" => Some(
            "`SortedDictionary<K, V>` is a key-ordered map with the `Dictionary` member surface. Keys and the `keys`/`values` projections use ascending `Comparable<K>` order. An owned move type.",
        ),
        "SortedSet" => Some(
            "`SortedSet<T>` is an ascending-order unique-element collection with the `Set` member surface. Elements require `Comparable<T>`. An owned move type.",
        ),
        "PriorityQueue" => Some(
            "`PriorityQueue<T>` is a min-priority queue: `push`, `pop`, `peek`, `count`, and `isEmpty`. It deliberately has no `foreach` order. Elements require `Comparable<T>`. An owned move type.",
        ),
        "Deque" => Some(
            "`Deque<T>` is a double-ended queue: `pushFront`/`pushBack`, `popFront`/`popBack`, `peekFront`/`peekBack`, `count`, and `isEmpty`. Iteration runs front to back. An owned move type.",
        ),
        "String" => Some(
            "`String` is the companion for canonical string operations. Text indices and lengths use Unicode extended grapheme clusters unless the API explicitly says bytes.",
        ),
        name @ ("SharedReference"
        | "WeakReference"
        | "WritableSharedReference"
        | "WritableWeakReference"
        | "ReadonlySharedReferenceAccess"
        | "WritableSharedReferenceAccess") => shared_ownership_type_description(name),
        companion @ ("Int" | "Int8" | "Int16" | "Int32" | "Int64" | "UInt8" | "UInt16"
        | "UInt32" | "UInt64") => integer_conversion_description(companion),
        name @ ("Bytes" | "ArrayRegion" | "WritableArrayRegion") => {
            region_type_description(name)
        }
        _ => None,
    }
}

fn hover_description(kind: &TokenKind) -> Option<&'static str> {
    match kind {
        TokenKind::Class => Some("Declares a Doria class."),
        TokenKind::Open => {
            Some("Permits subclassing on a class or creates a virtual method slot on a method.")
        }
        TokenKind::Override => Some(
            "Marks a method as the checked implementation of an inherited open virtual slot, or marks a constructor parameter as reusing one inherited property without creating storage.",
        ),
        TokenKind::Parameter => Some(
            "Marks a constructor-only parameter. The binding is available in `__construct` and declares no property or object storage.",
        ),
        TokenKind::Extends => Some(
            "Declares the single visible open parent of a class, or the parent contracts of an interface.",
        ),
        TokenKind::Interface => Some(
            "Declares a nominal interface with checked generic requirements and parent contracts. Owned and borrowed interface values support erased calls, narrowing, and shared payload views. Core-contract operations and public iteration execute through compiler-selected contracts; selected trait members can satisfy interface requirements.",
        ),
        TokenKind::Implements => Some(
            "Declares checked nominal conformance. Concrete and specialized constrained calls remain direct; interface-erased calls use the requirement contract. Trait-dependent obligations are checked against the final selected members.",
        ),
        TokenKind::Function => Some(
            "Declares a named function or method, an anonymous block closure, or a structural function type according to context. Function types preserve readonly, writable, or once invocation; parameter ownership; and checked effects. The compiler checks structural callable compatibility.",
        ),
        TokenKind::Fn => Some(
            "Declares an arrow closure. Parameters are explicitly typed and the return type is inferred from the expression body. Enclosing locals must be listed explicitly in a `with` clause. The compiler checks closure signatures, captures, ownership, invocation mode, checked effects, and escape.",
        ),
        TokenKind::With => Some(
            "Introduces an explicit closure capture list. A bare capture is readonly, `writable` requests exclusive writable access, and `take` transfers ownership. The compiler validates capture names, modes, ownership, lifetimes, and escape.",
        ),
        TokenKind::Let => Some("Declares a local binding with an inferred type."),
        TokenKind::Take => Some(
            "Transfers ownership in a parameter or capture, or explicitly moves a value in an expression. In a consuming method, `take $this->field` extracts an owned field and consumes the receiver without running its own destructor.",
        ),
        TokenKind::Borrow => Some(
            "Retains a source loan through a promoted constructor parameter. `borrow` retains a readonly source loan; `borrow writable` retains exclusive writable access. The object borrows its source without taking ownership and cannot outlive that source.",
        ),
        TokenKind::Writable => Some(
            "Marks a binding, property, parameter, or method receiver as mutable. A `writable` parameter lends the caller's own storage for every type, numbers included, so an assignment in the function changes the caller's value and the parameter takes no default. In a structural function type it may independently mark writable invocation or a writable parameter borrow.",
        ),
        TokenKind::Unsafe => Some(
            "Marks code whose correctness the compiler cannot check. `unsafe { ... }` is a block and `unsafe(value)` covers one expression; both allow calls to C and to `unsafe function`s, pointer access, and other operations that carry obligations. `unsafe function` declares such an obligation: every call needs an unsafe context, and the function's `@safety` documentation states what the caller must ensure. The body of an `unsafe function` is an ordinary context.",
        ),
        TokenKind::Extern => Some(
            "Declares what Doria shares with C. `extern \"C\" { ... }` declares C functions the program calls. `extern \"C\" function` with a body is a Doria function C can call back. `extern \"C\" struct` and `extern \"C\" union` declare C data types. In a type, `extern \"C\" function(int32): int32` is a C function pointer.",
        ),
        TokenKind::Declare => Some(
            "Sets a policy for the whole file. Directives come first, before `namespace` and `use`. `declare(unsafe: \"deny\");` rejects every unsafe context and foreign declaration in the file; `declare(unsafe: \"allow\");` is the default.",
        ),
        TokenKind::Once => Some(
            "Marks a structural function type as consuming and one-shot. Calling a value of this type consumes the function value. The compiler infers and enforces closure invocation modes.",
        ),
        TokenKind::Internal => {
            Some("Marks a class member as hidden from the external object surface.")
        }
        TokenKind::Readonly => Some("Reserved for explicit readonly syntax."),
        TokenKind::Return => Some("Returns a value from the current function."),
        TokenKind::If => Some("Selects statement control flow when its condition is true."),
        TokenKind::Else => Some("Selects the next branch when preceding conditions are false."),
        TokenKind::While => Some("Repeats a statement block while its condition remains true."),
        TokenKind::Do => Some("Runs a statement block before testing its `while` condition."),
        TokenKind::When => Some(
            "Begins an exhaustive conditional expression whose selected branch yields a value.",
        ),
        TokenKind::Given => Some(
            "Runs scoped setup and ordered boolean predicates before an attached `if`, `when`, or `while` condition.",
        ),
        TokenKind::Finally => Some(
            "Runs exactly once when the attached control-flow construct leaves normally or through a structured transfer. Fatal panic bypasses it.",
        ),
        TokenKind::Try => Some(
            "Protects operations with checked effects so source-ordered `catch` clauses can handle them.",
        ),
        TokenKind::Catch => Some(
            "Handles a declared checked-error type and its conforming descendants from the protected `try` block. `catch (Error)` is the catch-all form.",
        ),
        TokenKind::Throw => {
            Some("Transfers ownership of one explicit `Error` value as a checked effect.")
        }
        TokenKind::Throws => Some(
            "Declares a reusable callable's source-ordered checked-error effect set. The selected program entrypoint may omit it and infer escaping effects.",
        ),
        TokenKind::Echo => Some(
            "`echo value;` writes the displayed value. `Doria\\Std\\Io\\IoError` is an ambient checked runtime effect and does not require source `throws`.",
        ),
        TokenKind::New => Some("Constructs an instance of a class."),
        TokenKind::For => Some(
            "Repeats a statement block. The first part runs once before the loop, the second is the condition checked before each pass, and the third runs after each pass.",
        ),
        TokenKind::Break => Some("Leaves the nearest enclosing loop."),
        TokenKind::Continue => {
            Some("Ends this pass of the nearest enclosing loop and starts the next one.")
        }
        TokenKind::Foreach => Some(
            "Iterates over supported collections, byte and array regions, ranges, or an Iterable/Iterator contract. Every binding requires an explicit type. User-defined iteration is value-only; built-in sequence indices and dictionary keys retain their compiler-defined roles.",
        ),
        TokenKind::As => Some(
            "Introduces a typed `foreach` binding, an import alias, or an authored trait alias/access adaptation.",
        ),
        TokenKind::Static => Some("Declares a static method or property."),
        TokenKind::SelfType => Some(
            "Reserved declaring-class qualifier and type: `self::member` or a `self` return type. Interface return `self` denotes the exact dynamic implementer; trait `self` remains composer-dependent.",
        ),
        TokenKind::Parent => Some(
            "Direct parent-implementation qualifier. Calls through `parent::` bypass virtual dispatch.",
        ),
        TokenKind::Trait => Some(
            "Declares a trait. Composition specializes its members in each using class, preserving authored origins, alias identities, and checked requirements.",
        ),
        TokenKind::Uses => Some(
            "Composes trait members with compiler-checked substitutions, adaptations, and requirements. Selected methods, properties, and constants become members of the composing class.",
        ),
        TokenKind::Insteadof => Some(
            "Selects a trait method over the listed conflicting origins. Excluded implementations remain available for explicit aliases; alias and original method identities stay distinct.",
        ),
        TokenKind::Const => Some("Declares a compile-time-evaluated constant."),
        TokenKind::Enum => Some("Declares a nominal Doria enum type."),
        TokenKind::Case => Some("Declares a case inside an enum."),
        TokenKind::Match => Some(
            "Begins an exhaustive expression that selects one value through enum, constant, null, exact-type, or ordered bool patterns.",
        ),
        TokenKind::Default => Some("Declares the fallback arm of a `match` expression."),
        TokenKind::Not => Some("Boolean NOT operator; exact synonym for `!`."),
        TokenKind::And => Some("Boolean AND operator; exact synonym for `&&`."),
        TokenKind::Or => Some("Boolean OR operator; exact synonym for `||`."),
        TokenKind::Xor => Some("Bool-only exclusive OR operator."),
        TokenKind::Is => Some(
            "Exact type-test operator. `value is Type` narrows `mixed` and nullable values on the true branch.",
        ),
        TokenKind::Void => Some("The `void` return type."),
        TokenKind::IntType => integer_type_description("int"),
        TokenKind::Int8Type => integer_type_description("int8"),
        TokenKind::Int16Type => integer_type_description("int16"),
        TokenKind::Int32Type => integer_type_description("int32"),
        TokenKind::Int64Type => integer_type_description("int64"),
        TokenKind::UInt8Type => integer_type_description("uint8"),
        TokenKind::UInt16Type => integer_type_description("uint16"),
        TokenKind::UInt32Type => integer_type_description("uint32"),
        TokenKind::UInt64Type => integer_type_description("uint64"),
        TokenKind::FloatType => scalar_runtime_type_description("float"),
        TokenKind::Float32Type => scalar_runtime_type_description("float32"),
        TokenKind::Float64Type => scalar_runtime_type_description("float64"),
        TokenKind::StringType => Some(
            "The immutable UTF-8 `string` primitive type. Its nullable form `?string` is one instance of the general `?T` nullable model (`??`, `?->`, and `!= null` / `is` narrowing); `read_line` returning `?string` at EOF is just one producer.",
        ),
        TokenKind::BoolType => scalar_runtime_type_description("bool"),
        TokenKind::True | TokenKind::False => Some("Boolean literal."),
        TokenKind::Null => Some(
            "The `null` literal: the absent value of any nullable type `?T`. Assign it to a `?T` binding or compare with `== null` / `!= null`; a `!= null` guard narrows `?T` to `T`.",
        ),
        TokenKind::Reserved(_) => Some("Reserved for future Doria syntax."),
        TokenKind::Identifier(name) if Builtin::from_name(name).is_some() => {
            Builtin::from_name(name).map(builtin_documentation)
        }
        TokenKind::Identifier(name) => match name.as_str() {
            "toString" => Some(
                "`function toString(): string` is the exact externally accessible readonly instance method required by `Displayable`.",
            ),
            "resource" => Some("Reserved for future PHP interop; not a usable core type."),
            name => core_type_description(name),
        },
        TokenKind::Variable(name) if name == "this" => {
            Some("The object the method was called on.")
        }
        TokenKind::Variable(_) => Some("Doria variable. Variables must be declared before use."),
        _ => None,
    }
}

fn diagnostic_to_lsp(uri: &str, text: &str, diagnostic: &Diagnostic) -> Value {
    let primary = diagnostic
        .labels
        .iter()
        .find(|label| label.role == LabelRole::Primary)
        .or_else(|| diagnostic.labels.first());
    let primary_span = primary.map_or(diagnostic.span, |label| label.span);
    let message = diagnostic_message(diagnostic);

    let mut value = json!({
        "range": span_to_range(text, primary_span),
        "severity": lsp_severity(diagnostic.severity),
        "code": diagnostic.code,
        "source": "doriac",
        "message": message,
        "codeDescription": diagnostic.documentation.as_ref().and_then(|docs| {
            docs.url.as_ref().map(|url| json!({ "href": url }))
        }),
    });
    value["data"] = json!({
        "kind": diagnostic.kind.as_str(),
        "developmentOnly": diagnostic.development_only,
        "causeId": diagnostic.cause_id,
        "fixes": diagnostic.fixes.iter().map(|fix| json!({
            "title": fix.title,
            "applicability": fix.applicability.as_str(),
            "edits": fix.edits.iter().filter_map(|edit| {
                let edit_uri = diagnostic_source_uri(uri, &edit.source)?;
                Some(json!({
                    "uri": edit_uri,
                    "range": span_to_range(
                        if matches!(&edit.source, DiagnosticSource::Current) { text } else { "" },
                        edit.span,
                    ),
                    "newText": edit.replacement,
                }))
            }).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    if let Some(fix) = diagnostic
        .fixes
        .iter()
        .find_map(|fix| match fix.edits.as_slice() {
            [edit]
                if fix.applicability == FixApplicability::MachineApplicable
                    && matches!(&edit.source, DiagnosticSource::Current) =>
            {
                Some(edit)
            }
            _ => None,
        })
    {
        value["data"]["fix"] = json!({
            "range": span_to_range(text, fix.span),
            "newText": fix.replacement,
        });
    }
    let related = diagnostic
        .labels
        .iter()
        .filter(|label| label.role == LabelRole::Secondary)
        .filter_map(|label| {
            let related_uri = diagnostic_source_uri(uri, &label.source)?;
            Some(json!({
                "location": {
                    "uri": related_uri,
                    "range": span_to_range(
                        if matches!(&label.source, DiagnosticSource::Current) { text } else { "" },
                        label.span,
                    ),
                },
                "message": label.message,
            }))
        })
        .collect::<Vec<_>>();
    if !related.is_empty() {
        value["relatedInformation"] = Value::Array(related);
    }
    value
}

fn diagnostic_message(diagnostic: &Diagnostic) -> String {
    let primary = diagnostic
        .labels
        .iter()
        .find(|label| label.role == LabelRole::Primary)
        .or_else(|| diagnostic.labels.first());
    let mut message = diagnostic.title.clone();
    if let Some(primary) = primary.filter(|label| !label.message.is_empty()) {
        if diagnostic_text_is_equivalent(&message, &primary.message) {
            message.clone_from(&primary.message);
        } else {
            message.push('\n');
            message.push_str(&primary.message);
        }
    }
    if let Some(explanation) = &diagnostic.explanation {
        message.push_str("\n\nWhy: ");
        message.push_str(explanation);
    }
    for help in &diagnostic.helps {
        message.push_str("\nHelp: ");
        message.push_str(help);
    }
    message
}

fn diagnostic_text_is_equivalent(left: &str, right: &str) -> bool {
    fn normalized(text: &str) -> String {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches(['.', ':', ';'])
            .to_lowercase()
    }

    normalized(left) == normalized(right)
}

fn lsp_severity(severity: DiagnosticSeverity) -> u8 {
    match severity {
        DiagnosticSeverity::Error => 1,
        DiagnosticSeverity::Warning => 2,
        DiagnosticSeverity::Note => 3,
    }
}

fn spans_overlap(left: Span, right: Span) -> bool {
    left.start < right.end && right.start < left.end
}

fn diagnostic_source_uri(current_uri: &str, source: &DiagnosticSource) -> Option<String> {
    match source {
        DiagnosticSource::Current => Some(current_uri.to_string()),
        DiagnosticSource::Path(path) if path.contains("://") => Some(path.clone()),
        DiagnosticSource::Path(path) => Some(format!("file://{path}")),
        DiagnosticSource::Unavailable => None,
    }
}

fn span_to_range(text: &str, span: Span) -> Value {
    let start = byte_offset_to_position(text, span.start);
    let end = byte_offset_to_position(text, span.end);
    json!({
        "start": {
            "line": start.line,
            "character": start.character,
        },
        "end": {
            "line": end.line,
            "character": end.character,
        },
    })
}

fn test_document_symbols(analysis: &AnalysisSnapshot, text: &str) -> Value {
    let facts = analysis.test_semantics();
    let source_id = analysis.source_id();
    let mut symbols = Vec::<(usize, Value)>::new();
    for suite in facts
        .suites
        .iter()
        .filter(|suite| suite.call_name_span.source == source_id && suite.parent_suite.is_none())
    {
        symbols.push((
            suite.authored_ordinal,
            test_suite_document_symbol(suite, facts, source_id, text),
        ));
    }
    for test in facts
        .tests
        .iter()
        .filter(|test| test.call_name_span.source == source_id && test.suite.is_none())
    {
        symbols.push((test.authored_ordinal, test_case_document_symbol(test, text)));
    }
    symbols.sort_by_key(|(ordinal, _)| *ordinal);
    Value::Array(symbols.into_iter().map(|(_, symbol)| symbol).collect())
}

fn test_suite_document_symbol(
    suite: &doriac::testing::BehavioralTestSuite,
    facts: &doriac::testing::TestSemanticFacts,
    source_id: doriac::source::SourceId,
    text: &str,
) -> Value {
    let mut children = Vec::<(usize, Value)>::new();
    for nested in facts.suites.iter().filter(|candidate| {
        candidate.call_name_span.source == source_id
            && candidate.parent_suite.as_deref() == Some(suite.identity.as_str())
    }) {
        children.push((
            nested.authored_ordinal,
            test_suite_document_symbol(nested, facts, source_id, text),
        ));
    }
    for test in facts.tests.iter().filter(|test| {
        test.call_name_span.source == source_id
            && test.suite.as_deref() == Some(suite.identity.as_str())
    }) {
        children.push((test.authored_ordinal, test_case_document_symbol(test, text)));
    }
    children.sort_by_key(|(ordinal, _)| *ordinal);
    json!({
        "name": suite.display_name,
        "detail": "Behavioral Test Suite",
        "kind": 3,
        "range": span_to_range(text, suite.declaration_span),
        "selectionRange": span_to_range(text, suite.call_name_span),
        "children": children.into_iter().map(|(_, child)| child).collect::<Vec<_>>(),
    })
}

fn test_case_document_symbol(test: &doriac::testing::TestSemanticInfo, text: &str) -> Value {
    json!({
        "name": test.display_name,
        "detail": match test.origin {
            doriac::testing::TestOrigin::Attribute => "Low-Level Test",
            doriac::testing::TestOrigin::Behavioral => "Behavioral Test",
        },
        "kind": 12,
        "range": span_to_range(text, test.declaration_span),
        "selectionRange": span_to_range(text, test.call_name_span),
        "children": [],
    })
}

fn read_message<R: BufRead>(reader: &mut R) -> Result<Option<Vec<u8>>, String> {
    let mut content_length = None::<usize>;

    loop {
        let mut line = String::new();
        let bytes_read = reader
            .read_line(&mut line)
            .map_err(|error| format!("failed to read LSP header: {error}"))?;

        if bytes_read == 0 {
            return if content_length.is_some() {
                Err("unexpected EOF while reading LSP headers".to_string())
            } else {
                Ok(None)
            };
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }

        if trimmed.to_ascii_lowercase().starts_with("content-length:") {
            let (_, value) = trimmed
                .split_once(':')
                .ok_or_else(|| "malformed Content-Length header".to_string())?;
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|error| format!("invalid Content-Length header: {error}"))?,
            );
        }
    }

    let length = content_length.ok_or_else(|| "missing Content-Length header".to_string())?;
    let mut body = vec![0_u8; length];
    reader
        .read_exact(&mut body)
        .map_err(|error| format!("failed to read LSP body: {error}"))?;
    Ok(Some(body))
}

fn send_response<W: Write>(writer: &mut W, id: Value, result: Value) -> Result<(), String> {
    send_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    )
}

fn send_error<W: Write>(
    writer: &mut W,
    id: Value,
    code: i64,
    message: String,
) -> Result<(), String> {
    send_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            },
        }),
    )
}

fn send_notification<W: Write>(writer: &mut W, method: &str, params: Value) -> Result<(), String> {
    send_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }),
    )
}

fn register_project_watchers<W: Write>(writer: &mut W) -> Result<(), String> {
    send_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": "doria-project-watchers",
            "method": "client/registerCapability",
            "params": {
                "registrations": [{
                    "id": "doria-project-files",
                    "method": "workspace/didChangeWatchedFiles",
                    "registerOptions": {
                        "watchers": [
                            { "globPattern": "**/Baton.toml", "kind": 7 },
                            { "globPattern": "**/Baton.lock", "kind": 7 },
                            { "globPattern": "**/*.doria", "kind": 7 },
                            { "globPattern": "**/.doria/build/**", "kind": 7 },
                            { "globPattern": "**/build/.baton/**", "kind": 7 }
                        ]
                    }
                }]
            }
        }),
    )
}

fn project_file_change_requires_refresh(uri: &str) -> bool {
    uri.ends_with("/Baton.toml")
        || uri.ends_with("/Baton.lock")
        || uri.contains("/.doria/build/")
        || uri.contains("/build/.baton/")
        || uri.ends_with(".doria")
}

fn send_message<W: Write>(writer: &mut W, message: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(message)
        .map_err(|error| format!("failed to encode LSP message: {error}"))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())
        .map_err(|error| format!("failed to write LSP header: {error}"))?;
    writer
        .write_all(&body)
        .map_err(|error| format!("failed to write LSP body: {error}"))
}
#[cfg(test)]
mod tests {
    mod foreign_functions;
    mod hovers;
    mod parameters;
    mod property_hooks;

    use std::collections::HashSet;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use doriac::diagnostics::{FixEdit, LabelRole};

    #[test]
    fn initialize_reports_canonical_toolchain_calver() {
        assert_eq!(
            initialize_result()["serverInfo"]["version"],
            doriac::TOOLCHAIN_VERSION
        );
        assert_eq!(doriac::TOOLCHAIN_VERSION, "2026.03.1-canary");
        assert_eq!(
            initialize_result()["capabilities"]["documentOnTypeFormattingProvider"]
                ["firstTriggerCharacter"],
            "\n",
        );
    }

    #[test]
    fn documentation_comment_generation_uses_compiler_authored_signatures() {
        let source = "/**\nfunction transform<T>(take Payload $payload, writable List<int> $items): ?Result<T> throws FirstError, SecondError {}\n";
        let edits = documentation_comment_edits(source, 3);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].span, Span::new(0, 3));
        assert_eq!(
            edits[0].new_text,
            "/**\n * \n *\n * @template T\n * @param take Payload $payload\n * @param writable List<int> $items\n * @return ?Result<T>\n * @throws FirstError\n * @throws SecondError\n */",
        );
    }

    #[test]
    fn documentation_comment_generation_inserts_tags_after_the_summary_caret() {
        let source = "/**\n * \n */\nfunction greet(string $name): string {}\n";
        let offset = source.find(" * \n").expect("summary line") + 3;
        let edits = documentation_comment_edits(source, offset);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].span.start, source.find(" */").unwrap());
        assert_eq!(
            edits[0].new_text,
            " *\n * @param string $name\n * @return string\n",
        );
    }

    #[test]
    fn ordinary_block_comment_generation_never_invents_documentation_tags() {
        let source = "    /*\n    function greet(string $name): string {}\n";
        let edits = documentation_comment_edits(source, 6);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "/*\n     * \n     */");
    }

    #[test]
    fn on_type_formatting_serves_documentation_edits_for_open_documents() {
        let uri = "file:///documentation.doria";
        let source = "/**\n * \n */\nfunction greet(string $name): string {}\n";
        let offset = source.find(" * \n").expect("summary line") + 3;
        let position = byte_offset_to_position(source, offset);
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );

        let response = server.on_type_formatting(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
            "ch": "\n",
            "options": { "tabSize": 4, "insertSpaces": true },
        })));

        assert_eq!(response.as_array().map(Vec::len), Some(1));
        assert_eq!(
            response[0]["newText"],
            " *\n * @param string $name\n * @return string\n",
        );
    }

    fn completion_item(label: &str) -> Value {
        completion_items()["items"]
            .as_array()
            .expect("completion items should be an array")
            .iter()
            .find(|item| item["label"] == label)
            .unwrap_or_else(|| panic!("completion item `{label}` should exist"))
            .clone()
    }
    /// Completion items at the end of `marker` in `source`, which is opened
    /// as typed: the statement around the cursor is unfinished.
    fn completions_while_typing(source: &str, marker: &str) -> Vec<Value> {
        let uri = "file:///typing.doria";
        // The typed text is the last occurrence: the line being edited.
        let offset = source.rfind(marker).expect("completion marker") + marker.len();
        let position = byte_offset_to_position(source, offset);
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
        })))["items"]
            .as_array()
            .expect("completion items")
            .clone()
    }

    fn completion_labels() -> Vec<String> {
        completion_items()["items"]
            .as_array()
            .expect("completion items should be an array")
            .iter()
            .map(|item| {
                item["label"]
                    .as_str()
                    .expect("completion item labels should be strings")
                    .to_string()
            })
            .collect()
    }

    fn completion_detail(label: &str) -> Option<String> {
        completion_items()["items"]
            .as_array()
            .expect("completion items should be an array")
            .iter()
            .find(|item| item["label"].as_str() == Some(label))
            .and_then(|item| item["detail"].as_str())
            .map(ToOwned::to_owned)
    }

    #[test]
    fn completion_keywords_are_the_compiler_keyword_table() {
        let labels = completion_labels();
        for keyword in doriac::lexer::KEYWORDS {
            assert!(labels.iter().any(|label| label == keyword), "{keyword}");
        }
        // Reserved words lex as `Reserved`, and the rest are not Doria
        // words at all, so none of them can be written.
        for word in doriac::lexer::RESERVED_WORDS
            .iter()
            .chain(&["get", "set", "struct", "union"])
        {
            assert!(!labels.iter().any(|label| label == word), "{word}");
        }
        for keyword in ["open", "override", "insteadof"] {
            let item = completion_item(keyword);
            assert_eq!(item["detail"], "Doria keyword");
        }
    }

    #[test]
    fn completion_and_hover_describe_current_closure_behavior_and_target_capabilities() {
        let arrow = completion_item("fn");
        assert_eq!(arrow["detail"], "Doria arrow-closure keyword");
        assert!(arrow["documentation"]
            .as_str()
            .is_some_and(|text| text.contains("The compiler checks closure signatures")));
        assert!(arrow["documentation"]
            .as_str()
            .is_some_and(|text| !text.contains("target")));

        let capture = completion_item("with");
        assert_eq!(capture["detail"], "Doria closure-capture keyword");
        assert!(capture["documentation"]
            .as_str()
            .is_some_and(|text| text.contains("`take` transfers ownership")));

        let once = completion_item("once");
        assert_eq!(once["detail"], "Doria function-type invocation modifier");
        assert!(once["documentation"]
            .as_str()
            .is_some_and(|text| text.contains("consuming and one-shot")));

        assert!(hover_description(&TokenKind::Fn)
            .is_some_and(|text| text.contains("The compiler checks closure signatures")));
        assert!(hover_description(&TokenKind::Fn).is_some_and(|text| !text.contains("target")));
        assert!(hover_description(&TokenKind::With).is_some_and(|text| {
            text.contains("validates capture names, modes, ownership, lifetimes, and escape")
        }));

        let source = "let $minimum = 70; let $f = fn(int $value) with ($minimum) => $value; function accept(take function once(): int $callback): void { $callback(); }";
        let closure = hover_at_offset(source, source.find("fn(").unwrap()).expect("closure hover");
        let closure_text = closure["contents"]["value"].as_str().unwrap();
        assert!(closure_text.contains("function(int): int"));
        assert!(closure_text.contains("Inferred invocation mode"));
        assert!(closure_text.contains("Readonly capture of `$minimum`"));
        assert!(closure_text
            .contains("**Execution capability:** Debug And Native Targets And PHP Output"));
        assert!(!closure_text.contains("BindingId"));
        assert!(!closure_text.contains("ClosureId"));

        let capture_offset = source.find("($minimum)").unwrap() + 1;
        let capture = hover_at_offset(source, capture_offset).expect("capture occurrence hover");
        assert!(capture["contents"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("Readonly capture of `$minimum`")));

        let function_type =
            hover_at_offset(source, source.find("function once").expect("function type"))
                .expect("semantic function-type hover");
        assert!(function_type["contents"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("function once(): int")));

        let callback_binding = source.find("$callback").expect("function parameter");
        let binding = hover_at_offset(source, callback_binding).expect("function binding hover");
        assert!(binding["contents"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("function once(): int $callback")));

        let callback_use = source.rfind("$callback").expect("callable use") + "$callback".len() + 1;
        let call = hover_at_offset(source, callback_use).expect("callable-value hover");
        assert!(call["contents"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("Semantically checked callable-value invocation")));
    }

    #[test]
    fn mixed_function_narrowing_hover_preserves_exact_compiler_identity() {
        let source = r#"function main(): void
{
    mixed $value = fn(int $number) => $number + 1;
    if ($value is function(int): int) {
        int $result = $value(41);
    }
}"#;

        let declaration = hover_at_offset(source, source.find("$value").unwrap())
            .expect("mixed declaration hover");
        let declaration_text = declaration["contents"]["value"].as_str().unwrap();
        assert!(declaration_text.contains("mixed $value"));
        assert!(!declaration_text.contains("Execution capability"));

        let narrowed_offset = source.rfind("$value").unwrap();
        let narrowed = hover_at_offset(source, narrowed_offset).expect("narrowed function hover");
        let narrowed_text = narrowed["contents"]["value"].as_str().unwrap();
        assert!(narrowed_text.contains("function(int): int"));
        assert!(narrowed_text.contains("Compiler-resolved function value after flow narrowing"));
        assert!(narrowed_text.contains("Debug And Native Targets And PHP Output"));
        assert!(!narrowed_text.contains("mixed $value"));

        let call = hover_at_offset(source, source.rfind("41").unwrap())
            .expect("narrowed callable invocation hover");
        assert!(call["contents"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("function(int): int")
                && text.contains("Semantically checked callable-value invocation")));
    }

    #[test]
    fn captured_mixed_function_hover_preserves_narrowing_and_capture_facts() {
        let source = r#"function main(): void
{
    mixed $value = fn() => 42;
    let $wrapper = function (): int with ($value) {
        if ($value is function(): int) {
            return $value();
        }
        return 0;
    };
    echo "{$wrapper()}";
}
"#;

        let capture =
            hover_at_offset(source, source.find("($value").unwrap() + 1).expect("capture hover");
        let capture_text = capture["contents"]["value"].as_str().unwrap();
        assert!(capture_text.contains("mixed $value"));
        assert!(capture_text.contains("Readonly capture of `$value`"));

        let use_offset = source.find("$value();").unwrap();
        let narrowed = hover_at_offset(source, use_offset).expect("narrowed capture hover");
        let narrowed_text = narrowed["contents"]["value"].as_str().unwrap();
        assert!(narrowed_text.contains("function(): int $value"));
        assert!(narrowed_text.contains("Readonly capture of `$value`"));
        assert!(narrowed_text.contains("Compiler-resolved function value after flow narrowing"));
        assert!(narrowed_text.contains("Execution capability"));
        assert!(!narrowed_text.contains("mixed $value"));
    }

    #[test]
    fn invalid_closure_hover_does_not_claim_target_execution() {
        let source = "let $outside = 1; let $invalid = fn() => $outside;";
        let diagnostics = diagnostics_for_document("file:///invalid-hover.doria", source);
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "E0642"));
        let hover = hover_at_offset(source, source.find("fn()").expect("invalid closure"))
            .expect("lexical closure hover remains available");
        let text = hover["contents"]["value"].as_str().unwrap();

        assert!(!text.contains("**Execution capability:**"));
    }

    #[test]
    fn unrelated_closure_errors_do_not_hide_valid_target_capabilities() {
        let source =
            "let $outside = 1; let $valid = fn() => 42; let $invalid = fn() => $outside; $valid();";
        let diagnostics = diagnostics_for_document("file:///mixed-hover.doria", source);
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "E0642"));

        let valid = hover_at_offset(source, source.find("fn() => 42").expect("valid closure"))
            .expect("valid closure hover");
        let valid_text = valid["contents"]["value"].as_str().unwrap();
        assert!(valid_text
            .contains("**Execution capability:** Debug And Native Targets And PHP Output"));

        let call_offset = source.find("$valid()").expect("valid call") + "$valid".len() + 1;
        let call = hover_at_offset(source, call_offset).expect("valid callable-value hover");
        let call_text = call["contents"]["value"].as_str().unwrap();
        assert!(
            call_text.contains("**Execution capability:** Debug And Native Targets And PHP Output"),
            "{diagnostics:#?}\n{call_text}"
        );

        let invalid = hover_at_offset(
            source,
            source.find("fn() => $outside").expect("invalid closure"),
        )
        .expect("invalid closure hover");
        let invalid_text = invalid["contents"]["value"].as_str().unwrap();
        assert!(!invalid_text.contains("**Execution capability:**"));
    }

    #[test]
    fn completions_and_hover_expose_active_control_flow_foundations() {
        for (keyword, kind) in [
            ("when", TokenKind::When),
            ("given", TokenKind::Given),
            ("finally", TokenKind::Finally),
            ("do", TokenKind::Do),
        ] {
            assert_eq!(completion_item(keyword)["detail"], "Doria keyword");
            assert!(hover_description(&kind).is_some());
        }
    }

    #[test]
    fn completions_and_hover_expose_checked_error_foundations() {
        for (keyword, kind) in [
            ("try", TokenKind::Try),
            ("catch", TokenKind::Catch),
            ("throw", TokenKind::Throw),
            ("throws", TokenKind::Throws),
            ("finally", TokenKind::Finally),
        ] {
            assert_eq!(completion_item(keyword)["detail"], "Doria keyword");
            assert!(hover_description(&kind).is_some());
        }
        assert_eq!(
            completion_item("Error")["detail"],
            "compiler-known Doria interface"
        );
        assert!(hover_description(&TokenKind::Identifier("Error".to_string())).is_some());
    }

    #[test]
    fn take_completion_describes_active_ownership_syntax() {
        assert_eq!(completion_item("take")["detail"], "Doria keyword");
        assert!(hover_description(&TokenKind::Take).is_some());
    }

    #[test]
    fn borrow_keyword_completion_and_hover_describe_retained_iterator_sources() {
        let item = completion_item("borrow");
        assert_eq!(item["detail"], "Doria keyword");
        assert_eq!(
            item["documentation"],
            hover_description(&TokenKind::Borrow).unwrap()
        );

        let source = "class Cursor implements Iterator<int> { function __construct(borrow List<int> $source) {} function hasCurrent(): bool { return true; } function getCurrent(): int { return $this->source[0]; } writable function advance(): void {} }";
        assert!(diagnostics_for_document("cursor.doria", source).is_empty());
        let hover = hover_at_offset(source, source.find("borrow").unwrap()).unwrap();
        let text = hover["contents"]["value"].as_str().unwrap();
        assert!(text.contains("readonly source loan"), "{text}");
        assert!(text.contains("exclusive writable access"), "{text}");
        assert!(text.contains("without taking ownership"), "{text}");
        assert!(text.contains("cannot outlive"), "{text}");
    }

    #[test]
    fn enum_and_match_keywords_are_active_compiler_syntax() {
        for (keyword, kind) in [
            ("enum", TokenKind::Enum),
            ("case", TokenKind::Case),
            ("match", TokenKind::Match),
            ("default", TokenKind::Default),
        ] {
            assert_eq!(completion_item(keyword)["detail"], "Doria keyword");
            assert!(hover_description(&kind).is_some());
        }
    }

    #[test]
    fn completions_and_hover_expose_stage20_declarations() {
        for (keyword, kind, hover) in [
            (
                "static",
                TokenKind::Static,
                "Declares a static method or property.",
            ),
            (
                "const",
                TokenKind::Const,
                "Declares a compile-time-evaluated constant.",
            ),
        ] {
            assert_eq!(completion_item(keyword)["detail"], "Doria keyword");
            assert_eq!(hover_description(&kind), Some(hover));
        }
    }

    #[test]
    fn completions_keep_rejected_syntax_out() {
        let labels = completion_labels();
        let rejected = [
            ["pub", "lic"].concat(),
            ["pri", "vate"].concat(),
            ["pro", "tected"].concat(),
            ["requ", "ire"].concat(),
            ["requ", "ire_once"].concat(),
            ["include", "_once"].concat(),
            ["=", "=="].concat(),
            ["!", "=="].concat(),
            ["#de", "fine"].concat(),
            ["#inc", "lude"].concat(),
            ["ar", "ray"].concat(),
            ["instance", "of"].concat(),
        ];
        for rejected in rejected {
            assert!(
                !labels.iter().any(|label| label == &rejected),
                "rejected syntax `{rejected}` must not be an active LSP completion"
            );
        }
    }

    #[test]
    fn invalid_empty_enum_reports_the_specific_compiler_diagnostic() {
        let diagnostics = diagnostics_for_document(
            "test.doria",
            r#"enum Option
{
}
"#,
        );

        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(diagnostics[0]["code"], "E0562");
    }

    #[test]
    fn named_arguments_are_not_reported_as_editor_errors() {
        // Stage 23a (decision 0098) makes `name: value` a real call form for
        // free functions, instance methods, static methods, and constructors.
        // The editor must not mark any of them as invalid code.
        let diagnostics = diagnostics_for_document(
            "test.doria",
            r#"class Message
{
    function __construct(string $recipient, int $attempts = 1)
    {
    }

    function deliver(string $recipient, int $attempts = 1): void
    {
    }

    static function create(string $recipient, int $attempts = 1): void
    {
    }
}

function scheduleDelivery(string $recipient, int $attempts = 1): void
{
}

function main(): void
{
    let $name = "inbox";
    scheduleDelivery(recipient: $name, attempts: 3);
    scheduleDelivery($name, attempts: 3);
    scheduleDelivery(attempts: 3, recipient: $name);
    let $message = new Message(attempts: 5, recipient: $name);
    $message->deliver(attempts: 2, recipient: $name);
    Message::create(recipient: $name);
}
"#,
        );

        assert!(
            diagnostics.is_empty(),
            "named arguments must not surface as editor errors: {diagnostics:?}"
        );
    }

    #[test]
    fn a_positional_argument_after_a_named_argument_is_reported() {
        // The ordering rule is a real compile error, so the editor should show it.
        let diagnostics = diagnostics_for_document(
            "test.doria",
            r#"function scheduleDelivery(string $recipient, int $attempts = 1): void
{
}

function main(): void
{
    scheduleDelivery(recipient: "inbox", 3);
}
"#,
        );

        assert!(
            !diagnostics.is_empty(),
            "a positional argument after a named argument must be reported"
        );
    }

    #[test]
    fn the_entry_argument_list_is_not_reported_as_an_editor_error() {
        // Stage 23b (decision 0099) adds `main(List<string> $args)` alongside
        // the parameterless forms. None of them may be marked as invalid code.
        for source in [
            r#"function main(List<string> $args): int
{
    printf("count=%d\n", $args->count);
    return 0;
}
"#,
            r#"function main(List<string> $args): void
{
    foreach ($args as string $argument) {
        echo $argument;
    }
}
"#,
            r#"function main(): int
{
    return 0;
}
"#,
            r#"function main(): void
{
}
"#,
        ] {
            let diagnostics = diagnostics_for_document("test.doria", source);
            assert!(
                diagnostics.is_empty(),
                "accepted entry form must not surface as an editor error: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn sequence_fill_literals_are_not_reported_as_editor_errors() {
        let diagnostics = diagnostics_for_document(
            "test.doria",
            r#"function main(List<string> $args): void
{
    bool[] $flags = [true; $args->count];
    let $counts = [0; $args->count];
    echo "{$flags->length}:{$counts->count}";
}
"#,
        );

        assert!(
            diagnostics.is_empty(),
            "Stage 23c sequence fills must not surface as editor errors: {diagnostics:?}"
        );
    }

    #[test]
    fn a_separate_argument_count_parameter_is_reported() {
        // Decision 0099 rejects `argc`; the editor should show that.
        let diagnostics = diagnostics_for_document(
            "test.doria",
            r#"function main(string[] $argv, int $argc): int
{
    return 0;
}
"#,
        );

        assert!(
            !diagnostics.is_empty(),
            "a separate argument count must be reported"
        );
    }

    #[test]
    fn writable_and_consuming_entry_argument_lists_are_reported() {
        // The entry glue owns the list and lends a readonly view to `main`.
        for source in [
            "function main(writable List<string> $args): void {}",
            "function main(take List<string> $args): void {}",
        ] {
            let diagnostics = diagnostics_for_document("test.doria", source);
            assert!(
                !diagnostics.is_empty(),
                "an owning or writable entry parameter must be reported"
            );
        }
    }

    #[test]
    fn completion_and_hover_document_the_current_and_accepted_interface_boundary() {
        let completion = completion_item("Displayable");
        let documentation = completion["documentation"]
            .as_str()
            .expect("Displayable completion should have documentation");
        assert!(documentation.contains("interface Displayable"));
        assert!(documentation.contains("function toString(): string"));
        assert!(
            documentation.contains("interpolation, echo, string-anchored concatenation, and `%s`")
        );
        assert!(documentation.contains("erased"));
        assert!(documentation.contains("no implicit string"));
        assert!(!documentation.contains("pending Slice 2"));

        let source = "class Label implements Displayable {}";
        let hover = hover_at_offset(
            source,
            source.find("Displayable").expect("Displayable token"),
        )
        .expect("Displayable should provide hover information");
        let text = hover["contents"]["value"]
            .as_str()
            .expect("hover contents should be markdown");
        assert!(text.contains("interface Displayable"));
        assert!(text.contains("function toString(): string"));
        assert!(text.contains("erased"));
        assert!(text.contains("no implicit string"));
        assert!(!text.contains("pending Slice 2"));

        let interface_source = "interface Label {}";
        let interface_hover = hover_at_offset(interface_source, 0)
            .expect("interface keyword should provide hover information");
        let interface_text = interface_hover["contents"]["value"]
            .as_str()
            .expect("interface hover contents should be markdown");
        assert!(interface_text.contains("Owned and borrowed interface values"));
        assert!(interface_text.contains("Core-contract operations and public iteration execute"));
        assert!(!interface_text.contains("require Stage 35 Slice 3"));

        let foreach_text = hover_description(&TokenKind::Foreach).unwrap();
        assert!(foreach_text.contains("Iterable/Iterator"));
        assert!(foreach_text.contains("Every binding requires an explicit type"));
        let dictionary_text =
            hover_description(&TokenKind::Identifier("Dictionary".into())).unwrap();
        assert!(dictionary_text.contains("`containsKey`"));
        assert!(!dictionary_text.contains("`has`"));

        let trait_source = "trait Formats {}";
        let trait_hover = hover_at_offset(trait_source, 0)
            .expect("trait keyword should provide hover information");
        let trait_text = trait_hover["contents"]["value"]
            .as_str()
            .expect("trait hover contents should be markdown");
        assert!(trait_text.contains("Declares a trait."));
        assert!(trait_text.contains("preserving authored origins, alias identities"));
    }

    #[test]
    fn completions_and_hover_expose_the_executable_string_surface() {
        for method in string_surface::members(StringMemberKind::Companion) {
            if method.is_executable() {
                let item = completion_item(&method.spelling());
                assert_eq!(item["detail"], method.signature());
                assert_eq!(item["documentation"], method.documentation);
            } else {
                assert!(!completion_labels().contains(&method.spelling()));
            }
        }
        // String properties belong to a string receiver: they are offered after
        // `->` while the statement is still being typed, never as bare names.
        let members = completions_while_typing(
            "function main(): void\n{\n    let $text = \"Doria\";\n    echo $text->\n}\n",
            "$text->",
        );
        let member = |label: &str| {
            members
                .iter()
                .find(|item| item["label"] == label)
                .unwrap_or_else(|| panic!("string member `{label}` should be offered after `->`"))
                .clone()
        };
        let bare = completion_labels();
        for property in string_surface::members(StringMemberKind::Property) {
            assert!(!bare.contains(&property.name.to_string()));
            if !property.is_executable() {
                // A pending member such as `codePoints` raises E0304.
                assert!(members.iter().all(|item| item["label"] != property.name));
                continue;
            }
            let item = member(property.name);
            assert_eq!(item["detail"], property.signature());
            assert_eq!(item["documentation"], property.documentation);
        }
        assert_eq!(
            members
                .iter()
                .filter(|item| item["label"] == "byteRegion")
                .count(),
            1
        );
        let view = member("byteRegion");
        let intrinsic =
            doriac::byte_intrinsics::member(&doriac::types::ResolvedType::String, "byteRegion")
                .unwrap();
        assert_eq!(view["kind"], 10);
        assert_eq!(view["documentation"], intrinsic.documentation);

        let labels = completion_labels();
        assert!(labels.contains(&"String::containsIgnoreCase".to_string()));
        assert!(labels.contains(&"String::countOccurrences".to_string()));
        assert!(!labels.contains(&"trim".to_string()));

        let source = r#"function main(): void
{
    echo String::indexOfIgnoreCase("Straße", "STRASSE") ?? -1;
}
"#;
        let hover = hover_at_offset(
            source,
            source
                .find("indexOfIgnoreCase")
                .expect("String companion call"),
        )
        .expect("String companion should provide hover information");
        let markdown = hover["contents"]["value"]
            .as_str()
            .expect("hover should be Markdown");
        assert!(markdown.contains("String::indexOfIgnoreCase(string $text, string $needle): ?int"));
        assert!(markdown.contains("original grapheme sequence"));
    }

    #[test]
    fn hover_help_tracks_stage22_narrowing() {
        let null_hover = hover_description(&TokenKind::Null).expect("null should have hover text");
        // The hover documents the general `?T` model rather than singling out
        // `read_line`, which is only one producer of a `?string`.
        assert!(null_hover.contains("`?T`"));
        assert!(null_hover.contains("!= null"));
        assert!(null_hover.contains("narrows"));
        assert!(!null_hover.contains("Stage "));

        let mixed_hover = hover_description(&TokenKind::Identifier("mixed".to_string()))
            .expect("mixed should have hover text");
        assert!(mixed_hover.contains("exact `is` type-test operator"));
        assert!(mixed_hover.contains("exact `match` type-binding pattern"));

        let is_hover = hover_description(&TokenKind::Is).expect("is should have hover text");
        assert!(is_hover.contains("Exact type-test operator"));
        assert!(is_hover.contains("narrows `mixed` and nullable values"));
    }

    #[test]
    fn completions_and_hovers_track_stage25a_shared_ownership() {
        for name in [
            "SharedReference",
            "WeakReference",
            "WritableSharedReference",
            "WritableWeakReference",
            "ReadonlySharedReferenceAccess",
            "WritableSharedReferenceAccess",
        ] {
            assert_eq!(
                completion_item(name)["detail"],
                "compiler-known Doria shared-ownership type"
            );
            assert!(
                hover_description(&TokenKind::Identifier(name.to_string())).is_some(),
                "{name} should provide hover information"
            );
        }
        let shared = hover_description(&TokenKind::Identifier("SharedReference".to_string()))
            .expect("SharedReference hover");
        assert!(shared.contains("`SharedReference<I> $owner = shared new Concrete()`"));
        assert!(shared.contains("without wrapper covariance"));
        assert!(shared.contains("readonly"));

        let weak = hover_description(&TokenKind::Identifier("WeakReference".to_string()))
            .expect("WeakReference hover");
        assert!(weak.contains("`acquire()`"));
        assert!(weak.contains("`?SharedReference<T>`"));

        let writable = hover_description(&TokenKind::Identifier(
            "WritableSharedReference".to_string(),
        ))
        .expect("WritableSharedReference hover");
        assert!(writable.contains("`acquireReadonlyAccess()`"));
        assert!(writable.contains("`acquireWritableAccess()`"));
        assert!(!writable.contains("next Stage 25a"));

        for member in [
            "share",
            "createWeakReference",
            "acquire",
            "acquireReadonlyAccess",
            "acquireWritableAccess",
        ] {
            assert!(
                !completion_labels().contains(&member.to_string()),
                "`{member}` needs a shared receiver, so it is not a bare name"
            );
            let source = format!("$value->{member}();");
            let hover = hover_at_offset(&source, source.find(member).unwrap())
                .unwrap_or_else(|| panic!("{member} should provide member-call hover information"));
            assert!(hover["contents"]["value"]
                .as_str()
                .is_some_and(|contents| contents.contains("function")));
        }

        let source = "$value?->acquire();";
        let acquire = hover_at_offset(source, source.find("acquire").unwrap())
            .expect("acquire should provide fallback hover");
        let acquire = acquire["contents"]["value"]
            .as_str()
            .expect("hover contents should be markdown");
        assert!(acquire
            .contains("function acquire(): ?SharedReference<T> | ?WritableSharedReference<T>"));
        assert!(acquire.contains("Returns `null`"));
        assert!(
            hover_at_offset("share;", 1).is_none(),
            "an unrelated identifier must not receive ownership-method hover"
        );
    }

    const TYPING_WINDOW: &str = r#"class Window
{
    internal writable int $left = 0;
    internal writable int $top = 0;

    function describe(): string
    {
        return "window";
    }

    writable function moveBy(int $columns, int $rows): void
    {
        $this->left += $columns;
        TYPED
    }
}
"#;

    fn typed_in_window(typed: &str) -> (String, String) {
        let marker = typed.to_string();
        (TYPING_WINDOW.replace("TYPED", typed), marker)
    }

    fn labels_of(items: &[Value]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect()
    }

    #[test]
    fn typing_a_member_offers_only_that_receivers_members() {
        // Each form is how the line looks mid-keystroke: no closing `;`, a
        // partial name, or an open call. None of them parses as written.
        for typed in [
            "let writable $x = $this->",
            "let writable $x = $this->x",
            "$this->t",
            "$this->moveBy(1, $this->",
            "echo $this?->",
        ] {
            let (source, marker) = typed_in_window(typed);
            assert!(doriac::parse_source("typing.doria", source.as_str()).is_err());
            let items = completions_while_typing(&source, &marker);
            let mut labels = labels_of(&items);
            labels.sort_unstable();
            assert_eq!(
                labels,
                ["describe", "left", "moveBy", "top"],
                "after `{typed}`, keywords, globals, and `__construct` (E0414) are not members"
            );
        }

        // The partial name is what the item replaces, so `x` never becomes
        // the keyword `xor`.
        let (source, marker) = typed_in_window("let writable $x = $this->x");
        let items = completions_while_typing(&source, &marker);
        let end = source.find(&marker).unwrap() + marker.len();
        assert_eq!(
            items[0]["textEdit"]["range"],
            span_to_range(&source, Span::new(end - 1, end))
        );
    }

    #[test]
    fn completing_inside_a_name_replaces_the_whole_name() {
        // `|` marks the cursor; the name continues after it.
        let cases = [
            (TYPING_WINDOW.replace("TYPED", "$this->des|cribe();"), "des", "describe"),
            (
                "enum Suit\n{\n    case Hearts;\n    case Spades;\n}\n\nfunction main(): void\n{\n    let $suit = Suit::He|arts;\n}\n"
                    .to_string(),
                "He",
                "Hearts",
            ),
            (TYPING_WINDOW.replace("TYPED", "let $n = $col|umns;"), "$col", "$columns"),
        ];
        for (marked, typed, label) in cases {
            let cursor = marked.find('|').unwrap();
            let source = marked.replacen('|', "", 1);
            let name_start = cursor - typed.len();
            let name_end = name_start
                + source[name_start..]
                    .chars()
                    .take_while(|character| {
                        *character == '$' || is_identifier_character(*character)
                    })
                    .count();
            let whole = span_to_range(&source, Span::new(name_start, name_end));
            let prefix = span_to_range(&source, Span::new(name_start, cursor));

            for insert_replace in [false, true] {
                let uri = "file:///inside.doria";
                let mut server = Server {
                    supports_insert_replace: insert_replace,
                    ..Server::default()
                };
                open_stage31_document(&mut server, uri, &source);
                let position = byte_offset_to_position(&source, cursor);
                let response = server.completion(Some(&json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": position.line, "character": position.character },
                })));
                let item = response["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["label"] == label)
                    .unwrap_or_else(|| panic!("`{label}` at {marked}: {response}"))
                    .clone();
                let edit = &item["textEdit"];
                assert_eq!(edit["newText"], label);
                if insert_replace {
                    // The client chooses: insert before the rest, or replace it.
                    assert_eq!(edit["insert"], prefix, "{marked}");
                    assert_eq!(edit["replace"], whole, "{marked}");
                } else {
                    // Without that choice the whole name is replaced, so no
                    // suffix such as `ribe` is left behind.
                    assert_eq!(edit["range"], whole, "{marked}");
                }
            }
        }
    }

    #[test]
    fn a_member_of_an_unresolvable_receiver_is_an_empty_list_asked_again() {
        let source = "function main(): void\n{\n    $missing->\n}\n";
        let uri = "file:///typing.doria";
        let offset = source.find("->").unwrap() + 2;
        let position = byte_offset_to_position(source, offset);
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        let response = server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
        })));
        assert_eq!(response["items"], json!([]));
        assert_eq!(response["isIncomplete"], true);
    }

    #[test]
    fn typing_a_variable_offers_only_the_variables_in_scope() {
        for typed in ["let $n = $col", "let $n = $this->left + $"] {
            let (source, marker) = typed_in_window(typed);
            let items = completions_while_typing(&source, &marker);
            assert_eq!(
                labels_of(&items),
                ["$this", "$columns", "$rows"],
                "after `{typed}`"
            );
            assert!(items.iter().all(|item| item["kind"] == 6));
        }
    }

    #[test]
    fn typing_a_static_member_offers_only_static_names() {
        let source = "enum Suit\n{\n    case Hearts;\n    case Spades;\n}\n\nfunction main(): void\n{\n    let $suit = Suit::\n}\n";
        let items = completions_while_typing(source, "Suit::");
        let mut labels = labels_of(&items);
        labels.sort_unstable();
        assert_eq!(labels, ["Hearts", "Spades"]);
    }

    #[test]
    fn completion_offers_what_the_compiler_accepts_at_the_cursor() {
        let body = |statement: &str| format!("function main(): void\n{{\n    {statement}\n}}\n");
        let labels = |source: &str, marker: &str| {
            let mut labels = labels_of(&completions_while_typing(source, marker))
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>();
            labels.sort_unstable();
            labels
        };

        // After a complete operand only an operator may follow.
        assert_eq!(
            labels(&body("let $done = true x"), "true x"),
            ["and", "is", "or", "xor"]
        );
        // After a class name only its clauses may follow.
        assert_eq!(
            labels("class Window e", "Window e"),
            ["extends", "implements"]
        );
        assert_eq!(labels("function main(): void ", "void "), ["throws"]);
        // A name being declared takes no existing name.
        let declared = labels(&body("let $w"), "$w");
        assert!(declared.is_empty(), "{declared:?}");

        // A type position offers types and the keywords the parser accepts
        // there, but no function or operator.
        let types = labels("function find(): ?Win", "?Win");
        assert!(types.contains(&"int".to_string()), "{types:?}");
        assert!(types.contains(&"List".to_string()), "{types:?}");
        assert!(!types.contains(&"printf".to_string()), "{types:?}");
        assert!(!types.contains(&"return".to_string()), "{types:?}");
        // `new` constructs a class.
        let constructed = labels(&body("let $w = new "), "new ");
        assert!(
            !constructed.contains(&"List".to_string()),
            "{constructed:?}"
        );
        assert!(
            !constructed.contains(&"printf".to_string()),
            "{constructed:?}"
        );

        // An operand position offers names and expression keywords.
        let operand = labels(&body("let $x = "), "= ");
        assert!(operand.contains(&"printf".to_string()), "{operand:?}");
        assert!(operand.contains(&"new".to_string()), "{operand:?}");
        assert!(!operand.contains(&"xor".to_string()), "{operand:?}");
        assert!(!operand.contains(&"return".to_string()), "{operand:?}");
    }

    #[test]
    fn a_namespace_path_offers_the_next_segment_of_reachable_names() {
        let uri = "file:///workspace/main.doria";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(
            &mut server,
            "file:///workspace/window.doria",
            "namespace App\\Ui;\n\nclass Window {}\n",
        );
        let mut at = |source: &str| {
            // The document being typed does not parse.
            open_stage31_document(&mut server, uri, source);
            let mut labels = request_completion_labels(&server, uri, source, source.len())
                .into_iter()
                .collect::<Vec<_>>();
            labels.sort_unstable();
            labels
        };

        let std = at("use Doria\\Std\\");
        assert!(std.contains(&"Term".to_string()), "{std:?}");
        assert!(std.contains(&"Io".to_string()), "{std:?}");
        assert!(!std.contains(&"printf".to_string()), "{std:?}");
        let term = at("use Doria\\Std\\Term\\");
        assert!(term.contains(&"Size".to_string()), "{term:?}");
        assert!(term.contains(&"Console".to_string()), "{term:?}");
        assert!(!term.contains(&"Term".to_string()), "{term:?}");
        // The package's own namespaces are reachable too.
        let root = at("use ");
        assert!(root.contains(&"App".to_string()), "{root:?}");
        assert!(root.contains(&"Doria".to_string()), "{root:?}");
        assert_eq!(at("use App\\Ui\\"), ["Window"]);
        // A namespace declaration names a namespace, so no declaration ends it.
        assert_eq!(at("namespace App\\"), ["Ui"]);
        assert!(at("namespace App\\Ui\\").is_empty());
    }

    #[test]
    fn the_repair_is_the_smallest_one_the_parser_accepts() {
        let repair = |source: &str, marker: &str| {
            let start = source.find(marker).unwrap() + marker.len();
            repaired_completion_source("repair.doria", source, start, start, "__p")
        };
        let body = |statement: &str| format!("function main(): void\n{{\n    {statement}\n}}\n");

        // Already complete: unchanged apart from the placeholder.
        assert_eq!(
            repair(&body("echo $a->;"), "->").as_deref(),
            Some(body("echo $a->__p;").as_str())
        );
        // A missing terminator.
        assert_eq!(
            repair(&body("echo $a->"), "->").as_deref(),
            Some(body("echo $a->__p;").as_str())
        );
        // Open brackets close in order before the terminator.
        assert_eq!(
            repair(&body("echo f([$a->"), "->").as_deref(),
            Some(body("echo f([$a->__p]);").as_str())
        );
        // An unrelated parse error elsewhere leaves nothing to analyze.
        assert_eq!(
            repair("function main(): void\n{\n    echo $a->\n", "->"),
            None
        );
    }

    fn completion_at(source: &str, marker: &str, context: Value) -> Value {
        let uri = "file:///typing.doria";
        // The typed text is the last occurrence: the line being edited.
        let offset = source.rfind(marker).expect("completion marker") + marker.len();
        let position = byte_offset_to_position(source, offset);
        let mut server = Server::default();
        open_stage31_document(&mut server, uri, source);
        server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
            "context": context,
        })))
    }

    #[test]
    fn a_wsl_share_is_recognized_in_every_spelling_windows_gives_it() {
        use std::path::Path;
        for path in [
            r"\\wsl.localhost\Ubuntu-24.04\home\amasiye\tui",
            r"\\WSL.LOCALHOST\Ubuntu-24.04\home",
            r"\\wsl$\Ubuntu\home",
            r"\\?\UNC\wsl.localhost\Ubuntu-24.04\home",
            "//wsl.localhost/Ubuntu-24.04/home",
        ] {
            assert!(is_wsl_share_path(Path::new(path)), "{path}");
        }
        for path in [
            r"C:\Users\Andrew Masiye\tui-win",
            r"\\server\share\tui",
            "/home/amasiye/tui",
        ] {
            assert!(!is_wsl_share_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn nothing_completes_inside_comments_or_strings() {
        // Typing prose must not open a keyword list: Enter at the end of the
        // word would insert `writable` or `interface` the user never typed.
        let source = "/**\n * Represents a window in the terminal user interface.\n */\nclass Window\n{\n    function run(): void\n    {\n        echo \"Terminating application: wi\";\n        $this->open(); // For demonstration, wi\n        ret\n    }\n}\n";
        for marker in [
            " * Represents a wi",
            "Terminating application: wi",
            "// For demonstration, wi",
        ] {
            assert!(
                completions_while_typing(source, marker).is_empty(),
                "`{marker}` should offer nothing"
            );
        }
        // Code still completes: the statement being typed offers `return`.
        let items = completions_while_typing(source, "        ret");
        assert!(labels_of(&items).contains(&"return"));
    }

    #[test]
    fn a_lone_colon_or_angle_bracket_opens_no_completion() {
        let (source, marker) =
            typed_in_window("$this->left += 1; }\n    writable function render():");
        let response = completion_at(
            &source,
            &marker,
            json!({ "triggerKind": 2, "triggerCharacter": ":" }),
        );
        assert_eq!(response["items"], json!([]));

        let (source, marker) = typed_in_window("if ($columns >");
        let response = completion_at(
            &source,
            &marker,
            json!({ "triggerKind": 2, "triggerCharacter": ">" }),
        );
        assert_eq!(response["items"], json!([]));

        // `->` still opens the receiver's members.
        let (source, marker) = typed_in_window("$this->");
        let response = completion_at(
            &source,
            &marker,
            json!({ "triggerKind": 2, "triggerCharacter": ">" }),
        );
        assert!(!response["items"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_type_position_offers_only_types() {
        // The file parsed before the edit, as it does in an editor; the edit
        // being typed leaves it unparsable.
        let uri = "file:///typing.doria";
        let parsed = "use Doria\\Std\\Time\\Deadline;\n\nclass Window {}\ninterface Drawable {}\n\nclass Screen\n{\n    writable function render(): void {}\n}\n";
        let source = "use Doria\\Std\\Time\\Deadline;\n\nclass Window {}\ninterface Drawable {}\n\nclass Screen\n{\n    writable function render(): \n}\n";
        let mut server = Server::default();
        open_stage31_document(&mut server, uri, parsed);
        open_stage31_document(&mut server, uri, source);
        let offset = source.find("render(): ").unwrap() + "render(): ".len();
        let position = byte_offset_to_position(source, offset);
        let items = server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
            "context": { "triggerKind": 1 },
        })));
        let items = items["items"].as_array().unwrap();
        let labels = labels_of(items);
        for expected in [
            "void", "int", "string", "List", "Window", "Drawable", "Deadline",
        ] {
            assert!(
                labels.contains(&expected),
                "`{expected}` is a type: {labels:?}"
            );
        }
        // `function` begins a function type, so it is a type keyword here.
        for unexpected in [
            "xor",
            "writable",
            "String::padStart",
            "read_line",
            "resource",
        ] {
            assert!(
                !labels.contains(&unexpected),
                "`{unexpected}` is not a type"
            );
        }

        let source = "class Window {}\n\nfunction main(): void\n{\n    let $w = new \n}\n";
        let items = completion_at(source, "new ", json!({ "triggerKind": 1 }));
        let labels = labels_of(items["items"].as_array().unwrap());
        assert!(labels.contains(&"Window"));
        for unexpected in ["int", "List", "void", "xor"] {
            assert!(
                !labels.contains(&unexpected),
                "`new {unexpected}` constructs nothing"
            );
        }
    }

    #[test]
    fn binary_operator_keywords_follow_only_a_complete_operand() {
        let starts = completion_at(
            "function main(): void\n{\n    let $n = x\n}\n",
            "= x",
            json!({ "triggerKind": 1 }),
        );
        let labels = labels_of(starts["items"].as_array().unwrap());
        assert!(!labels.contains(&"xor") && !labels.contains(&"and"));
        assert!(
            labels.contains(&"new"),
            "an expression can start with `new`"
        );

        let joins = completion_at(
            "function main(): void\n{\n    let $a = true;\n    let $n = $a x\n}\n",
            "$a x",
            json!({ "triggerKind": 1 }),
        );
        let labels = labels_of(joins["items"].as_array().unwrap());
        assert!(labels.contains(&"xor"));
    }

    #[test]
    fn incomplete_member_completion_uses_the_resolved_shared_receiver() {
        let uri = "file:///completion.doria";
        let source = r#"class Counter
{
    function inspect(): int { return 1; }
    writable function increment(): void {}
}

function main(): void
{
    let $counter = shared new Counter();
    $counter->;
}
"#;
        let offset = source.find("->;").expect("completion accessor") + 2;
        let position = byte_offset_to_position(source, offset);
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        let response = server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
        })));
        let labels = response["items"]
            .as_array()
            .expect("completion items")
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect::<Vec<_>>();
        assert!(labels.contains(&"share"));
        assert!(labels.contains(&"createWeakReference"));
        assert!(labels.contains(&"referencedValue"));
        assert!(labels.contains(&"inspect"));
        assert!(!labels.contains(&"increment"));
    }

    #[test]
    fn incomplete_static_completion_uses_compiler_enum_metadata() {
        let uri = "file:///enum-completion.doria";
        let source = r#"enum Status { case Draft; case Published; }
function main(): void { Status::; }
"#;
        let offset = source.find("::;").expect("static accessor") + 2;
        let position = byte_offset_to_position(source, offset);
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        let response = server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
        })));
        let items = response["items"].as_array().expect("completion items");
        let labels = items
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect::<HashSet<_>>();
        assert_eq!(labels, HashSet::from(["Draft", "Published"]));
        assert!(items.iter().all(|item| item["kind"] == 20));
    }

    #[test]
    fn enum_case_completion_works_in_match_pattern_position() {
        let uri = "file:///match-completion.doria";
        let source = r#"enum Status { case Draft; case Published; }
function main(): void
{
    Status $status = Status::Draft;
    string $label = match ($status) { Status::, };
}
"#;
        let offset = source.find("::,").expect("pattern accessor") + 2;
        let position = byte_offset_to_position(source, offset);
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        let response = server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
        })));
        let labels = response["items"]
            .as_array()
            .expect("completion items")
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect::<HashSet<_>>();
        assert_eq!(labels, HashSet::from(["Draft", "Published"]));
    }

    #[test]
    fn completions_do_not_offer_unrelated_future_types() {
        let labels = completion_labels();
        for unsupported in [
            "never",
            "Shared",
            "Weak",
            "SharedMut",
            "Sendable",
            "Shareable",
            "Ptr",
            "MutPtr",
        ] {
            assert!(
                !labels.iter().any(|label| label == unsupported),
                "unsupported future type `{unsupported}` must not be an active LSP completion"
            );
        }
    }

    #[test]
    fn completions_keep_supported_types() {
        let labels = completion_labels();
        for supported in [
            "void",
            "int",
            "int8",
            "int16",
            "int32",
            "int64",
            "uint8",
            "uint16",
            "uint32",
            "uint64",
            "float",
            "float32",
            "float64",
            "string",
            "bool",
            "mixed",
            "resource",
            "List",
            "Dictionary",
            "Set",
            "SortedDictionary",
            "SortedSet",
            "PriorityQueue",
            "Deque",
            "Bytes",
            "SharedReference",
            "WeakReference",
            "WritableSharedReference",
            "WritableWeakReference",
            "ReadonlySharedReferenceAccess",
            "WritableSharedReferenceAccess",
        ] {
            assert!(
                labels.iter().any(|label| label == supported),
                "supported or reserved type `{supported}` should remain an LSP completion"
            );
        }
    }

    #[test]
    fn integer_type_completions_and_hover_mark_stage_13_coverage() {
        let integer_types = [
            ("int", TokenKind::IntType),
            ("int8", TokenKind::Int8Type),
            ("int16", TokenKind::Int16Type),
            ("int32", TokenKind::Int32Type),
            ("int64", TokenKind::Int64Type),
            ("uint8", TokenKind::UInt8Type),
            ("uint16", TokenKind::UInt16Type),
            ("uint32", TokenKind::UInt32Type),
            ("uint64", TokenKind::UInt64Type),
        ];

        for (name, kind) in integer_types {
            let item = completion_item(name);
            assert_eq!(item["detail"], "implemented Doria integer type");
            assert!(item["documentation"]
                .as_str()
                .expect("integer type completion should have documentation")
                .contains("Implemented"));

            let hover = hover_description(&kind).expect("integer type should have hover text");
            assert!(hover.contains("Implemented"));
        }

        let int_documentation = completion_item("int")["documentation"]
            .as_str()
            .expect("int completion should have documentation")
            .to_string();
        assert!(int_documentation.contains("exact alias for `int64`"));
        let int_hover = hover_description(&TokenKind::IntType).expect("int should have hover text");
        assert!(int_hover.contains("exact alias for `int64`"));
    }

    #[test]
    fn float_and_bool_completions_and_hover_mark_stage_14_runtime_coverage() {
        for (name, kind) in [
            ("float", TokenKind::FloatType),
            ("float32", TokenKind::Float32Type),
            ("float64", TokenKind::Float64Type),
            ("bool", TokenKind::BoolType),
        ] {
            let item = completion_item(name);
            assert_eq!(item["detail"], "implemented Doria scalar type");
            assert!(item["documentation"]
                .as_str()
                .expect("scalar completion should have documentation")
                .contains("Implemented"));

            let hover = hover_description(&kind).expect("scalar should have hover text");
            assert!(hover.contains("Implemented"));
        }
        assert!(completion_item("float")["documentation"]
            .as_str()
            .unwrap()
            .contains("alias of `float64`"));
    }

    #[test]
    fn integer_conversion_completions_and_hover_are_exposed() {
        for companion in [
            "Int", "Int8", "Int16", "Int32", "Int64", "UInt8", "UInt16", "UInt32", "UInt64",
        ] {
            let label = format!("{companion}::from");
            let item = completion_item(&label);
            assert_eq!(item["detail"], "Doria integer conversion intrinsic");
            assert!(item["documentation"]
                .as_str()
                .expect("conversion completion should have documentation")
                .contains("panics"));

            let hover = hover_description(&TokenKind::Identifier(companion.to_string()))
                .expect("conversion companion should have hover text");
            assert!(hover.contains(&label));
        }

        let source = "let $converted = UInt8::from($value);";
        let from_offset = source.find("from").expect("source should contain from") + 1;
        let hover = hover_at_offset(source, from_offset)
            .expect("from in a conversion intrinsic should have contextual hover text");
        let hover_text = hover["contents"]["value"]
            .as_str()
            .expect("hover contents should be text");
        assert!(hover_text.contains("`UInt8::from(value)`"));
        assert!(hover_text.contains("Out-of-range conversion panics"));
    }

    #[test]
    fn cross_kind_conversion_completions_and_hover_are_exposed() {
        for (label, source, method) in [
            ("Int::toFloat", "Int::toFloat($value)", "toFloat"),
            ("Float::toInt", "Float::toInt($value)", "toInt"),
        ] {
            let item = completion_item(label);
            assert_eq!(item["detail"], "Doria scalar conversion intrinsic");
            let offset = source.find(method).unwrap() + 1;
            let hover = hover_at_offset(source, offset).expect("intrinsic should have hover");
            assert!(hover["contents"]["value"].as_str().unwrap().contains(label));
        }

        for name in ["toFloat", "toInt"] {
            let source = format!("function {name}(): int {{ return 42; }}");
            let offset = source.find(name).unwrap() + 1;
            let hover =
                hover_at_offset(&source, offset).expect("user function declaration should hover");
            let text = hover["contents"]["value"]
                .as_str()
                .expect("hover contents should be markdown");
            assert!(text.contains(&format!("function {name}(): int")));
            assert!(
                !text.contains("converts canonical"),
                "unqualified user function {name} must not receive intrinsic hover text"
            );
        }
    }

    #[test]
    fn completion_marks_resource_as_reserved() {
        assert_eq!(
            completion_detail("resource").as_deref(),
            Some("Reserved Doria type name")
        );
    }

    #[test]
    fn completion_and_hover_expose_panic_as_a_builtin_function() {
        assert_eq!(
            completion_detail("panic").as_deref(),
            Some(Builtin::Panic.signature())
        );
        let source = "panic(\"boom\");";
        let hover = hover_at_offset(source, 1).expect("panic should have hover text")["contents"]
            ["value"]
            .as_str()
            .expect("panic hover should be markdown")
            .to_string();
        assert!(hover.contains(Builtin::Panic.signature()));
        assert!(hover.contains("status 101"));
        assert!(hover.contains("not catchable"));
    }

    #[test]
    fn completions_and_hover_expose_compiler_owned_builtin_contracts() {
        for (builtin, required_hover) in [
            (Builtin::ReadLine, "only at EOF"),
            (Builtin::Sprintf, "literal format"),
            (Builtin::Printf, "checked I/O error"),
            (Builtin::ReadFile, "invalid UTF-8"),
            (Builtin::WriteFile, "checked I/O error"),
            (Builtin::AppendFile, "checked I/O error"),
            (Builtin::WriteStderr, "without adding a newline"),
            (Builtin::ReadFileBytes, "without UTF-8 validation"),
            (Builtin::WriteFileBytes, "checked I/O error"),
            (Builtin::AppendFileBytes, "checked I/O error"),
            (Builtin::ReadStdinBytes, "empty `Bytes` at EOF"),
            (Builtin::WriteStdoutBytes, "standard output"),
            (Builtin::WriteStderrBytes, "standard error"),
        ] {
            assert_eq!(
                completion_detail(builtin.name()).as_deref(),
                Some(builtin.signature())
            );
            let source = format!("{}();", builtin.name());
            let hover = hover_at_offset(&source, 1)
                .expect("compiler-owned builtin should have hover text")["contents"]["value"]
                .as_str()
                .expect("builtin hover should be markdown")
                .to_string();
            assert!(hover.contains(builtin.signature()));
            assert!(
                hover.contains(required_hover),
                "{}: {hover}",
                builtin.name()
            );
        }
        assert!(!completion_labels().contains(&"print".to_string()));
    }

    #[test]
    fn compiler_known_io_types_have_qualified_utf16_safe_hovers_only() {
        let labels = completion_labels();
        for qualified in doriac::compiler_known_io::CANONICAL_TYPES {
            assert!(labels.contains(&qualified.to_string()), "{qualified}");
        }

        let source = "let $emoji = \"😀\"; Doria\\Std\\Io\\IoError $error;";
        let qualified = doriac::compiler_known_io::IO_ERROR;
        let start = source.find(qualified).expect("qualified I/O type");
        let hover = hover_at_offset(source, start + qualified.len() - 1)
            .expect("qualified I/O type should hover");
        let markdown = hover["contents"]["value"]
            .as_str()
            .expect("qualified I/O hover should be markdown");
        assert!(markdown.contains(qualified));
        assert!(markdown.contains("readonly `message`"));
        assert_eq!(
            hover["range"]["start"]["character"],
            byte_offset_to_position(source, start).character
        );
        assert_eq!(
            hover["range"]["end"]["character"],
            byte_offset_to_position(source, start + qualified.len()).character
        );

        let short = "IoError $error;";
        assert!(hover_at_offset(short, 1).is_none());
        assert!(!labels.contains(&"IoError".to_string()));
    }

    #[test]
    fn io_enum_documentation_uses_compiler_case_and_payload_inventory() {
        let empty = doriac::parse_source("io-inventory.doria", "").unwrap();
        let declarations = doriac::compiler_known_io::augment_program(&empty);
        let completions = completion_items();
        for item in &declarations.items {
            let doriac::ast::Item::Enum(declaration) = item else {
                continue;
            };
            let documentation = compiler_known_types::documentation(&declaration.name).unwrap();
            for case in &declaration.cases {
                assert!(documentation.contains(&format!("case {}", case.name)));
                for field in &case.payload {
                    assert!(documentation.contains(&format!("{} ${}", field.ty, field.name)));
                }
            }
            let completion = completions["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["label"] == declaration.name)
                .unwrap();
            assert_eq!(completion["documentation"], documentation);
            let source = format!("/* 😀 */ {} $value;", declaration.name);
            let offset = source.find(&declaration.name).unwrap();
            let hover = hover_at_offset(&source, offset + declaration.name.len() - 1).unwrap();
            assert!(hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains(&documentation));
        }
        let operations =
            compiler_known_types::documentation(doriac::compiler_known_io::IO_OPERATION).unwrap();
        for case in [
            "Close",
            "Register",
            "Unregister",
            "Wait",
            "Configure",
            "Access",
            "Seek",
            "SynchronizeData",
            "SynchronizeMetadata",
            "Resize",
            "Spawn",
            "Terminate",
        ] {
            assert!(
                operations.contains(&format!("case {case};")),
                "{operations}"
            );
        }
        let targets =
            compiler_known_types::documentation(doriac::compiler_known_io::IO_TARGET).unwrap();
        assert!(targets.contains("case File(string $path);"));
        assert!(targets.contains("case ReadinessSet;"));
        assert!(targets.contains("case TransferPlan;"));
        assert!(targets.contains("case TransferGroup;"));
        for name in ["Process", "ProcessInput", "ProcessOutput", "ProcessErrors"] {
            assert!(targets.contains(&format!("case {name}(string $program);")));
        }
    }

    #[test]
    fn stream_type_fallbacks_show_compiler_declarations_without_short_aliases() {
        let completions = completion_items();
        let items = completions["items"].as_array().unwrap();
        for name in doriac::compiler_known_stream::CANONICAL_TYPES
            .into_iter()
            .chain(doriac::compiler_known_time::CANONICAL_TYPES)
            .chain(doriac::compiler_known_concurrency::CANONICAL_TYPES)
        {
            let kind = compiler_known_types::completion_kind(name);
            let item = items.iter().find(|item| item["label"] == name).unwrap();
            assert_eq!(item["kind"], kind);
            let documentation = item["documentation"].as_str().unwrap();
            let expected = if let Some(ty) = doriac::inline_value::InlineValueKind::for_name(name) {
                assert_eq!(kind, 22);
                assert!(!documentation.contains("__construct"));
                analysis::inline_value_documentation(ty)
            } else {
                assert!(!documentation.contains("internal "), "{documentation}");
                name.rsplit('\\').next().unwrap().to_string()
            };
            assert!(documentation.contains(expected.as_str()));
            assert_eq!(
                documentation.contains(analysis::DURATION_NUMERIC_DOCUMENTATION),
                name == doriac::compiler_known_time::DURATION
            );
            if let Some(request) = analysis::pending_request_documentation(name) {
                assert!(item["documentation"].as_str().unwrap().contains(request));
            }
            if let Some(result) = analysis::transfer_result_documentation(name) {
                assert_eq!(kind, 13);
                assert!(documentation.contains(result));
            }
            if name == doriac::compiler_known_stream::TRANSFER_GROUP {
                assert!(documentation.contains(analysis::TRANSFER_GROUP_CONTROL_DOCUMENTATION));
            }
            if name == doriac::compiler_known_stream::STANDARD_STREAMS {
                assert!(documentation.contains(analysis::STANDARD_STREAM_DOCUMENTATION));
            }
            if let Some(position) = analysis::file_position_documentation(name) {
                assert!(documentation.contains(position));
            }
            if let Some(writable) = analysis::writable_file_documentation(name) {
                assert!(documentation.contains(writable));
            }
            let text = format!("/* 😀 */ {name} $value;");
            let start = text.find(name).unwrap();
            let hover = hover_at_offset(&text, start + name.len() - 1).unwrap();
            assert!(hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains(expected.as_str()));
            if let Some(result) = analysis::transfer_result_documentation(name) {
                assert!(hover["contents"]["value"]
                    .as_str()
                    .unwrap()
                    .contains(result));
            }
            if name == doriac::compiler_known_stream::TRANSFER_GROUP {
                assert!(hover["contents"]["value"]
                    .as_str()
                    .unwrap()
                    .contains(analysis::TRANSFER_GROUP_CONTROL_DOCUMENTATION));
            }
            assert_eq!(
                hover["range"],
                span_to_range(&text, Span::new(start, start + name.len()))
            );
            let short = name.rsplit('\\').next().unwrap();
            assert!(!items.iter().any(|item| item["label"] == short));
            assert!(hover_at_offset(&format!("{short} $value;"), 0).is_none());
        }
        let io_error =
            compiler_known_types::documentation(doriac::compiler_known_io::IO_ERROR).unwrap();
        assert!(io_error.contains("transferredByteCount"));
        assert!(io_error.contains("including zero"));
        assert!(analysis::file_position_documentation("ReadableFile").is_none());
        assert!(analysis::file_position_documentation("App\\ReadableFile").is_none());
        assert!(analysis::writable_file_documentation(
            doriac::compiler_known_stream::READABLE_FILE
        )
        .is_none());
        assert!(analysis::writable_file_documentation("App\\WritableFile").is_none());
        assert!(
            compiler_known_types::documentation("App\\Concurrency\\CancellationSource").is_none()
        );
    }

    #[test]
    fn transfer_key_and_plan_fallback_help_preserves_approved_identity() {
        use doriac::compiler_known_stream::{READ_TRANSFER_KEY, TRANSFER_PLAN, WRITE_TRANSFER_KEY};

        for (name, expected, other, observed, absent) in [
            (
                READ_TRANSFER_KEY,
                analysis::READ_TRANSFER_KEY_DOCUMENTATION,
                analysis::WRITE_TRANSFER_KEY_DOCUMENTATION,
                "readonly observedReadKey: ?ReadTransferKey",
                "observedWriteKey",
            ),
            (
                WRITE_TRANSFER_KEY,
                analysis::WRITE_TRANSFER_KEY_DOCUMENTATION,
                analysis::READ_TRANSFER_KEY_DOCUMENTATION,
                "readonly observedWriteKey: ?WriteTransferKey",
                "observedReadKey",
            ),
        ] {
            let documentation = compiler_known_types::documentation(name).unwrap();
            assert!(documentation.contains(expected));
            assert!(documentation.contains(analysis::INLINE_COPY_DOCUMENTATION));
            assert!(documentation.contains(analysis::TRANSFER_KEY_LOOKUP_FAILURE_DOCUMENTATION));
            for expected in [
                "resubmitRead/resubmitWrite",
                "active or unobserved operations",
                "Valid reuse preserves the original directional key and retained buffer",
                "operation = IoOperation::Configure",
                "target = IoTarget::TransferGroup",
                "reason = IoErrorReason::InvalidInput",
                "The TransferGroup target has no payload",
                "`systemCode` and `transferredByteCount` are `null`",
                "Failed validation submits no work and consumes no stored transfer Error",
                "Actual transfer failures propagate unchanged through getNextCompletion",
            ] {
                assert!(documentation.contains(expected), "{documentation}");
            }
            assert!(documentation.contains(observed));
            assert!(!documentation.contains(absent));
            assert!(documentation.contains("without retaining group, storage, or source loans"));
            assert!(!documentation.contains("pending"));
            assert!(!documentation.contains("`path`"));
            assert!(!documentation.contains(other));
            assert!(!documentation.contains(analysis::REGISTRATION_KEY_DOCUMENTATION));
            assert!(!documentation.contains("__construct"));
        }
        let documentation = compiler_known_types::documentation(TRANSFER_PLAN).unwrap();
        for signature in [
            "static function read<",
            "consuming function andReadFrom<",
            "static function writeTo<",
            "consuming function andWriteTo<",
            "function getReadKey(int $position): Doria\\Std\\Io\\ReadTransferKey throws Doria\\Std\\Io\\IoError",
            "function getWriteKey(int $position): Doria\\Std\\Io\\WriteTransferKey throws Doria\\Std\\Io\\IoError",
        ] {
            assert!(documentation.contains(signature), "{documentation}");
        }
        assert!(!documentation.contains("writable function getReadKey"));
        assert!(!documentation.contains("writable function getWriteKey"));
        assert!(!documentation.contains("consuming function getReadKey"));
        assert!(!documentation.contains("consuming function getWriteKey"));
        for removed in [
            "function andRead<",
            "function readFrom<",
            "function write<",
            "function andWrite<",
        ] {
            assert!(!documentation.contains(removed), "{documentation}");
        }
    }

    #[test]
    fn transfer_group_reuse_names_come_from_compiler_declarations() {
        let name = "Doria\\Std\\Io\\TransferGroup";
        let documentation = compiler_known_types::documentation(name).unwrap();
        let completions = completion_items();
        let item = completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == name)
            .unwrap();
        assert_eq!(item["documentation"], documentation);
        let declaration = documentation;
        let class = doriac::compiler_known_stream::declarations()
            .items
            .iter()
            .find_map(|item| match item {
                doriac::ast::Item::Class(class) if class.name == name => Some(class),
                _ => None,
            })
            .unwrap();
        let methods = class
            .members
            .iter()
            .filter_map(|member| match member {
                doriac::ast::ClassMember::Method(method) => Some(method.name.as_str()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        for approved in ["getNextCompletion", "resubmitRead", "resubmitWrite"] {
            assert!(methods.contains(approved), "{declaration}");
        }
        for rejected in ["submitRead", "submitWrite"] {
            assert!(!methods.contains(rejected), "{declaration}");
        }
    }

    #[test]
    fn transfer_key_misuse_retains_compiler_diagnostics() {
        use doriac::compiler_known_stream::{READ_TRANSFER_KEY, WRITE_TRANSFER_KEY};

        let uri = "file:///transfer-key-misuse.doria";
        for (key, other) in [
            (READ_TRANSFER_KEY, WRITE_TRANSFER_KEY),
            (WRITE_TRANSFER_KEY, READ_TRANSFER_KEY),
        ] {
            for (result, value) in [
                ("int", "$key"),
                (other, "$key"),
                (
                    "Doria\\Std\\Io\\RegistrationKey<Doria\\Std\\Io\\ReadableFile>",
                    "$key",
                ),
                (key, "1"),
            ] {
                let source = format!("function wrong({key} $key): {result} {{ return {value}; }}");
                let (_, compiler) = doriac::analyze_source_for_ide(uri, &source).unwrap();
                assert!(!compiler.diagnostics.is_empty(), "{source}");
                assert_eq!(
                    diagnostics_for_document(uri, &source),
                    diagnostics_to_lsp(uri, &source, &compiler.diagnostics)
                );
            }
        }
    }

    #[test]
    fn byte_type_and_incomplete_factory_hovers_use_compiler_metadata() {
        for kind in [
            doriac::types::ByteRegionKind::Readonly,
            doriac::types::ByteRegionKind::Writable,
        ] {
            let name = kind.source_name();
            let source = format!("{name} $region;");
            let hover = hover_at_offset(&source, name.len() - 1).unwrap();
            let expected = doriac::byte_intrinsics::type_documentation(
                &doriac::types::ResolvedType::ByteRegion(kind),
            )
            .unwrap();
            assert!(hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains(expected));
        }
        let source = "function inspect(): void { let $bytes = Bytes::allocate(";
        let hover = hover_at_offset(source, source.find("allocate").unwrap()).unwrap();
        assert!(hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("static function Bytes::allocate(int $length): Bytes"));
        let unrelated = "App\\Bytes::allocate(";
        assert!(hover_at_offset(unrelated, unrelated.find("allocate").unwrap()).is_none());
    }

    #[test]
    fn echo_hover_names_its_checked_io_effect() {
        let hover = hover_description(&TokenKind::Echo).expect("echo hover");
        assert!(hover.contains(doriac::compiler_known_io::IO_ERROR));
        assert!(hover.contains("ambient"));
        assert!(hover.contains("does not require source `throws`"));
    }

    #[test]
    fn read_line_hover_shows_the_prompt_parameter() {
        let source = "read_line();";
        let hover = hover_at_offset(source, 1).expect("read_line should have hover text")
            ["contents"]["value"]
            .as_str()
            .expect("read_line hover should be markdown")
            .to_string();
        assert!(hover.contains("string $prompt"));
        assert!(hover.contains("**Ambient I/O:**"));
        assert!(hover.contains(doriac::compiler_known_io::IO_ERROR));
        assert!(hover.contains(doriac::compiler_known_io::INVALID_UTF8_ERROR));
    }

    #[test]
    fn control_flow_protocol_ranges_remain_utf16_safe() {
        let uri = "file:///control-flow-utf16.doria";
        let text = r#"function main(): void
{
    echo "😀"; given {
        /* 😀 */ let $prepared = true;
        /* 😀 */ true;
    } if ($prepared) {
        echo "{$prepared}";
        let $branchOnly = true;
    } /* 😀 */ finally {
        let $cleanup = $prepared;
    }

    echo "😀"; string $label = given {
        let $choice = true;
        true;
    } when (/* 😀 */ $choice): string {
        echo "😀"; return "selected";
    } else {
        return "fallback";
    };

    do {
        echo $label;
    } while (/* 😀 */ true);

}
"#;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, text.to_string(), Some(1)),
        );

        let position_at = |offset: usize| {
            let position = byte_offset_to_position(text, offset);
            json!({ "line": position.line, "character": position.character })
        };
        let params_at = |offset: usize| {
            json!({
                "textDocument": { "uri": uri },
                "position": position_at(offset),
            })
        };
        let utf16_character = |offset: usize| {
            let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
            text[line_start..offset].encode_utf16().count() as u64
        };
        let hover_cases = [
            (text.find("given {").unwrap(), "scoped setup"),
            (text.find("$prepared").unwrap(), "bool $prepared"),
            (
                text.find("/* 😀 */ true;").unwrap() + "/* 😀 */ ".len(),
                "given predicate: bool",
            ),
            (text.find("$choice): string").unwrap(), "bool $choice"),
            (text.find("return \"selected\"").unwrap(), "Yields a value"),
            (text.find("true);").unwrap(), "do ... while condition: bool"),
            (text.find("finally").unwrap(), "Runs exactly once"),
        ];
        for (offset, expected) in hover_cases {
            let hover = server
                .hover(Some(&params_at(offset)))
                .unwrap_or_else(|| panic!("missing hover at {offset}"));
            assert!(
                hover["contents"]["value"]
                    .as_str()
                    .is_some_and(|value| value.contains(expected)),
                "{hover:#}"
            );
            assert_eq!(
                hover["range"]["start"]["character"],
                utf16_character(offset)
            );
        }

        let prepared = text.find("$prepared").unwrap();
        let reference_params = json!({
            "textDocument": { "uri": uri },
            "position": position_at(prepared),
            "context": { "includeDeclaration": true },
        });
        let references = server.references(Some(&reference_params));
        assert_eq!(references.as_array().map(Vec::len), Some(4));

        let rename_params = json!({
            "textDocument": { "uri": uri },
            "position": position_at(prepared),
            "newName": "ready",
        });
        let rename = server.rename(Some(&rename_params));
        let edits = rename["changes"][uri]
            .as_array()
            .expect("given rename edits");
        assert_eq!(edits.len(), 4);
        assert!(edits.iter().all(|edit| edit["newText"] == "$ready"));

        let semantic = server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri },
        })));
        let data = semantic["data"].as_array().expect("semantic token data");
        let prepared_position = byte_offset_to_position(text, prepared);
        let mut line = 0_u64;
        let mut character = 0_u64;
        let mut found_prepared = false;
        for token in data.as_chunks::<5>().0 {
            let delta_line = token[0].as_u64().unwrap();
            let delta_start = token[1].as_u64().unwrap();
            line += delta_line;
            character = if delta_line == 0 {
                character + delta_start
            } else {
                delta_start
            };
            if line == prepared_position.line as u64
                && character == prepared_position.character as u64
                && token[2] == 9
                && token[3] == 0
            {
                found_prepared = true;
            }
        }
        assert!(found_prepared, "given local needs a UTF-16 semantic token");

        assert_eq!(diagnostics_for_document(uri, text), Vec::<Value>::new());

        let finalizer_body = text.find("let $cleanup = $prepared;").unwrap();
        assert!(!server
            .completion(Some(&params_at(finalizer_body)))
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["label"] == "$branchOnly")));
    }

    #[test]
    fn read_line_hover_shows_the_empty_string_default() {
        let source = "read_line();";
        let hover = hover_at_offset(source, 1).expect("read_line should have hover text")
            ["contents"]["value"]
            .as_str()
            .expect("read_line hover should be markdown")
            .to_string();
        assert!(hover.contains("$prompt = \"\""));
    }

    #[test]
    fn completions_do_not_offer_camel_case_read_line() {
        assert!(!completion_labels().contains(&"readLine".to_string()));
    }

    #[test]
    fn completions_do_not_offer_the_php_readline_spelling() {
        assert!(!completion_labels().contains(&"readline".to_string()));
    }

    #[test]
    fn structured_diagnostics_preserve_severity_related_utf16_and_fix_safety() {
        let uri = "file:///main.doria";
        let text = "let $emoji = \"😀\";\n$x = 1;\n";
        let use_span = Span::new(text.find("$x").unwrap(), text.find("$x").unwrap() + 2);
        let emoji = text.find('😀').unwrap();
        let diagnostic = Diagnostic::new("E0201", "example warning", use_span)
            .with_title("Example Warning")
            .with_severity(DiagnosticSeverity::Warning)
            .with_label(
                DiagnosticSource::Current,
                Span::new(emoji, emoji + "😀".len()),
                LabelRole::Secondary,
                "wide character here",
            )
            .with_structured_fix(
                "Review Both Files",
                FixApplicability::RequiresReview,
                vec![
                    FixEdit {
                        source: DiagnosticSource::Current,
                        span: use_span,
                        replacement: "$value".to_string(),
                    },
                    FixEdit {
                        source: DiagnosticSource::Path("/other.doria".to_string()),
                        span: Span::new(0, 1),
                        replacement: "x".to_string(),
                    },
                ],
            );

        let lsp = diagnostic_to_lsp(uri, text, &diagnostic);
        assert_eq!(lsp["severity"], 2);
        assert_eq!(
            lsp["relatedInformation"][0]["location"]["range"]["start"]["character"],
            14
        );
        assert_eq!(
            lsp["relatedInformation"][0]["location"]["range"]["end"]["character"],
            16
        );
        assert_eq!(lsp["data"]["fixes"][0]["applicability"], "requiresReview");
        assert!(
            code_action_for_fix(uri, text, &diagnostic, &diagnostic.fixes[0]).is_none(),
            "requires-review fixes must never become automatic code actions"
        );

        let cross_file = Diagnostic::new("E0201", "cross-file fix", use_span).with_structured_fix(
            "Edit Both Files",
            FixApplicability::MachineApplicable,
            vec![
                FixEdit {
                    source: DiagnosticSource::Current,
                    span: use_span,
                    replacement: "$value".to_string(),
                },
                FixEdit {
                    source: DiagnosticSource::Path("/other.doria".to_string()),
                    span: Span::new(8, 12),
                    replacement: "name".to_string(),
                },
            ],
        );
        assert!(
            code_action_for_fix(uri, text, &cross_file, &cross_file.fixes[0]).is_none(),
            "cross-file fixes need target text before they can become automatic actions"
        );
        assert!(
            diagnostic_to_lsp(uri, text, &cross_file)["data"]["fix"].is_null(),
            "the legacy single-edit field must not advertise part of a multi-file fix"
        );

        let overlapping = Diagnostic::new("E0201", "overlapping fix", use_span)
            .with_structured_fix(
                "Overlapping Edits",
                FixApplicability::MachineApplicable,
                vec![
                    FixEdit {
                        source: DiagnosticSource::Current,
                        span: Span::new(10, 14),
                        replacement: "first".to_string(),
                    },
                    FixEdit {
                        source: DiagnosticSource::Current,
                        span: Span::new(12, 16),
                        replacement: "second".to_string(),
                    },
                ],
            );
        assert!(code_action_for_fix(uri, text, &overlapping, &overlapping.fixes[0]).is_none());
    }

    #[test]
    fn shared_source_actions_cover_later_graph_diagnostics_without_duplicates() {
        let uri = "file:///workspace/visit.doria";
        let source = "trait Visit { function visit(): void { /* unicode: \u{1f9ea} */ foreach ($this->items() as $item) {} } }";
        let composer_uri = "file:///workspace/composer.doria";
        let composer = "class Visitor { uses Visit; function items(): int[] { return [1]; } }";
        let mut server = stage31_server(&["file:///workspace"]);
        for (id, composed) in [
            ("test/declarations", false),
            ("test/first", true),
            ("test/second", true),
        ] {
            let mut sources = vec![OpenSource {
                uri,
                relative_path: "visit.doria".into(),
                text: source,
            }];
            if composed {
                sources.push(OpenSource {
                    uri: composer_uri,
                    relative_path: "composer.doria".into(),
                    text: composer,
                });
            }
            let graph =
                analyze_open_graph(id, &sources, &mut CompilationSession::default()).unwrap();
            server.source_uris.extend(graph.source_uris);
            for (source_uri, document) in graph.documents {
                server
                    .document_index
                    .add_document(id, &source_uri, &document.analysis);
                server
                    .documents
                    .entry(source_uri)
                    .or_insert_with(|| Document::from_graph(document, Some(1)));
            }
        }
        assert!(
            server.documents[uri]
                .analysis
                .diagnostics()
                .iter()
                .all(|diagnostic| {
                    diagnostic
                        .fixes
                        .iter()
                        .all(|fix| fix.applicability != FixApplicability::MachineApplicable)
                }),
            "{:?}",
            server.documents[uri].analysis.diagnostics()
        );
        server.publish_diagnostics(uri, &mut Vec::new()).unwrap();
        let published = server.published_diagnostics[uri]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|diagnostic| {
                diagnostic["data"]["fixes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|fix| fix["applicability"] == "machineApplicable")
            })
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(published.len(), 1, "{}", server.published_diagnostics[uri]);
        let actions = server.code_actions(Some(&json!({ "textDocument": { "uri": uri } })));
        let actions = actions.as_array().unwrap();
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert_eq!(actions[0]["diagnostics"], json!(published));
        let updated = apply_workspace_edits(source, &actions[0], uri);
        assert!(updated.contains("as int $item"), "{updated}");
        let graph = analyze_open_graph(
            "test/fixed",
            &[
                OpenSource {
                    uri,
                    relative_path: "visit.doria".into(),
                    text: &updated,
                },
                OpenSource {
                    uri: composer_uri,
                    relative_path: "composer.doria".into(),
                    text: composer,
                },
            ],
            &mut CompilationSession::default(),
        )
        .unwrap();
        assert!(
            graph.documents[uri].analysis.diagnostics().is_empty(),
            "{:?}",
            graph.documents[uri].analysis.diagnostics()
        );
        server
            .source_edit_policies
            .insert(uri.to_string(), SourceEditPolicy::DependencyCache);
        assert_eq!(
            server.code_actions(Some(&json!({ "textDocument": { "uri": uri } }))),
            json!([])
        );
    }

    #[test]
    fn equivalent_diagnostic_title_and_primary_label_are_not_repeated() {
        let diagnostic = Diagnostic::new(
            "E0201",
            "cannot write through readonly object path",
            Span::new(0, 5),
        )
        .with_title("Cannot Write Through Readonly Object Path")
        .with_label(
            DiagnosticSource::Current,
            Span::new(0, 5),
            LabelRole::Primary,
            "cannot write through readonly object path",
        );

        let lsp = diagnostic_to_lsp("file:///main.doria", "$this", &diagnostic);
        assert_eq!(lsp["message"], "cannot write through readonly object path");
        let mut server = Server::default();
        server.documents.insert(
            "file:///main.doria".to_string(),
            Document::new("file:///main.doria", "$this".to_string(), Some(1)),
        );
        let graph_lsp = server.graph_diagnostic_to_lsp("file:///main.doria", &diagnostic);
        assert_eq!(
            graph_lsp["message"],
            "cannot write through readonly object path"
        );
        assert!(diagnostic_text_is_equivalent(
            "Cannot Write Through Readonly Object Path:",
            "cannot   write through readonly object path."
        ));
        assert!(!diagnostic_text_is_equivalent(
            "Cannot Write Through Readonly Object Path",
            "the receiver is readonly"
        ));
    }

    #[test]
    fn live_diagnostics_use_compiler_owned_duplicate_and_cause_grouping() {
        let uri = "file:///main.doria";
        let text = "$missing;\n$other;\n";
        let root = Diagnostic::new("E0201", "unknown identifier `$missing`", Span::new(0, 8))
            .with_cause("missing");
        let duplicate = root.clone();
        let consequence =
            Diagnostic::new("E0403", "cannot determine the value type", Span::new(0, 8))
                .with_cause("missing")
                .as_consequence();
        let independent =
            Diagnostic::new("E0201", "unknown identifier `$other`", Span::new(10, 16));

        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document {
                text: text.to_string(),
                version: Some(7),
                analysis: AnalysisSnapshot::from_diagnostics(vec![
                    root,
                    duplicate,
                    consequence,
                    independent,
                ]),
                source_id: SourceId::default(),
                source_identity: SourceIdentity(uri.to_string()),
                display_path: uri.to_string(),
            },
        );
        let mut output = Vec::new();
        server.publish_diagnostics(uri, &mut output).unwrap();
        let body_start = output
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("LSP header terminator")
            + 4;
        let notification: Value =
            serde_json::from_slice(&output[body_start..]).expect("diagnostic notification");
        let diagnostics = notification["params"]["diagnostics"]
            .as_array()
            .expect("published diagnostics should be an array");

        assert_eq!(diagnostics.len(), 2);
        assert_eq!(
            diagnostics[0]["relatedInformation"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(diagnostics[1]["range"]["start"]["line"], 1);
        assert_eq!(notification["params"]["version"], 7);
    }

    #[test]
    fn grouped_local_completion_references_and_rename_use_utf16_ranges() {
        let uri = "file:///grouped.doria";
        let text = r#"function main(): void
{
    echo "😀";
    let $left, $right = 10;
    echo "{$left}:{$right}";
}
"#;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, text.to_string(), Some(1)),
        );

        let completion_offset = text.rfind("echo").unwrap();
        let completion_position = byte_offset_to_position(text, completion_offset);
        let completion = server.completion(Some(&json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": completion_position.line,
                "character": completion_position.character,
            }
        })));
        let items = completion["items"].as_array().unwrap();
        assert!(items.iter().any(|item| item["label"] == "$left"));
        assert!(items.iter().any(|item| item["label"] == "$right"));

        let right_offset = text.find("$right").unwrap();
        let right_position = byte_offset_to_position(text, right_offset);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": right_position.line,
                "character": right_position.character,
            }
        });
        let references = server.references(Some(&params));
        assert_eq!(references.as_array().unwrap().len(), 2);
        assert!(references.as_array().unwrap().iter().all(|location| {
            let line = location["range"]["start"]["line"].as_u64().unwrap() as u32;
            let character = location["range"]["start"]["character"].as_u64().unwrap() as u32;
            let offset = position_to_byte_offset(text, line, character);
            text[offset..].starts_with("$right")
        }));

        let mut references_without_declaration = params.clone();
        references_without_declaration["context"] = json!({ "includeDeclaration": false });
        let references = server.references(Some(&references_without_declaration));
        let locations = references.as_array().unwrap();
        assert_eq!(locations.len(), 1);
        let line = locations[0]["range"]["start"]["line"].as_u64().unwrap() as u32;
        let character = locations[0]["range"]["start"]["character"]
            .as_u64()
            .unwrap() as u32;
        assert_eq!(
            position_to_byte_offset(text, line, character),
            text.rfind("$right").unwrap()
        );

        let mut rename_params = params;
        rename_params["newName"] = json!("renamed");
        let rename = server.rename(Some(&rename_params));
        let edits = rename["changes"][uri].as_array().unwrap();
        assert_eq!(edits.len(), 2);
        assert!(edits.iter().all(|edit| edit["newText"] == "$renamed"));
    }

    #[test]
    fn match_binding_lsp_features_share_utf16_safe_symbol_identity() {
        let uri = "file:///match-bindings.doria";
        let text = r#"enum Result { case Value(string $text); case Missing; }
function main(): void
{
    Result $result = Result::Value("ok");
    string $label = match ($result) {
        /* 😀 */ Result::Value($payload) => $payload,
        Result::Missing => "missing",
    };
}
"#;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, text.to_string(), Some(1)),
        );

        let binding_offset = text.find("$payload").expect("payload binding");
        let binding_position = byte_offset_to_position(text, binding_offset);
        let line_start = text[..binding_offset]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        assert_ne!(
            binding_position.character as usize,
            binding_offset - line_start,
            "fixture must distinguish UTF-16 columns from byte columns"
        );
        let params = json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": binding_position.line,
                "character": binding_position.character,
            }
        });

        let hover = server.hover(Some(&params)).expect("payload binding hover");
        assert!(hover["contents"]["value"]
            .as_str()
            .is_some_and(|contents| contents.contains("string $payload")));
        assert_eq!(
            hover["range"]["start"]["character"],
            binding_position.character
        );

        let references = server.references(Some(&params));
        let locations = references.as_array().expect("payload references");
        assert_eq!(locations.len(), 2);
        assert!(locations.iter().all(|location| {
            let line = location["range"]["start"]["line"].as_u64().unwrap() as u32;
            let character = location["range"]["start"]["character"].as_u64().unwrap() as u32;
            text[position_to_byte_offset(text, line, character)..].starts_with("$payload")
        }));

        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": binding_position.line,
                "character": binding_position.character,
            },
            "newName": "value",
        })));
        let edits = rename["changes"][uri].as_array().expect("rename edits");
        assert_eq!(edits.len(), 2);
        assert!(edits.iter().all(|edit| edit["newText"] == "$value"));

        let semantic_tokens = server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri },
        })));
        let data = semantic_tokens["data"].as_array().expect("semantic tokens");
        let mut line = 0_u32;
        let mut character = 0_u32;
        let mut found_binding = false;
        for token in data.as_chunks::<5>().0 {
            let delta_line = token[0].as_u64().unwrap() as u32;
            let delta_start = token[1].as_u64().unwrap() as u32;
            if delta_line == 0 {
                character += delta_start;
            } else {
                line += delta_line;
                character = delta_start;
            }
            if line == binding_position.line && character == binding_position.character {
                assert_eq!(token[2], "$payload".encode_utf16().count());
                assert_eq!(token[3], 0);
                found_binding = true;
            }
        }
        assert!(
            found_binding,
            "payload binding semantic token was not published"
        );
    }

    #[test]
    fn guarded_consuming_match_lsp_ranges_are_utf16_safe() {
        let uri = "file:///guarded-take.doria";
        let text = r#"class Document
{
    function __construct(string $name) {}
    function isReady(): bool { return true; }
}
enum LoadResult { case Loaded(Document $document); case Missing; }
function main(): void
{
    LoadResult $result = LoadResult::Loaded(new Document("ready"));
    Document $selected = match (take $result) {
        /* 😀 */ LoadResult::Loaded($document) if $document->isReady() => $document,
        LoadResult::Loaded($document) => $document,
        LoadResult::Missing => new Document("fallback"),
    };
    let $emoji = "😀"; LoadResult $again = $result;
}"#;
        let diagnostics = diagnostics_for_document(uri, text);
        let moved = diagnostics
            .iter()
            .find(|diagnostic| diagnostic["code"] == "E0470")
            .unwrap_or_else(|| panic!("missing consuming-match move diagnostic: {diagnostics:#?}"));
        let moved_offset = text.rfind("$result;").expect("moved source use");
        let moved_position = byte_offset_to_position(text, moved_offset);
        assert_eq!(moved["range"]["start"]["line"], moved_position.line);
        assert_eq!(
            moved["range"]["start"]["character"], moved_position.character,
            "moved-source diagnostics must use UTF-16 columns"
        );
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, text.to_string(), Some(1)),
        );

        let match_offset = text.find("match (take").expect("consuming match");
        let binding_offset = text[match_offset..]
            .find("LoadResult::Loaded($document)")
            .map(|offset| match_offset + offset + "LoadResult::Loaded(".len())
            .expect("payload binding");
        let guard_offset = text[binding_offset + 1..]
            .find("$document")
            .map(|offset| binding_offset + 1 + offset)
            .expect("guard binding reference");
        let binding_position = byte_offset_to_position(text, binding_offset);
        let line_start = text[..binding_offset]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        assert_ne!(
            binding_position.character as usize,
            binding_offset - line_start,
            "fixture must distinguish UTF-16 columns from byte columns"
        );

        let params = json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": binding_position.line,
                "character": binding_position.character,
            }
        });
        let hover = server.hover(Some(&params)).expect("guarded binding hover");
        assert!(hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("owns the selected Move payload")));

        let references = server.references(Some(&params));
        assert_eq!(references.as_array().expect("references").len(), 3);
        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": byte_offset_to_position(text, guard_offset).line,
                "character": byte_offset_to_position(text, guard_offset).character,
            },
            "newName": "payload",
        })));
        let edits = rename["changes"][uri].as_array().expect("rename edits");
        assert_eq!(edits.len(), 3);
        assert!(edits.iter().all(|edit| edit["newText"] == "$payload"));

        let take_offset = text.find("take").expect("take keyword");
        let take_position = byte_offset_to_position(text, take_offset);
        let take_hover = server
            .hover(Some(&json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": take_position.line,
                    "character": take_position.character,
                }
            })))
            .expect("match take hover");
        assert!(take_hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("whole Move value")));

        let tokens = server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri },
        })));
        let data = tokens["data"].as_array().expect("semantic tokens");
        let mut line = 0_u32;
        let mut character = 0_u32;
        let mut found = false;
        for token in data.as_chunks::<5>().0 {
            let delta_line = token[0].as_u64().unwrap() as u32;
            let delta_start = token[1].as_u64().unwrap() as u32;
            if delta_line == 0 {
                character += delta_start;
            } else {
                line += delta_line;
                character = delta_start;
            }
            if line == binding_position.line && character == binding_position.character {
                assert_eq!(token[2], "$document".encode_utf16().count());
                assert_eq!(token[3], 0);
                found = true;
            }
        }
        assert!(
            found,
            "guarded payload binding semantic token was not published"
        );
    }

    #[test]
    fn initialize_advertises_the_semantic_token_legend() {
        let initialize = initialize_result();
        assert_eq!(initialize["capabilities"]["definitionProvider"], true);
        let provider = &initialize["capabilities"]["semanticTokensProvider"];
        assert_eq!(provider["full"], true);
        assert_eq!(
            provider["legend"]["tokenTypes"],
            json!([
                "variable",
                "type",
                "enumMember",
                "function",
                "keyword",
                "namespace",
                "string"
            ])
        );
        assert_eq!(provider["legend"]["tokenModifiers"], json!(["declaration"]));
    }

    #[test]
    fn rename_preserves_plain_symbol_spelling_for_classes_functions_and_methods() {
        let uri = "file:///rename.doria";
        let text = r#"class Widget
{
    function render(): void {}
}

function invoke(Widget $widget): void
{
    $widget->render();
}

function main(): void
{
    let $widget = new Widget();
    invoke($widget);
}
"#;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, text.to_string(), Some(1)),
        );

        for (offset, replacement, expected_edits) in [
            (text.find("Widget").unwrap(), "Replacement", 3),
            (text.find("invoke").unwrap(), "dispatch", 2),
            (text.find("render").unwrap(), "display", 2),
        ] {
            let position = byte_offset_to_position(text, offset);
            let rename = server.rename(Some(&json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": position.line,
                    "character": position.character,
                },
                "newName": replacement,
            })));
            let edits = rename["changes"][uri].as_array().unwrap();
            assert_eq!(edits.len(), expected_edits);
            assert!(edits.iter().all(|edit| edit["newText"] == replacement));
        }
    }

    #[test]
    fn checked_error_protocol_features_preserve_utf16_ranges_and_source_order() {
        let uri = "file:///checked-errors.doria";
        let text = r#"class Failure implements Error
{
    function __construct(string $message) {}
}

class Service
{
    function __construct(int $id) throws Failure {}
    function load(int $id, string $path): string throws Failure { return $path; }
    static function fetch(string $path): string throws Failure { return $path; }
}

function lookup(int $id, string $path): string throws Failure
{
    return $path;
}

function fail(take Failure $failure): void throws Failure
{
    echo "😀"; throw $failure;
}

function main(): void
{
    try {
        let $service = new Service(1);
        lookup(2, "free");
        $service->load(3, "method");
        Service::fetch("static");
        fail(new Failure("failure"));
    } catch (/* 😀 */ Failure $caught) {
        echo $caught->message;
    }
}

function relay(take Failure $failure): void throws Failure
{
    try {
        throw $failure;
    } catch (/* 😀 */ Failure $relayError) {
        echo "😀"; throw $relayError;
    } /* 😀 */ finally {
        echo "done";
    }
}
"#;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, text.to_string(), Some(1)),
        );

        let params_at = |offset: usize| {
            let position = byte_offset_to_position(text, offset);
            json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": position.line,
                    "character": position.character,
                },
            })
        };

        let catch_binding = text.find("$caught").expect("catch binding");
        let binding_position = byte_offset_to_position(text, catch_binding);
        let line_start = text[..catch_binding]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        assert_ne!(
            binding_position.character as usize,
            catch_binding - line_start,
            "fixture must distinguish UTF-16 columns from byte columns"
        );

        let hover = server
            .hover(Some(&params_at(catch_binding)))
            .expect("catch binding hover");
        assert!(hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("Readonly owned")));
        assert_eq!(
            hover["range"]["start"]["character"],
            binding_position.character
        );

        let references = server.references(Some(&json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": binding_position.line,
                "character": binding_position.character,
            },
            "context": { "includeDeclaration": true },
        })));
        assert_eq!(references.as_array().map(Vec::len), Some(2));

        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": binding_position.line,
                "character": binding_position.character,
            },
            "newName": "handled",
        })));
        let edits = rename["changes"][uri]
            .as_array()
            .expect("catch rename edits");
        assert_eq!(edits.len(), 2);
        assert!(edits.iter().all(|edit| edit["newText"] == "$handled"));
        assert_eq!(
            edits[0]["range"]["start"]["character"],
            binding_position.character
        );

        let signatures = [
            (
                "new Service(1)",
                "1",
                "function Service::__construct(int $id) throws Failure",
                0,
            ),
            (
                "lookup(2, \"free\")",
                "\"free\"",
                "function lookup(int $id, string $path): string throws Failure",
                1,
            ),
            (
                "$service->load(3, \"method\")",
                "\"method\"",
                "function Service::load(int $id, string $path): string throws Failure",
                1,
            ),
            (
                "Service::fetch(\"static\")",
                "\"static\"",
                "static function Service::fetch(string $path): string throws Failure",
                0,
            ),
        ];
        for (call, argument, expected, active_parameter) in signatures {
            let call_start = text
                .find(call)
                .unwrap_or_else(|| panic!("missing `{call}`"));
            let offset = call_start + call.find(argument).expect("argument in call");
            let signature = server.signature_help(Some(&params_at(offset)));
            assert_eq!(signature["signatures"][0]["label"], expected);
            assert_eq!(signature["activeParameter"], active_parameter);
        }

        let throw_offset = text.find("throw $failure").expect("throw statement");
        let throw_hover = server
            .hover(Some(&params_at(throw_offset)))
            .expect("throw hover");
        assert!(throw_hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("Transfers ownership")));

        for (needle, expected_text) in [
            ("throw $relayError", "Transfers ownership"),
            ("finally {", "Runs once"),
        ] {
            let offset = text.rfind(needle).expect("checked-error keyword");
            let position = byte_offset_to_position(text, offset);
            let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
            assert_ne!(
                position.character as usize,
                offset - line_start,
                "fixture must distinguish UTF-16 columns before `{needle}`"
            );
            let hover = server
                .hover(Some(&params_at(offset)))
                .unwrap_or_else(|| panic!("missing hover for `{needle}`"));
            assert_eq!(hover["range"]["start"]["line"], position.line);
            assert_eq!(hover["range"]["start"]["character"], position.character);
            assert!(hover["contents"]["value"]
                .as_str()
                .is_some_and(|value| value.contains(expected_text)));
        }

        let semantic = server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri },
        })));
        let data = semantic["data"].as_array().expect("semantic token data");
        let mut line = 0_u64;
        let mut character = 0_u64;
        let mut found_binding = false;
        for token in data.as_chunks::<5>().0 {
            let delta_line = token[0].as_u64().unwrap();
            let delta_start = token[1].as_u64().unwrap();
            line += delta_line;
            character = if delta_line == 0 {
                character + delta_start
            } else {
                delta_start
            };
            if line == binding_position.line as u64
                && character == binding_position.character as u64
            {
                assert_eq!(token[2], "$caught".encode_utf16().count());
                assert_eq!(token[3], 0);
                found_binding = true;
            }
        }
        assert!(found_binding, "catch binding needs a UTF-16 semantic token");

        let throws_offset = text.find("throws Failure").expect("throws keyword");
        let throws_params = params_at(throws_offset);
        let throws_hover = server
            .hover(Some(&throws_params))
            .expect("throws keyword hover");
        assert!(throws_hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("throws checked errors")));
        let mut rename_params = throws_params;
        rename_params["newName"] = json!("renamed");
        assert_eq!(server.rename(Some(&rename_params)), Value::Null);
    }

    #[test]
    fn signature_help_survives_incomplete_parenthesis_and_comma_triggers() {
        for (call, active_parameter) in [("lookup(", 0), ("lookup(1,", 1)] {
            let uri = format!("file:///incomplete-{active_parameter}.doria");
            let text = format!(
                "function lookup(int $id, string $name): void {{}}\nfunction main(): void {{\n    {call}\n}}"
            );
            let offset = text.rfind(call).expect("incomplete call") + call.len();
            let position = byte_offset_to_position(&text, offset);
            let mut server = Server::default();
            server
                .documents
                .insert(uri.clone(), Document::new(&uri, text, Some(1)));
            let signature = server.signature_help(Some(&json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": position.line,
                    "character": position.character,
                },
            })));
            assert_eq!(
                signature["signatures"][0]["label"],
                "function lookup(int $id, string $name): void"
            );
            assert_eq!(signature["activeParameter"], active_parameter);
        }
    }

    fn stage31_server(roots: &[&str]) -> Server {
        let mut server = Server::default();
        server.configure_workspace_roots(Some(&json!({
            "workspaceFolders": roots
                .iter()
                .map(|uri| json!({ "uri": uri, "name": uri }))
                .collect::<Vec<_>>(),
        })));
        server
    }

    fn open_stage31_document(server: &mut Server, uri: &str, source: &str) {
        let context = server.compilation_context(uri);
        server.documents.insert(
            uri.to_string(),
            Document::with_context(uri, source.to_string(), Some(1), context),
        );
        server.reanalyze_documents();
    }

    fn params_at(uri: &str, source: &str, offset: usize) -> Value {
        let position = byte_offset_to_position(source, offset);
        json!({
            "textDocument": { "uri": uri },
            "position": {
                "line": position.line,
                "character": position.character,
            },
        })
    }

    fn development_source_context(uri: &str) -> SourceSemanticContext {
        SourceSemanticContext {
            compilation: CompilationContext::standalone(uri),
            scope: doriac::build_plan::SourceScope::Development,
            origin: doriac::build_plan::SourceOrigin::Explicit,
            generated_for: None,
        }
    }

    fn development_server(uri: &str, source: &str) -> Server {
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::with_source_context(
                uri,
                source.to_string(),
                Some(1),
                development_source_context(uri),
            ),
        );
        server.rebuild_document_index();
        server
    }

    fn request_completion_labels(
        server: &Server,
        uri: &str,
        source: &str,
        offset: usize,
    ) -> HashSet<String> {
        server.completion(Some(&params_at(uri, source, offset)))["items"]
            .as_array()
            .expect("completion items")
            .iter()
            .filter_map(|item| item["label"].as_str().map(str::to_string))
            .collect()
    }

    fn semantic_token_records(value: &Value) -> Vec<(u32, u32, u32, u32, u32)> {
        let mut line = 0;
        let mut start = 0;
        let data = value["data"].as_array().expect("semantic token data");
        let (tokens, remainder) = data.as_slice().as_chunks::<5>();
        assert!(remainder.is_empty(), "incomplete semantic token record");
        tokens
            .iter()
            .map(|token| {
                let delta_line = token[0].as_u64().expect("delta line") as u32;
                let delta_start = token[1].as_u64().expect("delta start") as u32;
                line += delta_line;
                start = if delta_line == 0 {
                    start + delta_start
                } else {
                    delta_start
                };
                (
                    line,
                    start,
                    token[2].as_u64().expect("length") as u32,
                    token[3].as_u64().expect("token type") as u32,
                    token[4].as_u64().expect("token modifiers") as u32,
                )
            })
            .collect()
    }

    fn code_action_params_at(uri: &str, source: &str, offset: usize) -> Value {
        let position = params_at(uri, source, offset)["position"].clone();
        json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": position,
                "end": position,
            },
            "context": { "diagnostics": [] },
        })
    }

    #[test]
    fn unresolved_calls_preserve_compiler_error_severity() {
        let source = r#"class Application
{
    function run(): void
    {
        $this->start();
    }
}

function main(): void
{
    launch();
}
"#;
        let diagnostics = diagnostics_for_document("file:///missing-callables.doria", source);
        for code in ["E0304", "E0309"] {
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| diagnostic["code"] == code)
                .unwrap_or_else(|| panic!("missing {code}: {diagnostics:#?}"));
            assert_eq!(diagnostic["severity"], 1);
        }
        let compiler = doriac::check_source("missing-callables.doria", source)
            .expect_err("unresolved calls remain compiler errors");
        assert!(compiler.iter().any(|diagnostic| {
            diagnostic.code == "E0304" && diagnostic.severity == DiagnosticSeverity::Error
        }));
        assert!(compiler.iter().any(|diagnostic| {
            diagnostic.code == "E0309" && diagnostic.severity == DiagnosticSeverity::Error
        }));
    }

    #[test]
    fn missing_callable_actions_generate_typed_function_and_method_stubs() {
        let uri = "file:///workspace/app.doria";
        let source = r#"class Application
{
    function run(string $name): void
    {
        $this->start($name, retries: 2);
    }
}

function main(): void
{
    launch("Doria");
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let method_actions = server.code_actions(Some(&code_action_params_at(
            uri,
            source,
            source.find("start").unwrap(),
        )));
        let method = method_actions
            .as_array()
            .and_then(|actions| {
                actions
                    .iter()
                    .find(|action| action["title"] == "Generate method `start`")
            })
            .unwrap_or_else(|| panic!("missing method action: {method_actions:#?}"));
        assert_eq!(method["kind"], "refactor.rewrite");
        assert!(method.get("diagnostics").is_none());
        assert!(method.get("isPreferred").is_none());
        let method_text = method["edit"]["changes"][uri][0]["newText"]
            .as_str()
            .expect("generated method text");
        assert!(
            method_text.contains("function start(string $name, int $retries): void"),
            "{method_text:?}"
        );
        assert!(method_text.contains("\n    {\n    }\n"), "{method_text:?}");

        let function_actions = server.code_actions(Some(&code_action_params_at(
            uri,
            source,
            source.find("launch").unwrap(),
        )));
        let function = function_actions
            .as_array()
            .and_then(|actions| {
                actions
                    .iter()
                    .find(|action| action["title"] == "Generate function `launch`")
            })
            .unwrap_or_else(|| panic!("missing function action: {function_actions:#?}"));
        assert_eq!(function["kind"], "refactor.rewrite");
        assert!(function.get("diagnostics").is_none());
        assert!(function.get("isPreferred").is_none());
        let function_text = function["edit"]["changes"][uri][0]["newText"]
            .as_str()
            .expect("generated function text");
        assert!(function_text.contains("function launch(string $arg1): void"));
    }

    #[test]
    fn missing_method_action_edits_the_open_declaring_class() {
        let worker_uri = "file:///workspace/Worker.doria";
        let app_uri = "file:///workspace/app.doria";
        let worker = "namespace Acme\\Model;\nclass Worker\n{\n}\n";
        let app = r#"namespace Acme\App;
use Acme\Model\Worker as Runner;

function main(): void
{
    let $worker = new Runner();
    $worker->process(42);
    Runner::reset();
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, worker_uri, worker);
        open_stage31_document(&mut server, app_uri, app);

        for (name, expected) in [
            ("process", "function process(int $arg1): void"),
            ("reset", "static function reset(): void"),
        ] {
            let actions = server.code_actions(Some(&code_action_params_at(
                app_uri,
                app,
                app.find(name).unwrap(),
            )));
            let action = actions
                .as_array()
                .and_then(|actions| {
                    actions
                        .iter()
                        .find(|action| action["title"] == format!("Generate method `{name}`"))
                })
                .unwrap_or_else(|| panic!("missing {name} action: {actions:#?}"));
            assert!(action["edit"]["changes"].get(app_uri).is_none());
            let generated = action["edit"]["changes"][worker_uri][0]["newText"]
                .as_str()
                .expect("generated method text");
            assert!(generated.contains(expected), "{generated:?}");
        }
    }

    #[test]
    fn expression_call_generation_uses_a_valid_conservative_return() {
        let uri = "file:///workspace/value.doria";
        let source = "function main(): void\n{\n    let $value = calculate(1);\n}\n";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let actions = server.code_actions(Some(&code_action_params_at(
            uri,
            source,
            source.find("calculate").unwrap(),
        )));
        let action = actions
            .as_array()
            .and_then(|actions| {
                actions
                    .iter()
                    .find(|action| action["title"] == "Generate function `calculate`")
            })
            .unwrap_or_else(|| panic!("missing function action: {actions:#?}"));
        let edit = &action["edit"]["changes"][uri][0];
        let start = position_to_byte_offset(
            source,
            edit["range"]["start"]["line"].as_u64().unwrap() as u32,
            edit["range"]["start"]["character"].as_u64().unwrap() as u32,
        );
        let end = position_to_byte_offset(
            source,
            edit["range"]["end"]["line"].as_u64().unwrap() as u32,
            edit["range"]["end"]["character"].as_u64().unwrap() as u32,
        );
        let mut generated = source.to_string();
        generated.replace_range(start..end, edit["newText"].as_str().unwrap());
        assert!(generated.contains("function calculate(int $arg1): mixed"));
        assert!(generated.contains("return null;"));
        doriac::check_source("value.doria", &generated)
            .unwrap_or_else(|diagnostics| panic!("generated source must check: {diagnostics:#?}"));
    }

    fn apply_workspace_edits(source: &str, action: &Value, uri: &str) -> String {
        let mut edits = action["edit"]["changes"][uri]
            .as_array()
            .expect("workspace edits")
            .iter()
            .map(|edit| {
                let range = &edit["range"];
                let start = position_to_byte_offset(
                    source,
                    range["start"]["line"].as_u64().unwrap() as u32,
                    range["start"]["character"].as_u64().unwrap() as u32,
                );
                let end = position_to_byte_offset(
                    source,
                    range["end"]["line"].as_u64().unwrap() as u32,
                    range["end"]["character"].as_u64().unwrap() as u32,
                );
                (start, end, edit["newText"].as_str().unwrap().to_string())
            })
            .collect::<Vec<_>>();
        edits.sort_by_key(|(start, end, _)| std::cmp::Reverse((*start, *end)));

        let mut result = source.to_string();
        for (start, end, replacement) in edits {
            result.replace_range(start..end, &replacement);
        }
        result
    }

    #[test]
    fn import_code_action_shortens_qualified_names_and_groups_sorted_imports() {
        let uri = "file:///workspace/app.doria";
        let source = r#"namespace App\Core;

use Vendor\zeta;
use Vendor\Zebra;

function run(Vendor\Render\WindowStyles $styles, Zebra $z): void
{
    zeta();
}
"#;
        let offset = source.find("Vendor\\Render\\WindowStyles").unwrap() + 8;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );

        let actions = server.code_actions(Some(&code_action_params_at(uri, source, offset)));
        let action = actions
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["title"] == "Use import for Vendor\\Render\\WindowStyles")
            .expect("qualified type import action");
        let updated = apply_workspace_edits(source, action, uri);

        assert_eq!(
            updated,
            r#"namespace App\Core;

use Vendor\Render\WindowStyles;
use Vendor\Zebra;

use Vendor\zeta;

function run(WindowStyles $styles, Zebra $z): void
{
    zeta();
}
"#
        );
    }

    #[test]
    fn import_code_action_reuses_an_existing_alias_without_duplicating_it() {
        let uri = "file:///workspace/app.doria";
        let source = "namespace App;\n\nuse Vendor\\Render\\WindowStyles as Styles;\n\nfunction run(Vendor\\Render\\WindowStyles $styles): void {}\n";
        let offset = source.rfind("Vendor\\Render\\WindowStyles").unwrap() + 8;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );

        let actions = server.code_actions(Some(&code_action_params_at(uri, source, offset)));
        let action = actions
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["title"] == "Use import for Vendor\\Render\\WindowStyles")
            .expect("existing alias action");
        let updated = apply_workspace_edits(source, action, uri);

        assert_eq!(
            updated.matches("use Vendor\\Render\\WindowStyles").count(),
            1
        );
        assert!(updated.contains("function run(Styles $styles): void"));
    }

    #[test]
    fn import_code_action_resolves_short_names_from_compiler_workspace_symbols() {
        let declaration_uri = "file:///workspace/src/Rendering/WindowStyles.doria";
        let consumer_uri = "file:///workspace/src/Core/Application.doria";
        let declaration = "namespace Doria\\Tui\\Rendering;\nclass WindowStyles {}\n";
        let consumer = "namespace Doria\\Tui\\Core;\n\nclass Application\n{\n    function loadStyle(WindowStyles $styles): void {}\n}\n";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, declaration_uri, declaration);
        open_stage31_document(&mut server, consumer_uri, consumer);

        let offset = consumer.find("WindowStyles").unwrap() + 3;

        let actions =
            server.code_actions(Some(&code_action_params_at(consumer_uri, consumer, offset)));
        let action = actions
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["title"] == "Use import for Doria\\Tui\\Rendering\\WindowStyles")
            .expect("short-name workspace import action");
        let updated = apply_workspace_edits(consumer, action, consumer_uri);

        assert!(updated.contains("use Doria\\Tui\\Rendering\\WindowStyles;"));
        assert_eq!(updated.matches("WindowStyles $styles").count(), 1);
    }

    #[test]
    fn import_code_action_exposes_ambiguous_short_names_as_explicit_choices() {
        let consumer_uri = "file:///workspace/src/App.doria";
        let consumer = "namespace App;\nfunction render(Widget $widget): void {}\n";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(
            &mut server,
            "file:///workspace/src/First.doria",
            "namespace First; class Widget {}",
        );
        open_stage31_document(
            &mut server,
            "file:///workspace/src/Second.doria",
            "namespace Second; class Widget {}",
        );
        open_stage31_document(&mut server, consumer_uri, consumer);
        let offset = consumer.find("Widget").unwrap() + 2;

        let actions =
            server.code_actions(Some(&code_action_params_at(consumer_uri, consumer, offset)));
        let titles = actions
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|action| action["title"].as_str())
            .filter(|title| title.starts_with("Use import for "))
            .collect::<Vec<_>>();
        assert_eq!(
            titles,
            vec![
                "Use import for First\\Widget",
                "Use import for Second\\Widget"
            ]
        );
    }

    #[test]
    fn import_code_action_declines_alias_collisions_and_interleaved_comments() {
        let collision_uri = "file:///workspace/collision.doria";
        let collision = "namespace App;\n\nuse Other\\WindowStyles;\n\nfunction run(Vendor\\WindowStyles $styles, WindowStyles $other): void {}\n";
        let collision_offset = collision.find("Vendor\\WindowStyles").unwrap() + 4;
        let mut server = Server::default();
        server.documents.insert(
            collision_uri.to_string(),
            Document::new(collision_uri, collision.to_string(), Some(1)),
        );
        let collision_actions = server.code_actions(Some(&code_action_params_at(
            collision_uri,
            collision,
            collision_offset,
        )));
        assert!(!collision_actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| { action["title"] == "Use import for Vendor\\WindowStyles" }));

        let comment_uri = "file:///workspace/comment.doria";
        let comment = "use Vendor\\Zebra;\n// Keep this grouping note.\nuse Vendor\\zeta;\n\nfunction run(Vendor\\WindowStyles $styles): void {}\n";
        let comment_offset = comment.find("Vendor\\WindowStyles").unwrap() + 4;
        server.documents.insert(
            comment_uri.to_string(),
            Document::new(comment_uri, comment.to_string(), Some(1)),
        );
        let comment_actions = server.code_actions(Some(&code_action_params_at(
            comment_uri,
            comment,
            comment_offset,
        )));
        assert!(!comment_actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| { action["title"] == "Use import for Vendor\\WindowStyles" }));
    }

    #[test]
    fn import_section_edit_preserves_crlf_line_endings() {
        let source = "namespace App;\r\n\r\nfunction run(): void {}\r\n";
        let edit =
            import_section_edit(source, "use Vendor\\Window;").expect("namespace import insertion");
        assert_eq!(edit.new_text, "\r\n\r\nuse Vendor\\Window;\r\n\r\n");
    }

    #[test]
    fn stage31_open_document_index_uses_canonical_compiler_identity() {
        let root = "file:///workspace";
        let declaration_uri = "file:///workspace/model.doria";
        let consumer_uri = "file:///workspace/app.doria";
        let declaration = "namespace Acme\\Model; class User {}";
        let consumer = r#"namespace Acme\App;
use Acme\Model\User as ModelUser;
function inspect(ModelUser $user): void {}
function main(): void { let $user = new ModelUser(); inspect($user); }
"#;
        let mut server = stage31_server(&[root]);
        open_stage31_document(&mut server, declaration_uri, declaration);
        open_stage31_document(&mut server, consumer_uri, consumer);

        let declaration_offset = declaration.find("User").unwrap();
        let references = server.references(Some(&json!({
            "textDocument": { "uri": declaration_uri },
            "position": params_at(declaration_uri, declaration, declaration_offset)["position"].clone(),
            "context": { "includeDeclaration": true },
        })));
        let locations = references.as_array().expect("cross-document references");
        assert_eq!(locations.len(), 4, "{locations:#?}");
        assert!(locations
            .iter()
            .any(|location| location["uri"] == consumer_uri));

        let alias_use = consumer.rfind("ModelUser").unwrap();
        let alias_declaration = consumer.find("ModelUser").unwrap();
        let alias_definition =
            server.definition(Some(&params_at(consumer_uri, consumer, alias_use)));
        assert_eq!(alias_definition["uri"], consumer_uri);
        let alias_definition_start = &alias_definition["range"]["start"];
        assert_eq!(
            position_to_byte_offset(
                consumer,
                alias_definition_start["line"].as_u64().unwrap() as u32,
                alias_definition_start["character"].as_u64().unwrap() as u32,
            ),
            alias_declaration,
        );
        let canonical_definition =
            server.definition(Some(&params_at(consumer_uri, consumer, alias_declaration)));
        assert_eq!(canonical_definition["uri"], declaration_uri);

        let hover = server
            .hover(Some(&params_at(consumer_uri, consumer, alias_use)))
            .expect("import alias hover");
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("Class `Acme\\Model\\User`"));
        assert!(markdown.contains("Imported As `ModelUser`"));

        let alias_rename = server.rename(Some(&json!({
            "textDocument": { "uri": consumer_uri },
            "position": params_at(consumer_uri, consumer, alias_declaration)["position"].clone(),
            "newName": "Person",
        })));
        let alias_edits = alias_rename["changes"][consumer_uri]
            .as_array()
            .expect("alias-local rename");
        assert_eq!(alias_edits.len(), 3);
        assert!(alias_edits.iter().all(|edit| edit["newText"] == "Person"));
        assert!(alias_rename["changes"].get(declaration_uri).is_none());

        let canonical_rename = server.rename(Some(&json!({
            "textDocument": { "uri": declaration_uri },
            "position": params_at(declaration_uri, declaration, declaration_offset)["position"].clone(),
            "newName": "Account",
        })));
        assert_eq!(
            canonical_rename["changes"][declaration_uri]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        let import_edits = canonical_rename["changes"][consumer_uri]
            .as_array()
            .expect("canonical import-target edit");
        assert_eq!(import_edits.len(), 1);
        assert_eq!(import_edits[0]["newText"], "Acme\\Model\\Account");
    }

    #[test]
    fn stage31_index_augments_semantic_function_hover_without_replacing_it() {
        let uri = "file:///workspace/app.doria";
        let source = r#"namespace Acme;
/** Returns the supplied value. */
function inspect(int $value): int { return $value; }
function main(): void { inspect(42); }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let call = source.find("inspect").unwrap();
        let hover = server
            .hover(Some(&params_at(uri, source, call)))
            .expect("indexed function hover");
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("function inspect(int $value): int"));
        assert!(markdown.contains("Returns the supplied value."));
        assert!(markdown.contains("Function `Acme\\inspect`"));
    }

    #[test]
    fn stage31_internal_declaration_hover_preserves_access_and_signature() {
        let uri = "file:///workspace/app.doria";
        let source = r#"namespace Acme;
internal function helper(int $value): int { return $value; }
function main(): void { echo helper(31); }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let hover = server
            .hover(Some(&params_at(
                uri,
                source,
                source.find("helper").unwrap(),
            )))
            .expect("internal declaration hover");
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("internal function helper(int $value): int"));
        assert!(markdown.contains("Function `Acme\\helper`"));
    }

    #[test]
    fn independent_open_programs_isolate_diagnostics_navigation_and_rename() {
        for namespace in ["", "namespace Examples;"] {
            let first_uri = "file:///workspace/first.doria";
            let second_uri = "file:///workspace/second.doria";
            let source = format!(
                "{namespace}\nclass Name {{ function name(): string {{ return \"ready\"; }} }}\nfunction main(): void {{ let $name = new Name(); echo $name->name(); }}"
            );
            let mut server = stage31_server(&["file:///workspace"]);
            for uri in [second_uri, first_uri] {
                open_stage31_document(&mut server, uri, &source);
            }
            for uri in [first_uri, second_uri] {
                assert!(
                    server.documents[uri].analysis.diagnostics().is_empty(),
                    "{uri}: {:?}",
                    server.documents[uri].analysis.diagnostics()
                );
                let call = source.rfind("name()").unwrap();
                let definition = server.definition(Some(&params_at(uri, &source, call)));
                assert_eq!(definition["uri"], uri, "{definition}");
                let declaration = source.find("Name {").unwrap();
                let params = params_at(uri, &source, declaration);
                let references = server.references(Some(&params));
                assert_eq!(references.as_array().unwrap().len(), 2, "{references}");
                assert!(references
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["uri"] == uri));
                let mut rename = params;
                rename["newName"] = json!("Label");
                let edit = server.rename(Some(&rename));
                assert_eq!(edit["changes"].as_object().unwrap().len(), 1, "{edit}");
                assert_eq!(edit["changes"][uri].as_array().unwrap().len(), 2, "{edit}");
            }

            let invalid = format!("{source}\nclass Name {{}}");
            let mut output = Vec::new();
            server
                .did_change(
                    Some(&json!({
                        "textDocument": { "uri": first_uri, "version": 2 },
                        "contentChanges": [{ "text": invalid }],
                    })),
                    &mut output,
                )
                .unwrap();
            assert!(!server.documents[first_uri]
                .analysis
                .diagnostics()
                .is_empty());
            assert!(server.documents[second_uri]
                .analysis
                .diagnostics()
                .is_empty());
            server
                .did_close(
                    Some(&json!({
                        "textDocument": { "uri": first_uri },
                    })),
                    &mut output,
                )
                .unwrap();
            assert!(server.documents[second_uri]
                .analysis
                .diagnostics()
                .is_empty());
        }
    }

    #[test]
    fn standalone_programs_do_not_disrupt_cross_file_imports_or_includes() {
        for include in ["", "include \"model.doria\";"] {
            let model_uri = "file:///workspace/model.doria";
            let consumer_uri = "file:///workspace/app.doria";
            let other_uri = "file:///workspace/example.doria";
            let model = "namespace Shared; class Model {}";
            let consumer = format!(
                "namespace App; {include} use Shared\\Model; function main(): void {{ let $model = new Model(); }}"
            );
            let other = "namespace App; class Model {} function main(): void {}";
            let mut server = stage31_server(&["file:///workspace"]);
            open_stage31_document(&mut server, other_uri, other);
            open_stage31_document(&mut server, model_uri, model);
            open_stage31_document(&mut server, consumer_uri, &consumer);
            server.reanalyze_documents();
            for uri in [model_uri, consumer_uri, other_uri] {
                assert!(
                    server.documents[uri].analysis.diagnostics().is_empty(),
                    "{uri}: {:?}",
                    server.documents[uri].analysis.diagnostics()
                );
            }
            let reference = consumer.find("Shared\\Model").unwrap();
            let definition =
                server.definition(Some(&params_at(consumer_uri, &consumer, reference)));
            assert_eq!(definition["uri"], model_uri, "{definition}");
        }
    }

    #[test]
    fn stage35_completion_recovery_keeps_standalone_examples_isolated() {
        let first_uri = "file:///workspace/first.doria";
        let second_uri = "file:///workspace/second.doria";
        let first = "class Name { static function first(): int { return 1; } } function main(): void { echo Name::first(); }";
        let second = "class Name { static function second(): int { return 2; } } function main(): void { echo Name::second(); }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, first_uri, first);
        open_stage31_document(&mut server, second_uri, second);
        let source = first.replace("Name::first()", "Name::");
        server
            .did_change(
                Some(&json!({
                    "textDocument": { "uri": first_uri, "version": 2 },
                    "contentChanges": [{ "text": source }],
                })),
                &mut Vec::new(),
            )
            .unwrap();
        let labels = request_completion_labels(
            &server,
            first_uri,
            &source,
            source.find("Name::").unwrap() + "Name::".len(),
        );
        assert!(labels.contains("first"), "{labels:?}");
        assert!(!labels.contains("second"), "{labels:?}");
        assert!(server.documents[second_uri]
            .analysis
            .diagnostics()
            .is_empty());
    }

    #[test]
    fn stage35_interface_examples_do_not_share_an_entrypoint_or_declarations() {
        let first_uri = "file:///workspace/branch-results.doria";
        let second_uri = "file:///workspace/views.doria";
        let first = r#"interface Named { function name(): string; }
class Name implements Named {
    function __construct(string $text) {}
    function name(): string { return $this->text; }
    function __destruct() { try { echo "drop {$this->text};"; } catch (Error $error) {} }
}
function choose(bool $first): Named {
    return match ($first) { true => new Name("match"), false => new Name("wrong") };
}
function chooseWhen(bool $first): Named {
    return when ($first): Named { return new Name("when"); } else { return new Name("wrong"); };
}
function main(): void {
    ?Named $empty = null;
    Named $fallback = $empty ?? new Name("fallback");
    Named $matched = choose(true);
    Named $branched = chooseWhen(true);
    echo $fallback->name() . ";";
    echo $matched->name() . ";";
    echo $branched->name() . ";";
}
"#;
        let second = "class Name { function __construct(string $text) {} } function main(): void { let $name = new Name(\"view\"); echo $name->text; }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, first_uri, first);
        open_stage31_document(&mut server, second_uri, second);
        for uri in [first_uri, second_uri] {
            assert!(
                server.documents[uri].analysis.diagnostics().is_empty(),
                "{uri}: {:?}",
                server.documents[uri].analysis.diagnostics()
            );
        }
    }

    #[test]
    fn stage31_index_isolates_namespaces_workspace_roots_and_local_bindings() {
        let mut server = stage31_server(&["file:///one", "file:///two"]);
        let first_uri = "file:///one/first.doria";
        let second_uri = "file:///one/second.doria";
        let other_root_uri = "file:///two/first.doria";
        let first = "namespace First; class User {}";
        let second = "namespace Second; class User {}";
        let other_root = "namespace First; class User {}";
        open_stage31_document(&mut server, first_uri, first);
        open_stage31_document(&mut server, second_uri, second);
        open_stage31_document(&mut server, other_root_uri, other_root);

        for (uri, source) in [
            (first_uri, first),
            (second_uri, second),
            (other_root_uri, other_root),
        ] {
            let offset = source.find("User").unwrap();
            let references = server.references(Some(&params_at(uri, source, offset)));
            assert_eq!(references.as_array().map(Vec::len), Some(1));
            assert_eq!(references[0]["uri"], uri);
        }

        let local_uri = "file:///one/local.doria";
        let local = r#"namespace First;
class Value {}
function main(): void { let $Value = 1; echo $Value; let $item = new Value(); }
"#;
        open_stage31_document(&mut server, local_uri, local);
        let local_offset = local.find("$Value").unwrap();
        let local_references = server.references(Some(&params_at(local_uri, local, local_offset)));
        assert_eq!(local_references.as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn stage31_index_tracks_classes_functions_and_constants_by_canonical_identity() {
        let declarations_uri = "file:///workspace/support.doria";
        let consumer_uri = "file:///workspace/app.doria";
        let declarations = r#"namespace Acme\Support;
class Formatter {}
function formatName(): void {}
const int VERSION = 31;
"#;
        let consumer = r#"namespace Acme\App;
function main(): void {
    let $formatter = new Acme\Support\Formatter();
    Acme\Support\formatName();
    echo Acme\Support\VERSION;
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, declarations_uri, declarations);
        open_stage31_document(&mut server, consumer_uri, consumer);

        for name in ["Formatter", "formatName", "VERSION"] {
            let declaration = declarations.find(name).unwrap();
            let references = server.references(Some(&params_at(
                declarations_uri,
                declarations,
                declaration,
            )));
            let locations = references.as_array().expect("global references");
            assert_eq!(locations.len(), 2, "{name}: {locations:#?}");
            assert!(locations
                .iter()
                .any(|location| location["uri"] == consumer_uri));
        }
    }

    #[test]
    fn stage31_workspace_context_uses_the_longest_root_and_never_the_namespace() {
        let mut server = stage31_server(&["file:///workspace", "file:///workspace/vendor"]);
        let nested_uri = "file:///workspace/vendor/model.doria";
        let outside_uri = "file:///outside/model.doria";
        open_stage31_document(&mut server, nested_uri, "namespace Same; class Model {}");
        open_stage31_document(&mut server, outside_uri, "namespace Same; class Model {}");

        assert_eq!(
            server.documents[nested_uri]
                .analysis
                .compilation_context()
                .package,
            PackageIdentity::Named(tooling_package_name(
                "workspace",
                "file:///workspace/vendor"
            ))
        );
        assert_eq!(
            server.documents[outside_uri]
                .analysis
                .compilation_context()
                .package,
            PackageIdentity::Named(tooling_package_name("standalone", outside_uri))
        );

        let nested_name = server.documents[nested_uri]
            .analysis
            .global_symbols()
            .declarations[0]
            .id
            .qualified_name
            .clone();
        let outside_name = server.documents[outside_uri]
            .analysis
            .global_symbols()
            .declarations[0]
            .id
            .qualified_name
            .clone();
        assert_eq!(nested_name, r"Same\Model");
        assert_eq!(outside_name, nested_name);
        assert_ne!(
            server.documents[nested_uri]
                .analysis
                .compilation_context()
                .package,
            server.documents[outside_uri]
                .analysis
                .compilation_context()
                .package
        );
    }

    #[test]
    fn stage31_rename_declines_ambiguous_and_implicit_alias_edits() {
        let root = "file:///workspace";
        let mut server = stage31_server(&[root]);
        let one_uri = "file:///workspace/one.doria";
        let two_uri = "file:///workspace/two.doria";
        let import_uri = "file:///workspace/import.doria";
        let declaration = "namespace Acme; class User {}";
        let implicit = "namespace App; use Acme\\User; function inspect(User $user): void {}";
        open_stage31_document(&mut server, one_uri, declaration);
        open_stage31_document(&mut server, import_uri, implicit);

        let declaration_offset = declaration.find("User").unwrap();
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": one_uri },
                "position": params_at(one_uri, declaration, declaration_offset)["position"].clone(),
                "newName": "Person",
            }))),
            Value::Null,
            "implicit alias preservation requires a nontrivial insertion"
        );
        let implicit_use = implicit.rfind("User").unwrap();
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": import_uri },
                "position": params_at(import_uri, implicit, implicit_use)["position"].clone(),
                "newName": "Person",
            }))),
            Value::Null,
            "rename from an implicit alias use must not produce a partial edit"
        );

        open_stage31_document(&mut server, two_uri, declaration);
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": one_uri },
                "position": params_at(one_uri, declaration, declaration_offset)["position"].clone(),
                "newName": "Person",
            }))),
            Value::Null,
            "duplicate canonical declarations must make rename unavailable"
        );
    }

    #[test]
    fn stage31_reindexing_removes_changed_and_closed_occurrences() {
        let uri = "file:///workspace/value.doria";
        let source = "namespace Acme; class Value {} function use(Value $value): void {}";
        let changed = "namespace Acme; class Value {} function use(int $value): void {}";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let declaration = source.find("Value").unwrap();
        assert_eq!(
            server
                .references(Some(&params_at(uri, source, declaration)))
                .as_array()
                .map(Vec::len),
            Some(2)
        );

        let mut output = Vec::new();
        server
            .did_change(
                Some(&json!({
                    "textDocument": { "uri": uri, "version": 2 },
                    "contentChanges": [{ "text": changed }],
                })),
                &mut output,
            )
            .unwrap();
        let changed_declaration = changed.find("Value").unwrap();
        assert_eq!(
            server
                .references(Some(&params_at(uri, changed, changed_declaration)))
                .as_array()
                .map(Vec::len),
            Some(1)
        );

        let saved = "namespace Acme; class Value {} function use(Value $value): void {}";
        server
            .did_save(
                Some(&json!({
                    "textDocument": { "uri": uri },
                    "text": saved,
                })),
                &mut output,
            )
            .unwrap();
        let saved_declaration = saved.find("Value").unwrap();
        assert_eq!(
            server
                .references(Some(&params_at(uri, saved, saved_declaration)))
                .as_array()
                .map(Vec::len),
            Some(2)
        );

        server
            .did_close(
                Some(&json!({ "textDocument": { "uri": uri } })),
                &mut output,
            )
            .unwrap();
        assert!(!server.documents.contains_key(uri));
        assert!(server.document_index.completions(uri).is_empty());
    }

    #[test]
    fn stage31_hover_completion_tokens_and_boundaries_remain_compiler_owned() {
        let uri = "file:///workspace/app.doria";
        let source = r#"namespace Acme\App;
use Other\Model\User as ExternalUser;
include "generated/routes.doria";
function local(): void { List<int> $values = []; }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let namespace = source.find("Acme").unwrap();
        let namespace_hover = server
            .hover(Some(&params_at(uri, source, namespace)))
            .expect("namespace hover");
        assert!(namespace_hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("Namespace `Acme\\App`")));

        let prelude = source.find("List").unwrap();
        let prelude_hover = server
            .hover(Some(&params_at(uri, source, prelude)))
            .expect("prelude hover");
        assert!(prelude_hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("Compiler-Known Type `List`")));

        let completion = server.completion(Some(&params_at(uri, source, source.len())));
        let labels = completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(labels.contains("ExternalUser"));
        assert!(labels.contains("local"));
        assert!(labels.contains("List"));

        let diagnostics = &server.documents[uri].analysis.diagnostics();
        assert!(diagnostics
            .iter()
            .all(|diagnostic| !matches!(diagnostic.code, "E0671" | "E0672")));
        assert!(diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.code.starts_with('P')));

        let semantic = server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri },
        })));
        let types = semantic["data"]
            .as_array()
            .unwrap()
            .as_chunks::<5>()
            .0
            .iter()
            .filter_map(|token| token[3].as_u64())
            .collect::<std::collections::HashSet<_>>();
        assert!(types.contains(&5), "namespace semantic token missing");
        assert!(types.contains(&6), "include-path string token missing");
    }

    #[test]
    fn stage31_cross_document_ranges_are_utf16_safe() {
        let declaration_uri = "file:///workspace/model.doria";
        let consumer_uri = "file:///workspace/use.doria";
        let declaration = "namespace Acme; class User {}";
        let consumer = "namespace App; use Acme\\User as Person; function use(): void { echo \"😀\"; let $user = new Person(); }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, declaration_uri, declaration);
        open_stage31_document(&mut server, consumer_uri, consumer);
        let expected =
            byte_offset_to_position(consumer, consumer.rfind("Person").unwrap()).character;
        assert_ne!(
            expected as usize,
            consumer.rfind("Person").unwrap(),
            "the emoji must make the UTF-16 column differ from the byte offset"
        );

        let alias_position = params_at(consumer_uri, consumer, consumer.rfind("Person").unwrap());
        let alias_references = server.references(Some(&alias_position));
        let runtime_use = alias_references
            .as_array()
            .unwrap()
            .iter()
            .find(|location| {
                location["range"]["start"]["character"].as_u64() == Some(expected as u64)
            })
            .expect("UTF-16 alias use range");
        assert_eq!(runtime_use["range"]["start"]["character"], expected);

        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": consumer_uri },
            "position": alias_position["position"].clone(),
            "newName": "Account",
        })));
        let runtime_edit = rename["changes"][consumer_uri]
            .as_array()
            .unwrap()
            .iter()
            .find(|edit| edit["range"]["start"]["character"].as_u64() == Some(expected as u64))
            .expect("UTF-16 alias rename edit");
        assert_eq!(runtime_edit["newText"], "Account");
    }

    #[test]
    fn stage31_slice2_graph_drives_cross_file_definition_and_global_kinds() {
        let root = "file:///workspace";
        let declarations_uri = "file:///workspace/domain.doria";
        let consumer_uri = "file:///workspace/app.doria";
        let declarations = r#"namespace Acme;
class User {}
enum State { case Ready; }
function makeUser(): User { return new User(); }
const int VERSION = 31;
"#;
        let consumer = r#"namespace Acme;
function acceptsUser(User $user): void {}
function inspect(): void {
    let $user = makeUser();
    State $state = State::Ready;
    echo VERSION;
    acceptsUser(1);
}
"#;
        let mut server = stage31_server(&[root]);
        open_stage31_document(&mut server, declarations_uri, declarations);
        open_stage31_document(&mut server, consumer_uri, consumer);

        assert!(server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .iter()
            .all(|diagnostic| diagnostic.code != "E0681"));
        assert!(server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "E0408"));
        for name in ["makeUser", "State", "VERSION"] {
            let offset = consumer.find(name).unwrap();
            let definition = server.definition(Some(&params_at(consumer_uri, consumer, offset)));
            assert_eq!(
                definition["uri"], declarations_uri,
                "{name}: {definition:#?}"
            );
        }
        let completion =
            server.completion(Some(&params_at(consumer_uri, consumer, consumer.len())));
        let labels = completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect::<std::collections::HashSet<_>>();
        for name in ["User", "State", "makeUser", "VERSION"] {
            assert!(
                labels.contains(name),
                "missing same-namespace completion {name}"
            );
        }
    }

    #[test]
    fn navigation_and_rename_follow_resolved_members_across_files() {
        let declarations_uri = "file:///workspace/domain.doria";
        let consumer_uri = "file:///workspace/app.doria";
        let declarations = r#"namespace Acme;
class Model
{
    int $identifier = 1;
    const int VERSION = 1;
    function render(): string { return "ready"; }
}
enum State { case Ready; }
"#;
        let consumer = r#"namespace Acme;
function inspect(Model $model): void
{
    echo $model->identifier;
    echo $model->render();
    echo Model::VERSION;
    State $state = State::Ready;
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, declarations_uri, declarations);
        open_stage31_document(&mut server, consumer_uri, consumer);
        assert!(server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .is_empty());

        for (name, declaration_name) in [
            ("identifier", "$identifier"),
            ("render", "render"),
            ("VERSION", "VERSION"),
            ("Ready", "Ready"),
        ] {
            let offset = consumer.find(name).unwrap();
            let definition = server.definition(Some(&params_at(consumer_uri, consumer, offset)));
            assert_eq!(
                definition["uri"], declarations_uri,
                "{name}: {definition:#?}"
            );
            let expected =
                byte_offset_to_position(declarations, declarations.find(declaration_name).unwrap());
            assert_eq!(definition["range"]["start"]["line"], expected.line);
            assert_eq!(
                definition["range"]["start"]["character"],
                expected.character
            );
        }

        let render = consumer.find("render").unwrap();
        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": consumer_uri },
            "position": params_at(consumer_uri, consumer, render)["position"].clone(),
            "newName": "display",
        })));
        assert_eq!(
            rename["changes"][declarations_uri].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(
            rename["changes"][consumer_uri].as_array().map(Vec::len),
            Some(1)
        );
        assert!(rename["changes"][declarations_uri]
            .as_array()
            .unwrap()
            .iter()
            .chain(rename["changes"][consumer_uri].as_array().unwrap())
            .all(|edit| edit["newText"] == "display"));
    }

    #[test]
    fn definition_falls_back_to_same_document_local_bindings() {
        let uri = "file:///workspace/local.doria";
        let source = r#"function main(): void
{
    int $value = 1;
    echo $value;
}
"#;
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        server.rebuild_document_index();

        let reference = source.rfind("$value").unwrap();
        let definition = server.definition(Some(&params_at(uri, source, reference)));
        let expected = byte_offset_to_position(source, source.find("$value").unwrap());
        assert_eq!(definition["uri"], uri);
        assert_eq!(definition["range"]["start"]["line"], expected.line);
        assert_eq!(
            definition["range"]["start"]["character"],
            expected.character
        );
    }

    #[test]
    fn stage31_slice2_duplicate_diagnostics_publish_once_with_related_source() {
        let first_uri = "file:///workspace/first.doria";
        let second_uri = "file:///workspace/second.doria";
        let first = "namespace Acme; /* 😀 */ class User {}";
        let second = "namespace Acme; class User {}";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, first_uri, first);
        open_stage31_document(&mut server, second_uri, second);

        let published = [first_uri, second_uri]
            .into_iter()
            .filter_map(|uri| {
                server.documents[uri]
                    .analysis
                    .diagnostics()
                    .iter()
                    .find(|diagnostic| diagnostic.code == "E0684")
                    .map(|diagnostic| (uri, diagnostic))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            published.len(),
            1,
            "a compiler diagnostic belongs only to its primary source"
        );
        let (primary_uri, duplicate) = published[0];
        let related_uri = if primary_uri == first_uri {
            second_uri
        } else {
            first_uri
        };
        let lsp = server.graph_diagnostic_to_lsp(primary_uri, duplicate);
        assert_eq!(lsp["code"], "E0684");
        assert!(lsp["relatedInformation"].as_array().is_some_and(|related| {
            related
                .iter()
                .any(|item| item["location"]["uri"] == related_uri)
        }));
        assert!(server.documents[related_uri]
            .analysis
            .diagnostics()
            .iter()
            .all(|diagnostic| diagnostic.code != "E0684"));

        let offset = first.rfind("User").unwrap();
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": first_uri },
                "position": params_at(first_uri, first, offset)["position"].clone(),
                "newName": "Account",
            }))),
            Value::Null
        );
    }

    #[test]
    fn byte_region_diagnostics_clear_after_source_edits() {
        let uri = "file:///byte-region.doria";
        let valid = r#"function inspect(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    {
        let $region = $bytes->getRegion(0, 2);
        echo $region[0];
    }
    $bytes[0] = 1;
}
"#;
        let invalid = valid.replace("echo $region[0];", "$bytes[0] = 1; echo $region[0];");
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, valid.to_string(), Some(1)),
        );
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        for (version, text, has_error) in [(2, invalid.as_str(), true), (3, valid, false)] {
            let mut output = Vec::new();
            server
                .did_change(
                    Some(&json!({
                        "textDocument": { "uri": uri, "version": version },
                        "contentChanges": [{ "text": text }],
                    })),
                    &mut output,
                )
                .unwrap();
            let diagnostics = server.documents[uri].analysis.diagnostics();
            assert_eq!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "E0763"),
                has_error,
                "{diagnostics:#?}"
            );
            if !has_error {
                assert!(diagnostics.is_empty(), "{diagnostics:#?}");
                assert!(String::from_utf8(output)
                    .unwrap()
                    .contains("\"diagnostics\":[]"));
            }
        }
    }

    #[test]
    fn nullable_byte_member_diagnostics_clear_after_null_safe_and_narrowing_edits() {
        let uri = "file:///nullable-byte-members.doria";
        for ty in [
            "Bytes",
            "Doria\\Std\\Io\\ByteRegion",
            "Doria\\Std\\Io\\WritableByteRegion",
        ] {
            let mut members = vec!["length", "getRegion(0, 0)"];
            if ty != "Doria\\Std\\Io\\ByteRegion" {
                members.push("getWritableRegion(0, 0)");
            }
            for member in members {
                let invalid = format!(
                    "function inspect(writable ?{ty} $value): void {{ let $part = $value->{member}; }}"
                );
                let null_safe = invalid.replace("$value->", "$value?->");
                let narrowed = format!("function inspect(writable ?{ty} $value): void {{ if ($value != null) {{ let $part = $value->{member}; }} }}");
                let mut server = Server::default();
                server.documents.insert(
                    uri.to_string(),
                    Document::new(uri, null_safe.clone(), Some(1)),
                );
                assert!(server.documents[uri].analysis.diagnostics().is_empty());
                for (version, text, has_error) in [
                    (2, &invalid, true),
                    (3, &null_safe, false),
                    (4, &invalid, true),
                    (5, &narrowed, false),
                ] {
                    let mut output = Vec::new();
                    server
                        .did_change(
                            Some(&json!({
                                "textDocument": { "uri": uri, "version": version },
                                "contentChanges": [{ "text": text }],
                            })),
                            &mut output,
                        )
                        .unwrap();
                    let diagnostics = server.documents[uri].analysis.diagnostics();
                    assert_eq!(
                        diagnostics
                            .iter()
                            .any(|diagnostic| diagnostic.code == "E0506"),
                        has_error,
                        "{ty}::{member}: {diagnostics:#?}"
                    );
                    if !has_error {
                        assert!(diagnostics.is_empty(), "{ty}::{member}: {diagnostics:#?}");
                        assert!(String::from_utf8(output)
                            .unwrap()
                            .contains("\"diagnostics\":[]"));
                    }
                }
            }
        }
    }

    #[test]
    fn ambiguous_byte_region_return_diagnostics_clear_after_same_source_edit() {
        let uri = "file:///ambiguous-byte-return.doria";
        let source = r#"use Doria\Std\Io\ByteRegion;
function choose(bool $first, Bytes $left, Bytes $right): ByteRegion {
    if ($first) { return $left->getRegion(0, 1); }
    return $right->getRegion(1, 1);
}
"#;
        let corrected = source.replace("$right->", "$left->");
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        let diagnostics = server.documents[uri].analysis.diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "E0478"),
            "{diagnostics:#?}"
        );
        for (version, text, has_error) in [
            (2, corrected.as_str(), false),
            (3, source, true),
            (4, corrected.as_str(), false),
        ] {
            let mut output = Vec::new();
            server
                .did_change(
                    Some(&json!({
                        "textDocument": { "uri": uri, "version": version },
                        "contentChanges": [{ "text": text }],
                    })),
                    &mut output,
                )
                .unwrap();
            let mut reader = std::io::Cursor::new(output);
            let mut published = None;
            while let Some(message) = read_message(&mut reader).unwrap() {
                let message: Value = serde_json::from_slice(&message).unwrap();
                if message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == uri
                {
                    published = Some(message["params"].clone());
                }
            }
            let published = published.expect("the edited document must publish diagnostics");
            assert_eq!(published["version"], version);
            let diagnostics = published["diagnostics"].as_array().unwrap();
            assert_eq!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic["code"] == "E0478"),
                has_error,
                "{diagnostics:#?}"
            );
            if !has_error {
                assert!(diagnostics.is_empty(), "{diagnostics:#?}");
                assert!(server.documents[uri].analysis.diagnostics().is_empty());
            }
        }
    }

    #[test]
    fn opened_enum_payload_calls_use_resolved_identity() {
        let uri = "file:///private/tmp/enum-payload-use.doria";
        let declaration_uri = "file:///private/tmp/enum-payload-declaration.doria";
        for (qualified, declaration) in [
            ("Doria\\Std\\Io\\ReadOutcome", None),
            (
                "Acme\\Result",
                Some("namespace Acme; enum Result { case Data(int $byteCount); case Empty; }"),
            ),
        ] {
            for (import, spelling) in [
                (String::new(), qualified.to_string()),
                (
                    format!("use {qualified};"),
                    qualified.rsplit('\\').next().unwrap().to_string(),
                ),
                (
                    format!("use {qualified} as Response;"),
                    "Response".to_string(),
                ),
                (
                    format!(
                        "use {}\\{{{} as Response}};",
                        qualified.rsplit_once('\\').unwrap().0,
                        qualified.rsplit_once('\\').unwrap().1
                    ),
                    "Response".to_string(),
                ),
            ] {
                for argument in ["0", "byteCount: 0"] {
                    let mut server = Server::default();
                    let mut output = Vec::new();
                    server.handle_message(json!({
                        "id": 1, "method": "initialize",
                        "params": { "rootUri": declaration.map(|_| "file:///private/tmp"), "workspaceFolders": [], "capabilities": {} },
                    }), &mut output).unwrap();
                    server
                        .handle_message(
                            json!({ "method": "initialized", "params": {} }),
                            &mut output,
                        )
                        .unwrap();
                    if let Some(text) = declaration {
                        server.did_open(Some(&json!({ "textDocument": {
                            "uri": declaration_uri, "languageId": "doria", "version": 1, "text": text,
                        } })), &mut output).unwrap();
                    }
                    let source = format!("{import}\n/* 😀 */ function inspect(): void {{ let $result = {spelling}::Data({argument}); }}");
                    server
                        .did_open(
                            Some(&json!({ "textDocument": {
                        "uri": uri, "languageId": "doria", "version": 1, "text": source,
                    } })),
                            &mut output,
                        )
                        .unwrap();
                    assert!(
                        server.documents[uri].analysis.diagnostics().is_empty(),
                        "{}",
                        String::from_utf8_lossy(&output)
                    );
                    let call = source.find("::Data(").unwrap() + 2;
                    let signature = format!("{qualified}::Data(int $byteCount): {qualified}");
                    for offset in [call + "Data(".len(), source.find(argument).unwrap()] {
                        let help = server.signature_help(Some(&params_at(uri, &source, offset)));
                        assert_eq!(
                            help["signatures"][0]["label"], signature,
                            "{source}\n{help}"
                        );
                        assert_eq!(help["activeParameter"], 0);
                    }
                    let hover = server.hover(Some(&params_at(uri, &source, call))).unwrap();
                    assert!(
                        hover["contents"]["value"]
                            .as_str()
                            .unwrap()
                            .contains(&signature),
                        "{hover}"
                    );
                    if !import.is_empty() {
                        let imported = qualified.rsplit('\\').next().unwrap();
                        let offset = source.find(imported).unwrap();
                        let hover = server
                            .hover(Some(&params_at(uri, &source, offset)))
                            .unwrap();
                        assert!(
                            hover["contents"]["value"]
                                .as_str()
                                .unwrap()
                                .contains(&format!("enum {qualified}")),
                            "{hover}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn opened_io_policy_and_operation_cases_use_resolved_enum_identity() {
        let uri = "file:///private/tmp/io-enum-cases.doria";
        let declarations = doriac::compiler_known_io::augment_program(
            doriac::compiler_known_stream::declarations(),
        );
        for name in [
            "Doria\\Std\\Io\\FileCreation",
            "Doria\\Std\\Io\\FileWriteMode",
            doriac::compiler_known_io::IO_OPERATION,
        ] {
            let declaration = declarations
                .items
                .iter()
                .find_map(|item| match item {
                    doriac::ast::Item::Enum(declaration) if declaration.name == name => {
                        Some(declaration)
                    }
                    _ => None,
                })
                .unwrap();
            let short = name.rsplit('\\').next().unwrap();
            for (import, spelling) in [
                (String::new(), name),
                (format!("use {name};"), short),
                (format!("use {name} as Choice;"), "Choice"),
                (
                    format!("use Doria\\Std\\Io\\{{{short} as Choice}};"),
                    "Choice",
                ),
            ] {
                let functions = declaration.cases.iter().enumerate().map(|(index, case)| {
                    format!("/* 😀 */ function make{index}(): {spelling} {{ return {spelling}::{}; }}", case.name)
                }).collect::<Vec<_>>().join("\n");
                let source = format!("{import}\n{functions}");
                let mut server = Server::default();
                let mut output = Vec::new();
                server
                    .did_open(
                        Some(&json!({ "textDocument": {
                    "uri": uri, "languageId": "doria", "version": 1, "text": source,
                } })),
                        &mut output,
                    )
                    .unwrap();
                assert!(
                    server.documents[uri].analysis.diagnostics().is_empty(),
                    "{source}\n{}",
                    String::from_utf8_lossy(&output)
                );
                for case in &declaration.cases {
                    let offset = source.find(&format!("::{};", case.name)).unwrap() + 2;
                    let params = params_at(uri, &source, offset);
                    let hover = server.hover(Some(&params)).unwrap();
                    assert!(
                        hover["contents"]["value"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("{name}::{}: {name}", case.name)),
                        "{hover}"
                    );
                    assert_eq!(
                        hover["range"],
                        span_to_range(&source, Span::new(offset, offset + case.name.len()))
                    );
                    let completions = server.completion(Some(&params));
                    let labels = completions["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|item| item["label"].as_str().unwrap())
                        .collect::<HashSet<_>>();
                    assert_eq!(
                        labels,
                        declaration
                            .cases
                            .iter()
                            .map(|case| case.name.as_str())
                            .collect()
                    );
                }
            }
        }
    }

    #[test]
    fn opened_file_calls_share_compiler_signatures_and_access_facts() {
        let uri = "file:///private/tmp/file-help.doria";
        let declarations = doriac::compiler_known_stream::declarations();
        let public_members = |owner: &str, is_static: bool| {
            let class = declarations
                .items
                .iter()
                .find_map(|item| match item {
                    doriac::ast::Item::Class(class) if class.name == owner => Some(class),
                    _ => None,
                })
                .unwrap();
            class
                .members
                .iter()
                .filter_map(|member| match member {
                    doriac::ast::ClassMember::Method(method)
                        if method.is_static == is_static
                            && method.access == doriac::ast::MemberAccess::External =>
                    {
                        Some(method.name.as_str())
                    }
                    doriac::ast::ClassMember::Property(property)
                        if property.is_static == is_static
                            && property.access == doriac::ast::MemberAccess::External =>
                    {
                        Some(property.name.as_str())
                    }
                    _ => None,
                })
                .collect::<HashSet<_>>()
        };
        let read = r#"    {
        let writable $destination = $buffer->getWritableRegion(0, 1);
        let $outcome = $file->read(destination: $destination);
    }
"#;
        let write = r#"    {
        let $source = $buffer->getRegion(0, 1);
        let $outcome = $file->write(source: $source);
    }
"#;
        for (factory, file_type) in [
            ("openRead", doriac::compiler_known_stream::READABLE_FILE),
            ("openWrite", doriac::compiler_known_stream::WRITABLE_FILE),
            ("openReadWrite", doriac::compiler_known_stream::DUPLEX_FILE),
        ] {
            let arguments = if factory == "openRead" {
                "path: \"input.txt\""
            } else {
                "mode: Doria\\Std\\Io\\FileWriteMode::Append, path: \"input.txt\", creation: Doria\\Std\\Io\\FileCreation::OpenOrCreate"
            };
            let operations = format!(
                "{}{}",
                if factory == "openWrite" { "" } else { read },
                if factory == "openRead" { "" } else { write }
            );
            let body = format!(
                r#"function inspect(): void {{
    /* 😀 */ let writable $file = FACTORY::{factory}({arguments});
    writable Bytes $buffer = Bytes::allocate(1);
{operations}
    $file->close();
}}
"#
            );
            for (import, spelling) in [
                ("", "Doria\\Std\\Io\\File"),
                ("use Doria\\Std\\Io\\File;", "File"),
                ("use Doria\\Std\\Io\\File as Files;", "Files"),
                ("use Doria\\Std\\Io\\{File as Files};", "Files"),
            ] {
                let source = format!("{import}\n{}", body.replace("FACTORY", spelling));
                let mut server = Server::default();
                let mut output = Vec::new();
                server
                    .did_open(
                        Some(&json!({ "textDocument": {
                "uri": uri, "languageId": "doria", "version": 1, "text": source,
            } })),
                        &mut output,
                    )
                    .unwrap();
                assert!(
                    server.documents[uri].analysis.diagnostics().is_empty(),
                    "{source}\n{}",
                    String::from_utf8_lossy(&output)
                );
                let parameters = if factory == "openRead" {
                    "string $path"
                } else {
                    "string $path, Doria\\Std\\Io\\FileCreation $creation, Doria\\Std\\Io\\FileWriteMode $mode"
                };
                let mut contracts = vec![
                (factory, format!("static function Doria\\Std\\Io\\File::{factory}({parameters}): {file_type}"), "Doria\\Std\\Io\\File", true),
                ("close", format!("consuming function {file_type}::close(): void"), file_type, false),
            ];
                if factory != "openWrite" {
                    contracts.push(("read", format!("writable function {file_type}::read(writable Doria\\Std\\Io\\WritableByteRegion $destination): Doria\\Std\\Io\\ReadOutcome"), file_type, false));
                }
                if factory != "openRead" {
                    contracts.push(("write", format!("writable function {file_type}::write(Doria\\Std\\Io\\ByteRegion $source): Doria\\Std\\Io\\WriteOutcome"), file_type, false));
                }
                for (method, signature, owner, is_static) in contracts {
                    let offset = source.find(&format!("{method}(")).unwrap();
                    let hover = server
                        .hover(Some(&params_at(uri, &source, offset)))
                        .unwrap();
                    assert!(
                        hover["contents"]["value"]
                            .as_str()
                            .unwrap()
                            .contains(&signature),
                        "{source}\n{hover}"
                    );
                    assert_eq!(
                        hover["range"],
                        span_to_range(&source, Span::new(offset, offset + method.len()))
                    );
                    let help = server.signature_help(Some(&params_at(
                        uri,
                        &source,
                        offset + method.len() + 1,
                    )));
                    assert_eq!(
                        help["signatures"][0]["label"], signature,
                        "{source}\n{help}"
                    );
                    let completions = server.completion(Some(&params_at(uri, &source, offset)));
                    let items = completions["items"].as_array().unwrap();
                    let labels = items
                        .iter()
                        .map(|item| item["label"].as_str().unwrap())
                        .collect::<HashSet<_>>();
                    assert_eq!(labels, public_members(owner, is_static));
                    if !is_static {
                        let readiness = items
                            .iter()
                            .find(|item| item["label"] == "readinessSource")
                            .unwrap();
                        assert_eq!(readiness["kind"], 10);
                        assert_eq!(
                            readiness["detail"],
                            "$readinessSource { get: Doria\\Std\\Io\\ReadinessSource }"
                        );
                        let documentation = readiness["documentation"].as_str().unwrap();
                        assert!(
                            documentation
                                .contains("Returns a readonly borrow rooted in the receiver."),
                            "{documentation}"
                        );
                        assert!(
                            documentation.contains(
                                "The source must remain available through the result's last use."
                            ),
                            "{documentation}"
                        );
                        assert!(
                            !documentation.contains("**Ambient I/O:**"),
                            "{documentation}"
                        );
                        for (supported, suffix, request, region, result) in [
                            (
                                factory != "openWrite",
                                "Read",
                                "ReadRequest",
                                "writable Doria\\Std\\Io\\WritableByteRegion $destination",
                                "?Doria\\Std\\Io\\ReadOutcome",
                            ),
                            (
                                factory != "openRead",
                                "Write",
                                "WriteRequest",
                                "Doria\\Std\\Io\\ByteRegion $source",
                                "?Doria\\Std\\Io\\WriteOutcome",
                            ),
                        ] {
                            if !supported {
                                continue;
                            }
                            for (phase, request_mode, result) in
                                [("prepare", "writable ", "void"), ("complete", "", result)]
                            {
                                let member = items
                                    .iter()
                                    .find(|item| item["label"] == format!("{phase}{suffix}"))
                                    .unwrap();
                                assert_eq!(
                                    member["detail"],
                                    format!("writable function {file_type}::{phase}{suffix}({request_mode}Doria\\Std\\Io\\{request} $request, {region}): {result}")
                                );
                                assert!(member["documentation"]
                                    .as_str()
                                    .unwrap()
                                    .contains("**Ambient I/O:**"));
                            }
                        }
                    }
                    let completion = items.iter().find(|item| item["label"] == method).unwrap();
                    assert_eq!(completion["detail"], signature);
                    for documentation in [&hover["contents"]["value"], &completion["documentation"]]
                    {
                        let documentation = documentation.as_str().unwrap();
                        assert!(
                            documentation.contains("**Ambient I/O:**"),
                            "{documentation}"
                        );
                        assert!(
                            documentation.contains(doriac::compiler_known_io::IO_ERROR),
                            "{documentation}"
                        );
                        assert!(
                            documentation.contains("without requiring source `throws`"),
                            "{documentation}"
                        );
                    }
                    assert!(server.documents[uri]
                        .analysis
                        .declaration_span_at_offset(offset)
                        .is_none());
                }
                if factory != "openRead" {
                    for (argument, active_parameter) in
                        [("mode:", 2), ("path:", 0), ("creation:", 1)]
                    {
                        let help = server.signature_help(Some(&params_at(
                            uri,
                            &source,
                            source.find(argument).unwrap(),
                        )));
                        assert_eq!(help["activeParameter"], active_parameter, "{help}");
                        assert!(
                            !help["signatures"][0]["label"]
                                .as_str()
                                .unwrap()
                                .contains(" = "),
                            "write policies must have no defaults: {help}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn opened_stream_imports_show_nominal_contracts() {
        let uri = "file:///private/tmp/stream-imports.doria";
        let source = "use Doria\\Std\\Io\\{ReadableStream, WritableStream, DuplexStream, FlushableStream, FlushOutcome, PendingReadableStream, PendingWritableStream, ReadRequest, WriteRequest};\nfunction inspect(): void {}";
        let mut server = Server::default();
        let mut output = Vec::new();
        server
            .did_open(
                Some(&json!({ "textDocument": {
            "uri": uri, "languageId": "doria", "version": 1, "text": source,
        } })),
                &mut output,
            )
            .unwrap();
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        for (name, kind) in [
            ("ReadableStream", "interface"),
            ("WritableStream", "interface"),
            ("DuplexStream", "interface"),
            ("FlushableStream", "interface"),
            ("FlushOutcome", "enum"),
            ("PendingReadableStream", "interface"),
            ("PendingWritableStream", "interface"),
            ("ReadRequest", "class"),
            ("WriteRequest", "class"),
        ] {
            let offset = source.find(name).unwrap();
            let hover = server.hover(Some(&params_at(uri, source, offset))).unwrap();
            assert!(
                hover["contents"]["value"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{kind} Doria\\Std\\Io\\{name}")),
                "{hover}"
            );
        }
    }

    #[test]
    fn stream_receiver_diagnostics_clear_after_access_mode_edits() {
        let uri = "file:///stream-refresh.doria";
        let valid = r#"use Doria\Std\Io\{ReadableStream, ReadOutcome, WritableByteRegion, IoError};
function inspect(writable ReadableStream $stream, writable WritableByteRegion $destination): ReadOutcome throws IoError {
    return $stream->read($destination);
}
"#;
        let readonly = valid.replace("writable ReadableStream", "ReadableStream");
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, valid.to_string(), Some(1)),
        );
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        for (version, text, has_error) in [(2, readonly.as_str(), true), (3, valid, false)] {
            let mut output = Vec::new();
            server
                .did_change(
                    Some(&json!({
                        "textDocument": { "uri": uri, "version": version },
                        "contentChanges": [{ "text": text }],
                    })),
                    &mut output,
                )
                .unwrap();
            let diagnostics = server.documents[uri].analysis.diagnostics();
            assert_eq!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "E0203"),
                has_error,
                "{diagnostics:#?}"
            );
            if !has_error {
                assert!(diagnostics.is_empty(), "{diagnostics:#?}");
                assert!(String::from_utf8(output)
                    .unwrap()
                    .contains("\"diagnostics\":[]"));
            }
        }
    }

    #[test]
    fn byte_lifetime_diagnostics_clear_after_receiver_and_last_use_corrections() {
        let uri = "file:///byte-lifetime.doria";
        let consumed = r#"use Doria\Std\Io\ByteRegion;
class Packet {
    Bytes $bytes = Bytes::allocate(2);
    consuming function view(): ByteRegion { return $this->bytes->getRegion(0, 1); }
}
"#;
        let last_use = r#"function inspect(): void {
    writable Bytes $bytes = Bytes::allocate(2);
    let $view = $bytes->getRegion(0, 1);
    $bytes[0] = 7;
    echo $view[0];
}
"#;
        for (invalid, fixed, code) in [
            (
                consumed,
                consumed.replace("consuming function", "function"),
                "E0762",
            ),
            (
                last_use,
                last_use.replace(
                    "$bytes[0] = 7;\n    echo $view[0];",
                    "echo $view[0];\n    $bytes[0] = 7;",
                ),
                "E0763",
            ),
        ] {
            let mut server = Server::default();
            server.documents.insert(
                uri.to_string(),
                Document::new(uri, invalid.to_string(), Some(1)),
            );
            let diagnostics = server.documents[uri].analysis.diagnostics();
            assert!(
                diagnostics.iter().any(|diagnostic| diagnostic.code == code),
                "{diagnostics:#?}"
            );
            let mut output = Vec::new();
            server
                .did_change(
                    Some(&json!({
                        "textDocument": { "uri": uri, "version": 2 },
                        "contentChanges": [{ "text": fixed }],
                    })),
                    &mut output,
                )
                .unwrap();
            let diagnostics = server.documents[uri].analysis.diagnostics();
            assert!(diagnostics.is_empty(), "{diagnostics:#?}");
            let mut reader = std::io::Cursor::new(output);
            let mut cleared = false;
            while let Some(message) = read_message(&mut reader).unwrap() {
                let message: Value = serde_json::from_slice(&message).unwrap();
                if message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == uri
                {
                    assert_eq!(message["params"]["version"], 2);
                    assert_eq!(message["params"]["diagnostics"], json!([]));
                    cleared = true;
                }
            }
            assert!(
                cleared,
                "the correction must publish an empty diagnostic list"
            );
        }
    }

    #[test]
    fn readiness_source_loan_diagnostics_clear_after_last_use_correction() {
        let uri = "file:///readiness-source-refresh.doria";
        let valid = include_str!("../../editors/fixtures/stage36a-readiness-sources.doria");
        let invalid = valid
            .replace("inspectSource($alias);", "")
            .replace("$file->close();", "$file->close(); inspectSource($alias);");
        let mut server = Server::default();
        server
            .documents
            .insert(uri.to_string(), Document::new(uri, invalid, Some(1)));
        let diagnostics = server.documents[uri].analysis.diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error),
            "{diagnostics:#?}"
        );
        let mut output = Vec::new();
        server
            .did_change(
                Some(&json!({
                    "textDocument": { "uri": uri, "version": 2 },
                    "contentChanges": [{ "text": valid }],
                })),
                &mut output,
            )
            .unwrap();
        let diagnostics = server.documents[uri].analysis.diagnostics();
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        let mut reader = std::io::Cursor::new(output);
        let mut published = false;
        while let Some(message) = read_message(&mut reader).unwrap() {
            let message: Value = serde_json::from_slice(&message).unwrap();
            if message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri
            {
                assert_eq!(message["params"]["version"], 2);
                assert_eq!(message["params"]["diagnostics"], json!([]));
                published = true;
            }
        }
        assert!(
            published,
            "correction must clear published readiness source diagnostics"
        );
    }

    #[test]
    fn consuming_retained_receiver_diagnostics_clear_after_source_edits() {
        let uri = "file:///consuming-retained-refresh.doria";
        let valid =
            include_str!("../../editors/fixtures/stage36a-consuming-retained-receiver.doria");
        let mut server = Server::default();
        server.documents.insert(
            uri.to_string(),
            Document::new(uri, valid.to_string(), Some(1)),
        );
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        let mut version = 1;
        for (invalid, code) in [
            (
                valid.replace("echo \"value", "$left[0] = 0; echo \"value"),
                "E0763",
            ),
            (
                valid.replace("echo \"value", "$right[0] = 0; echo \"value"),
                "E0763",
            ),
            (
                valid.replace(
                    "return $this;",
                    "return new Cursor($this->owned, $this->right);",
                ),
                "E0762",
            ),
        ] {
            for (text, has_error) in [(invalid.as_str(), true), (valid, false)] {
                version += 1;
                let mut output = Vec::new();
                server
                    .did_change(
                        Some(&json!({
                            "textDocument": { "uri": uri, "version": version },
                            "contentChanges": [{ "text": text }],
                        })),
                        &mut output,
                    )
                    .unwrap();
                let diagnostics = server.documents[uri].analysis.diagnostics();
                assert_eq!(
                    diagnostics.iter().any(|diagnostic| diagnostic.code == code),
                    has_error,
                    "{diagnostics:#?}"
                );
                if !has_error {
                    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
                }
                let mut reader = std::io::Cursor::new(output);
                let mut published = false;
                while let Some(message) = read_message(&mut reader).unwrap() {
                    let message: Value = serde_json::from_slice(&message).unwrap();
                    if message["method"] == "textDocument/publishDiagnostics"
                        && message["params"]["uri"] == uri
                    {
                        assert_eq!(message["params"]["version"], version);
                        let diagnostics = message["params"]["diagnostics"].as_array().unwrap();
                        assert_eq!(
                            diagnostics
                                .iter()
                                .any(|diagnostic| diagnostic["code"] == code),
                            has_error,
                            "{diagnostics:#?}"
                        );
                        if !has_error {
                            assert!(diagnostics.is_empty(), "{diagnostics:#?}");
                        }
                        published = true;
                    }
                }
                assert!(published, "each edit must publish current diagnostics");
            }
        }
    }

    #[test]
    fn stage31_slice2_session_invalidates_changes_and_removes_closed_sources() {
        let root = "file:///workspace";
        let model_uri = "file:///workspace/model.doria";
        let consumer_uri = "file:///workspace/app.doria";
        let model = "namespace Acme; class User {}";
        let renamed = "namespace Acme; class Account {}";
        let consumer = "namespace Acme; function inspect(User $user): void {}";
        let mut server = stage31_server(&[root]);
        open_stage31_document(&mut server, model_uri, model);
        open_stage31_document(&mut server, consumer_uri, consumer);
        assert!(server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .is_empty());

        let mut output = Vec::new();
        server
            .did_change(
                Some(&json!({
                    "textDocument": { "uri": model_uri, "version": 2 },
                    "contentChanges": [{ "text": renamed }],
                })),
                &mut output,
            )
            .unwrap();
        let facts = &server.incremental_facts[root];
        assert!(facts
            .changed_sources
            .iter()
            .any(|source| source.ends_with(":model.doria")));
        let consumer_diagnostics = server.documents[consumer_uri].analysis.diagnostics();
        assert!(
            !consumer_diagnostics.is_empty(),
            "changing a cross-file declaration must invalidate its consumer"
        );
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(model_uri));
        assert!(output.contains(consumer_uri));

        let updated_consumer = "namespace Acme; function inspect(Account $user): void {}";
        let mut clear_output = Vec::new();
        server
            .did_change(
                Some(&json!({
                    "textDocument": { "uri": consumer_uri, "version": 2 },
                    "contentChanges": [{ "text": updated_consumer }],
                })),
                &mut clear_output,
            )
            .unwrap();
        assert!(server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .is_empty());
        assert!(String::from_utf8(clear_output)
            .unwrap()
            .contains("\"diagnostics\":[]"));

        let mut close_output = Vec::new();
        server
            .did_close(
                Some(&json!({ "textDocument": { "uri": model_uri } })),
                &mut close_output,
            )
            .unwrap();
        assert!(!server.documents.contains_key(model_uri));
        assert!(server.incremental_facts[root]
            .removed_sources
            .iter()
            .any(|source| source.ends_with(":model.doria")));
        let use_offset = updated_consumer.find("Account").unwrap();
        assert_eq!(
            server.definition(Some(
                &params_at(consumer_uri, updated_consumer, use_offset,)
            )),
            Value::Null,
            "closed declarations must not remain as phantom graph facts"
        );
    }

    #[test]
    fn stage31_slice2_open_graph_tracks_includes_without_scanning_or_baton() {
        let root = "file:///workspace";
        let entry_uri = "file:///workspace/app.doria";
        let included_uri = "file:///workspace/generated/routes.doria";
        let entry = "namespace Acme; include \"generated/routes.doria\"; function use(Routes $routes): void {}";
        let included = "namespace Acme; class Routes {}";
        let mut server = stage31_server(&[root]);
        open_stage31_document(&mut server, included_uri, included);
        open_stage31_document(&mut server, entry_uri, entry);

        assert_eq!(server.include_edges[root].len(), 1);
        assert!(server.documents[entry_uri]
            .analysis
            .diagnostics()
            .iter()
            .all(|diagnostic| !matches!(diagnostic.code, "E0671" | "E0672")));
        assert!(server.source_uris.values().any(|uri| uri == included_uri));
    }

    #[test]
    fn stage31_slice2_cross_file_checked_effects_and_closure_types_are_semantic() {
        let support_uri = "file:///workspace/support.doria";
        let consumer_uri = "file:///workspace/app.doria";
        let support = r#"namespace Acme;
class Failure implements Error
{
    function message(): string { return "failure"; }
}
function fail(): void throws Failure { throw new Failure(); }
function apply(function(int): int $callback): int { return $callback(1); }
"#;
        let consumer = r#"namespace Acme;
function run(): int
{
    int $offset = 2;
    int $value = apply(fn(int $item) with ($offset) => $item + $offset);
    fail();
    return $value;
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, support_uri, support);
        open_stage31_document(&mut server, consumer_uri, consumer);

        let diagnostics = server.documents[consumer_uri].analysis.diagnostics();
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "E0631"));
        assert!(diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != "E0681"));
        let capture = consumer.rfind("$offset").unwrap();
        let hover = server
            .hover(Some(&params_at(consumer_uri, consumer, capture)))
            .expect("cross-file closure capture hover");
        assert!(hover["contents"]["value"]
            .as_str()
            .is_some_and(|markdown| markdown.contains("int $offset")));
    }

    #[test]
    fn stage31_slice2_partial_inputs_remain_compiler_facts_not_index_guesses() {
        let uri = "file:///workspace/app.doria";
        let source = "namespace Acme; function inspect(Other\\Missing $value): void {}";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let diagnostic = server.documents[uri]
            .analysis
            .diagnostics()
            .iter()
            .find(|diagnostic| diagnostic.code == "E0681")
            .expect("partial graph compiler-input fact");
        assert_eq!(
            diagnostic.kind,
            doriac::diagnostics::DiagnosticKind::CompilerInput
        );
        let offset = source.find("Other").unwrap();
        assert_eq!(
            server.definition(Some(&params_at(uri, source, offset))),
            Value::Null
        );
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": uri },
                "position": params_at(uri, source, offset)["position"].clone(),
                "newName": "Known",
            }))),
            Value::Null
        );
    }

    #[test]
    fn stage31_open_document_index_scales_structurally_and_deterministically() {
        let mut server = stage31_server(&["file:///workspace"]);
        for index in 0..128 {
            let uri = format!("file:///workspace/model-{index}.doria");
            let source = format!("namespace Package{index}; class SharedName {{}}");
            open_stage31_document(&mut server, &uri, &source);
        }

        let target_uri = "file:///workspace/model-73.doria";
        let source = &server.documents[target_uri].text;
        let offset = source.find("SharedName").unwrap();
        let references = server.references(Some(&params_at(target_uri, source, offset)));
        assert_eq!(references.as_array().map(Vec::len), Some(1));

        let first = server.document_index.completions(target_uri);
        let second = server.document_index.completions(target_uri);
        assert_eq!(first, second);
        assert_eq!(
            first
                .iter()
                .filter(|completion| completion.label.ends_with("\\SharedName"))
                .count(),
            127
        );
        assert!(first
            .iter()
            .any(|completion| completion.label == "SharedName"));
        assert!(!first.iter().any(|completion| {
            completion.label == "SharedName" && completion.detail.contains("Package72\\SharedName")
        }));
    }

    #[test]
    fn stage32_attribute_completion_context_uses_compiler_lexing_boundaries() {
        assert_eq!(
            attribute_completion_context("#[Rou", 5),
            Some(AttributeCompletionContext::Name)
        );
        assert!(attribute_completion_context("# [Route]", 9).is_none());
        assert!(attribute_completion_context("# #[Route]", 10).is_none());
        assert!(attribute_completion_context("\"#[Route]\"", 10).is_none());
        assert!(attribute_completion_context("#[Route]", 8).is_none());
        let value_prefix = "#[Route(method: HttpMethod::";
        assert!(attribute_completion_context(value_prefix, value_prefix.len()).is_none());
        let context = attribute_completion_context(
            "#[Route(path: \"/posts\", ",
            "#[Route(path: \"/posts\", ".len(),
        )
        .expect("attribute arguments remain active");
        let AttributeCompletionContext::Arguments {
            attribute,
            supplied_names,
            named_started,
            ..
        } = context
        else {
            panic!("expected argument completion context");
        };
        assert_eq!(attribute, "Route");
        assert_eq!(supplied_names, HashSet::from(["path".to_string()]));
        assert!(named_started);

        let uri = "file:///workspace/new.doria";
        let source = "#[";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let completion = server.completion(Some(&params_at(uri, source, source.len())));
        let labels = completion["items"]
            .as_array()
            .expect("compiler-known completion in incomplete source")
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect::<HashSet<_>>();
        assert_eq!(labels, HashSet::from(["Attribute", "PHPExport", "Test"]));
    }

    #[test]
    fn stage32_completion_is_scoped_to_visible_attribute_schemas_and_parameters() {
        let root = "file:///workspace";
        let schema_uri = "file:///workspace/route.doria";
        let app_uri = "file:///workspace/app.doria";
        let schema = r#"namespace Acme\Metadata;
#[Attribute]
class Route
{
    function __construct(string $path, int $status = 200) {}
}
class Ordinary {}
"#;
        let app = r#"namespace Acme\App;
use Acme\Metadata\Route;
#[Route(path: "/posts", status: 201)]
function main(): void {}
"#;
        let mut server = stage31_server(&[root]);
        open_stage31_document(&mut server, schema_uri, schema);
        open_stage31_document(&mut server, app_uri, app);

        let name_offset = app.find("Route(path").unwrap() + "Ro".len();
        let names = server.completion(Some(&params_at(app_uri, app, name_offset)))["items"]
            .as_array()
            .expect("attribute completion items")
            .iter()
            .filter_map(|item| item["label"].as_str().map(str::to_string))
            .collect::<HashSet<_>>();
        assert!(names.contains("Attribute"));
        assert!(names.contains("Test"));
        assert!(names.contains("PHPExport"));
        assert!(names.contains("Route"));
        assert!(!names.contains("Ordinary"));

        let first_argument = app.find("Route(").unwrap() + "Route(".len();
        let arguments = server.completion(Some(&params_at(app_uri, app, first_argument)))["items"]
            .as_array()
            .expect("attribute argument completion")
            .iter()
            .filter_map(|item| item["label"].as_str().map(str::to_string))
            .collect::<HashSet<_>>();
        assert_eq!(
            arguments,
            HashSet::from(["path".to_string(), "status".to_string()])
        );

        let second_argument = app.find(", status").unwrap() + 2;
        let remaining = server.completion(Some(&params_at(app_uri, app, second_argument)))["items"]
            .as_array()
            .expect("remaining attribute arguments")
            .iter()
            .filter_map(|item| item["label"].as_str().map(str::to_string))
            .collect::<HashSet<_>>();
        assert_eq!(remaining, HashSet::from(["status".to_string()]));
    }

    #[test]
    fn stage32_attribute_values_retain_expression_completion() {
        let uri = "file:///workspace/route.doria";
        let source = r#"enum HttpMethod { case Get; case Post; }
#[Attribute]
class Route
{
    function __construct(HttpMethod $method) {}
}
#[Route(method: HttpMethod::Post)]
function main(): void {}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let offset = source.find("HttpMethod::Post").unwrap() + "HttpMethod::".len();
        let completion = server.completion(Some(&params_at(uri, source, offset)));
        let labels = completion["items"]
            .as_array()
            .expect("enum case completions inside attribute value")
            .iter()
            .filter_map(|item| item["label"].as_str().map(str::to_string))
            .collect::<HashSet<_>>();
        assert_eq!(
            labels,
            HashSet::from(["Get".to_string(), "Post".to_string()])
        );
    }

    #[test]
    fn stage32_hovers_navigation_references_and_rename_share_compiler_identities() {
        let root = "file:///workspace";
        let schema_uri = "file:///workspace/route.doria";
        let app_uri = "file:///workspace/app.doria";
        let schema = r#"namespace Acme\Metadata;
#[Attribute]
class Route
{
    function __construct(string $path) { echo $path; }
}
"#;
        let app = r#"namespace Acme\App;
use Acme\Metadata\Route as WebRoute;
#[WebRoute(path: "/posts")]
#[Test]
#[PHPExport]
function main(): void {}
"#;
        let mut server = stage31_server(&[root]);
        open_stage31_document(&mut server, schema_uri, schema);
        open_stage31_document(&mut server, app_uri, app);

        let application = app.find("WebRoute(path").unwrap();
        let hover = server
            .hover(Some(&params_at(app_uri, app, application)))
            .expect("attribute application hover");
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("Attribute `Acme\\Metadata\\Route`"));
        assert!(markdown.contains("`path`: `string` = `\"/posts\"`"));
        assert!(markdown.contains("No Runtime Reflection"));

        let definition = server.definition(Some(&params_at(app_uri, app, application)));
        assert_eq!(definition["uri"], schema_uri);
        let references = server.references(Some(&json!({
            "textDocument": { "uri": app_uri },
            "position": params_at(app_uri, app, application)["position"].clone(),
            "context": { "includeDeclaration": true },
        })));
        assert_eq!(references.as_array().map(Vec::len), Some(3));

        let class_rename = server.rename(Some(&json!({
            "textDocument": { "uri": schema_uri },
            "position": params_at(schema_uri, schema, schema.find("Route").unwrap())["position"].clone(),
            "newName": "Endpoint",
        })));
        let class_edits = class_rename["changes"]
            .as_object()
            .expect("class rename edits");
        assert!(class_edits.contains_key(schema_uri));
        assert!(class_edits.contains_key(app_uri));

        let named_argument = app.find("path:").unwrap();
        let parameter_rename = server.rename(Some(&json!({
            "textDocument": { "uri": app_uri },
            "position": params_at(app_uri, app, named_argument)["position"].clone(),
            "newName": "uri",
        })));
        let parameter_edits = parameter_rename["changes"]
            .as_object()
            .expect("parameter rename edits");
        assert_eq!(
            parameter_edits[schema_uri].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(parameter_edits[app_uri].as_array().map(Vec::len), Some(1));
        assert!(parameter_edits[schema_uri]
            .as_array()
            .unwrap()
            .iter()
            .all(|edit| edit["newText"] == "$uri"));
        assert_eq!(parameter_edits[app_uri][0]["newText"], "uri");

        for (marker, meaning) in [
            ("Test", "`baton test` runs"),
            ("PHPExport", "Metadata Only"),
        ] {
            let offset = app.find(marker).unwrap();
            let marker_hover = server
                .hover(Some(&params_at(app_uri, app, offset)))
                .expect("compiler-known marker hover");
            assert!(marker_hover["contents"]["value"]
                .as_str()
                .is_some_and(|value| value.contains(meaning)));
            assert_eq!(
                server.rename(Some(&json!({
                    "textDocument": { "uri": app_uri },
                    "position": params_at(app_uri, app, offset)["position"].clone(),
                    "newName": "Known",
                }))),
                Value::Null
            );
        }
    }

    #[test]
    fn stage32_semantic_tokens_and_diagnostics_remain_compiler_owned_and_incremental() {
        let uri = "file:///workspace/attributes.doria";
        let valid = "#[Test]\nfunction main(): void {}\n# comment\n";
        let invalid = "function main(): void {}\n#[Missing]\nfunction extra(): void {}\n";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, valid);
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        let semantic = server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri },
        })));
        let data = semantic["data"].as_array().expect("semantic tokens");
        assert!(
            data.len() >= 15,
            "attribute delimiter, name, and target tokens"
        );

        let mut output = Vec::new();
        server
            .did_change(
                Some(&json!({
                    "textDocument": { "uri": uri, "version": 2 },
                    "contentChanges": [{ "text": invalid }],
                })),
                &mut output,
            )
            .unwrap();
        assert!(server.documents[uri]
            .analysis
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unknown attribute")));

        let mut clear_output = Vec::new();
        server
            .did_change(
                Some(&json!({
                    "textDocument": { "uri": uri, "version": 3 },
                    "contentChanges": [{ "text": valid }],
                })),
                &mut clear_output,
            )
            .unwrap();
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        assert!(String::from_utf8(clear_output)
            .unwrap()
            .contains("\"diagnostics\":[]"));
    }

    #[cfg(unix)]
    #[test]
    fn project_overlays_preserve_unsaved_sources_across_symlinked_roots() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("doria-lsp-overlay-alias-{nonce}"));
        let root = directory.join("actual");
        fs::create_dir_all(root.join("src")).unwrap();
        let root = root.canonicalize().unwrap();
        let alias = directory.join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let declaration = "class Panel { function read(): int { return 1; } }\n";
        let changed = "class Panel { function read(): string { return \"one\"; } }\n";
        let usage = "function inspect(Panel $panel): void { $panel->read(); }\n";
        let declaration_path = root.join("src/Panel.doria");
        let usage_path = root.join("src/main.doria");
        fs::write(&declaration_path, declaration).unwrap();
        fs::write(&usage_path, usage).unwrap();
        let root_uri = file_uri::path_to_file_uri(&alias);
        let declaration_uri = file_uri::path_to_file_uri(&declaration_path);
        let usage_uri = file_uri::path_to_file_uri(&usage_path);
        let mut server = stage31_server(&[&root_uri]);
        server.projects.insert(
            root_uri,
            project::test_project(
                &alias,
                &["src/Panel.doria", "src/main.doria"],
                project::PackageSource::Path,
                &[],
            ),
        );
        open_stage31_document(&mut server, &usage_uri, usage);
        open_stage31_document(&mut server, &declaration_uri, changed);
        assert_eq!(server.documents[&declaration_uri].text, changed);
        assert_eq!(fs::read_to_string(&declaration_path).unwrap(), declaration);
        let offset = usage.find("read()").unwrap();
        let hover = server
            .hover(Some(&params_at(&usage_uri, usage, offset)))
            .unwrap();
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("read(): string"),
            "{hover}"
        );
        let recovered = server
            .analyze_temporary_project_overlay(&usage_uri, usage)
            .expect("recovery must retain the same project overlays");
        assert!(recovered
            .hover_at_offset(offset)
            .unwrap()
            .markdown
            .contains("read(): string"));
        server
            .did_close(
                Some(&json!({ "textDocument": { "uri": declaration_uri } })),
                &mut Vec::new(),
            )
            .unwrap();
        let restored = server
            .hover(Some(&params_at(&usage_uri, usage, offset)))
            .unwrap();
        assert!(
            restored["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("read(): int"),
            "{restored}"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn stage33_project_graph_indexes_unopened_sources_and_overlays_open_buffers() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("doria-lsp-stage33-{nonce}"));
        fs::create_dir_all(root.join("src")).unwrap();
        let declaration_path = root.join("src/Person.doria");
        let usage_path = root.join("src/main.doria");
        let broken_path = root.join("src/Broken.doria");
        fs::write(&declaration_path, "class Person {}\n").unwrap();
        fs::write(&usage_path, "function accept(Missing $value): void {}\n").unwrap();
        fs::write(&broken_path, "UnknownThing $value = 1;\n").unwrap();

        let root_uri = file_uri::path_to_file_uri(&root);
        let declaration_uri = file_uri::path_to_file_uri(&declaration_path.canonicalize().unwrap());
        let usage_uri = file_uri::path_to_file_uri(&usage_path);
        let broken_uri = file_uri::path_to_file_uri(&broken_path.canonicalize().unwrap());
        let source = "function accept(Person $value): void {}\n";
        let mut server = stage31_server(&[&root_uri]);
        let project = project::test_project(
            &root,
            &["src/Person.doria", "src/main.doria", "src/Broken.doria"],
            project::PackageSource::Path,
            &[],
        );
        let mut session = CompilationSession::default();
        analyze_project_graph(
            &project,
            &project.tooling_build_plan,
            &[OpenSource {
                uri: &usage_uri,
                relative_path: "src/main.doria".to_string(),
                text: source,
            }],
            &mut session,
        )
        .unwrap_or_else(|failure| panic!("project graph: {:?}", failure.diagnostics));
        server.projects.insert(root_uri.clone(), project);
        open_stage31_document(&mut server, &usage_uri, source);

        assert_eq!(server.documents[&usage_uri].text, source);
        assert!(
            server.documents[&usage_uri]
                .analysis
                .diagnostics()
                .is_empty(),
            "{:?}",
            server.documents[&usage_uri].analysis.diagnostics()
        );
        assert!(server.project_documents.contains_key(&declaration_uri));
        assert!(server.project_documents[&broken_uri]
            .analysis
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unknown type")));
        let mut diagnostic_output = Vec::new();
        server
            .publish_all_diagnostics(&mut diagnostic_output)
            .unwrap();
        let diagnostic_output = String::from_utf8(diagnostic_output).unwrap();
        assert!(diagnostic_output.contains(&broken_uri));
        assert!(diagnostic_output.contains("unknown type"));
        let offset = source.find("Person").unwrap();
        let definition = server.definition(Some(&params_at(&usage_uri, source, offset)));
        assert_eq!(definition["uri"], declaration_uri);
        let declaration_source = "class Person {}\n";
        let hover = server
            .hover(Some(&params_at(
                &declaration_uri,
                declaration_source,
                declaration_source.find("Person").unwrap(),
            )))
            .expect("unopened supplied source should support hover");
        assert!(hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Person"));
        assert!(server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": declaration_uri }
        })))["data"]
            .as_array()
            .is_some_and(|tokens| !tokens.is_empty()));
        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": usage_uri },
            "position": params_at(&usage_uri, source, offset)["position"].clone(),
            "newName": "Customer"
        })));
        let changes = rename["changes"].as_object().unwrap();
        assert!(changes.contains_key(&declaration_uri));
        assert!(changes.contains_key(&usage_uri));

        server.projects.insert(
            root_uri.clone(),
            project::test_project(
                &root,
                &["src/Person.doria", "src/main.doria", "src/Broken.doria"],
                project::PackageSource::Git,
                &[],
            ),
        );
        server.reanalyze_documents();
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": usage_uri },
                "position": params_at(&usage_uri, source, offset)["position"].clone(),
                "newName": "Customer"
            }))),
            Value::Null
        );

        server.projects.insert(
            root_uri,
            project::test_project(
                &root,
                &["src/Person.doria", "src/main.doria", "src/Broken.doria"],
                project::PackageSource::Path,
                &["src/Person.doria"],
            ),
        );
        server.reanalyze_documents();
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": usage_uri },
                "position": params_at(&usage_uri, source, offset)["position"].clone(),
                "newName": "Customer"
            }))),
            Value::Null
        );

        server.projects.clear();
        server.reanalyze_documents();
        let mut cleared_output = Vec::new();
        server.publish_all_diagnostics(&mut cleared_output).unwrap();
        let cleared_output = String::from_utf8(cleared_output).unwrap();
        assert!(cleared_output.contains(&broken_uri));
        assert!(cleared_output.contains("\"diagnostics\":[]"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_test_declarations_follow_compiler_facts_and_project_source_scope() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("doria-lsp-native-tests-{nonce}"));
        fs::create_dir_all(root.join("tests")).unwrap();
        let root = root.canonicalize().unwrap();
        let source_path = root.join("tests/behavior.doria");
        let source = r#"use Doria\Std\Test\{
    AssertionError,
    describe,
    expect,
    fail,
    it,
    test,
};

function assertionHelper(): void {
    expect(42)->not->toEqual(0);
}

function consumeAssertion(AssertionError $error): void {}
function assertionFailure(): void { fail("caught"); }

describe("🧪 User", function (): void {
    describe("creation", function (): void {
        it("can be created", function (): void { assertionHelper(); });
    });
    test("can be removed", function (): void {});
});
"#;
        fs::write(&source_path, source).unwrap();
        let root_uri = file_uri::path_to_file_uri(&root);
        let source_uri = file_uri::path_to_file_uri(&source_path);
        let mut project = project::test_project(
            &root,
            &["tests/behavior.doria"],
            project::PackageSource::Path,
            &[],
        );
        project.packages[0].sources[0].scope = doriac::build_plan::SourceScope::Development;
        project.tooling_build_plan.packages[0].sources[0].scope =
            doriac::build_plan::SourceScope::Development;
        project.tooling_build_plan.selected_target.active_scopes = vec![
            doriac::build_plan::SourceScope::Main,
            doriac::build_plan::SourceScope::Development,
        ];

        let mut session = CompilationSession::default();
        let graph = analyze_project_graph(
            &project,
            &project.tooling_build_plan,
            &[OpenSource {
                uri: &source_uri,
                relative_path: "tests/behavior.doria".to_string(),
                text: source,
            }],
            &mut session,
        )
        .unwrap_or_else(|failure| panic!("native test project graph: {:?}", failure.diagnostics));
        assert!(graph.documents[&source_uri]
            .analysis
            .diagnostics()
            .is_empty());

        let mut server = stage31_server(&[&root_uri]);
        server.projects.insert(root_uri.clone(), project);
        open_stage31_document(&mut server, &source_uri, source);
        let analysis = &server.documents[&source_uri].analysis;
        assert!(
            analysis.diagnostics().is_empty(),
            "{:?}",
            analysis.diagnostics()
        );
        assert!(analysis
            .source_semantic_context()
            .is_some_and(doriac::testing::SourceSemanticContext::is_development));
        assert_eq!(analysis.test_semantics().suites.len(), 2);
        assert_eq!(analysis.test_semantics().tests.len(), 2);
        assert!(analysis
            .test_semantics()
            .suites
            .iter()
            .all(|suite| suite.source.0 == "acme/app:tests/behavior.doria"));
        assert!(analysis
            .test_semantics()
            .tests
            .iter()
            .all(|test| test.source.0 == "acme/app:tests/behavior.doria"));

        let test_imports = analysis
            .global_symbols()
            .references
            .iter()
            .filter(|reference| {
                reference.role == doriac::names::GlobalReferenceRole::ImportTarget
                    && doriac::compiler_known_test::is_declaration(
                        &reference.symbol_id.qualified_name,
                    )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            test_imports.len(),
            3,
            "{:?}",
            analysis.global_symbols().references
        );
        assert!(test_imports
            .iter()
            .all(|reference| { reference.source_identity.0 == "acme/app:tests/behavior.doria" }));

        let completion_labels = server
            .document_index
            .completions(&source_uri)
            .into_iter()
            .map(|completion| completion.label)
            .collect::<std::collections::HashSet<_>>();
        for implemented in ["describe", "it", "test", "expect", "fail", "AssertionError"] {
            assert!(completion_labels.contains(implemented));
        }

        let tokens = semantic_token_records(&server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": source_uri }
        }))));
        for (name, offset) in source
            .match_indices("describe(")
            .map(|(offset, _)| ("describe", offset))
            .chain(
                source
                    .match_indices("it(")
                    .map(|(offset, _)| ("it", offset)),
            )
            .chain(
                source
                    .match_indices("test(")
                    .map(|(offset, _)| ("test", offset)),
            )
        {
            let position = byte_offset_to_position(source, offset);
            assert!(tokens.contains(&(
                position.line,
                position.character,
                name.encode_utf16().count() as u32,
                3,
                1,
            )));
        }
        for description in [
            "\"🧪 User\"",
            "\"creation\"",
            "\"can be created\"",
            "\"can be removed\"",
        ] {
            let offset = source.find(description).unwrap();
            let position = byte_offset_to_position(source, offset);
            assert!(tokens.contains(&(
                position.line,
                position.character,
                description.encode_utf16().count() as u32,
                6,
                0,
            )));
        }
        for (needle, name, token_type) in [
            ("expect(42)", "expect", 3),
            ("not->", "not", 2),
            ("toEqual(0)", "toEqual", 3),
            ("fail(\"caught\")", "fail", 3),
            ("AssertionError $error", "AssertionError", 1),
        ] {
            let offset = source.find(needle).unwrap();
            let position = byte_offset_to_position(source, offset);
            assert!(
                tokens.contains(&(
                    position.line,
                    position.character,
                    name.encode_utf16().count() as u32,
                    token_type,
                    0,
                )),
                "missing semantic token for {needle}: {tokens:?}"
            );
        }
        let helper_hover = analysis
            .hover_at_offset(source.find("assertionHelper").unwrap())
            .expect("assertion helper hover");
        assert!(helper_hover.markdown.contains("**Test assertions:**"));
        assert!(helper_hover
            .markdown
            .contains("Doria\\Std\\Test\\AssertionError"));
        assert!(!helper_hover.markdown.contains("throws AssertionError"));

        let ordinary = "function describe(string $name): void {}\nfunction main(): void { describe(\"ordinary\"); }\n";
        let ordinary_snapshot = AnalysisSnapshot::analyze("ordinary.doria", ordinary);
        let ordinary_call = ordinary.rfind("describe(").unwrap();
        assert!(ordinary_snapshot
            .semantic_token_spans()
            .iter()
            .filter(|(span, _, _)| span.start == ordinary_call)
            .all(|(_, _, modifiers)| *modifiers == 0));
        assert!(ordinary_snapshot.test_semantics().suites.is_empty());
        assert!(ordinary_snapshot.test_semantics().tests.is_empty());

        let ordinary_expect =
            "function expect(int $value): void {}\nfunction main(): void { expect(42); }\n";
        let ordinary_expect_snapshot =
            AnalysisSnapshot::analyze("ordinary-expect.doria", ordinary_expect);
        assert!(ordinary_expect_snapshot.diagnostics().is_empty());
        assert!(ordinary_expect_snapshot
            .global_symbols()
            .references
            .iter()
            .filter(|reference| reference.source_spelling == "expect")
            .all(|reference| !matches!(
                reference.symbol_id.owner,
                doriac::names::GlobalSymbolOwner::CompilerKnown(
                    doriac::names::CompilerSymbolIdentity::StandardTest(_)
                )
            )));

        for (variant, call_name) in [
            (
                "use Doria\\Std\\Test\\expect as verify;\nfunction helper(): void { verify(42)->toEqual(42); }\n",
                "verify",
            ),
            (
                "function helper(): void { Doria\\Std\\Test\\expect(42)->toEqual(42); }\n",
                "expect",
            ),
        ] {
            let mut variant_project = project::test_project(
                &root,
                &["tests/behavior.doria"],
                project::PackageSource::Path,
                &[],
            );
            variant_project.packages[0].sources[0].scope =
                doriac::build_plan::SourceScope::Development;
            variant_project.tooling_build_plan.packages[0].sources[0].scope =
                doriac::build_plan::SourceScope::Development;
            variant_project
                .tooling_build_plan
                .selected_target
                .active_scopes = vec![
                doriac::build_plan::SourceScope::Main,
                doriac::build_plan::SourceScope::Development,
            ];
            server.projects.insert(root_uri.clone(), variant_project);
            open_stage31_document(&mut server, &source_uri, variant);
            assert!(
                server.documents[&source_uri]
                    .analysis
                    .diagnostics()
                    .is_empty(),
                "{variant}: {:?}",
                server.documents[&source_uri].analysis.diagnostics()
            );
            let tokens = semantic_token_records(&server.semantic_tokens(Some(&json!({
                "textDocument": { "uri": source_uri }
            }))));
            let offset = variant.rfind(call_name).unwrap();
            let position = byte_offset_to_position(variant, offset);
            assert!(tokens.contains(&(
                position.line,
                position.character,
                call_name.encode_utf16().count() as u32,
                3,
                0,
            )));
        }

        let mut main_project = project::test_project(
            &root,
            &["tests/behavior.doria"],
            project::PackageSource::Path,
            &[],
        );
        main_project
            .tooling_build_plan
            .selected_target
            .active_scopes = vec![doriac::build_plan::SourceScope::Main];
        server.projects.insert(root_uri.clone(), main_project);
        open_stage31_document(&mut server, &source_uri, source);
        assert!(server.documents[&source_uri]
            .analysis
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "E0701"));

        let malformed =
            "use Doria\\Std\\Test\\{ expect };\nfunction helper(): void { expect(1); }\n";
        let mut malformed_project = project::test_project(
            &root,
            &["tests/behavior.doria"],
            project::PackageSource::Path,
            &[],
        );
        malformed_project.packages[0].sources[0].scope =
            doriac::build_plan::SourceScope::Development;
        malformed_project.tooling_build_plan.packages[0].sources[0].scope =
            doriac::build_plan::SourceScope::Development;
        malformed_project
            .tooling_build_plan
            .selected_target
            .active_scopes = vec![
            doriac::build_plan::SourceScope::Main,
            doriac::build_plan::SourceScope::Development,
        ];
        server.projects.insert(root_uri.clone(), malformed_project);
        open_stage31_document(&mut server, &source_uri, malformed);
        let diagnostics = server.documents[&source_uri].analysis.diagnostics();
        assert_eq!(
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "E0714")
                .count(),
            1
        );

        for (invalid, code) in [
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(value: 1)->toEqual(1); }\n",
                "E0713",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->not->not->toEqual(2); }\n",
                "E0716",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->not(); }\n",
                "E0716",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { echo \"😀\"; expect(1)->toEqual(); }\n",
                "E0717",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->toEqual(value: 1); }\n",
                "E0717",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->unknownMatcher(); }\n",
                "E0717",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { let $escaped = expect(1)->toEqual(1); }\n",
                "E0715",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->toBeNull(); }\n",
                "E0720",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->toBeTrue(); }\n",
                "E0720",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->toContain(\"x\"); }\n",
                "E0720",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->toEqual(\"1\"); }\n",
                "E0420",
            ),
            (
                "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->toThrow(); }\n",
                "E0720",
            ),
            (
                "use Doria\\Std\\Test\\AssertionError;\nfunction helper(): void { let $error = new AssertionError(\"x\"); }\n",
                "E0719",
            ),
        ] {
            open_stage31_document(&mut server, &source_uri, invalid);
            let diagnostics = server.documents[&source_uri].analysis.diagnostics();
            assert!(
                diagnostics.iter().any(|diagnostic| diagnostic.code == code),
                "{invalid}: {diagnostics:#?}"
            );
        }

        let utf16 = "use Doria\\Std\\Test\\expect;\nfunction helper(): void { echo \"😀\"; expect(1)->toEqual(); }\n";
        open_stage31_document(&mut server, &source_uri, utf16);
        let diagnostic = server.documents[&source_uri]
            .analysis
            .diagnostics()
            .iter()
            .find(|diagnostic| diagnostic.code == "E0717")
            .expect("UTF-16 matcher diagnostic");
        let lsp = diagnostic_to_lsp(&source_uri, utf16, diagnostic);
        let primary = diagnostic
            .labels
            .iter()
            .find(|label| label.role == LabelRole::Primary)
            .map_or(diagnostic.span, |label| label.span);
        let expected = byte_offset_to_position(utf16, primary.start);
        assert_ne!(primary.start, expected.character as usize);
        assert_eq!(lsp["range"]["start"]["line"], expected.line);
        assert_eq!(lsp["range"]["start"]["character"], expected.character);

        let repaired =
            "use Doria\\Std\\Test\\expect;\nfunction helper(): void { expect(1)->toEqual(1); }\n";
        open_stage31_document(&mut server, &source_uri, repaired);
        assert!(
            server.documents[&source_uri]
                .analysis
                .diagnostics()
                .is_empty(),
            "stale assertion diagnostics must clear after a valid overlay"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_assertion_effects_flow_through_cross_file_helpers() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("doria-lsp-assertion-graph-{nonce}"));
        fs::create_dir_all(root.join("tests")).unwrap();
        let root = root.canonicalize().unwrap();
        let helper_path = root.join("tests/assertions.doria");
        let consumer_path = root.join("tests/consumer.doria");
        let helper = "use Doria\\Std\\Test\\expect;\nfunction sharedAssertion(): void { expect(42)->toEqual(42); }\n";
        let consumer = "function consumer(): void { sharedAssertion(); }\n";
        fs::write(&helper_path, helper).unwrap();
        fs::write(&consumer_path, consumer).unwrap();

        let root_uri = file_uri::path_to_file_uri(&root);
        let helper_uri = file_uri::path_to_file_uri(&helper_path);
        let consumer_uri = file_uri::path_to_file_uri(&consumer_path);
        let mut project = project::test_project(
            &root,
            &["tests/assertions.doria", "tests/consumer.doria"],
            project::PackageSource::Path,
            &[],
        );
        for source in &mut project.packages[0].sources {
            source.scope = doriac::build_plan::SourceScope::Development;
        }
        for source in &mut project.tooling_build_plan.packages[0].sources {
            source.scope = doriac::build_plan::SourceScope::Development;
        }
        project.tooling_build_plan.selected_target.active_scopes = vec![
            doriac::build_plan::SourceScope::Main,
            doriac::build_plan::SourceScope::Development,
        ];

        let mut server = stage31_server(&[&root_uri]);
        server.projects.insert(root_uri, project);
        open_stage31_document(&mut server, &helper_uri, helper);
        open_stage31_document(&mut server, &consumer_uri, consumer);
        assert!(
            server.documents[&helper_uri]
                .analysis
                .diagnostics()
                .is_empty(),
            "{:?}",
            server.documents[&helper_uri].analysis.diagnostics()
        );
        assert!(
            server.documents[&consumer_uri]
                .analysis
                .diagnostics()
                .is_empty(),
            "{:?}",
            server.documents[&consumer_uri].analysis.diagnostics()
        );
        let hover = server
            .hover(Some(&params_at(
                &consumer_uri,
                consumer,
                consumer.find("sharedAssertion").unwrap(),
            )))
            .expect("cross-file assertion helper hover");
        let markdown = hover["contents"]["value"]
            .as_str()
            .expect("cross-file assertion helper markdown");
        assert!(markdown.contains("**Test assertions:**"));
        assert!(markdown.contains("Doria\\Std\\Test\\AssertionError"));
        assert!(!markdown.contains("throws AssertionError"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_assertion_completion_preserves_cross_file_callable_types() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("doria-lsp-assertion-completion-{nonce}"));
        fs::create_dir_all(root.join("tests")).unwrap();
        let root = root.canonicalize().unwrap();
        let helper_path = root.join("tests/items.doria");
        let consumer_path = root.join("tests/consumer.doria");
        let helper = "function makeItems(): List<int> { return [1, 2]; }\n";
        let consumer =
            "use Doria\\Std\\Test\\expect;\nfunction check(): void { expect(makeItems())->; }\n";
        fs::write(&helper_path, helper).unwrap();
        fs::write(&consumer_path, consumer).unwrap();

        let root_uri = file_uri::path_to_file_uri(&root);
        let helper_uri = file_uri::path_to_file_uri(&helper_path);
        let consumer_uri = file_uri::path_to_file_uri(&consumer_path);
        let mut project = project::test_project(
            &root,
            &["tests/items.doria", "tests/consumer.doria"],
            project::PackageSource::Path,
            &[],
        );
        for source in &mut project.packages[0].sources {
            source.scope = doriac::build_plan::SourceScope::Development;
        }
        for source in &mut project.tooling_build_plan.packages[0].sources {
            source.scope = doriac::build_plan::SourceScope::Development;
        }
        project.tooling_build_plan.selected_target.active_scopes = vec![
            doriac::build_plan::SourceScope::Main,
            doriac::build_plan::SourceScope::Development,
        ];

        let mut server = stage31_server(&[&root_uri]);
        server.projects.insert(root_uri, project);
        open_stage31_document(&mut server, &helper_uri, helper);
        open_stage31_document(&mut server, &consumer_uri, consumer);
        let offset = consumer.find("->;").unwrap() + 2;
        let labels = request_completion_labels(&server, &consumer_uri, consumer, offset);
        for expected in ["toBeEmpty", "toHaveCount", "toContain"] {
            assert!(labels.contains(expected), "missing {expected}: {labels:?}");
        }
        assert!(!labels.contains("toThrow"), "{labels:?}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initialized_registers_only_project_structure_watchers() {
        let mut output = Vec::new();
        register_project_watchers(&mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("client/registerCapability"));
        for path in [
            "Baton.toml",
            "Baton.lock",
            "*.doria",
            ".doria/build",
            "build/.baton",
        ] {
            assert!(output.contains(path));
        }
    }

    #[test]
    fn modified_doria_sources_schedule_project_rediscovery() {
        let root_uri = "file:///workspace".to_string();
        let mut server = Server {
            workspace_roots: vec![WorkspaceRoot {
                uri: root_uri.clone(),
                package: "workspace/project".to_string(),
            }],
            ..Server::default()
        };

        server.did_change_watched_files(Some(&json!({
            "changes": [{
                "uri": "file:///workspace/src/Changed.doria",
                "type": 2
            }]
        })));

        assert_eq!(
            server.project_discovery.pending_generation(&root_uri),
            Some(1)
        );
    }

    fn open_plain_document(server: &mut Server, uri: &str) {
        server
            .did_open(
                Some(&json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": "doria",
                        "version": 1,
                        "text": "function main(): void {}"
                    }
                })),
                &mut Vec::new(),
            )
            .unwrap();
    }

    #[test]
    fn a_project_below_the_opened_folder_is_discovered_from_its_document() {
        let root =
            std::env::temp_dir().join(format!("doria-lsp-nested-project-{}", std::process::id()));
        let project = root.join("examples/greeter");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join("Baton.toml"), "manifest-version = 2\n").unwrap();
        let folder_uri = normalize_root_uri(&file_uri::path_to_file_uri(&root));
        let project_uri = normalize_root_uri(&file_uri::path_to_file_uri(&project));
        let main_uri = file_uri::path_to_file_uri(&project.join("src/main.doria"));
        let mut server = Server {
            workspace_roots: vec![WorkspaceRoot {
                uri: folder_uri.clone(),
                package: "workspace/examples".to_string(),
            }],
            ..Server::default()
        };

        open_plain_document(&mut server, &main_uri);
        open_plain_document(&mut server, &main_uri);

        let roots = server
            .workspace_roots
            .iter()
            .map(|root| root.uri.as_str())
            .collect::<Vec<_>>();
        assert_eq!(roots, [folder_uri.as_str(), project_uri.as_str()]);
        assert_eq!(
            server.project_discovery.pending_generation(&project_uri),
            Some(1)
        );
        assert_eq!(
            server.graph_location(&main_uri).0,
            project_uri,
            "the nearest project root owns the document"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn members_of_an_opened_baton_workspace_are_not_discovered_twice() {
        let root =
            std::env::temp_dir().join(format!("doria-lsp-workspace-member-{}", std::process::id()));
        let member = root.join("members/app");
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(root.join("Baton.toml"), "manifest-version = 2\n").unwrap();
        fs::write(member.join("Baton.toml"), "manifest-version = 2\n").unwrap();
        let root_uri = normalize_root_uri(&file_uri::path_to_file_uri(&root));
        let member_uri = normalize_root_uri(&file_uri::path_to_file_uri(&member));
        let mut server = Server {
            workspace_roots: vec![WorkspaceRoot {
                uri: root_uri.clone(),
                package: "workspace/root".to_string(),
            }],
            ..Server::default()
        };

        open_plain_document(
            &mut server,
            &file_uri::path_to_file_uri(&member.join("src/main.doria")),
        );

        assert_eq!(server.workspace_roots.len(), 1);
        assert_eq!(
            server.project_discovery.pending_generation(&member_uri),
            None
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_project_that_cannot_load_is_a_visible_warning_naming_the_remedy() {
        let root =
            std::env::temp_dir().join(format!("doria-lsp-discovery-notice-{}", std::process::id()));
        let project = root.join("project");
        let loose = root.join("loose");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&loose).unwrap();
        fs::write(project.join("Baton.toml"), "manifest-version = 2\n").unwrap();

        let notices = project_discovery_failure_notices(
            &file_uri::path_to_file_uri(&project),
            baton_discovery::BATON_NOT_FOUND,
        );
        let methods = notices
            .iter()
            .map(|(method, _)| *method)
            .collect::<Vec<_>>();
        assert_eq!(methods, ["window/logMessage", "window/showMessage"]);
        let warning = &notices[1].1;
        assert_eq!(
            warning["type"], 2,
            "a warning, not an informational log line"
        );
        let text = warning["message"].as_str().unwrap();
        for expected in [
            "could not load the Baton project",
            "reported as unknown",
            "DORIA_BATON_PATH",
            "Tools | Refresh Doria Project",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }

        // A folder outside any Baton project is ordinary standalone editing.
        let quiet = project_discovery_failure_notices(
            &file_uri::path_to_file_uri(&loose),
            "Error[B0301]: No Baton Project Found",
        );
        assert_eq!(quiet.len(), 1);
        assert_eq!(quiet[0].0, "window/logMessage");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn new_expression_class_hover_shows_the_constructor_from_an_unopened_file() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("doria-lsp-constructor-hover-{nonce}"));
        fs::create_dir_all(root.join("src")).unwrap();
        // Only main.doria is opened; the classes it uses exist on disk alone,
        // as when their files are not open in an editor tab.
        fs::write(
            root.join("src/ApplicationConfig.doria"),
            "class ApplicationConfig { function __construct(string $name, internal writable int $width = 120, parameter int $height = 24) {} }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/Application.doria"),
            "class Application { function __construct(take ApplicationConfig $config) {} }\n",
        )
        .unwrap();
        let main = "function start(Application $app): void {}\nfunction main(): void { let $app = new Application(new ApplicationConfig(\"demo\")); start($app); let $config = new ApplicationConfig(\"second\"); let $second = new Application($config); start($second); }\n";
        let main_path = root.join("src/main.doria");
        fs::write(&main_path, main).unwrap();
        let root_uri = file_uri::path_to_file_uri(&root);
        let main_uri = file_uri::path_to_file_uri(&main_path);
        let mut server = stage31_server(&[&root_uri]);
        server.projects.insert(
            root_uri.clone(),
            project::test_project(
                &root,
                &[
                    "src/ApplicationConfig.doria",
                    "src/Application.doria",
                    "src/main.doria",
                ],
                project::PackageSource::Path,
                &[],
            ),
        );
        open_stage31_document(&mut server, &main_uri, main);
        assert!(
            server.documents[&main_uri]
                .analysis
                .diagnostics()
                .is_empty(),
            "{:?}",
            server.documents[&main_uri].analysis.diagnostics()
        );

        let hover_text = |offset: usize| {
            server
                .hover(Some(&params_at(&main_uri, main, offset)))
                .unwrap()["contents"]["value"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let application_constructor =
            "function Application::__construct(take ApplicationConfig $config)";
        let created = hover_text(main.find("new Application(").unwrap() + "new ".len());
        assert!(created.contains("class Application"), "{created}");
        assert!(created.contains(application_constructor), "{created}");
        assert!(
            !created.contains("$config): void"),
            "constructors render as declared: {created}"
        );
        assert!(
            !created.contains("Compiler-known"),
            "a project class is not compiler-known: {created}"
        );

        let nested = hover_text(main.find("new ApplicationConfig(").unwrap() + "new ".len());
        assert!(
            nested.contains(
                "function ApplicationConfig::__construct(string $name, internal writable int $width = 120, parameter int $height = 24)"
            ),
            "an unopened declaration reads as written, roles and defaults included: {nested}"
        );
        assert!(!nested.contains(application_constructor), "{nested}");

        let in_type_position = hover_text(main.find("Application $app").unwrap());
        assert!(
            in_type_position.contains("class Application"),
            "{in_type_position}"
        );
        assert!(
            !in_type_position.contains("__construct"),
            "only a `new` expression calls the constructor: {in_type_position}"
        );

        let arguments = main.find("new Application($config)").unwrap() + "new Application(".len();
        let help = server.signature_help(Some(&params_at(&main_uri, main, arguments)));
        assert_eq!(
            help["signatures"][0]["label"], application_constructor,
            "{help}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_inventory_replaces_watchers_with_exact_package_roots() {
        let root = std::env::temp_dir().join("doria-lsp-stage33-watchers");
        let project =
            project::test_project(&root, &["src/main.doria"], project::PackageSource::Git, &[]);
        let root_uri = file_uri::path_to_file_uri(&root);
        let mut server = Server {
            supports_dynamic_watching: true,
            ..Server::default()
        };
        let mut output = Vec::new();
        server
            .replace_project_watchers(&root_uri, Some(&project), &mut output)
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("client/registerCapability"));
        assert!(output.contains(&root_uri));
        assert!(output.contains("**/*.doria"));

        let mut replacement = Vec::new();
        server
            .replace_project_watchers(&root_uri, None, &mut replacement)
            .unwrap();
        assert!(String::from_utf8(replacement)
            .unwrap()
            .contains("client/unregisterCapability"));
    }

    #[test]
    fn native_testing_matcher_completion_uses_compiler_typed_candidates() {
        let uri = "file:///matcher-completion.doria";
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "int",
                &["not", "toEqual", "toBeGreaterThan", "toBeLessThan"],
                &["toContain", "toThrow"],
            ),
            (
                "bool",
                &["not", "toEqual", "toBeTrue", "toBeFalse"],
                &["toContain"],
            ),
            ("?int", &["not", "toBeNull"], &["toContain", "toThrow"]),
            (
                "string",
                &[
                    "not",
                    "toEqual",
                    "toContain",
                    "toStartWith",
                    "toEndWith",
                    "toBeEmpty",
                ],
                &["toHaveCount", "toThrow"],
            ),
            (
                "int[]",
                &["not", "toBeEmpty", "toHaveCount", "toContain"],
                &["toHaveKey"],
            ),
            (
                "Bytes",
                &["not", "toEqual", "toBeEmpty", "toHaveCount"],
                &["toContain"],
            ),
            (
                "List<int>",
                &["not", "toBeEmpty", "toHaveCount", "toContain"],
                &["toHaveKey"],
            ),
            (
                "List<Bytes>",
                &["not", "toBeEmpty", "toHaveCount"],
                &["toContain"],
            ),
            (
                "Dictionary<string, int>",
                &[
                    "not",
                    "toBeEmpty",
                    "toHaveCount",
                    "toHaveKey",
                    "toHaveValue",
                ],
                &["toContain"],
            ),
            (
                "Set<int>",
                &["not", "toBeEmpty", "toHaveCount", "toContain"],
                &["toHaveKey"],
            ),
            (
                "PriorityQueue<int>",
                &["not", "toBeEmpty", "toHaveCount", "toContain"],
                &["toHaveKey"],
            ),
            (
                "Deque<int>",
                &["not", "toBeEmpty", "toHaveCount", "toContain"],
                &["toHaveKey"],
            ),
            (
                "function(): void",
                &["not", "toThrow"],
                &["toContain", "toHaveCount"],
            ),
        ];
        for (ty, present, absent) in cases {
            let source = format!(
                "use Doria\\Std\\Test\\expect;\nfunction check({ty} $value): void {{ expect($value)->; }}\n"
            );
            let offset = source.find("->;").unwrap() + 2;
            let server = development_server(uri, &source);
            let labels = request_completion_labels(&server, uri, &source, offset);
            for expected in *present {
                assert!(
                    labels.contains(*expected),
                    "{ty} is missing {expected}: {labels:?}"
                );
            }
            for excluded in *absent {
                assert!(
                    !labels.contains(*excluded),
                    "{ty} unexpectedly offers {excluded}: {labels:?}"
                );
            }
        }

        let negated = "use Doria\\Std\\Test\\expect;\nfunction check(List<int> $value): void { expect($value)->not->; }\n";
        let server = development_server(uri, negated);
        let labels = request_completion_labels(
            &server,
            uri,
            negated,
            negated.find("not->;").unwrap() + "not->".len(),
        );
        assert!(!labels.contains("not"));
        assert!(labels.contains("toContain"));

        for source in [
            "use Doria\\Std\\Test\\expect as verify;\nfunction check(int $value): void { verify($value)->; }\n",
            "function check(int $value): void { Doria\\Std\\Test\\expect($value)->; }\n",
        ] {
            let server = development_server(uri, source);
            let labels =
                request_completion_labels(&server, uri, source, source.find("->;").unwrap() + 2);
            assert!(labels.contains("toEqual"), "{source}: {labels:?}");
        }

        let ordinary = "class Expectation { function custom(): void {} }\nfunction check(Expectation $value): void { $value->; }\n";
        let server = development_server(uri, ordinary);
        let labels =
            request_completion_labels(&server, uri, ordinary, ordinary.find("->;").unwrap() + 2);
        assert!(labels.contains("custom"));
        assert!(!labels.contains("not"));
        assert!(!labels.contains("toEqual"));
    }

    #[test]
    fn native_testing_import_completion_respects_compiler_source_scope() {
        let uri = "file:///test-import-completion.doria";
        let source = "use Doria\\Std\\Test\\";
        let development = development_server(uri, source);
        let labels = request_completion_labels(&development, uri, source, source.len());
        assert_eq!(
            labels,
            HashSet::from_iter([
                "AssertionError".to_string(),
                "describe".to_string(),
                "expect".to_string(),
                "fail".to_string(),
                "it".to_string(),
                "test".to_string(),
            ])
        );

        for (source, expected) in [
            ("use Doria\\Std\\Test\\exp", &["expect"][..]),
            (
                "use Doria\\Std\\Test\\{",
                &["AssertionError", "describe", "expect", "fail", "it", "test"][..],
            ),
            ("use Doria\\Std\\Test\\{describe, exp", &["expect"][..]),
            ("use Doria\\Std\\Test\\{describe, t", &["test"][..]),
        ] {
            let development = development_server(uri, source);
            let labels = request_completion_labels(&development, uri, source, source.len());
            assert_eq!(
                labels,
                expected.iter().map(|label| (*label).to_string()).collect(),
                "{source}"
            );
        }

        let mut main = Server::default();
        main.documents.insert(
            uri.to_string(),
            Document::new(uri, source.to_string(), Some(1)),
        );
        let labels = request_completion_labels(&main, uri, source, source.len());
        for excluded in ["AssertionError", "describe", "expect", "fail", "it", "test"] {
            assert!(!labels.contains(excluded));
        }
    }

    #[test]
    fn native_testing_hovers_explain_compiler_owned_testing_contracts() {
        let uri = "file:///native-testing-hover.doria";
        let source = r#"use Doria\Std\Test\{AssertionError, describe, expect, fail, it, test};

internal class Failure implements Error
{
    function __construct(string $message) {}
}

function inspect(
    List<int> $items,
    Dictionary<string, int> $values,
    function(): void throws Failure $operation,
): void {
    expect($items)->not->toBeEmpty();
    expect($items)->toHaveCount(1);
    expect($items)->toContain(1);
    expect($values)->toHaveKey("id");
    expect($values)->toHaveValue(1);
    expect($operation)->toThrow(function (Failure $error): void {
        echo $error->message;
    });
    Doria\Std\Test\expect(true)->toBeTrue();
}
"#;
        let server = development_server(uri, source);
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        let hover = |needle: &str| {
            let offset = source.find(needle).expect("hover needle");
            server
                .hover(Some(&params_at(uri, source, offset)))
                .expect("compiler-owned hover")["contents"]["value"]
                .as_str()
                .expect("hover markdown")
                .to_string()
        };

        let module = hover("Doria\\Std\\Test\\expect(true)");
        assert!(module.contains("Compiler-owned development-source testing module"));
        for (needle, expected) in [
            ("describe", "behavioral test suite"),
            ("it", "behavioral test"),
            ("test};", "behavioral test"),
            ("expect", "Compiler-Owned Ephemeral Expectation"),
            ("fail", "AssertionError"),
            ("AssertionError", "status 70"),
        ] {
            assert!(
                hover(needle).contains(expected),
                "missing {expected} for {needle}"
            );
        }

        let empty = hover("toBeEmpty");
        assert!(empty.contains("List<int>"));
        assert!(empty.contains("O(1)"));
        assert!(empty.contains("TestAssertion"));
        let count = hover("toHaveCount");
        assert!(count.contains("toHaveCount(int $expected): void"));
        assert!(count.contains("no test-only coercion"));
        assert!(hover("toContain").contains("List"));
        assert!(hover("toHaveKey").contains("Dictionary"));
        assert!(hover("toHaveValue").contains("Dictionary"));
        assert!(hover("not->").contains("may appear once"));
        let throwing = hover("toThrow");
        assert!(throwing.contains("zero-parameter function subject once"));
        assert!(throwing.contains("readonly"));
        assert!(throwing.contains("Fatal panic is not a checked Error"));
        assert!(throwing.contains("function(Failure): void"));
        for private in ["TypeId", "MIR", "__assertion", "descriptor address"] {
            assert!(!throwing.contains(private));
        }

        let ordinary = "class Matcher { function toHaveCount(int $value): void {} }\nfunction check(Matcher $matcher): void { $matcher->toHaveCount(1); }\n";
        let ordinary_server = development_server(uri, ordinary);
        let offset = ordinary.rfind("toHaveCount").unwrap();
        let ordinary_hover = ordinary_server
            .hover(Some(&params_at(uri, ordinary, offset)))
            .expect("ordinary method hover");
        let ordinary_hover = ordinary_hover["contents"]["value"].as_str().unwrap();
        assert!(ordinary_hover.contains("toHaveCount"), "{ordinary_hover}");
        assert!(!ordinary_hover.contains("TestAssertion"));
    }

    #[test]
    fn native_testing_symbols_and_navigation_preserve_authored_identity() {
        let first_uri = "file:///workspace/one/tests.doria";
        let second_uri = "file:///workspace/two/tests.doria";
        let source = r#"use Doria\Std\Test\{describe, expect, it};

internal class Failure implements Error
{
    function __construct(string $message) {}
}

function helper(): void {}

#[Test]
function lowLevel(): void {}

describe("🧪 suite", function (): void {
    it("same case", function (): void {
        helper();
        expect(function (): void { throw new Failure("x"); })
            ->toThrow(function (Failure $error): void {});
    });
});
"#;
        let context = |package: &str, source_name: &str| SourceSemanticContext {
            compilation: CompilationContext {
                edition: Edition::Doria2026,
                package: PackageIdentity::Named(package.to_string()),
                source: SourceIdentity(source_name.to_string()),
                unsafe_policy: UnsafePolicy::Allow,
            },
            scope: doriac::build_plan::SourceScope::Development,
            origin: doriac::build_plan::SourceOrigin::Explicit,
            generated_for: None,
        };
        let mut server = Server::default();
        server.documents.insert(
            first_uri.to_string(),
            Document::with_source_context(
                first_uri,
                source.to_string(),
                Some(1),
                context("acme/one", "acme/one:tests.doria"),
            ),
        );
        server.documents.insert(
            second_uri.to_string(),
            Document::with_source_context(
                second_uri,
                source.to_string(),
                Some(1),
                context("acme/two", "acme/two:tests.doria"),
            ),
        );
        server.rebuild_document_index();

        let symbols = server.document_symbols(Some(&json!({
            "textDocument": { "uri": first_uri }
        })));
        let roots = symbols.as_array().expect("document symbols");
        let suite = roots
            .iter()
            .find(|symbol| symbol["detail"] == "Behavioral Test Suite")
            .expect("suite symbol");
        assert_eq!(suite["name"], "🧪 suite");
        assert_eq!(suite["children"][0]["name"], "🧪 suite > same case");
        assert!(roots
            .iter()
            .any(|symbol| symbol["detail"] == "Low-Level Test" && symbol["name"] == "lowLevel"));
        assert!(!symbols.to_string().contains("__doria"));
        let suite_offset = source.find("describe(").unwrap();
        let expected_position = byte_offset_to_position(source, suite_offset);
        assert_eq!(
            suite["selectionRange"]["start"]["line"],
            expected_position.line
        );
        assert_eq!(
            suite["selectionRange"]["start"]["character"],
            expected_position.character
        );

        let workspace = server.workspace_symbols(Some(&json!({ "query": "same case" })));
        let names = workspace
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|symbol| symbol["name"].as_str())
            .collect::<HashSet<_>>();
        assert!(names.contains("acme/one :: 🧪 suite > same case"));
        assert!(names.contains("acme/two :: 🧪 suite > same case"));

        let compiler_member = source.find("describe").unwrap();
        assert_eq!(
            server.definition(Some(&params_at(first_uri, source, compiler_member))),
            Value::Null
        );
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": first_uri },
                "position": params_at(first_uri, source, compiler_member)["position"].clone(),
                "newName": "renamed",
            }))),
            Value::Null
        );
        let description = source.find("🧪 suite").unwrap();
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": first_uri },
                "position": params_at(first_uri, source, description)["position"].clone(),
                "newName": "renamed",
            }))),
            Value::Null
        );

        let error_use = source.rfind("Failure $error").unwrap();
        let error_definition = server.definition(Some(&params_at(first_uri, source, error_use)));
        assert_eq!(error_definition["uri"], first_uri);
        let helper_call = source.rfind("helper()").unwrap();
        let helper_definition = server.definition(Some(&params_at(first_uri, source, helper_call)));
        assert_eq!(helper_definition["uri"], first_uri);
    }

    #[test]
    fn stage35_contract_navigation_and_rename_use_compiler_origins() {
        let uri = "file:///workspace/contracts.doria";
        let source = "trait Auxiliary {} interface Root<T> { function render(T $value): int; } interface Child extends Root<int> {} class Report implements Child { function render(int $value): int { return $value; } } function call<T implements Child>(T $report): int { return $report->render(42); }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(
            server.documents[uri].analysis.diagnostics().is_empty(),
            "{:?}",
            server.documents[uri].analysis.diagnostics()
        );
        let declaration = source.find("render").unwrap();
        let interface_hover = server
            .hover(Some(&params_at(uri, source, source.find("Root").unwrap())))
            .unwrap();
        let documentation = interface_hover["contents"]["value"].as_str().unwrap();
        assert!(
            documentation.contains("conformance is checked after composition"),
            "{interface_hover}"
        );
        assert!(
            !documentation.contains("later implementation boundary"),
            "{interface_hover}"
        );
        let implementation = source.find("render(int").unwrap();
        let call = source.rfind("render").unwrap();
        let definitions = server.definition(Some(&params_at(uri, source, call)));
        assert_eq!(
            definitions[0]["range"]["start"],
            params_at(uri, source, declaration)["position"]
        );
        let implementations = server.implementation(Some(&params_at(uri, source, declaration)));
        assert_eq!(implementations.as_array().unwrap().len(), 1);
        assert_eq!(
            implementations[0]["range"]["start"],
            params_at(uri, source, implementation)["position"]
        );
        let references = server.references(Some(&params_at(uri, source, declaration)));
        assert_eq!(references.as_array().unwrap().len(), 3, "{references}");
        assert_eq!(
            server.references(Some(&params_at(uri, source, implementation))),
            references,
            "composition targets must retain the checked interface reference family"
        );
        let hover = server.hover(Some(&params_at(uri, source, call))).unwrap();
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("Declared requirement"),
            "{hover}"
        );
        let mut rename = params_at(uri, source, implementation);
        rename["newName"] = json!("draw");
        assert_eq!(server.rename(Some(&rename)), Value::Null);
    }

    #[test]
    fn stage35_interface_call_hovers_preserve_specialization_through_the_server() {
        let contract_uri = "file:///workspace/select.doria";
        let consumer_uri = "file:///workspace/consumer.doria";
        let contract = "namespace Api; /* unicode: 🧪 */ interface Select<T> { function choose<U>(T $value, U $other): U; }";
        for (receiver, access, result) in [
            ("Select<int>", "->", "string"),
            ("?Select<int>", "?->", "?string"),
            ("SharedReference<Select<int>>", "->", "string"),
        ] {
            for separate_files in [false, true] {
                let consumer = format!(
                    "function invoke({receiver} $view): {result} {{ return $view{access}choose(other: \"chosen\", value: 2); }}"
                );
                let mut server = stage31_server(&["file:///workspace"]);
                let (uri, source) = if separate_files {
                    open_stage31_document(&mut server, contract_uri, contract);
                    (
                        consumer_uri,
                        format!("namespace App; use Api\\Select; {consumer}"),
                    )
                } else {
                    (contract_uri, format!("{contract} {consumer}"))
                };
                open_stage31_document(&mut server, uri, &source);
                assert!(
                    server.documents[uri].analysis.diagnostics().is_empty(),
                    "{:?}",
                    server.documents[uri].analysis.diagnostics()
                );
                let call = source.rfind("choose").unwrap();
                let params = params_at(uri, &source, call);
                let hover = server.hover(Some(&params)).unwrap();
                let markdown = hover["contents"]["value"].as_str().unwrap();
                assert!(
                    markdown.contains("int $value, string $other): string"),
                    "{hover}"
                );
                assert!(!markdown.contains("T $value"), "{hover}");
                assert!(!markdown.contains("U $other"), "{hover}");
                assert!(markdown.contains("Declared requirement"), "{hover}");
                assert_eq!(hover["range"]["start"], params["position"]);
                let definitions = server.definition(Some(&params));
                assert_eq!(definitions[0]["uri"], contract_uri, "{definitions}");
            }
        }
    }

    #[test]
    fn stage35_alias_rename_and_references_preserve_cross_file_source_identity() {
        let trait_uri = "file:///workspace/formatting.doria";
        let class_uri = "file:///workspace/report.doria";
        let call_uri = "file:///workspace/consumer.doria";
        let trait_source =
            "namespace Api; trait Formatting { function render(): int { return 1; } }";
        let class_source = "namespace App; use Api\\Formatting; class Report { uses Formatting { Formatting::render as again; } }";
        let call_source = "namespace App; function read(Report $report): int { return $report->render() + $report->again(); }";
        let mut server = stage31_server(&["file:///workspace"]);
        for (uri, source) in [
            (trait_uri, trait_source),
            (class_uri, class_source),
            (call_uri, call_source),
        ] {
            open_stage31_document(&mut server, uri, source);
        }
        let alias = call_source.find("again()").unwrap();
        let mut params = params_at(call_uri, call_source, alias);
        let references = server.references(Some(&params));
        assert_eq!(references.as_array().map(Vec::len), Some(2), "{references}");
        assert!(references
            .as_array()
            .unwrap()
            .iter()
            .all(|reference| reference["uri"] != trait_uri));
        params["newName"] = json!("repeat");
        let rename = server.rename(Some(&params));
        assert_eq!(
            rename["changes"].as_object().map(serde_json::Map::len),
            Some(2),
            "{rename}"
        );
        let class_updated =
            apply_workspace_edits(class_source, &json!({ "edit": rename }), class_uri);
        let call_updated = apply_workspace_edits(call_source, &json!({ "edit": rename }), call_uri);
        assert!(class_updated.contains("Formatting::render as repeat"));
        assert!(call_updated.contains("$report->render() + $report->repeat()"));
        for (uri, text) in [(class_uri, class_updated), (call_uri, call_updated)] {
            server
                .did_change(
                    Some(&json!({ "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": text }] })),
                    &mut Vec::new(),
                )
                .unwrap();
        }
        for uri in [trait_uri, class_uri, call_uri] {
            assert!(
                server.documents[uri].analysis.diagnostics().is_empty(),
                "{uri}: {:?}",
                server.documents[uri].analysis.diagnostics()
            );
        }
        let source = server.documents[call_uri].text.clone();
        let mut params = params_at(call_uri, &source, source.find("repeat()").unwrap());
        params["newName"] = json!("render");
        assert_eq!(
            server.rename(Some(&params)),
            Value::Null,
            "member collision"
        );
        params["newName"] = json!("onceMore");
        server
            .source_edit_policies
            .insert(class_uri.to_string(), SourceEditPolicy::DependencyCache);
        assert_eq!(
            server.rename(Some(&params)),
            Value::Null,
            "readonly alias declaration"
        );
        let references = server.references(Some(&params));
        assert_eq!(
            references.as_array().map(Vec::len),
            Some(2),
            "readonly sources remain navigable: {references}"
        );
    }

    #[test]
    fn stage35_trait_requirement_navigation_uses_checked_composer_obligations() {
        let uri = "file:///workspace/required.doria";
        let source = "trait Required<T> { function value(): T; } class Number { uses Required<int>; function value(): int { return 1; } } class Word { uses Required<string>; function value(): string { return \"text\"; } }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let implementations = server.implementation(Some(&params_at(
            uri,
            source,
            source.find("value()").unwrap(),
        )));
        assert_eq!(
            implementations.as_array().map(Vec::len),
            Some(2),
            "{implementations}"
        );
        for needle in ["value(): int", "value(): string"] {
            let expected = params_at(uri, source, source.find(needle).unwrap())["position"].clone();
            assert!(
                implementations
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|location| location["range"]["start"] == expected),
                "{implementations}"
            );
        }
    }

    #[test]
    fn stage35_adaptation_completion_uses_candidates_and_recovers_project_context() {
        let trait_uri = "file:///workspace/formatting.doria";
        let uri = "file:///workspace/report.doria";
        let trait_source = "namespace Api; trait Formatting<T> { function render(T $value): T { return $value; } function required(): int; int $count = 1; }";
        let source = "namespace App; use Api\\Formatting as Source; class Report { uses Source<int> { Source<int>::render as again; } function required(): int { return 1; } }";
        for incomplete in [false, true] {
            let mut server = stage31_server(&["file:///workspace"]);
            open_stage31_document(&mut server, trait_uri, trait_source);
            let source = if incomplete {
                source.replace("render as again;", "")
            } else {
                source.to_owned()
            };
            open_stage31_document(&mut server, uri, &source);
            let offset = source.find("Source<int>::").unwrap() + "Source<int>::".len();
            let completions = server.completion(Some(&params_at(uri, &source, offset)));
            let items = completions["items"].as_array().unwrap();
            let render = items
                .iter()
                .find(|item| item["label"] == "render")
                .unwrap_or_else(|| {
                    panic!(
                        "implemented candidate, incomplete={incomplete}: {completions}; {:?}",
                        server.documents[uri].analysis.diagnostics()
                    )
                });
            assert!(
                render["detail"]
                    .as_str()
                    .unwrap()
                    .contains("int $value): int"),
                "{render}"
            );
            assert!(
                items
                    .iter()
                    .all(|item| item["label"] != "required" && item["label"] != "count"),
                "{completions}"
            );
        }
    }

    #[test]
    fn stage35_nested_adaptation_completion_keeps_both_generic_contexts() {
        let uri = "file:///workspace/nested.doria";
        let source = "trait Leaf<T> { function value(T $value): T { return $value; } } trait Wrapped<T> { uses Leaf<T> { Leaf<T>::value as converted; } } class Numbers { uses Wrapped<int>; } class Words { uses Wrapped<string>; }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let offset = source.find("Leaf<T>::value").unwrap() + "Leaf<T>::".len();
        let completions = server.completion(Some(&params_at(uri, source, offset)));
        let values = completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["label"] == "value")
            .collect::<Vec<_>>();
        assert_eq!(values.len(), 2, "{completions}");
        for signature in ["int $value): int", "string $value): string"] {
            assert!(
                values
                    .iter()
                    .any(|item| item["detail"].as_str().unwrap().contains(signature)),
                "{completions}"
            );
        }
    }

    #[test]
    fn stage35_adaptation_navigation_keeps_excluded_method_origins() {
        let uri = "file:///workspace/contracts.doria";
        let source = include_str!("../../editors/fixtures/stage35-contracts.doria");
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(
            server.documents[uri].analysis.diagnostics().is_empty(),
            "{:?}",
            server.documents[uri].analysis.diagnostics()
        );
        for (trait_header, adaptation) in [
            ("trait Format<T>", "Format<int>::render insteadof"),
            ("trait Alternative<T>", "Alternative<int>::render as"),
        ] {
            let start = source.find(trait_header).unwrap();
            let declaration = start + source[start..].find("render(").unwrap();
            let offset = source.find(adaptation).unwrap() + adaptation.find("render").unwrap();
            let definitions = server.definition(Some(&params_at(uri, source, offset)));
            assert!(
                definitions.as_array().unwrap().iter().any(|location| {
                    location["uri"] == uri
                        && location["range"]["start"]
                            == params_at(uri, source, declaration)["position"]
                }),
                "{definitions}"
            );
        }
    }

    #[test]
    fn stage35_shared_trait_body_preserves_cross_file_contexts_after_unsaved_edits() {
        let trait_uri = "file:///workspace/values.doria";
        let first_uri = "file:///workspace/first.doria";
        let second_uri = "file:///workspace/second.doria";
        let source = "namespace Api; trait Values<T> { function value(T $value): T { return $value; } function again(T $value): T { return $this->value($value); } }";
        let first = "namespace App; use Api\\Values; class First { uses Values<int>; }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, trait_uri, source);
        open_stage31_document(&mut server, first_uri, first);
        for ty in ["string", "float64"] {
            let second =
                format!("namespace App; use Api\\Values; class Second {{ uses Values<{ty}>; }}");
            if ty == "string" {
                open_stage31_document(&mut server, second_uri, &second);
            } else {
                server
                    .did_change(
                        Some(&json!({
                            "textDocument": { "uri": second_uri, "version": 2 },
                            "contentChanges": [{ "text": second }],
                        })),
                        &mut Vec::new(),
                    )
                    .unwrap();
            }
            for uri in [trait_uri, first_uri, second_uri] {
                assert!(
                    server.documents[uri].analysis.diagnostics().is_empty(),
                    "{:?}",
                    server.documents[uri].analysis.diagnostics()
                );
            }
            let offset = source.find("->value").unwrap() + 2;
            let params = params_at(trait_uri, source, offset);
            let hover = server.hover(Some(&params)).unwrap();
            let markdown = hover["contents"]["value"].as_str().unwrap();
            let display_type = if ty == "float64" { "float" } else { ty };
            for expected in [
                "App\\First::again".to_string(),
                "App\\Second::again".to_string(),
                "int $value): int".to_string(),
                format!("{display_type} $value): {display_type}"),
            ] {
                assert!(markdown.contains(&expected), "{hover}");
            }
            if ty == "float64" {
                assert!(!markdown.contains("string $value"), "{hover}");
            }
            let help =
                server.signature_help(Some(&params_at(trait_uri, source, offset + "value(".len())));
            assert_eq!(help["signatures"].as_array().unwrap().len(), 2, "{help}");
            let definitions = server.definition(Some(&params));
            let locations = definitions.as_array().unwrap();
            for uri in [trait_uri, first_uri, second_uri] {
                assert!(
                    locations.iter().any(|location| location["uri"] == uri),
                    "{definitions}"
                );
            }
        }
    }

    #[test]
    fn stage35_generic_alias_hover_uses_call_site_substitutions() {
        let uri = "file:///workspace/generic-alias.doria";
        let source = "trait Mapping<T> { function replace<U>(take U $value): U { return $value; } } class Mapper { uses Mapping<int> { Mapping<int>::replace as convert; } } function invoke(Mapper $mapper): string { return $mapper->convert(\"text\"); }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(
            server.documents[uri].analysis.diagnostics().is_empty(),
            "{:?}",
            server.documents[uri].analysis.diagnostics()
        );
        let offset = source.rfind("convert(").unwrap();
        let hover = server.hover(Some(&params_at(uri, source, offset))).unwrap();
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(
            markdown.contains("convert<U>(take string $value): string"),
            "{hover}"
        );
        assert!(!markdown.contains("#trait"), "{hover}");
        let completions = server.completion(Some(&params_at(uri, source, offset)));
        let items = completions["items"].as_array().unwrap();
        assert!(
            items.iter().any(|item| item["label"] == "convert"
                && item["detail"]
                    .as_str()
                    .unwrap()
                    .contains("convert<U>(take U $value): U")),
            "{completions}"
        );
        for private in ["#trait", "ExpansionId("] {
            assert!(!completions.to_string().contains(private), "{completions}");
        }
        let signature = server.documents[uri]
            .analysis
            .signature_help_at_offset(source.find("\"text\"").unwrap())
            .unwrap();
        assert!(
            signature[0].label.contains("take string $value): string"),
            "{signature:?}"
        );
    }

    #[test]
    fn stage35_static_completion_preserves_project_and_composer_context() {
        let trait_uri = "file:///workspace/state.doria";
        let trait_source = "namespace Api; trait State { const string LABEL = \"ready\"; static writable int $count = 0; static function name(): string { return \"ready\"; } internal static function hidden(): void {} function read(): int { return 1; } }";
        let class_uri = "file:///workspace/report.doria";
        let class_source = "namespace App; use Api\\State; open class Report { uses State { State::name as displayName; } static function total(): int { return self::count; } } class Child extends Report { function inspect(): void { echo parent::displayName(); } }";
        let consumer_uri = "file:///workspace/client.doria";
        let consumer = "namespace Client; use App\\Report as View; function invoke(): void { echo View::displayName(); }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, trait_uri, trait_source);
        open_stage31_document(&mut server, class_uri, class_source);
        open_stage31_document(&mut server, consumer_uri, consumer);
        for (uri, source, access, internal, instance) in [
            (consumer_uri, consumer, "View::", false, false),
            (class_uri, class_source, "self::", true, false),
            (class_uri, class_source, "parent::", false, true),
        ] {
            assert!(
                server.documents[uri].analysis.diagnostics().is_empty(),
                "{:?}",
                server.documents[uri].analysis.diagnostics()
            );
            let offset = source.find(access).unwrap() + access.len();
            let labels = request_completion_labels(&server, uri, source, offset);
            for expected in ["name", "displayName", "count", "LABEL"] {
                assert!(labels.contains(expected), "{labels:?}");
            }
            assert_eq!(labels.contains("hidden"), internal, "{labels:?}");
            assert_eq!(labels.contains("read"), instance, "{labels:?}");
            assert!(!labels.contains("$count"), "{labels:?}");
        }
        let incomplete = consumer.replace("View::displayName()", "View::");
        open_stage31_document(&mut server, consumer_uri, &incomplete);
        let labels = request_completion_labels(
            &server,
            consumer_uri,
            &incomplete,
            incomplete.find("View::").unwrap() + "View::".len(),
        );
        assert!(labels.contains("displayName"), "{labels:?}");
        assert!(labels.contains("count"), "{labels:?}");
        assert!(!labels.contains("hidden"), "{labels:?}");
    }

    #[test]
    fn stage35_composition_navigation_preserves_authored_and_alias_origins() {
        let trait_uri = "file:///workspace/format.doria";
        let trait_source =
            "namespace Api; trait Format { function render(): string { return \"text\"; } }";
        let uri = "file:///workspace/report.doria";
        let source = "namespace App; use Api\\Format; class Report { uses Format { Format::render as draw; } } function invoke(Report $report): void { echo $report->render(); echo $report->draw(); }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, trait_uri, trait_source);
        open_stage31_document(&mut server, uri, source);
        let diagnostics = server.documents[uri].analysis.diagnostics();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let declaration = params_at(
            trait_uri,
            trait_source,
            trait_source.find("render").unwrap(),
        );
        let alias = params_at(uri, source, source.find("draw").unwrap());
        for offset in [
            source.find("render").unwrap(),
            source.rfind("render").unwrap(),
            source.find("draw").unwrap(),
            source.rfind("draw").unwrap(),
        ] {
            let definitions = server.definition(Some(&params_at(uri, source, offset)));
            let locations = definitions.as_array().unwrap();
            assert!(
                locations.iter().any(|location| {
                    location["uri"] == trait_uri
                        && location["range"]["start"] == declaration["position"]
                }),
                "{definitions}"
            );
            if source[offset..].starts_with("draw") {
                assert!(
                    locations.iter().any(|location| {
                        location["uri"] == uri && location["range"]["start"] == alias["position"]
                    }),
                    "{definitions}"
                );
            }
            let distinct = locations
                .iter()
                .map(Value::to_string)
                .collect::<std::collections::HashSet<_>>();
            assert_eq!(distinct.len(), locations.len(), "{definitions}");
        }
    }

    #[test]
    fn stage35_erased_calls_follow_unsaved_requirements_and_utf16_origins() {
        let contract_uri = "file:///workspace/runtime-contract.doria";
        let consumer_uri = "file:///workspace/runtime-consumer.doria";
        let contract = "namespace Api; /* 🧪 */ interface Read { function read(int $value): int; }";
        let consumer = "namespace App; use Api\\Read; function invoke(Read $view): int { return $view->read(value: 7); }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, contract_uri, contract);
        open_stage31_document(&mut server, consumer_uri, consumer);
        assert!(server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .is_empty());
        let declaration = contract.find("read(").unwrap();
        let call = consumer.find("read(").unwrap();
        let definitions = server.definition(Some(&params_at(consumer_uri, consumer, call)));
        assert_eq!(definitions[0]["uri"], contract_uri, "{definitions}");
        assert_eq!(
            definitions[0]["range"]["start"],
            params_at(contract_uri, contract, declaration)["position"]
        );
        let signature = server.documents[consumer_uri]
            .analysis
            .signature_help_at_offset(consumer.find("7)").unwrap())
            .unwrap();
        assert!(signature[0].label.contains("int $value"), "{signature:?}");
        let changed = contract.replace("$value", "$renamed");
        open_stage31_document(&mut server, contract_uri, &changed);
        assert!(!server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .is_empty());
        let signature = server.documents[consumer_uri]
            .analysis
            .signature_help_at_offset(consumer.find("7)").unwrap())
            .unwrap();
        assert!(signature[0].label.contains("$renamed"), "{signature:?}");
        open_stage31_document(&mut server, contract_uri, contract);
        assert!(server.documents[consumer_uri]
            .analysis
            .diagnostics()
            .is_empty());
        let symbols = server.workspace_symbols(Some(&json!({ "query": "__doria" })));
        assert_eq!(symbols, json!([]));
    }

    #[test]
    fn stage35_authored_trait_members_have_hovers_without_composer_layout() {
        let uri = "file:///workspace/trait-members.doria";
        let source = "trait Local { const int DEFAULT = 1; writable int $value = 0; function read(): int { return $this->value; } }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        for (token, signature) in [("DEFAULT", "Local::DEFAULT"), ("$value", "int $value")] {
            let hover = server
                .hover(Some(&params_at(uri, source, source.find(token).unwrap())))
                .unwrap();
            assert!(
                hover["contents"]["value"]
                    .as_str()
                    .unwrap()
                    .contains(signature),
                "{hover}"
            );
        }
    }

    #[test]
    fn stage35_declaration_context_completion_filters_kinds() {
        let definitions_uri = "file:///workspace/contracts.doria";
        let definitions = "interface Read<T> {} trait Format<T> {} open class Base {}";
        for (source, included, excluded) in [
            ("class Report implements ", "Read", "Format"),
            ("interface Child extends ", "Read", "Base"),
            ("class Report { uses ", "Format", "Read"),
        ] {
            let uri = "file:///workspace/current.doria";
            let mut server = stage31_server(&["file:///workspace"]);
            open_stage31_document(&mut server, definitions_uri, definitions);
            open_stage31_document(&mut server, uri, source);
            let completions = server.completion(Some(&params_at(uri, source, source.len())));
            let items = completions["items"].as_array().unwrap();
            assert!(
                items.iter().any(|item| item["label"] == included),
                "{completions}"
            );
            assert!(
                !items.iter().any(|item| item["label"] == excluded),
                "{completions}"
            );
        }
    }

    #[test]
    fn stage35_contract_arguments_preserve_ordinary_type_completions() {
        let uri = "file:///workspace/current.doria";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(
            &mut server,
            "file:///workspace/types.doria",
            "interface Read<T> {} interface Pair<T, U> {} trait Format<T> {} class Value {} open class Parent<T> {}",
        );
        for source in [
            "class Report<T> implements Read<",
            "class Report<T> extends Parent<",
            "class Report<T> implements Read<Val",
            "interface Report<T> extends Read<",
            "class Report<T> { uses Format<",
            "class Report<T> implements Pair<List<int>, ",
            "class Report<T> implements Pair<List<List<int>>, ",
            "class Report<T> implements Pair<List<",
        ] {
            open_stage31_document(&mut server, uri, source);
            let labels = request_completion_labels(&server, uri, source, source.len());
            for expected in ["int", "string", "Value", "T"] {
                assert!(
                    labels.contains(expected),
                    "missing {expected} in {source}: {labels:?}"
                );
            }
        }
        for source in [
            "class Report implements Read<List<int>>, ",
            "interface Report extends Read<List<List<int>>>, ",
        ] {
            open_stage31_document(&mut server, uri, source);
            let labels = request_completion_labels(&server, uri, source, source.len());
            assert!(labels.contains("Read"), "{labels:?}");
            assert!(!labels.contains("Value"), "{labels:?}");
        }
    }

    #[test]
    fn stage35_unsaved_parent_edits_refresh_conformance_and_utf16_origins() {
        let contract_uri = "file:///workspace/contract.doria";
        let class_uri = "file:///workspace/report.doria";
        let contract =
            "namespace Api; /* 🧪 */ interface Contract { function run(int $value): int; }";
        let class = "namespace App; use Api\\Contract as Work; class Report implements Work { function run(int $value): int { return $value; } }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, contract_uri, contract);
        open_stage31_document(&mut server, class_uri, class);
        assert!(server.documents[class_uri]
            .analysis
            .diagnostics()
            .is_empty());
        let requirement = contract.find("run").unwrap();
        let targets = server.implementation(Some(&params_at(contract_uri, contract, requirement)));
        assert_eq!(targets[0]["uri"], class_uri);
        let changed = contract.replace("int $value", "int $renamed");
        open_stage31_document(&mut server, contract_uri, &changed);
        let diagnostics = server.documents[class_uri].analysis.diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "E0755"),
            "{diagnostics:?}"
        );
        assert_eq!(
            server.implementation(Some(&params_at(contract_uri, &changed, requirement))),
            json!([])
        );
        open_stage31_document(&mut server, contract_uri, contract);
        assert!(server.documents[class_uri]
            .analysis
            .diagnostics()
            .is_empty());
        let mut query = params_at(class_uri, class, class.find("run").unwrap());
        query["context"] = json!({ "includeDeclaration": true });
        let references = server.references(Some(&query));
        assert!(
            references
                .as_array()
                .unwrap()
                .iter()
                .any(|location| location["uri"] == contract_uri
                    && location["range"]["start"]
                        == params_at(contract_uri, contract, requirement)["position"]),
            "{references}"
        );
    }

    #[test]
    fn stage34_completion_uses_compiler_owned_open_class_facts() {
        let base_uri = "file:///workspace/base.doria";
        let child_uri = "file:///workspace/child.doria";
        let base = "namespace Domain; open class Base<T> {} class Closed {}";
        let child = "namespace App; use Domain\\Base; class Child extends ";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, base_uri, base);
        open_stage31_document(&mut server, child_uri, child);

        let completion = server.completion(Some(&params_at(child_uri, child, child.len())));
        let items = completion["items"].as_array().expect("extends completions");
        let base = items
            .iter()
            .find(|item| item["label"] == "Base")
            .unwrap_or_else(|| panic!("open imported parent: {items:#?}"));
        assert_eq!(base["insertTextFormat"], 2);
        assert!(base["insertText"].as_str().unwrap().contains("<${1:T}>"));
        assert!(!items.iter().any(|item| item["label"] == "Closed"));
        assert!(!items.iter().any(|item| item["label"] == "Child"));
    }

    #[test]
    fn stage34_override_completion_preserves_contract_and_omits_defaults() {
        let uri = "file:///workspace/override.doria";
        let source = r#"class StorageError implements Error { string $message = "storage"; }
open class Model
{
    open writable function save<T implements Displayable>(take T $value, int $retries = 3): string throws StorageError { return "ok"; }
}
class Post extends Model
{

}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let offset = source.find("\n\n}").unwrap() + 1;
        let completion = server.completion(Some(&params_at(uri, source, offset)));
        let save = completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == "save")
            .expect("override candidate");
        let inserted = save["insertText"].as_str().expect("override snippet");
        assert!(inserted.contains("override writable function save<T implements Displayable>"));
        assert!(inserted.contains("take T $value, int $retries"));
        assert!(inserted.contains(": string throws StorageError"));
        assert!(!inserted.contains("= 3"));
        assert!(!inserted.contains("open override"));
    }

    #[test]
    fn stage34_override_completion_is_not_offered_inside_a_method_body() {
        let uri = "file:///workspace/override-method.doria";
        let source = r#"open class Model
{
    open function save(): void {}
}
class Post extends Model
{
    function work(): void
    {

    }
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let offset = source.find("\n\n    }").unwrap() + 1;
        let completion = server.completion(Some(&params_at(uri, source, offset)));
        assert!(completion["items"]
            .as_array()
            .is_none_or(|items| !items.iter().any(|item| item["label"] == "save")));
    }

    #[test]
    fn stage34_parent_completion_respects_instance_static_and_lifecycle_contexts() {
        let uri = "file:///workspace/parent-completion.doria";
        let source = r#"open class Grand
{
    function rootValue(): int { return 1; }
    static function rootCount(): int { return 1; }
}
open class Base extends Grand
{
    const int LIMIT = 1;
    static int $total = 0;
    function __construct() {}
    function __destruct() {}
    function value(): int { return 1; }
    static function count(): int { return 1; }
}
class Child extends Base
{
    function __construct() { parent::__construct(); }
    function value(): int { return parent::value(); }
    static function count(): int { return parent::count(); }
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let constructor = source.find("parent::__construct").unwrap() + "parent::".len();
        let constructor_labels = request_completion_labels(&server, uri, source, constructor);
        assert!(constructor_labels.contains("__construct"));
        assert!(!constructor_labels.contains("__destruct"));

        let instance = source.find("parent::value").unwrap() + "parent::".len();
        let instance_labels = request_completion_labels(&server, uri, source, instance);
        assert!(instance_labels.contains("value"));
        assert!(instance_labels.contains("count"));
        assert!(instance_labels.contains("LIMIT"));
        assert!(instance_labels.contains("rootValue"));
        assert!(instance_labels.contains("rootCount"));

        let static_call = source.find("parent::count").unwrap() + "parent::".len();
        let static_labels = request_completion_labels(&server, uri, source, static_call);
        assert!(!static_labels.contains("value"));
        assert!(static_labels.contains("count"));
        assert!(static_labels.contains("LIMIT"));
        assert!(!static_labels.contains("rootValue"));
        assert!(static_labels.contains("rootCount"));
    }

    #[test]
    fn stage34_hover_explains_hierarchy_and_direct_parent_dispatch() {
        let uri = "file:///workspace/hover.doria";
        let source = r#"open class Base {
    open function value(): int { return 1; }
    function fixed(): int { return 2; }
}
class Child extends Base { override function value(): int { return parent::value(); } }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);

        let base = server
            .hover(Some(&params_at(uri, source, source.find("Base").unwrap())))
            .unwrap();
        assert!(base["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Subclassing:** Permitted"));
        let child = server
            .hover(Some(&params_at(uri, source, source.find("Child").unwrap())))
            .unwrap();
        assert!(child["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Direct Parent:** `Base`"));
        let parent_call = source.find("parent::value").unwrap() + "parent::".len();
        let hover = server
            .hover(Some(&params_at(uri, source, parent_call)))
            .unwrap();
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("Base::value"));
        assert!(markdown.contains("bypasses virtual dispatch"));
        assert!(!markdown.contains("vtable"));

        for (declaration, prefix, dispatch) in [
            ("open function value", "open function ", "Virtual"),
            ("override function value", "override function ", "Virtual"),
            ("function fixed", "function ", "Direct"),
            (
                "parent::value",
                "parent::",
                "Direct parent implementation (virtual dispatch bypassed)",
            ),
        ] {
            let offset = source.find(declaration).unwrap() + prefix.len();
            let indexed = server.document_index.hover(uri, offset).unwrap();
            assert!(
                indexed
                    .markdown
                    .contains(&format!("**Source Dispatch:** {dispatch}")),
                "{}",
                indexed.markdown
            );
            assert!(!indexed.markdown.contains("**Dispatch:**"));
        }
    }

    #[test]
    fn stage34_definition_keeps_exact_and_inherited_targets_distinct() {
        let uri = "file:///workspace/definition.doria";
        let source = r#"open class Base
{
    const int LIMIT = 2;
    static int $total = 3;
    int $id = 1;
    open function value(): int { return $this->id; }
}
class Child extends Base
{
    override function value(): int { return parent::value() + $this->id; }
    static function count(): int { return self::total + self::LIMIT; }
}
function main(): void { let $child = new Child(); echo $child->value(); }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let override_name =
            source.find("override function value").unwrap() + "override function ".len();
        let own = server.definition(Some(&params_at(uri, source, override_name)));
        assert_eq!(
            own["range"]["start"],
            params_at(uri, source, override_name)["position"]
        );
        let parent_call = source.find("parent::value").unwrap() + "parent::".len();
        let parent = server.definition(Some(&params_at(uri, source, parent_call)));
        let root_name = source.find("open function value").unwrap() + "open function ".len();
        assert_eq!(
            parent["range"]["start"],
            params_at(uri, source, root_name)["position"]
        );
        let inherited_property = source.rfind("$this->id").unwrap() + "$this->".len();
        let property = server.definition(Some(&params_at(uri, source, inherited_property)));
        let property_name = source.find("$id").unwrap();
        assert_eq!(
            property["range"]["start"],
            params_at(uri, source, property_name)["position"]
        );
        let inherited_static = source.rfind("self::total").unwrap() + "self::".len();
        let static_property = server.definition(Some(&params_at(uri, source, inherited_static)));
        let static_property_name = source.find("$total").unwrap();
        assert_eq!(
            static_property["range"]["start"],
            params_at(uri, source, static_property_name)["position"]
        );
        let inherited_constant = source.rfind("self::LIMIT").unwrap() + "self::".len();
        let constant = server.definition(Some(&params_at(uri, source, inherited_constant)));
        let constant_name = source.find("LIMIT").unwrap();
        assert_eq!(
            constant["range"]["start"],
            params_at(uri, source, constant_name)["position"]
        );
    }

    #[test]
    fn stage34_virtual_references_and_rename_cover_the_complete_slot_family() {
        let uri = "file:///workspace/rename.doria";
        let source = r#"open class Base { open function value(): int { return 1; } }
class Child extends Base { override function value(): int { return parent::value(); } }
function main(): void { Base $base = new Child(); echo $base->value(); }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let root = source.find("open function value").unwrap() + "open function ".len();
        let references = server.references(Some(&params_at(uri, source, root)));
        assert_eq!(references.as_array().map(Vec::len), Some(4));
        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": uri },
            "position": params_at(uri, source, root)["position"].clone(),
            "newName": "measure",
        })));
        assert_eq!(rename["changes"][uri].as_array().map(Vec::len), Some(4));
        assert!(rename["changes"][uri]
            .as_array()
            .unwrap()
            .iter()
            .all(|edit| edit["newText"] == "measure"));
    }

    #[test]
    fn stage34_virtual_families_are_scoped_to_their_compilation_graph() {
        let first_uri = "file:///first/source.doria";
        let second_uri = "file:///second/source.doria";
        let source = r#"open class Base { open function value(): int { return 1; } }
class Child extends Base { override function value(): int { return parent::value(); } }
function main(): void { Base $base = new Child(); echo $base->value(); }
"#;
        let mut server = stage31_server(&["file:///first", "file:///second"]);
        open_stage31_document(&mut server, first_uri, source);
        open_stage31_document(&mut server, second_uri, source);
        let root = source.find("open function value").unwrap() + "open function ".len();

        let references = server.references(Some(&params_at(first_uri, source, root)));
        let references = references.as_array().expect("virtual references");
        assert_eq!(references.len(), 4);
        assert!(references
            .iter()
            .all(|reference| reference["uri"] == first_uri));

        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": first_uri },
            "position": params_at(first_uri, source, root)["position"].clone(),
            "newName": "measure",
        })));
        assert_eq!(
            rename["changes"][first_uri].as_array().map(Vec::len),
            Some(4)
        );
        assert!(rename["changes"].get(second_uri).is_none());
    }

    #[test]
    fn stage34_virtual_rename_preserves_graph_and_source_edit_safety() {
        let uri = "file:///workspace/safety.doria";
        let source = r#"open class Base { open function value(): int { return 1; } }
class Child extends Base { override function value(): int { return parent::value(); } }
class Broken extends Vendor\Missing {}
"#;
        let root = source.find("open function value").unwrap() + "open function ".len();
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let rename = |server: &Server| {
            server.rename(Some(&json!({
                "textDocument": { "uri": uri },
                "position": params_at(uri, source, root)["position"].clone(),
                "newName": "measure",
            })))
        };
        assert_eq!(
            rename(&server),
            Value::Null,
            "incomplete graph must refuse rename"
        );

        let complete = source.replace("class Broken extends Vendor\\Missing {}", "");
        open_stage31_document(&mut server, uri, &complete);
        server
            .source_edit_policies
            .insert(uri.to_string(), SourceEditPolicy::Generated);
        assert_eq!(
            rename(&server),
            Value::Null,
            "generated source must refuse rename"
        );
        server
            .source_edit_policies
            .insert(uri.to_string(), SourceEditPolicy::DependencyCache);
        assert_eq!(
            rename(&server),
            Value::Null,
            "dependency source must refuse rename"
        );
    }

    #[test]
    fn stage34_cross_file_hierarchy_uses_one_compiler_graph() {
        let base_uri = "file:///workspace/base-cross-file.doria";
        let child_uri = "file:///workspace/child-cross-file.doria";
        let base = "open class Base { open function value(): int { return 1; } }";
        let child = "class Child extends Base { override function value(): int { return parent::value(); } }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, base_uri, base);
        open_stage31_document(&mut server, child_uri, child);

        let parent_type = child.find("Base").unwrap();
        assert_eq!(
            server.definition(Some(&params_at(child_uri, child, parent_type)))["uri"],
            base_uri
        );
        let parent_call = child.find("parent::value").unwrap() + "parent::".len();
        assert_eq!(
            server.definition(Some(&params_at(child_uri, child, parent_call)))["uri"],
            base_uri
        );
        let root = base.find("value").unwrap();
        let references = server.references(Some(&params_at(base_uri, base, root)));
        assert_eq!(references.as_array().map(Vec::len), Some(3));

        let base_class = base.find("Base").unwrap();
        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": base_uri },
            "position": params_at(base_uri, base, base_class)["position"].clone(),
            "newName": "ParentBase",
        })));
        assert_eq!(
            rename["changes"][base_uri].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(
            rename["changes"][child_uri].as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn new_type_supertypes_follow_compiler_package_visibility() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("doria-lsp-supertypes-{nonce}"));
        let packages = [("app", "App"), ("base", "Lib"), ("deep", "Deep")];
        for (directory, _) in packages {
            fs::create_dir_all(root.join(directory).join("src")).unwrap();
        }
        let app_source = r#"namespace App;
interface Local { function local(): int; }
open class AppBase {}
class Probe extends AppBase implements Local
{
    function local(): int { return 1; }
}
"#;
        let base_source = r#"namespace Lib;
interface ValueSource { function value(): int; }
internal interface Hidden { function hidden(): int; }
open class Base {}
class Sealed {}
internal open class InternalBase {}
"#;
        let deep_source = r#"namespace Deep;
interface Buried { function buried(): int; }
open class DeepBase {}
"#;
        let sources = [app_source, base_source, deep_source];
        for ((directory, _), source) in packages.iter().zip(sources) {
            fs::write(root.join(directory).join("src/Types.doria"), source).unwrap();
        }
        let package_root = |directory: &str| root.join(directory).canonicalize().unwrap();
        let app_root = package_root("app");
        let app_path = app_root.join("src/Types.doria");
        let app_uri = file_uri::path_to_file_uri(&app_path);
        let root_uri = file_uri::path_to_file_uri(&app_root);
        let mut project = project::test_project(
            &app_root,
            &["src/Types.doria"],
            project::PackageSource::Path,
            &[],
        );
        let template = project.packages[0].clone();
        let plan_template = project.tooling_build_plan.packages[0].clone();
        // app depends on base, and base on deep: deep is transitive to app.
        for (directory, dependency) in [("base", Some("acme/deep")), ("deep", None)] {
            let identity = format!("acme/{directory}");
            let directory_root = package_root(directory);
            let mut package = template.clone();
            package.package = identity.clone();
            package.compiler_package = identity.clone();
            package.root = directory_root.clone();
            package.manifest = directory_root.join("Baton.toml");
            package.source = project::PackageSource::Git;
            package.dependencies.clear();
            package.sources[0].identity = format!("{identity}:src/Types.doria");
            package.sources[0].path = directory_root.join("src/Types.doria");
            let mut plan = plan_template.clone();
            plan.identity = identity.clone();
            plan.root = directory_root.display().to_string();
            plan.dependencies.clear();
            plan.sources[0].identity = format!("{identity}:src/Types.doria");
            plan.sources[0].path = "src/Types.doria".to_string();
            if let Some(dependency) = dependency {
                package.dependencies.push(project::ProjectDependency {
                    package: dependency.to_string(),
                    kind: doriac::build_plan::DependencyKind::Normal,
                });
                plan.dependencies.push(doriac::build_plan::Dependency {
                    package: dependency.to_string(),
                    kind: doriac::build_plan::DependencyKind::Normal,
                });
            }
            project.packages.push(package);
            project.tooling_build_plan.packages.push(plan);
        }
        project.packages[0]
            .dependencies
            .push(project::ProjectDependency {
                package: "acme/base".to_string(),
                kind: doriac::build_plan::DependencyKind::Normal,
            });
        project.tooling_build_plan.packages[0]
            .dependencies
            .push(doriac::build_plan::Dependency {
                package: "acme/base".to_string(),
                kind: doriac::build_plan::DependencyKind::Normal,
            });

        let mut server = stage31_server(&[&root_uri]);
        server.projects.insert(root_uri.clone(), project);
        open_stage31_document(&mut server, &app_uri, app_source);
        assert!(
            server.documents[&app_uri].analysis.diagnostics().is_empty(),
            "{:?}",
            server.documents[&app_uri].analysis.diagnostics()
        );

        let request = |uri: &str, namespace: &str| {
            server
                .supertype_candidates(Some(&json!({
                    "command": SUPERTYPE_CANDIDATES_COMMAND,
                    "arguments": [{ "uri": uri, "namespace": namespace, "development": false }],
                })))
                .unwrap()
        };
        let labels = |response: &Value, field: &str| {
            response[field]
                .as_array()
                .unwrap()
                .iter()
                .map(|candidate| candidate["label"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let new_file = file_uri::path_to_file_uri(&app_root.join("src/Renderer.doria"));
        let response = request(&new_file, "App");
        assert_eq!(response["package"], "acme/app");
        // Own-package types by short name in their namespace, a direct
        // dependency's public types by absolute name, nothing from the
        // transitive package, nothing internal to another package, and no
        // class that is not open.
        assert_eq!(labels(&response, "classes"), ["AppBase", "Lib\\Base"]);
        let interfaces = labels(&response, "interfaces");
        for expected in ["Local", "Lib\\ValueSource", "Displayable"] {
            assert!(
                interfaces.iter().any(|label| label == expected),
                "{interfaces:?}"
            );
        }
        for hidden in ["Lib\\Hidden", "Deep\\Buried"] {
            assert!(
                !interfaces.iter().any(|label| label == hidden),
                "{interfaces:?}"
            );
        }
        assert!(response["keywords"]
            .as_array()
            .unwrap()
            .iter()
            .any(|keyword| keyword == "class"));

        // From another namespace the same package's types are absolute.
        let response = request(&new_file, "App\\Rendering");
        assert_eq!(labels(&response, "classes"), ["App\\AppBase", "Lib\\Base"]);

        // A directory outside every package has no candidates.
        let outside = file_uri::path_to_file_uri(&root.join("Loose.doria"));
        let response = request(&outside, "");
        assert_eq!(response["package"], Value::Null);
        assert!(labels(&response, "classes").is_empty());
        assert!(server
            .supertype_candidates(Some(&json!({ "arguments": [{ "uri": new_file }] })))
            .is_err());

        // Editor completion in a header offers the same visible types.
        let implements = app_source.find("Local\n").unwrap();
        let completion = request_completion_labels(&server, &app_uri, app_source, implements);
        assert!(completion.contains("Lib\\ValueSource"), "{completion:?}");
        assert!(!completion.contains("Lib\\Hidden"), "{completion:?}");
        assert!(!completion.contains("Deep\\Buried"), "{completion:?}");
        let extends = app_source.find("AppBase implements").unwrap();
        let completion = request_completion_labels(&server, &app_uri, app_source, extends);
        assert!(completion.contains("Lib\\Base"), "{completion:?}");
        assert!(!completion.contains("Lib\\Sealed"), "{completion:?}");
        assert!(!completion.contains("Lib\\InternalBase"), "{completion:?}");
        assert!(!completion.contains("Deep\\DeepBase"), "{completion:?}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn stage34_cross_package_hierarchy_preserves_navigation_and_edit_safety() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("doria-lsp-stage34-{nonce}"));
        let app_root = root.join("app");
        let base_root = root.join("base");
        fs::create_dir_all(app_root.join("src")).unwrap();
        fs::create_dir_all(base_root.join("src")).unwrap();
        let child_path = app_root.join("src/Child.doria");
        let base_path = base_root.join("src/Base.doria");
        let child_source = r#"namespace App;
use Lib\Base;
class Child extends Base
{

    override function value(): int { return parent::value(); }
    function render(): void
    {
        foreach ($this->entries as int $slot => string $entry) { echo $slot; }
    }
}
function read<T implements Lib\ValueSource>(T $source): int { return $source->value(); }
function erased(Lib\ValueSource $view): int { return $view->value(); }
"#;
        let base_source = r#"namespace Lib;
interface ValueSource { function value(): int; }
open class Base implements ValueSource
{
    writable List<string> $entries = ["alpha"];
    open function value(): int { return 1; }
    open function label(): string { return "base"; }
}
"#;
        fs::write(&child_path, child_source).unwrap();
        fs::write(&base_path, base_source).unwrap();

        let app_root = app_root.canonicalize().unwrap();
        let base_root = base_root.canonicalize().unwrap();
        let child_path = child_path.canonicalize().unwrap();
        let base_path = base_path.canonicalize().unwrap();
        let child_uri = file_uri::path_to_file_uri(&child_path);
        let base_uri = file_uri::path_to_file_uri(&base_path);
        let root_uri = file_uri::path_to_file_uri(&app_root);
        let mut project = project::test_project(
            &app_root,
            &["src/Child.doria"],
            project::PackageSource::Path,
            &[],
        );

        let mut dependency_package = project.packages[0].clone();
        dependency_package.package = "acme/base".to_string();
        dependency_package.compiler_package = "acme/base".to_string();
        dependency_package.root = base_root.clone();
        dependency_package.manifest = base_root.join("Baton.toml");
        dependency_package.source = project::PackageSource::Git;
        dependency_package.dependencies.clear();
        dependency_package.sources[0].identity = "acme/base:src/Base.doria".to_string();
        dependency_package.sources[0].path = base_path.clone();
        project.packages[0]
            .dependencies
            .push(project::ProjectDependency {
                package: "acme/base".to_string(),
                kind: doriac::build_plan::DependencyKind::Normal,
            });
        project.packages.push(dependency_package);

        let mut dependency_plan = project.tooling_build_plan.packages[0].clone();
        dependency_plan.identity = "acme/base".to_string();
        dependency_plan.root = base_root.display().to_string();
        dependency_plan.dependencies.clear();
        dependency_plan.sources[0].identity = "acme/base:src/Base.doria".to_string();
        dependency_plan.sources[0].path = "src/Base.doria".to_string();
        project.tooling_build_plan.packages[0]
            .dependencies
            .push(doriac::build_plan::Dependency {
                package: "acme/base".to_string(),
                kind: doriac::build_plan::DependencyKind::Normal,
            });
        project.tooling_build_plan.packages.push(dependency_plan);

        let mut session = CompilationSession::default();
        analyze_project_graph(
            &project,
            &project.tooling_build_plan,
            &[OpenSource {
                uri: &child_uri,
                relative_path: "src/Child.doria".to_string(),
                text: child_source,
            }],
            &mut session,
        )
        .unwrap_or_else(|failure| panic!("cross-package hierarchy: {:?}", failure.diagnostics));

        let mut server = stage31_server(&[&root_uri]);
        server.projects.insert(root_uri.clone(), project);
        open_stage31_document(&mut server, &child_uri, child_source);
        assert!(server.documents[&child_uri]
            .analysis
            .diagnostics()
            .is_empty());

        let parent_type = child_source.rfind("Base").unwrap();
        assert_eq!(
            server.definition(Some(&params_at(&child_uri, child_source, parent_type)))["uri"],
            base_uri
        );
        let parent_call = child_source.find("parent::value").unwrap() + "parent::".len();
        let labels = request_completion_labels(&server, &child_uri, child_source, parent_call);
        assert!(labels.contains("value"), "{labels:?}");
        let override_offset = child_source.find("\n\n").unwrap() + 1;
        let labels = request_completion_labels(&server, &child_uri, child_source, override_offset);
        assert!(labels.contains("label"), "{labels:?}");
        let hover = server
            .hover(Some(&params_at(&child_uri, child_source, parent_call)))
            .expect("cross-package parent call hover");
        assert!(hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Lib\\Base::value"));
        let index = child_source.find("$slot").unwrap();
        let hover = server
            .hover(Some(&params_at(&child_uri, child_source, index)))
            .expect("cross-package sequence-index hover");
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("int $slot"), "{markdown}");
        assert!(markdown.contains("Zero-Based Sequence Index"), "{markdown}");
        assert!(markdown.contains("List<string>"), "{markdown}");

        let base_method = base_source.find("open function value").unwrap() + "open function ".len();
        let requirement = base_source.find("function value").unwrap() + "function ".len();
        let implementations =
            server.implementation(Some(&params_at(&base_uri, base_source, requirement)));
        assert!(
            implementations
                .as_array()
                .unwrap()
                .iter()
                .any(|location| location["uri"] == child_uri),
            "implementations: {implementations}; facts: {:?}",
            server.documents[&child_uri]
                .analysis
                .contracts()
                .conformances
        );
        assert!(implementations
            .as_array()
            .unwrap()
            .iter()
            .any(|location| location["uri"] == base_uri));
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": base_uri },
                "position": params_at(&base_uri, base_source, requirement)["position"].clone(),
                "newName": "measure",
            }))),
            Value::Null,
            "a requirement family spanning a Git dependency must remain readonly"
        );
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": base_uri },
                "position": params_at(&base_uri, base_source, base_method)["position"].clone(),
                "newName": "measure",
            }))),
            Value::Null,
            "a virtual family in a Git dependency must remain readonly"
        );

        // A shared dependency must retain its source mapping in both member graphs.
        let other_root = root.join("other");
        fs::create_dir_all(other_root.join("src")).unwrap();
        let other_path = other_root.join("src/Child.doria");
        let other_source = child_source.replace("namespace App;", "namespace Other;");
        fs::write(&other_path, &other_source).unwrap();
        let other_root = other_root.canonicalize().unwrap();
        let other_uri = file_uri::path_to_file_uri(&other_path.canonicalize().unwrap());
        let project = server.projects.get_mut(&root_uri).unwrap();
        let mut other_package = project.packages[0].clone();
        other_package.package = "acme/other".to_string();
        other_package.compiler_package = "acme/other".to_string();
        other_package.root = other_root.clone();
        other_package.manifest = other_root.join("Baton.toml");
        other_package.sources[0].identity = "acme/other:src/Child.doria".to_string();
        other_package.sources[0].path = other_path;
        let mut other_plan = project.tooling_build_plan.packages[0].clone();
        other_plan.identity = "acme/other".to_string();
        other_plan.root = other_root.display().to_string();
        other_plan.sources[0].identity = "acme/other:src/Child.doria".to_string();
        project.packages.push(other_package);
        project.tooling_build_plan.packages.push(other_plan);
        project.selection.kind = project::SelectionKind::Workspace;
        project.selection.package = None;
        project.workspace = Some(project::ProjectWorkspace {
            root: root.clone(),
            manifest: root.join("Baton.toml"),
            lock: project::ProjectLock {
                path: root.join("Baton.lock"),
                sha256: "0".repeat(64),
            },
            members: project
                .packages
                .iter()
                .filter(|package| package.package != "acme/base")
                .map(|package| project::ProjectMember {
                    package: package.package.clone(),
                    compiler_package: package.compiler_package.clone(),
                    root: package.root.clone(),
                    manifest: package.manifest.clone(),
                })
                .collect(),
        });
        open_stage31_document(&mut server, &other_uri, &other_source);
        for (uri, source) in [
            (&child_uri, child_source),
            (&other_uri, other_source.as_str()),
        ] {
            assert!(
                server.documents[uri].analysis.diagnostics().is_empty(),
                "{:?}",
                server.documents[uri].analysis.diagnostics()
            );
            let call = source.find("$source->value").unwrap() + "$source->".len();
            let definitions = server.definition(Some(&params_at(uri, source, call)));
            assert_eq!(definitions[0]["uri"], base_uri, "{definitions}");
            let references = server.references(Some(&params_at(uri, source, call)));
            assert!(
                references
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|location| location["uri"] == base_uri),
                "{references}"
            );
            let parent = source.find("parent::value").unwrap() + "parent::".len();
            assert!(request_completion_labels(&server, uri, source, parent).contains("value"));
            let erased = source.find("$view->value").unwrap() + "$view->".len();
            let definitions = server.definition(Some(&params_at(uri, source, erased)));
            assert_eq!(definitions[0]["uri"], base_uri, "{definitions}");
            let labels = request_completion_labels(&server, uri, source, erased);
            assert!(labels.contains("value"), "{labels:?}");
            assert!(!labels.contains("label"), "{labels:?}");
            let signature = server.documents[uri]
                .analysis
                .signature_help_at_offset(erased + "value(".len())
                .unwrap();
            assert!(signature[0].label.contains("value(): int"), "{signature:?}");
        }
        let implementations =
            server.implementation(Some(&params_at(&base_uri, base_source, requirement)));
        let locations = implementations.as_array().unwrap();
        for uri in [&base_uri, &child_uri, &other_uri] {
            assert_eq!(
                locations
                    .iter()
                    .filter(|location| location["uri"] == *uri)
                    .count(),
                1,
                "{implementations}"
            );
        }
        let references = server.references(Some(&params_at(&base_uri, base_source, requirement)));
        for uri in [&child_uri, &other_uri] {
            assert!(
                references
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|location| location["uri"] == *uri),
                "{references}"
            );
        }
        let changed = base_source.replace("function value(): int;", "function value(): string;");
        open_stage31_document(&mut server, &base_uri, &changed);
        for uri in [&child_uri, &other_uri] {
            assert!(server.documents[uri]
                .analysis
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code == "E0755"));
        }
        assert_eq!(
            server.implementation(Some(&params_at(&base_uri, &changed, requirement))),
            json!([])
        );
        open_stage31_document(&mut server, &base_uri, base_source);
        assert_eq!(
            server.implementation(Some(&params_at(&base_uri, base_source, requirement))),
            implementations
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stage34_semantic_tokens_and_utf16_diagnostics_remain_compiler_owned() {
        let uri = "file:///workspace/semantic.doria";
        let source = "open class Base { open function save(): void {} }\nclass Child extends Base { override function save(): void { parent::save(); } }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        let tokens = semantic_token_records(&server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri }
        }))));
        for needle in ["open", "extends", "override", "parent"] {
            let offset = source.find(needle).unwrap();
            let position = byte_offset_to_position(source, offset);
            assert!(
                tokens.iter().any(|token| token.0 == position.line
                    && token.1 == position.character
                    && token.3 == 4),
                "missing {needle}: {tokens:?}"
            );
        }

        let invalid = "// 📦\nopen class Base { open function save(int $value): int { return $value; } } class Child extends Base { override function save(string $value): int { return 1; } }";
        let compiler = AnalysisSnapshot::analyze(uri, invalid);
        let compiler_mismatch = compiler
            .diagnostics()
            .iter()
            .find(|diagnostic| diagnostic.code == "E0729")
            .expect("compiler override mismatch");
        let diagnostics = diagnostics_for_document(uri, invalid);
        let mismatch = diagnostics
            .iter()
            .find(|diagnostic| diagnostic["code"] == "E0729")
            .expect("override mismatch");
        let expected = byte_offset_to_position(invalid, compiler_mismatch.span.start);
        assert_eq!(mismatch["range"]["start"]["line"], expected.line);
        assert_eq!(mismatch["range"]["start"]["character"], expected.character);
        assert!(mismatch["relatedInformation"]
            .as_array()
            .is_some_and(|locations| !locations.is_empty()));
    }

    #[test]
    fn stage34_compiler_diagnostics_and_incremental_refresh_do_not_go_stale() {
        for (source, code) in [
            ("class Base {} class Child extends Base {}", "E0722"),
            (
                "open class Base { open function f(): void {} } class Child extends Base { function f(): void {} }",
                "E0726",
            ),
            (
                "open class Base { open function f(int $v): int { return $v; } } class Child extends Base { override function f(string $v): int { return 1; } }",
                "E0729",
            ),
            (
                "open class Base { function __construct(int $v) {} } class Child extends Base {}",
                "E0732",
            ),
        ] {
            let diagnostics = diagnostics_for_document("file:///workspace/error.doria", source);
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic["code"] == code),
                "missing {code}: {diagnostics:#?}"
            );
        }

        let uri = "file:///workspace/incremental.doria";
        let broken = "class Base {} class Child extends Base {}";
        let fixed = "open class Base {} class Child extends Base {}";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, broken);
        assert!(server.documents[uri]
            .analysis
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "E0722"));
        open_stage31_document(&mut server, uri, fixed);
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
        let parent_name = fixed.rfind("Base").unwrap();
        let definition = server.definition(Some(&params_at(uri, fixed, parent_name)));
        assert_eq!(definition["uri"], uri);
    }

    #[test]
    fn constructor_parameter_roles_drive_tokens_hovers_signatures_and_completion() {
        let uri = "file:///workspace/constructor-roles.doria";
        let source = r#"class Promoted
{
    function __construct(string $title, internal writable int $revision) {}
}
open class Document
{
    function __construct(string $title) {}
    open function heading(): string { return $this->title; }
}
class Article extends Document
{
    string $raw = "";
    function __construct(override string $title, parameter string $raw)
    {
        parent::__construct($title);
        echo $raw;
    }
    override function heading(): string { return $this->title; }
}
function main(): void { let $article = new Article("title", "raw"); }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(
            server.documents[uri].analysis.diagnostics().is_empty(),
            "accepted role fixture: {:#?}",
            server.documents[uri].analysis.diagnostics()
        );

        let tokens = semantic_token_records(&server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri }
        }))));
        for needle in ["parameter string", "override string", "override function"] {
            let offset = source.find(needle).unwrap();
            let position = byte_offset_to_position(source, offset);
            assert!(
                tokens.iter().any(|token| token.0 == position.line
                    && token.1 == position.character
                    && token.3 == 4),
                "missing role token for {needle}: {tokens:?}"
            );
        }

        for (needle, expected) in [
            ("$title, internal", "**Promoted Property**"),
            ("$revision)", "**Promoted Property**"),
            (
                "$title, parameter",
                "**Inherited Property Override Parameter**",
            ),
            ("$raw)\n", "**Constructor-Only Parameter**"),
        ] {
            let offset = source.find(needle).unwrap();
            let hover = server
                .hover(Some(&params_at(uri, source, offset)))
                .unwrap_or_else(|| panic!("hover for {needle}"));
            assert!(
                hover["contents"]["value"]
                    .as_str()
                    .is_some_and(|markdown| markdown.contains(expected)),
                "{needle}: {hover:#?}"
            );
        }

        let call = source.find("new Article(").unwrap();
        let second_argument = source[call..].find("\"raw\"").unwrap() + call;
        let signature = server.signature_help(Some(&params_at(uri, source, second_argument)));
        assert_eq!(
            signature["signatures"][0]["label"],
            "function Article::__construct(override string $title, parameter string $raw)"
        );
        assert_eq!(signature["activeParameter"], 1);

        let constructor_prefix = source.replace(
            "function main(): void { let $article = new Article(\"title\", \"raw\"); }",
            "function main(): void { let $article = new Article(); }",
        );
        let completion_offset =
            constructor_prefix.find("new Article(").unwrap() + "new Article(".len();
        open_stage31_document(&mut server, uri, &constructor_prefix);
        let labels =
            request_completion_labels(&server, uri, &constructor_prefix, completion_offset);
        assert!(labels.contains("title:"), "named arguments: {labels:?}");
        assert!(labels.contains("raw:"), "named arguments: {labels:?}");

        let partial_label = source.replace(
            "function main(): void { let $article = new Article(\"title\", \"raw\"); }",
            "function main(): void { let $article = new Article(ti); }",
        );
        let partial_offset = partial_label.find("Article(ti").unwrap() + "Article(ti".len();
        open_stage31_document(&mut server, uri, &partial_label);
        let labels = request_completion_labels(&server, uri, &partial_label, partial_offset);
        assert!(
            labels.contains("title:"),
            "a partial named label must retain its matching completion: {labels:?}"
        );

        for (candidate, offered) in [
            ("class C { function __construct(", true),
            ("function ordinary(", false),
            ("class C { function method(", false),
            ("class C { function __destruct(", false),
        ] {
            open_stage31_document(&mut server, uri, candidate);
            let labels = request_completion_labels(&server, uri, candidate, candidate.len());
            assert_eq!(
                labels.contains("parameter"),
                offered,
                "parameter completion in `{candidate}`: {labels:?}"
            );
        }
    }

    #[test]
    fn constructor_parameter_roles_keep_local_and_property_identities_distinct() {
        let uri = "file:///workspace/constructor-role-navigation.doria";
        let source = r#"open class Document
{
    function __construct(string $title) {}
}
class Article extends Document
{
    string $raw = "property";
    function __construct(override string $title, parameter string $raw)
    {
        parent::__construct($title);
        echo $raw;
        echo $this->raw;
        echo $this->title;
    }
}

function main(): void { let $article = new Article(title: "title", raw: "input"); }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(server.documents[uri].analysis.diagnostics().is_empty());

        let parameter_declaration =
            source.find("parameter string $raw").unwrap() + "parameter string ".len();
        let parameter_use = source.find("echo $raw").unwrap() + "echo ".len();
        let parameter_target = server.definition(Some(&params_at(uri, source, parameter_use)));
        assert_eq!(
            parameter_target["range"]["start"],
            params_at(uri, source, parameter_declaration)["position"]
        );

        let property_declaration = source.find("string $raw =").unwrap() + "string ".len();
        let property_use = source.find("$this->raw").unwrap() + "$this->".len();
        let property_target = server.definition(Some(&params_at(uri, source, property_use)));
        assert_eq!(
            property_target["range"]["start"],
            params_at(uri, source, property_declaration)["position"]
        );

        let override_keyword = source.find("override string").unwrap();
        let override_target = server.definition(Some(&params_at(uri, source, override_keyword)));
        let root_property = source.find("string $title").unwrap() + "string ".len();
        assert_eq!(
            override_target["range"]["start"],
            params_at(uri, source, root_property)["position"]
        );

        assert_eq!(
            server
                .references(Some(&params_at(uri, source, parameter_declaration)))
                .as_array()
                .map(Vec::len),
            Some(3),
            "declaration, local use, and named argument"
        );
        assert_eq!(
            server
                .references(Some(&params_at(uri, source, property_declaration)))
                .as_array()
                .map(Vec::len),
            Some(2),
            "the property declaration and access remain separate from local and named-argument references"
        );

        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": uri },
            "position": params_at(uri, source, parameter_declaration)["position"].clone(),
            "newName": "source",
        })));
        let edits = rename["changes"][uri].as_array().expect("parameter rename");
        assert_eq!(edits.len(), 3);
        assert!(edits
            .iter()
            .all(|edit| edit["newText"] == "$source" || edit["newText"] == "source"));
        assert_eq!(
            server.rename(Some(&json!({
                "textDocument": { "uri": uri },
                "position": params_at(uri, source, override_keyword)["position"].clone(),
                "newName": "heading",
            }))),
            Value::Null,
            "an override family rename must be atomic or conservatively refused"
        );

        let member_source = source.replace("echo $this->title;", "echo $this->;");
        open_stage31_document(&mut server, uri, &member_source);
        let member_offset = member_source.find("$this->;").unwrap() + "$this->".len();
        let labels = request_completion_labels(&server, uri, &member_source, member_offset);
        assert_eq!(labels.iter().filter(|label| *label == "title").count(), 1);
        assert_eq!(labels.iter().filter(|label| *label == "raw").count(), 1);
    }

    #[test]
    fn promoted_parameter_rename_updates_both_source_identities_atomically() {
        let uri = "file:///workspace/promoted-parameter-rename.doria";
        let source = r#"class Article
{
    function __construct(string $title)
    {
        echo $title;
        echo $this->title;
    }
}
function main(): void { let $article = new Article(title: "Doria"); }
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(server.documents[uri].analysis.diagnostics().is_empty());

        let declaration = source.find("$title)").unwrap();
        let rename = server.rename(Some(&json!({
            "textDocument": { "uri": uri },
            "position": params_at(uri, source, declaration)["position"].clone(),
            "newName": "headline",
        })));
        let edits = rename["changes"][uri]
            .as_array()
            .expect("atomic promoted-parameter rename");
        assert_eq!(
            edits.len(),
            4,
            "declaration, local use, property use, and label: {edits:#?}"
        );
        assert_eq!(
            edits
                .iter()
                .filter(|edit| edit["newText"] == "$headline")
                .count(),
            2,
            "the declaration and bare parameter use retain the variable sigil"
        );
        assert_eq!(
            edits
                .iter()
                .filter(|edit| edit["newText"] == "headline")
                .count(),
            2,
            "the property member and named label remain identifier-shaped"
        );
    }

    #[test]
    fn duplicate_callable_recovery_keeps_parameter_symbols_declaration_local() {
        let uri = "file:///workspace/duplicate-callables.doria";
        let source = r#"function f(int $first, int $second): void {}
function f(): void {}
class C
{
    function m(int $first, int $second): void {}
    function m(): void {}
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(
            !server.documents[uri].analysis.diagnostics().is_empty(),
            "the compiler should still report the duplicate declarations"
        );
        let first = source.find("$first").unwrap();
        assert!(
            !server
                .references(Some(&params_at(uri, source, first)))
                .as_array()
                .expect("references response")
                .is_empty(),
            "the earlier declaration keeps its own parameter vector"
        );
    }

    #[test]
    fn constructor_parameter_role_diagnostics_actions_and_utf16_ranges_are_compiler_owned() {
        let uri = "file:///workspace/constructor-role-diagnostics.doria";
        let missing = "// 😀\nopen class Base { function __construct(string $title) {} } class Child extends Base { function __construct(string $title) { parent::__construct($title); } }";
        let diagnostics = diagnostics_for_document(uri, missing);
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic["code"] == "E0743")
            .expect("missing override diagnostic");
        let title = missing.rfind("string $title").unwrap();
        let expected = byte_offset_to_position(missing, title);
        assert_eq!(diagnostic["range"]["start"]["line"], expected.line);
        assert_eq!(
            diagnostic["range"]["start"]["character"],
            expected.character
        );
        let actions = code_actions_for_document(uri, missing);
        assert!(actions
            .iter()
            .any(|action| action["title"] == "Reuse The Inherited Property"));
        assert!(diagnostic["data"]["fixes"]
            .as_array()
            .is_some_and(|fixes| fixes.iter().any(|fix| {
                fix["title"] == "Keep This As A Constructor-Only Parameter"
                    && fix["applicability"] == "requiresReview"
            })));

        for (source, code) in [
            ("function f(parameter string $value): void {}", "E0737"),
            (
                "class C { function __construct(internal parameter string $value) {} }",
                "E0739",
            ),
            (
                "class C { function __construct(writable parameter string $value) {} }",
                "E0740",
            ),
            (
                "class C { function __construct(parameter parameter string $value) {} }",
                "E0744",
            ),
            (
                "class C { function __construct(override string $value) {} }",
                "E0741",
            ),
        ] {
            let diagnostics = diagnostics_for_document(uri, source);
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic["code"] == code),
                "missing {code}: {diagnostics:#?}"
            );
        }

        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, missing);
        assert!(server.documents[uri]
            .analysis
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "E0743"));
        let fixed = missing.replacen(
            "class Child extends Base { function __construct(string $title)",
            "class Child extends Base { function __construct(override string $title)",
            1,
        );
        open_stage31_document(&mut server, uri, &fixed);
        assert!(server.documents[uri].analysis.diagnostics().is_empty());
    }

    #[test]
    fn indexed_foreach_protocol_preserves_roles_hovers_and_variable_tokens() {
        let uri = "file:///workspace/indexed-foreach.doria";
        let source = r#"class Window
{
    internal writable List<string> $entries = ["alpha"];
    function render(): void
    {
        foreach ($this->entries as int $line => string $content) {
            echo "{$line}:{$content}";
        }
    }
}
function main(): void
{
    string[] $letters = ["a"];
    foreach ($letters as int $offset => string $letter) { echo $offset; }
    Dictionary<string, int> $map = ["left" => 1];
    foreach ($map as string $id => int $number) { echo $id; }
    SortedDictionary<int, string> $sorted = SortedDictionary::from([1 => "one"]);
    foreach ($sorted as int $rank => string $label) { echo $rank; }
}
"#;
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, uri, source);
        assert!(
            server.documents[uri].analysis.diagnostics().is_empty(),
            "accepted indexed foreach fixture: {:#?}",
            server.documents[uri].analysis.diagnostics()
        );
        assert!(!diagnostics_for_document(uri, source)
            .iter()
            .any(|diagnostic| diagnostic["code"] == "M1101"));

        for (needle, expected) in [
            ("$line", "Zero-Based Sequence Index"),
            ("$offset", "Zero-Based Sequence Index"),
            ("$id", "Dictionary Key"),
            ("$rank", "Dictionary Key"),
            ("$content", "Sequence Element"),
            ("$number", "Dictionary Value"),
        ] {
            let offset = source.find(needle).unwrap();
            let hover = server
                .hover(Some(&params_at(uri, source, offset)))
                .unwrap_or_else(|| panic!("hover for {needle}"));
            let markdown = hover["contents"]["value"].as_str().unwrap();
            assert!(markdown.contains(expected), "{needle}: {markdown}");
            assert!(
                markdown.contains("**Access:** Readonly"),
                "{needle}: {markdown}"
            );
        }

        let tokens = semantic_token_records(&server.semantic_tokens(Some(&json!({
            "textDocument": { "uri": uri }
        }))));
        for (needle, offset) in [
            ("$line", source.find("$line").unwrap()),
            ("$content", source.find("$content").unwrap()),
            ("$offset", source.find("$offset").unwrap()),
            (
                "$letter",
                source.find("=> string $letter").unwrap() + "=> string ".len(),
            ),
            ("$id", source.find("$id").unwrap()),
            ("$number", source.find("$number").unwrap()),
        ] {
            let position = byte_offset_to_position(source, offset);
            assert!(
                tokens.iter().any(|token| {
                    token.0 == position.line
                        && token.1 == position.character
                        && token.3 == 0
                        && token.4 == 1
                }),
                "missing variable declaration token for {needle}: {tokens:?}"
            );
        }
    }

    #[test]
    fn indexed_foreach_diagnostics_ranges_and_actions_remain_compiler_owned() {
        let uri = "file:///workspace/indexed-foreach-errors.doria";
        for (source, code, replacement) in [
            (
                "function main(): void { List<string> $v = [\"a\"]; foreach ($v as $i => string $value) {} }",
                "E0748",
                "int ",
            ),
            (
                "function main(): void { List<string> $v = [\"a\"]; foreach ($v as int $i => $value) {} }",
                "E0748",
                "string ",
            ),
            (
                "function main(): void { List<int> $v = [1]; foreach ($v as string $i => int $value) {} }",
                "E0746",
                "int",
            ),
            (
                "function main(): void { int[] $v = [1]; foreach ($v as writable int $i => int $value) {} }",
                "E0520",
                "",
            ),
            (
                "function main(): void { Set<int> $v = Set::from([1]); foreach ($v as int $i => int $value) {} }",
                "E0745",
                "",
            ),
            (
                "function main(): void { SortedSet<int> $v = SortedSet::from([1]); foreach ($v as int $i => int $value) {} }",
                "E0745",
                "",
            ),
            (
                "function main(): void { Deque<int> $v = Deque::from([1]); foreach ($v as int $i => int $value) {} }",
                "E0745",
                "",
            ),
            (
                "function main(): void { foreach (0..<2 as int $i => int $value) {} }",
                "E0745",
                "",
            ),
            (
                "function main(): void { Dictionary<string, int> $v = [\"a\" => 1]; foreach ($v->keys as int $i => string $value) {} }",
                "E0745",
                "",
            ),
        ] {
            let diagnostics = diagnostics_for_document(uri, source);
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| diagnostic["code"] == code)
                .unwrap_or_else(|| panic!("missing {code}: {diagnostics:#?}"));
            assert_eq!(diagnostic["source"], "doriac");
            let actions = code_actions_for_document(uri, source);
            assert!(
                actions.iter().any(|action| {
                    action["edit"]["changes"][uri]
                        .as_array()
                        .is_some_and(|edits| {
                            edits.iter().any(|edit| edit["newText"] == replacement)
                        })
                }),
                "missing compiler action for {code}: {actions:#?}"
            );
        }

        let source = "// 📦\nfunction main(): void { List<int> $v = [1]; foreach ($v as string $i => int $value) {} }";
        let diagnostics = diagnostics_for_document(uri, source);
        let diagnostic = diagnostics
            .iter()
            .find(|diagnostic| diagnostic["code"] == "E0746")
            .expect("UTF-16 sequence-index diagnostic");
        let expected = byte_offset_to_position(source, source.find("string $i").unwrap());
        assert_eq!(diagnostic["range"]["start"]["line"], expected.line);
        assert_eq!(
            diagnostic["range"]["start"]["character"],
            expected.character
        );
    }

    #[test]
    fn indexed_foreach_property_facts_refresh_across_unsaved_files() {
        let base_uri = "file:///workspace/base-window.doria";
        let child_uri = "file:///workspace/window.doria";
        let list_base = "open class BaseWindow { writable List<string> $entries = [\"alpha\"]; }";
        let child = "class Window extends BaseWindow { function render(): void { foreach ($this->entries as int $slot => string $value) { echo $slot; } } }";
        let mut server = stage31_server(&["file:///workspace"]);
        open_stage31_document(&mut server, base_uri, list_base);
        open_stage31_document(&mut server, child_uri, child);
        assert!(
            server.documents[child_uri]
                .analysis
                .diagnostics()
                .is_empty(),
            "cross-file List fixture: {:#?}",
            server.documents[child_uri].analysis.diagnostics()
        );

        let hover = server
            .hover(Some(&params_at(
                child_uri,
                child,
                child.find("$slot").unwrap(),
            )))
            .expect("cross-file List index hover");
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("Zero-Based Sequence Index"), "{markdown}");

        let dictionary_base = "open class BaseWindow { writable Dictionary<int, string> $entries = [0 => \"alpha\"]; }";
        open_stage31_document(&mut server, base_uri, dictionary_base);
        let hover = server
            .hover(Some(&params_at(
                child_uri,
                child,
                child.find("$slot").unwrap(),
            )))
            .expect("cross-file Dictionary key hover");
        let markdown = hover["contents"]["value"].as_str().unwrap();
        assert!(markdown.contains("int $slot"), "{markdown}");
        assert!(markdown.contains("Dictionary Key"), "{markdown}");

        let set_base =
            "open class BaseWindow { writable Set<string> $entries = Set::from([\"alpha\"]); }";
        open_stage31_document(&mut server, base_uri, set_base);
        assert!(server.documents[child_uri]
            .analysis
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "E0745"));

        open_stage31_document(&mut server, base_uri, list_base);
        assert!(server.documents[child_uri]
            .analysis
            .diagnostics()
            .is_empty());
        let hover = server
            .hover(Some(&params_at(
                child_uri,
                child,
                child.find("$slot").unwrap(),
            )))
            .expect("restored List index hover");
        assert!(hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Zero-Based Sequence Index"));
    }

    #[test]
    fn scalar_display_tooling_preserves_materialization_without_invented_apis() {
        let uri = "file:///workspace/scalar-display.doria";
        let source = r#"function accept(string $value): void {}
function materialize(int $line, float $ratio): string
{
    string $interpolated = "{$line}:{$ratio}";
    string $formatted = sprintf("%s %.2f", $line, $ratio);
    List<string> $stored = [$interpolated, $formatted];
    accept($stored[0]);
    return $stored[1];
}
"#;
        assert!(
            diagnostics_for_document(uri, source).is_empty(),
            "interpolation and sprintf remain accepted string materialization"
        );

        for (ty, literal) in [("int", "1"), ("float", "1.5")] {
            let incomplete =
                format!("function main(): void {{ {ty} $scalar = {literal}; $scalar->; }}");
            let offset = incomplete.find("->;").unwrap() + 2;
            let mut server = stage31_server(&["file:///workspace"]);
            open_stage31_document(&mut server, uri, &incomplete);
            let labels = request_completion_labels(&server, uri, &incomplete, offset);
            for invented in ["toString", "cast", "as"] {
                assert!(
                    !labels.contains(invented),
                    "{ty} invented {invented}: {labels:?}"
                );
            }
        }
    }
}
