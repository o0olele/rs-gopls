use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crossbeam_channel::bounded;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use lsp_types::{
    notification::{Cancel, DidChangeTextDocument, DidOpenTextDocument, Exit, Notification as _},
    request::{
        Completion, Request as _, ResolveCompletionItem, SemanticTokensFullRequest, Shutdown,
    },
};
use serde_json::{Value, json};

use crate::go_environment::GoEnvironment;
use crate::protocol::path_uri;
use crate::test_support::TestProject;
use crate::{State, initialize, serve_state};

#[test]
fn scheduler_services_completion_resolve_edits_and_cancel_with_both_semantic_tokens_workers_held() {
    const EDITOR: &str = "package sample\n// Candidate is documented.\nvar Candidate = 1\nfunc use() { _ = Candidate }\n";
    const FIRST: &str = "package sample\nvar First int\n";
    const SECOND: &str = "package sample\nvar Second int\n";
    const TIMEOUT: Duration = Duration::from_secs(10);

    let project = TestProject::new();
    let documents = [
        (project.write("editor.go", EDITOR), EDITOR),
        (project.write("first.go", FIRST), FIRST),
        (project.write("second.go", SECOND), SECOND),
    ];
    let workspace = project.workspace(&["editor.go", "first.go", "second.go"], false);
    let root = path_uri(&project.root).unwrap();
    let editor = path_uri(&documents[0].0).unwrap();
    let first = path_uri(&documents[1].0).unwrap();
    let second = path_uri(&documents[2].0).unwrap();

    let (server, client) = Connection::memory();
    let (entered, worker_started) = bounded(2);
    let (release, blocked) = bounded::<()>(0);
    let (exited, worker_exited) = bounded(2);
    let server_thread = thread::spawn(move || -> anyhow::Result<()> {
        let (mut running, _) = initialize(
            json!({
                "rootUri": root,
                "capabilities": {"textDocument": {
                    "completion": {"completionItem": {
                        "resolveSupport": {"properties": ["detail", "documentation"]}
                    }},
                    "diagnostic": {}
                }}
            }),
            GoEnvironment::capture(),
            None,
        )?;
        assert!(
            running
                .engine
                .install_workspace(running.engine.workspace_load(), workspace)
        );
        running.engine.use_empty_completion_sdk();

        let loop_thread = thread::current().id();
        let starts = AtomicUsize::new(0);
        running
            .scheduler
            .set_semantic_tokens_hook(Some(Arc::new(move |path, cancel| {
                if starts.fetch_add(1, Ordering::Relaxed) < 2 {
                    assert_ne!(loop_thread, thread::current().id());
                    let uri = path_uri(path).unwrap();
                    entered.send(uri.clone()).unwrap();
                    let _ = blocked.recv();
                    let _ = exited.send((uri, cancel.is_cancelled()));
                }
            })));
        serve_state(&server, State::Running(Box::new(running)))
    });

    let notify = |method: &str, params: Value| {
        client
            .sender
            .send(Notification::new(method.to_owned(), params).into())
            .unwrap();
    };
    let request = |id: i32, method: &str, params: Value| {
        client
            .sender
            .send(Request::new(id.into(), method.to_owned(), params).into())
            .unwrap();
    };
    let response = |id: i32| -> Response {
        let message = client
            .receiver
            .recv_timeout(TIMEOUT)
            .expect("server response");
        let Message::Response(response) = message else {
            panic!("expected response to {id}, received {message:?}");
        };
        assert_eq!(response.id, id.into());
        response
    };
    let result = |id| {
        let response = response(id);
        assert!(response.error.is_none(), "{:?}", response.error);
        response.result.unwrap()
    };

    for (path, text) in &documents {
        notify(
            DidOpenTextDocument::METHOD,
            json!({"textDocument": {
                "uri": path_uri(path).unwrap(), "languageId": "go", "version": 1, "text": text
            }}),
        );
    }
    request(
        1,
        SemanticTokensFullRequest::METHOD,
        json!({"textDocument": {"uri": first}}),
    );
    request(
        2,
        SemanticTokensFullRequest::METHOD,
        json!({"textDocument": {"uri": second}}),
    );
    let started = (0..2)
        .map(|_| {
            worker_started
                .recv_timeout(TIMEOUT)
                .expect("token worker entered gate")
        })
        .collect::<HashSet<_>>();
    assert_eq!(started, HashSet::from([first.clone(), second.clone()]));

    request(
        3,
        Completion::METHOD,
        json!({"textDocument": {"uri": editor}, "position": {"line": 3, "character": 21}}),
    );
    let completed = result(3);
    let candidate = completed
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "Candidate")
        .expect("local completion candidate");
    request(4, ResolveCompletionItem::METHOD, candidate.clone());
    assert_eq!(
        result(4)["documentation"]["value"],
        "Candidate is documented."
    );

    notify(
        DidChangeTextDocument::METHOD,
        json!({
            "textDocument": {"uri": first, "version": 2},
            "contentChanges": [{"text": "package sample\nvar Current int\n"}]
        }),
    );
    assert_eq!(
        response(1).error.unwrap().code,
        ErrorCode::ContentModified as i32
    );
    notify(Cancel::METHOD, json!({"id": 2}));
    assert_eq!(
        response(2).error.unwrap().code,
        ErrorCode::RequestCanceled as i32
    );

    request(
        5,
        SemanticTokensFullRequest::METHOD,
        json!({"textDocument": {"uri": first}}),
    );
    drop(release);
    for _ in 0..2 {
        let (uri, cancelled) = worker_exited
            .recv_timeout(TIMEOUT)
            .expect("token worker exited gate");
        assert!(cancelled, "old worker still active for {uri:?}");
    }
    let latest = result(5);
    assert!(
        latest["data"]
            .as_array()
            .is_some_and(|data| !data.is_empty())
    );

    request(6, Shutdown::METHOD, Value::Null);
    assert_eq!(result(6), Value::Null);
    notify(Exit::METHOD, Value::Null);
    server_thread.join().unwrap().unwrap();
    assert!(client.receiver.is_empty());
}

