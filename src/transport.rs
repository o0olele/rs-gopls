use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender, bounded, select};
use lsp_server::{Connection, Message, RequestId};
use lsp_types::notification::{DidChangeTextDocument, Exit, Notification as _};

use crate::rpc_telemetry;

pub(super) struct IoThreads {
    reader: JoinHandle<io::Result<()>>,
    writer: JoinHandle<io::Result<()>>,
    dropper: JoinHandle<()>,
    pub(super) notification_times: NotificationTimes,
}

pub(super) struct NotificationTimes(Receiver<Instant>);

#[derive(Clone)]
pub(super) struct TypedResponses(Sender<EncodedResponse>);

pub(super) struct EncodedResponse {
    id: RequestId,
    body: Vec<u8>,
    shared_result: Option<Arc<[u8]>>,
}

impl TypedResponses {
    pub(super) fn send(&self, response: EncodedResponse) -> io::Result<()> {
        self.0
            .send(response)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "LSP writer disconnected"))
    }
}

impl EncodedResponse {
    pub(super) fn new(id: RequestId, body: Vec<u8>) -> Self {
        Self {
            id,
            body,
            shared_result: None,
        }
    }

    pub(super) fn shared_result(id: RequestId, result: Arc<[u8]>) -> serde_json::Result<Self> {
        let mut body = b"{\"jsonrpc\":\"2.0\",\"id\":".to_vec();
        serde_json::to_writer(&mut body, &id)?;
        body.extend_from_slice(b",\"result\":");
        Ok(Self {
            id,
            body,
            shared_result: Some(result),
        })
    }

    pub(super) fn body_len(&self) -> usize {
        self.body.len()
            + self
                .shared_result
                .as_ref()
                .map_or(0, |result| result.len() + 1)
    }

    fn write(&self, output: &mut impl Write) -> io::Result<()> {
        rpc_telemetry::write_encoded_response(&self.id, output, |output| {
            write!(output, "Content-Length: {}\r\n\r\n", self.body_len())?;
            output.write_all(&self.body)?;
            if let Some(result) = &self.shared_result {
                output.write_all(result)?;
                output.write_all(b"}")?;
            }
            output.flush()
        })
    }
}

impl NotificationTimes {
    pub(super) fn selected(&self, method: &str) -> Option<Instant> {
        if method != DidChangeTextDocument::METHOD {
            return None;
        }
        // The reader sends the timestamp before transferring the LSP message.
        self.0.try_recv().ok()
    }
}

pub(super) fn stdio(
    enable_typed_responses: bool,
) -> io::Result<(Connection, IoThreads, Option<TypedResponses>)> {
    // Keep lsp-server's rendezvous channels and background message destruction.
    let (drop_sender, drop_receiver) = bounded(0);
    let (writer_sender, writer_receiver) = bounded::<Message>(0);
    let (typed_responses, encoded_responses) = if enable_typed_responses {
        let (sender, receiver) = bounded(0);
        (Some(TypedResponses(sender)), Some(receiver))
    } else {
        (None, None)
    };
    let writer = thread::Builder::new()
        .name("LspServerWriter".into())
        .spawn(move || {
            write_messages(
                writer_receiver,
                encoded_responses,
                drop_sender,
                &mut io::stdout().lock(),
            )
        })?;
    let dropper = thread::Builder::new()
        .name("LspMessageDropper".into())
        .spawn(move || {
            drop_receiver.into_iter().for_each(drop);
        })?;
    let (reader_sender, reader_receiver) = bounded(0);
    let (change_sender, change_receiver) = bounded(1);
    let reader = thread::Builder::new()
        .name("LspServerReader".into())
        .spawn(move || {
            read_messages(
                io::stdin().lock(),
                reader_sender,
                change_sender,
                Instant::now,
            )
        })?;
    Ok((
        Connection {
            sender: writer_sender,
            receiver: reader_receiver,
        },
        IoThreads {
            reader,
            writer,
            dropper,
            notification_times: NotificationTimes(change_receiver),
        },
        typed_responses,
    ))
}

