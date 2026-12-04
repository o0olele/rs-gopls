use std::cell::{Cell, OnceCell};
use std::path::{Path, PathBuf};

use anyhow::Result;
use lsp_server::{Connection, ErrorCode, Request, RequestId};
use lsp_types::{
    CallHierarchyIncomingCallsParams, CallHierarchyOutgoingCallsParams,
    CallHierarchyServerCapability, CodeActionKind, CodeActionOptions, CodeActionParams,
    CodeActionProviderCapability, CompletionItem, CompletionOptions,
    CompletionOptionsCompletionItem, CompletionParams, DiagnosticOptions,
    DiagnosticServerCapabilities, DocumentDiagnosticParams, DocumentFormattingParams,
    DocumentSymbolParams, DocumentSymbolResponse, FoldingRangeParams,
    FoldingRangeProviderCapability, HoverProviderCapability, InitializeParams, InlayHintParams,
    OneOf, Position, ReferenceParams, RenameOptions, RenameParams, SemanticTokens,
    SemanticTokensFullOptions, SemanticTokensOptions, SemanticTokensParams, ServerCapabilities,
    SignatureHelpOptions, TextDocumentPositionParams, TypeHierarchySubtypesParams,
    TypeHierarchySupertypesParams, Uri, WorkspaceSymbolParams,
    request::{
        CallHierarchyIncomingCalls, CallHierarchyOutgoingCalls, CallHierarchyPrepare,
        CodeActionRequest, Completion, DocumentDiagnosticRequest, DocumentHighlightRequest,
        DocumentSymbolRequest, FoldingRangeRequest, Formatting, GotoDefinition, GotoImplementation,
        GotoTypeDefinition, HoverRequest, InlayHintRequest, PrepareRenameRequest, References,
        Rename, Request as _, ResolveCompletionItem, SemanticTokensFullRequest,
        SignatureHelpRequest, TypeHierarchyPrepare, TypeHierarchySubtypes, TypeHierarchySupertypes,
        WorkspaceSymbolRequest,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::protocol::{
    RequestResult, file_path, internal_error, invalid_params, send_response, send_typed_response,
    serialize_location, serialize_locations, serialize_query,
};
use crate::scheduler::{DeferredQuery, DiagnosticConsumer, RequestProgress, Scheduler, SearchTask};
use crate::semantic::actions::supports_code_actions;
use crate::semantic::completion::{
    CompletionClientCapabilities, CompletionResolve, ResolveCompletionResult, StaleCompletion,
};
use crate::semantic::rename::{RenameError, RenameResult};
use crate::semantic::{
    DefinitionKind, EditorFoldingOptions, Engine, QueryProgress, QueryReadMemo, SemanticTask,
    semantic_tokens_legend,
};
use crate::transport::TypedResponses;
use crate::{rpc_telemetry, telemetry};

type Handler = fn(&mut RequestContext<'_>, RequestId, Value) -> Result<()>;

#[derive(Clone, Copy)]
pub(super) struct ClientFeatures {
    hierarchical_document_symbols: bool,
    rename: RenameSupport,
    folding_options: EditorFoldingOptions,
    completion: CompletionClientCapabilities,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RenameSupport {
    Unavailable,
    Direct,
    WithPrepare,
}

impl ClientFeatures {
    pub(super) fn from_initialize(params: &InitializeParams) -> Self {
        let caps = &params.capabilities;
        let document = caps.text_document.as_ref();
        let versioned_edits = caps
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.workspace_edit.as_ref())
            .and_then(|edit| edit.document_changes)
            == Some(true);
        let prepare = document
            .and_then(|text| text.rename.as_ref())
            .and_then(|rename| rename.prepare_support)
            == Some(true);
        Self {
            completion: CompletionClientCapabilities::from_initialize(params),
            folding_options: EditorFoldingOptions {
                line_folding_only: document
                    .and_then(|text| text.folding_range.as_ref())
                    .and_then(|folding| folding.line_folding_only)
                    .unwrap_or_default(),
            },
            hierarchical_document_symbols: document
                .and_then(|text| text.document_symbol.as_ref())
                .and_then(|symbols| symbols.hierarchical_document_symbol_support)
                == Some(true),
            rename: match (versioned_edits, prepare) {
                (false, _) => RenameSupport::Unavailable,
                (true, false) => RenameSupport::Direct,
                (true, true) => RenameSupport::WithPrepare,
            },
        }
    }

    fn supports(self, method: &str) -> bool {
        match method {
            Rename::METHOD => self.rename != RenameSupport::Unavailable,
            PrepareRenameRequest::METHOD => self.rename == RenameSupport::WithPrepare,
            _ => true,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    #[serde(flatten)]
    standard: ServerCapabilities,
    // lsp-types 0.97 supplies the type hierarchy requests but omits this capability.
    type_hierarchy_provider: bool,
}

struct Feature {
    capabilities: fn(&mut Capabilities, ClientFeatures),
    methods: &'static [(&'static str, Handler)],
}

const FEATURES: &[Feature] = &[
    Feature {
        capabilities: |caps, _| {
            caps.standard.definition_provider = Some(OneOf::Left(true));
            caps.standard.type_definition_provider = Some(true.into());
            caps.standard.implementation_provider = Some(true.into());
            caps.standard.references_provider = Some(OneOf::Left(true));
        },
        methods: &[
            (GotoDefinition::METHOD, definition),
            (GotoTypeDefinition::METHOD, type_definition),
            (GotoImplementation::METHOD, implementation),
            (References::METHOD, references),
        ],
    },
    Feature {
        capabilities: |caps, _| {
            caps.standard.hover_provider = Some(HoverProviderCapability::Simple(true));
            caps.standard.signature_help_provider = Some(SignatureHelpOptions {
                trigger_characters: Some(vec!["(".into(), ",".into()]),
                retrigger_characters: Some(vec![",".into()]),
                work_done_progress_options: Default::default(),
            });
        },
        methods: &[
            (HoverRequest::METHOD, hover),
            (SignatureHelpRequest::METHOD, signature_help),
        ],
    },
    Feature {
        capabilities: |caps, _| {
            caps.standard.document_symbol_provider = Some(OneOf::Left(true));
            caps.standard.workspace_symbol_provider = Some(OneOf::Left(true));
        },
        methods: &[
            (DocumentSymbolRequest::METHOD, document_symbols),
            (WorkspaceSymbolRequest::METHOD, workspace_symbols),
        ],
    },
    Feature {
        capabilities: |caps, _| {
            caps.standard.semantic_tokens_provider = Some(
                SemanticTokensOptions {
                    legend: semantic_tokens_legend(),
                    full: Some(SemanticTokensFullOptions::Bool(true)),
                    ..SemanticTokensOptions::default()
                }
                .into(),
            );
            caps.standard.document_highlight_provider = Some(OneOf::Left(true));
            caps.standard.inlay_hint_provider = Some(OneOf::Left(true));
            caps.standard.folding_range_provider =
                Some(FoldingRangeProviderCapability::Simple(true));
        },
        methods: &[
            (SemanticTokensFullRequest::METHOD, semantic_tokens_full),
            (DocumentHighlightRequest::METHOD, document_highlight),
            (InlayHintRequest::METHOD, inlay_hints),
            (FoldingRangeRequest::METHOD, folding_ranges),
        ],
    },
    Feature {
        capabilities: |caps, _| {
            caps.standard.diagnostic_provider =
                Some(DiagnosticServerCapabilities::Options(DiagnosticOptions {
                    identifier: Some("rs-gopls".into()),
                    inter_file_dependencies: true,
                    workspace_diagnostics: false,
                    ..Default::default()
                }));
        },
        methods: &[(DocumentDiagnosticRequest::METHOD, document_diagnostics)],
    },
    Feature {
        capabilities: |caps, _| {
            caps.standard.call_hierarchy_provider =
                Some(CallHierarchyServerCapability::Simple(true));
            caps.type_hierarchy_provider = true;
        },
        methods: &[
            (CallHierarchyPrepare::METHOD, prepare_call_hierarchy),
            (CallHierarchyIncomingCalls::METHOD, incoming_calls),
            (CallHierarchyOutgoingCalls::METHOD, outgoing_calls),
            (TypeHierarchyPrepare::METHOD, prepare_type_hierarchy),
            (TypeHierarchySupertypes::METHOD, supertypes),
            (TypeHierarchySubtypes::METHOD, subtypes),
        ],
    },
    Feature {
        capabilities: |caps, _| {
            caps.standard.document_formatting_provider = Some(OneOf::Left(true));
            caps.standard.code_action_provider =
                Some(CodeActionProviderCapability::Options(CodeActionOptions {
                    code_action_kinds: Some(vec![
                        CodeActionKind::QUICKFIX,
                        CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                    ]),
                    ..Default::default()
                }));
        },
        methods: &[
            (Formatting::METHOD, formatting),
            (CodeActionRequest::METHOD, code_actions),
        ],
    },
    Feature {
        capabilities: |caps, _| {
            caps.standard.completion_provider = Some(CompletionOptions {
                resolve_provider: Some(true),
                trigger_characters: Some(vec![".".into()]),
                completion_item: Some(CompletionOptionsCompletionItem {
                    label_details_support: Some(true),
                }),
                ..CompletionOptions::default()
            });
        },
        methods: &[
            (Completion::METHOD, completion),
            (ResolveCompletionItem::METHOD, resolve_completion),
        ],
    },
    Feature {
        capabilities: |caps, client| {
            caps.standard.rename_provider = match client.rename {
                RenameSupport::Unavailable => None,
                RenameSupport::Direct => Some(OneOf::Left(true)),
                RenameSupport::WithPrepare => Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
            };
        },
        methods: &[
            (PrepareRenameRequest::METHOD, prepare_rename),
            (Rename::METHOD, rename),
        ],
    },
];

pub(super) fn capabilities(standard: ServerCapabilities, client: ClientFeatures) -> impl Serialize {
    let mut capabilities = Capabilities {
        standard,
        type_hierarchy_provider: false,
    };
    for feature in FEATURES {
        (feature.capabilities)(&mut capabilities, client);
    }
    capabilities
}

pub(super) fn handle(
    connection: &Connection,
    typed_responses: Option<&TypedResponses>,
    engine: &mut Engine,
    scheduler: &mut Scheduler,
    client: ClientFeatures,
    request: Request,
) -> Result<()> {
    if request.method != Completion::METHOD
        && (scheduler.watching_files() || engine.has_pending_open_parses())
        && client.supports(&request.method)
        && telemetry_method(&request.method).is_some()
        && let Some(scope) = OpenRequestScope::for_request(&request)
    {
        let reason = if scheduler.watching_files() {
            Some("watched_files")
        } else if request.method != DocumentDiagnosticRequest::METHOD && scope.waiting(engine) {
            Some("open_document_parse")
        } else {
            None
        };
        if let Some(reason) = reason {
            if request.method == DocumentDiagnosticRequest::METHOD
                && let OpenRequestScope::Document(path) = &scope
                && telemetry::enabled()
            {
                rpc_telemetry::diagnostic_request_version(
                    &request.id,
                    engine.open_document_version(path),
                );
            }
            scheduler.defer_open_request(request, scope, reason);
            return Ok(());
        }
    }
    let Request { id, method, params } = request;
    let mut context = RequestContext {
        connection,
        typed_responses,
        engine,
        scheduler,
        hierarchical_document_symbols: client.hierarchical_document_symbols,
        completion_capabilities: client.completion,
        folding_options: client.folding_options,
    };
    for &(name, handler) in FEATURES.iter().flat_map(|feature| feature.methods) {
        if method == name && client.supports(name) {
            return handler(&mut context, id, params);
        }
    }
    context.respond(
        id,
        Err((
            ErrorCode::MethodNotFound,
            format!("unsupported request: {method}"),
        )),
    )
}

pub(super) enum OpenRequestScope {
    Document(PathBuf),
    Dependencies(PathBuf),
    References(PathBuf),
    Workspace(Option<PathBuf>),
}

impl OpenRequestScope {
    fn for_request(request: &Request) -> Option<Self> {
        let method = request.method.as_str();
        let path = request
            .params
            .pointer("/textDocument/uri")
            .or_else(|| request.params.pointer("/item/uri"))
            .or_else(|| request.params.pointer("/data/uri"))
            .and_then(Value::as_str)
            .and_then(|uri| uri.parse::<Uri>().ok())
            .and_then(|uri| file_path(&uri).ok());
        Some(match method {
            WorkspaceSymbolRequest::METHOD
            | GotoImplementation::METHOD
            | PrepareRenameRequest::METHOD
            | Rename::METHOD
            | CallHierarchyIncomingCalls::METHOD
            | TypeHierarchySubtypes::METHOD => Self::Workspace(path),
            DocumentSymbolRequest::METHOD
            | DocumentHighlightRequest::METHOD
            | InlayHintRequest::METHOD
            | FoldingRangeRequest::METHOD
            | DocumentDiagnosticRequest::METHOD
            | CodeActionRequest::METHOD
            | Formatting::METHOD => Self::Document(path?),
            References::METHOD => Self::References(path?),
            _ => Self::Dependencies(path?),
        })
    }

    pub(super) fn waiting(&self, engine: &Engine) -> bool {
        match self {
            Self::Document(path) => engine.document_parse_pending(path),
            Self::Dependencies(path) => engine.pending_document_affects(path),
            Self::References(path) => engine.pending_reference_document_affects(path),
            Self::Workspace(_) => engine.has_pending_open_parses(),
        }
    }

    pub(super) fn concerns(&self, path: &Path) -> bool {
        let document = match self {
            Self::Document(document)
            | Self::Dependencies(document)
            | Self::References(document) => Some(document),
            Self::Workspace(document) => document.as_ref(),
        };
        document.is_some_and(|document| {
            crate::workspace::path_key(document) == crate::workspace::path_key(path)
        })
    }
}

pub(super) fn telemetry_method(method: &str) -> Option<&'static str> {
    FEATURES
        .iter()
        .flat_map(|feature| feature.methods)
        .find_map(|&(name, _)| (method == name).then_some(name))
}

struct RequestContext<'a> {
    connection: &'a Connection,
    typed_responses: Option<&'a TypedResponses>,
    engine: &'a mut Engine,
    scheduler: &'a mut Scheduler,
    hierarchical_document_symbols: bool,
    completion_capabilities: CompletionClientCapabilities,
    folding_options: EditorFoldingOptions,
}

impl RequestContext<'_> {
    fn respond(&self, id: RequestId, result: RequestResult) -> Result<()> {
        send_response(self.connection, id, result)
    }

    fn document_query<P: 'static>(
        &mut self,
        id: RequestId,
        params: Result<(PathBuf, P)>,
        run: DocumentHandler<P>,
        fallback: Option<DocumentFallback<P>>,
    ) -> Result<()> {
        match params {
            Ok((path, params)) => self.scheduler.submit(
                self.engine,
                self.connection,
                id,
                DocumentQuery {
                    path,
                    params,
                    run,
                    fallback,
                },
            ),
            Err(error) => self.respond(id, Err(invalid_params(error))),
        }
    }

    fn single_file_query<P: 'static, T: serde::Serialize + 'static>(
        &mut self,
        id: RequestId,
        params: Result<(PathBuf, P)>,
        run: fn(&mut Engine, &Path, &P) -> Result<(T, bool)>,
        result_count: fn(&T) -> usize,
    ) -> Result<()> {
        match params {
            Ok((path, params)) => self.scheduler.submit(
                self.engine,
                self.connection,
                id,
                SingleFileQuery {
                    path,
                    params,
                    run,
                    response: DocumentResponse::new(self.typed_responses, result_count),
                },
            ),
            Err(error) => self.respond(id, Err(invalid_params(error))),
        }
    }
}

