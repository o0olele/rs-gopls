use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lsp_server::{Connection, ErrorCode, Request, RequestId, Response};
use lsp_types::request::{Request as _, SemanticTokensRefresh};

use crate::semantic::{Engine, QueryProgress};
use crate::workspace::{WorkspaceLoad, path_key};

#[derive(Default)]
pub(crate) struct SemanticRefresh {
    documents: HashMap<PathBuf, Delivered>,
    checked: Option<(u64, u64)>,
    sequence: u64,
    in_flight: Option<(RequestId, Instant)>,
    unsupported: bool,
}

struct Delivered {
    identity: (u64, i32),
    revision: (u64, u64),
    waiting_for_tests: bool,
    attempts: u8,
}

impl SemanticRefresh {
    pub(crate) fn delivered(
        &mut self,
        engine: &Engine,
        path: &Path,
        pending: Option<WorkspaceLoad>,
    ) {
        if !self.unsupported
            && let Some(identity) = engine.open_document_identity(path)
        {
            self.documents.insert(
                path_key(path),
                Delivered {
                    identity,
                    revision: engine.semantic_tokens_revision(),
                    waiting_for_tests: pending.is_some_and(|load| load.include_tests),
                    attempts: 0,
                },
            );
        }
    }

    pub(crate) fn response(&mut self, response: &Response) {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(id, _)| *id == response.id)
        {
            if let Some(error) = &response.error {
                eprintln!(
                    "rs-gopls: semantic token refresh returned error code {}",
                    error.code
                );
                self.unsupported = error.code == ErrorCode::MethodNotFound as i32;
            }
            self.finish(response.error.is_some());
        }
    }

    fn finish(&mut self, retry: bool) {
        self.in_flight = None;
        // A new full response replaced the document's entry and reset its attempts.
        self.documents.retain(|_, served| {
            !self.unsupported && (served.attempts == 0 || retry && served.attempts < 2)
        });
        self.checked = None;
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.in_flight.as_ref().map(|(_, deadline)| *deadline)
    }

    pub(crate) fn advance(
        &mut self,
        engine: &mut Engine,
        connection: &Connection,
        now: Instant,
    ) -> Result<()> {
        if let Some(deadline) = self.deadline() {
            if now < deadline {
                return Ok(());
            }
            self.finish(true);
        }
        let revision = engine.semantic_tokens_revision();
        if self.checked == Some(revision) || self.documents.is_empty() {
            return Ok(());
        }
        self.checked = Some(revision);
        let includes_tests = match engine.snapshot().active_graph(false) {
            QueryProgress::Ready(workspace) => Some(workspace.includes_tests()),
            _ => None,
        };
        let mut refresh = false;
        self.documents.retain(|path, served| {
            if engine.open_document_identity(path) != Some(served.identity) {
                return false;
            }
            if served.revision != revision
                && includes_tests.is_some_and(|tests| tests || !served.waiting_for_tests)
                && !engine.pending_document_affects(path)
            {
                served.attempts += 1;
                refresh = true;
            }
            true
        });
        if refresh {
            self.sequence += 1;
            let id: RequestId =
                format!("rs-gopls/semantic-tokens-refresh/{}", self.sequence).into();
            connection
                .sender
                .send(Request::new(id.clone(), SemanticTokensRefresh::METHOD.to_owned(), ()).into())
                .context("requesting a semantic token refresh")?;
            self.in_flight = Some((id, now + Duration::from_secs(2)));
        }
        Ok(())
    }
}