fn write_messages<W: Write>(
    messages: Receiver<Message>,
    encoded: Option<Receiver<EncodedResponse>>,
    drops: Sender<Message>,
    output: &mut W,
) -> io::Result<()> {
    let write_message = |message: Message, output: &mut W| {
        let result = rpc_telemetry::write_message(&message, output);
        let _ = drops.send(message);
        result
    };
    // Both senders rendezvous with this writer. A send from the server loop
    // enters the writer before it can send another frame on either channel.
    if let Some(encoded) = encoded {
        loop {
            select! {
                recv(messages) -> message => match message {
                    Ok(message) => write_message(message, output)?,
                    Err(_) => return encoded.into_iter().try_for_each(|frame| frame.write(output)),
                },
                recv(encoded) -> frame => match frame {
                    Ok(frame) => frame.write(output)?,
                    Err(_) => break,
                },
            }
        }
    }
    messages
        .into_iter()
        .try_for_each(|message| write_message(message, output))
}

fn read_messages(
    mut input: impl BufRead,
    messages: Sender<Message>,
    change_times: Sender<Instant>,
    mut now: impl FnMut() -> Instant,
) -> io::Result<()> {
    while let Some(message) = Message::read(&mut input)? {
        let exit = match &message {
            Message::Notification(notification)
                if notification.method == DidChangeTextDocument::METHOD =>
            {
                change_times.send(now()).map_err(io::Error::other)?;
                false
            }
            Message::Notification(notification) => notification.method == Exit::METHOD,
            _ => {
                rpc_telemetry::received(&message);
                false
            }
        };
        messages.send(message).map_err(io::Error::other)?;
        if exit {
            break;
        }
    }
    Ok(())
}

impl IoThreads {
    pub(super) fn join(self) -> io::Result<()> {
        fn joined<T>(thread: JoinHandle<T>) -> T {
            thread
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }

        joined(self.reader)?;
        joined(self.dropper);
        joined(self.writer)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::time::Duration;

    use lsp_server::{ErrorCode, Notification, Request, Response};
    use lsp_types::notification::DidOpenTextDocument;
    use lsp_types::request::{DocumentSymbolRequest, Request as _, SemanticTokensFullRequest};
    use lsp_types::{SemanticToken, SemanticTokens};
    use serde_json::{Value, json};

    use super::*;
    use crate::dispatch::{self, ClientFeatures};
    use crate::protocol::{path_uri, send_response, send_typed_response};
    use crate::scheduler::{DiagnosticMode, Scheduler};
    use crate::semantic::Engine;
    use crate::test_support::TestProject;

    #[test]
    fn decoded_changes_keep_their_timestamps_in_message_order() {
        let mut frames = Vec::new();
        for method in [
            DidChangeTextDocument::METHOD,
            DidOpenTextDocument::METHOD,
            DidChangeTextDocument::METHOD,
            DidChangeTextDocument::METHOD,
            Exit::METHOD,
        ] {
            Message::Notification(Notification::new(method.to_owned(), Value::Null))
                .write(&mut frames)
                .unwrap();
        }
        let (message_sender, messages) = bounded(0);
        let (change_sender, changes) = bounded(1);
        let (first_decoded, first_receipt) = bounded(0);
        let receipt = Instant::now();
        let reader = thread::spawn(move || {
            let mut times = [
                receipt - Duration::from_millis(25),
                receipt - Duration::from_millis(50),
                receipt - Duration::from_millis(75),
            ]
            .into_iter()
            .enumerate();
            read_messages(Cursor::new(frames), message_sender, change_sender, || {
                let (index, at) = times.next().expect("one timestamp per decoded change");
                if index == 0 {
                    first_decoded.send(at).unwrap();
                }
                at
            })
        });
        let changes = NotificationTimes(changes);
        assert_eq!(
            first_receipt.recv_timeout(Duration::from_secs(5)).unwrap(),
            receipt - Duration::from_millis(25)
        );
        let mut receipts = Vec::new();
        for message in messages {
            let Message::Notification(notification) = message else {
                panic!("expected a notification");
            };
            let receipt = changes.selected(&notification.method);
            if notification.method == DidChangeTextDocument::METHOD {
                receipts.push(receipt.unwrap());
            } else {
                assert!(receipt.is_none());
            }
        }
        assert_eq!(
            receipts,
            [25, 50, 75].map(|ms| receipt - Duration::from_millis(ms))
        );
        reader.join().unwrap().unwrap();
    }

    #[derive(Default)]
    struct RecordedWrites {
        bytes: Vec<u8>,
        flushes: Vec<usize>,
    }

    impl Write for RecordedWrites {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes.push(self.bytes.len());
            Ok(())
        }
    }