struct SingleFileQuery<P, T> {
    path: PathBuf,
    params: P,
    run: fn(&mut Engine, &Path, &P) -> Result<(T, bool)>,
    response: DocumentResponse<T>,
}

// Keep large results typed until the scheduler has validated the read snapshot.
// Ordinary results and cancellation errors keep the standard response path.
struct DocumentResponse<T> {
    transport: Option<TypedResponses>,
    payload: Cell<Option<T>>,
    result_count: fn(&T) -> usize,
}

impl<T: Serialize> DocumentResponse<T> {
    fn new(transport: Option<&TypedResponses>, result_count: fn(&T) -> usize) -> Self {
        Self {
            transport: transport.cloned(),
            payload: Cell::new(None),
            result_count,
        }
    }

    fn prepare(&self, value: T, typed: bool) -> RequestResult {
        if typed {
            self.payload.set(Some(value));
            Ok(Value::Null)
        } else {
            serialize_query(value)
        }
    }

    fn send(&self, connection: &Connection, id: RequestId, result: RequestResult) -> Result<()> {
        if let (Ok(_), Some(payload)) = (&result, self.payload.take()) {
            send_typed_response(
                connection,
                self.transport.as_ref(),
                id,
                payload,
                self.result_count,
            )
        } else {
            send_response(connection, id, result)
        }
    }
}

