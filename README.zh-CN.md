# openidea-copilot

[English](README.md) | 简体中文

面向 [OpenIDEA](https://github.com/l0ng-ai/openidea) 的 GitHub Copilot 行内代码补全（Ghost Text）与 Copilot Chat 插件。采用与 Zed 相同的架构，通过标准 LSP 协议桥接官方 `@github/copilot-language-server`。

## 功能特性

- **全语言行内补全（Ghost Text）**：支持所有语言（`*`），边写代码边生成灰色行内建议，按 `Tab` 接受或按 `⌥\`（Windows/Linux：`Alt+\`）手动触发。
- **Copilot Chat（右侧边栏 & 快捷浮窗）**：支持非阻塞流式 Markdown 渲染（标题、表格、列表、代码块）、随时停止生成、本地持久化历史会话列表（`History`）、模型与计费标签切换，以及代码块一键复制。
- **权限模式（Ask / Agent / Bypass）**：在输入框底部按会话切换。
  - **Ask（只读）**：只问答，Copilot 可以搜索和阅读工作区代码，但绝不改文件。
  - **Agent（逐个确认）**：Copilot 可以新建和修改工作区文件，每次修改都会先打开 diff，等你确认后才写入。
  - **Bypass（自动）**：Copilot 直接修改工作区文件，不再逐个询问。
  - 所有模式下都不支持执行终端命令，不能修改当前工作区以外的文件，并且始终禁止访问 Copilot 自身的凭证目录（`github-copilot/`）。
- **工作区感知 & `@文件:行号` 内联胶囊**：自动向本地 Copilot Language Server 同步当前打开的项目目录以支持只读代码检索；输入框和回复中的 `@path/file:line`、`[file](path#L59)` 均渲染为 Agent 风格胶囊，单击即可直接打开文件并跳转到对应行。
- **GitHub Device Flow 登录**：提供 `Copilot: Sign In` / `Sign Out` / `Check Status` 命令；若本机已有 `~/.config/github-copilot/apps.json` 登录凭证（例如 Zed / Neovim 登录过），可自动复用、免重复登录。
- **动态状态栏菜单**：底部状态栏实时显示当前账号与启用状态，点击可快捷打开聊天、开关补全、登录/登出、检查状态或重启语言服务。
- **自动容错恢复**：后台语言服务意外退出时自动检测并重启恢复，历史会话在重启后也可无缝续聊。

## 前置条件

1. 需要拥有有效的 GitHub Copilot 订阅。
2. 安装官方 GitHub Copilot Language Server，并确保 `copilot-language-server` 在 `PATH` 中可用：

```sh
npm install -g @github/copilot-language-server
```

## 权限说明

本插件仅申请与本地官方 Copilot Language Server 通信所需的最小权限集合：

- **`process:copilot-language-server`（必需，高风险）**：仅用于启动用户本机安装的官方 `@github/copilot-language-server --stdio` 进程，并通过标准 stdin/stdout JSON-RPC（LSP）进行通信。插件本身**不申请任何 `net:` 网络权限**，不发起任何直连网络请求。
- **`storage`（必需，低风险）**：用于持久化保存行内补全开关状态、模型列表缓存，以及本地 Copilot Chat 历史会话记录（执行 `Copilot: Sign Out` 时会自动清理）。
- **`events`（必需，低风险）**：订阅 `EditorFocused`（让聊天上下文自动跟随当前聚焦文件）和 `FileClosed`（向语言服务同步 `textDocument/didClose`）。
- **`editor.read`（必需，低风险）**：用于执行 `Copilot: Ask About Selection` 或自动跟随当前编辑器时，读取当前文件或选中代码片段。
- **`project.read`（必需，低风险）**：用于 `@` 搜索项目文件、`+ Attach file` 读取附加文件、点击 `file:line` 胶囊跳转到对应文件行号，以及将当前打开的工作区根目录同步给本地语言服务。
- **`project.write`（可选，高风险）**：仅在 Agent / Bypass 模式下，用于按 Copilot 的请求新建或修改工作区文件（Agent 模式每次写入前都会展示 diff 并征求确认）。只用 Ask 模式或行内补全时不需要。
- **`clipboard`（可选，中风险）**：在执行 `Copilot: Sign In` 时复制设备码，以及在 Copilot Chat 代码块点击 `Copy` 时写入剪贴板。

## 命令列表

- `Copilot: Quick Chat (Popup)` — 以居中快捷浮窗形式打开 Copilot Chat。
- `Copilot: Open Chat Sidebar` — 在右侧工具栏打开 Copilot Chat 侧边栏。
- `Copilot: Ask About Selection` — 附带当前编辑器选区（或文件）上下文打开 Copilot Chat。
- `Copilot: Sign In` — 通过 GitHub Device Flow 登录（或检测已有登录状态）。
- `Copilot: Check Status` — 检查当前账号认证与订阅状态。
- `Copilot: Sign Out` — 退出 GitHub Copilot 登录并清理本地会话缓存。
- `Copilot: Enable / Disable` — 开启或关闭行内代码补全。
- `Copilot: Restart Language Server` — 重启后台 `copilot-language-server` 进程。

## 构建与测试

```sh
rustup target add wasm32-wasip2
cargo test
openidea-plugin build
```

## 开源协议

MIT — 详见 [LICENSE](LICENSE)。
