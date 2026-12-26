mod diagnostic_refresh;
mod dispatch;
mod go_environment;
mod protocol;
mod rpc_telemetry;
mod scheduler;
mod scope;
mod semantic;
#[cfg(test)]
mod symbol_request_tests;
mod symbols;
mod telemetry;
#[cfg(test)]
mod test_support;
mod transport;
mod workspace;
mod workspace_roots;

use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use crossbeam_channel::{Receiver, TryRecvError, at, bounded, never, select_biased, unbounded};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request};
use lsp_types::{
    CancelParams, DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
    DidChangeWorkspaceFoldersParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, InitializeParams, NumberOrString, OneOf, PositionEncodingKind,
    PublishDiagnosticsParams, ServerCapabilities, ServerInfo, TextDocumentSyncCapability,
    TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions, Uri,
    WorkspaceFolder, WorkspaceFoldersServerCapabilities, WorkspaceServerCapabilities,
    notification::{
        Cancel, DidChangeConfiguration, DidChangeTextDocument, DidChangeWatchedFiles,
        DidChangeWorkspaceFolders, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
        Exit, Initialized, Notification as _,
    },
    request::{Initialize, Request as _, Shutdown},
};
use serde_json::Value;

use diagnostic_refresh::DiagnosticRefresh;
use go_environment::{EnvironmentOverrides, GoEnvironment, environment_overrides};
use protocol::{RequestResult, file_path, invalid_params, path_uri, send_response};
use scheduler::{DiagnosticConsumer, DiagnosticMode, Scheduler, WorkspaceResult};
use semantic::Engine;
use workspace::path_key;

#[cfg(test)]
mod main_event_loop_tests;

#[cfg(test)]
use lsp_server::{RequestId, Response};
#[cfg(test)]
use lsp_types::request::{DocumentSymbolRequest, WorkspaceSymbolRequest};

const PREWARM_TESTS: &str = "RS_GOPLS_PREWARM_TESTS";

enum State {
    Starting(GoEnvironment, Option<transport::TypedResponses>),
    Running(Box<Running>),
    Shutdown,
}

impl State {
    #[cfg(test)]
    fn starting() -> Self {
        Self::Starting(GoEnvironment::capture(), None)
    }
}

struct Running {
    engine: Engine,
    typed_responses: Option<transport::TypedResponses>,
    watch_files: bool,
    client_features: dispatch::ClientFeatures,
    diagnostic_mode: DiagnosticMode,
    diagnostic_refresh: Option<DiagnosticRefresh>,
    scheduler: Scheduler,
}

impl Running {
    fn large_document_parsed(
        &mut self,
        connection: &Connection,
        result: semantic::OpenParseResult,
    ) -> Result<()> {
        if self.engine.complete_open_parse(result)?.is_some() {
            self.scheduler
                .revalidate_diagnostics(&mut self.engine, connection)?;
        }
        self.replay_open_requests(connection, false)
    }

    fn replay_open_requests(
        &mut self,
        connection: &Connection,
        semantic_tokens_only: bool,
    ) -> Result<()> {
        for request in self
            .scheduler
            .take_ready_open_requests(&self.engine, semantic_tokens_only)
        {
            let _trace = rpc_telemetry::step(&request.id, false);
            dispatch::handle(
                connection,
                self.typed_responses.as_ref(),
                &mut self.engine,
                &mut self.scheduler,
                self.client_features,
                request,
            )?;
        }
        Ok(())
    }

    fn workspace_loaded(&mut self, connection: &Connection, update: WorkspaceResult) -> Result<()> {
        telemetry::invalidate_path_hashes();
        if self
            .scheduler
            .workspace_loaded(&mut self.engine, connection, update)?
        {
            self.workspace_diagnostics_changed(connection)?;
        }
        Ok(())
    }

    fn publish_document(&mut self, connection: &Connection, path: &Path, uri: Uri) -> Result<()> {
        if !self.scheduler.watching_files()
            && matches!(self.diagnostic_mode, DiagnosticMode::Push { .. })
            && self.engine.is_open(path)
        {
            self.scheduler.submit_diagnostics(
                &mut self.engine,
                connection,
                path.to_owned(),
                DiagnosticConsumer::Push(uri),
                "publish_diagnostics",
            )?;
        }
        Ok(())
    }

    fn advance_watched_files(&mut self, connection: &Connection, now: Instant) -> Result<()> {
        let Some(changes) = self.scheduler.take_watched_files(now) else {
            return Ok(());
        };
        let before = self.engine.workspace_load();
        for (path, _) in &changes {
            self.scheduler.interrupt_completion_for_path(path);
        }
        self.engine.watched_files_changed(&changes);
        self.scheduler
            .revalidate_completion(&self.engine, connection)?;
        for (path, _) in &changes {
            if !self.engine.is_open(path) {
                self.scheduler.watched_document_modified(connection, path)?;
            }
        }
        let after = self.engine.workspace_load();
        if after != before {
            self.scheduler
                .workspace_modified(connection, after, "watched_files")?;
        }
        self.scheduler
            .revalidate_diagnostics(&mut self.engine, connection)?;
        self.replay_open_requests(connection, false)?;
        self.publish_open_documents(connection)
    }