impl<P, T: serde::Serialize> DeferredQuery for SingleFileQuery<P, T> {
    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        let (result, typed) = (self.run)(engine, &self.path, &self.params)?;
        Ok(QueryProgress::Ready(self.response.prepare(result, typed)))
    }
    fn respond(&self, connection: &Connection, id: RequestId, result: RequestResult) -> Result<()> {
        self.response.send(connection, id, result)
    }

    fn document_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn dependency_path(&self) -> Option<&Path> {
        // The document snapshot itself reports a pending read or parse of this file.
        None
    }
}

type DocumentHandler<P> = fn(&mut Engine, &Path, &P) -> Result<RequestProgress>;
type DocumentFallback<P> = fn(&mut Engine, &Path, &P) -> RequestResult;

struct DocumentQuery<P> {
    path: PathBuf,
    params: P,
    run: DocumentHandler<P>,
    fallback: Option<DocumentFallback<P>>,
}

impl<P> DeferredQuery for DocumentQuery<P> {
    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        (self.run)(engine, &self.path, &self.params)
    }

    fn document_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn load_failed(&self, engine: &mut Engine, message: &str) -> RequestResult {
        match self.fallback {
            Some(fallback) => fallback(engine, &self.path, &self.params),
            None => Err((ErrorCode::RequestFailed, message.to_owned())),
        }
    }
}

