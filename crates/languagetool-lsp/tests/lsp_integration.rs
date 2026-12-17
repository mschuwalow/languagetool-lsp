use httpmock::prelude::*;
use languagetool_lsp::lsp::LanguageServer;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};
use tower_lsp_server::ls_types::Uri;
use tower_lsp_server::{Client, LspService, Server};

fn encode_message(message: &str) -> String {
    format!("Content-Length: {}\r\n\r\n{}", message.len(), message)
}

struct TestContext {
    request_tx: DuplexStream,
    response_rx: BufReader<DuplexStream>,
    _server: tokio::task::JoinHandle<()>,
    next_id: i64,
    workspace: TempDir,
    /// Whether `initialize` advertises `workspace.configuration`.
    supports_configuration: bool,
    /// Whether `initialize` advertises
    /// `workspace.didChangeConfiguration.dynamicRegistration`.
    supports_dynamic_registration: bool,
    /// What the client answers to `workspace/configuration`; change it
    /// with [`TestContext::set_settings`].
    settings: Value,
    fail_configuration: bool,
    /// Whether `workspace/configuration` is answered with an empty array.
    empty_configuration: bool,
    /// Whether `workspace/configuration` requests are held back instead of
    /// answered, until [`TestContext::release_configuration_replies`].
    hold_configuration: bool,
    held_configuration_replies: Vec<Value>,
    /// Requests the server has sent to the client, in arrival order.
    server_requests: Vec<Value>,
    /// Texts of the `window/showMessage` notifications the server has sent.
    shown_messages: Vec<String>,
}

impl TestContext {
    fn new() -> Self {
        Self::with_server(LanguageServer::new)
    }

    /// A client whose server gives up on its requests to the client after
    /// `timeout`.
    fn with_client_request_timeout(timeout: Duration) -> Self {
        Self::with_server(move |client| {
            LanguageServer::with_client_request_timeout(client, timeout)
        })
    }

    fn with_server(make_server: impl FnOnce(Client) -> LanguageServer) -> Self {
        let workspace = TempDir::new().expect("test workspace should be created");
        let (request_tx, server_rx) = duplex(1024 * 1024);
        let (server_tx, response_rx) = duplex(1024 * 1024);
        let response_rx = BufReader::new(response_rx);
        let (service, socket) = LspService::new(make_server);
        let server = tokio::spawn(Server::new(server_rx, server_tx, socket).serve(service));

        Self {
            request_tx,
            response_rx,
            _server: server,
            next_id: 1,
            workspace,
            supports_configuration: true,
            supports_dynamic_registration: true,
            settings: default_settings(),
            fail_configuration: false,
            empty_configuration: false,
            hold_configuration: false,
            held_configuration_replies: Vec::new(),
            server_requests: Vec::new(),
            shown_messages: Vec::new(),
        }
    }

    /// A client without `workspace/configuration`, so the server can only
    /// receive settings through `didChangeConfiguration`.
    fn new_push_only() -> Self {
        Self {
            supports_configuration: false,
            supports_dynamic_registration: false,
            ..Self::new()
        }
    }

    /// Like [`TestContext::new_push_only`], but the client lets the server
    /// register for `didChangeConfiguration`.
    fn new_push_only_with_dynamic_registration() -> Self {
        Self {
            supports_dynamic_registration: true,
            ..Self::new_push_only()
        }
    }

    /// Replaces what the client answers to later `workspace/configuration`
    /// requests; it doesn't notify the server.
    fn set_settings(&mut self, settings: Value) {
        self.settings = settings;
    }

    fn root_uri(&self) -> Uri {
        Uri::from_file_path(self.workspace.path()).expect("workspace path should be a file URL")
    }

    fn doc_uri(&self, path: &str) -> Uri {
        Uri::from_file_path(self.workspace.path().join(path))
            .expect("document path should be a file URL")
    }

    fn project_config_path(&self) -> PathBuf {
        self.workspace
            .path()
            .join(Path::new(".zed/languagetool.json"))
    }

    async fn initialize(&mut self) -> Value {
        self.initialize_with_options(json!({})).await
    }

    /// `extra_options` is merged into the default `initializationOptions`.
    async fn initialize_with_options(&mut self, extra_options: Value) -> Value {
        let root_uri = self.root_uri();
        self.initialize_with_root(Some(root_uri), extra_options)
            .await
    }

    /// Initializes without a workspace root, simulating a client that opened
    /// a single file with no folder (legal per the LSP spec: `rootUri` and
    /// `workspaceFolders` may both be `null`).
    async fn initialize_without_workspace_folder(&mut self) -> Value {
        self.initialize_with_root(None, json!({})).await
    }

    async fn initialize_with_root(&mut self, root_uri: Option<Uri>, extra_options: Value) -> Value {
        let mut initialization_options = json!({
            "backend": { "type": "custom", "url": "http://localhost:8081" }
        });
        merge_json(&mut initialization_options, extra_options);

        let result = self
            .request(
                "initialize",
                json!({
                    "capabilities": {
                        "textDocument": {
                            "codeAction": {
                                "codeActionLiteralSupport": {
                                    "codeActionKind": { "valueSet": ["quickfix"] }
                                },
                                "dataSupport": true
                            },
                            "publishDiagnostics": { "versionSupport": true }
                        },
                        "workspace": {
                            "executeCommand": { "dynamicRegistration": false },
                            "configuration": self.supports_configuration,
                            "didChangeConfiguration": {
                                "dynamicRegistration": self.supports_dynamic_registration
                            }
                        }
                    },
                    "processId": null,
                    "rootUri": root_uri,
                    "workspaceFolders": root_uri.map(|uri| vec![json!({ "name": "test", "uri": uri })]),
                    "initializationOptions": initialization_options
                }),
            )
            .await;
        self.notify("initialized", json!({})).await;
        result
    }

    /// `initialize` params with no client capabilities and the given raw
    /// `initializationOptions` (omitted for `None`).
    fn minimal_initialize_params(&self, initialization_options: Option<Value>) -> Value {
        let mut params = json!({
            "capabilities": {},
            "processId": null,
            "rootUri": self.root_uri(),
            "workspaceFolders": [{ "name": "test", "uri": self.root_uri() }],
        });
        if let Some(initialization_options) = initialization_options {
            params["initializationOptions"] = initialization_options;
        }
        params
    }

