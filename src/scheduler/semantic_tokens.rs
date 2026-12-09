use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use lsp_server::{Connection, ErrorCode, RequestId};
use serde_json::{Value, json};

use crate::protocol::{PreparedSemanticTokens, internal_error, send_response};
use crate::semantic::{
    Engine, QueryReadMemo, SemanticTokensInput, SemanticTokensStamp, SemanticTokensWorker,
    SharedLoadPending,
};
use crate::transport::TypedResponses;
use crate::workspace::{CancelToken, WorkspaceLoad, path_key};
use crate::{rpc_telemetry, telemetry};

const SLOTS: usize = 2;
const CANCELLED: &str = "the client cancelled the request";
const MODIFIED: &str = "a source changed during semantic token computation";
const STOPPED: &str = "the Go semantic token worker stopped";

#[derive(Default)]
pub(super) struct SemanticTokens {
    documents: HashMap<PathBuf, Document>,
    subscriptions: HashMap<RequestId, PathBuf>,
    queued: VecDeque<PathBuf>,
    worker: Option<Workers>,
    flights: [Option<Flight>; SLOTS],
    sequence: u64,
    watch_epoch: u64,
    #[cfg(test)]
    hook: Option<Hook>,
}

struct Document {
    path: PathBuf,
    stamp: SemanticTokensStamp,
    ids: Vec<RequestId>,
    typed_responses: Option<TypedResponses>,
    watch_epoch: u64,
    state: State,
    queued_at: Instant,
    stats: Stats,
}

enum State {
    Queued,
    Dependency {
        pending: SharedLoadPending,
        memo: Box<QueryReadMemo>,
        since: Instant,
    },
    Running(u64),
}

struct Flight {
    key: PathBuf,
    sequence: u64,
    cancel: CancelToken,
    interrupted: Arc<OnceLock<Instant>>,
}

impl Flight {
    fn interrupt(&self) {
        self.interrupted.get_or_init(Instant::now);
        self.cancel.cancel();
    }
}

struct Workers {
    slots: [Option<Slot>; SLOTS],
    output: Sender<Completed>,
    results: Receiver<Completed>,
    next_worker: u64,
}

struct Slot {
    generation: u64,
    jobs: Sender<Job>,
}

struct Job {
    slot: usize,
    sequence: u64,
    input: SemanticTokensInput,
    memo: Box<QueryReadMemo>,
    cancel: CancelToken,
    interrupted: Arc<OnceLock<Instant>>,
    typed_transport: bool,
    context: Option<telemetry::Context>,
    timing: Timing,
    #[cfg(test)]
    hook: Option<(PathBuf, Hook)>,
}

#[cfg(test)]
type Hook = Arc<dyn Fn(&Path, &CancelToken) + Send + Sync>;

pub(crate) struct Completed(Event);

enum Event {
    Job(JobResult),
    Stopped { slot: usize, generation: u64 },
}

struct JobResult {
    slot: usize,
    sequence: u64,
    outcome: Outcome,
    memo: Box<QueryReadMemo>,
    context: Option<telemetry::Context>,
    timing: Timing,
    started: Instant,
    finished: Instant,
    published: Instant,
    cancel_to_exit: Option<Duration>,
}

enum Outcome {
    Ready(PreparedSemanticTokens, Option<WorkspaceLoad>),
    Dependency(SharedLoadPending),
    Error(ErrorCode, String),
}

struct Timing {
    queued: Instant,
    dispatched: Instant,
    snapshot: Duration,
    dependency_wait: Duration,
    replay_count: u32,
    validation: Duration,
    encode: Duration,
}

#[derive(Default)]
struct Stats {
    snapshot: Duration,
    queue: Duration,
    worker_queue: Duration,
    run: Duration,
    dependency_wait: Duration,
    replay_count: u32,
    validation: Duration,
    encode: Duration,
    result_queue: Duration,
}

impl Stats {
    fn merge_attempt(&mut self, result: &JobResult, observed: Instant) {
        self.snapshot += result.timing.snapshot;
        self.queue += result
            .started
            .saturating_duration_since(result.timing.queued);
        self.worker_queue += result
            .started
            .saturating_duration_since(result.timing.dispatched);
        self.run += result.finished.saturating_duration_since(result.started);
        self.validation += result.timing.validation;
        self.encode += result.timing.encode;
        self.result_queue += observed.saturating_duration_since(result.published);
    }

