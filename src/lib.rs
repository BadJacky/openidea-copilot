mod lsp;

use openidea_plugin::host::{self, Invocation};
use openidea_plugin::providers::{Document, InlineSuggestion, Providers};
use openidea_plugin::{
    register_plugin, Context, Error, Event, EventKind, LogLevel, NotificationLevel, Plugin,
    Position, StatusItem, StatusMenuEntry,
};

use crate::lsp::{AuthStatus, CopilotServer, HostTransport, SignInPrompt, Transport};

const STATUS_ITEM_ID: &str = "status";
const STORAGE_ENABLED_KEY: &str = "enabled";

type ServerFactory<T> = fn() -> Result<CopilotServer<T>, Error>;

struct CopilotPlugin<T: Transport = HostTransport> {
    enabled: bool,
    server: Option<CopilotServer<T>>,
    auth_status: Option<AuthStatus>,
    consecutive_failures: u32,
    factory: ServerFactory<T>,
}

impl Default for CopilotPlugin<HostTransport> {
    fn default() -> Self {
        Self {
            enabled: false,
            server: None,
            auth_status: None,
            consecutive_failures: 0,
            factory: CopilotServer::start,
        }
    }
}

impl<T: Transport> CopilotPlugin<T> {
    #[cfg(test)]
    fn with_factory(factory: ServerFactory<T>) -> Self {
        Self {
            enabled: true,
            server: None,
            auth_status: None,
            consecutive_failures: 0,
            factory,
        }
    }

    fn ensure_server(&mut self) -> Result<&mut CopilotServer<T>, Error> {
        if self.server.is_none() {
            let server = (self.factory)()?;
            self.server = Some(server);
            self.consecutive_failures = 0;
        }
        Ok(self.server.as_mut().expect("server initialized"))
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
        self.with_server(|s| s.sign_out(Some(&task)))?;
        self.auth_status = Some(AuthStatus::NotSignedIn);
        self.update_status_bar();
        host::notify(
            NotificationLevel::Info,
            "GitHub Copilot",
            "Signed out of GitHub Copilot.",
        );
        Ok(None)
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
        self.enabled = host::storage::get(STORAGE_ENABLED_KEY)
            .ok()
            .flatten()
            .map(|v| v != "false")
            .unwrap_or(true);
        let _ = host::subscribe(EventKind::FileClosed);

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
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
        host::remove_status_item(STATUS_ITEM_ID);
    }

    fn run_command(
        &mut self,
        id: &str,
        _ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "sign-in" => self.handle_sign_in(),
            "sign-out" => self.handle_sign_out(),
            "status" => self.handle_status(),
            "toggle" => self.handle_toggle(),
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

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        let Some(server) = self.server.as_mut() else {
            return;
        };
        for event in events {
            if let Event::Other { kind, data } = event {
                if kind == "file-closed" {
                    if let Ok(path) = serde_json::from_str::<String>(data) {
                        server.close_document(&path);
                    }
                }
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

type DefaultCopilotPlugin = CopilotPlugin<HostTransport>;
register_plugin!(DefaultCopilotPlugin, providers);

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
}
