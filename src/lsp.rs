use std::collections::HashMap;
use std::time::{Duration, Instant};

use openidea_plugin::host::{self, Child, Chunk, Command, Task};
use openidea_plugin::providers::{Document, InlineSuggestion};
use openidea_plugin::{Error, LogLevel, Position, Range};
use serde_json::{json, Value};

const SERVER_BINARY: &str = "copilot-language-server";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthStatus {
    SignedIn { user: Option<String> },
    NotSignedIn,
    NotAuthorized { user: Option<String> },
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SignInPrompt {
    AlreadySignedIn {
        user: Option<String>,
    },
    DeviceFlow {
        user_code: String,
        verification_uri: String,
        finish_command: Option<Value>,
    },
}

pub trait Transport {
    fn write(&mut self, text: &str) -> Result<(), Error>;
    fn poll(&mut self, max_bytes: u32) -> Result<Chunk, Error>;
    fn wait(&mut self, timeout_ms: u32) -> Result<Chunk, Error>;
    fn kill(&mut self) -> Result<(), Error>;
}

pub struct HostTransport(Child);

impl Transport for HostTransport {
    fn write(&mut self, text: &str) -> Result<(), Error> {
        self.0.write(text)
    }

    fn poll(&mut self, max_bytes: u32) -> Result<Chunk, Error> {
        self.0.poll(max_bytes)
    }

    fn wait(&mut self, timeout_ms: u32) -> Result<Chunk, Error> {
        self.0.wait(timeout_ms)
    }

    fn kill(&mut self) -> Result<(), Error> {
        self.0.kill()
    }
}

pub struct CopilotServer<T: Transport = HostTransport> {
    transport: T,
    next_id: i64,
    read_buf: Vec<u8>,
    open_docs: HashMap<String, i64>,
    pending_cancel_id: Option<i64>,
}

impl CopilotServer<HostTransport> {
    pub fn start() -> Result<Self, Error> {
        host::log(LogLevel::Info, "[copilot] starting copilot-language-server --stdio");
        let cmd = Command::new(SERVER_BINARY).arg("--stdio");
        let child = host::start(&cmd, None)?;
        Self::from_transport(HostTransport(child))
    }
}

impl<T: Transport> CopilotServer<T> {
    pub fn from_transport(transport: T) -> Result<Self, Error> {
        let mut server = Self {
            transport,
            next_id: 1,
            read_buf: Vec::with_capacity(8192),
            open_docs: HashMap::new(),
            pending_cancel_id: None,
        };
        server.initialize()?;
        host::log(LogLevel::Info, "[copilot] copilot-language-server initialized");
        Ok(server)
    }

    pub fn shutdown(mut self) {
        let _ = self.send_notification("exit", json!({}));
        let _ = self.transport.kill();
    }

    fn initialize(&mut self) -> Result<(), Error> {
        let params = json!({
            "processId": Value::Null,
            "clientInfo": {
                "name": "OpenIDEA",
                "version": "0.1.59"
            },
            "rootUri": Value::Null,
            "capabilities": {
                "textDocument": {
                    "inlineCompletion": {
                        "dynamicRegistration": false
                    }
                },
                "workspace": {
                    "workspaceFolders": false
                }
            },
            "initializationOptions": {
                "editorInfo": {
                    "name": "OpenIDEA",
                    "version": "0.1.59"
                },
                "editorPluginInfo": {
                    "name": "openidea-copilot",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        });

        let _ = self.request("initialize", params, Duration::from_millis(4000), None)?;
        self.send_notification("initialized", json!({}))?;
        self.send_notification("workspace/didChangeConfiguration", json!({ "settings": {} }))?;
        Ok(())
    }

    pub fn check_status(
        &mut self,
        local_only: bool,
        task: Option<&Task>,
    ) -> Result<AuthStatus, Error> {
        let timeout = if local_only {
            Duration::from_millis(2000)
        } else {
            Duration::from_secs(15)
        };
        let res = self.request(
            "checkStatus",
            json!({ "localChecksOnly": local_only }),
            timeout,
            task,
        )?;
        Ok(parse_auth_status(&res))
    }

    pub fn sign_in(&mut self, task: Option<&Task>) -> Result<SignInPrompt, Error> {
        let res = self.request("signIn", json!({}), Duration::from_secs(15), task)?;
        let status = res.get("status").and_then(Value::as_str).unwrap_or("");
        if status.eq_ignore_ascii_case("OK")
            || status.eq_ignore_ascii_case("AlreadySignedIn")
            || status.eq_ignore_ascii_case("MaybeOk")
        {
            let user = res.get("user").and_then(Value::as_str).map(ToOwned::to_owned);
            return Ok(SignInPrompt::AlreadySignedIn { user });
        }

        let user_code = res
            .get("userCode")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Failed(format!("unexpected signIn response: {res}")))?
            .to_owned();
        let verification_uri = res
            .get("verificationUri")
            .and_then(Value::as_str)
            .unwrap_or("https://github.com/login/device")
            .to_owned();
        let finish_command = res.get("command").cloned();

        Ok(SignInPrompt::DeviceFlow {
            user_code,
            verification_uri,
            finish_command,
        })
    }

    pub fn finish_sign_in(
        &mut self,
        user_code: &str,
        finish_command: Option<&Value>,
        task: Option<&Task>,
    ) -> Result<AuthStatus, Error> {
        if let Some(cmd) = finish_command {
            if let Some(command_name) = cmd.get("command").and_then(Value::as_str) {
                let arguments = cmd
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let _ = self.request(
                    "workspace/executeCommand",
                    json!({
                        "command": command_name,
                        "arguments": arguments
                    }),
                    Duration::from_secs(120),
                    task,
                )?;
                return self.check_status(false, task);
            }
        }

        let res = self.request(
            "signInConfirm",
            json!({ "userCode": user_code }),
            Duration::from_secs(120),
            task,
        )?;
        Ok(parse_auth_status(&res))
    }

    pub fn sign_out(&mut self, task: Option<&Task>) -> Result<(), Error> {
        let _ = self.request("signOut", json!({}), Duration::from_secs(10), task)?;
        Ok(())
    }

    pub fn sync_document(&mut self, doc: &Document) -> Result<String, Error> {
        let uri = path_to_file_uri(&doc.path);
        let version = doc.version as i64;
        match self.open_docs.get(&uri).copied() {
            None => {
                self.send_notification(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "languageId": map_language_id(&doc.language),
                            "version": version,
                            "text": doc.text
                        }
                    }),
                )?;
                self.open_docs.insert(uri.clone(), version);
            }
            Some(prev) if prev != version => {
                self.send_notification(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "version": version
                        },
                        "contentChanges": [{ "text": doc.text }]
                    }),
                )?;
                self.open_docs.insert(uri.clone(), version);
            }
            Some(_) => {}
        }
        Ok(uri)
    }

    pub fn close_document(&mut self, path: &str) {
        let uri = path_to_file_uri(path);
        if self.open_docs.remove(&uri).is_some() {
            let _ = self.send_notification(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            );
        }
    }

    pub fn inline_completion(
        &mut self,
        doc: &Document,
        at: Position,
    ) -> Result<Option<InlineSuggestion>, Error> {
        let uri = self.sync_document(doc)?;
        let params = json!({
            "textDocument": {
                "uri": uri,
                "version": doc.version as i64
            },
            "position": {
                "line": at.line,
                "character": at.character
            },
            "context": {
                "triggerKind": 2
            },
            "formattingOptions": {
                "tabSize": 4,
                "insertSpaces": true
            }
        });

        let result = self.request(
            "textDocument/inlineCompletion",
            params,
            Duration::from_millis(4200),
            None,
        )?;
        Ok(parse_inline_completion(&result))
    }

    fn send_notification(&mut self, method: &str, params: Value) -> Result<(), Error> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        self.write_message(&msg)
    }

    fn send_response(&mut self, id: &Value, result: Value) -> Result<(), Error> {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        });
        self.write_message(&msg)
    }

    fn write_message(&mut self, msg: &Value) -> Result<(), Error> {
        let payload = serde_json::to_string(msg)
            .map_err(|e| Error::Failed(format!("serialize json-rpc: {e}")))?;
        let frame = format!("Content-Length: {}\r\n\r\n{}", payload.len(), payload);
        if let Err(e) = self.transport.write(&frame) {
            if let Ok(chunk) = self.transport.poll(65536) {
                host::log(
                    LogLevel::Warn,
                    &format!(
                        "[copilot] write failed ({e}); status={:?} stderr={:?}",
                        chunk.status,
                        chunk.stderr.trim()
                    ),
                );
            }
            return Err(e);
        }
        Ok(())
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        task: Option<&Task>,
    ) -> Result<Value, Error> {
        // Cancel any previously abandoned request now that we are in a fresh, non-cancelled call.
        if let Some(old_id) = self.pending_cancel_id.take() {
            let _ = self.send_notification("$/cancelRequest", json!({ "id": old_id }));
        }

        let id = self.next_id;
        self.next_id += 1;

        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.write_message(&msg)?;

        let deadline = Instant::now() + timeout;
        let started = Instant::now();
        let mut last_report = Instant::now();
        let mut seen_msgs: Vec<String> = Vec::new();

        loop {
            while let Some(incoming) = try_pop_message(&mut self.read_buf)? {
                if let Some(resp_id) = incoming.get("id") {
                    if incoming.get("method").is_some() {
                        self.handle_server_request(resp_id, &incoming);
                        continue;
                    }
                    if resp_id.as_i64() == Some(id) {
                        if let Some(err) = incoming.get("error") {
                            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                            let message = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown LSP error");
                            return Err(Error::Failed(format!("LSP error ({code}): {message}")));
                        }
                        return Ok(incoming.get("result").cloned().unwrap_or(Value::Null));
                    }
                    seen_msgs.push(format!("resp#{resp_id}"));
                } else if let Some(m) = incoming.get("method").and_then(Value::as_str) {
                    if seen_msgs.len() < 8 {
                        seen_msgs.push(m.to_owned());
                    }
                }
            }

            if let Some(t) = task {
                if t.is_cancelled() {
                    self.pending_cancel_id = Some(id);
                    return Err(Error::Cancelled);
                }
                if last_report.elapsed() >= Duration::from_secs(1) {
                    t.report(0, None, Some(&format!("Copilot: waiting for {method}...")));
                    last_report = Instant::now();
                }
            }

            let now = Instant::now();
            if now >= deadline {
                self.pending_cancel_id = Some(id);
                return Err(Error::Failed(format!(
                    "LSP request `{method}` timed out after {}ms (buf={}B, seen={:?})",
                    started.elapsed().as_millis(),
                    self.read_buf.len(),
                    seen_msgs
                )));
            }

            // Try non-blocking read first so buffered bytes don't sleep unnecessarily.
            let chunk = match self.transport.poll(65536) {
                Ok(c) if !c.stdout.is_empty() || !c.stderr.is_empty() || c.status.is_some() => c,
                Ok(_) => {
                    let remaining_ms = (deadline - now).as_millis().min(10) as u32;
                    match self.transport.wait(remaining_ms.max(1)) {
                        Ok(c) => c,
                        Err(Error::Cancelled) => {
                            // Never write to child stdin after cancellation: OpenIDEA's host
                            // kills the child process if write_process sees a cancelled token.
                            self.pending_cancel_id = Some(id);
                            return Err(Error::Cancelled);
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(Error::Cancelled) => {
                    self.pending_cancel_id = Some(id);
                    return Err(Error::Cancelled);
                }
                Err(e) => return Err(e),
            };

            if !chunk.stderr.is_empty() {
                host::log(
                    LogLevel::Debug,
                    &format!("[copilot-lsp stderr] {}", chunk.stderr.trim()),
                );
            }
            if !chunk.stdout.is_empty() {
                self.read_buf.extend_from_slice(chunk.stdout.as_bytes());
            }
            if let Some(code) = chunk.status {
                // Drain any final complete messages before reporting exit.
                while let Some(incoming) = try_pop_message(&mut self.read_buf)? {
                    if let Some(resp_id) = incoming.get("id") {
                        if incoming.get("method").is_none() && resp_id.as_i64() == Some(id) {
                            if let Some(err) = incoming.get("error") {
                                let err_code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                                let message = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown LSP error");
                                return Err(Error::Failed(format!(
                                    "LSP error ({err_code}): {message}"
                                )));
                            }
                            return Ok(incoming.get("result").cloned().unwrap_or(Value::Null));
                        }
                    }
                }
                return Err(Error::Failed(format!(
                    "copilot-language-server exited with status {code}"
                )));
            }
        }
    }

    fn handle_server_request(&mut self, id: &Value, msg: &Value) {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let reply = match method {
            "workspace/configuration" => {
                let count = msg
                    .get("params")
                    .and_then(|p| p.get("items"))
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(1);
                Value::Array(vec![json!({}); count])
            }
            "window/showDocument" => json!({ "success": false }),
            _ => Value::Null,
        };
        let _ = self.send_response(id, reply);
    }
}

pub fn try_pop_message(buf: &mut Vec<u8>) -> Result<Option<Value>, Error> {
    let Some(header_end) = find_header_end(buf) else {
        return Ok(None);
    };
    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|e| Error::Failed(format!("invalid LSP header utf-8: {e}")))?;

    let mut content_length: Option<usize> = None;
    for line in header_str.split("\r\n") {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Content-Length") {
                content_length = v.trim().parse::<usize>().ok();
            }
        }
    }

    let len = content_length.ok_or_else(|| Error::Failed("missing Content-Length header".into()))?;
    let body_start = header_end + 4;
    let total_len = body_start
        .checked_add(len)
        .ok_or_else(|| Error::Failed("Content-Length overflow".into()))?;
    if buf.len() < total_len {
        return Ok(None);
    }

    let body = &buf[body_start..total_len];
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| Error::Failed(format!("invalid LSP JSON body: {e}")))?;
    buf.drain(..total_len);
    Ok(Some(value))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub fn parse_auth_status(val: &Value) -> AuthStatus {
    let status = val.get("status").and_then(Value::as_str).unwrap_or("Unknown");
    let user = val.get("user").and_then(Value::as_str).map(ToOwned::to_owned);
    match status {
        "OK" | "MaybeOk" | "AlreadySignedIn" => AuthStatus::SignedIn { user },
        "NotSignedIn" => AuthStatus::NotSignedIn,
        "NotAuthorized" => AuthStatus::NotAuthorized { user },
        other => AuthStatus::Unknown(other.to_owned()),
    }
}

