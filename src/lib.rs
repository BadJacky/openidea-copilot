mod lsp;

use openidea_plugin::host::{self, Invocation, Project};
use openidea_plugin::providers::{Document, InlineSuggestion, Providers};
use openidea_plugin::views::{Body, View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    register_plugin, Context, Error, Event, EventKind, LogLevel, NotificationLevel, Plugin,
    Position, Range, StatusItem, StatusMenuEntry,
};
use serde_json::{json, Value};

use crate::lsp::{
    AuthStatus, ChatMode, ChatModel, ChatPollOutcome, CopilotServer, HostTransport, PendingChat,
    SignInPrompt, Transport,
};

const STATUS_ITEM_ID: &str = "status";
const CHAT_VIEW_ID: &str = "chat";
const CHAT_POPUP_ID: &str = "chat-popup";
const CHAT_POLL_TIMER_ID: &str = "chat-poll";
const CHAT_POLL_INTERVAL_MS: u32 = 250;
const STORAGE_ENABLED_KEY: &str = "enabled";
const STORAGE_MODELS_KEY: &str = "cached_models_v2";
const STORAGE_SESSIONS_KEY: &str = "chat_sessions";
const STORAGE_MODE_KEY: &str = "chat_mode";
const MAX_CONTEXT_CHARS: usize = 6000;
const MAX_ATTACHED_FILES: usize = 6;
const MAX_SAVED_SESSIONS: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ChatMessage {
    role: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    credits: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ChatSession {
    id: String,
    title: String,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(skip)]
    live_epoch: u64,
    #[serde(default)]
    mode: ChatMode,
    model: String,
    messages: Vec<ChatMessage>,
    #[serde(default)]
    updated_seq: u64,
}

struct ClientContextRef {
    path: String,
    language: Option<String>,
    is_selection: bool,
    snippet: Option<String>,
    start_line: Option<u32>,
    end_line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct EditorContext {
    path: String,
    language: String,
    snippet: String,
    is_selection: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_line: Option<u32>,
    /// Auto-attached from the focused editor (replaced on focus change); manual attachments stay.
    #[serde(skip)]
    auto: bool,
}

type ServerFactory<T> = fn() -> Result<CopilotServer<T>, Error>;

struct CopilotPlugin<T: Transport = HostTransport> {
    enabled: bool,
    server: Option<CopilotServer<T>>,
    server_epoch: u64,
    auth_status: Option<AuthStatus>,
    consecutive_failures: u32,
    factory: ServerFactory<T>,
    chat_conversation_id: Option<String>,
    conversation_epoch: u64,
    chat_model: String,
    chat_mode: ChatMode,
    chat_models: Vec<ChatModel>,
    models_loaded: bool,
    chat_history: Vec<ChatMessage>,
    sessions: Vec<ChatSession>,
    sessions_loaded: bool,
    active_session_id: Option<String>,
    session_seq: u64,
    active_chat: Option<PendingChat>,
    /// (prior turns, prompt, model) of the in-flight `conversation/turn`, kept so a
    /// "Conversation not found" reply can be retried once as `conversation/create`.
    retry_payload: Option<(Vec<(String, String)>, String, String)>,
    attached_contexts: Vec<EditorContext>,
    last_editor_context: Option<EditorContext>,
    context_dismissed: bool,
}

impl Default for CopilotPlugin<HostTransport> {
    fn default() -> Self {
        Self {
            enabled: false,
            server: None,
            server_epoch: 0,
            auth_status: None,
            consecutive_failures: 0,
            factory: CopilotServer::start,
            chat_conversation_id: None,
            conversation_epoch: 0,
            chat_model: "auto".into(),
            chat_mode: ChatMode::Ask,
            chat_models: Vec::new(),
            models_loaded: false,
            chat_history: Vec::new(),
            sessions: Vec::new(),
            sessions_loaded: false,
            active_session_id: None,
            session_seq: 0,
            active_chat: None,
            retry_payload: None,
            attached_contexts: Vec::new(),
            last_editor_context: None,
            context_dismissed: false,
        }
    }
}

impl<T: Transport> CopilotPlugin<T> {
    #[cfg(test)]
    fn with_factory(factory: ServerFactory<T>) -> Self {
        Self {
            enabled: true,
            server: None,
            server_epoch: 0,
            auth_status: None,
            consecutive_failures: 0,
            factory,
            chat_conversation_id: None,
            conversation_epoch: 0,
            chat_model: "auto".into(),
            chat_mode: ChatMode::Ask,
            chat_models: Vec::new(),
            models_loaded: false,
            chat_history: Vec::new(),
            sessions: Vec::new(),
            sessions_loaded: false,
            active_session_id: None,
            session_seq: 0,
            active_chat: None,
            retry_payload: None,
            attached_contexts: Vec::new(),
            last_editor_context: None,
            context_dismissed: false,
        }
    }

    fn ensure_server(&mut self) -> Result<&mut CopilotServer<T>, Error> {
        if self.server.is_none() {
            let server = (self.factory)()?;
            self.server_epoch += 1;
            self.server = Some(server);
            self.consecutive_failures = 0;
        }
        Ok(self.server.as_mut().expect("server initialized"))
    }

    fn abort_active_chat(&mut self, error_msg: Option<&str>) {
        host::cancel_schedule(CHAT_POLL_TIMER_ID);
        if let Some(pending) = self.active_chat.take() {
            if let Some(server) = self.server.as_mut() {
                server.chat_cancel(pending.req_id);
            }
            if let Some(msg) = error_msg {
                let _ = post_chat_event(&json!({
                    "type": "error",
                    "message": msg
                }));
            }
        }
    }

    fn is_dead_process_error(err: &Error) -> bool {
        let msg = err.to_string();
        msg.contains("already ended")
            || msg.contains("stdin is closed")
            || msg.contains("exited")
            || msg.contains("Broken pipe")
    }

