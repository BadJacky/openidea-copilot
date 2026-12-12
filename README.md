# openidea-copilot

English | [简体中文](README.zh-CN.md)

GitHub Copilot inline code completion (ghost text) plugin for [OpenIDEA](https://github.com/l0ng-ai/openidea), following Zed's architecture by bridging the official `@github/copilot-language-server` over standard LSP (`textDocument/inlineCompletion`).

## Features

- **Inline Code Completions (Ghost Text)** across all languages (`*`) via `textDocument/inlineCompletion`.
- **GitHub Device Flow Authentication** (`Copilot: Sign In` / `Sign Out` / `Check Status`), automatically reusing existing `~/.config/github-copilot/apps.json` credentials when present.
- **Dynamic Status Bar Menu** showing current account status, quick enable/disable toggle, auth actions, and language server restart.
- **Resilient Process Management** with automatic recovery if the background language server terminates unexpectedly.

## Prerequisites

Install the official GitHub Copilot Language Server so `copilot-language-server` is available on your `PATH`:

```sh
npm install -g @github/copilot-language-server
```

An active GitHub Copilot subscription is required.

## Permissions / Capabilities

This plugin requests the minimum set of OpenIDEA capabilities needed to talk to the local official Copilot Language Server:

- **`process:copilot-language-server` (required, high-risk)**: Spawns the locally installed official `@github/copilot-language-server --stdio` process and communicates with it over stdin/stdout using standard JSON-RPC / LSP. The plugin itself does **not** request any `net:` capability and makes no direct network calls.
- **`storage` (required)**: Persists the user's inline completion enable/disable toggle state across restarts.
- **`clipboard` (optional)**: Copies the GitHub Device Flow verification code to the clipboard during `Copilot: Sign In` for convenience.

## Commands

- `Copilot: Sign In` — Sign in with GitHub Device Flow (or detect existing login).
- `Copilot: Check Status` — Verify authentication and subscription status.
- `Copilot: Sign Out` — Sign out of GitHub Copilot.
- `Copilot: Enable / Disable` — Toggle inline completions on or off.
- `Copilot: Restart Language Server` — Restart the background `copilot-language-server` process.

## Building & Testing

```sh
rustup target add wasm32-wasip2
cargo test
cargo build --release --target wasm32-wasip2
mkdir -p dist
cp target/wasm32-wasip2/release/openidea_copilot.wasm dist/plugin.wasm
```

## License

MIT — see [LICENSE](LICENSE).
