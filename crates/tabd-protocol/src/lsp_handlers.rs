//! LSP 3.18 + configurable Tabd/Copilot JSON-RPC handlers and background pause-timer loop.

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tabd_core::{
    Clock, Config, DiagnosticItem, DiagnosticSeverity, Document, DocumentUri, EditSource, LineCol,
    LineRange, Outcome, PositionEncoding, ProtocolMethodsConfig, Suggestion, SystemClock,
};
use tabd_engine::{
    uri_to_path, DocumentStore, EngineError, EngineEvent, PlanActionKind, SessionState, TabdEngine,
};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::Mutex;

use crate::codec::{
    lsp_pos_to_line_col, lsp_text_range_to_line_cols, negotiate_position_encoding, plan_to_wire,
    position_encoding_to_lsp, suggestion_to_inline_completion, suggestion_to_wire,
};
use crate::messages::{
    ClientOutcomeDto, ConsentParams, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, InitializeParams, InitializeResult,
    InlineCompletionList, InlineCompletionParams, JsonRpcId, JsonRpcRequest, JsonRpcResponse,
    LspClientSignal, LspNotification, LspRange, PlanRequestParams, PlanResponseDto,
    PublishDiagnosticsParams, SaveOptions, ServerCapabilities, ServerInfo, StepPreviewDto,
    SuggestParams, TextDocumentSyncOptions, WirePatch, WireSuggestion, INTERNAL_ERROR,
    INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, SERVER_NOT_INITIALIZED,
};
use crate::transport::{read_lsp_message, LspWriter, TransportError};