fn ready_channel<T>() -> crossbeam_channel::Receiver<T> {
    let (sender, receiver) = bounded(0);
    drop(sender);
    receiver
}

fn event_name(event: super::LoopEvent) -> &'static str {
    use super::LoopEvent::*;
    match event {
        Client(_) => "client",
        Graph(_) => "graph",
        WorkspaceTimer => "workspace_timer",
        OpenParse(_) => "open_parse",
        Completion(_) => "completion",
        Highlight(_) => "highlight",
        SemanticTokens(_) => "semantic_tokens",
        Diagnostics(_) => "diagnostics",
        DiagnosticTimer => "diagnostic_timer",
        SharedDiskWake => "shared_disk_wake",
        ReferenceWake => "reference_wake",
        ImplementationWake => "implementation_wake",
        ImplementationTimer => "implementation_timer",
        Search(_) => "search",
        IdleImplementation(_) => "idle_implementation",
    }
}

#[test]
fn scheduler_biased_selection_uses_foreground_priority_order() {
    use super::EventChannels;
    use crossbeam_channel::never;

    let disabled = EventChannels {
        client: &never(),
        graph: &never(),
        workspace_timer: &never(),
        open_parse: &never(),
        completion: &never(),
        highlight: &never(),
        semantic_tokens: &never(),
        diagnostics: &never(),
        diagnostic_timer: &never(),
        shared_disk_wake: &never(),
        reference_wake: &never(),
        implementation_wake: &never(),
        implementation_timer: &never(),
        search: &never(),
        idle_implementation: &never(),
    };
    let mut ready = EventChannels {
        client: &ready_channel(),
        graph: &ready_channel(),
        workspace_timer: &ready_channel(),
        open_parse: &ready_channel(),
        completion: &ready_channel(),
        highlight: &ready_channel(),
        semantic_tokens: &ready_channel(),
        diagnostics: &ready_channel(),
        diagnostic_timer: &ready_channel(),
        shared_disk_wake: &ready_channel(),
        reference_wake: &ready_channel(),
        implementation_wake: &ready_channel(),
        implementation_timer: &ready_channel(),
        search: &ready_channel(),
        idle_implementation: &ready_channel(),
    };
    macro_rules! check_priority {
        ($($field:ident),+ $(,)?) => {
            $(
                assert_eq!(event_name(ready.select()), stringify!($field));
                ready.$field = disabled.$field;
            )+
        };
    }
    check_priority!(
        client,
        graph,
        workspace_timer,
        open_parse,
        completion,
        highlight,
        semantic_tokens,
        diagnostics,
        diagnostic_timer,
        shared_disk_wake,
        reference_wake,
        implementation_wake,
        implementation_timer,
        search,
        idle_implementation,
    );
    assert!(ready.poll_background(&mut 0).is_none());
}

#[test]
fn scheduler_fair_turn_rotates_under_continuous_client_and_background_traffic() {
    use super::{EventChannels, FairTurn, LoopEvent};

    let (client, messages) = crossbeam_channel::unbounded();
    let mut channels = EventChannels {
        client: &messages,
        graph: &ready_channel(),
        workspace_timer: &ready_channel(),
        open_parse: &ready_channel(),
        completion: &ready_channel(),
        highlight: &ready_channel(),
        semantic_tokens: &ready_channel(),
        diagnostics: &ready_channel(),
        diagnostic_timer: &ready_channel(),
        shared_disk_wake: &ready_channel(),
        reference_wake: &ready_channel(),
        implementation_wake: &ready_channel(),
        implementation_timer: &ready_channel(),
        search: &ready_channel(),
        idle_implementation: &ready_channel(),
    };
    let order = [
        "graph",
        "workspace_timer",
        "open_parse",
        "completion",
        "highlight",
        "semantic_tokens",
        "diagnostics",
        "diagnostic_timer",
        "shared_disk_wake",
        "reference_wake",
        "implementation_wake",
        "implementation_timer",
        "search",
        "idle_implementation",
    ];
    let mut fair = FairTurn::default();
    let mut next_id = 0;
    let mut queue_clients = |count| {
        for id in next_id..next_id + count {
            client
                .send(Message::Request(Request::new(
                    id.into(),
                    "test/client".into(),
                    Value::Null,
                )))
                .unwrap();
        }
        next_id += count;
    };
    queue_clients(9 * order.len() as i32 * 2 + 9);
    let mut seen = 0;
    for expected in order.into_iter().cycle().take(order.len() * 2) {
        for _ in 0..9 {
            let LoopEvent::Client(Ok(Message::Request(request))) = fair.next(&channels) else {
                panic!("expected eight ordinary events, then the fairness client event");
            };
            assert_eq!(request.id, seen.into());
            seen += 1;
        }
        assert_eq!(event_name(fair.next(&channels)), expected);
    }

    // The fairness client event can enable the watch gate before the probe.
    for _ in 0..9 {
        assert!(matches!(fair.next(&channels), LoopEvent::Client(Ok(_))));
    }
    let gated_graph = crossbeam_channel::never();
    channels.graph = &gated_graph;
    assert_eq!(event_name(fair.next(&channels)), "workspace_timer");
}
