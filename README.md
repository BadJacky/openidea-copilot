# openidea-copilot

GitHub Copilot inline code completion plugin for [OpenIDEA](https://github.com/l0ng-ai/openidea), following Zed's architecture by bridging the official `@github/copilot-language-server` over LSP (`textDocument/inlineCompletion`).

## Prerequisites

- `@github/copilot-language-server` installed on `PATH`:
  ```sh
  npm install -g @github/copilot-language-server
  ```
- Rust `wasm32-wasip2` target:
  ```sh
  rustup target add wasm32-wasip2
  ```

## Build

```sh
cargo test
cargo build --release --target wasm32-wasip2
mkdir -p dist
cp target/wasm32-wasip2/release/openidea_copilot.wasm dist/plugin.wasm
```

## Commands

- `Copilot: Sign In` — GitHub Device Flow login (or automatically reuses `~/.config/github-copilot/apps.json`)
- `Copilot: Check Status` — Check current authentication and subscription status
- `Copilot: Sign Out` — Sign out of GitHub Copilot
- `Copilot: Enable / Disable` — Toggle inline completions
- `Copilot: Restart Language Server` — Restart the background `copilot-language-server` process