    fn fields(&self) -> Value {
        json!({
            "snapshot_ms": telemetry::millis(self.snapshot),
            "queue_ms": telemetry::millis(self.queue),
            "worker_queue_ms": telemetry::millis(self.worker_queue),
            "run_ms": telemetry::millis(self.run),
            "dependency_wait_ms": telemetry::millis(self.dependency_wait),
            "replay_count": self.replay_count,
            "disk_validation_ms": telemetry::millis(self.validation),
            "encode_ms": telemetry::millis(self.encode),
            "result_queue_ms": telemetry::millis(self.result_queue),
        })
    }
}

impl Workers {
    fn new() -> Self {
        let (output, results) = unbounded();
        Self {
            slots: Default::default(),
            output,
            results,
            next_worker: 0,
        }
    }

    fn slot(&mut self, slot: usize) -> Result<&Sender<Job>> {
        if self.slots[slot].is_none() {
            let (jobs, incoming) = bounded::<Job>(1);
            let output = self.output.clone();
            self.next_worker += 1;
            let generation = self.next_worker;
            thread::Builder::new()
                .name(format!("go-semantic-tokens-{slot}"))
                .spawn(move || {
                    // One slot can stop without disconnecting the shared result
                    // receiver. Report that slot when unwinding as well.
                    let _exit = WorkerExit {
                        output: &output,
                        slot,
                        generation,
                    };
                    let mut worker = SemanticTokensWorker::default();
                    while let Ok(job) = incoming.recv() {
                        if output
                            .send(Completed(Event::Job(job.run(&mut worker))))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .context("starting the Go semantic token worker")?;
            self.slots[slot] = Some(Slot { generation, jobs });
        }
        Ok(&self.slots[slot].as_ref().unwrap().jobs)
    }
}

struct WorkerExit<'a> {
    output: &'a Sender<Completed>,
    slot: usize,
    generation: u64,
}

impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        let _ = self.output.send(Completed(Event::Stopped {
            slot: self.slot,
            generation: self.generation,
        }));
    }
}

impl Job {
    fn run(mut self, worker: &mut SemanticTokensWorker) -> JobResult {
        let started = Instant::now();
        let context = self.context;
        let outcome = telemetry::with_context(context, || self.execute(worker));
        drop(self.input);
        let finished = Instant::now();
        let cancel_to_exit = self
            .interrupted
            .get()
            .and_then(|interrupted| finished.checked_duration_since(*interrupted));
        if let Some(cancel_to_exit) = cancel_to_exit {
            telemetry::with_context(context, || {
                telemetry::event!("semantic_tokens_worker_exit", {
                    "slot": self.slot,
                    "worker_finished_ts_ms": telemetry::timestamp(finished),
                    "cancel_to_exit_ms": telemetry::millis(cancel_to_exit),
                });
            });
        }
        JobResult {
            slot: self.slot,
            sequence: self.sequence,
            outcome,
            memo: self.memo,
            context,
            timing: self.timing,
            started,
            finished,
            published: Instant::now(),
            cancel_to_exit,
        }
    }

    fn execute(&mut self, worker: &mut SemanticTokensWorker) -> Outcome {
        #[cfg(test)]
        if let Some((path, hook)) = &self.hook {
            hook(path, &self.cancel);
        }
        if self.cancel.is_cancelled() {
            return Outcome::Error(ErrorCode::RequestCanceled, CANCELLED.into());
        }
        let result: Result<Outcome> = (|| {
            let (tokens, load, typed) = worker.run(&self.input, &self.memo, &self.cancel)?;
            self.cancel.check()?;
            let start = Instant::now();
            let response = PreparedSemanticTokens::encode(&tokens, typed && self.typed_transport);
            self.timing.encode = start.elapsed();
            drop(tokens);
            self.cancel.check()?;
            let start = Instant::now();
            let current = self.input.validate_disk(&self.memo, &self.cancel);
            self.timing.validation = start.elapsed();
            if !current? {
                return Ok(Outcome::Error(ErrorCode::ContentModified, MODIFIED.into()));
            }
            Ok(match response {
                Ok(response) => Outcome::Ready(response, load),
                Err((code, message)) => Outcome::Error(code, message),
            })
        })();
        if self.cancel.is_cancelled() {
            return Outcome::Error(ErrorCode::RequestCanceled, CANCELLED.into());
        }
        match result {
            Ok(outcome) => outcome,
            Err(error) => match error.downcast::<SharedLoadPending>() {
                Ok(pending) => Outcome::Dependency(pending),
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::Interrupted) =>
                {
                    Outcome::Error(ErrorCode::ContentModified, MODIFIED.into())
                }
                Err(error) => {
                    let (code, message) = internal_error(error);
                    Outcome::Error(code, message)
                }
            },
        }
    }
}