    async fn open_document(&mut self, uri: &Uri, language_id: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": text
                }
            }),
        )
        .await;
    }

    async fn send_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await;
        id
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        self.wait_response(id).await
    }

    async fn request_error(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        self.wait_for(|message| {
            (message.get("id") == Some(&json!(id))).then(|| {
                message
                    .get("error")
                    .cloned()
                    .expect("expected JSON-RPC error")
            })
        })
        .await
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
        .await;
    }

    async fn send(&mut self, message: Value) {
        let message = serde_json::to_string(&message).expect("JSON-RPC message should serialize");
        self.request_tx
            .write_all(encode_message(&message).as_bytes())
            .await
            .expect("JSON-RPC message should be written");
    }

    async fn wait_response(&mut self, id: i64) -> Value {
        self.wait_for(|message| {
            (message.get("id") == Some(&json!(id))).then(|| {
                assert!(
                    message.get("error").is_none(),
                    "unexpected JSON-RPC error: {message}"
                );
                message.get("result").cloned().unwrap_or(Value::Null)
            })
        })
        .await
    }

    async fn wait_notification(&mut self, method: &str) -> Value {
        self.wait_for(|message| {
            (message.get("method").and_then(Value::as_str) == Some(method))
                .then(|| message.get("params").cloned().unwrap_or(Value::Null))
        })
        .await
    }

    async fn wait_log_message(&mut self, needle: &str) {
        self.wait_for(|message| {
            (message.get("method").and_then(Value::as_str) == Some("window/logMessage")
                && message["params"]["message"]
                    .as_str()
                    .is_some_and(|text| text.contains(needle)))
            .then_some(())
        })
        .await
    }

    /// Waits until the server has shown `count` messages containing
    /// `needle` and returns all of them.
    async fn wait_shown_messages(&mut self, needle: &str, count: usize) -> Vec<String> {
        loop {
            let messages = self.shown_messages_containing(needle);
            if messages.len() >= count {
                return messages;
            }
            self.read_answering_server_requests().await;
        }
    }

    async fn wait_shown_message(&mut self, needle: &str) -> String {
        self.wait_shown_messages(needle, 1).await.remove(0)
    }

    fn shown_messages_containing(&self, needle: &str) -> Vec<String> {
        self.shown_messages
            .iter()
            .filter(|message| message.contains(needle))
            .cloned()
            .collect()
    }

    /// Waits until the server has sent `count` requests with this method
    /// and returns all of them.
    async fn wait_server_requests(&mut self, method: &str, count: usize) -> Vec<Value> {
        loop {
            let requests = self.server_requests_for(method);
            if requests.len() >= count {
                return requests;
            }
            self.read_answering_server_requests().await;
        }
    }

    fn server_requests_for(&self, method: &str) -> Vec<Value> {
        self.server_requests
            .iter()
            .filter(|request| request["method"] == method)
            .cloned()
            .collect()
    }

    async fn wait_for<T>(&mut self, mut accept: impl FnMut(Value) -> Option<T>) -> T {
        loop {
            let message = self.read_answering_server_requests().await;
            if message.get("method").is_some() && message.get("id").is_some() {
                continue;
            }
            if let Some(value) = accept(message) {
                return value;
            }
        }
    }

    /// Reads one message; if it is a request from the server, answers it
    /// like a client would (and records it) before returning it.
    async fn read_answering_server_requests(&mut self) -> Value {
        let deadline = Duration::from_secs(15);
        let message = tokio::time::timeout(deadline, self.read_message())
            .await
            .expect("timed out waiting for an LSP message");
        if message.get("method").is_some() && message.get("id").is_some() {
            self.answer_server_request(&message).await;
            self.server_requests.push(message.clone());
        }
        if message.get("method").and_then(Value::as_str) == Some("window/showMessage") {
            assert_eq!(message["params"]["type"], json!(1), "expected an error");
            self.shown_messages.push(
                message["params"]["message"]
                    .as_str()
                    .expect("shown message should be text")
                    .to_string(),
            );
        }
        message
    }

    async fn answer_server_request(&mut self, request: &Value) {
        let id = request["id"].clone();
        let response = match request["method"].as_str() {
            Some("workspace/configuration") if self.fail_configuration => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32603, "message": "configuration unavailable" }
            }),
            Some("workspace/configuration") if self.empty_configuration => {
                json!({ "jsonrpc": "2.0", "id": id, "result": [] })
            }
            Some("workspace/configuration") => {
                let items = request["params"]["items"].as_array().map_or(0, Vec::len);
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": vec![self.settings.clone(); items]
                });
                if self.hold_configuration {
                    self.held_configuration_replies.push(response);
                    return;
                }
                response
            }
            Some("client/registerCapability") => {
                json!({ "jsonrpc": "2.0", "id": id, "result": null })
            }
            other => panic!("unexpected request from the server: {other:?}"),
        };
        self.send(response).await;
    }

    /// Sends the held-back replies and answers later
    /// `workspace/configuration` requests right away again.
    async fn release_configuration_replies(&mut self) {
        self.hold_configuration = false;
        for reply in std::mem::take(&mut self.held_configuration_replies) {
            self.send(reply).await;
        }
    }

    async fn read_message(&mut self) -> Value {
        let mut content_length = None;
        loop {
            let mut header = String::new();
            self.response_rx
                .read_line(&mut header)
                .await
                .expect("LSP header should be readable");
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some(length) = header.strip_prefix("Content-Length: ") {
                content_length = Some(
                    length
                        .parse::<usize>()
                        .expect("Content-Length should be a usize"),
                );
            }
        }

        let content_length = content_length.expect("LSP message should include Content-Length");
        let mut content = vec![0; content_length];
        self.response_rx
            .read_exact(&mut content)
            .await
            .expect("LSP body should be readable");
        serde_json::from_slice(&content).expect("LSP body should be JSON")
    }

    async fn change_document(&mut self, uri: &Uri, version: i64, changes: serde_json::Value) {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": changes
            }),
        )
        .await;
    }

    /// Delivers `settings` the way this client can: pull clients answer the
    /// next `workspace/configuration` with them, push-only clients get them
    /// in the notification.
    async fn change_settings(&mut self, settings: Value) {
        if self.supports_configuration {
            self.set_settings(settings);
            self.notify_configuration_changed().await;
        } else {
            self.push_settings(json!({ "languagetool": settings }))
                .await;
        }
    }

    /// The payload is empty: pull clients are expected to ask for the
    /// settings themselves.
    async fn notify_configuration_changed(&mut self) {
        self.notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": {} }),
        )
        .await;
    }

    async fn push_settings(&mut self, settings: Value) {
        self.notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": settings }),
        )
        .await;
    }

    async fn save_document(&mut self, uri: &Uri) {
        self.notify(
            "textDocument/didSave",
            json!({
                "textDocument": { "uri": uri }
            }),
        )
        .await;
    }
}