    fn publish_open_documents(&mut self, connection: &Connection) -> Result<()> {
        if matches!(self.diagnostic_mode, DiagnosticMode::Push { .. }) {
            for path in self.engine.open_document_paths() {
                if let Err(error) = self.publish_document(connection, &path, path_uri(&path)?) {
                    eprintln!("rs-gopls: diagnostics for {}: {error:#}", path.display());
                }
            }
        }
        Ok(())
    }

    fn workspace_diagnostics_changed(&mut self, connection: &Connection) -> Result<()> {
        if let Some(refresh) = &mut self.diagnostic_refresh {
            refresh.workspace_changed(self.engine.workspace_load().generation, Instant::now());
            Ok(())
        } else {
            self.publish_open_documents(connection)
        }
    }

    fn diagnostic_deadline(&self) -> Option<Instant> {
        self.scheduler
            .diagnostic_deadline()
            .into_iter()
            .chain(
                self.diagnostic_refresh
                    .as_ref()
                    .and_then(DiagnosticRefresh::deadline),
            )
            .chain(
                self.scheduler
                    .semantic_refresh
                    .as_ref()
                    .and_then(scheduler::semantic_refresh::SemanticRefresh::deadline),
            )
            .min()
    }

    fn collect_diagnostic_refresh(&mut self, now: Instant) {
        if let Some(refresh) = &mut self.diagnostic_refresh {
            for mark in self.scheduler.drain_diagnostic_refresh() {
                refresh.document_changed(mark, now);
            }
        }
    }

    fn advance_diagnostics(&mut self, connection: &Connection, now: Instant) -> Result<()> {
        self.scheduler
            .advance_diagnostics(&mut self.engine, connection, now)?;
        self.collect_diagnostic_refresh(now);
        if let Some(refresh) = &mut self.diagnostic_refresh {
            refresh.advance(
                connection,
                now,
                self.engine.workspace_load().generation,
                |mark| {
                    self.scheduler
                        .diagnostic_refresh_is_current(&mut self.engine, mark)
                },
            )?;
        }
        Ok(())
    }

    fn advance_search(&mut self, connection: &Connection) -> Result<()> {
        self.scheduler.advance_search(&mut self.engine, connection)
    }
}

// Keep the existing in-memory symbol request harness attached to the session.
#[cfg(test)]
impl std::ops::Deref for Running {
    type Target = Scheduler;

    fn deref(&self) -> &Self::Target {
        &self.scheduler
    }
}

#[cfg(test)]
impl std::ops::DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.scheduler
    }
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "version") {
        let name = env!("CARGO_PKG_NAME");
        let version = env!("CARGO_PKG_VERSION");
        match args.next() {
            None => println!("{name} {version}"),
            Some(flag) if flag == "-json" && args.next().is_none() => {
                let info = serde_json::json!({ "Main": { "Path": name, "Version": version } });
                println!("{info}");
            }
            _ => anyhow::bail!("usage: {name} version [-json]"),
        }
        return Ok(());
    }

    let _telemetry = telemetry::Session::start();
    let (connection, threads, typed_responses) =
        transport::stdio(Engine::large_file_memory_enabled())?;
    let result = serve_state_with_times(
        &connection,
        State::Starting(GoEnvironment::capture(), typed_responses),
        Some(&threads.notification_times),
    );
    drop(connection);
    result?;
    semantic::flush_stub_cache();
    threads.join().context("joining LSP transport threads")
}

#[cfg(test)]
fn serve(connection: &Connection) -> Result<()> {
    serve_state(connection, State::starting())
}

#[cfg(test)]
fn serve_state(connection: &Connection, state: State) -> Result<()> {
    serve_state_with_times(connection, state, None)
}

const EVENTS_PER_FAIR_TURN: u8 = 8;

type Received<T> = std::result::Result<T, crossbeam_channel::RecvError>;

enum LoopEvent {
    Client(Received<Message>),
    Graph(Received<WorkspaceResult>),
    WorkspaceTimer,
    OpenParse(Received<semantic::OpenParseResult>),
    Completion(Received<scheduler::CompletionResult>),
    Highlight(Received<scheduler::HighlightCompletion>),
    SemanticTokens(Received<scheduler::SemanticTokensCompletion>),
    Diagnostics(Received<scheduler::DiagnosticCompletion>),
    DiagnosticTimer,
    SharedDiskWake,
    ReferenceWake,
    ImplementationWake,
    ImplementationTimer,
    Search(Received<()>),
    IdleImplementation(Received<()>),
}