struct WorkspaceSymbolsQuery(String);

impl DeferredQuery for WorkspaceSymbolsQuery {
    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        Ok(adapt(engine.workspace_symbols(&self.0), serialize_query))
    }
}

fn adapt<T: 'static, Task: SemanticTask<T> + 'static>(
    progress: QueryProgress<T, Task>,
    encode: fn(T) -> RequestResult,
) -> RequestProgress {
    match progress {
        QueryProgress::Ready(result) => QueryProgress::Ready(encode(result)),
        QueryProgress::Pending(load) => QueryProgress::Pending(load),
        QueryProgress::Searching(task) => QueryProgress::Searching(Box::new(EncodedTask {
            task,
            encode,
            stale: None,
        })),
    }
}

struct EncodedTask<T, Task> {
    task: Task,
    encode: fn(T) -> RequestResult,
    stale: Option<String>,
}

impl<T, Task: SemanticTask<T>> SearchTask for EncodedTask<T, Task> {
    fn ready(&self, engine: &Engine) -> bool {
        self.task.ready(engine)
    }

    fn requires_current_graph(&self) -> bool {
        self.task.requires_current_graph()
    }

    fn discard(&mut self, code: ErrorCode) {
        self.task.discard(code);
    }

    fn advance(&mut self, engine: &mut Engine) -> Result<bool> {
        match self.task.advance(engine) {
            Err(error)
                if error.is::<StaleCompletion>()
                    || error.is::<crate::semantic::StaleImplementation>() =>
            {
                self.task.discard(ErrorCode::ContentModified);
                self.stale = Some(error.to_string());
                Ok(true)
            }
            progress => progress,
        }
    }