const DEFAULT_PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Errors returned by [`LspServer::run`].
#[derive(Debug, Error)]
pub enum LspServerError {
    #[error("LSP transport error: {0}")]
    Transport(#[from] TransportError),

    #[error("engine error: {0}")]
    Engine(#[from] EngineError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Async LSP 3.18 + Tabd/Copilot JSON-RPC server wrapping `Arc<Mutex<TabdEngine>>`.
pub struct LspServer {
    engine: Arc<Mutex<TabdEngine>>,
    methods: ProtocolMethodsConfig,
    position_encoding: PositionEncoding,
    initialize_received: bool,
    initialized: bool,
    shutdown_requested: bool,
    pause_poll_interval: Duration,
    clock: Arc<dyn Clock>,
}

impl LspServer {
    /// Creates a new [`LspServer`] configured from `config.protocol.methods`.
    pub fn new(engine: Arc<Mutex<TabdEngine>>, config: &Config) -> Self {
        Self {
            engine,
            methods: config.protocol.methods.clone(),
            position_encoding: PositionEncoding::Utf16,
            initialize_received: false,
            initialized: false,
            shutdown_requested: false,
            pause_poll_interval: DEFAULT_PAUSE_POLL_INTERVAL,
            clock: Arc::new(SystemClock::new()),
        }
    }

    /// Overrides the clock used for fallback timestamps when client outcome reports omit `ts_ms`.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Overrides the background pause-timer polling interval.
    pub fn with_pause_poll_interval(mut self, interval: Duration) -> Self {
        self.pause_poll_interval = interval;
        self
    }

    /// Returns the currently negotiated [`PositionEncoding`].
    pub fn position_encoding(&self) -> PositionEncoding {
        self.position_encoding
    }

    /// Returns `true` if `initialized` notification has been received.
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Returns `true` if `shutdown` request has been processed.
    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    /// Runs the LSP read/dispatch + background pause-timer loop over `reader` and `writer`.
    ///
    /// Returns process exit code `0` on normal shutdown/EOF or `1` if `exit` arrived prior to `shutdown`.
    pub async fn run<R, W>(mut self, mut reader: R, writer: W) -> Result<i32, LspServerError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (lsp_writer, writer_handle) = LspWriter::spawn(writer);
        let mut ticker = tokio::time::interval(self.pause_poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut exited_via_notification = false;
        loop {
            tokio::select! {
                frame = read_lsp_message(&mut reader) => {
                    match frame? {
                        Some(raw) => {
                            if self.handle_raw_frame(&raw, &lsp_writer).await? {
                                exited_via_notification = true;
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = ticker.tick(), if self.initialize_received && !self.shutdown_requested => {
                    self.poll_and_emit(&lsp_writer).await?;
                }
            }
        }

        drop(lsp_writer);
        if let Err(join_err) = writer_handle.await {
            tracing::warn!(error = %join_err, "LSP writer task panicked");
        } else {
            // Writer flush errors on closed pipes during shutdown are logged cleanly.
        }

        if exited_via_notification && !self.shutdown_requested {
            Ok(1)
        } else {
            Ok(0)
        }
    }

    async fn poll_and_emit(&self, writer: &LspWriter) -> Result<(), LspServerError> {
        let notifs = {
            let mut engine = self.engine.lock().await;
            let events = engine.poll_pause_timer().await?;
            events_to_notifications(&events, engine.session(), self.position_encoding)
        };
        emit_notifications(&notifs, &self.methods, writer)?;
        Ok(())
    }

    /// Handles a single JSON-RPC frame. Returns `Ok(true)` when the server should exit.
    async fn handle_raw_frame(
        &mut self,
        raw: &str,
        writer: &LspWriter,
    ) -> Result<bool, LspServerError> {
        let req: JsonRpcRequest = match serde_json::from_str(raw) {
            Ok(r) => r,
            Err(e) => {
                let resp = JsonRpcResponse::err(None, PARSE_ERROR, format!("parse error: {e}"));
                writer.send_response(&resp)?;
                return Ok(false);
            }
        };

        if req.method == "exit" {
            return Ok(true);
        }

        if self.shutdown_requested {
            if let Some(id) = req.id {
                let resp = JsonRpcResponse::err(
                    Some(id),
                    INVALID_REQUEST,
                    "server is shutting down",
                );
                writer.send_response(&resp)?;
            }
            return Ok(false);
        }

        if !self.initialize_received && req.method != "initialize" {
            if let Some(id) = req.id {
                let resp = JsonRpcResponse::err(
                    Some(id),
                    SERVER_NOT_INITIALIZED,
                    "server not initialized",
                );
                writer.send_response(&resp)?;
            }
            return Ok(false);
        }

        self.dispatch_request(req, writer).await?;
        Ok(false)
    }

    async fn dispatch_request(
        &mut self,
        req: JsonRpcRequest,
        writer: &LspWriter,
    ) -> Result<(), LspServerError> {
        let JsonRpcRequest {
            id, method, params, ..
        } = req;

        if method == "initialize" {
            let res = self.handle_initialize(params).await;
            return send_rpc_result(id, res, writer);
        }

        if method == "initialized" {
            self.initialized = true;
            return Ok(());
        }

        if method == "shutdown" {
            self.shutdown_requested = true;
            self.engine.lock().await.cancel_in_flight();
            return send_rpc_result(id, Ok(Value::Null), writer);
        }

        if method == "$/cancelRequest" {
            self.engine.lock().await.cancel_in_flight();
            return Ok(());
        }

        if method == "textDocument/didOpen" {
            let res = self.handle_did_open(params, writer).await;
            return send_unit_or_error(id, res, writer);
        }

        if method == "textDocument/didChange" {
            let res = self.handle_did_change(params, writer).await;
            return send_unit_or_error(id, res, writer);
        }

        if method == "textDocument/didClose" {
            let res = self.handle_did_close(params, writer).await;
            return send_unit_or_error(id, res, writer);
        }

        if method == "textDocument/didSave" {
            let res = self.handle_did_save(params, writer).await;
            return send_unit_or_error(id, res, writer);
        }

        if method == "textDocument/publishDiagnostics" {
            let res = self.handle_publish_diagnostics(params, writer).await;
            return send_unit_or_error(id, res, writer);
        }

        if method == "textDocument/inlineCompletion" {
            let res = self.handle_inline_completion(params, writer).await;
            return send_rpc_result(id, res, writer);
        }

        if self.is_suggest_method(&method) {
            let is_request = id.is_some();
            let res = self.handle_suggest(params, is_request, writer).await;
            return send_rpc_result(id, res, writer);
        }

        if method == self.methods.context {
            let res = self.handle_context(params, writer).await;
            return send_unit_or_error(id, res, writer);
        }

        if method == self.methods.plan {
            let res = self.handle_plan(params, writer).await;
            return send_rpc_result(id, res, writer);
        }

        if method == self.methods.outcome {
            let res = self.handle_outcome(params, writer).await;
            return send_unit_or_error(id, res, writer);
        }

        if method == self.methods.status {
            let snap = self.engine.lock().await.status_snapshot();
            if let Some(req_id) = id {
                let val = serde_json::to_value(snap)?;
                writer.send_response(&JsonRpcResponse::ok(req_id, val))?;
            } else {
                let notif = LspNotification::StatusUpdate(snap).to_json_rpc(&self.methods);
                writer.send_notification(&notif)?;
            }
            return Ok(());
        }

        if method == self.methods.consent {
            let res = self.handle_consent(params, writer).await;
            return send_rpc_result(id, res, writer);
        }

        if method.starts_with("$/") {
            return Ok(());
        }

        if let Some(req_id) = id {
            writer.send_response(&JsonRpcResponse::err(
                Some(req_id),
                METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            ))?;
        }
        Ok(())
    }

    fn is_suggest_method(&self, method: &str) -> bool {
        method == self.methods.suggest || self.methods.suggest_aliases.iter().any(|a| a == method)
    }

    async fn handle_initialize(&mut self, params: Option<Value>) -> Result<Value, RpcCallError> {
        let init_params: InitializeParams = match params {
            Some(v) if !v.is_null() => serde_json::from_value(v).map_err(RpcCallError::invalid_params)?,
            _ => InitializeParams::default(),
        };

        let client_encs = init_params
            .capabilities
            .general
            .as_ref()
            .and_then(|g| g.position_encodings.as_deref());
        self.position_encoding = negotiate_position_encoding(client_encs);
        self.initialize_received = true;

        self.engine
            .lock()
            .await
            .set_position_encoding(self.position_encoding);

        let result = InitializeResult {
            capabilities: ServerCapabilities {
                position_encoding: position_encoding_to_lsp(self.position_encoding).to_owned(),
                text_document_sync: TextDocumentSyncOptions {
                    open_close: true,
                    change: 2, // Incremental
                    save: SaveOptions {
                        include_text: false,
                    },
                },
                inline_completion_provider: true,
            },
            server_info: ServerInfo {
                name: "tabd".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
        };
        serde_json::to_value(result).map_err(RpcCallError::internal)
    }

    async fn handle_did_open(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<(), RpcCallError> {
        let p: DidOpenTextDocumentParams = parse_params(params)?;
        let uri = DocumentUri::new(p.text_document.uri);
        let notifs = {
            let mut engine = self.engine.lock().await;
            let events = engine
                .did_open(
                    uri,
                    None,
                    p.text_document.language_id,
                    p.text_document.version,
                    &p.text_document.text,
                )
                .await
                .map_err(RpcCallError::engine)?;
            events_to_notifications(&events, engine.session(), self.position_encoding)
        };
        emit_notifications(&notifs, &self.methods, writer)?;
        Ok(())
    }

    async fn handle_did_change(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<(), RpcCallError> {
        let p: DidChangeTextDocumentParams = parse_params(params)?;
        let uri = DocumentUri::new(p.text_document.uri);
        let version = p.text_document.version;

        let notifs = {
            let mut engine = self.engine.lock().await;
            let batch_source = if p.content_changes.is_empty() {
                None
            } else {
                engine.take_edit_source(&uri, version)
            };
            let mut all_events = Vec::new();
            for change in p.content_changes {
                let range = change.range.map(lsp_text_range_to_line_cols);
                let mut events = engine
                    .did_change(uri.clone(), version, range, &change.text, batch_source)
                    .await
                    .map_err(RpcCallError::engine)?;
                all_events.append(&mut events);
            }
            events_to_notifications(&all_events, engine.session(), self.position_encoding)
        };
        emit_notifications(&notifs, &self.methods, writer)?;
        Ok(())
    }

    async fn handle_did_close(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<(), RpcCallError> {
        let p: DidCloseTextDocumentParams = parse_params(params)?;
        let uri = DocumentUri::new(p.text_document.uri);
        let notifs = {
            let mut engine = self.engine.lock().await;
            let events = engine.did_close(&uri);
            events_to_notifications(&events, engine.session(), self.position_encoding)
        };
        emit_notifications(&notifs, &self.methods, writer)?;
        Ok(())
    }

    async fn handle_did_save(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<(), RpcCallError> {
        let p: DidSaveTextDocumentParams = parse_params(params)?;
        let uri = DocumentUri::new(p.text_document.uri);
        if let Some(saved_text) = p.text {
            let notifs = {
                let mut engine = self.engine.lock().await;
                let maybe_version = engine
                    .session()
                    .get(&uri)
                    .filter(|d| d.text() != saved_text)
                    .map(|d| d.version);
                if let Some(version) = maybe_version {
                    let events = engine
                        .did_change(
                            uri,
                            version,
                            None,
                            &saved_text,
                            Some(EditSource::External),
                        )
                        .await
                        .map_err(RpcCallError::engine)?;
                    events_to_notifications(&events, engine.session(), self.position_encoding)
                } else {
                    Vec::new()
                }
            };
            emit_notifications(&notifs, &self.methods, writer)?;
        }
        Ok(())
    }

    async fn handle_publish_diagnostics(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<(), RpcCallError> {
        let p: PublishDiagnosticsParams = parse_params(params)?;
        let uri = DocumentUri::new(p.uri);

        let notifs = {
            let mut engine = self.engine.lock().await;
            let enc = self.position_encoding;
            let items: Vec<DiagnosticItem> = {
                let doc = engine.session().get(&uri);
                p.diagnostics
                    .into_iter()
                    .map(|d| {
                        let (start_lc, end_lc) = lsp_text_range_to_line_cols(d.range);
                        let byte_range = doc.and_then(|document| {
                            let sb = document.to_byte_offset(start_lc, enc).ok()?;
                            let eb = document.to_byte_offset(end_lc, enc).ok()?;
                            Some(tabd_core::ByteRange::new(sb.min(eb), sb.max(eb)))
                        });
                        let end_excl = end_lc.line.max(start_lc.line).saturating_add(1);
                        DiagnosticItem {
                            uri: uri.clone(),
                            line_range: LineRange::new(start_lc.line, end_excl),
                            byte_range,
                            severity: map_lsp_severity(d.severity),
                            message: d.message,
                            source: d.source,
                            code: d.code.map(|v| match v {
                                Value::String(s) => s,
                                other => other.to_string(),
                            }),
                        }
                    })
                    .collect()
            };

            let events = engine
                .publish_diagnostics(uri, items)
                .await
                .map_err(RpcCallError::engine)?;
            events_to_notifications(&events, engine.session(), self.position_encoding)
        };
        emit_notifications(&notifs, &self.methods, writer)?;
        Ok(())
    }

    async fn handle_inline_completion(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<Value, RpcCallError> {
        let p: InlineCompletionParams = parse_params(params)?;
        let uri = DocumentUri::new(p.text_document.uri);
        let manual = p
            .context
            .as_ref()
            .and_then(|c| c.trigger_kind)
            == Some(1);
        let cursor = lsp_pos_to_line_col(p.position);

        let (list, notifs) = {
            let mut engine = self.engine.lock().await;
            let mut ctx_events =
                update_cursor_preserving_meta(&mut engine, &uri, cursor, self.position_encoding)
                    .await?;
            let mut req_events = engine
                .request_suggest(uri.clone(), manual)
                .await
                .map_err(RpcCallError::engine)?;
            ctx_events.append(&mut req_events);

            let mut matched_suggestion: Option<Suggestion> = None;
            let mut other_events = Vec::new();
            for ev in ctx_events {
                match ev {
                    EngineEvent::Suggestion(s) if s.uri == uri => {
                        matched_suggestion = Some(s);
                    }
                    other => other_events.push(other),
                }
            }

            let list = match (matched_suggestion, engine.session().get(&uri)) {
                (Some(s), Some(doc)) => {
                    suggestion_to_inline_completion(&s, doc, self.position_encoding)
                }
                _ => InlineCompletionList { items: Vec::new() },
            };
            let notifs =
                events_to_notifications(&other_events, engine.session(), self.position_encoding);
            (list, notifs)
        };

        emit_notifications(&notifs, &self.methods, writer)?;
        serde_json::to_value(list).map_err(RpcCallError::internal)
    }

    async fn handle_suggest(
        &self,
        params: Option<Value>,
        is_request: bool,
        writer: &LspWriter,
    ) -> Result<Value, RpcCallError> {
        let p: SuggestParams = match params {
            Some(v) if !v.is_null() => serde_json::from_value(v).map_err(RpcCallError::invalid_params)?,
            _ => SuggestParams::default(),
        };

        let (wire_opt, notifs) = {
            let mut engine = self.engine.lock().await;
            let uri = p
                .resolve_uri()
                .or_else(|| engine.session().active_uri().cloned())
                .ok_or_else(|| RpcCallError::invalid_params("missing uri and no active document"))?;

            let mut all_events = if let Some(pos) = p.position {
                update_cursor_preserving_meta(
                    &mut engine,
                    &uri,
                    lsp_pos_to_line_col(pos),
                    self.position_encoding,
                )
                .await?
            } else {
                Vec::new()
            };

            let mut req_events = engine
                .request_suggest(uri.clone(), p.is_manual())
                .await
                .map_err(RpcCallError::engine)?;
            all_events.append(&mut req_events);

            if is_request {
                let mut matched: Option<Suggestion> = None;
                let mut others = Vec::new();
                for ev in all_events {
                    match ev {
                        EngineEvent::Suggestion(s) if s.uri == uri => matched = Some(s),
                        other => others.push(other),
                    }
                }
                let wire_opt = matched.map(|s| {
                    engine_suggestion_to_wire(&s, engine.session(), self.position_encoding)
                });
                let notifs =
                    events_to_notifications(&others, engine.session(), self.position_encoding);
                (wire_opt, notifs)
            } else {
                let notifs =
                    events_to_notifications(&all_events, engine.session(), self.position_encoding);
                (None, notifs)
            }
        };

        emit_notifications(&notifs, &self.methods, writer)?;
        serde_json::to_value(wire_opt).map_err(RpcCallError::internal)
    }

    async fn handle_context(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<(), RpcCallError> {
        let signal: LspClientSignal = parse_params(params)?;
        let fallback_ts = self.clock.now_ms();

        let notifs = {
            let mut engine = self.engine.lock().await;
            let events = match signal {
                LspClientSignal::ContextUpdate {
                    uri,
                    cursor,
                    selection,
                    visible_range,
                    multi_cursor_count,
                    completion_menu_open,
                    focused,
                    mode,
                } => engine
                    .update_context(
                        uri,
                        cursor,
                        selection,
                        visible_range,
                        multi_cursor_count,
                        completion_menu_open,
                        focused,
                        mode,
                    )
                    .await
                    .map_err(RpcCallError::engine)?,
                LspClientSignal::EditorInsertedText {
                    uri,
                    version,
                    range,
                    text,
                    cursor_after,
                } => engine
                    .editor_inserted_text(uri, version, range, &text, cursor_after)
                    .await
                    .map_err(RpcCallError::engine)?,
                LspClientSignal::EditClassification {
                    uri,
                    version,
                    source,
                } => {
                    engine
                        .classify_edit(uri, Some(version), &source)
                        .map_err(RpcCallError::engine)?;
                    Vec::new()
                }
                LspClientSignal::OutcomeReport(dto) => engine
                    .report_outcome(dto.into_outcome(fallback_ts))
                    .await
                    .map_err(RpcCallError::engine)?,
                LspClientSignal::PlanAction { plan_id, action } => engine
                    .handle_plan_action(plan_id, action)
                    .await
                    .map_err(RpcCallError::engine)?,
            };
            events_to_notifications(&events, engine.session(), self.position_encoding)
        };

        emit_notifications(&notifs, &self.methods, writer)?;
        Ok(())
    }

    async fn handle_plan(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<Value, RpcCallError> {
        let p: PlanRequestParams = match params {
            Some(v) if !v.is_null() => serde_json::from_value(v).map_err(RpcCallError::invalid_params)?,
            _ => PlanRequestParams::default(),
        };

        let action_str = p
            .action
            .as_deref()
            .unwrap_or("query")
            .trim()
            .to_ascii_lowercase();

        let (resp_dto, notifs) = {
            let mut engine = self.engine.lock().await;
            if matches!(action_str.as_str(), "query" | "get" | "inspect" | "") {
                let wire_plan = engine
                    .plan_queue()
                    .active_plan()
                    .map(|plan| plan_to_wire(plan, engine.session(), self.position_encoding));
                (
                    PlanResponseDto {
                        plan: wire_plan,
                        preview: None,
                    },
                    Vec::new(),
                )
            } else {
                let kind = parse_plan_action(&action_str)?;
                let plan_id = p
                    .plan_id
                    .or_else(|| engine.plan_queue().active_plan().map(|plan| plan.id))
                    .ok_or_else(|| RpcCallError::invalid_params("no active propagation plan"))?;
                let events = engine
                    .handle_plan_action(plan_id, kind)
                    .await
                    .map_err(RpcCallError::engine)?;

                let preview = if kind == PlanActionKind::PreviewPlan {
                    engine.last_bulk_preview().map(|bulk| {
                        bulk.steps
                            .iter()
                            .map(|s| StepPreviewDto {
                                step_index: s.step_index,
                                uri: s.uri.clone(),
                                is_unopened: s.is_unopened,
                                old_text: s.old_text.clone(),
                                new_text: s.new_text.clone(),
                                safety_flags: s.safety_flags.clone(),
                            })
                            .collect()
                    })
                } else {
                    None
                };

                let wire_plan = engine
                    .plan_queue()
                    .active_plan()
                    .map(|plan| plan_to_wire(plan, engine.session(), self.position_encoding));
                let notifs =
                    events_to_notifications(&events, engine.session(), self.position_encoding);
                (
                    PlanResponseDto {
                        plan: wire_plan,
                        preview,
                    },
                    notifs,
                )
            }
        };

        emit_notifications(&notifs, &self.methods, writer)?;
        serde_json::to_value(resp_dto).map_err(RpcCallError::internal)
    }

    async fn handle_outcome(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<(), RpcCallError> {
        let raw = params.ok_or_else(|| RpcCallError::invalid_params("missing outcome params"))?;
        let fallback_ts = self.clock.now_ms();
        let outcome = if let Ok(dto) = serde_json::from_value::<ClientOutcomeDto>(raw.clone()) {
            dto.into_outcome(fallback_ts)
        } else {
            serde_json::from_value::<Outcome>(raw).map_err(RpcCallError::invalid_params)?
        };

        let notifs = {
            let mut engine = self.engine.lock().await;
            let events = engine
                .report_outcome(outcome)
                .await
                .map_err(RpcCallError::engine)?;
            events_to_notifications(&events, engine.session(), self.position_encoding)
        };
        emit_notifications(&notifs, &self.methods, writer)?;
        Ok(())
    }

    async fn handle_consent(
        &self,
        params: Option<Value>,
        writer: &LspWriter,
    ) -> Result<Value, RpcCallError> {
        let p: ConsentParams = parse_params(params)?;
        let (snap, notifs) = {
            let mut engine = self.engine.lock().await;
            let events = if p.approved {
                engine
                    .approve_consent(&p.backend_id, &p.endpoint)
                    .map_err(RpcCallError::engine)?
            } else {
                Vec::new()
            };
            let snap = engine.status_snapshot();
            let notifs =
                events_to_notifications(&events, engine.session(), self.position_encoding);
            (snap, notifs)
        };
        emit_notifications(&notifs, &self.methods, writer)?;
        serde_json::to_value(snap).map_err(RpcCallError::internal)
    }
}

async fn update_cursor_preserving_meta(
    engine: &mut TabdEngine,
    uri: &DocumentUri,
    cursor: LineCol,
    enc: PositionEncoding,
) -> Result<Vec<EngineEvent>, RpcCallError> {
    let Some(meta) = engine.session().meta(uri).cloned() else {
        return Ok(Vec::new());
    };
    let selection = meta.selection.and_then(|sel| {
        let doc = tabd_engine::DocumentStore::get(engine.session(), uri)?;
        Some((
            doc.from_byte_offset(sel.start, enc),
            doc.from_byte_offset(sel.end, enc),
        ))
    });
    engine
        .update_context(
            uri.clone(),
            Some(cursor),
            selection,
            None,
            meta.multi_cursor_count,
            meta.completion_menu_open,
            meta.focused,
            meta.mode,
        )
        .await
        .map_err(RpcCallError::engine)
}

fn parse_plan_action(action: &str) -> Result<PlanActionKind, RpcCallError> {
    match action {
        "jumptostep" | "jump_to_step" | "jump" => Ok(PlanActionKind::JumpToStep),
        "acceptstep" | "accept_step" => Ok(PlanActionKind::AcceptStep),
        "rejectstep" | "reject_step" | "reject" => Ok(PlanActionKind::RejectStep),
        "previewplan" | "preview_plan" | "preview" => Ok(PlanActionKind::PreviewPlan),
        "acceptplan" | "accept_plan" | "acceptall" | "accept_all" => {
            Ok(PlanActionKind::AcceptPlan)
        }
        "dismissplan" | "dismiss_plan" | "dismiss" => Ok(PlanActionKind::DismissPlan),
        other => Err(RpcCallError::invalid_params(format!(
            "unknown plan action '{other}'"
        ))),
    }
}

fn map_lsp_severity(sev: Option<u8>) -> DiagnosticSeverity {
    match sev {
        Some(1) | None => DiagnosticSeverity::Error,
        Some(2) => DiagnosticSeverity::Warning,
        Some(3) => DiagnosticSeverity::Information,
        _ => DiagnosticSeverity::Hint,
    }
}

fn events_to_notifications(
    events: &[EngineEvent],
    session: &SessionState,
    enc: PositionEncoding,
) -> Vec<LspNotification> {
    let mut out = Vec::new();
    for ev in events {
        match ev {
            EngineEvent::Suggestion(s) => {
                out.push(LspNotification::Suggestion(engine_suggestion_to_wire(
                    s, session, enc,
                )));
            }
            EngineEvent::ClearSuggestion { uri, reason } => {
                out.push(LspNotification::ClearSuggestion {
                    uri: uri.clone(),
                    reason: reason.clone(),
                });
            }
            EngineEvent::Plan(plan) => {
                out.push(LspNotification::Plan(plan_to_wire(plan, session, enc)));
            }
            EngineEvent::ConsentRequired {
                backend_id,
                endpoint,
                summary,
            } => {
                out.push(LspNotification::ConsentRequired {
                    backend_id: backend_id.clone(),
                    endpoint: endpoint.clone(),
                    summary: summary.clone(),
                });
            }
            EngineEvent::StatusUpdate(snap) => {
                out.push(LspNotification::StatusUpdate(snap.clone()));
            }
            EngineEvent::NoEdit { .. } => {}
        }
    }
    out
}

fn engine_suggestion_to_wire(
    s: &Suggestion,
    session: &SessionState,
    enc: PositionEncoding,
) -> WireSuggestion {
    if let Some(doc) = tabd_engine::DocumentStore::get(session, &s.uri) {
        return suggestion_to_wire(s, doc, enc);
    }
    if let Some(path) = uri_to_path(&s.uri) {
        if let Ok(text) = fs::read_to_string(&path) {
            let doc = Document::new(s.uri.clone(), Some(path), "", s.base_version, &text);
            return suggestion_to_wire(s, &doc, enc);
        }
    }
    WireSuggestion {
        id: s.id,
        kind: s.kind,
        presentation: s.presentation,
        uri: s.uri.clone(),
        base_version: s.base_version,
        patches: s
            .patches
            .iter()
            .map(|p| WirePatch {
                range: LspRange::default(),
                old_text: p.old_text.clone(),
                new_text: p.new_text.clone(),
                word_segments: p.word_segments.clone(),
            })
            .collect(),
        cursor_target: None,
        tier: s.tier,
        origin: s.origin,
        accept_prob: s.accept_prob,
        safety_flags: s.safety_flags.clone(),
        plan_ref: s.plan_ref,
        created_ts_ms: s.created_ts_ms,
    }
}

fn emit_notifications(
    notifs: &[LspNotification],
    methods: &ProtocolMethodsConfig,
    writer: &LspWriter,
) -> Result<(), TransportError> {
    for n in notifs {
        let rpc = n.to_json_rpc(methods);
        writer.send_notification(&rpc)?;
    }
    Ok(())
}

fn parse_params<T: serde::de::DeserializeOwned>(params: Option<Value>) -> Result<T, RpcCallError> {
    let val = params.ok_or_else(|| RpcCallError::invalid_params("missing params"))?;
    serde_json::from_value(val).map_err(RpcCallError::invalid_params)
}

fn send_rpc_result(
    id: Option<JsonRpcId>,
    res: Result<Value, RpcCallError>,
    writer: &LspWriter,
) -> Result<(), LspServerError> {
    let Some(req_id) = id else {
        if let Err(e) = res {
            tracing::warn!(code = e.code, message = %e.message, "LSP notification handler error");
        }
        return Ok(());
    };
    let resp = match res {
        Ok(val) => JsonRpcResponse::ok(req_id, val),
        Err(err) => JsonRpcResponse::err(Some(req_id), err.code, err.message),
    };
    writer.send_response(&resp)?;
    Ok(())
}

fn send_unit_or_error(
    id: Option<JsonRpcId>,
    res: Result<(), RpcCallError>,
    writer: &LspWriter,
) -> Result<(), LspServerError> {
    send_rpc_result(id, res.map(|()| serde_json::json!({ "ok": true })), writer)
}

struct RpcCallError {
    code: i64,
    message: String,
}

impl RpcCallError {
    fn invalid_params(msg: impl std::fmt::Display) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: msg.to_string(),
        }
    }

    fn engine(err: EngineError) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message: err.to_string(),
        }
    }

    fn internal(err: impl std::fmt::Display) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message: err.to_string(),
        }
    }
}

impl From<TransportError> for RpcCallError {
    fn from(err: TransportError) -> Self {
        Self::internal(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tabd_backends::{MockBackend, MockProfile, MockScriptedResponse};
    use tabd_core::{
        BackendPreset, BackendCapabilities, NoopTraceSink, TriggerPreset, VirtualClock,
    };
    use tokio::io::{duplex, AsyncBufReadExt, BufReader};

    use crate::messages::JsonRpcNotification;
    use crate::transport::write_lsp_message;

    fn test_engine() -> (Arc<Mutex<TabdEngine>>, Arc<VirtualClock>, Config) {
        let mut cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Balanced);
        cfg.filter.enabled = false;
        let clock = Arc::new(VirtualClock::new(1_000));
        let mock = MockBackend::new(
            MockProfile::Custom {
                ttft_ms: 0,
                tokens_per_sec: 10_000.0,
                error_rate: 0.0,
            },
            42,
            clock.clone(),
        )
        .with_capabilities(BackendCapabilities::mock());
        mock.set_default_response(MockScriptedResponse::text(
            "<span id=\"1\">\nfn main() {\n    let x = 42;\n}\n</span>",
        ));
        let mock = Arc::new(mock);
        let engine = TabdEngine::new(
            cfg.clone(),
            clock.clone(),
            Some(mock),
            None,
            Arc::new(NoopTraceSink),
            None,
        )
        .unwrap();
        (Arc::new(Mutex::new(engine)), clock, cfg)
    }

    async fn read_rpc_value<R: AsyncBufRead + Unpin>(reader: &mut R) -> Value {
        let raw = read_lsp_message(reader).await.unwrap().unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    async fn send_rpc<W: AsyncWrite + Unpin>(writer: &mut W, msg: Value) {
        let bytes = serde_json::to_vec(&msg).unwrap();
        write_lsp_message(writer, &bytes).await.unwrap();
    }

    #[tokio::test]
    async fn full_lsp_lifecycle_over_duplex() {
        let (engine, clock, cfg) = test_engine();
        let server = LspServer::new(engine, &cfg);

        let (client_io, server_io) = duplex(65536);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server.run(BufReader::new(server_read), server_write).await
        });

        let mut cr = BufReader::new(client_read);

        // 1. initialize (UTF-16 negotiation)
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "capabilities": {
                        "general": { "positionEncodings": ["utf-16", "utf-8"] }
                    }
                }
            }),
        )
        .await;
        let init_resp = read_rpc_value(&mut cr).await;
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["capabilities"]["positionEncoding"], "utf-16");
        assert_eq!(init_resp["result"]["capabilities"]["textDocumentSync"]["change"], 2);
        assert_eq!(init_resp["result"]["capabilities"]["inlineCompletionProvider"], true);

        // 2. initialized
        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
        )
        .await;

        // 3. didOpen
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": "file:///main.rs",
                        "languageId": "rust",
                        "version": 1,
                        "text": "fn main() {\n    let x = 1;\n}\n"
                    }
                }
            }),
        )
        .await;

        // 4. didChange
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": "file:///main.rs", "version": 2 },
                    "contentChanges": [{
                        "range": {
                            "start": { "line": 1, "character": 12 },
                            "end": { "line": 1, "character": 13 }
                        },
                        "text": "4"
                    }]
                }
            }),
        )
        .await;

        // Barrier so server finishes processing didChange before advancing VirtualClock
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tabd/status",
                "params": {}
            }),
        )
        .await;
        let _ = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(99)) {
                break v;
            }
        };

        // 5. Advance virtual clock past adaptive pause, then tabd/suggest -> receives WireSuggestion
        clock.advance_ms(600);
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tabd/suggest",
                "params": {
                    "uri": "file:///main.rs",
                    "reason": "typing"
                }
            }),
        )
        .await;

        let suggest_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(2)) {
                break v;
            }
        };
        let wire_sugg: WireSuggestion = serde_json::from_value(suggest_resp["result"].clone()).unwrap();
        assert_eq!(wire_sugg.uri, DocumentUri::from("file:///main.rs"));
        assert!(!wire_sugg.patches.is_empty());

        // 6. textDocument/inlineCompletion (serves cached suggestion)
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "textDocument/inlineCompletion",
                "params": {
                    "textDocument": { "uri": "file:///main.rs" },
                    "position": { "line": 1, "character": 13 },
                    "context": { "triggerKind": 2 }
                }
            }),
        )
        .await;
        let inline_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(3)) {
                break v;
            }
        };
        let inline_list: InlineCompletionList =
            serde_json::from_value(inline_resp["result"].clone()).unwrap();
        assert!(!inline_list.items.is_empty());

        // 7. tabd/outcome
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tabd/outcome",
                "params": {
                    "outcome": "accepted",
                    "suggestion_id": wire_sugg.id
                }
            }),
        )
        .await;
        let outcome_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(4)) {
                break v;
            }
        };
        assert_eq!(outcome_resp["result"]["ok"], true);

        // 8. tabd/status
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tabd/status",
                "params": {}
            }),
        )
        .await;
        let status_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(5)) {
                break v;
            }
        };
        let snap: tabd_engine::StatusSnapshot =
            serde_json::from_value(status_resp["result"].clone()).unwrap();
        assert!(snap.total_requests >= 1);

        // 9. shutdown + exit
        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "id": 6, "method": "shutdown" }),
        )
        .await;
        let shut_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(6)) {
                break v;
            }
        };
        assert!(shut_resp["error"].is_null());

        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "method": "exit" }),
        )
        .await;
        drop(client_write);

        let exit_code = server_task.await.unwrap().unwrap();
        assert_eq!(exit_code, 0);
        // Ensure no lingering unread frames fail
        let _ = JsonRpcNotification::new("noop", None);
        let _ = cr.fill_buf().await.unwrap();
    }

    #[tokio::test]
    async fn custom_methods_aliases_context_plan_consent_and_pause_ticker() {
        let (engine, clock, mut cfg) = test_engine();
        cfg.protocol.methods.suggest = "custom/suggest".into();
        cfg.protocol.methods.notify_suggestion = "custom/suggestion".into();

        let server = LspServer::new(engine, &cfg)
            .with_clock(clock.clone())
            .with_pause_poll_interval(Duration::from_millis(10));

        let (client_io, server_io) = duplex(65536);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server.run(BufReader::new(server_read), server_write).await
        });
        let mut cr = BufReader::new(client_read);

        // Request before initialize -> SERVER_NOT_INITIALIZED (-32002)
        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "id": 10, "method": "tabd/status" }),
        )
        .await;
        let pre_init = read_rpc_value(&mut cr).await;
        assert_eq!(pre_init["error"]["code"], SERVER_NOT_INITIALIZED);

        // Initialize
        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await;
        let _ = read_rpc_value(&mut cr).await;

        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": "file:///main.rs",
                        "languageId": "rust",
                        "version": 1,
                        "text": "fn main() {\n    let x = 1;\n}\n"
                    }
                }
            }),
        )
        .await;

        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": "file:///main.rs", "version": 2 },
                    "contentChanges": [{
                        "range": {
                            "start": { "line": 1, "character": 12 },
                            "end": { "line": 1, "character": 13 }
                        },
                        "text": "4"
                    }]
                }
            }),
        )
        .await;

        // Barrier
        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tabd/status" }),
        )
        .await;
        let _ = read_rpc_value(&mut cr).await;

        // Advance VirtualClock past adaptive pause and wait for pause ticker notification
        clock.advance_ms(600);
        let notif = read_rpc_value(&mut cr).await;
        assert_eq!(notif["method"], "custom/suggestion");
        let paused_sugg_id = notif["params"]["id"].as_u64().unwrap();

        // Reject the fast suggestion so a manual Deep-tier request can display
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "tabd/outcome",
                "params": { "outcome": "rejected", "suggestion_id": paused_sugg_id }
            }),
        )
        .await;

        // Copilot-compatible alias `textDocument/inlineEdit`
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "textDocument/inlineEdit",
                "params": {
                    "textDocument": { "uri": "file:///main.rs" },
                    "reason": "manual"
                }
            }),
        )
        .await;
        let alias_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(3)) {
                break v;
            }
        };
        assert!(alias_resp["result"].is_object());

        // tabd/context multi-cursor clears suggestion
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tabd/context",
                "params": {
                    "type": "contextUpdate",
                    "uri": "file:///main.rs",
                    "multi_cursor_count": 2,
                    "completion_menu_open": false,
                    "focused": true
                }
            }),
        )
        .await;
        let mut saw_clear = false;
        loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("method").and_then(|m| m.as_str()) == Some("tabd/clearSuggestion") {
                saw_clear = true;
            }
            if v.get("id") == Some(&serde_json::json!(4)) {
                break;
            }
        }
        assert!(saw_clear);

        // tabd/plan query (no active plan -> null)
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tabd/plan",
                "params": { "action": "query" }
            }),
        )
        .await;
        let plan_resp = read_rpc_value(&mut cr).await;
        assert!(plan_resp["result"]["plan"].is_null());

        // tabd/consent
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tabd/consent",
                "params": {
                    "backend_id": "openai",
                    "endpoint": "https://api.openai.com/v1",
                    "approved": true
                }
            }),
        )
        .await;
        let consent_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(6)) {
                break v;
            }
        };
        assert!(consent_resp["result"]["session_id"].is_string());

        // Exit without shutdown -> exit code 1
        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "method": "exit" }),
        )
        .await;
        drop(client_write);
        let exit_code = server_task.await.unwrap().unwrap();
        assert_eq!(exit_code, 1);
    }

    #[tokio::test]
    async fn multi_hunk_external_classification_and_utf16_selection_preserved() {
        let (engine, _clock, mut cfg) = test_engine();
        cfg.trigger_preset = TriggerPreset::Eager;
        let server = LspServer::new(engine.clone(), &cfg);
        let (client_io, server_io) = duplex(65536);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server.run(BufReader::new(server_read), server_write).await
        });
        let mut cr = BufReader::new(client_read);

        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "capabilities": {
                        "general": { "positionEncodings": ["utf-16"] }
                    }
                }
            }),
        )
        .await;
        let _ = read_rpc_value(&mut cr).await;

        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": "file:///fmt.rs",
                        "languageId": "rust",
                        "version": 1,
                        "text": "fn main() {\n    let a = \"🦀\";\n    let b = 2;\n}\n"
                    }
                }
            }),
        )
        .await;

        // Classify version 2 as external, then send TWO content_changes in one didChange batch
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "tabd/context",
                "params": {
                    "type": "editClassification",
                    "uri": "file:///fmt.rs",
                    "version": 2,
                    "source": "external"
                }
            }),
        )
        .await;
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": "file:///fmt.rs", "version": 2 },
                    "contentChanges": [
                        {
                            "range": {
                                "start": { "line": 1, "character": 16 },
                                "end": { "line": 1, "character": 16 }
                            },
                            "text": " "
                        },
                        {
                            "range": {
                                "start": { "line": 2, "character": 12 },
                                "end": { "line": 2, "character": 13 }
                            },
                            "text": "3"
                        }
                    ]
                }
            }),
        )
        .await;
        let ch_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(2)) {
                break v;
            }
        };
        assert_eq!(ch_resp["result"]["ok"], true);
        {
            let eng = engine.lock().await;
            assert!(eng.coalescer().pending().is_none());
            assert!(eng.coalescer().closed_events().is_empty());
        }

        // Send ContextUpdate with selection on line 1 across surrogate '🦀', then tabd/suggest with position
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tabd/context",
                "params": {
                    "type": "contextUpdate",
                    "uri": "file:///fmt.rs",
                    "cursor": { "line": 1, "col": 15 },
                    "selection": [
                        { "line": 1, "col": 4 },
                        { "line": 1, "col": 17 }
                    ],
                    "multi_cursor_count": 1,
                    "completion_menu_open": false,
                    "focused": true
                }
            }),
        )
        .await;
        let ctx_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(3)) {
                break v;
            }
        };
        assert_eq!(ctx_resp["result"]["ok"], true);
        send_rpc(
            &mut client_write,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tabd/suggest",
                "params": {
                    "uri": "file:///fmt.rs",
                    "position": { "line": 1, "character": 15 },
                    "reason": "manual"
                }
            }),
        )
        .await;
        let suggest_resp = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(4)) {
                break v;
            }
        };
        assert!(suggest_resp["error"].is_null());
        {
            let eng = engine.lock().await;
            assert!(
                eng.session().selection(&DocumentUri::from("file:///fmt.rs")).is_some(),
                "tabd/suggest position update must preserve existing selection"
            );
        }

        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown" }),
        )
        .await;
        let _ = loop {
            let v = read_rpc_value(&mut cr).await;
            if v.get("id") == Some(&serde_json::json!(5)) {
                break v;
            }
        };
        send_rpc(
            &mut client_write,
            serde_json::json!({ "jsonrpc": "2.0", "method": "exit" }),
        )
        .await;
        drop(client_write);
        assert_eq!(server_task.await.unwrap().unwrap(), 0);
    }
}