struct EventChannels<'a> {
    client: &'a Receiver<Message>,
    graph: &'a Receiver<WorkspaceResult>,
    workspace_timer: &'a Receiver<Instant>,
    open_parse: &'a Receiver<semantic::OpenParseResult>,
    completion: &'a Receiver<scheduler::CompletionResult>,
    highlight: &'a Receiver<scheduler::HighlightCompletion>,
    semantic_tokens: &'a Receiver<scheduler::SemanticTokensCompletion>,
    diagnostics: &'a Receiver<scheduler::DiagnosticCompletion>,
    diagnostic_timer: &'a Receiver<Instant>,
    shared_disk_wake: &'a Receiver<()>,
    reference_wake: &'a Receiver<()>,
    implementation_wake: &'a Receiver<()>,
    implementation_timer: &'a Receiver<Instant>,
    search: &'a Receiver<()>,
    idle_implementation: &'a Receiver<()>,
}

impl EventChannels<'_> {
    fn select(&self) -> LoopEvent {
        select_biased! {
            recv(self.client) -> value => LoopEvent::Client(value),
            recv(self.graph) -> value => LoopEvent::Graph(value),
            recv(self.workspace_timer) -> _ => LoopEvent::WorkspaceTimer,
            recv(self.open_parse) -> value => LoopEvent::OpenParse(value),
            recv(self.completion) -> value => LoopEvent::Completion(value),
            recv(self.highlight) -> value => LoopEvent::Highlight(value),
            recv(self.semantic_tokens) -> value => LoopEvent::SemanticTokens(value),
            recv(self.diagnostics) -> value => LoopEvent::Diagnostics(value),
            recv(self.diagnostic_timer) -> _ => LoopEvent::DiagnosticTimer,
            recv(self.shared_disk_wake) -> _ => LoopEvent::SharedDiskWake,
            recv(self.reference_wake) -> _ => LoopEvent::ReferenceWake,
            recv(self.implementation_wake) -> _ => LoopEvent::ImplementationWake,
            recv(self.implementation_timer) -> _ => LoopEvent::ImplementationTimer,
            recv(self.search) -> value => LoopEvent::Search(value),
            recv(self.idle_implementation) -> value => LoopEvent::IdleImplementation(value),
        }
    }

    fn poll_background(&self, cursor: &mut usize) -> Option<LoopEvent> {
        let sources: &[fn(&Self) -> Option<LoopEvent>] = &[
            |ch| poll_event(ch.graph, LoopEvent::Graph),
            |ch| poll_event(ch.workspace_timer, |_| LoopEvent::WorkspaceTimer),
            |ch| poll_event(ch.open_parse, LoopEvent::OpenParse),
            |ch| poll_event(ch.completion, LoopEvent::Completion),
            |ch| poll_event(ch.highlight, LoopEvent::Highlight),
            |ch| poll_event(ch.semantic_tokens, LoopEvent::SemanticTokens),
            |ch| poll_event(ch.diagnostics, LoopEvent::Diagnostics),
            |ch| poll_event(ch.diagnostic_timer, |_| LoopEvent::DiagnosticTimer),
            |ch| poll_event(ch.shared_disk_wake, |_| LoopEvent::SharedDiskWake),
            |ch| poll_event(ch.reference_wake, |_| LoopEvent::ReferenceWake),
            |ch| poll_event(ch.implementation_wake, |_| LoopEvent::ImplementationWake),
            |ch| poll_event(ch.implementation_timer, |_| LoopEvent::ImplementationTimer),
            |ch| poll_event(ch.search, LoopEvent::Search),
            |ch| poll_event(ch.idle_implementation, LoopEvent::IdleImplementation),
        ];
        for _ in 0..sources.len() {
            let probe = sources[*cursor];
            *cursor = (*cursor + 1) % sources.len();
            if let Some(event) = probe(self) {
                return Some(event);
            }
        }
        None
    }
}

fn poll_event<T>(
    receiver: &Receiver<T>,
    event: impl FnOnce(Received<T>) -> LoopEvent,
) -> Option<LoopEvent> {
    match receiver.try_recv() {
        Ok(value) => Some(event(Ok(value))),
        Err(TryRecvError::Disconnected) => Some(event(Err(crossbeam_channel::RecvError))),
        Err(TryRecvError::Empty) => None,
    }
}

#[derive(Default)]
struct FairTurn {
    ordinary_events: u8,
    client_checked: bool,
    background_cursor: usize,
}

impl FairTurn {
    fn next(&mut self, channels: &EventChannels<'_>) -> LoopEvent {
        if self.ordinary_events == EVENTS_PER_FAIR_TURN {
            if !self.client_checked {
                self.client_checked = true;
                if let Some(event) = poll_event(channels.client, LoopEvent::Client) {
                    // Run maintenance after the client event before deciding
                    // which background sources are enabled for this turn.
                    return event;
                }
            }
            self.client_checked = false;
            self.ordinary_events = 0;
            if let Some(event) = channels.poll_background(&mut self.background_cursor) {
                return event;
            }
        }
        self.ordinary_events += 1;
        channels.select()
    }
}