impl JobResult {
    fn record(&self, observed: Instant) {
        if self.context.is_none() {
            return;
        }
        let outcome = match self.outcome {
            Outcome::Ready(..) => "ready",
            Outcome::Dependency(_) => "dependency",
            Outcome::Error(ErrorCode::RequestCanceled, _) => "cancelled",
            Outcome::Error(ErrorCode::ContentModified, _) => "modified",
            Outcome::Error(..) => "failed",
        };
        telemetry::with_context(self.context, || {
            telemetry::event!("semantic_tokens_worker", {
                "slot": self.slot,
                "snapshot_ms": telemetry::millis(self.timing.snapshot),
                "queue_ms": telemetry::millis(self.started.saturating_duration_since(self.timing.queued)),
                "worker_queue_ms": telemetry::millis(self.started.saturating_duration_since(self.timing.dispatched)),
                "run_ms": telemetry::millis(self.finished.saturating_duration_since(self.started)),
                "dependency_wait_ms": telemetry::millis(self.timing.dependency_wait),
                "replay_count": self.timing.replay_count,
                "worker_started_ts_ms": telemetry::timestamp(self.started),
                "worker_finished_ts_ms": telemetry::timestamp(self.finished),
                "disk_validation_ms": telemetry::millis(self.timing.validation),
                "encode_ms": telemetry::millis(self.timing.encode),
                "result_queue_ms": telemetry::millis(observed.saturating_duration_since(self.published)),
                "cancel_to_exit_ms": self.cancel_to_exit.map(telemetry::millis),
                "outcome": outcome,
            });
        });
    }
}

impl Drop for SemanticTokens {
    fn drop(&mut self) {
        for flight in self.flights.iter().flatten() {
            flight.interrupt();
        }
    }
}

impl SemanticTokens {
    pub(super) fn receiver(&self) -> Option<&Receiver<Completed>> {
        self.worker.as_ref().map(|worker| &worker.results)
    }

    #[cfg(test)]
    pub(super) fn set_hook(&mut self, hook: Option<Hook>) {
        self.hook = hook;
    }

    pub(super) fn blocks_test_prewarm(&self) -> bool {
        !self.documents.is_empty()
    }

    pub(super) fn begin_watch(&mut self) {
        self.watch_epoch += 1;
    }

    pub(super) fn before_watch_pending(&self, path: &Path) -> bool {
        self.documents
            .get(&path_key(path))
            .is_some_and(|doc| doc.watch_epoch != self.watch_epoch)
    }

    pub(super) fn submit(
        &mut self,
        engine: &Engine,
        connection: &Connection,
        id: RequestId,
        path: PathBuf,
        typed_responses: Option<&TypedResponses>,
    ) -> Result<()> {
        let started = Instant::now();
        let key = path_key(&path);
        let stamp = engine.semantic_tokens_stamp(&path);
        let context = telemetry::context();
        let result = (|| {
            if self.subscriptions.contains_key(&id) {
                return Ok(());
            }
            if self
                .documents
                .get(&key)
                .is_some_and(|doc| doc.stamp != stamp)
            {
                self.fail_document(connection, &key, ErrorCode::ContentModified, MODIFIED)?;
            }
            rpc_telemetry::wait(|| "semantic_tokens_worker");
            self.subscriptions.insert(id.clone(), key.clone());
            if let Some(doc) = self.documents.get_mut(&key) {
                doc.ids.push(id);
                return Ok(());
            }
            self.queued.push_back(key.clone());
            self.documents.insert(
                key,
                Document {
                    path,
                    stamp,
                    ids: vec![id],
                    typed_responses: typed_responses.cloned(),
                    watch_epoch: self.watch_epoch,
                    state: State::Queued,
                    queued_at: started,
                    stats: Stats::default(),
                },
            );
            self.advance(engine, connection, false)
        })();
        telemetry::with_context(context, || {
            telemetry::event!("semantic_tokens_submit", {
                "submit_ms": telemetry::elapsed(started),
            });
        });
        result
    }