/// Sends a sequence of incremental didChange edits and then a didSave trigger.
/// This test does not require a LanguageTool server; it only validates that the
/// incremental-edit machinery in `Document` doesn't corrupt state.
#[tokio::test]
async fn incremental_did_change_keeps_document_consistent() {
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({
        "checkOnOpen": false,
        "checkOnSave": false,
        "checkWhileTyping": false,
    })));
    ctx.initialize().await;
    let uri = ctx.doc_uri("document.txt");

    // Open with initial content.
    ctx.open_document(&uri, "plaintext", "hello world\nfoo bar")
        .await;

    // Replace "world" → "zed" on line 0.
    ctx.change_document(
        &uri,
        2,
        json!([{
            "range": {
                "start": { "line": 0, "character": 6 },
                "end":   { "line": 0, "character": 11 }
            },
            "text": "zed"
        }]),
    )
    .await;

    // Insert a newline inside "foo bar" on line 1: "foo\n bar".
    ctx.change_document(
        &uri,
        3,
        json!([{
            "range": {
                "start": { "line": 1, "character": 3 },
                "end":   { "line": 1, "character": 3 }
            },
            "text": "\n"
        }]),
    )
    .await;

    // Delete the inserted newline, merging back to "foo bar".
    ctx.change_document(
        &uri,
        4,
        json!([{
            "range": {
                "start": { "line": 1, "character": 3 },
                "end":   { "line": 2, "character": 0 }
            },
            "text": ""
        }]),
    )
    .await;

    // Apply an edit that is only valid if the index correctly reflects the
    // post-edit layout: replace " bar" on line 1 (characters 3-7) with " baz".
    // With a corrupt index this would either panic or silently truncate.
    ctx.change_document(
        &uri,
        5,
        json!([{
            "range": {
                "start": { "line": 1, "character": 3 },
                "end":   { "line": 1, "character": 7 }
            },
            "text": " baz"
        }]),
    )
    .await;

    // Save should only trigger checking; document state comes from didOpen/didChange.
    ctx.save_document(&uri).await;

    // Perform one more incremental edit on top of the saved text to confirm the
    // index is still usable.  If the index is corrupt, replace_range will panic
    // inside the server task, causing the next request to time out.
    ctx.change_document(
        &uri,
        6,
        json!([{
            "range": {
                "start": { "line": 0, "character": 6 },
                "end":   { "line": 0, "character": 9 }
            },
            "text": "world"
        }]),
    )
    .await;

    // If we reach here without a timeout the server is still alive and has not
    // panicked.  Issue a benign request to confirm the JSON-RPC channel works.
    let result = request_code_actions(&mut ctx, &uri).await;
    // No diagnostics → no actions, but the server must not have crashed.
    assert!(result.is_null() || result.as_array().is_some());
}

/// Verifies that incremental edits involving non-ASCII (emoji) characters resolve
/// to the correct byte positions via the UTF-16 index.
#[tokio::test]
async fn incremental_did_change_handles_non_ascii() {
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({
        "checkOnOpen": false,
        "checkOnSave": false,
        "checkWhileTyping": false,
    })));
    ctx.initialize().await;
    let uri = ctx.doc_uri("emoji.txt");

    ctx.open_document(&uri, "plaintext", "hi 😀 there").await;

    // Replace the emoji (UTF-16 chars 3-5) with ASCII.
    ctx.change_document(
        &uri,
        2,
        json!([{
            "range": {
                "start": { "line": 0, "character": 3 },
                "end":   { "line": 0, "character": 5 }
            },
            "text": "x"
        }]),
    )
    .await;

    // Now insert another emoji at position 4 (after 'x').
    ctx.change_document(
        &uri,
        3,
        json!([{
            "range": {
                "start": { "line": 0, "character": 4 },
                "end":   { "line": 0, "character": 4 }
            },
            "text": "😂"
        }]),
    )
    .await;

    // Replace the second emoji with ASCII again; correct index required.
    ctx.change_document(
        &uri,
        4,
        json!([{
            "range": {
                "start": { "line": 0, "character": 4 },
                "end":   { "line": 0, "character": 6 }
            },
            "text": "y"
        }]),
    )
    .await;

    // Confirm the server is still alive.
    let result = request_code_actions(&mut ctx, &uri).await;
    assert!(result.is_null() || result.as_array().is_some());
}

fn merge_json(base: &mut Value, patch: Value) {
    let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) else {
        return;
    };
    for (key, value) in patch {
        base.insert(key.clone(), value.clone());
    }
}

/// What the test client answers `workspace/configuration` with unless a
/// test says otherwise.
fn default_settings() -> Value {
    json!({
        "language": "en-US",
        "checkOnOpen": true,
        "checkOnSave": true,
        "checkWhileTyping": false,
        "debounceMs": 10,
        "maxReplacements": 8
    })
}

fn settings_with(extra: Value) -> Value {
    let mut settings = default_settings();
    merge_json(&mut settings, extra);
    settings
}

/// A LanguageTool `/v2/check` response with a single spelling match for
/// "tset" in "This are a tset.".
const TSET_MATCH_RESPONSE: &str = r#"{
    "matches": [{
        "message": "Possible spelling mistake found.",
        "offset": 11,
        "length": 4,
        "replacements": [{"value": "test"}],
        "context": {"text": "This are a tset.", "offset": 11, "length": 4},
        "sentence": "This are a tset.",
        "rule": {
            "id": "MORFOLOGIK_RULE_EN_US",
            "description": "Possible spelling mistake",
            "issueType": "misspelling",
            "category": {"id": "TYPOS", "name": "Possible Typo"}
        }
    }]
}"#;