fn serve_state_with_times(
    connection: &Connection,
    mut state: State,
    notification_times: Option<&transport::NotificationTimes>,
) -> Result<()> {
    let (load_sender, load_receiver) = unbounded();
    let load_idle = never();
    let (search_token, search_ready) = bounded(1);
    let search_idle = never();
    let completion_idle = never();
    let diagnostic_idle = never();
    let highlight_idle = never();
    let semantic_tokens_idle = never();
    let open_parse_idle = never();
    let mut fair_turn = FairTurn::default();
    search_token
        .send(())
        .context("scheduling navigation searches")?;
    loop {
        let _disk_scope = telemetry::enter_context(None);
        let watching =
            matches!(&state, State::Running(running) if running.scheduler.watching_files());
        let graph_updates = if watching { &load_idle } else { &load_receiver };
        let workspace_timer = match &state {
            State::Running(running) => running
                .scheduler
                .workspace_deadline()
                .map_or_else(never, at),
            _ => never(),
        };
        let diagnostic_timer = match &state {
            State::Running(running) if !watching => {
                running.diagnostic_deadline().map_or_else(never, at)
            }
            _ => never(),
        };
        let implementation_timer = match &state {
            State::Running(running) if !watching => running
                .engine
                .implementation_index_deadline(Instant::now())
                .map_or_else(never, at),
            _ => never(),
        };
        let (search_receiver, idle_implementation_receiver) = match &state {
            State::Running(running) if !watching => {
                if running.scheduler.ready_search(&running.engine).is_some() {
                    (&search_ready, &search_idle)
                } else if running.scheduler.idle_implementation_ready(&running.engine) {
                    (&search_idle, &search_ready)
                } else {
                    (&search_idle, &search_idle)
                }
            }
            _ => (&search_idle, &search_idle),
        };
        let (
            completion_receiver,
            reference_wake,
            implementation_wake,
            shared_disk_wake,
            open_parse_wake,
            diagnostic_receiver,
            highlight_receiver,
            semantic_tokens_receiver,
        ) = match &state {
            State::Running(running) => (
                if watching {
                    &completion_idle
                } else {
                    running
                        .scheduler
                        .completion_results()
                        .unwrap_or(&completion_idle)
                },
                running.engine.reference_wake(),
                running.engine.implementation_wake(),
                running.engine.shared_disk_wake(),
                running.engine.open_parse_wake(),
                if watching {
                    &diagnostic_idle
                } else {
                    running
                        .scheduler
                        .diagnostic_completions()
                        .unwrap_or(&diagnostic_idle)
                },
                if watching {
                    &highlight_idle
                } else {
                    running
                        .scheduler
                        .highlight_completions()
                        .unwrap_or(&highlight_idle)
                },
                running
                    .scheduler
                    .semantic_tokens_results()
                    .unwrap_or(&semantic_tokens_idle),
            ),
            _ => (
                &completion_idle,
                &search_idle,
                &search_idle,
                &search_idle,
                &open_parse_idle,
                &diagnostic_idle,
                &highlight_idle,
                &semantic_tokens_idle,
            ),
        };
        let event = fair_turn.next(&EventChannels {
            client: &connection.receiver,
            graph: graph_updates,
            workspace_timer: &workspace_timer,
            open_parse: open_parse_wake,
            completion: completion_receiver,
            highlight: highlight_receiver,
            semantic_tokens: semantic_tokens_receiver,
            diagnostics: diagnostic_receiver,
            diagnostic_timer: &diagnostic_timer,
            shared_disk_wake: shared_disk_wake,
            reference_wake: reference_wake,
            implementation_wake: implementation_wake,
            implementation_timer: &implementation_timer,
            search: search_receiver,
            idle_implementation: idle_implementation_receiver,
        });
        match event {
            LoopEvent::Client(message) => {
                let Ok(message) = message else {
                    break;
                };
                match message {
                    Message::Request(request) => {
                        let initializing = matches!(state, State::Starting(..))
                            && request.method == Initialize::METHOD;
                        handle_request(connection, &mut state, request)?;
                        if initializing && let State::Running(running) = &state {
                            running.engine.prewarm_completion_sdk(false);
                        }
                    }
                    Message::Notification(notification) if notification.method == Exit::METHOD => {
                        ensure!(
                            matches!(state, State::Shutdown),
                            "exit arrived before shutdown"
                        );
                        break;
                    }
                    Message::Notification(notification) => {
                        let received = notification_times
                            .and_then(|times| times.selected(&notification.method));
                        let dispatch_queue_ms = received
                            .filter(|_| telemetry::enabled())
                            .map(telemetry::elapsed);
                        if let State::Running(running) = &mut state {
                            let Notification { method, params } = notification;
                            if method == Initialized::METHOD
                                && std::mem::take(&mut running.watch_files)
                            {
                                register_file_watches(connection)?;
                            } else if let Err(error) = handle_notification_with_delay(
                                connection,
                                running,
                                &method,
                                params,
                                dispatch_queue_ms,
                            ) {
                                eprintln!("rs-gopls: {method}: {error:#}");
                            }
                        }
                    }
                    Message::Response(response) => {
                        if let State::Running(running) = &mut state {
                            if let Some(refresh) = &mut running.diagnostic_refresh {
                                refresh.response(&response);
                            }
                            if let Some(refresh) = &mut running.scheduler.semantic_refresh {
                                refresh.response(&response);
                            }
                        }
                    }
                }
            }
            LoopEvent::Graph(update) => {
                if let State::Running(running) = &mut state {
                    running.workspace_loaded(
                        connection,
                        update.context("receiving Go package metadata")?,
                    )?;
                }
            }
            LoopEvent::WorkspaceTimer
            | LoopEvent::SharedDiskWake
            | LoopEvent::ReferenceWake
            | LoopEvent::ImplementationWake
            | LoopEvent::ImplementationTimer => {}
            LoopEvent::OpenParse(completed) => {
                if let State::Running(running) = &mut state {
                    running.large_document_parsed(
                        connection,
                        completed.context("receiving opened Go document syntax")?,
                    )?;
                }
            }
            LoopEvent::Completion(completed) => {
                if let State::Running(running) = &mut state {
                    match completed {
                        Ok(completed) => running.scheduler.complete_completion(
                            &mut running.engine,
                            connection,
                            completed,
                        )?,
                        Err(_) => running.scheduler.completion_worker_stopped(connection)?,
                    }
                }
            }
            LoopEvent::Highlight(completed) => {
                if let State::Running(running) = &mut state {
                    let completed = completed.context("receiving Go document highlights")?;
                    running.scheduler.complete_highlight(
                        &mut running.engine,
                        connection,
                        completed,
                    )?;
                }
            }
            LoopEvent::SemanticTokens(completed) => {
                if let State::Running(running) = &mut state {
                    match completed {
                        Ok(completed) => running.scheduler.complete_semantic_tokens(
                            &running.engine,
                            connection,
                            completed,
                        )?,
                        Err(_) => running
                            .scheduler
                            .semantic_tokens_worker_stopped(connection)?,
                    }
                }
            }
            LoopEvent::Diagnostics(completed) => {
                if let State::Running(running) = &mut state {
                    let completed = completed.context("receiving Go diagnostics")?;
                    running.scheduler.complete_diagnostics(
                        &mut running.engine,
                        connection,
                        completed,
                    )?;
                }
            }
            LoopEvent::DiagnosticTimer => {
                if let State::Running(running) = &mut state {
                    running.advance_diagnostics(connection, Instant::now())?;
                }
            }
            LoopEvent::Search(ready) => {
                ready.context("receiving navigation search work")?;
                if let State::Running(running) = &mut state {
                    running.advance_search(connection)?;
                }
                search_token
                    .send(())
                    .context("scheduling further navigation searches")?;
            }
            LoopEvent::IdleImplementation(ready) => {
                ready.context("receiving idle implementation indexing work")?;
                // A worker can publish a shared load after select has chosen the idle branch.
                if let State::Running(running) = &mut state
                    && running.scheduler.idle_implementation_ready(&running.engine)
                    && running.scheduler.ready_search(&running.engine).is_none()
                {
                    running.engine.advance_idle_implementation_index();
                }
                search_token
                    .send(())
                    .context("scheduling further navigation searches")?;
            }
        }
        if let State::Running(running) = &mut state {
            let now = Instant::now();
            running.advance_watched_files(connection, now)?;
            if !running.scheduler.watching_files() {
                if let Some(update) = running.scheduler.take_deferred_test_view(&running.engine) {
                    running.workspace_loaded(connection, update)?;
                }
                running.collect_diagnostic_refresh(now);
                if let Some(refresh) = &mut running.scheduler.semantic_refresh {
                    refresh.advance(&mut running.engine, connection, now)?;
                }
            }
            running
                .scheduler
                .advance_completion(&running.engine, connection)?;
            running
                .scheduler
                .advance_semantic_tokens(&running.engine, connection)?;
            running.replay_open_requests(connection, true)?;
            running
                .scheduler
                .start_workspace_load(&mut running.engine, &load_sender)?;
        }
    }
    Ok(())
}