    pub(super) fn advance(
        &mut self,
        engine: &Engine,
        connection: &Connection,
        paused: bool,
    ) -> Result<()> {
        if paused || self.queued.is_empty() {
            return Ok(());
        }
        for slot in 0..SLOTS {
            if self.flights[slot].is_none() && !self.dispatch(slot, engine, connection)? {
                break;
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, slot: usize, engine: &Engine, connection: &Connection) -> Result<bool> {
        for _ in 0..self.queued.len() {
            let key = self.queued.pop_front().unwrap();
            let doc = self.documents.get_mut(&key).unwrap();
            match &doc.state {
                State::Queued => {
                    if doc.stamp != engine.semantic_tokens_stamp(&doc.path) {
                        self.fail_document(connection, &key, ErrorCode::ContentModified, MODIFIED)?;
                        continue;
                    }
                }
                State::Dependency { pending, memo, .. } => {
                    if !pending.ready()
                        && !pending
                            .batch_id()
                            .is_some_and(|batch| engine.query_batch_has_stale_waiter(memo, batch))
                    {
                        self.queued.push_back(key);
                        continue;
                    }
                    if !engine.semantic_tokens_current(&doc.path, doc.stamp, memo) {
                        self.fail_document(connection, &key, ErrorCode::ContentModified, MODIFIED)?;
                        continue;
                    }
                }
                State::Running(_) => unreachable!("a running semantic token job is queued"),
            }

            self.sequence += 1;
            let sequence = self.sequence;
            let replay = matches!(doc.state, State::Dependency { .. });
            let _step = rpc_telemetry::step(&doc.ids[0], replay);
            let dispatch_started = Instant::now();
            let context = telemetry::enabled()
                .then(|| telemetry::Context::request(&doc.ids[0]).with_job_seq(sequence));
            let mut dependency_wait = Duration::ZERO;
            let memo = match std::mem::replace(&mut doc.state, State::Running(sequence)) {
                State::Dependency { memo, since, .. } => {
                    dependency_wait = dispatch_started.saturating_duration_since(since);
                    doc.stats.dependency_wait += dependency_wait;
                    doc.stats.replay_count += 1;
                    doc.queued_at = dispatch_started;
                    memo
                }
                State::Queued => Box::default(),
                State::Running(_) => unreachable!(),
            };
            let cancel = CancelToken::default();
            let interrupted = Arc::new(OnceLock::new());
            let snapshot_started = Instant::now();
            let input = engine.capture_semantic_tokens(&doc.path);
            let snapshot = snapshot_started.elapsed();
            let job = Job {
                slot,
                sequence,
                input,
                memo,
                cancel: cancel.clone(),
                interrupted: interrupted.clone(),
                typed_transport: doc.typed_responses.is_some(),
                context,
                timing: Timing {
                    queued: doc.queued_at,
                    dispatched: Instant::now(),
                    snapshot,
                    dependency_wait,
                    replay_count: doc.stats.replay_count,
                    validation: Duration::ZERO,
                    encode: Duration::ZERO,
                },
                #[cfg(test)]
                hook: self
                    .hook
                    .as_ref()
                    .map(|hook| (doc.path.clone(), hook.clone())),
            };
            let workers = self.worker.get_or_insert_with(Workers::new);
            let send = workers
                .slot(slot)
                .and_then(|jobs| jobs.try_send(job).map_err(|_| anyhow!(STOPPED)));
            match send {
                Ok(()) => {
                    self.flights[slot] = Some(Flight {
                        key,
                        sequence,
                        cancel,
                        interrupted,
                    });
                    telemetry::with_context(context, || {
                        telemetry::event!("semantic_tokens_dispatch", {
                            "slot": slot,
                            "snapshot_ms": telemetry::millis(snapshot),
                            "dispatch_ms": telemetry::elapsed(dispatch_started),
                        });
                    });
                    return Ok(true);
                }
                Err(error) => {
                    workers.slots[slot] = None;
                    let (code, message) = internal_error(error);
                    self.fail_document(connection, &key, code, &message)?;
                }
            }
        }
        Ok(false)
    }

    pub(super) fn complete(
        &mut self,
        engine: &Engine,
        connection: &Connection,
        completed: Completed,
    ) -> Result<Option<(PathBuf, Option<WorkspaceLoad>)>> {
        let observed = Instant::now();
        let result = match completed.0 {
            Event::Job(result) => result,
            Event::Stopped { slot, generation } => {
                self.slot_stopped(connection, slot, generation)?;
                return Ok(None);
            }
        };
        let context = result.context;
        let recovery = self.recover(engine, connection, result, observed);
        telemetry::with_context(context, || {
            telemetry::event!("semantic_tokens_recover", {
                "recover_ms": telemetry::elapsed(observed),
            });
        });
        recovery
    }

    fn recover(
        &mut self,
        engine: &Engine,
        connection: &Connection,
        result: JobResult,
        observed: Instant,
    ) -> Result<Option<(PathBuf, Option<WorkspaceLoad>)>> {
        let slot = result.slot;
        if self.flights[slot]
            .as_ref()
            .is_none_or(|flight| flight.sequence != result.sequence)
        {
            result.record(observed);
            return Ok(None);
        }
        let flight = self.flights[slot].take().unwrap();
        let key = flight.key;
        let Some(doc) = self.documents.get_mut(&key).filter(
            |doc| matches!(doc.state, State::Running(sequence) if sequence == result.sequence),
        ) else {
            result.record(observed);
            return Ok(None);
        };
        let _step = rpc_telemetry::step(&doc.ids[0], false);
        doc.stats.merge_attempt(&result, observed);
        result.record(observed);
        if !engine.semantic_tokens_current(&doc.path, doc.stamp, &result.memo) {
            self.fail_document(connection, &key, ErrorCode::ContentModified, MODIFIED)?;
            return Ok(None);
        }
        if let Outcome::Dependency(pending) = result.outcome {
            for id in &doc.ids {
                let _step = rpc_telemetry::step(id, false);
                rpc_telemetry::wait_shared_source();
            }
            doc.state = State::Dependency {
                pending,
                memo: result.memo,
                since: result.finished,
            };
            self.queued.push_back(key);
            return Ok(None);
        }
        let mut doc = self.remove_document(&key).unwrap();
        match result.outcome {
            Outcome::Ready(response, load) => {
                let stats = &doc.stats;
                let transport = doc.typed_responses.as_ref();
                let last = doc.ids.pop().unwrap();
                for id in doc.ids {
                    let _step = rpc_telemetry::step(&id, false);
                    stats.attach(&id);
                    response.send(connection, transport, id)?;
                }
                let _step = rpc_telemetry::step(&last, false);
                stats.attach(&last);
                response.send_owned(connection, transport, last)?;
                Ok(Some((doc.path, load)))
            }
            Outcome::Error(code, message) => {
                doc.respond_error(connection, code, &message)?;
                Ok(None)
            }
            Outcome::Dependency(_) => unreachable!(),
        }
    }

    pub(super) fn cancel(&mut self, connection: &Connection, id: &RequestId) -> Result<()> {
        let Some(key) = self.subscriptions.remove(id) else {
            return Ok(());
        };
        let doc = self.documents.get_mut(&key).unwrap();
        let index = doc.ids.iter().position(|member| member == id).unwrap();
        let id = doc.ids.remove(index);
        let _step = rpc_telemetry::step(&id, false);
        doc.stats.attach(&id);
        if doc.ids.is_empty() {
            self.remove_document(&key);
        }
        send_response(
            connection,
            id,
            Err((ErrorCode::RequestCanceled, CANCELLED.into())),
        )
    }

    pub(super) fn document_modified(&mut self, connection: &Connection, path: &Path) -> Result<()> {
        self.fail_document(
            connection,
            &path_key(path),
            ErrorCode::ContentModified,
            MODIFIED,
        )
    }

    pub(super) fn cancel_all(
        &mut self,
        connection: &Connection,
        code: ErrorCode,
        message: &str,
    ) -> Result<()> {
        self.queued.clear();
        self.subscriptions.clear();
        for flight in self.flights.iter().flatten() {
            flight.interrupt();
        }
        for (_, doc) in self.documents.drain() {
            doc.respond_error(connection, code, message)?;
        }
        Ok(())
    }

    fn slot_stopped(
        &mut self,
        connection: &Connection,
        slot: usize,
        generation: u64,
    ) -> Result<()> {
        let Some(worker) = &mut self.worker else {
            return Ok(());
        };
        if worker.slots[slot]
            .as_ref()
            .is_none_or(|current| current.generation != generation)
        {
            return Ok(());
        }
        worker.slots[slot] = None;
        self.fail_flight(connection, slot)
    }

    pub(super) fn worker_stopped(&mut self, connection: &Connection) -> Result<()> {
        self.worker = None;
        for slot in 0..SLOTS {
            self.fail_flight(connection, slot)?;
        }
        Ok(())
    }

    fn fail_flight(&mut self, connection: &Connection, slot: usize) -> Result<()> {
        if let Some(flight) = self.flights[slot].take() {
            flight.interrupt();
            if self.documents.get(&flight.key).is_some_and(
                |doc| matches!(doc.state, State::Running(sequence) if sequence == flight.sequence),
            ) {
                self.fail_document(connection, &flight.key, ErrorCode::InternalError, STOPPED)?;
            }
        }
        Ok(())
    }

    fn fail_document(
        &mut self,
        connection: &Connection,
        key: &Path,
        code: ErrorCode,
        message: &str,
    ) -> Result<()> {
        if let Some(doc) = self.remove_document(key) {
            doc.respond_error(connection, code, message)?;
        }
        Ok(())
    }

    fn remove_document(&mut self, key: &Path) -> Option<Document> {
        let doc = self.documents.remove(key)?;
        for id in &doc.ids {
            self.subscriptions.remove(id);
        }
        match doc.state {
            State::Queued | State::Dependency { .. } => {
                self.queued.retain(|queued| queued != key);
            }
            State::Running(sequence) => {
                if let Some(flight) = self
                    .flights
                    .iter()
                    .flatten()
                    .find(|f| f.sequence == sequence)
                {
                    flight.interrupt();
                }
            }
        }
        Some(doc)
    }
}

impl Stats {
    fn attach(&self, id: &RequestId) {
        if telemetry::enabled() {
            rpc_telemetry::semantic_tokens_worker(id, self.fields());
        }
    }
}

impl Document {
    fn respond_error(self, connection: &Connection, code: ErrorCode, message: &str) -> Result<()> {
        for id in self.ids {
            let _step = rpc_telemetry::step(&id, false);
            self.stats.attach(&id);
            send_response(connection, id, Err((code, message.to_owned())))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use lsp_types::TextDocumentContentChangeEvent;

    use super::*;
    use crate::semantic::CacheEvent;
    use crate::test_support::{TestProject, TestSession};

    const SOURCE: &str = "package sample\nvar First = 1\n";
    const TIMEOUT: Duration = Duration::from_secs(5);

    struct Gate {
        path: PathBuf,
        cancel: CancelToken,
        release: Sender<()>,
    }

    impl Gate {
        fn release(self) {
            self.release.send(()).unwrap();
        }
    }

    fn gate(tokens: &mut SemanticTokens) -> Receiver<Gate> {
        let (entered, gates) = unbounded();
        tokens.set_hook(Some(Arc::new(move |path, cancel| {
            let (release, released) = bounded(1);
            if entered
                .send(Gate {
                    path: path.to_owned(),
                    cancel: cancel.clone(),
                    release,
                })
                .is_ok()
            {
                let _ = released.recv_timeout(TIMEOUT);
            }
        })));
        gates
    }

    fn setup() -> (TestProject, Engine, TestSession, SemanticTokens) {
        let project = TestProject::new();
        let engine = Engine::new(project.root.clone());
        (
            project,
            engine,
            TestSession::new(),
            SemanticTokens::default(),
        )
    }

    fn open(project: &TestProject, engine: &mut Engine, name: &str) -> PathBuf {
        let path = project.write(name, SOURCE);
        engine.open(path.clone(), SOURCE.into(), 1).unwrap();
        path
    }

    fn submit(
        tokens: &mut SemanticTokens,
        engine: &Engine,
        session: &TestSession,
        id: i32,
        path: &Path,
    ) {
        tokens
            .submit(engine, session.server(), id.into(), path.to_owned(), None)
            .unwrap();
    }

    fn next(tokens: &SemanticTokens) -> Completed {
        tokens.receiver().unwrap().recv_timeout(TIMEOUT).unwrap()
    }

    fn recover(tokens: &mut SemanticTokens, engine: &Engine, session: &TestSession) {
        let completed = next(tokens);
        tokens
            .complete(engine, session.server(), completed)
            .unwrap();
        tokens.advance(engine, session.server(), false).unwrap();
    }

    fn error(session: &TestSession, id: i32, code: ErrorCode) {
        assert_eq!(session.response(id).error.unwrap().code, code as i32);
    }

    fn success(session: &TestSession, id: i32) -> Value {
        let result = session.response(id).result.unwrap();
        assert!(result["data"].is_array());
        result
    }

    #[test]
    fn semantic_tokens_share_revision_and_cancel_individual_ids_before_a_ready_result() {
        let (project, mut engine, session, mut tokens) = setup();
        let path = open(&project, &mut engine, "a.go");
        let gates = gate(&mut tokens);
        for id in [1, 2, 3] {
            submit(&mut tokens, &engine, &session, id, &path);
        }
        let job = gates.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(tokens.flights.iter().flatten().count(), 1);
        assert!(gates.is_empty());
        tokens.cancel(session.server(), &1.into()).unwrap();
        error(&session, 1, ErrorCode::RequestCanceled);
        assert!(!job.cancel.is_cancelled());
        job.release();

        let completed = next(&tokens);
        tokens.cancel(session.server(), &2.into()).unwrap();
        error(&session, 2, ErrorCode::RequestCanceled);
        tokens
            .complete(&engine, session.server(), completed)
            .unwrap();
        success(&session, 3);
        assert!(!tokens.blocks_test_prewarm());
        session.assert_no_messages();
    }

    #[test]
    fn semantic_tokens_last_cancel_wins_over_a_ready_result() {
        let (project, mut engine, session, mut tokens) = setup();
        let path = open(&project, &mut engine, "a.go");
        let gates = gate(&mut tokens);
        submit(&mut tokens, &engine, &session, 1, &path);
        let job = gates.recv_timeout(TIMEOUT).unwrap();
        let cancel = job.cancel.clone();
        job.release();
        let completed = next(&tokens);

        tokens.cancel(session.server(), &1.into()).unwrap();
        error(&session, 1, ErrorCode::RequestCanceled);
        assert!(cancel.is_cancelled());
        tokens
            .complete(&engine, session.server(), completed)
            .unwrap();
        assert!(!tokens.blocks_test_prewarm());
        session.assert_no_messages();
    }

    #[test]
    fn semantic_tokens_cancel_old_v1_and_v2_while_v3_waits_for_a_slot() {
        let (project, mut engine, session, mut tokens) = setup();
        let path = open(&project, &mut engine, "a.go");
        let gates = gate(&mut tokens);
        submit(&mut tokens, &engine, &session, 1, &path);
        let first = gates.recv_timeout(TIMEOUT).unwrap();
        for (old, id) in [(1, 2), (2, 3)] {
            engine
                .edit(
                    &path,
                    &[TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: format!("package sample\nvar Version{id} = {id}\n"),
                    }],
                    id,
                )
                .unwrap();
            tokens.document_modified(session.server(), &path).unwrap();
            error(&session, old, ErrorCode::ContentModified);
            submit(&mut tokens, &engine, &session, id, &path);
        }
        let second = gates.recv_timeout(TIMEOUT).unwrap();
        assert!(first.cancel.is_cancelled());
        assert!(second.cancel.is_cancelled());
        assert!(gates.is_empty());
        assert_eq!(tokens.flights.iter().flatten().count(), 2);
        assert_eq!(tokens.documents.len(), 1);
        assert_eq!(tokens.queued.len(), 1);

        first.release();
        recover(&mut tokens, &engine, &session);
        let third = gates.recv_timeout(TIMEOUT).unwrap();
        assert!(!third.cancel.is_cancelled());
        third.release();
        recover(&mut tokens, &engine, &session);
        success(&session, 3);
        second.release();
        recover(&mut tokens, &engine, &session);
        session.assert_no_messages();
    }

    #[test]
    fn semantic_tokens_ready_documents_rotate_across_two_slots() {
        let (project, mut engine, session, mut tokens) = setup();
        let paths = ["a.go", "b.go", "c.go", "d.go"].map(|name| open(&project, &mut engine, name));
        let gates = gate(&mut tokens);
        submit(&mut tokens, &engine, &session, 1, &paths[0]);
        let first = gates.recv_timeout(TIMEOUT).unwrap();
        submit(&mut tokens, &engine, &session, 2, &paths[1]);
        let second = gates.recv_timeout(TIMEOUT).unwrap();
        submit(&mut tokens, &engine, &session, 3, &paths[2]);
        submit(&mut tokens, &engine, &session, 4, &paths[3]);
        assert!(gates.is_empty());

        first.release();
        recover(&mut tokens, &engine, &session);
        success(&session, 1);
        for (path, id) in [(&paths[2], 3), (&paths[3], 4)] {
            let pending = gates.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(&pending.path, path);
            pending.release();
            recover(&mut tokens, &engine, &session);
            success(&session, id);
        }
        second.release();
        recover(&mut tokens, &engine, &session);
        success(&session, 2);
        session.assert_no_messages();
    }

    #[test]
    fn semantic_tokens_two_shared_read_waiters_release_slots_for_another_document() {
        let (project, mut engine, session, mut tokens) = setup();
        let first_text = "package sample\nvar FirstUse = Target\n";
        let second_text = "package sample\nvar SecondUse = Target\n";
        let first = project.write("a.go", first_text);
        let second = project.write("b.go", second_text);
        for (path, text) in [(&first, first_text), (&second, second_text)] {
            engine.open(path.clone(), text.into(), 1).unwrap();
        }
        let third = open(&project, &mut engine, "other/c.go");
        let dependency = path_key(&project.write("dep.go", "package sample\nfunc Target() {}\n"));
        let load = engine.workspace_load();
        assert!(
            engine.install_workspace(load, project.workspace(&["a.go", "b.go", "dep.go"], false))
        );
        let (entered, started) = bounded(1);
        let (release, blocked) = bounded(1);
        engine.set_shared_disk_hook(Some(Arc::new(move |path, event| {
            if path == dependency && event == CacheEvent::Read {
                let _ = entered.try_send(());
                let _ = blocked.recv_timeout(TIMEOUT);
            }
        })));

        submit(&mut tokens, &engine, &session, 1, &first);
        submit(&mut tokens, &engine, &session, 2, &second);
        started.recv_timeout(TIMEOUT).unwrap();
        let deadline = crossbeam_channel::after(TIMEOUT);
        while tokens.flights.iter().any(Option::is_some) {
            let results = tokens.receiver().unwrap();
            crossbeam_channel::select! {
                recv(results) -> completed => {
                    tokens.complete(&engine, session.server(), completed.unwrap()).unwrap();
                    tokens.advance(&engine, session.server(), false).unwrap();
                }
                recv(deadline) -> _ => panic!("both shared-read waiters must give up their slots"),
            }
        }
        for path in [&first, &second] {
            assert!(matches!(
                tokens.documents[&path_key(path)].state,
                State::Dependency { .. }
            ));
        }
        session.assert_no_messages();

        submit(&mut tokens, &engine, &session, 3, &third);
        while tokens.documents.contains_key(&path_key(&third)) {
            recover(&mut tokens, &engine, &session);
        }
        success(&session, 3);
        tokens.cancel(session.server(), &2.into()).unwrap();
        error(&session, 2, ErrorCode::RequestCanceled);
        engine.set_shared_disk_hook(None);
        release.send(()).unwrap();

        let deadline = crossbeam_channel::after(TIMEOUT);
        while tokens.blocks_test_prewarm() {
            tokens.advance(&engine, session.server(), false).unwrap();
            let results = tokens.receiver().unwrap();
            crossbeam_channel::select! {
                recv(results) -> completed => {
                    tokens.complete(&engine, session.server(), completed.unwrap()).unwrap();
                }
                recv(engine.shared_disk_wake()) -> wake => wake.unwrap(),
                recv(deadline) -> _ => panic!("shared-read waiter did not resume"),
            }
        }
        success(&session, 1);
        session.assert_no_messages();
    }

    #[test]
    fn semantic_tokens_late_result_cannot_reach_a_same_version_reopen() {
        let (project, mut engine, session, mut tokens) = setup();
        let path = open(&project, &mut engine, "a.go");
        let gates = gate(&mut tokens);
        submit(&mut tokens, &engine, &session, 1, &path);
        let first = gates.recv_timeout(TIMEOUT).unwrap();
        let original = engine.open_document_identity(&path);
        engine.close(&path);
        tokens.document_modified(session.server(), &path).unwrap();
        error(&session, 1, ErrorCode::ContentModified);
        engine.open(path.clone(), SOURCE.into(), 1).unwrap();
        assert_ne!(original, engine.open_document_identity(&path));
        submit(&mut tokens, &engine, &session, 2, &path);
        let second = gates.recv_timeout(TIMEOUT).unwrap();
        assert!(first.cancel.is_cancelled());
        first.release();
        recover(&mut tokens, &engine, &session);
        session.assert_no_messages();
        second.release();
        recover(&mut tokens, &engine, &session);
        success(&session, 2);
    }

    #[test]
    fn semantic_tokens_worker_disconnect_recovers_the_failed_slot() {
        let (project, mut engine, session, mut tokens) = setup();
        let path = open(&project, &mut engine, "a.go");
        tokens.set_hook(Some(Arc::new(|_, _| panic!("stop semantic token worker"))));
        submit(&mut tokens, &engine, &session, 1, &path);
        submit(&mut tokens, &engine, &session, 2, &path);
        recover(&mut tokens, &engine, &session);
        error(&session, 1, ErrorCode::InternalError);
        error(&session, 2, ErrorCode::InternalError);
        assert!(!tokens.blocks_test_prewarm());

        tokens.set_hook(None);
        submit(&mut tokens, &engine, &session, 3, &path);
        recover(&mut tokens, &engine, &session);
        success(&session, 3);
        session.assert_no_messages();
    }

    #[test]
    fn semantic_tokens_shutdown_settles_subscribers_and_cancels_live_worker() {
        let (project, mut engine, session, mut tokens) = setup();
        let path = open(&project, &mut engine, "a.go");
        let gates = gate(&mut tokens);
        for id in [1, 2] {
            submit(&mut tokens, &engine, &session, id, &path);
        }
        let job = gates.recv_timeout(TIMEOUT).unwrap();
        tokens
            .cancel_all(session.server(), ErrorCode::RequestFailed, "shutdown")
            .unwrap();
        for id in [1, 2] {
            error(&session, id, ErrorCode::RequestFailed);
        }
        assert!(job.cancel.is_cancelled());
        job.release();
        recover(&mut tokens, &engine, &session);
        assert!(!tokens.blocks_test_prewarm());
        session.assert_no_messages();
    }
}
