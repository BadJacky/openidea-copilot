use std::collections::HashMap;
use std::time::{Duration, Instant};

use openidea_plugin::host::{self, Child, Chunk, Command, Task};
use openidea_plugin::providers::{Document, InlineSuggestion};
use openidea_plugin::{Error, LogLevel, Position, Range};
use serde_json::{json, Value};

const SERVER_BINARY: &str = "copilot-language-server";

/// Chat permission mode, mapped onto the server's `chatMode` + `needToolCallConfirmation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatMode {
    /// Read-only Q&A: no file edits.
    #[default]
    Ask,
    /// Agent that may edit files, each edit shown as a diff and confirmed by the user.
    Agent,
    /// Agent that applies edits without asking (terminal and credential files stay blocked).
    Bypass,
}

impl ChatMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "agent" => Self::Agent,
            "bypass" => Self::Bypass,
            _ => Self::Ask,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Agent => "agent",
            Self::Bypass => "bypass",
        }
    }
}

const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "grep_search",
    "file_search",
    "list_dir",
    "list_code_usages",
    "semantic_search",
];

const EDIT_TOOLS: &[&str] = &[
    "insert_edit_into_file",
    "create_file",
    "replace_string_in_file",
    "multi_replace_string_in_file",
    "apply_patch",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthStatus {
    SignedIn { user: Option<String> },
    NotSignedIn,
    NotAuthorized { user: Option<String> },
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatModel {
    pub id: String,
    pub name: String,
    pub vendor: Option<String>,
    pub category: Option<String>,
    pub price_label: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatReply {
    pub conversation_id: String,
    pub model_name: Option<String>,
    pub credits: Option<String>,
    pub text: String,
}

const CHAT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct PendingChat {
    pub req_id: i64,
    pub token: String,
    pub fallback_conversation_id: Option<String>,
    pub full_text: String,
    pub last_round_id: Option<i64>,
    pub progress_error: Option<String>,
    pub last_activity: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatPollOutcome {
    Pending { deltas: Vec<String> },
    Done { deltas: Vec<String>, reply: ChatReply },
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
    workspace_folders: Vec<String>,
    pending_cancel_id: Option<i64>,
    mode: ChatMode,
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
        let initial_folders = current_host_project_roots();
        let mut server = Self {
            transport,
            next_id: 1,
            read_buf: Vec::with_capacity(8192),
            open_docs: HashMap::new(),
            workspace_folders: initial_folders,
            pending_cancel_id: None,
            mode: ChatMode::Ask,
        };
        server.initialize()?;
        host::log(LogLevel::Info, "[copilot] copilot-language-server initialized");
        Ok(server)
    }

    pub fn sync_workspace_folders(&mut self, roots: &[String]) {
        let mut unique: Vec<String> = Vec::new();
        for r in roots {
            let clean = r.trim_end_matches('/').to_owned();
            if !clean.is_empty() && !unique.contains(&clean) {
                unique.push(clean);
            }
        }
        let added: Vec<Value> = unique
            .iter()
            .filter(|r| !self.workspace_folders.contains(r))
            .map(|r| workspace_folder_json(r))
            .collect();
        let removed: Vec<Value> = self
            .workspace_folders
            .iter()
            .filter(|r| !unique.contains(r))
            .map(|r| workspace_folder_json(r))
            .collect();
        if added.is_empty() && removed.is_empty() {
            return;
        }
        host::log(
            LogLevel::Info,
            &format!(
                "[copilot] sync workspaceFolders added={} removed={}",
                added.len(),
                removed.len()
            ),
        );
        self.workspace_folders = unique;
        let _ = self.send_notification(
            "workspace/didChangeWorkspaceFolders",
            json!({
                "event": {
                    "added": added,
                    "removed": removed
                }
            }),
        );
    }

    pub fn shutdown(mut self) {
        let _ = self.send_notification("exit", json!({}));
        let _ = self.transport.kill();
    }

    fn initialize(&mut self) -> Result<(), Error> {
        let root_uri = self
            .workspace_folders
            .first()
            .map(|p| Value::String(path_to_file_uri(p)))
            .unwrap_or(Value::Null);
        let folders_json: Vec<Value> = self
            .workspace_folders
            .iter()
            .map(|p| workspace_folder_json(p))
            .collect();
        let params = json!({
            "processId": Value::Null,
            "clientInfo": {
                "name": "OpenIDEA",
                "version": "0.1.59"
            },
            "rootUri": root_uri,
            "workspaceFolders": if folders_json.is_empty() { Value::Null } else { Value::Array(folders_json) },
            "capabilities": {
                "window": {
                    "workDoneProgress": true
                },
                "textDocument": {
                    "inlineCompletion": {
                        "dynamicRegistration": false
                    }
                },
                "workspace": {
                    "workspaceFolders": true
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
        self.register_client_tools();
        Ok(())
    }

    /// Registers the client-side file tools the server delegates Agent edits to.
    /// Fire-and-forget: the response is not needed, and older servers may not support it.
    fn register_client_tools(&mut self) {
        let prop = |desc: &str| json!({ "type": "string", "description": desc });
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "conversation/registerTools",
            "params": { "tools": [
                {
                    "name": "insert_edit_into_file",
                    "description": "Write the full new content of an existing workspace file.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "filePath": prop("The absolute path of the file to edit."),
                            "code": prop("The full new content of the file."),
                            "explanation": prop("A short explanation of the edit.")
                        },
                        "required": ["filePath", "code"]
                    }
                },
                {
                    "name": "create_file",
                    "description": "Create a new workspace file with the given content.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "filePath": prop("The absolute path of the file to create."),
                            "content": prop("The content of the new file.")
                        },
                        "required": ["filePath", "content"]
                    }
                }
            ] }
        });
        let _ = self.write_message(&msg);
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

    pub fn list_chat_models(&mut self, task: Option<&Task>) -> Result<Vec<ChatModel>, Error> {
        if let Ok(meta) = self.request(
            "copilot/models/getModelMetadataList",
            json!({}),
            Duration::from_secs(10),
            task,
        ) {
            let models = parse_model_metadata_list(&meta);
            if models.len() > 1 {
                return Ok(models);
            }
        }
        let res = self.request("copilot/models", json!({}), Duration::from_secs(10), task)?;
        Ok(parse_chat_models(&res))
    }

    pub fn chat_start(
        &mut self,
        conversation_id: Option<&str>,
        prior_turns: &[(String, String)],
        message: &str,
        model: &str,
        mode: ChatMode,
    ) -> Result<PendingChat, Error> {
        if let Some(old_id) = self.pending_cancel_id.take() {
            let _ = self.send_notification("$/cancelRequest", json!({ "id": old_id }));
        }
        self.mode = mode;
        let req_id = self.next_id;
        self.next_id += 1;
        let token = format!("openidea-chat-{req_id}");
        let ws_folder = self.workspace_folders.first().map(|p| path_to_file_uri(p));
        let ws_folders: Vec<Value> = self
            .workspace_folders
            .iter()
            .map(|p| workspace_folder_json(p))
            .collect();

        let (method, mut params) = match conversation_id {
            None => {
                let mut turns: Vec<Value> = prior_turns
                    .iter()
                    .map(|(req, resp)| json!({ "request": req, "response": resp }))
                    .collect();
                turns.push(json!({ "request": message }));
                (
                    "conversation/create",
                    json!({
                        "workDoneToken": token,
                        "turns": turns,
                        "model": model,
                        "modelInfo": { "id": model },
                        "capabilities": { "allSkills": true },
                        "source": "panel"
                    }),
                )
            }
            Some(cid) => (
                "conversation/turn",
                json!({
                    "workDoneToken": token,
                    "conversationId": cid,
                    "message": message,
                    "model": model,
                    "modelInfo": { "id": model },
                    "source": "panel"
                }),
            ),
        };
        if let Some(obj) = params.as_object_mut() {
            if let Some(wf) = ws_folder {
                obj.insert("workspaceFolder".into(), Value::String(wf));
            }
            if !ws_folders.is_empty() {
                obj.insert("workspaceFolders".into(), Value::Array(ws_folders));
            }
            let protocol_mode = if mode == ChatMode::Ask { "Ask" } else { "Agent" };
            obj.insert("chatMode".into(), Value::String(protocol_mode.into()));
            obj.insert("needToolCallConfirmation".into(), Value::Bool(mode != ChatMode::Bypass));
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params
        });
        host::log(
            LogLevel::Info,
            &format!(
                "[copilot] chat_start method={method} model={model} mode={} prior_turns={} id={req_id} workspaces={:?}",
                mode.as_str(),
                prior_turns.len(),
                self.workspace_folders
            ),
        );
        self.write_message(&msg)?;
        Ok(PendingChat {
            req_id,
            token,
            fallback_conversation_id: conversation_id.map(ToOwned::to_owned),
            full_text: String::new(),
            last_round_id: None,
            progress_error: None,
            last_activity: Instant::now(),
        })
    }

    pub fn chat_poll(&mut self, pending: &mut PendingChat) -> Result<ChatPollOutcome, Error> {
        let mut exit_status = None;
        for _ in 0..8 {
            let chunk = self.transport.poll(65536)?;
            if !chunk.stderr.is_empty() {
                host::log(
                    LogLevel::Debug,
                    &format!("[copilot-lsp stderr] {}", chunk.stderr.trim()),
                );
            }
            if !chunk.stdout.is_empty() {
                pending.last_activity = Instant::now();
                self.read_buf.extend_from_slice(chunk.stdout.as_bytes());
            }
            if chunk.status.is_some() {
                exit_status = chunk.status;
                break;
            }
            if chunk.stdout.is_empty() {
                break;
            }
        }

        let mut deltas = Vec::new();
        while let Some(incoming) = try_pop_message(&mut self.read_buf)? {
            if let Some(resp_id) = incoming.get("id") {
                if incoming.get("method").is_some() {
                    self.handle_server_request(resp_id, &incoming);
                    continue;
                }
                if resp_id.as_i64() == Some(pending.req_id) {
                    if let Some(err) = incoming.get("error") {
                        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                        let message = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown LSP error");
                        return Err(Error::Failed(format!("LSP error ({code}): {message}")));
                    }
                    let res = incoming.get("result").cloned().unwrap_or(Value::Null);
                    let cid = res
                        .get("conversationId")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .or_else(|| pending.fallback_conversation_id.clone())
                        .ok_or_else(|| Error::Failed("missing conversationId in chat response".into()))?;
                    let model_name = res
                        .get("modelName")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let credits = res.get("credits").and_then(|v| match v {
                        Value::String(s) if !s.is_empty() => Some(s.clone()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    });
                    if let Some(err_msg) = pending.progress_error.take() {
                        if pending.full_text.is_empty() {
                            return Err(Error::Failed(err_msg));
                        }
                        let note = format!("\n\n> ⚠️ {err_msg}");
                        pending.full_text.push_str(&note);
                        deltas.push(note);
                    }
                    if pending.full_text.is_empty() {
                        host::log(
                            LogLevel::Warn,
                            &format!("[copilot] chat_done with empty text; result={res}"),
                        );
                    }
                    return Ok(ChatPollOutcome::Done {
                        deltas,
                        reply: ChatReply {
                            conversation_id: cid,
                            model_name,
                            credits,
                            text: pending.full_text.clone(),
                        },
                    });
                }
            } else if incoming.get("method").and_then(Value::as_str) == Some("$/progress") {
                if let Some(p) = incoming.get("params") {
                    if let Some(err_msg) = extract_progress_error(p, &pending.token) {
                        host::log(LogLevel::Warn, &format!("[copilot] $/progress error: {err_msg}"));
                        pending.progress_error = Some(err_msg);
                    }
                    if let Some((round_id, mut delta)) = extract_progress_delta_with_round(p, &pending.token) {
                        if let Some(rid) = round_id {
                            if pending.last_round_id.is_some()
                                && pending.last_round_id != Some(rid)
                                && !pending.full_text.is_empty()
                                && !pending.full_text.ends_with("\n\n")
                                && !delta.starts_with('\n')
                            {
                                let sep = if pending.full_text.ends_with('\n') { "\n" } else { "\n\n" };
                                delta.insert_str(0, sep);
                            }
                            pending.last_round_id = Some(rid);
                        }
                        pending.full_text.push_str(&delta);
                        deltas.push(delta);
                    }
                }
            }
        }

        if let Some(code) = exit_status {
            return Err(Error::Failed(format!(
                "copilot-language-server exited with status {code}"
            )));
        }
        if pending.last_activity.elapsed() >= CHAT_IDLE_TIMEOUT {
            self.chat_cancel(pending.req_id);
            return Err(Error::Failed(format!(
                "Copilot chat timed out after {}s with no response.",
                CHAT_IDLE_TIMEOUT.as_secs()
            )));
        }
        Ok(ChatPollOutcome::Pending { deltas })
    }

    pub fn chat_cancel(&mut self, req_id: i64) {
        let _ = self.send_notification("$/cancelRequest", json!({ "id": req_id }));
    }

    #[cfg(test)]
    pub fn chat_send(
        &mut self,
        conversation_id: Option<&str>,
        message: &str,
        model: &str,
        task: Option<&Task>,
        mut on_delta: impl FnMut(&str),
    ) -> Result<ChatReply, Error> {
        let token = format!("openidea-chat-{}", self.next_id);
        let (method, params) = match conversation_id {
            None => (
                "conversation/create",
                json!({
                    "workDoneToken": token,
                    "turns": [{ "request": message }],
                    "model": model,
                    "capabilities": { "allSkills": true },
                    "source": "panel"
                }),
            ),
            Some(cid) => (
                "conversation/turn",
                json!({
                    "workDoneToken": token,
                    "conversationId": cid,
                    "message": message,
                    "model": model,
                    "source": "panel"
                }),
            ),
        };

        let mut full_text = String::new();
        let res = self.request_with_progress(
            method,
            params,
            Duration::from_secs(120),
            task,
            Some(&token),
            &mut |delta| {
                full_text.push_str(delta);
                on_delta(delta);
            },
        )?;

        let cid = res
            .get("conversationId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| conversation_id.map(ToOwned::to_owned))
            .ok_or_else(|| Error::Failed(format!("missing conversationId in {method} response")))?;
        let model_name = res
            .get("modelName")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let credits = res.get("credits").and_then(|v| match v {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });

        Ok(ChatReply {
            conversation_id: cid,
            model_name,
            credits,
            text: full_text,
        })
    }

    pub fn destroy_conversation(
        &mut self,
        conversation_id: &str,
        task: Option<&Task>,
    ) -> Result<(), Error> {
        let _ = self.request(
            "conversation/destroy",
            json!({ "conversationId": conversation_id }),
            Duration::from_secs(10),
            task,
        )?;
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
        self.request_with_progress(method, params, timeout, task, None, &mut |_| {})
    }

    fn request_with_progress(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        task: Option<&Task>,
        progress_token: Option<&str>,
        on_delta: &mut dyn FnMut(&str),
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
                    if m == "$/progress" {
                        if let (Some(expected), Some(p)) = (progress_token, incoming.get("params")) {
                            if let Some(delta) = extract_progress_delta(p, expected) {
                                on_delta(&delta);
                            }
                        }
                    } else if seen_msgs.len() < 8 {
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
        host::log(LogLevel::Info, &format!("[copilot] server request: {method}"));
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
            "workspace/workspaceFolders" => Value::Array(
                self.workspace_folders
                    .iter()
                    .map(|p| workspace_folder_json(p))
                    .collect(),
            ),
            "window/showDocument" => json!({ "success": false }),
            "conversation/context" => json!([{}, null]),
            "conversation/invokeClientToolConfirmation" => {
                // The server asks on sensitive targets (files outside the workspace, its own
                // token files under `github-copilot/`). Decide by the current chat mode.
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let decision = if tool_confirmation_allowed(self.mode, &params) { "accept" } else { "dismiss" };
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                host::log(
                    LogLevel::Info,
                    &format!(
                        "[copilot] tool confirmation name={tool_name:?} mode={} -> {decision}",
                        self.mode.as_str()
                    ),
                );
                json!([{ "result": decision }, null])
            }
            "conversation/invokeClientTool" => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let (ok, text) = self.run_client_tool(&params);
                json!([{
                    "content": [{ "value": text }],
                    "status": if ok { "success" } else { "error" }
                }, null])
            }
            _ => Value::Null,
        };
        let _ = self.send_response(id, reply);
    }

    /// Executes a client tool delegated by the server. Returns (success, text for the model).
    fn run_client_tool(&self, params: &Value) -> (bool, String) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let input = params.get("input").cloned().unwrap_or(Value::Null);
        let path = input.get("filePath").and_then(Value::as_str).unwrap_or("");
        let new_text = match name {
            "insert_edit_into_file" => input.get("code").and_then(Value::as_str),
            "create_file" => input.get("content").and_then(Value::as_str),
            _ => {
                return (false, format!("Tool `{name}` is not available in OpenIDEA."));
            }
        };
        let Some(new_text) = new_text else {
            return (false, format!("Tool `{name}` called without file content."));
        };
        if self.mode == ChatMode::Ask {
            return (false, "File edits are disabled in Ask (read-only) mode. Describe the change in your reply instead.".into());
        }
        if is_credential_path(path) {
            return (false, "Editing GitHub Copilot credential files is not allowed.".into());
        }
        if !self.is_inside_workspace(path) {
            return (false, format!("`{path}` is outside the open workspace; only workspace files can be edited."));
        }
        let Some(project) = host::project_of(path) else {
            return (false, format!("No open project contains `{path}`."));
        };
        let old_text = project.read_file(path).ok();
        if old_text.as_deref() == Some(new_text) {
            return (true, new_text.to_owned());
        }

        if self.mode == ChatMode::Agent && !confirm_file_edit(path, old_text.as_deref(), new_text) {
            host::log(LogLevel::Info, &format!("[copilot] user rejected edit to {path}"));
            return (false, "The user rejected this edit. Do not retry it; ask what they want instead.".into());
        }

        match project.write_file(path, new_text) {
            Ok(()) => {
                host::log(LogLevel::Info, &format!("[copilot] {name} wrote {path} ({} bytes)", new_text.len()));
                (true, new_text.to_owned())
            }
            Err(Error::Denied(_)) => (
                false,
                "OpenIDEA denied the write: grant the optional `project.write` permission to GitHub Copilot in Settings › Plugins.".into(),
            ),
            Err(e) => (false, format!("Failed to write `{path}`: {e}")),
        }
    }

    fn is_inside_workspace(&self, path: &str) -> bool {
        if path.split(['/', '\\']).any(|seg| seg == "..") {
            return false;
        }
        self.workspace_folders
            .iter()
            .any(|root| path.starts_with(&format!("{}/", root.trim_end_matches('/'))))
    }
}

fn is_credential_path(path: &str) -> bool {
    path.split(['/', '\\'])
        .any(|seg| seg.eq_ignore_ascii_case("github-copilot"))
}

/// Shows the edit in the diff viewer and asks the user to apply it.
fn confirm_file_edit(path: &str, old_text: Option<&str>, new_text: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let diff = openidea_plugin::FileDiff {
        left: old_text.map(ToOwned::to_owned),
        right: Some(new_text.to_owned()),
        left_label: Some(if old_text.is_some() { "Current".into() } else { "(new file)".into() }),
        right_label: Some("Copilot".into()),
        title: Some(format!("Copilot edit: {name}")),
    };
    let _ = host::open_file_diff(&diff, Some(name));
    let old_lines = old_text.map(|t| t.lines().count()).unwrap_or(0);
    let new_lines = new_text.lines().count();
    let verb = if old_text.is_some() { "edit" } else { "create" };
    let body = format!(
        "Copilot wants to {verb} this file:\n\n{path}\n\n{old_lines} → {new_lines} lines. The diff is open in the editor.\n\nApply this change?"
    );
    host::confirm("Apply Copilot edit?", &body).unwrap_or(false)
}

impl<T: Transport> CopilotServer<T> {
    #[cfg(test)]
    pub fn set_test_state(&mut self, mode: ChatMode, folders: &[&str]) {
        self.mode = mode;
        self.workspace_folders = folders.iter().map(|s| s.to_string()).collect();
    }

    #[cfg(test)]
    pub fn run_client_tool_for_test(&self, params: &Value) -> (bool, String) {
        self.run_client_tool(params)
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

pub fn parse_model_metadata_list(val: &Value) -> Vec<ChatModel> {
    let mut models = vec![ChatModel {
        id: "auto".into(),
        name: "Auto".into(),
        vendor: Some("GitHub Copilot".into()),
        category: Some("auto".into()),
        price_label: "Auto (-10%)".into(),
        is_default: true,
    }];

    let Some(arr) = val.get("models").and_then(Value::as_array) else {
        return models;
    };

    let mut seen_ids = std::collections::HashSet::new();
    seen_ids.insert("auto".to_owned());

    for item in arr {
        let is_chat = item
            .get("capabilities")
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            == Some("chat");
        if !is_chat {
            continue;
        }
        // copilot-language-server rejects chat requests for models with model_picker_enabled != true.
        if item.get("model_picker_enabled").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        // Skip policy-disabled models so users only pick models their plan can invoke.
        if item
            .get("policy")
            .and_then(|p| p.get("state"))
            .and_then(Value::as_str)
            == Some("disabled")
        {
            continue;
        }
        let category = item
            .get("model_picker_category")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if category.is_none() {
            continue;
        }
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !seen_ids.insert(id.to_owned()) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned();
        let vendor = item
            .get("vendor")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let price_label = format_price_label(item);

        models.push(ChatModel {
            id: id.to_owned(),
            name,
            vendor,
            category,
            price_label,
            is_default: false,
        });
    }

    models
}

fn format_price_label(item: &Value) -> String {
    let billing = item.get("billing");
    if let Some(mult) = billing.and_then(|b| b.get("multiplier")).and_then(Value::as_f64) {
        if mult == 0.0 {
            return "0x (Free)".into();
        }
        return format!("{mult}x");
    }
    if let Some(tp) = billing
        .and_then(|b| b.get("token_prices").or_else(|| b.get("tokenPrices")))
        .and_then(|p| p.get("default"))
    {
        let inp = tp
            .get("input_price")
            .or_else(|| tp.get("inputPrice"))
            .and_then(Value::as_f64);
        let out = tp
            .get("output_price")
            .or_else(|| tp.get("outputPrice"))
            .and_then(Value::as_f64);
        if let (Some(i), Some(o)) = (inp, out) {
            if i == 0.0 && o == 0.0 {
                return "Free (0x)".into();
            }
            let tier = item
                .get("model_picker_price_category")
                .or_else(|| item.get("modelPickerPriceCategory"))
                .and_then(Value::as_str)
                .map(|s| match s {
                    "low" => "Low · ",
                    "medium" => "Med · ",
                    "high" => "High · ",
                    _ => "",
                })
                .unwrap_or("");
            return format!("{tier}{}/{}/1M", format_num(i), format_num(o));
        }
    }
    item.get("model_picker_price_category")
        .or_else(|| item.get("modelPickerPriceCategory"))
        .and_then(Value::as_str)
        .unwrap_or("Standard")
        .to_owned()
}

fn format_num(v: f64) -> String {
    if (v.fract()).abs() < 1e-6 {
        format!("{}", v as i64)
    } else {
        format!("{v:.1}")
    }
}

pub fn parse_chat_models(val: &Value) -> Vec<ChatModel> {
    let mut models = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            let has_chat_scope = item
                .get("scopes")
                .and_then(Value::as_array)
                .map(|s| s.iter().any(|v| v.as_str() == Some("chat-panel")))
                .unwrap_or(false);
            if !has_chat_scope {
                continue;
            }
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name = item
                .get("modelName")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned();
            let is_default = item
                .get("isChatDefault")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let price_label = if id == "auto" {
                "Auto (-10%)".into()
            } else {
                format_price_label(item)
            };
            models.push(ChatModel {
                id: id.to_owned(),
                name,
                vendor: item
                    .get("vendor")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                category: item
                    .get("modelPickerCategory")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                price_label,
                is_default,
            });
        }
    }
    if models.is_empty() {
        models.push(ChatModel {
            id: "auto".into(),
            name: "Auto".into(),
            vendor: Some("GitHub Copilot".into()),
            category: Some("auto".into()),
            price_label: "Auto (-10%)".into(),
            is_default: true,
        });
    }
    models
}

pub fn extract_progress_delta(params: &Value, expected_token: &str) -> Option<String> {
    extract_progress_delta_with_round(params, expected_token).map(|(_, s)| s)
}

fn tool_confirmation_allowed(mode: ChatMode, params: &Value) -> bool {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("tool");
    let input = params.get("input").map(|v| v.to_string()).unwrap_or_default();
    // Hard rules for every mode: never touch Copilot's own credentials, never run unknown
    // or terminal tools (only read-only and file-edit tools are supported).
    if input.contains("/github-copilot/") {
        return false;
    }
    let read_only = READ_ONLY_TOOLS.contains(&name);
    let edit = EDIT_TOOLS.contains(&name);
    match mode {
        ChatMode::Bypass => read_only || edit,
        // Agent edits are confirmed with a diff when the client tool runs.
        ChatMode::Agent if edit => true,
        ChatMode::Ask if edit => false,
        _ if !read_only => false,
        _ => {
            let title = params.get("title").and_then(Value::as_str).unwrap_or("Copilot tool request");
            let message = params.get("message").and_then(Value::as_str).unwrap_or("");
            let body = format!(
                "Copilot wants to run `{name}`.\n\n{message}\n\nInput: {}\n\nAllow this once?",
                input.chars().take(400).collect::<String>()
            );
            host::confirm(title, &body).unwrap_or(false)
        }
    }
}

fn extract_progress_error(params: &Value, expected_token: &str) -> Option<String> {
    let token = params.get("token").and_then(Value::as_str)?;
    if token != expected_token {
        return None;
    }
    let val = params.get("value")?;
    let err = val.get("error")?;
    if let Some(s) = err.as_str() {
        return (!s.is_empty()).then(|| s.to_owned());
    }
    if let Some(msg) = err.get("message").and_then(Value::as_str) {
        return (!msg.is_empty()).then(|| msg.to_owned());
    }
    if err.is_null() || err.as_object().is_some_and(|o| o.is_empty()) {
        return None;
    }
    Some(err.to_string())
}

fn extract_progress_delta_with_round(params: &Value, expected_token: &str) -> Option<(Option<i64>, String)> {
    let token = params.get("token").and_then(Value::as_str)?;
    if token != expected_token {
        return None;
    }
    let val = params.get("value")?;
    if val.get("kind").and_then(Value::as_str) != Some("report") {
        return None;
    }
    let mut chunk = String::new();
    let mut round_id = None;
    if let Some(reply) = val.get("reply").and_then(Value::as_str) {
        chunk.push_str(reply);
    }
    if let Some(rounds) = val.get("editAgentRounds").and_then(Value::as_array) {
        for round in rounds {
            if let Some(rid) = round.get("roundId").and_then(Value::as_i64) {
                if round_id.is_some() && round_id != Some(rid) && !chunk.is_empty() && !chunk.ends_with('\n') {
                    chunk.push_str("\n\n");
                }
                round_id = Some(rid);
            }
            if let Some(reply) = round.get("reply").and_then(Value::as_str) {
                chunk.push_str(reply);
            }
        }
    }
    if chunk.is_empty() {
        None
    } else {
        Some((round_id, chunk))
    }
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

fn current_host_project_roots() -> Vec<String> {
    let mut roots = Vec::new();
    if let Ok(projects) = host::projects() {
        for p in projects {
            if let Ok(r) = p.root() {
                let clean = r.trim_end_matches('/').to_owned();
                if !clean.is_empty() && !roots.contains(&clean) {
                    roots.push(clean);
                }
            }
        }
    }
    roots
}

fn workspace_folder_json(path: &str) -> Value {
    let clean = path.trim_end_matches('/');
    let name = clean.rsplit('/').next().unwrap_or(clean);
    json!({
        "uri": path_to_file_uri(clean),
        "name": name
    })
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
                "conversation/registerTools",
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
                // id 2 is the fire-and-forget `conversation/registerTools`, so the ping is id 3.
                frame(&json!({ "jsonrpc": "2.0", "id": 3, "result": { "ok": true } })),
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

    #[test]
    fn lists_chat_models_and_streams_conversation_turns() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => {
                    out.push_back(Ok(Chunk {
                        stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
                        stderr: String::new(),
                        status: None,
                    }));
                }
                "copilot/models/getModelMetadataList" => {
                    out.push_back(Ok(Chunk {
                        stdout: frame(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "models": [
                                    {
                                        "id": "gpt-4.1",
                                        "name": "GPT-4.1",
                                        "vendor": "Azure OpenAI",
                                        "capabilities": { "type": "chat" },
                                        "model_picker_enabled": true,
                                        "model_picker_category": "versatile",
                                        "model_picker_price_category": "medium",
                                        "policy": { "state": "enabled" },
                                        "billing": { "token_prices": { "default": { "input_price": 0, "output_price": 0 } } }
                                    },
                                    {
                                        "id": "gpt-5.3-codex",
                                        "name": "GPT-5.3-Codex",
                                        "vendor": "OpenAI",
                                        "capabilities": { "type": "chat" },
                                        "model_picker_enabled": true,
                                        "model_picker_category": "powerful",
                                        "model_picker_price_category": "medium",
                                        "billing": { "token_prices": { "default": { "input_price": 175, "output_price": 1400 } } }
                                    },
                                    {
                                        "id": "hidden-model",
                                        "name": "Hidden",
                                        "capabilities": { "type": "chat" },
                                        "model_picker_enabled": false,
                                        "model_picker_category": "versatile",
                                        "policy": { "state": "enabled" }
                                    },
                                    {
                                        "id": "disabled-model",
                                        "name": "Disabled",
                                        "capabilities": { "type": "chat" },
                                        "model_picker_enabled": true,
                                        "model_picker_category": "powerful",
                                        "policy": { "state": "disabled" }
                                    }
                                ]
                            }
                        })),
                        stderr: String::new(),
                        status: None,
                    }));
                }
                "copilot/models" => {
                    out.push_back(Ok(Chunk {
                        stdout: frame(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": [
                                { "id": "gpt-41-copilot", "modelName": "Completion Only", "scopes": ["completion"] },
                                { "id": "auto", "modelName": "Auto", "scopes": ["chat-panel"], "isChatDefault": true }
                            ]
                        })),
                        stderr: String::new(),
                        status: None,
                    }));
                }
                "conversation/create" => {
                    let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("");
                    out.push_back(Ok(Chunk {
                        stdout: format!(
                            "{}{}{}{}",
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "begin"}}})),
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "editAgentRounds": [{"roundId": 1, "reply": "Hel"}]}}})),
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": "lo!"}}})),
                            frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "conv-1", "modelName": "GPT-5.3-Codex"}})),
                        ),
                        stderr: String::new(),
                        status: None,
                    }));
                }
                "conversation/turn" => {
                    let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("");
                    out.push_back(Ok(Chunk {
                        stdout: format!(
                            "{}{}",
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "editAgentRounds": [{"roundId": 1, "reply": "Next"}]}}})),
                            frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "conv-1", "modelName": "GPT-5.3-Codex"}})),
                        ),
                        stderr: String::new(),
                        status: None,
                    }));
                }
                "conversation/destroy" => {
                    out.push_back(Ok(Chunk {
                        stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
                        stderr: String::new(),
                        status: None,
                    }));
                }
                _ => {}
            }
        });
        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();

        let models = server.list_chat_models(None).unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "auto");
        assert_eq!(models[1].id, "gpt-4.1");
        assert_eq!(models[1].price_label, "Free (0x)");
        assert_eq!(models[2].id, "gpt-5.3-codex");
        assert_eq!(models[2].price_label, "Med · 175/1400/1M");

        let mut chunks = Vec::new();
        let reply1 = server
            .chat_send(None, "hi", "auto", None, |d| chunks.push(d.to_owned()))
            .unwrap();
        assert_eq!(reply1.conversation_id, "conv-1");
        assert_eq!(reply1.model_name.as_deref(), Some("GPT-5.3-Codex"));
        assert_eq!(reply1.text, "Hello!");
        assert_eq!(chunks, vec!["Hel", "lo!"]);

        let reply2 = server
            .chat_send(Some("conv-1"), "more", "auto", None, |_| {})
            .unwrap();
        assert_eq!(reply2.text, "Next");

        server.destroy_conversation("conv-1", None).unwrap();

        // Fallback when model list is empty.
        assert_eq!(parse_chat_models(&json!([])).len(), 1);
        assert_eq!(parse_chat_models(&json!([]))[0].id, "auto");
    }

    #[test]
    fn tool_confirmation_never_auto_accepts_and_progress_error_parsing() {
        let host = openidea_plugin::mock::MockHost::install();
        let ro = |path: &str| json!({ "name": "read_file", "input": { "filePath": path } });
        let edit = json!({ "name": "insert_edit_into_file", "input": { "filePath": "/repo/a.go" } });
        let term = json!({ "name": "run_in_terminal", "input": { "command": "rm -rf /" } });
        // Terminal / unknown tools are refused in every mode, without prompting.
        for mode in [ChatMode::Ask, ChatMode::Agent, ChatMode::Bypass] {
            assert!(!tool_confirmation_allowed(mode, &term));
            // Copilot credential files are never readable, even in Bypass.
            assert!(!tool_confirmation_allowed(mode, &ro("/Users/x/.config/github-copilot/apps.json")));
        }
        // Ask: edits refused; sensitive reads need the user's OK.
        assert!(!tool_confirmation_allowed(ChatMode::Ask, &edit));
        host.answer_next_prompt(None);
        assert!(!tool_confirmation_allowed(ChatMode::Ask, &ro("/etc/hosts")));
        host.answer_next_prompt(Some(&["ok"]));
        assert!(tool_confirmation_allowed(ChatMode::Ask, &ro("/etc/hosts")));
        // Agent: edits pass here (the diff is confirmed when the client tool runs).
        assert!(tool_confirmation_allowed(ChatMode::Agent, &edit));
        // Bypass: read and edit without prompting.
        assert!(tool_confirmation_allowed(ChatMode::Bypass, &edit));
        assert!(tool_confirmation_allowed(ChatMode::Bypass, &ro("/etc/hosts")));

        let tok = "t1";
        assert_eq!(extract_progress_error(&json!({"token": tok, "value": {"kind": "end", "error": null}}), tok), None);
        assert_eq!(extract_progress_error(&json!({"token": tok, "value": {"kind": "end", "error": {}}}), tok), None);
        assert_eq!(extract_progress_error(&json!({"token": tok, "value": {"kind": "end"}}), tok), None);
        assert_eq!(
            extract_progress_error(&json!({"token": tok, "value": {"kind": "end", "error": {"message": "boom"}}}), tok).as_deref(),
            Some("boom")
        );
        assert_eq!(extract_progress_error(&json!({"token": "other", "value": {"error": "x"}}), tok), None);
    }

    #[test]
    fn client_file_tools_respect_mode_workspace_and_user_confirmation() {
        let host = openidea_plugin::mock::MockHost::install()
            .with_capabilities(&["project.read", "project.write"]);
        host.set_project_root(Some("/repo"));
        host.add_file("a.go", "package main\n");
        let transport = MockTransport::with_auto_reply(|msg, out| {
            if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                let id = msg["id"].as_i64().unwrap();
                out.push_back(Ok(Chunk { stdout: frame(&json!({"jsonrpc":"2.0","id":id,"result":{}})), stderr: String::new(), status: None }));
            }
        });
        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();
        assert!(transport.written_methods().contains(&"conversation/registerTools".to_owned()));

        let edit = |path: &str, code: &str| json!({ "name": "insert_edit_into_file", "input": { "filePath": path, "code": code } });
        let create = json!({ "name": "create_file", "input": { "filePath": "/repo/new.go", "content": "package new\n" } });

        // Ask mode never writes.
        server.set_test_state(ChatMode::Ask, &["/repo"]);
        let (ok, msg) = server.run_client_tool_for_test(&edit("/repo/a.go", "package changed\n"));
        assert!(!ok && msg.contains("Ask"));

        // Agent: diff opened, user rejects -> nothing written.
        server.set_test_state(ChatMode::Agent, &["/repo"]);
        host.answer_next_prompt(None);
        let (ok, msg) = server.run_client_tool_for_test(&edit("/repo/a.go", "package changed\n"));
        assert!(!ok && msg.contains("rejected"));
        assert_eq!(host.opened_diffs().len(), 1);
        assert_eq!(host.opened_diffs()[0].0.left.as_deref(), Some("package main\n"));
        assert_eq!(host.opened_diffs()[0].0.right.as_deref(), Some("package changed\n"));

        // Agent: user accepts -> written; returns the new content to the model.
        host.answer_next_prompt(Some(&["ok"]));
        let (ok, msg) = server.run_client_tool_for_test(&edit("/repo/a.go", "package changed\n"));
        assert!(ok);
        assert_eq!(msg, "package changed\n");
        assert_eq!(host::project_of("/repo/a.go").unwrap().read_file("/repo/a.go").unwrap(), "package changed\n");

        // Bypass: creates without prompting (no queued answer, would be refused otherwise).
        server.set_test_state(ChatMode::Bypass, &["/repo"]);
        let (ok, _) = server.run_client_tool_for_test(&create);
        assert!(ok);
        assert_eq!(host::project_of("/repo/new.go").unwrap().read_file("/repo/new.go").unwrap(), "package new\n");

        // Hard limits hold even in Bypass.
        let (ok, msg) = server.run_client_tool_for_test(&edit("/etc/passwd", "x"));
        assert!(!ok && msg.contains("outside"));
        let (ok, _) = server.run_client_tool_for_test(&edit("/repo/.config/github-copilot/apps.json", "x"));
        assert!(!ok);
        let (ok, msg) = server.run_client_tool_for_test(&json!({ "name": "run_in_terminal", "input": { "command": "ls" } }));
        assert!(!ok && msg.contains("not available"));
    }

    #[test]
    fn chat_start_sends_mode_fields() {
        let _host = openidea_plugin::mock::MockHost::install();
        let transport = MockTransport::with_auto_reply(|msg, out| {
            if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                let id = msg["id"].as_i64().unwrap();
                out.push_back(Ok(Chunk { stdout: frame(&json!({"jsonrpc":"2.0","id":id,"result":{}})), stderr: String::new(), status: None }));
            }
        });
        let mut server = CopilotServer::from_transport(transport.clone()).unwrap();
        for (mode, chat_mode, confirm) in [
            (ChatMode::Ask, "Ask", true),
            (ChatMode::Agent, "Agent", true),
            (ChatMode::Bypass, "Agent", false),
        ] {
            server.chat_start(None, &[], "hi", "auto", mode).unwrap();
            let last = transport.state.borrow().written.last().cloned().unwrap();
            assert_eq!(last["params"]["chatMode"], chat_mode);
            assert_eq!(last["params"]["needToolCallConfirmation"], confirm);
        }
        assert_eq!(ChatMode::parse("bypass"), ChatMode::Bypass);
        assert_eq!(ChatMode::parse("junk"), ChatMode::Ask);
    }

    /// Real `copilot-language-server` end-to-end check of the three chat modes.
    /// Needs the binary on PATH and a signed-in account, so it only runs on demand:
    /// `COPILOT_E2E_DIR=/abs/dir cargo test e2e_real_server -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn e2e_real_server_modes_edit_files() {
        use std::io::{Read, Write};
        use std::process::{Command as Proc, Stdio};
        use std::sync::{Arc, Mutex};

        struct ProcTransport {
            child: std::process::Child,
            out: Arc<Mutex<Vec<u8>>>,
        }
        impl ProcTransport {
            fn take(&mut self) -> Chunk {
                let mut buf = self.out.lock().unwrap();
                // Only hand over complete UTF-8 so multibyte chars are never split.
                let valid = match std::str::from_utf8(&buf) {
                    Ok(_) => buf.len(),
                    Err(e) => e.valid_up_to(),
                };
                let bytes: Vec<u8> = buf.drain(..valid).collect();
                let status = self.child.try_wait().ok().flatten().and_then(|s| s.code());
                Chunk { stdout: String::from_utf8(bytes).unwrap(), stderr: String::new(), status }
            }
        }
        impl Transport for ProcTransport {
            fn write(&mut self, text: &str) -> Result<(), Error> {
                let stdin = self.child.stdin.as_mut().unwrap();
                stdin.write_all(text.as_bytes()).map_err(|e| Error::Failed(e.to_string()))?;
                stdin.flush().map_err(|e| Error::Failed(e.to_string()))
            }
            fn poll(&mut self, _max: u32) -> Result<Chunk, Error> {
                Ok(self.take())
            }
            fn wait(&mut self, ms: u32) -> Result<Chunk, Error> {
                std::thread::sleep(Duration::from_millis(ms as u64));
                Ok(self.take())
            }
            fn kill(&mut self) -> Result<(), Error> {
                let _ = self.child.kill();
                Ok(())
            }
        }

        let dir = std::env::var("COPILOT_E2E_DIR").expect("set COPILOT_E2E_DIR to an absolute scratch dir");
        let original = "package main\n\nfunc add(a, b int) int {\n\treturn a + b\n}\n";
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(format!("{dir}/math.go"), original).unwrap();

        let host = openidea_plugin::mock::MockHost::install()
            .with_capabilities(&["project.read", "project.write"]);
        host.set_project_root(Some(&dir));
        host.add_file("math.go", original);

        let mut child = Proc::new("copilot-language-server")
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("copilot-language-server on PATH");
        let out = Arc::new(Mutex::new(Vec::new()));
        let mut stdout = child.stdout.take().unwrap();
        let sink = out.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 65536];
            while let Ok(n) = stdout.read(&mut b) {
                if n == 0 { break; }
                sink.lock().unwrap().extend_from_slice(&b[..n]);
            }
        });
        let mut server = CopilotServer::from_transport(ProcTransport { child, out }).unwrap();
        server.sync_workspace_folders(&[dir.clone()]);

        let file = format!("{dir}/math.go");
        let read_mock = || host::project_of(&file).unwrap().read_file(&file).unwrap();
        let ask = format!(
            "In {file} add a Go function `sub(a, b int) int` that returns a - b. Edit the file directly with your file editing tool; do not just show code."
        );
        let mut run = |mode: ChatMode| -> String {
            let mut pending = server.chat_start(None, &[], &ask, "auto", mode).unwrap();
            let start = Instant::now();
            loop {
                match server.chat_poll(&mut pending).unwrap() {
                    ChatPollOutcome::Done { reply, .. } => return reply.text,
                    ChatPollOutcome::Pending { .. } => {
                        assert!(start.elapsed() < Duration::from_secs(150), "chat timed out");
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            }
        };

        // Ask: must not write.
        let r = run(ChatMode::Ask);
        eprintln!("[ask] {}", r.chars().take(160).collect::<String>());
        assert_eq!(read_mock(), original, "Ask mode must never write");

        // Agent + user rejects the diff: must not write, but a diff must have been shown.
        host.answer_next_prompt(None);
        let r = run(ChatMode::Agent);
        eprintln!("[agent-reject] {}", r.chars().take(160).collect::<String>());
        assert_eq!(read_mock(), original, "rejected Agent edit must not be written");
        assert!(!host.opened_diffs().is_empty(), "Agent mode must show a diff before writing");

        // Bypass: must write without prompting.
        let r = run(ChatMode::Bypass);
        eprintln!("[bypass] {}", r.chars().take(160).collect::<String>());
        let after = read_mock();
        eprintln!("[bypass file]\n{after}");
        assert!(after.contains("func sub("), "Bypass mode should have written the edit");
        assert!(after.contains("func add("), "existing code must be preserved");
        server.shutdown();
    }
}