fn handle_request(connection: &Connection, state: &mut State, request: Request) -> Result<()> {
    let mut overrides = None;
    if matches!(state, State::Starting(..)) && request.method == Initialize::METHOD {
        overrides = request
            .params
            .get("initializationOptions")
            .and_then(environment_overrides);
        if let Some(overrides) = &mut overrides {
            telemetry::start_options(overrides);
        }
    }
    let _trace = if telemetry::enabled() {
        let method = match request.method.as_str() {
            Initialize::METHOD => Initialize::METHOD,
            Shutdown::METHOD => Shutdown::METHOD,
            method => dispatch::telemetry_method(method).unwrap_or("unknown"),
        };
        Some(rpc_telemetry::begin(&request, method))
    } else {
        None
    };
    let Request { id, method, params } = request;
    let result: RequestResult = match (&mut *state, method.as_str()) {
        (State::Starting(environment, typed_responses), Initialize::METHOD) => {
            match initialize(params, environment.clone(), overrides) {
                Ok((mut running, capabilities)) => {
                    running.typed_responses = typed_responses.take();
                    *state = State::Running(Box::new(running));
                    Ok(capabilities)
                }
                Err(error) => Err(invalid_params(error)),
            }
        }
        (State::Starting(..), _) => Err((
            ErrorCode::ServerNotInitialized,
            "initialize must be called first".into(),
        )),
        (State::Shutdown, _) => Err((
            ErrorCode::InvalidRequest,
            "server has already shut down".into(),
        )),
        (State::Running(..), Initialize::METHOD) => Err((
            ErrorCode::InvalidRequest,
            "server is already initialized".into(),
        )),
        (State::Running(running), Shutdown::METHOD) => {
            running.scheduler.shutdown(connection)?;
            running.engine.finish_overlay_retirement();
            *state = State::Shutdown;
            telemetry::shutdown_snapshot();
            Ok(Value::Null)
        }
        (State::Running(running), _) => {
            return dispatch::handle(
                connection,
                running.typed_responses.as_ref(),
                &mut running.engine,
                &mut running.scheduler,
                running.client_features,
                Request { id, method, params },
            );
        }
    };
    send_response(connection, id, result)
}