fn mock_check<'a>(
    server: &'a MockServer,
    language: &str,
    response: &'static str,
) -> httpmock::Mock<'a> {
    server.mock(|when, then| {
        when.method(POST)
            .path("/v2/check")
            .form_urlencoded_tuple("language", language);
        then.status(200)
            .header("content-type", "application/json")
            .body(response);
    })
}

fn ignore_word_params(word: &str) -> Value {
    json!({
        "command": "languagetool.ignoreWordInWorkspace",
        "arguments": [word]
    })
}

fn custom_backend(server: &MockServer) -> Value {
    json!({ "backend": { "type": "custom", "url": server.base_url() } })
}

#[tokio::test]
async fn duplicate_initialize_request_is_rejected() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;

    // Per the LSP spec, `initialize` may only be sent once; a second
    // request should be rejected rather than silently re-initializing.
    let error = ctx
        .request_error(
            "initialize",
            json!({
                "capabilities": {},
                "processId": null,
                "rootUri": ctx.root_uri(),
                "workspaceFolders": [{ "name": "test", "uri": ctx.root_uri() }],
            }),
        )
        .await;

    assert_eq!(error["code"], json!(-32600), "expected InvalidRequest");
}

#[tokio::test]
async fn initialize_without_initialization_options_uses_the_defaults() {
    let mut ctx = TestContext::new();

    let params = ctx.minimal_initialize_params(None);
    let result = ctx.request("initialize", params).await;
    ctx.notify("initialized", json!({})).await;

    assert!(result["capabilities"]["codeActionProvider"].is_object());
    ctx.wait_log_message("http://localhost:8081/v2/check").await;
}

#[tokio::test]
async fn invalid_initialization_options_fail_initialize() {
    for initialization_options in [
        json!({ "backend": { "type": "elsewhere" } }),
        json!({ "backend": { "type": "custom", "url": 5 } }),
        json!({ "projectConfigPath": 5 }),
    ] {
        let mut ctx = TestContext::new();

        let params = ctx.minimal_initialize_params(Some(initialization_options.clone()));
        let error = ctx.request_error("initialize", params).await;

        assert_eq!(error["code"], json!(-32602), "{initialization_options}");
        assert_eq!(error["data"]["retry"], json!(false));
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("Invalid LanguageTool initialization")),
            "unexpected message: {error}"
        );

        // The failed `initialize` leaves the server uninitialized.
        let uri = ctx.doc_uri("document.txt");
        let error = ctx
            .request_error(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": uri },
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 0 }
                    },
                    "context": { "diagnostics": [] }
                }),
            )
            .await;
        assert_eq!(
            error["code"],
            json!(-32002),
            "expected ServerNotInitialized"
        );
    }
}

#[tokio::test]
async fn initialize_reports_expected_capabilities() {
    let mut ctx = TestContext::new();

    let result = ctx.initialize().await;
    let capabilities = &result["capabilities"];

    assert_eq!(
        capabilities["positionEncoding"],
        json!("utf-16"),
        "the server should report UTF-16 positions"
    );
    assert_eq!(
        capabilities["textDocumentSync"]["save"]["includeText"],
        json!(false),
        "save should be a check trigger, not a full-text sync path"
    );
    assert_eq!(
        capabilities["codeActionProvider"]["codeActionKinds"],
        json!(["quickfix"])
    );
    assert_eq!(
        capabilities["executeCommandProvider"]["commands"],
        json!([
            "languagetool.ignoreWordInWorkspace",
            "languagetool.disableRuleInWorkspace",
            "languagetool.disableCategoryInWorkspace"
        ])
    );
}

#[tokio::test]
async fn did_open_publishes_languagetool_diagnostics() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"]
        .as_array()
        .expect("diagnostics should be an array");

    assert!(!diagnostics.is_empty(), "expected LanguageTool diagnostics");
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic["source"] == "LanguageTool"
            && diagnostic["data"]["replacements"]
                .as_array()
                .is_some_and(|replacements| replacements.iter().any(|value| value == "test"))
    }));
}

#[tokio::test]
async fn code_action_returns_replacement_and_workspace_commands() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostic = params["diagnostics"]
        .as_array()
        .expect("diagnostics should be an array")
        .iter()
        .find(|diagnostic| {
            diagnostic["data"]["replacements"]
                .as_array()
                .is_some_and(|replacements| replacements.iter().any(|value| value == "test"))
        })
        .expect("expected diagnostic with 'test' replacement")
        .clone();

    let actions = ctx
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": uri },
                "range": diagnostic["range"],
                "context": { "diagnostics": [diagnostic] }
            }),
        )
        .await;
    let actions = actions
        .as_array()
        .expect("code action result should be an array");

    assert!(actions.iter().any(|action| {
        action["title"] == "Replace with 'test'"
            && action["edit"]["documentChanges"][0]["textDocument"]["uri"] == uri.as_str()
            && action["edit"]["documentChanges"][0]["textDocument"]["version"] == 1
            && action["edit"]["documentChanges"][0]["edits"][0]["newText"] == "test"
    }));
    assert!(actions.iter().any(|action| {
        action["command"] == "languagetool.ignoreWordInWorkspace"
            && action["arguments"] == json!(["tset"])
    }));
}

#[tokio::test]
async fn malformed_incremental_change_clears_diagnostics() {
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({
        "checkOnOpen": false,
        "checkOnSave": false,
        "checkWhileTyping": true,
    })));
    ctx.initialize().await;
    let uri = ctx.doc_uri("emoji.txt");

    ctx.open_document(&uri, "plaintext", "a😀b").await;
    ctx.change_document(
        &uri,
        2,
        json!([{
            "range": {
                "start": { "line": 0, "character": 2 },
                "end":   { "line": 0, "character": 2 }
            },
            "text": "x"
        }]),
    )
    .await;

    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    assert_eq!(params["uri"], uri.as_str());
    assert_eq!(params["version"], json!(2));
    assert_eq!(params["diagnostics"], json!([]));
}