pub fn parse_inline_completion(val: &Value) -> Option<InlineSuggestion> {
    let items = if let Some(arr) = val.as_array() {
        arr
    } else if let Some(arr) = val.get("items").and_then(Value::as_array) {
        arr
    } else {
        return None;
    };

    for item in items {
        let insert_text = match item.get("insertText") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(obj)) => obj.get("value").and_then(Value::as_str)?.to_owned(),
            _ => continue,
        };
        if insert_text.is_empty() {
            continue;
        }
        let replace = item.get("range").and_then(parse_range);
        return Some(InlineSuggestion {
            insert_text,
            replace,
        });
    }
    None
}

fn parse_range(val: &Value) -> Option<Range> {
    let start = val.get("start")?;
    let end = val.get("end")?;
    Some(Range::new(
        Position::new(
            start.get("line")?.as_u64()? as u32,
            start.get("character")?.as_u64()? as u32,
        ),
        Position::new(
            end.get("line")?.as_u64()? as u32,
            end.get("character")?.as_u64()? as u32,
        ),
    ))
}

pub fn path_to_file_uri(path: &str) -> String {
    if path.starts_with("file://") {
        return path.to_owned();
    }
    let mut out = String::from("file://");
    if !path.starts_with('/') {
        out.push('/');
    }
    for b in path.as_bytes() {
        match *b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'/'
            | b':' => out.push(*b as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

pub(crate) fn map_language_id(lang: &str) -> &str {
    match lang.to_ascii_lowercase().as_str() {
        "js" => "javascript",
        "ts" => "typescript",
        "py" => "python",
        "rs" => "rust",
        "sh" | "zsh" | "bash" => "shellscript",
        "yml" => "yaml",
        "md" => "markdown",
        _ => lang,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    pub(crate) fn frame(msg: &Value) -> String {
        let s = serde_json::to_string(msg).unwrap();
        format!("Content-Length: {}\r\n\r\n{}", s.len(), s)
    }

    pub(crate) struct MockTransportState {
        pub written: Vec<Value>,
        pub write_buf: Vec<u8>,
        pub chunks: VecDeque<Result<Chunk, Error>>,
        pub wait_results: VecDeque<Result<Chunk, Error>>,
        pub fail_write: Option<Error>,
        pub killed: bool,
        pub auto_reply: Option<Box<dyn FnMut(&Value, &mut VecDeque<Result<Chunk, Error>>)>>,
    }

    impl Default for MockTransportState {
        fn default() -> Self {
            Self {
                written: Vec::new(),
                write_buf: Vec::new(),
                chunks: VecDeque::new(),
                wait_results: VecDeque::new(),
                fail_write: None,
                killed: false,
                auto_reply: None,
            }
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct MockTransport {
        pub state: Rc<RefCell<MockTransportState>>,
    }

    impl MockTransport {
        pub fn with_auto_reply(
            handler: impl FnMut(&Value, &mut VecDeque<Result<Chunk, Error>>) + 'static,
        ) -> Self {
            let t = Self::default();
            t.state.borrow_mut().auto_reply = Some(Box::new(handler));
            t
        }

        pub fn written_methods(&self) -> Vec<String> {
            self.state
                .borrow()
                .written
                .iter()
                .filter_map(|v| v.get("method").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        }
    }

    impl Transport for MockTransport {
        fn write(&mut self, text: &str) -> Result<(), Error> {
            let mut st = self.state.borrow_mut();
            if let Some(err) = st.fail_write.take() {
                return Err(err);
            }
            st.write_buf.extend_from_slice(text.as_bytes());
            while let Some(msg) = try_pop_message(&mut st.write_buf)? {
                st.written.push(msg.clone());
                let mut reply_fn = st.auto_reply.take();
                if let Some(ref mut f) = reply_fn {
                    f(&msg, &mut st.chunks);
                }
                st.auto_reply = reply_fn;
            }
            Ok(())
        }

        fn poll(&mut self, _max_bytes: u32) -> Result<Chunk, Error> {
            let mut st = self.state.borrow_mut();
            match st.chunks.pop_front() {
                Some(res) => res,
                None => Ok(Chunk::default()),
            }
        }

        fn wait(&mut self, _timeout_ms: u32) -> Result<Chunk, Error> {
            let mut st = self.state.borrow_mut();
            if let Some(res) = st.wait_results.pop_front() {
                return res;
            }
            match st.chunks.pop_front() {
                Some(res) => res,
                None => Ok(Chunk::default()),
            }
        }

        fn kill(&mut self) -> Result<(), Error> {
            self.state.borrow_mut().killed = true;
            Ok(())
        }
    }

    fn standard_transport() -> MockTransport {
        MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "initialize" => json!({ "capabilities": { "inlineCompletionProvider": true } }),
                "checkStatus" => json!({ "status": "OK", "user": "jacky" }),
                "signIn" => json!({ "status": "AlreadySignedIn", "user": "jacky" }),
                "signOut" => json!({}),
                "textDocument/inlineCompletion" => json!({
                    "items": [{
                        "insertText": "return a + b",
                        "range": {
                            "start": { "line": 3, "character": 4 },
                            "end": { "line": 3, "character": 11 }
                        }
                    }]
                }),
                _ => json!(null),
            };
            out.push_back(Ok(Chunk {
                stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                stderr: String::new(),
                status: None,
            }));
        })
    }

    #[test]
    fn parses_chunked_and_coalesced_jsonrpc_frames() {
        let body1 = r#"{"jsonrpc":"2.0","id":1,"result":{"status":"OK"}}"#;
        let body2 = r#"{"jsonrpc":"2.0","method":"window/logMessage","params":{}}"#;
        let raw = format!(
            "Content-Length: {}\r\n\r\n{}content-length: {}\r\n\r\n{}",
            body1.len(),
            body1,
            body2.len(),
            body2
        );

        let mut buf = raw.as_bytes()[..20].to_vec();
        assert!(try_pop_message(&mut buf).unwrap().is_none());

        buf.extend_from_slice(&raw.as_bytes()[20..]);
        let msg1 = try_pop_message(&mut buf).unwrap().unwrap();
        assert_eq!(msg1["id"], 1);
        assert_eq!(msg1["result"]["status"], "OK");

        let msg2 = try_pop_message(&mut buf).unwrap().unwrap();
        assert_eq!(msg2["method"], "window/logMessage");
        assert!(buf.is_empty());
    }

    #[test]
    fn rejects_invalid_lsp_frames() {
        let mut missing_len = b"X-Other: 1\r\n\r\n{}".to_vec();
        assert!(try_pop_message(&mut missing_len).is_err());

        let mut bad_json = b"Content-Length: 3\r\n\r\n{{{".to_vec();
        assert!(try_pop_message(&mut bad_json).is_err());

        let mut overflow = format!("Content-Length: {}\r\n\r\n", usize::MAX).into_bytes();
        assert!(try_pop_message(&mut overflow).is_err());
    }

    #[test]
    fn parses_inline_completion_variants() {
        let with_range = json!({
            "items": [
                { "insertText": "" },
                {
                    "insertText": "println!(\"hello\");",
                    "range": {
                        "start": { "line": 3, "character": 4 },
                        "end": { "line": 3, "character": 8 }
                    }
                }
            ]
        });
        let suggestion = parse_inline_completion(&with_range).unwrap();
        assert_eq!(suggestion.insert_text, "println!(\"hello\");");
        assert_eq!(
            suggestion.replace,
            Some(Range::new(Position::new(3, 4), Position::new(3, 8)))
        );

        let array_form = json!([
            { "insertText": { "value": "foo()" } }
        ]);
        let s2 = parse_inline_completion(&array_form).unwrap();
        assert_eq!(s2.insert_text, "foo()");
        assert_eq!(s2.replace, None);

        assert!(parse_inline_completion(&json!({ "items": [] })).is_none());
        assert!(parse_inline_completion(&json!(null)).is_none());
    }

    #[test]
    fn parses_all_auth_statuses() {
        assert_eq!(
            parse_auth_status(&json!({"status": "OK", "user": "alice"})),
            AuthStatus::SignedIn { user: Some("alice".into()) }
        );
        assert_eq!(
            parse_auth_status(&json!({"status": "MaybeOk"})),
            AuthStatus::SignedIn { user: None }
        );
        assert_eq!(
            parse_auth_status(&json!({"status": "NotSignedIn"})),
            AuthStatus::NotSignedIn
        );
        assert_eq!(
            parse_auth_status(&json!({"status": "NotAuthorized", "user": "bob"})),
            AuthStatus::NotAuthorized { user: Some("bob".into()) }
        );
        assert_eq!(
            parse_auth_status(&json!({"status": "Weird"})),
            AuthStatus::Unknown("Weird".into())
        );
    }

    #[test]
    fn encodes_file_uris_and_maps_languages() {
        assert_eq!(
            path_to_file_uri("/Users/jacky/my project/app.php"),
            "file:///Users/jacky/my%20project/app.php"
        );
        assert_eq!(path_to_file_uri("file:///already"), "file:///already");
        assert_eq!(path_to_file_uri("relative/a.go"), "file:///relative/a.go");

        assert_eq!(map_language_id("js"), "javascript");
        assert_eq!(map_language_id("TS"), "typescript");
        assert_eq!(map_language_id("py"), "python");
        assert_eq!(map_language_id("rs"), "rust");
        assert_eq!(map_language_id("zsh"), "shellscript");
        assert_eq!(map_language_id("yml"), "yaml");
        assert_eq!(map_language_id("md"), "markdown");
        assert_eq!(map_language_id("go"), "go");
    }

    #[test]
    fn initializes_syncs_documents_and_completes() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = standard_transport();
        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();

        let doc = Document {
            path: "/tmp/main.go".into(),
            language: "go".into(),
            version: 1,
            text: "package main\n".into(),
        };
        let suggestion = server.inline_completion(&doc, Position::new(3, 11)).unwrap().unwrap();
        assert_eq!(suggestion.insert_text, "return a + b");

        // Same version should not resend didOpen/didChange.
        let _ = server.inline_completion(&doc, Position::new(3, 11)).unwrap();

        // Bumped version sends didChange.
        let doc2 = Document { version: 2, text: "package main\nfunc f() {}".into(), ..doc.clone() };
        let _ = server.inline_completion(&doc2, Position::new(1, 5)).unwrap();

        server.close_document("/tmp/main.go");
        // Closing an already closed doc is a no-op.
        server.close_document("/tmp/main.go");

        server.shutdown();
        assert!(transport.state.borrow().killed);

        let methods = transport.written_methods();
        assert_eq!(
            methods,
            vec![
                "initialize",
                "initialized",
                "workspace/didChangeConfiguration",
                "textDocument/didOpen",
                "textDocument/inlineCompletion",
                "textDocument/inlineCompletion",
                "textDocument/didChange",
                "textDocument/inlineCompletion",
                "textDocument/didClose",
                "exit",
            ]
        );
    }

    #[test]
    fn handles_server_requests_and_notifications_while_waiting() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "initialize" {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
                    stderr: String::new(),
                    status: None,
                }));
            } else if method == "checkStatus" {
                // Emit a notification + two server-to-client requests before the actual response.
                out.push_back(Ok(Chunk {
                    stdout: format!(
                        "{}{}{}{}",
                        frame(&json!({"jsonrpc": "2.0", "method": "window/logMessage", "params": {}})),
                        frame(&json!({"jsonrpc": "2.0", "id": 99, "method": "workspace/configuration", "params": {"items": [{}, {}]}})),
                        frame(&json!({"jsonrpc": "2.0", "id": 100, "method": "window/showDocument", "params": {}})),
                        frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"status": "OK", "user": "neo"}})),
                    ),
                    stderr: "debug stderr line".into(),
                    status: None,
                }));
            }
        });

        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();
        let status = server.check_status(false, None).unwrap();
        assert_eq!(status, AuthStatus::SignedIn { user: Some("neo".into()) });

        // Verify server-to-client requests received JSON-RPC responses.
        let written = transport.state.borrow().written.clone();
        let cfg_reply = written.iter().find(|v| v.get("id") == Some(&json!(99))).unwrap();
        assert_eq!(cfg_reply["result"], json!([{}, {}]));
        let doc_reply = written.iter().find(|v| v.get("id") == Some(&json!(100))).unwrap();
        assert_eq!(doc_reply["result"], json!({ "success": false }));
    }

    #[test]
    fn cancellation_defers_cancel_notification_until_next_request() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} })),
                    stderr: String::new(),
                    status: None,
                }));
            } else if msg.get("method").and_then(Value::as_str) == Some("checkStatus") {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": { "status": "OK" } })),
                    stderr: String::new(),
                    status: None,
                }));
            }
        });
        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();

        // Next wait returns Cancelled (simulating user typing while inlineCompletion is in flight).
        transport.state.borrow_mut().wait_results.push_back(Err(Error::Cancelled));
        let doc = Document {
            path: "/tmp/a.rs".into(),
            language: "rs".into(),
            version: 1,
            text: "fn main() {}".into(),
        };
        let err = server.inline_completion(&doc, Position::new(0, 5)).unwrap_err();
        assert_eq!(err, Error::Cancelled);

        // Critically: $/cancelRequest MUST NOT have been written yet during the cancelled call!
        assert!(!transport.written_methods().contains(&"$/cancelRequest".to_owned()));

        // On the next fresh request, $/cancelRequest is flushed first.
        let status = server.check_status(true, None).unwrap();
        assert_eq!(status, AuthStatus::SignedIn { user: None });
        assert!(transport.written_methods().contains(&"$/cancelRequest".to_owned()));
    }

    #[test]
    fn sign_in_device_flow_and_confirm_paths() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "initialize" => json!({}),
                "signIn" => json!({
                    "status": "PromptUserDeviceFlow",
                    "userCode": "ABCD-1234",
                    "verificationUri": "https://github.com/login/device",
                    "command": { "command": "github.copilot.finishDeviceFlow", "arguments": [] }
                }),
                "workspace/executeCommand" => json!({}),
                "checkStatus" => json!({ "status": "OK", "user": "jacky" }),
                "signInConfirm" => json!({ "status": "OK", "user": "legacy" }),
                "signOut" => json!({}),
                _ => json!(null),
            };
            out.push_back(Ok(Chunk {
                stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                stderr: String::new(),
                status: None,
            }));
        });
        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();

        let prompt = server.sign_in(None).unwrap();
        let (code, cmd) = match prompt {
            SignInPrompt::DeviceFlow { user_code, verification_uri, finish_command } => {
                assert_eq!(user_code, "ABCD-1234");
                assert_eq!(verification_uri, "https://github.com/login/device");
                (user_code, finish_command)
            }
            _ => panic!("expected DeviceFlow"),
        };

        // Modern finish path via workspace/executeCommand + checkStatus.
        let st = server.finish_sign_in(&code, cmd.as_ref(), None).unwrap();
        assert_eq!(st, AuthStatus::SignedIn { user: Some("jacky".into()) });

        // Legacy fallback path via signInConfirm.
        let st2 = server.finish_sign_in(&code, None, None).unwrap();
        assert_eq!(st2, AuthStatus::SignedIn { user: Some("legacy".into()) });

        server.sign_out(None).unwrap();
    }

    #[test]
    fn propagates_lsp_error_and_process_exit() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "initialize" {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
                    stderr: String::new(),
                    status: None,
                }));
            } else if method == "signOut" {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "method not found" }
                    })),
                    stderr: String::new(),
                    status: None,
                }));
            } else if method == "checkStatus" {
                out.push_back(Ok(Chunk {
                    stdout: String::new(),
                    stderr: "fatal".into(),
                    status: Some(1),
                }));
            }
        });
        let mut server = CopilotServer::from_transport(transport).unwrap();
        let err = server.sign_out(None).unwrap_err();
        assert!(err.to_string().contains("-32601"));

        let err2 = server.check_status(true, None).unwrap_err();
        assert!(err2.to_string().contains("exited with status 1"));
    }

    #[test]
    fn sign_in_already_signed_in_and_unexpected_response() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = standard_transport();
        let mut server = CopilotServer::from_transport(transport).unwrap();
        let prompt = server.sign_in(None).unwrap();
        assert_eq!(
            prompt,
            SignInPrompt::AlreadySignedIn {
                user: Some("jacky".into())
            }
        );

        let bad_transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let result = if msg["method"] == "initialize" {
                json!({})
            } else {
                json!({ "status": "Broken" })
            };
            out.push_back(Ok(Chunk {
                stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                stderr: String::new(),
                status: None,
            }));
        });
        let mut bad_server = CopilotServer::from_transport(bad_transport).unwrap();
        let err = bad_server.sign_in(None).unwrap_err();
        assert!(err.to_string().contains("unexpected signIn response"));
    }

    #[test]
    fn request_handles_stale_response_wait_chunk_unknown_server_req_and_timeout() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            if msg["method"] == "initialize" {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
                    stderr: String::new(),
                    status: None,
                }));
            }
        });
        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();

        // Deliver a stale response id + unknown server request + real response via wait().
        transport.state.borrow_mut().wait_results.push_back(Ok(Chunk {
            stdout: format!(
                "{}{}{}",
                frame(&json!({ "jsonrpc": "2.0", "id": 9999, "result": {} })),
                frame(&json!({ "jsonrpc": "2.0", "id": 77, "method": "custom/unknown", "params": {} })),
                frame(&json!({ "jsonrpc": "2.0", "id": 2, "result": { "ok": true } })),
            ),
            stderr: String::new(),
            status: None,
        }));
        let res = server
            .request("custom/ping", json!({}), Duration::from_millis(200), None)
            .unwrap();
        assert_eq!(res["ok"], true);
        let written = transport.state.borrow().written.clone();
        let unknown_reply = written.iter().find(|v| v.get("id") == Some(&json!(77))).unwrap();
        assert_eq!(unknown_reply["result"], Value::Null);

        // Poll error & wait error propagation.
        transport.state.borrow_mut().chunks.push_back(Err(Error::Cancelled));
        let err = server
            .request("custom/cancel", json!({}), Duration::from_millis(50), None)
            .unwrap_err();
        assert_eq!(err, Error::Cancelled);

        transport
            .state
            .borrow_mut()
            .chunks
            .push_back(Err(Error::Failed("poll boom".into())));
        let err = server
            .request("custom/poll-err", json!({}), Duration::from_millis(50), None)
            .unwrap_err();
        assert!(err.to_string().contains("poll boom"));

        transport
            .state
            .borrow_mut()
            .wait_results
            .push_back(Err(Error::Failed("wait boom".into())));
        let err = server
            .request("custom/wait-err", json!({}), Duration::from_millis(50), None)
            .unwrap_err();
        assert!(err.to_string().contains("wait boom"));

        // Timeout path with zero duration.
        let err = server
            .request("custom/timeout", json!({}), Duration::from_millis(0), None)
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn host_transport_forwards_calls_to_mock_child() {
        let host = openidea_plugin::mock::MockHost::install();
        // Without grant, start() returns Denied.
        let _ = host;
        let cmd = Command::new(SERVER_BINARY).arg("--stdio");
        if let Ok(child) = host::start(&cmd, None) {
            let mut t = HostTransport(child);
            assert!(t.write("hi").is_ok());
            assert!(t.poll(1024).is_ok());
            assert!(t.wait(0).is_ok());
            assert!(t.kill().is_ok());
        }
        // Also cover CopilotServer::start() entry (fails on mock echo init, which is expected).
        assert!(CopilotServer::start().is_err());
    }

    #[test]
    fn exits_promptly_when_process_dies_with_truncated_frame() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            if msg["method"] == "initialize" {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
                    stderr: String::new(),
                    status: None,
                }));
            } else {
                // Process exits while leaving an incomplete frame in stdout.
                out.push_back(Ok(Chunk {
                    stdout: "Content-Length: 500\r\n\r\n{\"partial\":".into(),
                    stderr: String::new(),
                    status: Some(137),
                }));
            }
        });
        let mut server = CopilotServer::from_transport(transport).unwrap();
        let err = server.sign_out(None).unwrap_err();
        assert!(err.to_string().contains("exited with status 137"));
    }
}
