//! Reusable in-memory LSP client harness for standalone E2E tests.

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    DidChangeTextDocumentParams, DidOpenTextDocumentParams, TextDocumentContentChangeEvent,
    TextDocumentItem, Uri, VersionedTextDocumentIdentifier,
};
use rstrans_cache::CacheBackend;
use rstrans_lsp::config::ZedConfig;
use rstrans_lsp::server::{ServerState, run_connection};
use serde_json::{Value, json};

pub(crate) struct TestLspClient {
    conn: Connection,
    handle: Option<JoinHandle<()>>,
    next_id: i32,
}

impl TestLspClient {
    pub(crate) fn start(state: Arc<ServerState>) -> Self {
        let (client_conn, server_conn) = Connection::memory();
        let handle = std::thread::spawn(move || {
            let server_rt = tokio::runtime::Runtime::new().expect("server rt");
            run_connection(&server_conn, &state, &server_rt).expect("server loop");
        });
        Self {
            conn: client_conn,
            handle: Some(handle),
            next_id: 1,
        }
    }

    pub(crate) fn start_with_config(cache_backend: CacheBackend, cfg: ZedConfig) -> Self {
        let state = Arc::new(ServerState::new(cache_backend, cfg).expect("server state"));
        Self::start(state)
    }

    pub(crate) fn initialize(&mut self, params: Value) -> Response {
        let resp = self.request("initialize", params);
        self.notify("initialized", json!({}));
        resp
    }

    pub(crate) fn notify(&self, method: &str, params: Value) {
        self.conn
            .sender
            .send(Message::Notification(Notification::new(
                method.to_owned(),
                params,
            )))
            .expect("send notification");
    }

    pub(crate) fn send_request(&mut self, method: &str, params: Value) -> RequestId {
        let id = self.next_id;
        self.next_id += 1;
        self.send_request_with_id(id, method, params)
    }

    pub(crate) fn send_request_with_id(&self, id: i32, method: &str, params: Value) -> RequestId {
        let req_id = RequestId::from(id);
        self.conn
            .sender
            .send(Message::Request(Request::new(
                req_id.clone(),
                method.to_owned(),
                params,
            )))
            .expect("send request");
        req_id
    }

    pub(crate) fn request(&mut self, method: &str, params: Value) -> Response {
        let id = self.send_request(method, params);
        match self.recv() {
            Message::Response(resp) => {
                assert_eq!(resp.id, id, "unexpected response id for {method}");
                resp
            }
            other => panic!("expected response for {method}, got {other:?}"),
        }
    }

    pub(crate) fn recv(&self) -> Message {
        self.conn
            .receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("recv LSP message")
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Message {
        self.conn
            .receiver
            .recv_timeout(timeout)
            .expect("recv LSP message within timeout")
    }

    pub(crate) fn open_rust(&self, uri: &Uri, text: &str) {
        self.notify(
            "textDocument/didOpen",
            serde_json::to_value(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "rust".to_owned(),
                    version: 1,
                    text: text.to_owned(),
                },
            })
            .expect("didOpen params"),
        );
    }

    pub(crate) fn change_doc(
        &self,
        uri: &Uri,
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) {
        self.notify(
            "textDocument/didChange",
            serde_json::to_value(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version,
                },
                content_changes: changes,
            })
            .expect("didChange params"),
        );
    }

    pub(crate) fn direct_exit(mut self) {
        self.notify("exit", Value::Null);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("server thread joined");
        }
    }

    pub(crate) fn shutdown(mut self) {
        let _ = self.request("shutdown", Value::Null);
        self.direct_exit();
    }
}