fn initialize(
    params: Value,
    mut environment: GoEnvironment,
    overrides: Option<EnvironmentOverrides>,
) -> Result<(Running, Value)> {
    // lsp-types 0.97 deserializes workspace.diagnostic, while LSP 3.17 uses workspace.diagnostics.
    let refresh_support = params
        .pointer("/capabilities/workspace/diagnostics/refreshSupport")
        .and_then(Value::as_bool);
    let params = serde_json::from_value::<InitializeParams>(params)
        .context("invalid initialize parameters")?;
    let watch_files = params
        .capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.did_change_watched_files.as_ref())
        .is_some_and(|watches| watches.dynamic_registration == Some(true));
    let client_features = dispatch::ClientFeatures::from_initialize(&params);
    let semantic_refresh = params
        .capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.semantic_tokens.as_ref())
        .and_then(|tokens| tokens.refresh_support)
        == Some(true);
    let document = params.capabilities.text_document.as_ref();
    let pull = document.and_then(|d| d.diagnostic.as_ref()).is_some();
    let publish = document.and_then(|d| d.publish_diagnostics.as_ref());
    let refresh = refresh_support.or_else(|| {
        params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.diagnostic.as_ref())
            .and_then(|d| d.refresh_support)
    }) == Some(true);
    let diagnostic_mode = match (pull, publish) {
        (true, _) => DiagnosticMode::Pull { refresh },
        (false, Some(publish)) => DiagnosticMode::Push {
            versioned: publish.version_support == Some(true),
        },
        (false, None) => DiagnosticMode::None,
    };
    let mut disable_prewarm = environment
        .get(PREWARM_TESTS)
        .is_some_and(|value| value == "0");
    if let Some(mut overrides) = overrides {
        if let Some(value) = overrides.remove(PREWARM_TESTS) {
            disable_prewarm = value == "0";
        }
        environment = environment.with_overrides(overrides);
    }
    let roots = workspace_roots(params)?;
    telemetry::session_config(&roots, &environment);

    let capabilities = ServerCapabilities {
        position_encoding: Some(PositionEncodingKind::UTF16),
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                ..Default::default()
            },
        )),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let result = rpc_telemetry::serialize(|| {
        serde_json::json!({
            "capabilities": dispatch::capabilities(capabilities, client_features),
            "serverInfo": ServerInfo {
                name: env!("CARGO_PKG_NAME").into(),
                version: Some(env!("CARGO_PKG_VERSION").into()),
            }
        })
    });
    let mut scheduler = Scheduler::with_diagnostic_mode(diagnostic_mode);
    scheduler.test_prewarm_disabled = disable_prewarm;
    scheduler.semantic_refresh = semantic_refresh.then(Default::default);
    Ok((
        Running {
            typed_responses: None,
            watch_files,
            client_features,
            diagnostic_mode,
            diagnostic_refresh: (pull && refresh).then(DiagnosticRefresh::default),
            engine: Engine::with_environment(roots, environment),
            scheduler,
        },
        result,
    ))
}

#[allow(deprecated)]
fn workspace_roots(params: InitializeParams) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    add_workspace_folders(&mut roots, params.workspace_folders.unwrap_or_default())?;
    if roots.is_empty() {
        let root = match (params.root_uri, params.root_path) {
            (Some(uri), _) => file_path(&uri)?,
            (None, Some(path)) => env::current_dir()?.join(path),
            (None, None) => env::current_dir()
                .context("getting the current directory for a client without a workspace")?,
        };
        roots.push(workspace_directory(root)?);
    }
    Ok(roots)
}

fn add_workspace_folders(roots: &mut Vec<PathBuf>, folders: Vec<WorkspaceFolder>) -> Result<()> {
    let mut seen: HashSet<_> = roots.iter().map(|root| path_key(root)).collect();
    for folder in folders {
        let path = workspace_directory(file_path(&folder.uri)?)?;
        if seen.insert(path_key(&path)) {
            roots.push(path);
        }
    }
    Ok(())
}

fn workspace_directory(path: PathBuf) -> Result<PathBuf> {
    ensure!(
        path.is_dir(),
        "workspace is not a directory: {}",
        path.display()
    );
    Ok(path)
}