    fn finish(self: Box<Self>) -> RequestResult {
        if let Some(message) = self.stale {
            Err((ErrorCode::ContentModified, message))
        } else {
            (self.encode)(self.task.finish())
        }
    }
}

fn document_position(params: Value) -> Result<(PathBuf, Position)> {
    let params: TextDocumentPositionParams = serde_json::from_value(params)?;
    Ok((file_path(&params.text_document.uri)?, params.position))
}

fn document_params<P: DeserializeOwned>(
    value: Value,
    uri: impl FnOnce(&P) -> &Uri,
) -> Result<(PathBuf, P)> {
    let params = serde_json::from_value(value)?;
    Ok((file_path(uri(&params))?, params))
}

fn prepare_rename(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    context.document_query(
        id,
        document_position(params),
        |engine, path, &position| {
            Ok(adapt(
                engine.prepare_rename(path, position)?,
                serialize_query,
            ))
        },
        None,
    )
}

struct RenameQuery {
    path: PathBuf,
    position: Position,
    new_name: String,
    disk_source: OnceCell<Option<Vec<u8>>>,
}

impl DeferredQuery for RenameQuery {
    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        // A cold query re-resolves this cursor after go list completes. A client
        // without file watches may have replaced the declaration in the meantime.
        if !engine.is_open(&self.path) && self.path.extension().is_some_and(|ext| ext == "go") {
            let current = std::fs::read(&self.path).ok();
            if let Some(original) = self.disk_source.get() {
                if original != &current {
                    return Ok(QueryProgress::Ready(serialize_rename(Err(
                        RenameError::ContentModified,
                    ))));
                }
            } else {
                self.disk_source.get_or_init(|| current);
            }
        }
        Ok(adapt(
            engine.rename(&self.path, self.position, &self.new_name)?,
            serialize_rename,
        ))
    }

    fn requires_stable_workspace(&self) -> bool {
        true
    }
}

fn serialize_rename(result: RenameResult) -> RequestResult {
    match result {
        Ok(edit) => serialize_query(edit),
        Err(RenameError::Rejected(reason)) => Err((ErrorCode::RequestFailed, reason)),
        Err(RenameError::ContentModified) => Err((
            ErrorCode::ContentModified,
            "a rename input changed during validation".into(),
        )),
    }
}

fn rename(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    let query = (|| -> Result<RenameQuery> {
        let params: RenameParams = serde_json::from_value(params)?;
        let document = params.text_document_position;
        Ok(RenameQuery {
            path: file_path(&document.text_document.uri)?,
            position: document.position,
            new_name: params.new_name,
            disk_source: OnceCell::new(),
        })
    })();
    match query {
        Ok(query) => context
            .scheduler
            .submit(context.engine, context.connection, id, query),
        Err(error) => context.respond(id, Err(invalid_params(error))),
    }
}

fn definition(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    request_definition(context, id, params, DefinitionKind::Declaration)
}

