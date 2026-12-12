# openidea-copilot

[English](README.md) | 简体中文

面向 [OpenIDEA](https://github.com/l0ng-ai/openidea) 的 GitHub Copilot 行内代码补全（Ghost Text）插件。采用与 Zed 相同的架构，通过标准 LSP 协议（`textDocument/inlineCompletion`）桥接官方 `@github/copilot-language-server`。

## 功能特性

- **全语言行内补全（Ghost Text）**：支持所有语言（`*`），边写代码边生成灰色行内建议，按 `Tab` 接受或按 `⌥\`（Windows/Linux：`Alt+\`）手动触发。
- **GitHub Device Flow 登录**：提供 `Copilot: Sign In` / `Sign Out` / `Check Status` 命令；若本机已有 `~/.config/github-copilot/apps.json` 登录凭证（例如 Zed / Neovim 登录过），可自动复用、免重复登录。
- **动态状态栏菜单**：底部状态栏实时显示当前账号与启用状态，点击可快捷开关补全、登录/登出、检查状态或重启语言服务。
- **自动容错恢复**：后台语言服务意外退出时自动检测并重启恢复。

## 前置条件

1. 需要拥有有效的 GitHub Copilot 订阅。
2. 安装官方 GitHub Copilot Language Server，并确保 `copilot-language-server` 在 `PATH` 中可用：

```sh
npm install -g @github/copilot-language-server
```

## 权限说明

本插件仅申请与本地官方 Copilot Language Server 通信所需的最小权限集合：

- **`process:copilot-language-server`（必需，高风险）**：仅用于启动用户本机安装的官方 `@github/copilot-language-server --stdio` 进程，并通过标准 stdin/stdout JSON-RPC（LSP）进行通信。插件本身**不申请任何 `net:` 网络权限**，不发起任何直连网络请求。
- **`storage`（必需）**：用于持久化保存用户的行内补全启用/禁用开关状态。
- **`clipboard`（可选）**：仅在执行 `Copilot: Sign In` 时将 GitHub Device Flow 设备码复制到剪贴板，方便粘贴授权。

## 命令列表

- `Copilot: Sign In` — 通过 GitHub Device Flow 登录（或检测已有登录状态）。
- `Copilot: Check Status` — 检查当前账号认证与订阅状态。
- `Copilot: Sign Out` — 退出 GitHub Copilot 登录。
- `Copilot: Enable / Disable` — 开启或关闭行内代码补全。
- `Copilot: Restart Language Server` — 重启后台 `copilot-language-server` 进程。

## 构建与测试

```sh
rustup target add wasm32-wasip2
cargo test
cargo build --release --target wasm32-wasip2
mkdir -p dist
cp target/wasm32-wasip2/release/openidea_copilot.wasm dist/plugin.wasm
```

## 开源协议

MIT — 详见 [LICENSE](LICENSE)。