    #[test]
    fn typed_frames_preserve_order_flush_and_json_shape_with_ordinary_messages() {
        let (sender, messages) = bounded(0);
        let (encoded_sender, encoded) = bounded(0);
        let (drops, dropped) = bounded(0);
        let writer = thread::spawn(move || {
            let mut output = RecordedWrites::default();
            write_messages(messages, Some(encoded), drops, &mut output).unwrap();
            output
        });
        let dropper = thread::spawn(move || dropped.into_iter().for_each(drop));
        let connection = Connection {
            sender,
            receiver: crossbeam_channel::never(),
        };
        let typed = TypedResponses(encoded_sender);
        let first = SemanticTokens {
            result_id: None,
            data: vec![SemanticToken {
                delta_line: 2,
                delta_start: 3,
                length: 4,
                token_type: 5,
                token_modifiers_bitset: 6,
            }],
        };
        let second = SemanticTokens {
            result_id: Some("结果😀".into()),
            data: Vec::new(),
        };
        send_typed_response(&connection, Some(&typed), 12.into(), first, |_| 1).unwrap();
        connection
            .sender
            .send(Notification::new("test/notice".into(), json!({"text": "正文"})).into())
            .unwrap();
        send_response(
            &connection,
            13.into(),
            Err((ErrorCode::RequestCanceled, "request cancelled".into())),
        )
        .unwrap();
        send_typed_response(
            &connection,
            Some(&typed),
            "令牌😀".to_owned().into(),
            second,
            |_| 1,
        )
        .unwrap();
        drop(typed);
        send_response(&connection, 14.into(), Ok(Value::Null)).unwrap();
        drop(connection);

        let output = writer.join().unwrap();
        dropper.join().unwrap();
        let expected = [
            json!({"jsonrpc": "2.0", "id": 12, "result": {"data": [2, 3, 4, 5, 6]}}),
            json!({"jsonrpc": "2.0", "method": "test/notice", "params": {"text": "正文"}}),
            json!({
                "jsonrpc": "2.0",
                "id": 13,
                "error": { "code": -32800, "message": "request cancelled" },
            }),
            json!({"jsonrpc": "2.0", "id": "令牌😀", "result": {"data": [], "resultId": "结果😀"}}),
            json!({"jsonrpc": "2.0", "id": 14, "result": null}),
        ];
        assert_eq!(output.flushes.len(), expected.len());
        let mut start = 0;
        for (end, expected) in output.flushes.into_iter().zip(expected) {
            let frame = &output.bytes[start..end];
            let offset = frame
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .unwrap()
                + 4;
            let (header, body) = frame.split_at(offset);
            assert_eq!(
                header,
                format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes()
            );
            assert_eq!(serde_json::from_slice::<Value>(body).unwrap(), expected);
            start = end;
        }
        assert_eq!(start, output.bytes.len());
    }

