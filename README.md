# openidea-copilot

English | [简体中文](README.zh-CN.md)

GitHub Copilot inline code completion (ghost text) and Copilot Chat plugin for [OpenIDEA](https://github.com/l0ng-ai/openidea), following Zed's architecture by bridging the official `@github/copilot-language-server` over standard LSP.

## Features

- **Inline Code Completions (Ghost Text)** across all languages (`*`) via `textDocument/inlineCompletion`.
- **Copilot Chat (Sidebar & Quick Popup)** with non-blocking streaming Markdown (headings, tables, lists, code blocks), active generation stop button, persisted conversation history (`History`), model/pricing selector, and one-click code copy.
- **Permission Modes (Ask / Agent / Bypass)**: switch per conversation from the composer.
  - **Ask** — read-only Q&A; Copilot can search and read the workspace but never edits files.
  - **Agent** — Copilot may create and edit workspace files; every edit opens a diff and waits for your confirmation.
  - **Bypass** — Copilot applies workspace file edits without asking.
  - In every mode, terminal commands are not supported, files outside the open workspace cannot be edited, and Copilot's own credential files (`github-copilot/`) are always blocked.
- **Workspace-Aware & Inline `@file:line` References**: Passes open project workspace folders to the local Copilot Language Server for read-only codebase search, renders `@path/to/file:line` and `[file](path#L59)` as clickable Agent-style pills, and jumps straight to the file and line on click.
- **GitHub Device Flow Authentication** (`Copilot: Sign In` / `Sign Out` / `Check Status`), automatically reusing existing `~/.config/github-copilot/apps.json` credentials when present.
- **Dynamic Status Bar Menu** showing current account status, quick chat openers, completion toggle, auth actions, and language server restart.
- **Resilient Process Management** with automatic recovery if the background language server terminates unexpectedly.

## Prerequisites

Install the official GitHub Copilot Language Server so `copilot-language-server` is available on your `PATH`:

```sh
npm install -g @github/copilot-language-server
```

An active GitHub Copilot subscription is required.

## Permissions / Capabilities

This plugin requests the minimum set of OpenIDEA capabilities needed to communicate with the local official Copilot Language Server:

- **`process:copilot-language-server` (required, high-risk)**: Spawns the locally installed official `@github/copilot-language-server --stdio` process and communicates with it over stdin/stdout using standard JSON-RPC / LSP. The plugin itself does **not** request any `net:` capability and makes no direct network calls.
- **`storage` (required, low-risk)**: Persists the inline completion enable/disable toggle, cached model metadata, and local Copilot Chat conversation history (cleared on `Copilot: Sign Out`).
- **`events` (required, low-risk)**: Subscribes to `EditorFocused` (to auto-follow the active editor context in Copilot Chat) and `FileClosed` (to notify `copilot-language-server` via `textDocument/didClose`).
- **`editor.read` (required, low-risk)**: Reads the active editor's file or selection when attaching context in Copilot Chat (`Copilot: Ask About Selection` or auto-followed active file).
- **`project.read` (required, low-risk)**: Searches project files for `@` mentions and `+ Attach file`, reads files explicitly referenced in Chat, opens clicked `file:line` references in the editor, and provides open project workspace roots to the local Copilot Language Server.
- **`project.write` (optional, high-risk)**: Only used in Agent / Bypass mode to create or edit workspace files requested by Copilot (Agent mode shows a diff and asks before each write). Not needed for Ask mode or inline completion.
- **`clipboard` (optional, medium-risk)**: Copies the GitHub Device Flow verification code during `Copilot: Sign In` and copies code blocks when clicking `Copy` in Copilot Chat.

## Commands

- `Copilot: Quick Chat (Popup)` — Open Copilot Chat as a floating popup dialog.
- `Copilot: Open Chat Sidebar` — Open the Copilot Chat tool window in the right sidebar.
- `Copilot: Ask About Selection` — Open Copilot Chat with the current editor selection (or file) attached as context.
- `Copilot: Sign In` — Sign in with GitHub Device Flow (or detect existing login).
- `Copilot: Check Status` — Verify authentication and subscription status.
- `Copilot: Sign Out` — Sign out of GitHub Copilot and clear cached local chat state.
- `Copilot: Enable / Disable` — Toggle inline completions on or off.
- `Copilot: Restart Language Server` — Restart the background `copilot-language-server` process.

## Building & Testing

```sh
rustup target add wasm32-wasip2
cargo test
openidea-plugin build
```

## License

MIT — see [LICENSE](LICENSE).