fn register_file_watches(connection: &Connection) -> Result<()> {
    let watchers: Vec<_> = [
        "**/*.go",
        "**/go.mod",
        "**/go.sum",
        "**/go.work",
        "**/go.work.sum",
    ]
    .into_iter()
    .map(|pattern| serde_json::json!({ "globPattern": pattern }))
    .collect();
    let request = Request::new(
        "rs-gopls/watch-go-files".to_owned().into(),
        "client/registerCapability".to_owned(),
        serde_json::json!({
            "registrations": [{
                "id": "rs-gopls/watch-go-files",
                "method": DidChangeWatchedFiles::METHOD,
                "registerOptions": { "watchers": watchers }
            }]
        }),
    );
    connection
        .sender
        .send(request.into())
        .context("registering Go file watches")
}

#[cfg(test)]
fn handle_notification(
    connection: &Connection,
    running: &mut Running,
    method: &str,
    params: Value,
) -> Result<()> {
    handle_notification_with_delay(connection, running, method, params, None)
}

fn handle_notification_with_delay(
    connection: &Connection,
    running: &mut Running,
    method: &str,
    params: Value,
    dispatch_queue_ms: Option<f64>,
) -> Result<()> {
    if matches!(
        method,
        DidChangeWatchedFiles::METHOD
            | DidChangeWorkspaceFolders::METHOD
            | DidOpenTextDocument::METHOD
            | DidCloseTextDocument::METHOD
            | DidSaveTextDocument::METHOD
    ) {
        telemetry::invalidate_path_hashes();
    }
    match method {
        DidChangeConfiguration::METHOD => {
            let overrides = params
                .get("settings")
                .and_then(environment_overrides)
                .and_then(|mut overrides| {
                    let explicit_empty = overrides.is_empty();
                    if let Some(value) = overrides.remove(PREWARM_TESTS) {
                        running
                            .scheduler
                            .set_test_prewarm_disabled(&running.engine, value == "0");
                    }
                    overrides.remove(telemetry::FILE_ENV);
                    overrides.remove(telemetry::REDACT_ENV);
                    (explicit_empty || !overrides.is_empty()).then_some(overrides)
                });
            let env_changed =
                overrides.is_some_and(|overrides| running.engine.update_environment(overrides));
            telemetry::event!("notification", {
                "method": DidChangeConfiguration::METHOD, "environment_changed": env_changed,
            });
            if env_changed {
                telemetry::session_config(running.engine.roots(), running.engine.environment());
                running
                    .scheduler
                    .environment_modified(connection, running.engine.workspace_load())?;
            }
            Ok(())
        }
        DidChangeWorkspaceFolders::METHOD => {
            let params: DidChangeWorkspaceFoldersParams = serde_json::from_value(params)?;
            telemetry::event!("notification", {
                "method": DidChangeWorkspaceFolders::METHOD,
                "added_count": params.event.added.len(), "removed_count": params.event.removed.len(),
            });
            let removed = params
                .event
                .removed
                .iter()
                .map(|folder| file_path(&folder.uri).map(|path| path_key(&path)))
                .collect::<Result<HashSet<_>>>()?;
            let mut roots = running.engine.roots().to_vec();
            roots.retain(|root| !removed.contains(&path_key(root)));
            add_workspace_folders(&mut roots, params.event.added)?;
            if running.engine.update_roots(roots) {
                telemetry::session_config(running.engine.roots(), running.engine.environment());
                running.scheduler.workspace_modified(
                    connection,
                    running.engine.workspace_load(),
                    "didChangeWorkspaceFolders",
                )?;
                running
                    .scheduler
                    .revalidate_diagnostics(&mut running.engine, connection)?;
                running.workspace_diagnostics_changed(connection)?;
            }
            Ok(())
        }
        DidChangeWatchedFiles::METHOD => {
            let params: DidChangeWatchedFilesParams = serde_json::from_value(params)?;
            let changed_file_count = params.changes.len();
            telemetry::event!("notification", {
                "method": DidChangeWatchedFiles::METHOD, "changed_file_count": changed_file_count,
            });
            let now = Instant::now();
            running.advance_watched_files(connection, now)?;
            for change in params.changes {
                if let Ok(path) = file_path(&change.uri)
                    && workspace::is_watched_go_file(&path)
                {
                    running
                        .scheduler
                        .watch_file(&mut running.engine, path, change.typ, now);
                }
            }
            Ok(())
        }
        DidOpenTextDocument::METHOD => {
            let params: DidOpenTextDocumentParams = serde_json::from_value(params)?;
            let document = params.text_document;
            let path = file_path(&document.uri)?;
            telemetry::event!("notification", {
                "method": DidOpenTextDocument::METHOD, "document": telemetry::path(&path),
                "version": document.version, "doc_version": document.version,
            });
            running
                .engine
                .open(path.clone(), document.text, document.version)?;
            running
                .scheduler
                .revalidate_completion(&running.engine, connection)?;
            running.scheduler.document_modified(connection, &path)?;
            running
                .scheduler
                .revalidate_diagnostics(&mut running.engine, connection)?;
            running.replay_open_requests(connection, false)?;
            running.publish_document(connection, &path, document.uri)
        }
        DidChangeTextDocument::METHOD => {
            let params: DidChangeTextDocumentParams = serde_json::from_value(params)?;
            let path = file_path(&params.text_document.uri)?;
            telemetry::event!("notification", {
                "method": DidChangeTextDocument::METHOD, "document": telemetry::path(&path),
                "version": params.text_document.version, "doc_version": params.text_document.version,
                "change_count": params.content_changes.len(),
                "dispatch_queue_ms": dispatch_queue_ms,
            });
            if params.content_changes.is_empty()
                || running
                    .engine
                    .open_document_version(&path)
                    .is_none_or(|version| params.text_document.version <= version)
            {
                return Ok(());
            }
            let received = Instant::now();
            running.scheduler.interrupt_document_diagnostics(&path);
            running.scheduler.interrupt_completion_for_path(&path);
            if let Err(error) =
                running
                    .engine
                    .edit(&path, &params.content_changes, params.text_document.version)
            {
                running
                    .scheduler
                    .revalidate_completion(&running.engine, connection)?;
                running.scheduler.advance_diagnostics(
                    &mut running.engine,
                    connection,
                    Instant::now(),
                )?;
                return Err(error);
            }
            running
                .scheduler
                .revalidate_completion(&running.engine, connection)?;
            running.scheduler.note_diagnostic_edit(&path, received);
            running.scheduler.document_modified(connection, &path)?;
            running
                .scheduler
                .revalidate_diagnostics(&mut running.engine, connection)?;
            running.publish_document(connection, &path, params.text_document.uri)
        }
        DidCloseTextDocument::METHOD => {
            let params: DidCloseTextDocumentParams = serde_json::from_value(params)?;
            let path = file_path(&params.text_document.uri)?;
            let version = telemetry::enabled()
                .then(|| running.engine.open_document_version(&path))
                .flatten();
            telemetry::event!("notification", {
                "method": DidCloseTextDocument::METHOD, "document": telemetry::path(&path),
                "doc_version": version,
            });
            let was_open = running.engine.is_open(&path);
            running.scheduler.interrupt_document_diagnostics(&path);
            if was_open {
                running.scheduler.interrupt_completion_for_path(&path);
            }
            let before = running.engine.workspace_load();
            running.engine.close(&path);
            running
                .scheduler
                .revalidate_completion(&running.engine, connection)?;
            running.scheduler.document_closed(connection, &path)?;
            let after = running.engine.workspace_load();
            if after != before {
                running.scheduler.record_workspace_file_event();
                running
                    .scheduler
                    .workspace_modified(connection, after, "didClose")?;
            }
            running
                .scheduler
                .revalidate_diagnostics(&mut running.engine, connection)?;
            running.replay_open_requests(connection, false)?;
            if was_open && matches!(running.diagnostic_mode, DiagnosticMode::Push { .. }) {
                rpc_telemetry::diagnostic_push(
                    connection,
                    PublishDiagnosticsParams::new(params.text_document.uri, Vec::new(), None),
                    telemetry::enabled().then(|| {
                        serde_json::json!({
                            "document": telemetry::path(&path),
                            "doc_version": version,
                            "job": null, "run": null, "stage": null, "context_completeness": null,
                            "lane": null, "result_id": null, "diagnostic_codes": {},
                            "report_kind": "clear", "delivery": "delivered",
                        })
                    }),
                )?;
            }
            Ok(())
        }
        DidSaveTextDocument::METHOD => {
            let params: DidSaveTextDocumentParams = serde_json::from_value(params)?;
            let path = file_path(&params.text_document.uri)?;
            telemetry::event!("notification", {
                "method": DidSaveTextDocument::METHOD, "document": telemetry::path(&path),
                "doc_version": running.engine.open_document_version(&path),
            });
            running.engine.persist_saved_declarations(&path);
            if workspace::is_watched_go_file(&path) && running.scheduler.watching_files() {
                running
                    .scheduler
                    .watch_save(&mut running.engine, path.clone());
                return running.scheduler.document_modified(connection, &path);
            }
            let before = running.engine.workspace_load();
            running.scheduler.interrupt_completion_for_path(&path);
            running.engine.file_changed_from(
                &path,
                lsp_types::FileChangeType::CHANGED,
                "didSave",
                1,
            );
            running
                .scheduler
                .revalidate_completion(&running.engine, connection)?;
            running.scheduler.document_modified(connection, &path)?;
            let after = running.engine.workspace_load();
            if after != before {
                running
                    .scheduler
                    .workspace_modified(connection, after, "didSave")?;
            }
            running
                .scheduler
                .revalidate_diagnostics(&mut running.engine, connection)?;
            Ok(())
        }
        Cancel::METHOD => {
            let params: CancelParams = serde_json::from_value(params)?;
            let id = match params.id {
                NumberOrString::Number(value) => value.into(),
                NumberOrString::String(value) => value.into(),
            };
            telemetry::event!("notification", {
                "method": Cancel::METHOD, "req_id": rpc_telemetry::request_id(&id),
            });
            running.scheduler.cancel(connection, &id)
        }
        _ => Ok(()),
    }
}