    #[test]
    fn document_response_dispatch_gates_typed_frames_and_matches_memory_transport() {
        const FILE_BYTES: usize = 524_288;
        const LITERAL_BYTES: usize = 262_144;
        let project = TestProject::new();
        let prefix = "package p\ntype 表 struct { 字段 int }\nfunc f() {}\n// 😀 ";
        let mut id = 20;

        for (enabled, size, use_typed) in [
            (false, FILE_BYTES, false),
            (true, FILE_BYTES - 1, false),
            (true, FILE_BYTES, true),
            (true, FILE_BYTES + 1, true),
        ] {
            let path = project.write(
                &format!("case_{enabled}_{size}.go"),
                &format!("{prefix}{}", " ".repeat(size - prefix.len())),
            );
            let uri = path_uri(&path).unwrap();
            let mut engine = Engine::with_large_file_memory_for_test(
                project.root.clone(),
                enabled,
                FILE_BYTES,
                LITERAL_BYTES,
            );
            let mut baseline = Engine::new(project.root.clone());
            let mut scheduler = Scheduler::with_diagnostic_mode(DiagnosticMode::None);
            let (server, client) = Connection::memory();
            let (typed, encoded) = bounded(1);
            let typed = TypedResponses(typed);
            for (method, hierarchical) in [
                (DocumentSymbolRequest::METHOD, true),
                (DocumentSymbolRequest::METHOD, false),
                (SemanticTokensFullRequest::METHOD, false),
            ] {
                let caps = ClientFeatures::from_initialize(
                    &serde_json::from_value(json!({
                        "capabilities": { "textDocument": {
                            "documentSymbol": { "hierarchicalDocumentSymbolSupport": hierarchical }
                        } }
                    }))
                    .unwrap(),
                );
                let expected = if method == DocumentSymbolRequest::METHOD {
                    serde_json::to_value(
                        baseline
                            .document_symbols(&path, &uri, hierarchical)
                            .unwrap(),
                    )
                    .unwrap()
                } else {
                    serde_json::to_value(baseline.semantic_tokens_full(&path).unwrap()).unwrap()
                };
                let request = Request::new(
                    RequestId::from(id),
                    method.into(),
                    json!({"textDocument": {"uri": uri}}),
                );
                dispatch::handle(
                    &server,
                    Some(&typed),
                    &mut engine,
                    &mut scheduler,
                    caps,
                    request.clone(),
                )
                .unwrap();
                scheduler.finish_semantic_tokens(&engine, &server);
                if use_typed {
                    let frame = encoded.try_recv().unwrap();
                    assert_eq!(frame.id, request.id);
                    let mut bytes = Vec::new();
                    frame.write(&mut bytes).unwrap();
                    let body_start = bytes
                        .windows(4)
                        .position(|part| part == b"\r\n\r\n")
                        .unwrap()
                        + 4;
                    assert_eq!(
                        serde_json::from_slice::<Value>(&bytes[body_start..]).unwrap(),
                        json!({"jsonrpc": "2.0", "id": id, "result": expected}),
                    );
                    assert!(client.receiver.is_empty());
                    dispatch::handle(&server, None, &mut engine, &mut scheduler, caps, request)
                        .unwrap();
                    scheduler.finish_semantic_tokens(&engine, &server);
                } else {
                    assert!(encoded.is_empty());
                }
                let Message::Response(response) = client.receiver.try_recv().unwrap() else {
                    panic!("expected a response");
                };
                assert_eq!(response.id, RequestId::from(id));
                assert_eq!(response.result, Some(expected));
                assert!(response.error.is_none());
                id += 1;
            }
        }
    }

    #[test]
    fn typed_serialization_failure_sends_an_ordinary_error_without_a_partial_frame() {
        struct Invalid;
        impl serde::Serialize for Invalid {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("encoding failure"))
            }
        }

        let (server, client) = Connection::memory();
        let (typed, encoded) = bounded(1);
        let id = RequestId::from("failure😀".to_owned());
        send_typed_response(
            &server,
            Some(&TypedResponses(typed)),
            id.clone(),
            Invalid,
            |_| 1,
        )
        .unwrap();
        assert!(encoded.is_empty());
        let Message::Response(Response {
            id: actual,
            result,
            error,
        }) = client.receiver.try_recv().unwrap()
        else {
            panic!("expected an error response");
        };
        assert_eq!(actual, id);
        assert!(result.is_none());
        let error = error.unwrap();
        assert_eq!(error.code, ErrorCode::InternalError as i32);
        assert_eq!(error.message, "encoding failure");
    }
}