    fn with_server<R>(
        &mut self,
        mut op: impl FnMut(&mut CopilotServer<T>) -> Result<R, Error>,
    ) -> Result<R, Error> {
        for attempt in 0..2 {
            let server = self.ensure_server()?;
            match op(server) {
                Ok(v) => return Ok(v),
                Err(e) if Self::is_dead_process_error(&e) => {
                    self.server = None;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    fn restart_server(&mut self) -> Result<(), Error> {
        let task = host::begin_task("Restarting GitHub Copilot...", true);
        self.abort_active_chat(Some("Copilot language server restarted."));
        if let Some(old) = self.server.take() {
            old.shutdown();
        }
        self.consecutive_failures = 0;
        self.auth_status = None;
        let server = match (self.factory)() {
            Ok(s) => s,
            Err(e) => {
                self.update_status_bar();
                return Err(e);
            }
        };
        self.server_epoch += 1;
        self.server = Some(server);
        if let Ok(status) = self.server.as_mut().unwrap().check_status(false, Some(&task)) {
            self.auth_status = Some(status);
        }
        self.update_status_bar();
        Ok(())
    }

    fn update_status_bar(&self) {
        let (text, tooltip) = if !self.enabled {
            (
                "Copilot (Off)".to_owned(),
                "GitHub Copilot inline completion is disabled".to_owned(),
            )
        } else {
            match &self.auth_status {
                Some(AuthStatus::SignedIn { user }) => {
                    let who = user.as_deref().unwrap_or("GitHub");
                    (
                        format!("Copilot ({who})"),
                        format!("GitHub Copilot active ({who})"),
                    )
                }
                Some(AuthStatus::NotSignedIn) => (
                    "Copilot (Sign In)".to_owned(),
                    "GitHub Copilot: not signed in — click to sign in".to_owned(),
                ),
                Some(AuthStatus::NotAuthorized { .. }) => (
                    "Copilot (No Sub)".to_owned(),
                    "GitHub account does not have an active Copilot subscription".to_owned(),
                ),
                _ => (
                    "Copilot".to_owned(),
                    "GitHub Copilot inline completion".to_owned(),
                ),
            }
        };

        let toggle_label = if self.enabled {
            "Disable Inline Completion"
        } else {
            "Enable Inline Completion"
        };

        let item = StatusItem {
            text,
            tooltip: Some(tooltip),
            command: None,
        };
        let mut menu = vec![
            StatusMenuEntry::Header("GitHub Copilot".into()),
            StatusMenuEntry::action("Quick Chat (Popup)", "open-chat-popup"),
            StatusMenuEntry::action("Open Chat Sidebar", "open-chat"),
            StatusMenuEntry::action(toggle_label, "toggle"),
            StatusMenuEntry::Separator,
        ];
        match &self.auth_status {
            Some(AuthStatus::SignedIn { .. }) => {
                menu.push(StatusMenuEntry::action("Check Status", "status"));
                menu.push(StatusMenuEntry::action("Sign Out", "sign-out"));
            }
            Some(AuthStatus::NotSignedIn) => {
                menu.push(StatusMenuEntry::action("Sign In...", "sign-in"));
                menu.push(StatusMenuEntry::action("Check Status", "status"));
            }
            _ => {
                menu.push(StatusMenuEntry::action("Sign In...", "sign-in"));
                menu.push(StatusMenuEntry::action("Check Status", "status"));
                menu.push(StatusMenuEntry::action("Sign Out", "sign-out"));
            }
        }
        menu.push(StatusMenuEntry::Separator);
        menu.push(StatusMenuEntry::action("Restart Language Server", "restart"));
        let _ = host::set_status_item_menu(STATUS_ITEM_ID, &item, &menu);
    }

    fn handle_sign_in(&mut self) -> Result<Option<String>, Error> {
        let task = host::begin_task("Signing in to GitHub Copilot...", true);
        let prompt = self.with_server(|s| s.sign_in(Some(&task)))?;
        match prompt {
            SignInPrompt::AlreadySignedIn { user } => {
                self.auth_status = Some(AuthStatus::SignedIn { user: user.clone() });
                self.update_status_bar();
                let who = user.as_deref().unwrap_or("GitHub");
                host::notify(
                    NotificationLevel::Info,
                    "GitHub Copilot",
                    &format!("Already signed in as {who}."),
                );
                Ok(None)
            }
            SignInPrompt::DeviceFlow {
                user_code,
                verification_uri,
                finish_command,
            } => {
                let copied_suffix = if host::copy_to_clipboard(&user_code).is_ok() {
                    " (copied to clipboard)"
                } else {
                    ""
                };
                let opened = host::confirm(
                    "Sign in to GitHub Copilot",
                    &format!(
                        "Device code: {user_code}{copied_suffix}\n\nOpen {verification_uri} in your browser to authorize?"
                    ),
                )?;
                if !opened {
                    return Err(Error::Cancelled);
                }
                let _ = host::open_url(&verification_uri);

                let status = self.with_server(|s| {
                    s.finish_sign_in(&user_code, finish_command.as_ref(), Some(&task))
                })?;
                self.auth_status = Some(status.clone());
                self.update_status_bar();

                match status {
                    AuthStatus::SignedIn { user } => {
                        let who = user.as_deref().unwrap_or("GitHub");
                        host::notify(
                            NotificationLevel::Info,
                            "GitHub Copilot",
                            &format!("Signed in as {who}. Inline completions are ready."),
                        );
                    }
                    AuthStatus::NotAuthorized { .. } => {
                        host::notify(
                            NotificationLevel::Warning,
                            "GitHub Copilot",
                            "Signed in, but this GitHub account has no active Copilot subscription.",
                        );
                    }
                    _ => {
                        host::notify(
                            NotificationLevel::Warning,
                            "GitHub Copilot",
                            "Sign-in was not completed. Run `Copilot: Check Status` after authorizing.",
                        );
                    }
                }
                Ok(None)
            }
        }
    }

    fn handle_status(&mut self) -> Result<Option<String>, Error> {
        let task = host::begin_task("Checking GitHub Copilot status...", true);
        let status = self.with_server(|s| s.check_status(false, Some(&task)))?;
        self.auth_status = Some(status.clone());
        self.update_status_bar();

        let msg = match status {
            AuthStatus::SignedIn { user } => {
                format!("Signed in as {}.", user.as_deref().unwrap_or("GitHub"))
            }
            AuthStatus::NotSignedIn => {
                "Not signed in. Run `Copilot: Sign In` to authenticate.".to_owned()
            }
            AuthStatus::NotAuthorized { user } => format!(
                "Account {} does not have an active Copilot subscription.",
                user.as_deref().unwrap_or("GitHub")
            ),
            AuthStatus::Unknown(s) => format!("Status: {s}"),
        };
        host::notify(NotificationLevel::Info, "GitHub Copilot", &msg);
        Ok(None)
    }

    fn handle_sign_out(&mut self) -> Result<Option<String>, Error> {
        let task = host::begin_task("Signing out of GitHub Copilot...", true);
        self.abort_active_chat(None);
        self.with_server(|s| s.sign_out(Some(&task)))?;
        self.auth_status = Some(AuthStatus::NotSignedIn);
        self.chat_conversation_id = None;
        self.conversation_epoch = 0;
        self.active_session_id = None;
        self.chat_history.clear();
        self.sessions.clear();
        self.chat_models.clear();
        self.models_loaded = false;
        let _ = host::storage::delete(STORAGE_MODELS_KEY);
        let _ = host::storage::delete(STORAGE_SESSIONS_KEY);
        self.update_status_bar();
        let _ = post_chat_event(&json!({ "type": "cleared" }));
        self.push_sessions_to_ui();
        host::notify(
            NotificationLevel::Info,
            "GitHub Copilot",
            "Signed out of GitHub Copilot.",
        );
        Ok(None)
    }

    fn upsert_attached_context(&mut self, ec: EditorContext) {
        let same = |c: &EditorContext| {
            c.path == ec.path && c.start_line == ec.start_line && c.end_line == ec.end_line
        };
        // Never let an auto-follow entry replace an explicit attachment of the same target.
        if ec.auto && self.attached_contexts.iter().any(|c| same(c) && !c.auto) {
            return;
        }
        self.attached_contexts.retain(|c| !same(c));
        if self.attached_contexts.len() >= MAX_ATTACHED_FILES {
            self.attached_contexts.remove(0);
        }
        self.attached_contexts.push(ec);
    }

    fn start_chat_request(
        &mut self,
        roots: Option<&[String]>,
        prior_turns: &[(String, String)],
        prompt: &str,
        model: &str,
    ) -> Result<PendingChat, Error> {
        for attempt in 0..2 {
            self.ensure_server()?;
            // Recompute after (re)start: a conversation id only lives inside the process that created it.
            let live_cid = if self.conversation_epoch == self.server_epoch {
                self.chat_conversation_id.clone()
            } else {
                None
            };
            self.retry_payload = live_cid
                .as_ref()
                .map(|_| (prior_turns.to_vec(), prompt.to_owned(), model.to_owned()));
            let server = self.server.as_mut().expect("server initialized");
            if let Some(r) = roots {
                server.sync_workspace_folders(r);
            }
            match server.chat_start(live_cid.as_deref(), prior_turns, prompt, model, self.chat_mode) {
                Ok(p) => return Ok(p),
                Err(e) if attempt == 0 && Self::is_dead_process_error(&e) => {
                    self.server = None;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    fn push_contexts_to_ui(&self) {
        let _ = post_chat_event(&json!({
            "type": "contexts",
            "contexts": self.attached_contexts
        }));
    }

    fn handle_open_chat(
        &mut self,
        view_id: &str,
        ctx: &Invocation,
        capture_context: bool,
    ) -> Result<Option<String>, Error> {
        if capture_context {
            self.context_dismissed = false;
            match resolve_active_editor_context(ctx, &self.last_editor_context) {
                Ok(Some(ec)) => {
                    self.last_editor_context = Some(ec.clone());
                    self.upsert_attached_context(ec);
                }
                Ok(None) => {}
                Err(Error::Denied(_)) => {
                    host::notify(
                        NotificationLevel::Warning,
                        "GitHub Copilot",
                        "Permission `editor.read` is required to attach selected code. Grant it in Settings › Plugins › GitHub Copilot.",
                    );
                }
                Err(_) => {}
            }
        }
        host::reveal_view(view_id)?;
        self.push_contexts_to_ui();
        Ok(None)
    }

    fn load_models_once(&mut self, force: bool) {
        if self.models_loaded && !force {
            return;
        }
        // Try persistent cache first on non-forced load for instant startup.
        if !force && self.chat_models.is_empty() {
            if let Ok(Some(cached)) = host::storage::get(STORAGE_MODELS_KEY) {
                if let Ok(models) = serde_json::from_str::<Vec<ChatModel>>(&cached) {
                    if !models.is_empty() {
                        self.chat_models = models;
                        self.models_loaded = true;
                        return;
                    }
                }
            }
        }

        self.models_loaded = true;
        let task = host::begin_task("Loading Copilot models...", true);
        if let Ok(models) = self.with_server(|s| s.list_chat_models(Some(&task))) {
            if let Some(def) = models.iter().find(|m| m.is_default) {
                self.chat_model = def.id.clone();
            } else if let Some(first) = models.first() {
                self.chat_model = first.id.clone();
            }
            if let Ok(serialized) = serde_json::to_string(&models) {
                let _ = host::storage::set(STORAGE_MODELS_KEY, &serialized);
            }
            self.chat_models = models;
        } else if self.chat_models.is_empty() {
            self.chat_models = vec![ChatModel {
                id: "auto".into(),
                name: "Auto".into(),
                vendor: Some("GitHub Copilot".into()),
                category: Some("auto".into()),
                price_label: "Auto (-10%)".into(),
                is_default: true,
            }];
        }
    }

    fn load_sessions_once(&mut self) {
        if self.sessions_loaded {
            return;
        }
        self.sessions_loaded = true;
        if let Ok(Some(raw)) = host::storage::get(STORAGE_SESSIONS_KEY) {
            if let Ok(mut list) = serde_json::from_str::<Vec<ChatSession>>(&raw) {
                list.sort_by(|a, b| b.updated_seq.cmp(&a.updated_seq));
                self.session_seq = list.iter().map(|s| s.updated_seq).max().unwrap_or(0);
                self.sessions = list;
            }
        }
    }

    fn save_active_session(&mut self) {
        self.load_sessions_once();
        if self.chat_history.is_empty() {
            return;
        }
        self.session_seq += 1;
        let sid = self
            .active_session_id
            .get_or_insert_with(|| format!("s-{}", self.session_seq))
            .clone();
        let title = self
            .chat_history
            .iter()
            .find(|m| m.role == "user")
            .map(|m| summarize_title(&m.text))
            .unwrap_or_else(|| "New Chat".to_owned());

        let updated = ChatSession {
            id: sid.clone(),
            title,
            conversation_id: self.chat_conversation_id.clone(),
            live_epoch: self.conversation_epoch,
            mode: self.chat_mode,
            model: self.chat_model.clone(),
            messages: self.chat_history.clone(),
            updated_seq: self.session_seq,
        };
        self.sessions.retain(|s| s.id != sid);
        self.sessions.insert(0, updated);
        if self.sessions.len() > MAX_SAVED_SESSIONS {
            self.sessions.truncate(MAX_SAVED_SESSIONS);
        }
        self.persist_sessions();
    }

    fn persist_sessions(&self) {
        if let Ok(raw) = serde_json::to_string(&self.sessions) {
            let _ = host::storage::set(STORAGE_SESSIONS_KEY, &raw);
        }
    }

    fn session_summaries_json(&self) -> Vec<Value> {
        self.sessions
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "model": s.model,
                    "messageCount": s.messages.len(),
                    "active": self.active_session_id.as_deref() == Some(s.id.as_str())
                })
            })
            .collect()
    }

    fn push_sessions_to_ui(&self) {
        let _ = post_chat_event(&json!({
            "type": "sessions",
            "sessions": self.session_summaries_json(),
            "activeSessionId": self.active_session_id
        }));
    }

    fn normalize_selected_model(&mut self) {
        if !self.chat_models.is_empty()
            && !self.chat_models.iter().any(|m| m.id == self.chat_model)
        {
            if let Some(def) = self.chat_models.iter().find(|m| m.is_default) {
                self.chat_model = def.id.clone();
            } else if let Some(first) = self.chat_models.first() {
                self.chat_model = first.id.clone();
            } else {
                self.chat_model = "auto".into();
            }
        }
    }

    fn handle_select_session(&mut self, id: &str) {
        self.load_sessions_once();
        self.abort_active_chat(None);
        let Some(sess) = self.sessions.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        self.active_session_id = Some(sess.id);
        self.chat_conversation_id = sess.conversation_id;
        self.conversation_epoch = sess.live_epoch;
        self.chat_model = sess.model;
        self.chat_mode = sess.mode;
        self.normalize_selected_model();
        self.chat_history = sess.messages;
        let _ = post_chat_event(&json!({
            "type": "init",
            "models": self.chat_models,
            "selectedModel": self.chat_model,
            "history": self.chat_history,
            "contexts": self.attached_contexts,
            "sessions": self.session_summaries_json(),
            "activeSessionId": self.active_session_id,
            "mode": self.chat_mode.as_str(),
            "busy": false
        }));
    }

    fn handle_delete_session(&mut self, id: &str) {
        self.load_sessions_once();
        let is_active = self.active_session_id.as_deref() == Some(id);
        let can_destroy_live = is_active && self.conversation_epoch == self.server_epoch && self.server.is_some();
        let removed_cid = self
            .sessions
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.conversation_id.clone());
        self.sessions.retain(|s| s.id != id);
        self.persist_sessions();

        if can_destroy_live {
            if let Some(cid) = removed_cid {
                let task = host::begin_task("Deleting Copilot session...", true);
                let _ = self.with_server(|s| s.destroy_conversation(&cid, Some(&task)));
            }
        }
        if is_active {
            self.abort_active_chat(None);
            self.active_session_id = None;
            self.chat_conversation_id = None;
            self.conversation_epoch = 0;
            self.chat_history.clear();
            let _ = post_chat_event(&json!({ "type": "cleared" }));
        }
        self.push_sessions_to_ui();
    }

    fn handle_chat_ready(&mut self, view_id: &str, ctx: &Invocation) {
        self.load_models_once(false);
        self.load_sessions_once();
        self.normalize_selected_model();
        if !self.context_dismissed && self.attached_contexts.is_empty() {
            if let Ok(Some(mut ec)) = resolve_active_editor_context(ctx, &self.last_editor_context) {
                self.last_editor_context = Some(ec.clone());
                ec.auto = !ec.is_selection;
                self.upsert_attached_context(ec);
            }
        }
        let payload = json!({
            "type": "init",
            "models": self.chat_models,
            "selectedModel": self.chat_model,
            "history": self.chat_history,
            "contexts": self.attached_contexts,
            "sessions": self.session_summaries_json(),
            "activeSessionId": self.active_session_id,
            "mode": self.chat_mode.as_str(),
            "busy": self.active_chat.is_some(),
            "streamingText": self.active_chat.as_ref().map(|p| p.full_text.as_str())
        });
        let _ = host::post_view_message(view_id, &payload.to_string());
    }

    fn set_chat_mode(&mut self, mode: ChatMode) {
        if self.chat_mode != mode {
            self.chat_mode = mode;
            let _ = host::storage::set(STORAGE_MODE_KEY, mode.as_str());
            let _ = post_chat_event(&json!({ "type": "mode", "mode": mode.as_str() }));
        }
    }

    fn handle_chat_send(
        &mut self,
        text: &str,
        model: Option<&str>,
        mode: Option<&str>,
        include_context: bool,
        session_id: Option<&str>,
        client_contexts: &[ClientContextRef],
        ctx: &Invocation,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        // If OpenIDEA idle-reclaimed the plugin while the WebView stayed open (or a view
        // sent a message for a different saved session), rehydrate that session from storage.
        if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
            if self.active_session_id.as_deref() != Some(sid) {
                self.load_sessions_once();
                if let Some(sess) = self.sessions.iter().find(|s| s.id == sid).cloned() {
                    self.active_session_id = Some(sess.id);
                    self.chat_conversation_id = sess.conversation_id;
                    self.conversation_epoch = sess.live_epoch;
                    self.chat_history = sess.messages;
                    self.chat_model = sess.model;
                    if mode.is_none() {
                        self.chat_mode = sess.mode;
                    }
                    host::log(
                        LogLevel::Info,
                        &format!(
                            "[copilot] rehydrated session {sid} ({} msgs)",
                            self.chat_history.len()
                        ),
                    );
                }
            }
        }
        if let Some(m) = mode {
            self.set_chat_mode(ChatMode::parse(m));
        }
        if self.chat_models.is_empty() {
            if let Ok(Some(cached)) = host::storage::get(STORAGE_MODELS_KEY) {
                if let Ok(models) = serde_json::from_str::<Vec<ChatModel>>(&cached) {
                    if !models.is_empty() {
                        self.chat_models = models;
                        self.models_loaded = true;
                    }
                }
            }
        }
        if let Some(m) = model.filter(|m| !m.is_empty()) {
            self.chat_model = m.to_owned();
        }
        self.normalize_selected_model();
        let active_model = self.chat_model.clone();

        // Rehydrate top-bar attached files/selections if the plugin was idle-reclaimed while the
        // WebView still displayed attached context chips. Selections must ONLY be restored from
        // their exact approved snippet (never by re-reading surrounding lines from disk).
        if include_context && self.attached_contexts.is_empty() && !client_contexts.is_empty() {
            let mut dropped_selection = false;
            for item in client_contexts {
                if item.is_selection {
                    if let Some(ref raw_snippet) = item.snippet {
                        let snippet = truncate_chars(raw_snippet, MAX_CONTEXT_CHARS);
                        if !snippet.trim().is_empty() {
                            let language = item
                                .language
                                .clone()
                                .filter(|l| !l.is_empty())
                                .unwrap_or_else(|| guess_language_from_path(&item.path).to_owned());
                            self.context_dismissed = false;
                            self.upsert_attached_context(EditorContext {
                                path: item.path.clone(),
                                language,
                                snippet,
                                is_selection: true,
                                start_line: item.start_line,
                                end_line: item.end_line,
                                auto: false,
                            });
                            continue;
                        }
                    }
                    dropped_selection = true;
                } else {
                    self.handle_attach_file(&item.path, item.start_line, item.end_line, ctx);
                }
            }
            self.push_contexts_to_ui();
            if dropped_selection {
                host::notify(
                    NotificationLevel::Warning,
                    "GitHub Copilot",
                    "Previously selected code could not be restored exactly after reload; please reselect and reattach it if needed.",
                );
            }
        }

        // Capture prior completed (user, assistant) turns before pushing the new user message,
        // in case we need to re-create a conversation after an IDE or language server restart.
        let prior_turns = build_prior_turns(&self.chat_history);

        // Resolve inline @path[:line[-endLine]] mentions for this turn without mutating the top attachment bar.
        let mut turn_contexts: Vec<EditorContext> = Vec::new();
        for (ref_path, sl, el) in extract_at_file_refs(trimmed) {
            if let Some(project) = resolve_project(ctx, Some(&ref_path)) {
                if let Some((resolved_path, content)) = read_project_file(&project, &ref_path) {
                    let snippet = match sl {
                        Some(s) => truncate_chars(
                            &slice_numbered_lines(&content, s, el.unwrap_or(s)),
                            MAX_CONTEXT_CHARS,
                        ),
                        None => truncate_chars(&content, MAX_CONTEXT_CHARS),
                    };
                    if !snippet.trim().is_empty() {
                        turn_contexts.push(EditorContext {
                            path: resolved_path.clone(),
                            language: guess_language_from_path(&resolved_path).to_owned(),
                            snippet,
                            is_selection: false,
                            auto: false,
                            start_line: sl,
                            end_line: el.or(sl),
                        });
                    }
                }
            }
        }

        let mut all_contexts: Vec<&EditorContext> = Vec::new();
        if include_context {
            for ec in &self.attached_contexts {
                all_contexts.push(ec);
            }
        }
        for ec in &turn_contexts {
            if !all_contexts.iter().any(|c| c.path == ec.path && c.start_line == ec.start_line && c.end_line == ec.end_line) {
                all_contexts.push(ec);
            }
        }

        let prompt = if !all_contexts.is_empty() {
            let mut out = String::from(trimmed);
            for ec in all_contexts {
                let loc = match (ec.start_line, ec.end_line) {
                    (Some(s), Some(e)) if e > s => format!("{}:{s}-{e}", ec.path),
                    (Some(s), _) => format!("{}:{s}", ec.path),
                    _ => ec.path.clone(),
                };
                out.push_str(&format!(
                    "\n\nContext ({loc}, {}):\n```{}\n{}\n```",
                    if ec.is_selection { "selection" } else { "file" },
                    ec.language,
                    ec.snippet
                ));
            }
            out
        } else {
            trimmed.to_owned()
        };

        self.chat_history.push(ChatMessage {
            role: "user".into(),
            text: trimmed.to_owned(),
            model: None,
            credits: None,
        });
        self.save_active_session();
        self.push_sessions_to_ui();

        // Cancel any lingering previous stream before starting a new one.
        self.abort_active_chat(None);

        // Keep sidebar and popup in sync if both are open.
        let _ = post_chat_event(&json!({
            "type": "turn-started",
            "text": trimmed
        }));

        let roots = collect_project_roots(ctx);
        match self.start_chat_request(Some(&roots), &prior_turns, &prompt, &active_model) {
            Ok(pending) => {
                self.active_chat = Some(pending);
                // Immediately poll once in case data arrived synchronously, then schedule timer.
                self.poll_active_chat();
            }
            Err(e) => {
                let _ = post_chat_event(&json!({
                    "type": "error",
                    "message": e.to_string()
                }));
            }
        }
    }

    fn poll_active_chat(&mut self) {
        let Some(mut pending) = self.active_chat.take() else {
            return;
        };
        let Some(server) = self.server.as_mut() else {
            let _ = post_chat_event(&json!({
                "type": "error",
                "message": "Copilot language server stopped."
            }));
            return;
        };

        match server.chat_poll(&mut pending) {
            Ok(ChatPollOutcome::Pending { deltas }) => {
                for delta in deltas {
                    let _ = post_chat_event(&json!({ "type": "delta", "text": delta }));
                }
                self.active_chat = Some(pending);
                if let Err(e) = host::schedule(CHAT_POLL_TIMER_ID, CHAT_POLL_INTERVAL_MS) {
                    host::log(
                        LogLevel::Warn,
                        &format!("[copilot] schedule({CHAT_POLL_TIMER_ID}, {CHAT_POLL_INTERVAL_MS}) failed: {e}"),
                    );
                    self.active_chat = None;
                    let _ = post_chat_event(&json!({
                        "type": "error",
                        "message": format!("Failed to schedule chat poll: {e}")
                    }));
                }
            }
            Ok(ChatPollOutcome::Done { deltas, reply }) => {
                for delta in deltas {
                    let _ = post_chat_event(&json!({ "type": "delta", "text": delta }));
                }
                host::log(
                    LogLevel::Info,
                    &format!(
                        "[copilot] chat_done cid={} chars={} model={:?}",
                        reply.conversation_id,
                        reply.text.len(),
                        reply.model_name
                    ),
                );
                self.chat_conversation_id = Some(reply.conversation_id);
                self.conversation_epoch = self.server_epoch;
                self.retry_payload = None;
                let model_label = reply.model_name.clone();
                let credits = reply.credits.clone();
                self.chat_history.push(ChatMessage {
                    role: "assistant".into(),
                    text: reply.text,
                    model: model_label.clone(),
                    credits: credits.clone(),
                });
                self.save_active_session();
                self.push_sessions_to_ui();
                let _ = post_chat_event(&json!({
                    "type": "done",
                    "modelName": model_label,
                    "credits": credits
                }));
            }
            Err(e) => {
                host::log(LogLevel::Warn, &format!("[copilot] chat_poll failed: {e}"));
                if Self::is_dead_process_error(&e) {
                    self.server = None;
                }
                // The server forgot this conversation (expired / restarted): recreate it once
                // with the locally kept turns instead of failing the user's message.
                if e.to_string().contains("Conversation not found") {
                    self.chat_conversation_id = None;
                    self.conversation_epoch = 0;
                    if let Some((prior, prompt, model)) = self.retry_payload.take() {
                        host::log(LogLevel::Info, "[copilot] conversation expired; recreating with history");
                        match self.start_chat_request(None, &prior, &prompt, &model) {
                            Ok(p) => {
                                self.active_chat = Some(p);
                                self.poll_active_chat();
                                return;
                            }
                            Err(e2) => {
                                let _ = post_chat_event(&json!({ "type": "error", "message": e2.to_string() }));
                                return;
                            }
                        }
                    }
                }
                self.retry_payload = None;
                let _ = post_chat_event(&json!({
                    "type": "error",
                    "message": e.to_string()
                }));
            }
        }
    }

    fn handle_chat_stop(&mut self) {
        host::cancel_schedule(CHAT_POLL_TIMER_ID);
        if let Some(pending) = self.active_chat.take() {
            if let Some(server) = self.server.as_mut() {
                server.chat_cancel(pending.req_id);
            }
            if !pending.full_text.is_empty() {
                self.chat_history.push(ChatMessage {
                    role: "assistant".into(),
                    text: pending.full_text,
                    model: Some(format!("{} (stopped)", self.chat_model)),
                    credits: None,
                });
                self.save_active_session();
                self.push_sessions_to_ui();
            }
        }
        let _ = post_chat_event(&json!({
            "type": "done",
            "stopped": true
        }));
    }

    fn handle_chat_new(&mut self) {
        host::cancel_schedule(CHAT_POLL_TIMER_ID);
        if let Some(pending) = self.active_chat.take() {
            if let Some(server) = self.server.as_mut() {
                server.chat_cancel(pending.req_id);
            }
        }
        // Keep previous conversation in saved session history instead of deleting it.
        self.save_active_session();
        self.active_session_id = None;
        self.chat_conversation_id = None;
        self.conversation_epoch = 0;
        self.chat_history.clear();
        self.attached_contexts.clear();
        self.context_dismissed = true;
        let _ = post_chat_event(&json!({ "type": "cleared" }));
        self.push_sessions_to_ui();
    }

    fn handle_search_files(&self, query: &str, ctx: &Invocation) {
        let q = query.trim().to_ascii_lowercase();
        let mut results: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // 1. Prioritize currently open editors.
        if let Ok(editors) = host::open_editors() {
            for ed in editors {
                if (q.is_empty() || ed.path.to_ascii_lowercase().contains(&q))
                    && seen.insert(ed.path.clone())
                {
                    results.push(ed.path);
                }
            }
        }

        // 2. Search project files via project.read.
        if let Some(project) = resolve_project(ctx, None) {
            let glob = if q.is_empty() {
                "**/*".to_owned()
            } else {
                format!("**/*{q}*")
            };
            match project.find_files(&glob, 20) {
                Ok(files) => {
                    for f in files {
                        if seen.insert(f.clone()) {
                            results.push(f);
                            if results.len() >= 15 {
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    host::log(LogLevel::Warn, &format!("[copilot] find_files failed: {e}"));
                }
            }
        } else {
            host::log(LogLevel::Warn, "[copilot] search-files: no open project found");
        }

        host::log(
            LogLevel::Info,
            &format!("[copilot] search-files query={query:?} -> {} results", results.len()),
        );

        let _ = post_chat_event(&json!({
            "type": "file-results",
            "query": query,
            "files": results
        }));
    }

    fn handle_attach_file(
        &mut self,
        raw_path: &str,
        start_line: Option<u32>,
        end_line: Option<u32>,
        ctx: &Invocation,
    ) {
        let (parsed_path, parsed_sl, parsed_el) = parse_file_ref(raw_path);
        let sl = start_line.or(parsed_sl);
        let el = end_line.or(parsed_el).or(sl);
        if parsed_path.is_empty() {
            return;
        }
        let Some(project) = resolve_project(ctx, Some(&parsed_path)) else {
            host::log(LogLevel::Warn, &format!("[copilot] attach-file: no project for {parsed_path}"));
            return;
        };
        let Some((resolved_path, content)) = read_project_file(&project, &parsed_path) else {
            host::log(LogLevel::Warn, &format!("[copilot] attach-file read_file({parsed_path}) failed"));
            return;
        };
        let snippet = match sl {
            Some(s) => truncate_chars(&slice_numbered_lines(&content, s, el.unwrap_or(s)), MAX_CONTEXT_CHARS),
            None => truncate_chars(&content, MAX_CONTEXT_CHARS),
        };
        if !snippet.trim().is_empty() {
            self.context_dismissed = false;
            self.upsert_attached_context(EditorContext {
                path: resolved_path.clone(),
                language: guess_language_from_path(&resolved_path).to_owned(),
                snippet,
                is_selection: false,
                auto: false,
                start_line: sl,
                end_line: el,
            });
            self.push_contexts_to_ui();
        }
    }

    fn handle_open_file(
        &self,
        raw_path: &str,
        line: Option<u32>,
        end_line: Option<u32>,
        ctx: &Invocation,
    ) {
        let (parsed_path, parsed_sl, parsed_el) = parse_file_ref(raw_path);
        let sl = line.or(parsed_sl);
        let el = end_line.or(parsed_el).or(sl);
        if parsed_path.is_empty() {
            return;
        }
        let resolved = self.resolve_file_path(&parsed_path, ctx);
        let selection = sl.map(|l| {
            let s0 = l.saturating_sub(1);
            let e0 = el.unwrap_or(l).saturating_sub(1).max(s0);
            Range::new(Position::new(s0, 0), Position::new(e0, 0))
        });

        if let Err(e) = host::open_editor(&resolved, selection) {
            if let Some(l) = sl {
                if let Err(e2) = host::open_location(&resolved, l, 1) {
                    host::log(
                        LogLevel::Warn,
                        &format!("[copilot] open-file({resolved}:{l}) failed: open_editor={e}, open_location={e2}"),
                    );
                }
            } else {
                host::log(
                    LogLevel::Warn,
                    &format!("[copilot] open-file({resolved}) failed: {e}"),
                );
            }
        }
    }

    fn resolve_file_path(&self, path: &str, ctx: &Invocation) -> String {
        // 1. Check already-attached contexts (handles basename or relative path).
        if let Some(ec) = self
            .attached_contexts
            .iter()
            .find(|c| c.path == path || c.path.ends_with(&format!("/{path}")))
        {
            return ec.path.clone();
        }
        // 2. Check open editors.
        if let Ok(editors) = host::open_editors() {
            if let Some(ed) = editors
                .iter()
                .find(|e| e.path == path || e.path.ends_with(&format!("/{path}")))
            {
                return ed.path.clone();
            }
        }
        // 3. Resolve relative to project root or via find_files.
        if let Some(project) = resolve_project(ctx, Some(path)) {
            if path.starts_with('/') {
                return path.to_owned();
            }
            if let Ok(root) = project.root() {
                let joined = format!("{}/{}", root.trim_end_matches('/'), path.trim_start_matches("./"));
                if project.read_file(&joined).is_ok() {
                    return joined;
                }
            }
            if project.read_file(path).is_ok() {
                return path.to_owned();
            }
            if let Ok(mut found) = project.find_files(&format!("**/{}", path.trim_start_matches("./")), 1) {
                if let Some(first) = found.pop() {
                    return first;
                }
            }
        }
        path.to_owned()
    }

    fn handle_toggle(&mut self) -> Result<Option<String>, Error> {
        self.enabled = !self.enabled;
        let _ = host::storage::set(
            STORAGE_ENABLED_KEY,
            if self.enabled { "true" } else { "false" },
        );
        self.update_status_bar();
        host::notify(
            NotificationLevel::Info,
            "GitHub Copilot",
            if self.enabled {
                "Inline completion enabled."
            } else {
                "Inline completion disabled."
            },
        );
        Ok(None)
    }
}

impl<T: Transport + 'static> Plugin for CopilotPlugin<T> {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        self.chat_mode = host::storage::get(STORAGE_MODE_KEY)
            .ok()
            .flatten()
            .map(|m| ChatMode::parse(&m))
            .unwrap_or_default();
        self.enabled = host::storage::get(STORAGE_ENABLED_KEY)
            .ok()
            .flatten()
            .map(|v| v != "false")
            .unwrap_or(true);
        if let Err(e) = host::subscribe(EventKind::FileClosed) {
            host::log(LogLevel::Warn, &format!("[copilot] subscribe(FileClosed) failed: {e}"));
        }
        if let Err(e) = host::subscribe(EventKind::EditorFocused) {
            host::log(LogLevel::Warn, &format!("[copilot] subscribe(EditorFocused) failed: {e}"));
        }

        // Warm up server on startup (~0.5s); checkStatus is deferred to avoid startup delays.
        if let Err(e) = self.ensure_server() {
            host::log(LogLevel::Warn, &format!("[copilot] activate ensure_server failed: {e}"));
            if matches!(e, Error::NotFound(_)) {
                host::notify(
                    NotificationLevel::Warning,
                    "GitHub Copilot",
                    "copilot-language-server not found on PATH. Install it with: npm install -g @github/copilot-language-server",
                );
            }
        }
        self.update_status_bar();
        Ok(())
    }

    fn deactivate(&mut self) {
        self.abort_active_chat(None);
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
        host::remove_status_item(STATUS_ITEM_ID);
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "sign-in" => self.handle_sign_in(),
            "sign-out" => self.handle_sign_out(),
            "status" => self.handle_status(),
            "toggle" => self.handle_toggle(),
            "open-chat-popup" => self.handle_open_chat(CHAT_POPUP_ID, ctx, true),
            "open-chat" => self.handle_open_chat(CHAT_VIEW_ID, ctx, false),
            "ask-selection" => self.handle_open_chat(CHAT_POPUP_ID, ctx, true),
            "restart" => {
                self.restart_server()?;
                host::notify(
                    NotificationLevel::Info,
                    "GitHub Copilot",
                    "Copilot language server restarted.",
                );
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("unknown command: {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        for event in events {
            match event {
                Event::Timer(id) if id == CHAT_POLL_TIMER_ID => {
                    self.poll_active_chat();
                }
                Event::EditorFocused(path) => {
                    let ec = if path.is_some() {
                        resolve_active_editor_context(ctx, &None).ok().flatten()
                    } else {
                        None
                    };
                    if let Some(ref current) = ec {
                        self.last_editor_context = Some(current.clone());
                    }
                    if !self.context_dismissed {
                        if let Some(current) = ec {
                            // Replace auto-attached non-selection file or add active file.
                            self.attached_contexts.retain(|c| !c.auto);
                            let mut current = current;
                            current.auto = true;
                            self.upsert_attached_context(current);
                            self.push_contexts_to_ui();
                        }
                    }
                }
                Event::Other { kind, data } if kind == "file-closed" => {
                    if let Some(server) = self.server.as_mut() {
                        if let Ok(path) = serde_json::from_str::<String>(data) {
                            server.close_document(&path);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl<T: Transport> Providers for CopilotPlugin<T> {
    fn inline_completion(&mut self, doc: &Document, at: Position) -> Option<InlineSuggestion> {
        if !self.enabled || self.consecutive_failures >= 3 {
            return None;
        }
        if matches!(self.auth_status, Some(AuthStatus::NotSignedIn)) {
            return None;
        }

        for attempt in 0..2 {
            if let Err(e) = self.ensure_server() {
                if matches!(e, Error::Cancelled) {
                    return None;
                }
                self.consecutive_failures += 1;
                host::log(
                    LogLevel::Warn,
                    &format!("[copilot] failed to start copilot-language-server: {e}"),
                );
                return None;
            }

            match self.server.as_mut()?.inline_completion(doc, at) {
                Ok(suggestion) => {
                    self.consecutive_failures = 0;
                    match &suggestion {
                        Some(s) => host::log(
                            LogLevel::Info,
                            &format!(
                                "[copilot] inline completion ({} chars) at {}:{} ({})",
                                s.insert_text.len(),
                                at.line,
                                at.character,
                                doc.language
                            ),
                        ),
                        None => host::log(
                            LogLevel::Info,
                            &format!(
                                "[copilot] inline completion empty at {}:{} ({})",
                                at.line,
                                at.character,
                                doc.language
                            ),
                        ),
                    }
                    return suggestion;
                }
                Err(Error::Cancelled) => return None,
                Err(e) => {
                    let msg = e.to_string();
                    host::log(LogLevel::Warn, &format!("[copilot] inlineCompletion failed: {msg}"));
                    let dead = Self::is_dead_process_error(&e);
                    if dead {
                        self.server = None;
                        if attempt == 0 {
                            continue;
                        }
                        self.consecutive_failures += 1;
                    }
                    return None;
                }
            }
        }
        None
    }
}

impl<T: Transport + 'static> Views for CopilotPlugin<T> {
    fn render(&mut self, view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        if view == CHAT_VIEW_ID || view == CHAT_POPUP_ID {
            Ok(View::new(Body::Message("Copilot Chat".into())))
        } else {
            Err(Error::NotFound(format!("unknown view: {view}")))
        }
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view != CHAT_VIEW_ID && view != CHAT_POPUP_ID {
            return Err(Error::NotFound(format!("unknown view: {view}")));
        }
        if let ViewEvent::Message(raw) = event {
            let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
                return Ok(());
            };
            match msg.get("type").and_then(Value::as_str).unwrap_or("") {
                "ready" => self.handle_chat_ready(view, ctx),
                "send" => {
                    let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
                    let model = msg.get("model").and_then(Value::as_str);
                    let mode = msg.get("mode").and_then(Value::as_str);
                    let include_ctx = msg
                        .get("includeContext")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let session_id = msg.get("sessionId").and_then(Value::as_str);
                    let client_contexts: Vec<ClientContextRef> = msg
                        .get("contexts")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|item| {
                                    let path = item.get("path").and_then(Value::as_str)?.to_owned();
                                    let language = item.get("language").and_then(Value::as_str).map(ToOwned::to_owned);
                                    let is_selection = item
                                        .get("isSelection")
                                        .or_else(|| item.get("is_selection"))
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let snippet = item.get("snippet").and_then(Value::as_str).map(ToOwned::to_owned);
                                    let start_line = item.get("startLine").and_then(Value::as_u64).map(|v| v as u32);
                                    let end_line = item.get("endLine").and_then(Value::as_u64).map(|v| v as u32);
                                    Some(ClientContextRef {
                                        path,
                                        language,
                                        is_selection,
                                        snippet,
                                        start_line,
                                        end_line,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    self.handle_chat_send(text, model, mode, include_ctx, session_id, &client_contexts, ctx);
                }
                "stop" => self.handle_chat_stop(),
                "new-chat" => self.handle_chat_new(),
                "set-mode" => {
                    if let Some(m) = msg.get("mode").and_then(Value::as_str) {
                        self.set_chat_mode(ChatMode::parse(m));
                    }
                }
                "select-session" => {
                    if let Some(id) = msg.get("id").and_then(Value::as_str) {
                        self.handle_select_session(id);
                    }
                }
                "delete-session" => {
                    if let Some(id) = msg.get("id").and_then(Value::as_str) {
                        self.handle_delete_session(id);
                    }
                }
                "clear-context" => {
                    self.attached_contexts.clear();
                    self.context_dismissed = true;
                    self.push_contexts_to_ui();
                }
                "remove-context" => {
                    if let Some(path) = msg.get("path").and_then(Value::as_str) {
                        let sl = msg.get("startLine").and_then(Value::as_u64).map(|v| v as u32);
                        let el = msg.get("endLine").and_then(Value::as_u64).map(|v| v as u32);
                        self.attached_contexts.retain(|c| {
                            !(c.path == path && (sl.is_none() || (c.start_line == sl && c.end_line == el)))
                        });
                    }
                    if self.attached_contexts.is_empty() {
                        self.context_dismissed = true;
                    }
                    self.push_contexts_to_ui();
                }
                "refresh-context" => {
                    self.context_dismissed = false;
                    if let Ok(Some(ec)) =
                        resolve_active_editor_context(ctx, &self.last_editor_context)
                    {
                        self.last_editor_context = Some(ec.clone());
                        self.upsert_attached_context(ec);
                    }
                    self.push_contexts_to_ui();
                }
                "search-files" => {
                    let q = msg.get("query").and_then(Value::as_str).unwrap_or("");
                    self.handle_search_files(q, ctx);
                }
                "attach-file" => {
                    if let Some(path) = msg.get("path").and_then(Value::as_str) {
                        let sl = msg.get("startLine").and_then(Value::as_u64).map(|v| v as u32);
                        let el = msg.get("endLine").and_then(Value::as_u64).map(|v| v as u32);
                        self.handle_attach_file(path, sl, el, ctx);
                    }
                }
                "open-file" => {
                    if let Some(path) = msg.get("path").and_then(Value::as_str) {
                        let line = msg.get("line").and_then(Value::as_u64).map(|v| v as u32);
                        let end_line = msg.get("endLine").and_then(Value::as_u64).map(|v| v as u32);
                        self.handle_open_file(path, line, end_line, ctx);
                    }
                }
                "refresh-models" => {
                    self.load_models_once(true);
                    let _ = post_chat_event(&json!({
                        "type": "models",
                        "models": self.chat_models,
                        "selectedModel": self.chat_model
                    }));
                }
                "copy" => {
                    let id = msg.get("id").and_then(Value::as_u64);
                    let ok = msg
                        .get("text")
                        .and_then(Value::as_str)
                        .map(|t| host::copy_to_clipboard(t).is_ok())
                        .unwrap_or(false);
                    if !ok {
                        host::notify(
                            NotificationLevel::Warning,
                            "GitHub Copilot",
                            "Clipboard permission is not granted. Enable `clipboard` in Settings › Plugins › GitHub Copilot.",
                        );
                    }
                    let resp = json!({ "type": "copy-result", "id": id, "ok": ok });
                    let _ = host::post_view_message(view, &resp.to_string());
                }
                "open-url" => {
                    if let Some(url) = msg.get("url").and_then(Value::as_str) {
                        if url.starts_with("https://") || url.starts_with("http://") {
                            let _ = host::open_url(url);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn build_prior_turns(history: &[ChatMessage]) -> Vec<(String, String)> {
    let mut turns = Vec::new();
    let mut pending_user: Option<String> = None;
    for m in history {
        if m.role == "user" {
            pending_user = Some(m.text.clone());
        } else if m.role == "assistant" {
            if let Some(req) = pending_user.take() {
                if !m.text.trim().is_empty() {
                    turns.push((req, m.text.clone()));
                }
            }
        }
    }
    turns
}

fn post_chat_event(payload: &Value) -> Result<(), Error> {
    let text = payload.to_string();
    let r1 = host::post_view_message(CHAT_VIEW_ID, &text);
    let r2 = host::post_view_message(CHAT_POPUP_ID, &text);
    r1.or(r2)
}

fn resolve_project(ctx: &Invocation, path: Option<&str>) -> Option<Project> {
    if let Some(p) = path.and_then(host::project_of) {
        return Some(p);
    }
    if let Some(p) = ctx.project() {
        return Some(p);
    }
    if let Some(p) = host::invoking_project() {
        return Some(p);
    }
    host::projects().ok().and_then(|v| v.into_iter().next())
}

fn collect_project_roots(ctx: &Invocation) -> Vec<String> {
    let mut roots = Vec::new();
    if let Some(p) = ctx.project() {
        if let Ok(r) = p.root() {
            roots.push(r);
        }
    }
    if let Some(p) = host::invoking_project() {
        if let Ok(r) = p.root() {
            if !roots.contains(&r) {
                roots.push(r);
            }
        }
    }
    if let Ok(projects) = host::projects() {
        for p in projects {
            if let Ok(r) = p.root() {
                if !roots.contains(&r) {
                    roots.push(r);
                }
            }
        }
    }
    roots
}

fn resolve_active_editor_context(
    ctx: &Invocation,
    fallback: &Option<EditorContext>,
) -> Result<Option<EditorContext>, Error> {
    if let Some(ec) = extract_editor_context(ctx)? {
        return Ok(Some(ec));
    }
    if let Ok(editors) = host::open_editors() {
        let target = editors.iter().find(|e| e.active).or_else(|| editors.first());
        if let Some(ed) = target {
            if let Some(project) = resolve_project(ctx, Some(&ed.path)) {
                if let Ok(text) = project.read_file(&ed.path) {
                    let trimmed = truncate_chars(&text, MAX_CONTEXT_CHARS);
                    if !trimmed.trim().is_empty() {
                        return Ok(Some(EditorContext {
                            path: ed.path.clone(),
                            language: ed.language.clone(),
                            snippet: trimmed,
                            is_selection: false,
                            auto: false,
                            start_line: None,
                            end_line: None,
                        }));
                    }
                }
            }
        }
    }
    Ok(fallback.clone())
}

fn parse_file_ref(raw: &str) -> (String, Option<u32>, Option<u32>) {
    let trimmed = raw.trim().trim_start_matches('@').trim();
    if trimmed.is_empty() {
        return (String::new(), None, None);
    }
    if let Some((path_part, loc_part)) = trimmed.rsplit_once(':') {
        if !path_part.is_empty() {
            if let Some((s, e)) = loc_part.split_once('-') {
                if let (Ok(sl), Ok(el)) = (s.parse::<u32>(), e.parse::<u32>()) {
                    if sl > 0 {
                        return (path_part.to_owned(), Some(sl), Some(el.max(sl)));
                    }
                }
            } else if let Ok(sl) = loc_part.parse::<u32>() {
                if sl > 0 {
                    return (path_part.to_owned(), Some(sl), Some(sl));
                }
            }
        }
    }
    (trimmed.to_owned(), None, None)
}

fn extract_at_file_refs(text: &str) -> Vec<(String, Option<u32>, Option<u32>)> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let Some(rest) = token.strip_prefix('@') else {
            continue;
        };
        let cleaned = rest.trim_end_matches(|c: char| matches!(c, ',' | '.' | ';' | '!' | '?' | ')' | ']' | '`'));
        let (path, sl, el) = parse_file_ref(cleaned);
        if !path.is_empty() && (path.contains('/') || path.contains('.')) {
            out.push((path, sl, el));
        }
    }
    out
}

fn read_project_file(project: &Project, path: &str) -> Option<(String, String)> {
    let root = project.root().ok();
    if let Ok(content) = project.read_file(path) {
        let canonical = if path.starts_with('/') {
            path.to_owned()
        } else if let Some(ref r) = root {
            format!("{}/{}", r.trim_end_matches('/'), path.trim_start_matches("./"))
        } else {
            path.to_owned()
        };
        return Some((canonical, content));
    }
    if !path.starts_with('/') {
        let rel = path.trim_start_matches("./");
        if let Some(ref r) = root {
            let joined = format!("{}/{}", r.trim_end_matches('/'), rel);
            if let Ok(content) = project.read_file(&joined) {
                return Some((joined, content));
            }
        }
        if let Ok(mut found) = project.find_files(&format!("**/{rel}"), 1) {
            if let Some(first) = found.pop() {
                if let Ok(content) = project.read_file(&first) {
                    return Some((first, content));
                }
            }
        }
    }
    None
}

fn slice_numbered_lines(content: &str, start_line: u32, end_line: u32) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    if lines.is_empty() {
        return String::new();
    }
    let total = lines.len();
    let s = (start_line.max(1) as usize).min(total);
    let e = (end_line.max(start_line) as usize).min(total);
    let pad_before = if s == e { 15 } else { 5 };
    let pad_after = if s == e { 25 } else { 10 };
    let from = s.saturating_sub(pad_before).max(1);
    let to = (e + pad_after).min(total);

    let mut out = String::new();
    for idx in from..=to {
        let marker = if idx >= s && idx <= e { ">" } else { " " };
        out.push_str(&format!("{marker}{idx:>4} | {}\n", lines[idx - 1]));
    }
    out
}

fn summarize_title(text: &str) -> String {
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = one_line.trim();
    if trimmed.is_empty() {
        return "New Chat".to_owned();
    }
    let mut out = String::new();
    for (i, ch) in trimmed.chars().enumerate() {
        if i >= 48 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn guess_language_from_path(path: &str) -> &str {
    match path.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "go" => "go",
        "rs" => "rust",
        "php" => "php",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" => "javascript",
        "py" => "python",
        "java" => "java",
        "kt" => "kotlin",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" => "markdown",
        "sql" => "sql",
        "sh" | "zsh" | "bash" => "shellscript",
        "html" => "html",
        "css" => "css",
        _ => "plaintext",
    }
}

fn extract_editor_context(ctx: &Invocation) -> Result<Option<EditorContext>, Error> {
    let Some(editor) = ctx.editor() else {
        return Ok(None);
    };
    let doc = editor.document()?;
    let path = editor.path();
    let language = editor.language();
    let selections = editor.selections().unwrap_or_default();

    let (snippet, is_selection, start_line, end_line) =
        if let Some(sel) = selections.iter().find(|r| !r.is_empty()) {
            (
                slice_utf16_range(&doc.text, *sel),
                true,
                Some(sel.start.line + 1),
                Some(sel.end.line + 1),
            )
        } else {
            (doc.text.clone(), false, None, None)
        };

    let trimmed = truncate_chars(&snippet, MAX_CONTEXT_CHARS);
    if trimmed.trim().is_empty() {
        return Ok(None);
    }

    Ok(Some(EditorContext {
        path,
        language,
        snippet: trimmed,
        is_selection,
        start_line,
        end_line,
        auto: false,
    }))
}

fn slice_utf16_range(text: &str, range: Range) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let start_line = (range.start.line as usize).min(lines.len().saturating_sub(1));
    let end_line = (range.end.line as usize).min(lines.len().saturating_sub(1));
    if lines.is_empty() || start_line > end_line {
        return String::new();
    }
    if start_line == end_line {
        let line = lines[start_line];
        let s = utf16_col_to_byte(line, range.start.character);
        let e = utf16_col_to_byte(line, range.end.character);
        return line.get(s.min(e)..s.max(e)).unwrap_or("").to_owned();
    }
    let mut out = String::new();
    let first = lines[start_line];
    let s = utf16_col_to_byte(first, range.start.character);
    out.push_str(first.get(s..).unwrap_or(""));
    for line in &lines[(start_line + 1)..end_line] {
        out.push('\n');
        out.push_str(line);
    }
    let last = lines[end_line];
    let e = utf16_col_to_byte(last, range.end.character);
    out.push('\n');
    out.push_str(last.get(..e).unwrap_or(""));
    out
}

fn utf16_col_to_byte(line: &str, col: u32) -> usize {
    let mut seen = 0u32;
    for (idx, ch) in line.char_indices() {
        if seen >= col {
            return idx;
        }
        seen += ch.len_utf16() as u32;
    }
    line.len()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n... (truncated)");
    out
}

type DefaultCopilotPlugin = CopilotPlugin<HostTransport>;
register_plugin!(DefaultCopilotPlugin, providers, views);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::tests::{frame, MockTransport};
    use openidea_plugin::host::Chunk;
    use openidea_plugin::mock::MockHost;
    use serde_json::{json, Value};

    fn mock_server_signed_in() -> Result<CopilotServer<MockTransport>, Error> {
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "initialize" => json!({}),
                "checkStatus" => json!({ "status": "OK", "user": "jacky" }),
                "signIn" => json!({ "status": "AlreadySignedIn", "user": "jacky" }),
                "signOut" => json!({}),
                "textDocument/inlineCompletion" => json!({
                    "items": [{ "insertText": "fmt.Println(\"ok\")" }]
                }),
                _ => json!(null),
            };
            out.push_back(Ok(Chunk {
                stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                stderr: String::new(),
                status: None,
            }));
        });
        CopilotServer::from_transport(transport)
    }

    fn mock_server_device_flow() -> Result<CopilotServer<MockTransport>, Error> {
        let transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "initialize" => json!({}),
                "signIn" => json!({
                    "status": "PromptUserDeviceFlow",
                    "userCode": "WXYZ-9999",
                    "verificationUri": "https://github.com/login/device",
                    "command": { "command": "github.copilot.finishDeviceFlow", "arguments": [] }
                }),
                "workspace/executeCommand" => json!({}),
                "checkStatus" => json!({ "status": "OK", "user": "jacky" }),
                _ => json!(null),
            };
            out.push_back(Ok(Chunk {
                stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                stderr: String::new(),
                status: None,
            }));
        });
        CopilotServer::from_transport(transport)
    }

    fn mock_server_missing_binary() -> Result<CopilotServer<MockTransport>, Error> {
        Err(Error::NotFound("copilot-language-server".into()))
    }

    fn menu_commands(host: &MockHost) -> Vec<String> {
        host.status_menu(STATUS_ITEM_ID)
            .into_iter()
            .filter_map(|e| match e {
                StatusMenuEntry::Action { command, .. } => Some(command),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn activate_deactivate_and_missing_binary_warning() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_missing_binary);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        assert!(host.subscriptions().contains(&EventKind::FileClosed));
        assert!(host
            .notifications()
            .iter()
            .any(|n| n.body.contains("npm install -g @github/copilot-language-server")));

        plugin.deactivate();
        assert!(!host.status_items().contains_key(STATUS_ITEM_ID));
    }

    #[test]
    fn status_menu_hides_sign_in_when_signed_in_and_hides_sign_out_when_signed_out() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_signed_in);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        // Check status -> transitions to SignedIn(jacky)
        plugin.run_command("status", &host.invocation(), None).unwrap();
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot (jacky)");
        let cmds = menu_commands(&host);
        assert!(!cmds.contains(&"sign-in".to_owned()));
        assert!(cmds.contains(&"sign-out".to_owned()));
        assert!(cmds.contains(&"status".to_owned()));

        // Sign out -> transitions to NotSignedIn
        plugin.run_command("sign-out", &host.invocation(), None).unwrap();
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot (Sign In)");
        let cmds = menu_commands(&host);
        assert!(cmds.contains(&"sign-in".to_owned()));
        assert!(!cmds.contains(&"sign-out".to_owned()));
    }

    #[test]
    fn toggle_persists_state_and_disables_completions() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_signed_in);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        let doc = Document {
            path: "/tmp/a.go".into(),
            language: "go".into(),
            version: 1,
            text: "package main\n".into(),
        };
        assert!(plugin.inline_completion(&doc, Position::new(0, 5)).is_some());

        // Toggle off
        plugin.run_command("toggle", &host.invocation(), None).unwrap();
        assert_eq!(host.storage().get(STORAGE_ENABLED_KEY).map(String::as_str), Some("false"));
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot (Off)");
        assert!(plugin.inline_completion(&doc, Position::new(0, 5)).is_none());

        // Toggle back on
        plugin.run_command("toggle", &host.invocation(), None).unwrap();
        assert_eq!(host.storage().get(STORAGE_ENABLED_KEY).map(String::as_str), Some("true"));
        assert!(plugin.inline_completion(&doc, Position::new(0, 5)).is_some());
    }

    #[test]
    fn sign_in_device_flow_copies_code_opens_url_and_cancels_cleanly() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_device_flow);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        // User cancels confirm dialog
        host.answer_next_prompt(None);
        let err = plugin.run_command("sign-in", &host.invocation(), None).unwrap_err();
        assert_eq!(err, Error::Cancelled);
        assert_eq!(host.clipboard().as_deref(), Some("WXYZ-9999"));
        assert!(host.opened_urls().is_empty());

        // User confirms dialog
        host.answer_next_prompt(Some(&[]));
        plugin.run_command("sign-in", &host.invocation(), None).unwrap();
        assert_eq!(host.opened_urls(), vec!["https://github.com/login/device".to_owned()]);
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot (jacky)");
    }

    #[test]
    fn restart_unknown_command_and_file_closed_event() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_signed_in);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        plugin.run_command("restart", &host.invocation(), None).unwrap();
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot (jacky)");

        let err = plugin.run_command("nope", &host.invocation(), None).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));

        let doc = Document {
            path: "/tmp/close_me.go".into(),
            language: "go".into(),
            version: 1,
            text: "package main\n".into(),
        };
        let _ = plugin.inline_completion(&doc, Position::new(0, 1));
        plugin.handle_events(
            &[Event::Other {
                kind: "file-closed".into(),
                data: "\"/tmp/close_me.go\"".into(),
            }],
            &host.invocation(),
        );
    }