#[tokio::test]
async fn initialize_workspace_root_controls_project_config_location() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;

    let result = ctx
        .request("workspace/executeCommand", ignore_word_params("tset"))
        .await;

    assert_eq!(result, Value::Null);
    assert!(ctx.project_config_path().exists());
}

#[tokio::test]
async fn initialize_without_workspace_folder_disables_relative_project_config() {
    let mut ctx = TestContext::new();
    ctx.initialize_without_workspace_folder().await;

    let error = ctx
        .request_error("workspace/executeCommand", ignore_word_params("tset"))
        .await;

    assert_eq!(error["code"], -32602);
    assert!(!ctx.project_config_path().exists());
}

#[tokio::test]
async fn execute_command_reports_project_config_save_failure() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;
    tokio::fs::create_dir_all(ctx.project_config_path())
        .await
        .expect("directory at config path should be created");

    let error = ctx
        .request_error("workspace/executeCommand", ignore_word_params("tset"))
        .await;

    assert_eq!(error["code"], -32602);
}

#[tokio::test]
async fn check_failure_clears_stale_diagnostics() {
    let server = MockServer::start();
    let _check = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    assert!(!params["diagnostics"].as_array().unwrap().is_empty());

    // No mock answers this language, so the recheck fails.
    ctx.change_settings(json!({ "language": "xx-XX", "checkWhileTyping": false }))
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    assert!(params["diagnostics"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn cached_block_diagnostics_are_republished_without_rechecking() {
    let server = MockServer::start();
    let check = server.mock(|when, then| {
        when.method(POST).path("/v2/check");
        then.status(200)
            .header("content-type", "application/json")
            .body(
                r#"{
                    "matches": [{
                        "message": "Possible issue found.",
                        "offset": 3,
                        "length": 5,
                        "replacements": [],
                        "context": {"text": "dummy", "offset": 3, "length": 5},
                        "sentence": "dummy",
                        "rule": {
                            "id": "TEST_RULE",
                            "description": "Test rule",
                            "issueType": "grammar",
                            "category": {"id": "GRAMMAR", "name": "Grammar"}
                        }
                    }]
                }"#,
            );
    });
    let mut ctx = TestContext::new();
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.rs");

    ctx.open_document(&uri, "rust", "// First are bad.\n\n// Second are bad.\n")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(check.calls(), 2);

    ctx.change_document(
        &uri,
        2,
        json!([{
            "range": {
                "start": { "line": 2, "character": 3 },
                "end":   { "line": 2, "character": 9 }
            },
            "text": "Third!"
        }]),
    )
    .await;
    ctx.save_document(&uri).await;

    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0]["range"]["start"]["line"], json!(0));
    assert_eq!(diagnostics[1]["range"]["start"]["line"], json!(2));
    assert_eq!(check.calls(), 3);
}

#[tokio::test]
async fn execute_ignore_word_command_writes_project_config() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;

    let result = ctx
        .request("workspace/executeCommand", ignore_word_params("tset"))
        .await;

    assert_eq!(result, Value::Null);
    let config = tokio::fs::read_to_string(ctx.project_config_path())
        .await
        .expect("ignore command should write project config");
    let config: Value = serde_json::from_str(&config).expect("project config should be JSON");
    assert_eq!(config["ignored_words"], json!(["tset"]));
}

#[tokio::test]
async fn execute_command_uses_configured_project_config_path() {
    let mut ctx = TestContext::new();
    ctx.initialize_with_options(json!({
        "projectConfigPath": ".idea/languagetool.json"
    }))
    .await;

    let result = ctx
        .request("workspace/executeCommand", ignore_word_params("tset"))
        .await;

    assert_eq!(result, Value::Null);
    assert!(!ctx.project_config_path().exists());
    let config_path = ctx.workspace.path().join(".idea/languagetool.json");
    let config = tokio::fs::read_to_string(config_path)
        .await
        .expect("ignore command should write configured project config");
    let config: Value = serde_json::from_str(&config).expect("project config should be JSON");
    assert_eq!(config["ignored_words"], json!(["tset"]));
}

const NO_MATCHES_RESPONSE: &str = r#"{"matches": []}"#;

/// Opens a document and waits for its first diagnostics.
async fn open_and_wait_for_diagnostics(ctx: &mut TestContext, uri: &Uri) {
    ctx.open_document(uri, "plaintext", "This are a tset.")
        .await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;
}

/// An edit that changes the only block of "This are a tset.", so that the
/// next check can't be answered from the diagnostics cache.
async fn edit_document(ctx: &mut TestContext, uri: &Uri, version: i64) {
    ctx.change_document(
        uri,
        version,
        json!([{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end":   { "line": 0, "character": 0 }
            },
            "text": "x"
        }]),
    )
    .await;
}

#[tokio::test]
async fn dropped_configuration_settings_revert_to_defaults() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({ "language": "de-DE" })));
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");

    open_and_wait_for_diagnostics(&mut ctx, &uri).await;
    assert_eq!((en.calls(), de.calls()), (0, 1));

    // `language` is no longer mentioned, so it falls back to `en-US`
    // instead of keeping the previous value.
    ctx.change_settings(json!({ "debounceMs": 100 })).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!((en.calls(), de.calls()), (1, 1));
}

#[tokio::test]
async fn null_configuration_reverts_to_defaults() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({ "language": "de-DE" })));
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");

    open_and_wait_for_diagnostics(&mut ctx, &uri).await;
    assert_eq!((en.calls(), de.calls()), (0, 1));

    ctx.change_settings(Value::Null).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!((en.calls(), de.calls()), (1, 1));
}

#[tokio::test]
async fn invalid_configuration_keeps_previous_settings() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({ "language": "de-DE" })));
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");
    open_and_wait_for_diagnostics(&mut ctx, &uri).await;

    ctx.change_settings(json!({ "language": "en-US", "checkOnSave": "not a bool" }))
        .await;
    ctx.wait_log_message("keeping the previous ones").await;
    let shown = ctx.wait_shown_message("invalid settings").await;
    assert!(shown.contains("Keeping the previous settings"), "{shown}");

    edit_document(&mut ctx, &uri, 2).await;
    ctx.save_document(&uri).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!((en.calls(), de.calls()), (0, 2));
}