fn type_definition(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    request_definition(context, id, params, DefinitionKind::Type)
}

fn request_definition(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
    kind: DefinitionKind,
) -> Result<()> {
    navigation_query(context, id, params, NavigationOperation::Definition(kind))
}

enum NavigationOperation {
    Definition(DefinitionKind),
    Hover,
}

struct NavigationQuery {
    path: PathBuf,
    position: Position,
    operation: NavigationOperation,
    hover_fallback: Cell<bool>,
    memo: QueryReadMemo,
}

impl DeferredQuery for NavigationQuery {
    fn blocks_test_prewarm(&self) -> bool {
        // A suspended navigation query is still using the current package graph.
        true
    }

    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        Ok(match self.operation {
            NavigationOperation::Definition(kind) => adapt(
                engine.definition_foreground(&self.path, self.position, kind, &self.memo)?,
                serialize_location,
            ),
            NavigationOperation::Hover => adapt(
                engine.hover_foreground(
                    &self.path,
                    self.position,
                    !self.hover_fallback.get(),
                    &self.memo,
                )?,
                serialize_query,
            ),
        })
    }

    fn document_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn read_memo(&self) -> Option<&QueryReadMemo> {
        Some(&self.memo)
    }

    fn load_failed_progress(&self, engine: &mut Engine, message: &str) -> Result<RequestProgress> {
        match self.operation {
            NavigationOperation::Hover => {
                self.hover_fallback.set(true);
                self.run(engine)
            }
            NavigationOperation::Definition(_) => Ok(QueryProgress::Ready(Err((
                ErrorCode::RequestFailed,
                message.into(),
            )))),
        }
    }
}

fn navigation_query(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
    operation: NavigationOperation,
) -> Result<()> {
    match document_position(params) {
        Ok((path, position)) => context.scheduler.submit(
            context.engine,
            context.connection,
            id,
            NavigationQuery {
                path,
                position,
                operation,
                hover_fallback: Cell::new(false),
                memo: QueryReadMemo::default(),
            },
        ),
        Err(error) => context.respond(id, Err(invalid_params(error))),
    }
}

fn implementation(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    match document_position(params) {
        Ok((path, position)) => context.scheduler.submit(
            context.engine,
            context.connection,
            id,
            ImplementationQuery { path, position },
        ),
        Err(error) => context.respond(id, Err(invalid_params(error))),
    }
}

struct ImplementationQuery {
    path: PathBuf,
    position: Position,
}

impl DeferredQuery for ImplementationQuery {
    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        Ok(adapt(
            engine.implementation_request(&self.path, self.position)?,
            serialize_locations,
        ))
    }

    fn document_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn implementation_position(&self) -> Option<Position> {
        Some(self.position)
    }

    fn requires_stable_workspace(&self) -> bool {
        true
    }
}

fn references(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    let params = (|| {
        let params: ReferenceParams = serde_json::from_value(params)?;
        let document = params.text_document_position;
        Ok((
            file_path(&document.text_document.uri)?,
            (document.position, params.context.include_declaration),
        ))
    })();
    context.document_query(
        id,
        params,
        |engine, path, &(position, include_declaration)| {
            Ok(adapt(
                engine.references(path, position, include_declaration)?,
                serialize_locations,
            ))
        },
        None,
    )
}

fn hover(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    navigation_query(context, id, params, NavigationOperation::Hover)
}

fn signature_help(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    context.document_query(
        id,
        document_position(params),
        |engine, path, &position| {
            Ok(adapt(
                engine.signature_help(path, position)?,
                serialize_query,
            ))
        },
        Some(|engine, path, &position| {
            engine
                .signature_help_after_load_failure(path, position)
                .map_err(internal_error)
                .and_then(serialize_query)
        }),
    )
}

fn document_symbols(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    let document = serde_json::from_value::<DocumentSymbolParams>(params)
        .map_err(anyhow::Error::from)
        .and_then(|params| {
            let uri = params.text_document.uri;
            Ok((
                file_path(&uri)?,
                (uri, context.hierarchical_document_symbols),
            ))
        });
    context.single_file_query(
        id,
        document,
        |engine, path, (uri, hierarchical)| {
            engine.document_symbols_for_response(path, uri, *hierarchical)
        },
        |symbols| match symbols {
            DocumentSymbolResponse::Flat(symbols) => symbols.len(),
            DocumentSymbolResponse::Nested(symbols) => symbols.len(),
        },
    )
}