    #[test]
    fn auto_recovers_when_child_process_has_ended() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_signed_in);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        // Simulate a dead transport that returns "the process already ended" on write.
        let dead_transport = MockTransport::with_auto_reply(|msg, out| {
            if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} })),
                    stderr: String::new(),
                    status: None,
                }));
            }
        });
        let dead_server = CopilotServer::from_transport(dead_transport.clone()).unwrap();
        dead_transport.state.borrow_mut().fail_write =
            Some(Error::Failed("the process already ended".into()));
        plugin.server = Some(dead_server);

        let doc = Document {
            path: "/tmp/recover.go".into(),
            language: "go".into(),
            version: 1,
            text: "package main\n".into(),
        };
        // First attempt hits dead server, resets, restarts via factory, and succeeds on retry!
        let suggestion = plugin.inline_completion(&doc, Position::new(0, 5)).unwrap();
        assert_eq!(suggestion.insert_text, "fmt.Println(\"ok\")");
        assert_eq!(plugin.consecutive_failures, 0);
    }

    #[test]
    fn skips_completion_when_not_signed_in_or_circuit_broken() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_signed_in);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        let doc = Document {
            path: "/tmp/a.go".into(),
            language: "go".into(),
            version: 1,
            text: "package main\n".into(),
        };

        plugin.auth_status = Some(AuthStatus::NotSignedIn);
        assert!(plugin.inline_completion(&doc, Position::new(0, 1)).is_none());

        plugin.auth_status = Some(AuthStatus::SignedIn { user: Some("jacky".into()) });
        plugin.consecutive_failures = 3;
        assert!(plugin.inline_completion(&doc, Position::new(0, 1)).is_none());
    }

    #[test]
    fn covers_default_and_all_auth_status_and_sign_in_branches() {
        let host = MockHost::install();
        let def = CopilotPlugin::default();
        assert!(!def.enabled);
        assert!(def.server.is_none());

        // AlreadySignedIn branch in handle_sign_in + deactivate with live server.
        let mut plugin = CopilotPlugin::with_factory(mock_server_signed_in);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();
        plugin.run_command("sign-in", &host.invocation(), None).unwrap();
        assert!(host.notifications().iter().any(|n| n.body.contains("Already signed in as jacky")));
        plugin.deactivate();

        // handle_events when server is None is a safe no-op.
        plugin.handle_events(
            &[Event::Other {
                kind: "file-closed".into(),
                data: "\"/tmp/x.go\"".into(),
            }],
            &host.invocation(),
        );

        // Test NotSignedIn, NotAuthorized, and Unknown responses in handle_status + status bar.
        for (status_str, expected_bar, expected_substr) in [
            ("NotSignedIn", "Copilot (Sign In)", "Not signed in"),
            ("NotAuthorized", "Copilot (No Sub)", "active Copilot subscription"),
            ("Mystery", "Copilot", "Status: Mystery"),
        ] {
            let status_owned = status_str.to_owned();
            let transport = MockTransport::with_auto_reply(move |msg, out| {
                let Some(id) = msg.get("id").cloned() else {
                    return;
                };
                let result = if msg["method"] == "initialize" {
                    json!({})
                } else {
                    json!({ "status": status_owned, "user": "bob" })
                };
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                    stderr: String::new(),
                    status: None,
                }));
            });
            let mut p = CopilotPlugin::with_factory(mock_server_signed_in);
            p.server = Some(CopilotServer::from_transport(transport).unwrap());
            p.run_command("status", &host.invocation(), None).unwrap();
            assert_eq!(host.status_items()[STATUS_ITEM_ID].text, expected_bar);
            assert!(host
                .notifications()
                .last()
                .unwrap()
                .body
                .to_ascii_lowercase()
                .contains(&expected_substr.to_ascii_lowercase()));
        }

        // DeviceFlow finishing with NotAuthorized and NotSignedIn.
        for (final_status, expected_msg) in [
            ("NotAuthorized", "no active Copilot subscription"),
            ("NotSignedIn", "Sign-in was not completed"),
        ] {
            let final_owned = final_status.to_owned();
            let transport = MockTransport::with_auto_reply(move |msg, out| {
                let Some(id) = msg.get("id").cloned() else {
                    return;
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let result = match method {
                    "initialize" => json!({}),
                    "signIn" => json!({
                        "status": "PromptUserDeviceFlow",
                        "userCode": "CODE-1111",
                        "verificationUri": "https://github.com/login/device"
                    }),
                    "signInConfirm" => json!({ "status": final_owned }),
                    _ => json!(null),
                };
                out.push_back(Ok(Chunk {
                    stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                    stderr: String::new(),
                    status: None,
                }));
            });
            let mut p = CopilotPlugin::with_factory(mock_server_signed_in);
            p.server = Some(CopilotServer::from_transport(transport).unwrap());
            host.answer_next_prompt(Some(&[]));
            p.run_command("sign-in", &host.invocation(), None).unwrap();
            assert!(host.notifications().last().unwrap().body.contains(expected_msg));
        }
    }

    #[test]
    fn covers_inline_completion_empty_cancelled_and_failure_paths() {
        let _host = MockHost::install();
        let doc = Document {
            path: "/tmp/b.go".into(),
            language: "go".into(),
            version: 1,
            text: "package main\n".into(),
        };

        // 1. Factory returns Cancelled -> does not increment consecutive_failures.
        fn cancel_factory() -> Result<CopilotServer<MockTransport>, Error> {
            Err(Error::Cancelled)
        }
        let mut p_cancel = CopilotPlugin::with_factory(cancel_factory);
        assert!(p_cancel.inline_completion(&doc, Position::new(0, 1)).is_none());
        assert_eq!(p_cancel.consecutive_failures, 0);

        // 2. Factory returns Failed -> increments consecutive_failures.
        let mut p_fail = CopilotPlugin::with_factory(mock_server_missing_binary);
        assert!(p_fail.inline_completion(&doc, Position::new(0, 1)).is_none());
        assert_eq!(p_fail.consecutive_failures, 1);

        // 3. Server returns empty completion items.
        let empty_transport = MockTransport::with_auto_reply(|msg, out| {
            let Some(id) = msg.get("id").cloned() else {
                return;
            };
            let result = if msg["method"] == "initialize" {
                json!({})
            } else {
                json!({ "items": [] })
            };
            out.push_back(Ok(Chunk {
                stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                stderr: String::new(),
                status: None,
            }));
        });
        let mut p_empty = CopilotPlugin::with_factory(mock_server_signed_in);
        p_empty.server = Some(CopilotServer::from_transport(empty_transport.clone()).unwrap());
        assert!(p_empty.inline_completion(&doc, Position::new(0, 1)).is_none());

        // 4. Server returns Error::Cancelled during inline_completion.
        empty_transport.state.borrow_mut().fail_write = Some(Error::Cancelled);
        assert!(p_empty.inline_completion(&doc, Position::new(0, 1)).is_none());
        assert_eq!(p_empty.consecutive_failures, 0);

        // 5. Server returns non-dead error -> returns None without resetting server.
        empty_transport.state.borrow_mut().fail_write = Some(Error::Failed("rate limited".into()));
        assert!(p_empty.inline_completion(&doc, Position::new(0, 1)).is_none());
        assert!(p_empty.server.is_some());

        // 6. Dead server on both attempts increments consecutive_failures.
        fn always_dead_factory() -> Result<CopilotServer<MockTransport>, Error> {
            let t = MockTransport::with_auto_reply(|msg, out| {
                if msg["method"] == "initialize" {
                    out.push_back(Ok(Chunk {
                        stdout: frame(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} })),
                        stderr: String::new(),
                        status: None,
                    }));
                }
            });
            let s = CopilotServer::from_transport(t.clone())?;
            t.state.borrow_mut().fail_write = Some(Error::Failed("Broken pipe".into()));
            Ok(s)
        }
        let mut p_dead = CopilotPlugin::with_factory(always_dead_factory);
        assert!(p_dead.inline_completion(&doc, Position::new(0, 1)).is_none());
        assert_eq!(p_dead.consecutive_failures, 1);
    }

    #[test]
    fn sign_out_fails_when_server_unavailable_and_does_not_report_signed_out() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_missing_binary);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();
        let before_notifs = host.notifications().len();

        let err = plugin.run_command("sign-out", &host.invocation(), None).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
        assert_ne!(plugin.auth_status, Some(AuthStatus::NotSignedIn));
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot");
        assert!(host.notifications()[before_notifs..]
            .iter()
            .all(|n| !n.body.contains("Signed out")));
    }

    #[test]
    fn restart_failure_clears_stale_auth_status_and_updates_status_bar() {
        let host = MockHost::install();
        let mut plugin = CopilotPlugin::with_factory(mock_server_missing_binary);
        plugin.auth_status = Some(AuthStatus::SignedIn { user: Some("jacky".into()) });
        plugin.update_status_bar();
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot (jacky)");

        let err = plugin.run_command("restart", &host.invocation(), None).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
        assert_eq!(plugin.auth_status, None);
        assert_eq!(host.status_items()[STATUS_ITEM_ID].text, "Copilot");
    }

    #[test]
    fn chat_view_lifecycle_send_context_copy_and_new_chat() {
        let host = MockHost::install();
        host.open_editor("/tmp/demo.go", "go", "package main\nfunc add(a, b int) int { return a + b }\n", &[(1, 0, 1, 16)]);

        fn mock_chat_server() -> Result<CopilotServer<MockTransport>, Error> {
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
                                    "models": [{
                                        "id": "gpt-4.1",
                                        "name": "GPT-4.1",
                                        "capabilities": { "type": "chat" },
                                        "model_picker_enabled": true,
                                        "model_picker_category": "versatile",
                                        "policy": { "state": "enabled" },
                                        "billing": { "multiplier": 0 }
                                    }]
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
                                "result": [{ "id": "auto", "modelName": "Auto", "scopes": ["chat-panel"], "isChatDefault": true }]
                            })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "conversation/create" => {
                        let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("");
                        out.push_back(Ok(Chunk {
                            stdout: format!(
                                "{}{}",
                                frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "editAgentRounds": [{"roundId": 1, "reply": "Adds two ints."}]}}})),
                                frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "c-42", "modelName": "GPT-5.3-Codex"}})),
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
            CopilotServer::from_transport(transport)
        }

        let mut plugin = CopilotPlugin::with_factory(mock_chat_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        assert!(plugin.render(CHAT_VIEW_ID, None, &host.invocation()).is_ok());
        assert!(plugin.render(CHAT_POPUP_ID, None, &host.invocation()).is_ok());
        assert!(plugin.render("unknown", None, &host.invocation()).is_err());

        plugin.run_command("open-chat-popup", &host.invocation(), None).unwrap();
        plugin.run_command("ask-selection", &host.invocation(), None).unwrap();
        assert!(plugin.attached_contexts.iter().any(|c| c.is_selection && c.snippet == "func add(a, b in"));

        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"ready"}"#.into()), &host.invocation()).unwrap();
        assert_eq!(plugin.chat_models.len(), 2);
        assert!(plugin.models_loaded);
        assert!(host.storage().contains_key(STORAGE_MODELS_KEY));

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"Explain this","model":"auto","includeContext":true}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(plugin.chat_conversation_id.as_deref(), Some("c-42"));
        assert_eq!(plugin.chat_history.len(), 2);
        assert_eq!(plugin.chat_history[1].text, "Adds two ints.");

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"copy","text":"return a + b"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(host.clipboard().as_deref(), Some("return a + b"));

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"refresh-context"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(!plugin.attached_contexts.is_empty());

        // Switching editor tab automatically updates attached context while not dismissed.
        host.open_editor("/tmp/other.rs", "rust", "fn main() {}\n", &[]);
        plugin.handle_events(&[Event::EditorFocused(Some("/tmp/other.rs".into()))], &host.invocation());
        assert!(plugin.attached_contexts.iter().any(|c| c.path == "/tmp/other.rs"));

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"remove-context","path":"/tmp/other.rs"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(!plugin.attached_contexts.iter().any(|c| c.path == "/tmp/other.rs"));

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"clear-context"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(plugin.attached_contexts.is_empty());

        // Once explicitly removed, switching tabs stays unattached until re-attached.
        plugin.handle_events(&[Event::EditorFocused(Some("/tmp/other.rs".into()))], &host.invocation());
        assert!(plugin.attached_contexts.is_empty());

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"search-files","query":"other"}"#.into()),
            &host.invocation(),
        ).unwrap();

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"new-chat"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(plugin.chat_conversation_id.is_none());
        assert!(plugin.chat_history.is_empty());

        // Helper edge cases: multi-line UTF-16 slice & truncation.
        let sliced = slice_utf16_range("line0\n你好world\nline2", Range::new(Position::new(0, 2), Position::new(1, 2)));
        assert_eq!(sliced, "ne0\n你好");
        assert!(truncate_chars("abcdef", 3).starts_with("abc"));
    }

    #[test]
    fn chat_send_schedules_timer_and_supports_stop() {
        let host = MockHost::install();

        fn mock_streaming_server() -> Result<CopilotServer<MockTransport>, Error> {
            let transport = MockTransport::with_auto_reply(|msg, out| {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} } })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "conversation/create" => {
                        let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("");
                        // First poll returns empty (simulating network latency), second returns delta,
                        // third returns final response.
                        out.push_back(Ok(Chunk { stdout: String::new(), stderr: String::new(), status: None }));
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": "Hello "}}})),
                            stderr: String::new(),
                            status: None,
                        }));
                        out.push_back(Ok(Chunk { stdout: String::new(), stderr: String::new(), status: None }));
                        out.push_back(Ok(Chunk {
                            stdout: format!(
                                "{}{}",
                                frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": "world!"}}})),
                                frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "c-stream", "modelName": "Auto"}})),
                            ),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "conversation/turn" => {
                        // Never completes on its own so we can test Stop.
                        out.push_back(Ok(Chunk { stdout: String::new(), stderr: String::new(), status: None }));
                    }
                    _ => {}
                }
            });
            CopilotServer::from_transport(transport)
        }

        let mut plugin = CopilotPlugin::with_factory(mock_streaming_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();
        assert!(host.subscriptions().contains(&EventKind::EditorFocused));
        assert!(host.subscriptions().contains(&EventKind::FileClosed));

        // Start a streaming chat: first poll is empty -> must schedule timer (>= 250ms).
        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"Hi","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(plugin.active_chat.is_some());
        assert_eq!(host.timers().get(CHAT_POLL_TIMER_ID), Some(&CHAT_POLL_INTERVAL_MS));

        // First timer tick delivers "Hello " and re-schedules.
        let ev1 = host.fire_timer(CHAT_POLL_TIMER_ID).expect("timer should fire");
        plugin.handle_events(&[ev1], &host.invocation());
        assert!(plugin.active_chat.is_some());
        assert_eq!(plugin.active_chat.as_ref().unwrap().full_text, "Hello ");
        assert!(host.timers().contains_key(CHAT_POLL_TIMER_ID));

        // Second timer tick delivers "world!" + final response and completes.
        let ev2 = host.fire_timer(CHAT_POLL_TIMER_ID).expect("timer should fire");
        plugin.handle_events(&[ev2], &host.invocation());
        assert!(plugin.active_chat.is_none());
        assert_eq!(plugin.chat_conversation_id.as_deref(), Some("c-stream"));
        assert_eq!(plugin.chat_history.last().unwrap().text, "Hello world!");

        // Second turn + Stop cancels active_chat and timer.
        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"Follow up","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(plugin.active_chat.is_some());
        assert!(host.timers().contains_key(CHAT_POLL_TIMER_ID));

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"stop"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(plugin.active_chat.is_none());
        assert!(!host.timers().contains_key(CHAT_POLL_TIMER_ID));
    }

    #[test]
    fn parses_and_opens_at_file_line_references() {
        assert_eq!(
            parse_file_ref("@application/internal/schedule_seat_repository.go:54"),
            ("application/internal/schedule_seat_repository.go".into(), Some(54), Some(54))
        );
        assert_eq!(
            parse_file_ref("foo/bar.rs:10-20"),
            ("foo/bar.rs".into(), Some(10), Some(20))
        );
        let refs = extract_at_file_refs("Check @a/b.go:54 and @c/d.rs:10-12 please");
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0], ("a/b.go".into(), Some(54), Some(54)));
        assert_eq!(refs[1], ("c/d.rs".into(), Some(10), Some(12)));

        let numbered = slice_numbered_lines("l1\nl2\nl3\nl4\nl5", 3, 3);
        assert!(numbered.contains(">   3 | l3"));
        assert!(numbered.contains("    2 | l2"));

        let host = MockHost::install();
        host.set_project_root(Some("/repo"));
        host.add_file(
            "application/internal/schedule_seat_repository.go",
            &(1..=70).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"),
        );

        fn no_server() -> Result<CopilotServer<MockTransport>, Error> {
            Err(Error::NotFound("unused".into()))
        }
        let mut plugin = CopilotPlugin::with_factory(no_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(
                r#"{"type":"attach-file","path":"application/internal/schedule_seat_repository.go","startLine":54,"endLine":54}"#.into(),
            ),
            &host.invocation(),
        ).unwrap();
        assert_eq!(plugin.attached_contexts.len(), 1);
        assert_eq!(plugin.attached_contexts[0].start_line, Some(54));
        assert!(plugin.attached_contexts[0].snippet.contains(">  54 | line 54"));

        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(
                r#"{"type":"open-file","path":"application/internal/schedule_seat_repository.go","line":54,"endLine":54}"#.into(),
            ),
            &host.invocation(),
        ).unwrap();
        // MockHost opens the editor at 0-based line 53 (1-based line 54).
        let ed = host.invocation().editor().expect("editor should be opened");
        assert!(ed.path().ends_with("schedule_seat_repository.go"));
        assert_eq!(ed.selections().unwrap()[0].start.line, 53);
    }

    #[test]
    fn chat_sessions_persist_switch_and_delete() {
        let host = MockHost::install();
        fn mock_session_server() -> Result<CopilotServer<MockTransport>, Error> {
            let transport = MockTransport::with_auto_reply(|msg, out| {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} } })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "conversation/create" => {
                        let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("");
                        out.push_back(Ok(Chunk {
                            stdout: format!(
                                "{}{}",
                                frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": "Reply ok"}}})),
                                frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": format!("c-{id}"), "modelName": "Auto"}})),
                            ),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "copilot/models/getModelMetadataList" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": { "models": [] } })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "copilot/models" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": [] })),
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
            CopilotServer::from_transport(transport)
        }

        let mut plugin = CopilotPlugin::with_factory(mock_session_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        // First conversation
        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"First question","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        let first_id = plugin.active_session_id.clone().expect("session id created");
        assert_eq!(plugin.sessions.len(), 1);
        assert_eq!(plugin.sessions[0].title, "First question");

        // New chat keeps first session in history
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"new-chat"}"#.into()), &host.invocation()).unwrap();
        assert!(plugin.active_session_id.is_none());
        assert_eq!(plugin.sessions.len(), 1);

        // Second conversation
        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"Second question","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(plugin.sessions.len(), 2);
        assert_eq!(plugin.sessions[0].title, "Second question");

        // Switch back to first session
        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(json!({ "type": "select-session", "id": first_id }).to_string()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(plugin.active_session_id.as_deref(), Some(first_id.as_str()));
        assert_eq!(plugin.chat_history[0].text, "First question");

        // Reload in a fresh plugin instance -> restores from storage
        let mut reloaded = CopilotPlugin::with_factory(mock_session_server);
        reloaded.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"ready"}"#.into()), &host.invocation()).unwrap();
        assert_eq!(reloaded.sessions.len(), 2);

        // Delete first session
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(json!({ "type": "delete-session", "id": first_id }).to_string()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(reloaded.sessions.len(), 1);
    }

    #[test]
    fn audit_regressions_session_resume_signout_wipe_clipboard_and_url_guard() {
        let host = MockHost::install();
        fn mock_audit_server() -> Result<CopilotServer<MockTransport>, Error> {
            let transport = MockTransport::with_auto_reply(|msg, out| {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} } })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "checkStatus" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": { "status": "OK", "user": "tester" } })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "signOut" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": { "status": "NotSignedIn" } })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "copilot/models/getModelMetadataList" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({ "jsonrpc": "2.0", "id": id, "result": { "models": [] } })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "copilot/models" => {
                        out.push_back(Ok(Chunk {
                            stdout: frame(&json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": [{ "id": "auto", "modelName": "Auto", "scopes": ["chat-panel"], "isChatDefault": true }]
                            })),
                            stderr: String::new(),
                            status: None,
                        }));
                    }
                    "conversation/create" => {
                        let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("");
                        let turns = msg["params"]["turns"].as_array().cloned().unwrap_or_default();
                        let last_req = turns.last().and_then(|t| t["request"].as_str()).unwrap_or("");
                        if last_req == "trigger-end-error" {
                            out.push_back(Ok(Chunk {
                                stdout: format!(
                                    "{}{}",
                                    frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "end", "error": {"message": "Model rejected"}}}})),
                                    frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "c-err", "modelName": "auto"}})),
                                ),
                                stderr: String::new(),
                                status: None,
                            }));
                        } else if last_req == "hang" {
                            out.push_back(Ok(Chunk { stdout: String::new(), stderr: String::new(), status: None }));
                        } else {
                            let reply = format!("turns={}", turns.len());
                            out.push_back(Ok(Chunk {
                                stdout: format!(
                                    "{}{}",
                                    frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": reply}}})),
                                    frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "c-live", "modelName": "Auto"}})),
                                ),
                                stderr: String::new(),
                                status: None,
                            }));
                        }
                    }
                    _ => {}
                }
            });
            CopilotServer::from_transport(transport)
        }

        let mut plugin = CopilotPlugin::with_factory(mock_audit_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"ready"}"#.into()), &host.invocation()).unwrap();

        // 1. Send initial message -> turns=1
        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"Q1","model":"stale-model-id","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(plugin.chat_model, "auto"); // stale model normalized to auto
        assert_eq!(plugin.chat_history.last().unwrap().text, "turns=1");
        let sid = plugin.active_session_id.clone().unwrap();

        // 2. Simulate IDE reload: select stored session and continue -> uses conversation/create with prior_turns (turns=2)!
        let mut reloaded = CopilotPlugin::with_factory(mock_audit_server);
        reloaded.activate(&host.context("badjacky.copilot")).unwrap();
        reloaded.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"ready"}"#.into()), &host.invocation()).unwrap();
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(json!({ "type": "select-session", "id": sid }).to_string()),
            &host.invocation(),
        ).unwrap();
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"Q2","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(reloaded.chat_history.last().unwrap().text, "turns=2");

        // 3. $/progress kind="end" error surfaces instead of saving empty reply
        let prev_len = reloaded.chat_history.len();
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"new-chat"}"#.into()),
            &host.invocation(),
        ).unwrap();
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"trigger-end-error","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(reloaded.chat_history.len(), 1); // only user message, no empty assistant message
        let _ = prev_len;

        // 4. Restarting server while a stream is active aborts active_chat and cancels timer
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"hang","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(reloaded.active_chat.is_some());
        assert!(host.timers().contains_key(CHAT_POLL_TIMER_ID));
        reloaded.run_command("restart", &host.invocation(), None).unwrap();
        assert!(reloaded.active_chat.is_none());
        assert!(!host.timers().contains_key(CHAT_POLL_TIMER_ID));

        // 5. URL guard: https:// opens, javascript: is rejected
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"open-url","url":"javascript:alert(1)"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert!(host.opened_urls().is_empty());
        reloaded.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"open-url","url":"https://docs.github.com"}"#.into()),
            &host.invocation(),
        ).unwrap();
        assert_eq!(host.opened_urls(), vec!["https://docs.github.com".to_owned()]);

        // 6. Sign out wipes persisted models & sessions and cancels active streams
        assert!(host.storage().contains_key(STORAGE_SESSIONS_KEY));
        reloaded.run_command("sign-out", &host.invocation(), None).unwrap();
        assert!(!host.storage().contains_key(STORAGE_SESSIONS_KEY));
        assert!(!host.storage().contains_key(STORAGE_MODELS_KEY));
        assert!(reloaded.sessions.is_empty());

        reloaded.deactivate();
    }

    #[test]
    fn manual_attachments_survive_focus_and_expired_conversation_is_recreated() {
        let host = MockHost::install();
        host.set_project_root(Some("/repo"));
        host.add_file("manual.go", "package main\n");
        host.add_file("focused.rs", "fn main() {}\n");

        fn mock_expiring_server() -> Result<CopilotServer<MockTransport>, Error> {
            let transport = MockTransport::with_auto_reply(|msg, out| {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("").to_owned();
                let push = |out: &mut std::collections::VecDeque<Result<Chunk, Error>>, s: String| {
                    out.push_back(Ok(Chunk { stdout: s, stderr: String::new(), status: None }));
                };
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => push(out, frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))),
                    "conversation/create" => {
                        let n = msg["params"]["turns"].as_array().map(|a| a.len()).unwrap_or(0);
                        push(out, format!(
                            "{}{}",
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": format!("created turns={n}")}}})),
                            frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "c-new"}})),
                        ));
                    }
                    "conversation/turn" => push(out, frame(&json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": { "code": -32603, "message": "Conversation not found: c-new" }
                    }))),
                    _ => {}
                }
            });
            CopilotServer::from_transport(transport)
        }

        let mut plugin = CopilotPlugin::with_factory(mock_expiring_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();

        // Manual attachment must survive editor focus changes.
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"attach-file","path":"manual.go"}"#.into()), &host.invocation()).unwrap();
        host.open_editor("/repo/focused.rs", "rust", "fn main() {}\n", &[]);
        plugin.handle_events(&[Event::EditorFocused(Some("/repo/focused.rs".into()))], &host.invocation());
        plugin.handle_events(&[Event::EditorFocused(Some("/repo/focused.rs".into()))], &host.invocation());
        assert!(plugin.attached_contexts.iter().any(|c| c.path.ends_with("manual.go") && !c.auto));
        assert_eq!(plugin.attached_contexts.iter().filter(|c| c.auto).count(), 1);

        // First turn creates the conversation.
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"send","text":"Q1","model":"auto","includeContext":false}"#.into()), &host.invocation()).unwrap();
        assert_eq!(plugin.chat_history.last().unwrap().text, "created turns=1");

        // Server forgot it: the follow-up is transparently recreated with prior turns.
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"send","text":"Q2","model":"auto","includeContext":false}"#.into()), &host.invocation()).unwrap();
        assert_eq!(plugin.chat_history.last().unwrap().text, "created turns=2");
        assert!(plugin.retry_payload.is_none());
    }

    #[test]
    fn chat_mode_persists_globally_and_per_session() {
        let host = MockHost::install();
        fn mock_mode_server() -> Result<CopilotServer<MockTransport>, Error> {
            let transport = MockTransport::with_auto_reply(|msg, out| {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("").to_owned();
                let push = |out: &mut std::collections::VecDeque<Result<Chunk, Error>>, s: String| {
                    out.push_back(Ok(Chunk { stdout: s, stderr: String::new(), status: None }));
                };
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => push(out, frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))),
                    "conversation/create" | "conversation/turn" => {
                        // Echo the protocol mode back so the test can assert what was sent.
                        let echo = format!("{}:{}", msg["params"]["chatMode"], msg["params"]["needToolCallConfirmation"]);
                        push(out, format!(
                            "{}{}",
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": echo}}})),
                            frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": "c-1"}})),
                        ));
                    }
                    _ => {}
                }
            });
            CopilotServer::from_transport(transport)
        }

        let mut plugin = CopilotPlugin::with_factory(mock_mode_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();
        assert_eq!(plugin.chat_mode, ChatMode::Ask);

        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"set-mode","mode":"agent"}"#.into()), &host.invocation()).unwrap();
        assert_eq!(host.storage().get(STORAGE_MODE_KEY).map(String::as_str), Some("agent"));
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"send","text":"Q1","model":"auto","includeContext":false}"#.into()), &host.invocation()).unwrap();
        assert_eq!(plugin.chat_history.last().unwrap().text, r#""Agent":true"#);
        let agent_session = plugin.active_session_id.clone().unwrap();

        // Mode sent with the message wins and is remembered.
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"new-chat"}"#.into()), &host.invocation()).unwrap();
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(r#"{"type":"send","text":"Q2","model":"auto","mode":"bypass","includeContext":false}"#.into()), &host.invocation()).unwrap();
        assert_eq!(plugin.chat_history.last().unwrap().text, r#""Agent":false"#);

        // Switching back to the first session restores its mode.
        plugin.handle(CHAT_VIEW_ID, ViewEvent::Message(json!({"type":"select-session","id":agent_session}).to_string()), &host.invocation()).unwrap();
        assert_eq!(plugin.chat_mode, ChatMode::Agent);

        // A fresh plugin instance restores the last global mode.
        let mut reloaded = CopilotPlugin::with_factory(mock_mode_server);
        reloaded.activate(&host.context("badjacky.copilot")).unwrap();
        assert_eq!(reloaded.chat_mode, ChatMode::Bypass);
    }

    #[test]
    fn idle_reclaimed_plugin_rehydrates_session_history_from_session_id() {
        let host = MockHost::install();
        fn mock_turns_server() -> Result<CopilotServer<MockTransport>, Error> {
            let transport = MockTransport::with_auto_reply(|msg, out| {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("").to_owned();
                let push = |out: &mut std::collections::VecDeque<Result<Chunk, Error>>, s: String| {
                    out.push_back(Ok(Chunk { stdout: s, stderr: String::new(), status: None }));
                };
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => push(out, frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))),
                    "conversation/create" => {
                        let turns = msg["params"]["turns"].as_array().cloned().unwrap_or_default();
                        let summary = turns
                            .iter()
                            .map(|t| format!("{}->{}", t["request"].as_str().unwrap_or(""), t["response"].as_str().unwrap_or("-")))
                            .collect::<Vec<_>>()
                            .join("|");
                        push(out, format!(
                            "{}{}",
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": summary}}})),
                            frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": format!("c-{id}")}})),
                        ));
                    }
                    _ => {}
                }
            });
            CopilotServer::from_transport(transport)
        }

        // Turn 1 in original plugin instance.
        let mut plugin = CopilotPlugin::with_factory(mock_turns_server);
        plugin.activate(&host.context("badjacky.copilot")).unwrap();
        plugin.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(r#"{"type":"send","text":"Q1","model":"auto","includeContext":false}"#.into()),
            &host.invocation(),
        ).unwrap();
        let sid = plugin.active_session_id.clone().expect("session saved");
        assert_eq!(plugin.chat_history.len(), 2);

        // Simulate OpenIDEA idle-reclaiming the WASM plugin while WebView stays open:
        // brand-new plugin instance receives `send` with `sessionId` directly (no `ready` event).
        let mut reclaimed = CopilotPlugin::with_factory(mock_turns_server);
        reclaimed.activate(&host.context("badjacky.copilot")).unwrap();
        reclaimed.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(json!({
                "type": "send",
                "text": "Q2",
                "model": "auto",
                "includeContext": false,
                "sessionId": sid
            }).to_string()),
            &host.invocation(),
        ).unwrap();

        assert_eq!(reclaimed.active_session_id.as_deref(), Some(sid.as_str()));
        assert_eq!(reclaimed.chat_history.len(), 4);
        assert_eq!(reclaimed.chat_history.last().unwrap().text, "Q1->Q1->-|Q2->-");

        // build_prior_turns skips empty assistant replies without mis-pairing earlier user turns.
        let turns = build_prior_turns(&[
            ChatMessage { role: "user".into(), text: "empty-turn".into(), model: None, credits: None },
            ChatMessage { role: "assistant".into(), text: "   ".into(), model: None, credits: None },
            ChatMessage { role: "user".into(), text: "good-q".into(), model: None, credits: None },
            ChatMessage { role: "assistant".into(), text: "good-a".into(), model: None, credits: None },
        ]);
        assert_eq!(turns, vec![("good-q".into(), "good-a".into())]);
    }

    #[test]
    fn idle_reclaimed_selection_preserves_exact_snippet_and_never_reads_surrounding_lines() {
        let host = MockHost::install();
        host.set_project_root(Some("/repo"));
        host.add_file(
            "secret.go",
            "const UNSELECTED_PREFIX = 1; const SELECTED_ONLY = 2; const UNSELECTED_SUFFIX = 3;\nconst NEIGHBOR_LINE = 4;\n",
        );

        fn mock_echo_prompt_server() -> Result<CopilotServer<MockTransport>, Error> {
            let transport = MockTransport::with_auto_reply(|msg, out| {
                let id = msg.get("id").and_then(Value::as_i64).unwrap_or(0);
                let tok = msg["params"]["workDoneToken"].as_str().unwrap_or("").to_owned();
                let push = |out: &mut std::collections::VecDeque<Result<Chunk, Error>>, s: String| {
                    out.push_back(Ok(Chunk { stdout: s, stderr: String::new(), status: None }));
                };
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => push(out, frame(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))),
                    "conversation/create" => {
                        let req = msg["params"]["turns"]
                            .as_array()
                            .and_then(|a| a.last())
                            .and_then(|t| t["request"].as_str())
                            .unwrap_or("")
                            .to_owned();
                        push(out, format!(
                            "{}{}",
                            frame(&json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": tok, "value": {"kind": "report", "reply": req}}})),
                            frame(&json!({"jsonrpc": "2.0", "id": id, "result": {"conversationId": format!("c-{id}")}})),
                        ));
                    }
                    _ => {}
                }
            });
            CopilotServer::from_transport(transport)
        }

        // 1. Recreated plugin instance receives exact selection snippet -> sends ONLY selected text.
        let mut reclaimed = CopilotPlugin::with_factory(mock_echo_prompt_server);
        reclaimed.activate(&host.context("badjacky.copilot")).unwrap();
        reclaimed.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(json!({
                "type": "send",
                "text": "Explain selection",
                "model": "auto",
                "includeContext": true,
                "contexts": [{
                    "path": "/repo/secret.go",
                    "language": "go",
                    "isSelection": true,
                    "snippet": "const SELECTED_ONLY = 2;",
                    "startLine": 1,
                    "endLine": 1
                }]
            }).to_string()),
            &host.invocation(),
        ).unwrap();
        let sent_prompt = &reclaimed.chat_history.last().unwrap().text;
        assert!(sent_prompt.contains("const SELECTED_ONLY = 2;"));
        assert!(!sent_prompt.contains("UNSELECTED_PREFIX"));
        assert!(!sent_prompt.contains("UNSELECTED_SUFFIX"));
        assert!(!sent_prompt.contains("NEIGHBOR_LINE"));

        // 2. Recreated plugin instance receives isSelection=true WITHOUT snippet -> drops it instead of reading disk.
        let mut reclaimed_no_snippet = CopilotPlugin::with_factory(mock_echo_prompt_server);
        reclaimed_no_snippet.activate(&host.context("badjacky.copilot")).unwrap();
        reclaimed_no_snippet.handle(
            CHAT_VIEW_ID,
            ViewEvent::Message(json!({
                "type": "send",
                "text": "Explain selection",
                "model": "auto",
                "includeContext": true,
                "contexts": [{
                    "path": "/repo/secret.go",
                    "isSelection": true,
                    "startLine": 1,
                    "endLine": 1
                }]
            }).to_string()),
            &host.invocation(),
        ).unwrap();
        let sent_prompt2 = &reclaimed_no_snippet.chat_history.last().unwrap().text;
        assert!(!sent_prompt2.contains("UNSELECTED_PREFIX"));
        assert!(!sent_prompt2.contains("NEIGHBOR_LINE"));
        assert!(reclaimed_no_snippet.attached_contexts.is_empty());
    }
}