#[tokio::test]
async fn failing_initial_configuration_request_pauses_checks_until_a_later_pull_succeeds() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.fail_configuration = true;
    ctx.initialize_with_options(custom_backend(&server)).await;
    ctx.wait_log_message(
        "paused until valid settings are received; a configuration change retries",
    )
    .await;
    let shown = ctx.wait_shown_message("couldn't get settings").await;
    assert!(shown.contains("a configuration change retries"), "{shown}");
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    settle(&mut ctx, &uri).await;
    assert_eq!(en.calls(), 0);
    assert_eq!(ctx.server_requests_for("workspace/configuration").len(), 1);

    ctx.fail_configuration = false;
    ctx.change_settings(default_settings()).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!(en.calls(), 1);
}

#[tokio::test]
async fn empty_initial_configuration_result_pauses_checks() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.empty_configuration = true;
    ctx.initialize_with_options(custom_backend(&server)).await;
    let shown = ctx.wait_shown_message("couldn't get settings").await;
    assert!(shown.contains("checks are paused"), "{shown}");
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    settle(&mut ctx, &uri).await;

    assert_eq!(en.calls(), 0);
}

#[tokio::test]
async fn null_initial_configuration_opens_the_gate_with_defaults() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(Value::Null);
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");

    open_and_wait_for_diagnostics(&mut ctx, &uri).await;

    assert_eq!(en.calls(), 1);
}

#[tokio::test]
async fn failing_later_configuration_request_is_shown_and_keeps_previous_settings() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({ "language": "de-DE" })));
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");
    open_and_wait_for_diagnostics(&mut ctx, &uri).await;

    ctx.fail_configuration = true;
    ctx.change_settings(default_settings()).await;
    ctx.wait_log_message("keeping the previous ones").await;
    let shown = ctx.wait_shown_message("couldn't get settings").await;
    assert!(shown.contains("Keeping the previous settings"), "{shown}");

    edit_document(&mut ctx, &uri, 2).await;
    ctx.save_document(&uri).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!((en.calls(), de.calls()), (0, 2));
}

#[tokio::test]
async fn invalid_initial_configuration_pauses_checks_until_it_is_fixed() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(
        json!({ "language": "en-US", "checkOnSave": "not a bool" }),
    ));
    ctx.initialize_with_options(custom_backend(&server)).await;
    let shown = ctx.wait_shown_message("invalid settings").await;
    assert!(shown.contains("Checks are paused"), "{shown}");
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    settle(&mut ctx, &uri).await;
    assert_eq!((en.calls(), de.calls()), (0, 0));

    ctx.change_settings(settings_with(json!({ "language": "de-DE" })))
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!(params["diagnostics"], json!([]));
    assert_eq!((en.calls(), de.calls()), (0, 1));
}

#[tokio::test]
async fn checks_stay_paused_while_configuration_is_still_invalid() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(json!({ "checkOnSave": "not a bool" }));
    ctx.initialize_with_options(custom_backend(&server)).await;
    ctx.wait_shown_message("invalid settings").await;
    let uri = ctx.doc_uri("document.txt");
    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;

    ctx.change_settings(json!({ "checkOnSave": "still not a bool" }))
        .await;
    ctx.wait_shown_messages("invalid settings", 2).await;
    settle(&mut ctx, &uri).await;
    assert_eq!(en.calls(), 0);

    // Valid settings that equal the defaults release the checks as well.
    ctx.change_settings(json!({})).await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!(params["diagnostics"].as_array().map(Vec::len), Some(1));
    assert_eq!(en.calls(), 1);
}

#[tokio::test]
async fn failing_repull_after_invalid_initial_configuration_keeps_checks_paused() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(json!({ "checkOnSave": "not a bool" }));
    ctx.initialize_with_options(custom_backend(&server)).await;
    ctx.wait_shown_message("invalid settings").await;
    let uri = ctx.doc_uri("document.txt");
    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;

    ctx.fail_configuration = true;
    ctx.change_settings(default_settings()).await;
    let shown = ctx.wait_shown_message("couldn't get settings").await;
    assert!(shown.contains("checks are paused"), "{shown}");
    settle(&mut ctx, &uri).await;
    assert_eq!(en.calls(), 0);

    ctx.fail_configuration = false;
    ctx.change_settings(json!({})).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!(en.calls(), 1);
    assert_eq!(ctx.shown_messages.len(), 2, "{:?}", ctx.shown_messages);
}

#[tokio::test]
async fn open_check_deferred_while_paused_is_dropped_when_check_on_open_is_disabled() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(json!({ "checkOnSave": "not a bool" }));
    ctx.initialize_with_options(custom_backend(&server)).await;
    ctx.wait_shown_message("invalid settings").await;
    let uri = ctx.doc_uri("document.txt");
    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;

    ctx.change_settings(json!({ "checkOnOpen": false })).await;
    ctx.wait_server_requests("workspace/configuration", 2).await;
    settle(&mut ctx, &uri).await;
    assert_eq!(en.calls(), 0);

    // Saving checks again, which shows that the settings were applied
    // and that the check deferred by the open is gone.
    ctx.save_document(&uri).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;
    assert_eq!(en.calls(), 1);
}

/// Gives the server time to act on what it was sent before the caller
/// asserts that nothing happened. Messages are processed in order, so
/// whatever the server sent while handling earlier ones is read by the
/// second round trip.
async fn settle(ctx: &mut TestContext, uri: &Uri) {
    request_code_actions(ctx, uri).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    request_code_actions(ctx, uri).await;
}

async fn request_code_actions(ctx: &mut TestContext, uri: &Uri) -> Value {
    ctx.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end":   { "line": 0, "character": 0 }
            },
            "context": { "diagnostics": [] }
        }),
    )
    .await
}