fn semantic_tokens_full(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
) -> Result<()> {
    let path = serde_json::from_value::<SemanticTokensParams>(params)
        .map_err(anyhow::Error::from)
        .and_then(|params| file_path(&params.text_document.uri));
    let path = match path {
        Ok(path) => path,
        Err(error) => return context.respond(id, Err(invalid_params(error))),
    };
    context.scheduler.submit(
        context.engine,
        context.connection,
        id,
        SemanticTokensQuery {
            path,
            memo: QueryReadMemo::default(),
            missing_workspace: Cell::default(),
            response: DocumentResponse::new(context.typed_responses, |_| 1),
        },
    )
}

struct SemanticTokensQuery {
    path: PathBuf,
    memo: QueryReadMemo,
    missing_workspace: Cell<Option<crate::workspace::WorkspaceLoad>>,
    response: DocumentResponse<SemanticTokens>,
}

impl DeferredQuery for SemanticTokensQuery {
    fn blocks_test_prewarm(&self) -> bool {
        true
    }

    fn document_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn read_memo(&self) -> Option<&QueryReadMemo> {
        Some(&self.memo)
    }

    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        let (tokens, pending, typed) = engine.semantic_tokens_foreground(&self.path, &self.memo)?;
        self.missing_workspace.set(pending);
        Ok(QueryProgress::Ready(self.response.prepare(tokens, typed)))
    }

    fn respond(&self, connection: &Connection, id: RequestId, result: RequestResult) -> Result<()> {
        self.response.send(connection, id, result)
    }

    fn delivered(&self, engine: &Engine, scheduler: &mut Scheduler) {
        let pending = self.missing_workspace.get();
        if let Some(load) = pending {
            scheduler.request_workspace_from(load, "semantic_tokens");
        }
        if let Some(refresh) = &mut scheduler.semantic_refresh {
            refresh.delivered(engine, &self.path, pending);
        }
    }
}

fn document_highlight(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
) -> Result<()> {
    match document_position(params) {
        Ok((path, position)) => context.scheduler.submit_highlight(
            context.engine,
            context.connection,
            id,
            path,
            position,
        ),
        Err(error) => context.respond(id, Err(invalid_params(error))),
    }
}

fn inlay_hints(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    let params = (|| {
        let params: InlayHintParams = serde_json::from_value(params)?;
        Ok((file_path(&params.text_document.uri)?, params.range))
    })();
    context.single_file_query(
        id,
        params,
        |engine, path, &range| {
            let _operation = crate::telemetry::loop_start("inlay_hint", 20.0);
            engine.inlay_hints(path, range).map(|hints| (hints, false))
        },
        Vec::len,
    )
}

fn folding_ranges(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    let options = context.folding_options;
    let params = (|| {
        let params: FoldingRangeParams = serde_json::from_value(params)?;
        Ok((file_path(&params.text_document.uri)?, options))
    })();
    context.single_file_query(
        id,
        params,
        |engine, path, &options| engine.folding_ranges_for_response(path, options),
        Vec::len,
    )
}

fn workspace_symbols(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    match serde_json::from_value::<WorkspaceSymbolParams>(params) {
        Ok(params) => context.scheduler.submit(
            context.engine,
            context.connection,
            id,
            WorkspaceSymbolsQuery(params.query),
        ),
        Err(error) => context.respond(id, Err((ErrorCode::InvalidParams, error.to_string()))),
    }
}

fn document_diagnostics(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
) -> Result<()> {
    match document_params(params, |p: &DocumentDiagnosticParams| &p.text_document.uri) {
        Ok((path, params)) => {
            if telemetry::enabled() {
                rpc_telemetry::diagnostic_request_version(
                    &id,
                    context.engine.open_document_version(&path),
                );
            }
            context.scheduler.submit_diagnostics(
                context.engine,
                context.connection,
                path,
                DiagnosticConsumer::Pull {
                    id,
                    previous: params.previous_result_id,
                },
                "textDocument/diagnostic",
            )
        }
        Err(error) => context.respond(id, Err(invalid_params(error))),
    }
}

fn formatting(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    context.document_query(
        id,
        document_params(params, |p: &DocumentFormattingParams| &p.text_document.uri),
        |engine, path, _| {
            Ok(QueryProgress::Ready(serialize_query(
                engine.format_document(path)?,
            )))
        },
        None,
    )
}

fn code_actions(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    match document_params(params, |p: &CodeActionParams| &p.text_document.uri) {
        Ok((path, params))
            if path.extension().is_some_and(|ext| ext == "go")
                && supports_code_actions(params.context.only.as_deref()) =>
        {
            let uri = params.text_document.uri;
            match context
                .engine
                .local_code_actions(&path, &uri, params.range, &params.context)
            {
                Ok(Some(actions)) => context.respond(id, serialize_query(actions)),
                Ok(None) => context.scheduler.submit_diagnostics(
                    context.engine,
                    context.connection,
                    path,
                    DiagnosticConsumer::Actions {
                        id,
                        uri,
                        range: params.range,
                        only: params.context.only,
                    },
                    "textDocument/codeAction",
                ),
                Err(error) => context.respond(id, Err(internal_error(error))),
            }
        }
        Ok(_) => context.respond(id, Ok(Value::Array(Vec::new()))),
        Err(error) => context.respond(id, Err(invalid_params(error))),
    }
}