#[tokio::test]
async fn unanswered_configuration_request_pauses_checks_until_a_later_pull_succeeds() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::with_client_request_timeout(Duration::from_millis(200));
    ctx.hold_configuration = true;
    ctx.initialize_with_options(custom_backend(&server)).await;
    let shown = ctx.wait_shown_message("didn't answer").await;
    assert!(shown.contains("checks are paused"), "{shown}");
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    settle(&mut ctx, &uri).await;
    assert_eq!(en.calls(), 0);
    assert_eq!(ctx.server_requests_for("workspace/configuration").len(), 1);

    // The held reply to the first request is left unsent: the server has
    // given up on it.
    ctx.hold_configuration = false;
    ctx.change_settings(default_settings()).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!(en.calls(), 1);
}

#[tokio::test]
async fn configuration_change_bursts_are_merged_into_one_pull() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.hold_configuration = true;
    ctx.initialize_with_options(custom_backend(&server)).await;
    ctx.wait_server_requests("workspace/configuration", 1).await;

    ctx.set_settings(settings_with(json!({ "language": "de-DE" })));
    for _ in 0..5 {
        ctx.notify_configuration_changed().await;
    }
    let uri = ctx.doc_uri("document.txt");
    settle(&mut ctx, &uri).await;
    assert_eq!(ctx.server_requests_for("workspace/configuration").len(), 1);

    ctx.release_configuration_replies().await;
    ctx.wait_server_requests("workspace/configuration", 2).await;
    settle(&mut ctx, &uri).await;
    assert_eq!(
        ctx.server_requests_for("workspace/configuration").len(),
        2,
        "the burst should cause a single follow-up pull"
    );

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    assert_eq!(params["diagnostics"], json!([]));
    assert_eq!((en.calls(), de.calls()), (0, 1));
}

#[tokio::test]
async fn repeated_initialized_does_not_start_another_refresher() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;
    ctx.wait_server_requests("workspace/configuration", 1).await;

    ctx.notify("initialized", json!({})).await;
    ctx.wait_log_message("Ignoring repeated `initialized`")
        .await;
    let uri = ctx.doc_uri("document.txt");
    settle(&mut ctx, &uri).await;

    assert_eq!(ctx.server_requests_for("workspace/configuration").len(), 1);
    assert_eq!(
        ctx.server_requests_for("client/registerCapability").len(),
        1
    );
}

/// `backend` and `projectConfigPath` come from `initializationOptions`
/// only: neither an empty `didChangeConfiguration` nor settings that
/// happen to contain those keys may change them.
async fn init_options_survive_configuration_changes(mut ctx: TestContext) {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut init_options = custom_backend(&server);
    merge_json(
        &mut init_options,
        json!({ "projectConfigPath": ".idea/languagetool.json" }),
    );
    ctx.initialize_with_options(init_options).await;
    let uri = ctx.doc_uri("document.txt");
    open_and_wait_for_diagnostics(&mut ctx, &uri).await;
    assert_eq!((en.calls(), de.calls()), (1, 0));

    ctx.push_settings(json!({})).await;
    if ctx.supports_configuration {
        ctx.wait_server_requests("workspace/configuration", 2).await;
    }

    ctx.change_settings(settings_with(json!({
        "language": "de-DE",
        "backend": { "type": "custom", "url": "http://127.0.0.1:1" },
        "projectConfigPath": ".other/languagetool.json"
    })))
    .await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;
    assert_eq!(
        (en.calls(), de.calls()),
        (1, 1),
        "the recheck should still reach the backend from `initializationOptions`"
    );

    ctx.request("workspace/executeCommand", ignore_word_params("tset"))
        .await;
    assert!(
        ctx.workspace
            .path()
            .join(".idea/languagetool.json")
            .exists()
    );
    assert!(
        !ctx.workspace
            .path()
            .join(".other/languagetool.json")
            .exists()
    );
    assert!(!ctx.project_config_path().exists());
}

#[tokio::test]
async fn init_options_survive_pulled_configuration_changes() {
    init_options_survive_configuration_changes(TestContext::new()).await;
}

#[tokio::test]
async fn init_options_survive_pushed_configuration_changes() {
    init_options_survive_configuration_changes(TestContext::new_push_only()).await;
}

#[tokio::test]
async fn initial_settings_are_applied_before_the_first_check() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.set_settings(settings_with(json!({ "language": "de-DE" })));
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!(params["diagnostics"], json!([]));
    assert_eq!((en.calls(), de.calls()), (0, 1));
}

#[tokio::test]
async fn did_change_configuration_repulls_settings() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");
    open_and_wait_for_diagnostics(&mut ctx, &uri).await;
    assert_eq!((en.calls(), de.calls()), (1, 0));

    ctx.set_settings(settings_with(json!({ "language": "de-DE" })));
    // A pull client's payload is ignored, whatever it says.
    ctx.push_settings(json!({ "languagetool": { "language": "xx-XX" } }))
        .await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!((en.calls(), de.calls()), (1, 1));
    assert_eq!(ctx.server_requests_for("workspace/configuration").len(), 2);
}

#[tokio::test]
async fn push_only_client_receives_settings_in_did_change_configuration() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new_push_only();
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");
    open_and_wait_for_diagnostics(&mut ctx, &uri).await;
    assert_eq!((en.calls(), de.calls()), (1, 0));

    ctx.push_settings(json!({ "languagetool": settings_with(json!({ "language": "de-DE" })) }))
        .await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;
    assert_eq!((en.calls(), de.calls()), (1, 1));

    // Neither of these carries settings, so `de-DE` stays.
    ctx.push_settings(json!({})).await;
    ctx.push_settings(json!({ "languagetool": null })).await;
    edit_document(&mut ctx, &uri, 2).await;
    ctx.save_document(&uri).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;

    assert_eq!((en.calls(), de.calls()), (1, 2));
    assert!(
        ctx.server_requests_for("workspace/configuration")
            .is_empty()
    );
}

#[tokio::test]
async fn invalid_pushed_settings_are_shown_and_ignored() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let mut ctx = TestContext::new_push_only();
    ctx.initialize_with_options(custom_backend(&server)).await;
    let uri = ctx.doc_uri("document.txt");
    open_and_wait_for_diagnostics(&mut ctx, &uri).await;

    ctx.change_settings(json!({ "checkOnSave": "not a bool" }))
        .await;
    let shown = ctx.wait_shown_message("invalid settings").await;
    assert!(shown.contains("Keeping the previous settings"), "{shown}");

    edit_document(&mut ctx, &uri, 2).await;
    ctx.save_document(&uri).await;
    ctx.wait_notification("textDocument/publishDiagnostics")
        .await;
    assert_eq!(en.calls(), 2);
}

#[tokio::test]
async fn settings_keys_in_initialization_options_are_ignored() {
    let server = MockServer::start();
    let en = mock_check(&server, "en-US", TSET_MATCH_RESPONSE);
    let de = mock_check(&server, "de-DE", NO_MATCHES_RESPONSE);
    let mut ctx = TestContext::new();
    let mut init_options = custom_backend(&server);
    merge_json(
        &mut init_options,
        json!({ "language": "de-DE", "checkOnOpen": false }),
    );
    ctx.initialize_with_options(init_options).await;
    let uri = ctx.doc_uri("document.txt");

    open_and_wait_for_diagnostics(&mut ctx, &uri).await;

    assert_eq!((en.calls(), de.calls()), (1, 0));
}

#[tokio::test]
async fn configuration_changes_are_registered_before_the_first_pull() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;

    ctx.wait_server_requests("workspace/configuration", 1).await;

    let methods: Vec<_> = ctx
        .server_requests
        .iter()
        .map(|request| request["method"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        methods,
        ["client/registerCapability", "workspace/configuration"]
    );
    let registration = &ctx.server_requests[0]["params"]["registrations"][0];
    assert_eq!(registration["id"], "languagetool-config");
    assert_eq!(registration["method"], "workspace/didChangeConfiguration");
}

#[tokio::test]
async fn push_only_client_with_dynamic_registration_is_registered_without_pulling() {
    let mut ctx = TestContext::new_push_only_with_dynamic_registration();
    ctx.initialize().await;

    ctx.wait_server_requests("client/registerCapability", 1)
        .await;
    let uri = ctx.doc_uri("document.txt");
    settle(&mut ctx, &uri).await;

    assert_eq!(
        ctx.server_requests_for("client/registerCapability").len(),
        1
    );
    assert!(
        ctx.server_requests_for("workspace/configuration")
            .is_empty()
    );
}

#[tokio::test]
async fn configuration_changes_are_not_registered_without_dynamic_registration() {
    let mut ctx = TestContext {
        supports_dynamic_registration: false,
        ..TestContext::new()
    };
    ctx.initialize().await;

    ctx.wait_server_requests("workspace/configuration", 1).await;

    assert!(
        ctx.server_requests_for("client/registerCapability")
            .is_empty()
    );
}

#[tokio::test]
async fn existing_project_config_is_loaded_on_initialize() {
    let mut ctx = TestContext::new();
    let config_path = ctx.workspace.path().join(".idea/languagetool.json");
    tokio::fs::create_dir_all(config_path.parent().unwrap())
        .await
        .expect("project config directory should be created");
    tokio::fs::write(
        &config_path,
        serde_json::to_string_pretty(&json!({ "ignored_words": ["tset"] })).unwrap(),
    )
    .await
    .expect("project config should be written");

    ctx.initialize_with_options(json!({
        "projectConfigPath": ".idea/languagetool.json"
    }))
    .await;
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"]
        .as_array()
        .expect("diagnostics should be an array");

    assert!(diagnostics.iter().all(|diagnostic| {
        diagnostic["data"]["matchedText"] != "tset"
            && diagnostic["data"]["replacements"]
                .as_array()
                .is_none_or(|replacements| replacements.iter().all(|value| value != "test"))
    }));
}

#[tokio::test]
async fn hand_edited_project_config_is_picked_up_by_watcher() {
    let mut ctx = TestContext::new();
    // Pre-create the project config directory so the watcher is armed
    // against it directly from `initialize`, rather than falling back to
    // watching an ancestor because `.zed/` doesn't exist yet.
    tokio::fs::create_dir_all(ctx.project_config_path().parent().unwrap())
        .await
        .expect("project config directory should be created");
    ctx.initialize().await;
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"]
        .as_array()
        .expect("diagnostics should be an array");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic["data"]["matchedText"] == "tset"),
        "expected an initial diagnostic for 'tset': {diagnostics:?}"
    );

    // A hand edit (or another editor window's own commands) writes the
    // project config directly, bypassing `workspace/executeCommand`
    // entirely.
    tokio::fs::write(
        ctx.project_config_path(),
        serde_json::to_string_pretty(&json!({ "ignored_words": ["tset"] })).unwrap(),
    )
    .await
    .expect("hand-edited project config should be saved");

    // Nothing in this test ever told the running server about that write;
    // the project config file watcher notices it, reloads, and triggers
    // this recheck on its own.
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"]
        .as_array()
        .expect("diagnostics should be an array");
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic["data"]["matchedText"] != "tset"),
        "expected the 'tset' diagnostic to be gone after the watcher picked up the hand-edited \
         project config: {diagnostics:?}"
    );
}

#[tokio::test]
async fn ignore_word_command_takes_effect_via_project_config_watcher() {
    let mut ctx = TestContext::new();
    ctx.initialize().await;
    let uri = ctx.doc_uri("document.txt");

    ctx.open_document(&uri, "plaintext", "This are a tset.")
        .await;
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"]
        .as_array()
        .expect("diagnostics should be an array");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic["data"]["matchedText"] == "tset"),
        "expected an initial diagnostic for 'tset': {diagnostics:?}"
    );

    let result = ctx
        .request("workspace/executeCommand", ignore_word_params("tset"))
        .await;
    assert_eq!(result, Value::Null);

    // `executeCommand` only wrote the ignored word to disk (already
    // covered by `execute_ignore_word_command_writes_project_config`);
    // there's no direct call path from there to a recheck. This
    // notification only arrives because the project config file watcher
    // noticed that write and triggered it.
    let params = ctx
        .wait_notification("textDocument/publishDiagnostics")
        .await;
    let diagnostics = params["diagnostics"]
        .as_array()
        .expect("diagnostics should be an array");
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic["data"]["matchedText"] != "tset"),
        "expected the 'tset' diagnostic to be gone after ignoring it via \
         `workspace/executeCommand`: {diagnostics:?}"
    );
}