fn prepare_call_hierarchy(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
) -> Result<()> {
    context.document_query(
        id,
        document_position(params),
        |engine, path, &pos| {
            Ok(adapt(
                engine.prepare_call_hierarchy(path, pos)?,
                serialize_query,
            ))
        },
        None,
    )
}

fn incoming_calls(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    context.document_query(
        id,
        document_params(params, |p: &CallHierarchyIncomingCallsParams| &p.item.uri),
        |engine, _, p| Ok(adapt(engine.incoming_calls(&p.item)?, serialize_query)),
        None,
    )
}

fn outgoing_calls(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    context.document_query(
        id,
        document_params(params, |p: &CallHierarchyOutgoingCallsParams| &p.item.uri),
        |engine, _, p| Ok(adapt(engine.outgoing_calls(&p.item)?, serialize_query)),
        None,
    )
}

fn prepare_type_hierarchy(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
) -> Result<()> {
    context.document_query(
        id,
        document_position(params),
        |engine, path, &pos| {
            Ok(adapt(
                engine.prepare_type_hierarchy(path, pos)?,
                serialize_query,
            ))
        },
        None,
    )
}

fn supertypes(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    context.document_query(
        id,
        document_params(params, |p: &TypeHierarchySupertypesParams| &p.item.uri),
        |engine, _, p| Ok(adapt(engine.supertypes(&p.item)?, serialize_query)),
        None,
    )
}

fn subtypes(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    context.document_query(
        id,
        document_params(params, |p: &TypeHierarchySubtypesParams| &p.item.uri),
        |engine, _, p| Ok(adapt(engine.subtypes(&p.item)?, serialize_query)),
        None,
    )
}

fn completion(context: &mut RequestContext<'_>, id: RequestId, params: Value) -> Result<()> {
    let query = (|| {
        let params: CompletionParams = serde_json::from_value(params)?;
        let document = params.text_document_position;
        let path = file_path(&document.text_document.uri)?;
        Ok(crate::scheduler::CompletionRequest {
            path,
            position: document.position,
            caps: context.completion_capabilities,
        })
    })();
    match query {
        Ok(query) => {
            context
                .scheduler
                .submit_completion(context.engine, context.connection, id, query)
        }
        Err(error) => context.respond(id, Err(invalid_params(error))),
    }
}

fn resolve_completion(
    context: &mut RequestContext<'_>,
    id: RequestId,
    params: Value,
) -> Result<()> {
    let item = match serde_json::from_value::<CompletionItem>(params) {
        Ok(item) => item,
        Err(error) => return context.respond(id, Err(invalid_params(error.into()))),
    };
    let Some(request) = CompletionResolve::new(item) else {
        return context.respond(id, Err(invalid_completion_data()));
    };
    context.scheduler.submit(
        context.engine,
        context.connection,
        id,
        ResolveCompletionQuery {
            request,
            caps: context.completion_capabilities,
            memo: QueryReadMemo::default(),
        },
    )
}

struct ResolveCompletionQuery {
    request: CompletionResolve,
    caps: CompletionClientCapabilities,
    memo: QueryReadMemo,
}

impl DeferredQuery for ResolveCompletionQuery {
    fn document_path(&self) -> Option<&Path> {
        Some(self.request.path())
    }

    fn read_memo(&self) -> Option<&QueryReadMemo> {
        Some(&self.memo)
    }

    fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
        let result = engine.resolve_completion_item(&self.request, &self.caps, &self.memo);
        let response = match result {
            Ok(ResolveCompletionResult::Item(item)) => serialize_query(item),
            Ok(ResolveCompletionResult::InvalidData) => Err(invalid_completion_data()),
            Ok(ResolveCompletionResult::ContentModified) => {
                Err((ErrorCode::ContentModified, StaleCompletion.to_string()))
            }
            Err(error) if error.is::<StaleCompletion>() => {
                Err((ErrorCode::ContentModified, StaleCompletion.to_string()))
            }
            Err(error) => return Err(error),
        };
        Ok(QueryProgress::Ready(response))
    }
}

fn invalid_completion_data() -> (ErrorCode, String) {
    (
        ErrorCode::InvalidParams,
        "invalid completion item data".into(),
    )
}
