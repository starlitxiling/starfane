<p align="center">
  <img src="assets/logo.svg" width="96" height="96" alt="starfane logo" />
</p>

<h1 align="center">starfane</h1>

<p align="center">
  <strong>轻量级 Rust 单二进制多 Agent 控制面：跨 <code>tmux</code>、<code>zellij</code>（0.44+）与多机联邦节点统一编排 Claude Code、Codex CLI、Antigravity (<code>agy</code>)、DeepSeek Harness (<code>dsh</code>)、外部自定义 CLI 与可选 Shell 窗格。</strong>
</p>

<p align="center">
  <a href="README.md">English</a> · 简体中文
</p>

<p align="center">
  <a href="https://github.com/starlitxiling/starfane/releases"><img src="https://img.shields.io/github/v/release/starlitxiling/starfane?logo=github&label=release" alt="GitHub Release" /></a>
  <img src="https://img.shields.io/badge/rust-1.82%2B-orange?logo=rust" alt="Rust 1.82+" />
  <img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT License" />
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey" alt="Platform macOS | Linux" />
  <img src="https://img.shields.io/badge/architecture-BYO--tmux%20%C2%B7%20Zellij%20%C2%B7%20Zero%20Headless-1E1D1B" alt="BYO-tmux · Zellij · Zero Headless" />
  <img src="https://img.shields.io/badge/privacy-Zero%20Telemetry%20%C2%B7%20Local--First-237A4B" alt="Privacy: Zero Telemetry · Local-First" />
</p>

<p align="center">
  <a href="#feature-verification-status">🧪 功能实测状态</a> ·
  <a href="#一键-ai-交互式部署与配置推荐">🤖 一键 AI 交互搭建（最前）</a> ·
  <a href="#手动安装">🛠 手动安装</a> ·
  <a href="#核心特性">✨ 核心特性</a> ·
  <a href="#隐私与零遥测承诺">🔒 隐私承诺</a> ·
  <a href="#配置参考configstarfaneconfigtoml">⚙️ 配置参考</a> ·
  <a href="#路线图">🗺 路线图</a>
</p>

---

## Web 控制台预览

<p align="center">
  <img src="assets/preview.png" width="100%" alt="starfane Web console preview" />
</p>

---

<a id="feature-verification-status"></a>

## 功能验证状态（实机已跑通 vs 仅单测）

> 为避免把「仅写了代码/单测」误当成「全链路已实机验证」，下表按实际验证深度严格分级标注：
>
> - **✅ 已实机跑通**：已在真实 Apple Silicon macOS 本机与远端 macOS SSH 主机、真实编码 CLI、`tmux`、桌面/移动端浏览器与真实飞书会话中日常端到端验证通过，同时配有自动化测试。
> - **🧪 自动化测试通过（实机未充分验证）**：已通过 Rust 单元/集成测试及 GitHub Actions CI（`ubuntu-24.04` / `macos-15`），但尚未在长期真实业务流或对应目标系统上充分实机压测。
> - **🚧 仅代码与 Mock 单测（未实机接通）**：仅针对本地 Mock 服务/Stub 完成单元测试，**尚未接入真实第三方平台账号、外部守护进程或对应系统验证**，使用前请留意潜在边界问题，欢迎反馈 Issue 或 PR。

| 功能模块 | 子功能 / 能力 | 当前状态 | 验证依据与边界说明 |
| :--- | :--- | :--- | :--- |
| **平台与自启服务** | macOS Apple Silicon（`aarch64-apple-darwin`）与 `starfane service install`（`LaunchAgent`） | **✅ 已实机跑通** | 已在本机及远端 Apple Silicon Mac 长期编译、安装并配置 `LaunchAgent` 自启 |
| **平台与自启服务** | Linux（`x86_64` / `aarch64`）编译与自动化测试 | **🧪 自动化测试通过（实机未充分验证）** | 仅通过 GitHub Actions `ubuntu-24.04` CI 全量测试，尚未在真实 Linux 桌面/服务器实机跑通 |
| **平台与自启服务** | Linux `systemd --user`（`starfane service install`）与 macOS Intel（`x86_64`） | **🚧 仅代码与 Mock 单测（未实机接通）** | 仅做了配置生成单元测试，未在真实 `systemd --user` 或 Intel Mac 上实机跑通 |
| **平台与自启服务** | Homebrew Tap 一键安装（`brew install starlitxiling/tap/starfane`） | **✅ 已实机跑通** | `Formula/starfane.rb` 已锚定 GitHub Releases 四架构校验值并同步至 `starlitxiling/homebrew-tap`（`service do` 段已通过语法检查；macOS 日常自启推荐 `starfane service install` `LaunchAgent`） |
| **终端复用与 Agent** | `tmux`（本机 & 远端 SSH）+ `agy` / `claude` / `codex` / `dsh` / `shell` 窗格 | **✅ 已实机跑通** | 日常实机跑通发现、7 重安全门禁、休眠/唤醒、多选/Write-in 交互、`dsh` ACP 桥接（默认 `workspace-write`）与 `.zstd` 用量回填、跨 Agent `/rewind` 及跨端全链路子会话静默 |
| **终端复用与 Agent** | 声明式外部编码 CLI 适配器（`[[custom_agents]]` / `adapters/*.toml`，含 `aider` / `opencode` / `goose` / `qwen-code` 预设） | **🧪 自动化测试通过（实机未充分验证）** | 已覆盖预设展开、交互启动/休眠恢复、进程发现与 JSON Hook 归一化（含 `subagent_id` 提取）集成测试 |
| **终端复用与 Agent** | 多 Agent 瞬时 `401` / `404` / `429` / `5xx` / 断流自动容错（`[recovery]`） | **✅ 已实机跑通** | 7 重安全门禁守卫自动 `continue`、行内满意度问卷自动按 `0` 跳过、指数退避与每小时熔断转人工 |
| **终端复用与 Agent** | `zellij`（`>= 0.44`，可与 `tmux` 同时共存：本机、远端 SSH 与 KDL 布局备份恢复） | **🧪 自动化测试通过（实机未充分验证）** | 经 `LocalMuxPool` 与 `tmux` 并存（`%N` vs `zj:` 命名空间）；单元测试与模拟 CLI 通过，尚未高频实战 |
| **存储与重启保持** | 单文件 SQLite WAL（`~/.local/state/starfane/starfane.db`） | **✅ 已实机跑通** | 自动迁移旧 `state.json` / `usage_daily.json` / `audit.jsonl` / `tmux-backups` 并定期清理过期数据 |
| **存储与重启保持** | 跨 Agent 统一记忆管理（`starfane.db` v3 中英文 FTS5 全文索引、本机核心记忆只读自动同步、墓碑防复活与手改锁定） | **✅ 已实机跑通** | 自动监听本机 Claude 自动记忆、Codex 后台归纳摘要与 AGY 规则/知识，并通过 `memory_search`/`save`/`update`/`forget` 4 个 MCP 工具跨端共享 |
| **存储与重启保持** | 多机 `tmux` 布局与多 Agent 备份恢复（`preserve` / `suspended` / `active`、`--all-hosts`） | **✅ 已实机跑通** | 空列表防覆盖与飞书话题锚点跨重启自动续接均已在本机 + 远端 SSH 实机跑通 |
| **Web 控制台与观测** | 内嵌 Web 控制台（桌面/手机/iPad、三态主题、TOC、贴图、Nerd Font/PUA、单 Leader SSE、端到端 RTT、按工作区归组、`dsh`/跨端 `/rewind`） | **✅ 已实机跑通** | 已通过真实桌面/手机浏览器、无头 Chrome/Playwright 视觉自检及日常多机运行；含 `starfane-sessions` 自动派生 LRU 休眠与 `codex archive` |
| **Web 控制台与观测** | 会话级通用「关联文档」面板（`[docs]`）+ 反引号网址新标签页跳转 & 4 项自选 `file://` 弹窗（含按需 SSH 预览） | **✅ 已实机跑通** | 内置飞书/Lark、企微/腾讯文档、钉钉、Notion、语雀、Google Docs、Confluence 与私有域名识别；远端 `file://` 定型保留四类动作供用户按需选择（SSH 预览、Remote-SSH IDE、同步副本、复制路径/`scp`） |
| **Web 控制台与观测** | 跨主机会话正文全局搜索（`⌘K`）、输入框 `@file` 自动补全、内置 Git Diff 逐行批注回传、本机/云端端口探测预览、移动端扫码 / 6 位短码配对 | **✅ 已实机跑通** | 已在本机守护进程 + 桌面/移动端浏览器实机端到端验证并含完整单元/HTTP 集成测试 |
| **Web 控制台与观测** | 多 Agent 账号配额与用量明细按需查询（**AGY**、**Codex** + `/ultrafast` 与重置券兑换、**DSH** 钱包/API 余额） | **✅ 已实机跑通** | AGY、Codex（`account/usage/read` + `rateLimitResetCredit/consume`）与 DeepSeek Harness 均已实机跑通，严格只读按需触发 |
| **Web 控制台与观测** | **Claude** 账号配额实时查询 | **🚧 仅代码与 Mock 单测（未实机接通）** | 目前仅在 `QuotaProvider` 预留接口占位（`StubQuotaProvider`） |
| **多机联邦与组网** | 免安装 SSH `ControlMaster`（`kind = "ssh"`、窗格发现、增量日志镜像、休眠/唤醒、远端快照、远端 HTTP `/mcp` 与跨机文件读/Diff） | **✅ 已实机跑通** | 已在真实局域网多台 macOS 主机间长期运行 `session_files` / `read_session_file` / `session_git_diff` 与熔断恢复 |
| **多机联邦与组网** | EasyTier 私有组网（`allow_easytier` / `presets = ["easytier"]`）、只读组网环境探测（`GET /api/network/probe`）与 `AccessGate` | **✅ 已实机跑通** | 已长期用于手机/多机经 EasyTier 访问控制台与飞书卡片直达链接，含测试覆盖 |
| **多机联邦与组网** | 对称 Mutagen 双向文件同步（`[sync]`） | **✅ 已实机跑通** | 已用 `mutagen 0.18.1` 在本机与 SSH 主机间实机跑通工作区双向同步与跨机算力路由 |
| **多机联邦与组网** | Tailscale / ZeroTier / WireGuard / Headscale / frp / Cloudflare Tunnel 预设（`[web].presets`）与 `scoped_tokens` | **🧪 自动化测试通过（实机未充分验证）** | 已通过 `AccessGate` CIDR/Host 与反向隧道强制鉴权校验测试，尚未在真实公网隧道长期实测 |
| **多机联邦与组网** | 泛用远控与隧道桥接节点（`kind = "bridge"`：ToDesk / 向日葵 / UU远程 / `cloudflared` / `frp` / 自定义命令） | **🧪 自动化测试通过（实机未充分验证）** | 已通过非 stdin 模拟桥接器发现、7 重门禁与分块 Base64+SHA256 文件往返测试，未接真实商用远控客户端长期实测 |
| **多机联邦与组网** | 对等 Peer `starfaned` 联邦（`kind = "peer"`、Split Ownership、多端点切换） | **🧪 自动化测试通过（实机未充分验证）** | 仅通过 `ssh_conduit_v2.rs` 等本地回环集成测试，未在跨机公网/内网对等节点实机部署 |
| **多机联邦与组网** | 跨主机对话转移（`starfane migrate` — Native Protobuf 重编码与 Handoff） | **🧪 自动化测试通过（实机未充分验证）** | 已通过单元及临时目录迁移测试，尚未在异构真实机器间高频实战 |
| **通知与移动交互** | 飞书 / Lark（`[feishu]` 经 `lark-cli`：1 窗格 = 1 话题、Card 2.0 审批、`/snap`/`/stop`/`/suspend`/`/wake`/`/quota`/`/spawn`、单聊兜底、`overflow_mode = "web"`）与无限期/定时静音 | **✅ 已实机跑通** | 已通过真实 `lark-cli` 机器人长连接（`card.action.trigger` + `im.message.receive_v1`）日常高频实机验证，支持按渠道/全局禁用直到手动开启 |
| **通知与移动交互** | **Slack**（Socket Mode）与 **Discord**（Gateway v10 Forum/频道双向线程）+ `silent = true` 隔离 | **✅ 已实机跑通** | 已接入真实 Slack 与 Discord 实机跑通（1 窗格 = 1 线程/Forum 帖、原地更新锚点、审批按钮、`/snap`/`/stop`/`/suspend`/`/wake`/`/bind`/`/spawn`/`/mute`）；入站图片/文件下载转发为 **🧪 自动化测试覆盖**（Slack 需 `files:read` 权限）；`.md` 附件外发与原地翻页按钮仍在 Roadmap |
| **通知与移动交互** | 飞书 `overflow_mode = "doc"` / `"attachment"` / `"cards"` | **🧪 自动化测试通过（实机未充分验证）** | 已通过自动化测试，日常实机主用 `"web"` 模式 |
| **通知与移动交互** | Telegram、企业微信、QQ（OneBot v11）、通用 Webhook、macOS 原生通知 | **🚧 仅代码与 Mock 单测（未实机接通）** | 仅在 `notify_channels.rs` 中对接本地 Mock HTTP Server 通过单测，**未接入真实外部账号/机器人验证** |
| **Hook、MCP 与编排** | `starfane emit`（`<10ms`）、`install`/`uninstall`/`doctor`、18 工具 stdio & HTTP `/mcp`（`list_sessions`、`list_hosts`、`session_files`、`spawn_session`、`memory_*` 等） | **✅ 已实机跑通** | 已在真实 `claude`、`codex`、`agy`、`dsh` 日常会话中持续验证 |
| **Hook、MCP 与编排** | Feature Pipeline（`starfane pipeline`）、两速查错（`starfane debug`）、`handoff`/`review` 证据门禁 | **🧪 自动化测试通过（实机未充分验证）** | 已通过 `tools/fake-agent` 沙箱与集成测试，生产环境高强度实战较少 |

---

## 一键 AI 交互式部署与配置（推荐）

不用先通读整篇文档——直接把下面这段 **交互式向导 Prompt** 发给你的 Claude Code、Codex CLI 或 Antigravity（`agy`）。
Agent 会先**只读体检本机环境**，再像安装向导一样逐项**给出清晰选项**让你选定（安装方式、纳管 CLI、Web 权限与语言、单选/多选组合通知渠道或自定义、超长输出策略、多机联邦）；遇到需要人工授权的步骤（如飞书 / Slack / Discord / Telegram / 企微 / QQ / 私有组网），会**直接附上官方入口链接与最小权限清单**后再落盘启动。

```text
请帮我在当前机器上以「交互式向导」方式部署并按需配置 starfane（https://github.com/starlitxiling/starfane）：
整个过程严格遵循「先只读检查 -> 给出选项让我确认 -> 写入前展示预览 -> 涉及外部平台主动给出授权链接」的原则，不要在未经确认前安装软件、改写配置文件或开启任何外部联网通道。

### 第 1 步：只读环境体检
先静默检查并汇总给我看（暂不修改任何文件）：
- 操作系统 / 架构、是否已安装 brew / git / rustc & cargo (>= 1.82)
- 终端复用器：tmux 与 zellij (>= 0.44) 版本及当前是否已有运行中的会话
- 已安装的编码 Agent CLI：claude / codex / agy / dsh（以及是否已登录）
- 可选工具与组网：lark-cli 是否已安装及授权状态；是否检测到 EasyTier (10.144.144.x) 或 Tailscale (100.64.x / fd7a:) 网卡

### 第 2 步：向我提供清晰选项并等待我选择（支持单选、多选组合与「自定义」）
把体检结果列给我之后，按下面 6 项逐一给出选项（推荐项标出），等我回复编号或补充「自定义」需求后再动手：

1. **安装方式**
   - [A] 下载 GitHub Releases 预编译包（`v0.3.3` 推荐：支持 macOS Apple Silicon/Intel 与 Linux x86_64/ARM64：https://github.com/starlitxiling/starfane/releases/latest）
   - [B] 通过 Cargo 安装或从 `main` 源码编译（`cargo install starfane` 安装 `crates.io v0.3.3`，或克隆后 `cargo build --release --bin starfane`；若无 Rust 1.82+ 先请求授权再装）
   - [C] Homebrew Tap 一键安装（`brew install starlitxiling/tap/starfane`，macOS / Linux 推荐）
   - [自定义] 例如自定义安装目录或使用 release-fast 本地构建

2. **Agent 纳管与终端持久化**（可多选，默认开启已检测到的全部 CLI）
   - [A] 纳管已检测到的 claude / codex / agy / dsh 官方 Hook 与 stdio MCP [tmux 已实机跑通；Zellij 可并存但仅自动化测试覆盖]
   - [B] 同时开启普通 Shell/监控/脚本窗格发现（[discovery] include_shell_panes = true）
   - [C] 开启 tmux 定期布局备份与重启后自动恢复会话（[tmux.backup] enabled + auto_restore_on_start）[已实机跑通]
   - [自定义] 指定仅安装某几个 Agent 或仅限某个项目目录（--scope project）

3. **Web 控制台访问范围、端口与界面语言**
   - [A] 仅本机回环安全模式（推荐默认：127.0.0.1:27418 + 每次启动强制 Token 鉴权，零外部暴露）[已实机跑通]
   - [B] 私有组网远程访问（绑定 0.0.0.0，自动放行检测到的 EasyTier [已实机跑通] 或 Tailscale [仅测试覆盖] 预设与自定义端口）
   - [自定义] 指定自定义端口 / allowed_cidrs / 反向代理域名 allowed_hosts / 只读访问令牌 scoped_tokens
   - 同时确认 Web 界面语言：lang = "zh"（默认简体中文）或 lang = "en"（英文）

4. **移动通知与交互渠道**（支持单选、多选组合如 `1+2` / `1+7`、或跳过）
   - [0] 暂不开启（默认零外联请求，最隐私轻量）
   - [1] 飞书 / Lark [已实机跑通]（旗舰双向控制面：私有话题群「1 窗格 = 1 话题」锚点卡原地更新 + @机器人/卡片输入回传 + 单聊独立兜底助手）
   - [2] Slack [已实机跑通]（Socket Mode 双向机器人与 Block Kit 交互卡片，或 Incoming Webhook / Bot API）
   - [3] Discord [已实机跑通]（Gateway v10 Forum/频道双向线程与交互审批，或 Webhook 富文本 Embed）
   - [4] Telegram [仅单测，未实机验证]（Bot API，支持绑定群组论坛话题 thread_id 与反代）
   - [5] 企业微信 WeCom [仅单测，未实机验证]（群机器人 Markdown Webhook）
   - [6] QQ [仅单测，未实机验证]（OneBot v11：NapCat / Lagrange / LLOneBot 群聊/私聊）
   - [7] macOS 本机原生桌面通知 和/或 自定义通用 Webhook [仅单测，未实机验证]
   - [自定义] 多渠道按项目/主机分流（[[notify_routes]] / 多套 Profile / 自定义唤醒静默窗口）

5. **超长输出承载策略**（仅在开启通知时询问；推荐按是否已组私网选择）
   - [A] web [已实机跑通]（默认推荐，适合已开 EasyTier / Tailscale / 本机直连）：短输出直接内联，中输出默认折叠，超长输出在卡片内原地「展开第 2/N 页」翻页并附 Web 控制台直达按钮
   - [B] doc [仅测试覆盖]（无局域网用户推荐）：超长输出自动创建飞书云文档并在卡片附打开链接，失败自动降级为 .md 附件
   - [C] attachment [仅测试覆盖]：随卡发送完整 Markdown (.md) 附件文件
   - [D] cards [仅测试覆盖]：连续发送多张折叠续卡完整呈现
   - （若选了飞书：一并确认是否由我调用 lark-cli 自动创建一个仅含你与机器人的私有话题群「Starfane 控制台」，以及是否在单聊启用独立兜底 Agent 会话）

6. **多机联邦与跨设备协同**（可选）
   - [A] 仅管理当前本机（默认）
   - [B] 添加免安装 SSH 远端主机 [已实机跑通]（kind = "ssh"，复用 ~/.ssh/config ControlMaster，无须在远端装服务）
   - [C] 添加对等 Peer starfaned 节点 [仅集成测试，未跨机实测]（kind = "peer"，支持 Split Ownership 凭证本地隔离与对话代理）
   - [自定义] SSH 与 Peer 混搭及自定义主机展示名

### 第 3 步：需要手动授权或获取凭证时，直接给出官方链接与最小指引
根据我在第 2 步的选择，如果某项需要我手动登录授权、创建机器人或生成 Webhook，请**立即暂停并列出直接可点击的官方链接与最小操作清单**等我完成，不要自己猜测凭证；所有密钥仅写入 `~/.config/starfane/config.toml`（权限 600）或环境变量（`*_env`），严禁写入仓库或回显明文：
- 飞书开放平台（创建自建应用 / 开启机器人能力 / 开通 `im:message`、`im:chat:create`、`cardkit:card:write`、`docs` 按需权限，并引导安装与登录 `lark-cli`）：https://open.feishu.cn/app （国际版 Lark：https://open.larksuite.com/app ）
- Slack Apps（创建 Incoming Webhook 或 Bot Token `chat:write`）：https://api.slack.com/apps
- Discord 开发者与 Webhook（频道设置 -> 整合 -> Webhook，或管理 Bot）：https://discord.com/developers/applications
- Telegram BotFather（发送 `/newbot` 获取 Bot Token）：https://t.me/BotFather
- 企业微信管理后台（或在企微群右键 -> 添加群机器人 获取 Webhook Key）：https://work.weixin.qq.com/wework_admin/frame
- QQ OneBot v11 协议端（如 NapCatQQ，启用 HTTP API 端口）：https://github.com/NapNeko/NapCatQQ
- 私有组网（如需无公网 IP 远程直达 Web 控制台）：EasyTier https://easytier.cn/ ｜ Tailscale https://tailscale.com/download

### 第 4 步：变更预览、安装落盘与端到端验收
1. 执行 `starfane doctor` 与 `starfane install --all --dry-run`，把待写入的 Hook / MCP 与 `~/.config/starfane/config.toml` 配置预览发我确认。
2. 确认后执行安装，生成或更新 `~/.config/starfane/config.toml`（现有配置先备份 `.bak`），执行 `starfane daemon --detach --restart`。
3. 核验 `http://127.0.0.1:<port>/api/health` 返回正常；若配置了通知渠道，发送一次测试通知（如 `POST /api/feishu/test` 或 `POST /api/notifiers/<id>/test`）确认送达；最后运行 `starfane web --print-url --no-open` 把可点击的控制台地址与使用摘要发给我。
```

<details>
<summary>🔗 常用外部授权 / 组网 / 机器人创建直达链接清单（随时点开查阅）</summary>

| 用途 | 官方直达链接 | 实测状态与说明 |
| :--- | :--- | :--- |
| **飞书开放平台 / Lark** | [open.feishu.cn/app](https://open.feishu.cn/app) · [Lark](https://open.larksuite.com/app) | **已实机跑通。** 开启机器人能力；话题群/回复需 `im:message` / `im:chat:create` / `cardkit:card:write`；云文档模式（`overflow_mode = "doc"`）需用户侧 `docx:document`；配合 `lark-cli` 使用 |
| **Slack Apps** | [api.slack.com/apps](https://api.slack.com/apps) | **Socket Mode 已实机跑通。** 推荐开启 Socket Mode 双向控制（`xapp-...` + `xoxb-...`，权限 `chat:write` / `channels:history` / `groups:history` / `commands`，接收附件需加 `files:read`），亦支持 Incoming Webhook |
| **Discord** | [discord.com/developers/applications](https://discord.com/developers/applications) | **Gateway v10 已实机跑通。** 支持 Bot Gateway 双向模式（`bot_token` + `forum_channel_id` 1 窗格 1 帖及状态 Tag，或普通频道 `channel`；需勾 `Message Content Intent`），亦支持 Webhook（`STARFANE_DISCORD_WEBHOOK`） |
| **Telegram** | [t.me/BotFather](https://t.me/BotFather) | **仅 Mock 单测，未实机验证。** `/newbot` 获取 Token（`STARFANE_TG_TOKEN`），支持群组论坛话题 `thread_id` |
| **企业微信** | [work.weixin.qq.com](https://work.weixin.qq.com/wework_admin/frame) | **仅 Mock 单测，未实机验证。** 在企微群「添加群机器人」复制 Webhook 地址（`STARFANE_WECOM_WEBHOOK`） |
| **QQ (OneBot v11)** | [github.com/NapNeko/NapCatQQ](https://github.com/NapNeko/NapCatQQ) | **仅 Mock 单测，未实机验证。** 启用 OneBot v11 HTTP API（如 `http://127.0.0.1:3000`）并填写 `group_id` / `user_id` |
| **私有组网（可选）** | [easytier.cn](https://easytier.cn/) · [tailscale.com/download](https://tailscale.com/download) | **EasyTier 已实机跑通 · Tailscale 仅测试覆盖。** 开启 `presets = ["easytier"]` 或 `["tailscale"]` 后，手机与电脑即可通过内网地址直连 Web 控制台与超长输出页 |

</details>

---

## 核心特性

- **零 Headless · BYO-`tmux` 与 `zellij`（0.44+）共存**：通过统一的 `TerminalMux` 抽象与 `LocalMuxPool` 同时并存运行 `tmux` *（已实机跑通）* 与 `zellij >= 0.44` *（仅自动化测试覆盖）*，保留你长期运行的交互式 `claude`、`codex`、`agy` 与 `dsh` 窗格；启用 `[discovery] include_shell_panes = true` 后可一并纳管普通终端/训练/监控窗格（`shell`）；新建交互会话默认工作目录 `~/.agent_session`（MCP 自动派生会话可隔离在 `starfane-sessions`，支持 LRU 闲置休眠与 `codex archive`）。
- **亚 10ms Hook 热路径**：`starfane emit` 仅依赖 Rust 标准库（无异步运行时冷启动开销），通过本地 UDS（`starfaned.sock`）上报事件，守护进程重启期间自动落盘 spool 补传。
- **单文件 SQLite WAL 元数据存储（`starfane.db`）**：将状态快照、每日 Token 账本、审计日志、Hook 事件与多机 `tmux` 备份统一存入 `<state_dir>/starfane.db`，支持旧版 JSON/JSONL 首次启动无感自动导入及定期清理保留策略。
- **全量历史浏览、双语部署与零乱码内嵌 Web 控制台**：前端拆分为零构建原生 ES Modules（`web/app.js` + `web/js/*.js`）并支持零拷贝 ETag `304` 缓存；支持部署期指定界面语言（`[web] lang = "zh" | "en"` 或 `starfane daemon --lang zh|en`，默认中文 `"zh"`），支持工作区优先归组、游标分页全量对话记录 + 逐轮真实模型/推理档位标注、全量终端滚动历史、跨 Agent `/rewind`（AGY/Claude 原生 + Codex `thread/revert`）、按需 **AGY / Codex（含重置券兑换）/ DSH** 配额查询，以及离屏 `<canvas>` Nerd Font 探测与 PUA 兼容映射。
- **多机联邦（`[[nodes]]`）与对称 Mutagen 工作区同步（`[sync]`）**：支持在同一台 Hub 上混搭 **SSH ControlMaster 免安装节点**（`kind = "ssh"` *已实机跑通*；远端 `zellij >= 0.44` *仅自动化测试覆盖*）与 **对等 `starfaned` 联邦节点**（`kind = "peer"` *仅集成测试覆盖*），配合对称 **Mutagen 双向工作区同步（`[sync]` *已实机跑通*）** 与远端 HTTP `/mcp` 文件/Diff 工具（`session_files` / `read_session_file` / `session_git_diff`），实现灵活跨机算力组合。
- **按需启用多渠道双向控制与跨 Agent 子会话静默**：全新安装默认静默。`[feishu]` 飞书双向卡片、**Slack Socket Mode** 与 **Discord Gateway v10** 均已**实机跑通**（1 窗格 = 1 话题/Forum 帖、审批按钮与 `/snap`/`/stop`/`/suspend`/`/wake`/`/bind`/`/spawn`/`/mute`、按渠道/全局「禁用直到手动开启」以及 `silent = true` 测试隔离）；其余通道（`telegram`、`wecom`、`qq` OneBot v11、`webhook`、`macos`）通过本地 Mock 集成测试 *（🚧 尚未实机验证）*。跨 Agent 子会话全链路静默与 **Split Ownership** 机制严格屏蔽 Worker 噪音并隔离节点凭证。
- **原生 `tmux` 与 `Zellij` 定期快照与重启自动恢复**：内置 `[tmux.backup]` 支持定期保存去重后的多机 `tmux` 会话/窗口/分屏布局与本机 `Zellij` KDL 布局快照至 `starfane.db`，支持守护进程启动时在空环境下自动重建现场（`auto_restore_on_start = true`）并按 `preserve` / `suspended` / `active` 模式恢复 `agy --resume` / `claude --resume` / `codex resume`（`starfane tmux backup | restore | backups`）；配合 `starfane service install` 实现开机自启（macOS `LaunchAgent` *已实机跑通*，Linux `systemd --user` *未实机验证*）。
- **Swarm 子会话可观测与防误报证据门禁**：自动折叠父子会话与 Swarm Worker，实时展示上下文占比与生成速度（`tok/s`）；内置 **新功能协作（Feature Pipeline）** 与 **两速查错（Two-Speed Debug）**，支持自然语言阶段模型绑定与确定性 G1/G2/G3 证据核验 *（自动化测试覆盖）*。
- **组网无关通用访问门禁（`AccessGate`）**：启动期预编译 IPv4/IPv6 `allowed_cidrs`、精确与 `*.suffix` 通配 `allowed_hosts`（适配反向代理 80/443/自定义端口）、具名 `presets`（`easytier` *已实机跑通* / `tailscale` *仅测试覆盖*）以及 `[[web.scoped_tokens]]` *（仅测试覆盖）*，在网关层严格拦截未授权局域网与公网访问（`403`）。

---

## 隐私与零遥测承诺

`starfane` 坚持 **100% 本地优先（Local-First）**，郑重承诺**绝不收集、上传、追踪或利用任何用户数据**：

- **彻底零遥测（不是默认开启再让你关）**：代码中不含任何埋点、统计分析或错误上报 SDK（无 PostHog / Sentry / Axiom / 第三方遥测端点），无联网检查更新，Web 前端零外部 CDN 与外链字体，且响应头强制开启严格 CSP（`default-src 'self'; connect-src 'self'`）。
- **代码、对话与凭证绝不出本机**：`starfane` 不会上传你的 Prompt、转录对话、代码内容、本地目录路径、用量统计，更不会读取或哈希你的 `claude` / `codex` / `agy` / `dsh` 登录凭证来生成跨设备追踪 ID；不依赖、也不提供任何云端中继服务器。
- **默认零外联请求**：默认配置下（未配置 `[[nodes]]` 与通知渠道时），`starfaned` **不会发起任何一条外部网络连接**，所有状态与数据均仅保存在本机 Unix Socket（`starfaned.sock`）与 `~/.local/state/starfane/` 目录内。
- **所有出网行为均显式配置、清晰可审计**：只有当你在 `~/.config/starfane/config.toml` 中主动填写目标地址时，程序才会连接你自己指定的远端主机（`crates/starfane-daemon/src/nodes.rs`）或你自己配置的通知通道（`crates/starfane-daemon/src/notify.rs`、`lark.rs`）；多机协同默认采用凭证本地隔离（Split Ownership），工作机密钥绝不跨机同步。
- **不必轻信口号，随时可验证**：整个项目为轻量单二进制 Rust 工程 + 零 `node_modules` 前端，完全支持断网 / 离线环境运行；你可以直接审查上述出网代码，我们也承诺未来版本绝不静默引入任何形式的遥测或数据收集。

---

## 系统架构

<p align="center">
  <img src="assets/architecture.png" width="100%" alt="starfane Architecture Diagram (BYO tmux, starfaned daemon, Control Surfaces)" />
</p>

## 两大工作流与证据门禁

<p align="center">
  <img src="assets/workflow.png" width="100%" alt="starfane Feature Pipeline and Two-Speed Debug Workflows with G1/G2 Evidence Gate" />
</p>

---

## 手动安装

#### 环境准备

- **Rust `1.82+`** 与 Cargo *（当前已在 macOS Apple Silicon 实机验证；Linux 仅经 GitHub Actions `ubuntu-24.04` CI 编译测试）*
- **`tmux`** *（已实机跑通）* 与/或 **`zellij` `>= 0.44`** *（可选；已安装时自动识别，当前仅自动化测试覆盖）*
- 已安装并登录至少一个编码 Agent CLI：[`claude`](https://docs.anthropic.com/en/docs/claude-code)、[`codex`](https://developers.openai.com/codex/cli)、`agy` 或 `dsh`（DeepSeek Harness）
- *（可选）* `lark-cli`（若需要飞书双向卡片通知）

#### 1. 安装

**预编译二进制包（GitHub Releases — `v0.3.3`，推荐）**：

从 [GitHub Releases](https://github.com/starlitxiling/starfane/releases/latest) 下载对应架构的 `starfane-<tag>-<target>.tar.gz`（含 `aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`）：

```bash
tar -xzf starfane-*.tar.gz
mkdir -p ~/.local/bin
install -m 755 starfane-*/starfane ~/.local/bin/starfane
```

**从 `crates.io`（`v0.3.3`）安装或从源码编译（Rust `1.82+`）**：

```bash
# 从 crates.io 直接安装：
cargo install starfane

# 或从 Git main 分支编译：
git clone https://github.com/starlitxiling/starfane.git
cd starfane
cargo build --release --bin starfane
mkdir -p ~/.local/bin
install -m 755 ./target/release/starfane ~/.local/bin/starfane
```

**Homebrew Tap（macOS Apple Silicon / Intel & Linux）**：

```bash
brew tap starlitxiling/tap
brew install starlitxiling/tap/starfane
```

确认 `~/.local/bin` 已在 `PATH` 中，并执行自检：

```bash
starfane doctor
```

### 2. 安装官方 Hook 与 MCP

先用 `--dry-run` 预览配置变更（实际写入时会自动备份原文件，严格保留非 starfane 的现有 hooks 与 Codex `notify`）：

```bash
starfane install --all --dry-run
starfane install --all
```

> 也可通过 `--agent claude|codex|agy|dsh` 单独安装，或 `--scope project` 仅安装到当前仓库；随时可执行 `starfane uninstall --all` 完整无损回滚。

### 3. 启动守护进程并打开控制台

```bash
starfane daemon --detach
starfane web
```

仅打印解析后的控制台地址而不拉起浏览器：

```bash
starfane web --print-url --no-open
```

---

## 配置参考（`~/.config/starfane/config.toml`）

```toml
[web]
bind = "127.0.0.1"              # 若通过私有组网或反向代理对外开放可设为 "0.0.0.0"
port = 27418                    # 避开常见端口冲突，可按需改为任意自定义端口
lang = "zh"                     # 部署期网页界面语言："zh"（默认中文）或 "en"（英文，网页内不提供切换）
auth_enabled = true             # 默认开启 Token 鉴权（含 scoped_tokens）；仅在可信组网 CIDR 下可设为 false
allowed_cidrs = []              # 组网无关 IPv4/IPv6 白名单，如 ["10.88.0.0/16", "fd00::/8"]
allowed_hosts = []              # 精确或 *.suffix 域名白名单，如 ["console.example.com", "*.ts.net"]
presets = []                    # 可选具名预设：["easytier", "tailscale", "zerotier", "wireguard", "headscale", "frp", "cloudflare_tunnel"]
                                # 注：启用 "frp" 或 "cloudflare_tunnel" 时强制要求 auth_enabled = true
zerotier_cidrs = []             # 可选 ZeroTier 网段（配合 presets = ["zerotier"]，亦自动识别本机 zt* 网卡）
wireguard_cidrs = []            # 可选 WireGuard 网段（配合 presets = ["wireguard"]，亦自动识别本机 wg* 网卡）
allow_easytier = true           # 旧版预设开关（完全兼容）
easytier_cidrs = ["10.144.144.0/24"]
allow_tailscale = false         # 旧版 Tailscale 开关（放行 100.64.0.0/10、fd7a:115c:a1e0::/48 与 *.ts.net）
terminal_font = ""              # 可选终端字体名（如 "JetBrainsMono Nerd Font"），前置到 Web 终端字体栈
                                # 也可将字体放入 ~/.config/starfane/fonts/terminal.woff2（或 .ttf）自动加载

# 可选作用域令牌（如只读观察端或联邦 Hub 客户端）
# [[web.scoped_tokens]]
# label = "viewer"
# token_env = "STARFANE_VIEWER_TOKEN"
# read_only = true

[notify]
watch_window_secs = 90
escalate_after_secs = 180
away_digest_after_secs = 600    # 离开电脑期间聚合多会话完成通知，防止卡片轰炸
cooldown_secs = 120

[gate]
user_inactive_secs = 15
paste_settle_ms = 250
ack_timeout_ms = 4000
max_pointer_len = 300

# 飞书话题控制面与双向卡片（启用后自动合成逻辑 ID "feishu-default"；已实机跑通）
[feishu]
enabled = false
lark_cli = "lark-cli"
chat_id = ""                    # 私有话题群 ID（推荐 chat_mode = "topic"，1 窗格 = 1 话题）
allow_open_ids = []
allow_chat_ids = []             # 支持同时放行话题群与私聊 chat_id
topic_mode = true               # 开启话题群锚点状态卡原地 patch（/clear 或重启续用原话题）
thread_scope = "pane"           # 话题粒度："pane"（默认按窗格）| "window" | "session"
overflow_mode = "web"           # 超长输出："web"（已实机跑通）| "doc" | "attachment" | "cards"（其余仅测试覆盖）
web_base_url = ""               # 可选私有组网可达 Web 地址（如 "http://10.144.144.2:27418"）
doc_parent_token = ""           # 可选：overflow_mode = "doc" 时指定云文档目标文件夹/知识库 Token
p2p_fallback_enabled = true     # 私聊自由文本自动路由到本机独立兜底 Agent 并直接回投私聊
p2p_fallback_agent = "agy"      # 兜底 Agent："agy" | "claude" | "codex"
p2p_fallback_cwd = ""           # 留空默认使用 $HOME
p2p_fallback_tmux_session = "starfane-p2p"
mention_in_topic_replies = true # 在话题卡片/文本回复前自动附带 <at user_id="..."> 触发飞书强提醒推送
mention_open_ids = []           # 显式指定 @提醒 的 open_id 列表（留空自动取话题触发者或 allow_open_ids）

# 按需启用的多渠道插件通知（Feishu、Slack Socket Mode 与 Discord Gateway v10 已实机跑通；其余通道仅通过本地 Mock 单测）
# [[notifiers]]
# id = "feishu-work"
# kind = "feishu"
# profile = "work"              # 可选 `lark-cli --profile <name>` 实现多租户隔离
# chat_id = "oc_xxx"
# ownership = "node_local"      # 默认仅推送本机会话通知（Split Ownership，隔离公司凭证）
#
# [[notifiers]]
# id = "tg-ops"
# kind = "telegram"
# bot_token_env = "STARFANE_TG_TOKEN"
# chat_id = "-1001234567890"
# thread_id = 42                # 可选群组话题 ID（message_thread_id）
# api_base_url = "https://api.telegram.org" # 可选反代/自定义 API 地址
# ownership = "hub"             # 允许在 Hub 侧为 SSH 免安装节点代发通知
#
# [[notifiers]]
# id = "discord-dev"
# kind = "discord"
# interactive = true            # 双向 Gateway v10（亦可用 `webhook_url_env` 配单向 Webhook）
# silent = true                 # 测试隔离：仅转发已绑定 / IM 启动 / test_tmux_sessions 的会话
# bot_token_env = "STARFANE_DISCORD_BOT_TOKEN"
# forum_channel_id = "1234567890123456789" # Forum 1 窗格 1 帖动态状态 Tag（或改填 `channel` 走普通频道子线程）
# ownership = "hub"
#
# [[notifiers]]
# id = "slack-ops"
# kind = "slack"
# webhook_url_env = "STARFANE_SLACK_WEBHOOK" # 单向 Incoming Webhook 模式（Block Kit）
# ownership = "hub"
#
# [[notifiers]]
# id = "slack-dev"
# kind = "slack"
# interactive = true            # 双向 Socket Mode（原地更新锚点、审批按钮、指令与入站附件）
# silent = true
# app_token_env = "STARFANE_SLACK_APP_TOKEN" # xapp-...
# bot_token_env = "STARFANE_SLACK_BOT_TOKEN" # xoxb-...
# channel = "C01234567"
# api_base_url = "https://slack.com/api"
# ownership = "hub"
#
# [[notifiers]]
# id = "wecom-ops"
# kind = "wecom"
# webhook_url_env = "STARFANE_WECOM_WEBHOOK" # 企业微信群机器人 Webhook（Markdown / 成员提醒）
# ownership = "hub"
#
# [[notifiers]]
# id = "qq-ops"
# kind = "qq"
# api_base_url = "http://127.0.0.1:3000"     # 自托管 OneBot v11 HTTP API（NapCat / Lagrange / LLOneBot）
# group_id = "123456789"                     # 支持 `group_id` 和/或 `user_id`（亦支持 `webhook_url_env` 网关）
# bot_token_env = "STARFANE_QQ_ONEBOT_TOKEN" # 可选 Bearer 访问令牌
# ownership = "hub"
#
# [[notifiers]]
# id = "hook-ops"
# kind = "webhook"
# url = "https://hooks.example.com/starfane"
# secret_env = "STARFANE_WEBHOOK_SECRET"     # 可选 Authorization: Bearer 密钥环境变量
#
# [[notifiers]]
# id = "macos-local"
# kind = "macos"
# sound = "Glass"               # 可选 macOS 通知提示音
#
# [[notify_routes]]
# node = "tencent"
# project = "workflow"          # 同时支持 `cwd`、`agent`、`event_kinds` 匹配
# notifiers = ["tg-ops", "discord-ops", "slack-ops", "wecom-ops", "qq-ops"]

[paths]
claude = "claude"
codex = "codex"
agy = "agy"
dsh = "dsh"
tmux = "tmux"
zellij = "zellij"

[agents]
force_auto_session_group = false # 设为 true 时强制所有 MCP 派生会话统一落入 `starfane-sessions`

[discovery]
include_shell_panes = false     # 设为 true 可在控制台一并显示普通 tmux/zellij shell 与脚本窗格
auto_spawned_idle_suspend_mins = 20        # Agent 自动派生会话闲置超时自动休眠分钟数（0 为关闭）
auto_spawned_max_awake_idle_per_host = 6   # 单机自动派生清醒空闲会话 LRU 上限（0 为关闭）

[tmux]
socket_name = ""                # 可选 `tmux -L <name>`

[tmux.backup]
enabled = false                 # 开启定期 tmux 布局与 Agent 恢复快照（统一存储于 <state_dir>/starfane.db）
interval_secs = 300             # 启用后最小 10 秒
max_snapshots = 20              # starfane.db 内各主机历史快照滚动保留数量
auto_restore_on_start = false   # 守护进程启动且当前无 tmux 会话时自动从最新快照恢复
restore_agents = true           # 重建窗格后自动恢复 `agy` / `claude --resume` / `codex resume`
restore_bypass_permissions = false
restore_mode = "preserve"       # 恢复策略："preserve"（按关机前状态）| "suspended" | "active"
exclude_sessions = []

[zellij]
enabled = true                  # 自动发现并接管本机 Zellij（>= 0.44）会话（当前仅自动化测试覆盖，未实机充分验证）

[node]
id = "local"
display_name = "Local"          # 运行期可通过 Web 弹窗或 POST /api/hosts/{id}/rename 重命名

# 多机联邦节点：支持 SSH 免安装（已实机跑通）与 Peer starfaned（仅集成测试覆盖）混搭
# [[nodes]]
# id = "gpu-box"
# display_name = "GPU 服务器"
# kind = "ssh"
# ssh_target = "ubuntu@gpu-box" # user@host 或 ~/.ssh/config 别名
# zellij_enabled = true         # 默认 true：零额外 RTT 发现并控制远端 Zellij（>= 0.44，仅测试覆盖）
# zellij_bin = "zellij"         # 可选远端 zellij 可执行路径（默认 "zellij"）
# include_shell_panes = true
# notify_ownership = "hub"      # SSH 节点默认由 Hub 代发通知
#
# [[nodes]]
# id = "mac-work"
# display_name = "公司 Mac"
# kind = "peer"
# endpoints = ["http://10.144.144.2:27418", "http://100.64.0.2:27418"]
# token_env = "STARFANE_MAC_WORK_TOKEN"
# notify_ownership = "node_local" # Peer 节点默认 Split Ownership：仅集成测试覆盖，未跨机实测
#
# # 可选：泛用远控 / 隧道命令桥接节点（ToDesk / 向日葵 / UU远程 / cloudflared / frp / custom）
# [[nodes]]
# id = "office-pc"
# display_name = "办公室工作站"
# kind = "bridge"
# bridge_provider = "cloudflared" # "todesk" | "sunlogin" | "uuremote" | "cloudflared" | "frp" | "custom"
# exec_cmd = ["ssh", "-o", "ProxyCommand=cloudflared access ssh --hostname %h", "dev@ssh.example.com"]
#
# # 可选：声明式注册外部编码 CLI（亦可拆分为独立文件放入 ~/.config/starfane/adapters/*.toml）
# [[custom_agents]]
# id = "aider"
# preset = "aider"                # 内置预设："aider" | "opencode" | "goose" | "qwen-code"
```

> **多机灵活算力路由与对称 Mutagen 同步（`[agents]` + `[sync]`）**：`kind = "ssh"` 跨机算力路由与 `[sync]` Mutagen 工作区双向同步（`mutagen 0.18.1`）均**已实机跑通**；用户也可按习惯自由组合任意 Agent 所在主机，配合远端 HTTP `/mcp` 只读文件/Diff 协作。

> **项目级通知路由（`.starfane/team.toml`）**：仓库内可通过 `[notify] notifiers = ["feishu-work"]` 或 `[[notify.routes]]` 仅引用逻辑通知 ID；配置解析器会严格拒绝任何内嵌 `token`、`secret`、`url`、`chat_id` 等敏感字段，杜绝密钥入库。

> **安全说明**：`starfaned` 在启动期预编译 `AccessGate`，对每个请求统一校验来源 IP（`peer_ip_gate`：回环、配置 `allowed_cidrs` 与开启的预设）、HTTP `Host` / 同源 `Origin` 与常时间 Token / Scoped Token 鉴权，普通局域网（`192.168.x.x`、`10.17.x.x`、`172.16.x.x`）与公网请求直接返回 `403`。

---

## CLI 常用命令

| 命令 | 说明 |
| :--- | :--- |
| `starfane doctor` | 只读检查 Agent CLI、Hook、MCP、Codex 信任哈希、`tmux`（含 `history-limit`）、`zellij`（`>= 0.44`）、守护进程与配置 |
| `starfane install [--all \| --agent X]` | 安装带标记的 Hook 与 MCP（支持 `--dry-run`，自动备份原配置） |
| `starfane uninstall [--all \| --agent X]` | 干净还原 starfane 写入的配置条目 |
| `starfane daemon [--detach \| --foreground]` | 启动 `starfaned` 守护进程（支持 `--port`、`--lang zh\|en`、`--web-dir` 前端热重载；数据统一落盘 `<state_dir>/starfane.db`） |
| `starfane service <install\|uninstall\|status>` | 安装、卸载或检查开机自启守护服务（macOS `LaunchAgent` **已实机跑通**；Linux `systemd --user` **未实机验证**） |
| `starfane web [--print-url] [--no-open]` | 打开或打印当前 Web 控制台地址 |
| `starfane ls [--all] [--project P]` | 列出活跃 tmux/zellij/远程会话、状态、模型、上下文占比、TPS 与流水线 |
| `starfane tmux backup [--host ID \| --all-hosts] [--force]` | 手动备份一次本机或全主机 `tmux` / 本机 `Zellij` 布局与 Agent 恢复参数至 `starfane.db`（本机离线亦可用） |
| `starfane tmux restore [--host ID] [--file P] [--mode preserve\|suspended\|active] [--no-agents] [--dry-run]` | 从最近或指定快照恢复缺失的 `tmux` 与 `Zellij` 会话/布局，并按指定模式恢复 `agy`/`claude`/`codex` |
| `starfane tmux backups [--host ID \| --all-hosts]` | 查看已保存的 `tmux` / `Zellij` 快照清单或全主机就绪状态 |
| `starfane migrate <session> --to <host> [--dir P] [--mode native\|handoff] [--sync rsync\|none] [--no-suspend] [--dry-run]` | 将活跃或休眠中的会话跨主机转移（自动化测试覆盖；支持 Native 原生重编码或 Handoff + `rsync`） |
| `starfane handoff --from A --to B` | 在两个会话之间投递结构化上下文交接包（自动化测试覆盖） |
| `starfane pipeline new "<说明>"` | 解析自然语言阶段/模型绑定并拉起 Feature 工作流（自动化测试覆盖） |
| `starfane debug "<现象; 绑定>"` | 启动两速查错流程（支持 `continue <id>` / `stop <id>`；自动化测试覆盖） |
| `starfane review <show\|feedback\|verdict\|precision>` | 查看带证据校验的评审结论与历史误报率（自动化测试覆盖） |
| `starfane dsh-session [--bin P] [--permission-mode M]` | 运行交互式 DeepSeek Harness (`dsh`) tmux ACP 桥接器 |
| `starfane mcp --agent <claude\|codex\|agy\|dsh>` | 启动 stdio MCP 服务（由已注册的 Agent 自动拉起；亦支持远端 HTTP `/mcp`） |

### MCP 工具清单（`starfane mcp` 与 HTTP `/mcp`）

已注册的 `claude`、`codex`、`agy`、`dsh` 会话可直接调用 18 个原生 MCP 工具：

- **`list_sessions` / `list_hosts`** — 查询活跃会话、SSH/Peer/Bridge 节点、`[agents]` 路由策略与活跃 Mutagen 同步映射
- **`session_files` / `read_session_file` / `session_git_diff`** — 跨本机与远端会话工作区的只读文件检索/grep、按行读取与 Git Diff 查看
- **`spawn_session`** — 在本机或远端拉起交互式对等 Agent 会话（支持 `agent`、`host_id`、`model`、`effort`、`project_root`、`tmux_session`、`name`、`prompt`）
- **`create_handoff` / `read_inbox` / `ack_handoff`** — 跨 Agent、跨主机结构化交接与收件箱确认
- **`submit_review` / `submit_falsifier_verdict` / `submit_triage` / `report_milestone`** — 提交带证据核验的评审、证伪、快筛、计划、根因分析与终报
- **`start_pipeline`** — 解析自然语言绑定并发起需人工确认的 Feature / Debug 工作流
- **`memory_search` / `memory_save` / `memory_update` / `memory_forget`** — `starfane.db` 跨端中英文 FTS5 统一记忆检索与管理

新增核心 Web / 联邦接口：`GET /api/hosts`、`POST /api/hosts/{id}/rename`、`GET /api/notifiers`、`POST /api/notifiers/mute`、`POST /api/notifiers/{id}/test`、跨主机转移（`POST /api/sessions/{id}/migrate/preflight`、`POST /api/sessions/{id}/migrate`、`GET /api/migrations`）、游标分页 `GET /api/sessions/{id}/transcript?limit=&before=&all=1`，以及全量滚动抓取 `GET /api/panes/{pane_id}/preview?lines=&before_line=&all=1`。Web 控制台同时提供「会话详情 -> 转移主机」向导，并通过单 Leader 多标签页 `BroadcastChannel` 共享 SSE 连接，彻底避免浏览器同源 6 连接挂死问题。

---

## 仓库结构

```text
crates/
  starfane-proto      # 共享协议类型、HostRecord/HostId、状态机转换与 Schema（纯 serde）
  starfane-emit       # 纯 std Hook 热路径（<10ms）与离线 spool 落盘
  starfane-adapters   # claude / codex / agy / dsh / custom 适配器、Hook 安装、事件归一化、L4 参数组装与 doctor
  starfane-tmux       # TerminalMux 抽象、tmux + Zellij（>= 0.44）并存后端、本机/SSH 执行层、7 重安全注入门禁与快照备份
  starfane-evidence   # Review / Triage / RCA 的 G1/G2 确定性证据校验器
  starfane-binding    # 自然语言工作流阶段-模型绑定解析器
  starfane-daemon     # tokio + axum 控制面守护进程（REST/SSE、AccessGate、NotifyRouter、im/ Slack+Discord WSS、NodeProvider、MCP、飞书）
bin/starfane          # 单二进制 CLI 主入口
tools/fake-agent      # 交互式 TUI 与 Hook 沙箱测试工具
web/                  # 零构建内嵌 Web 控制台（原生 HTML/CSS + ES Modules）
  index.html
  app.css
  app.js              # ES 模块入口与路由调度
  js/                 # 模块化源码：i18n / constants / store / dom / markdown / terminal / api / topbar / composer / workspace / views / overlays
tests/fixtures/       # 脱敏的真实 Hook 输入样例库（41 个用例）
docs/                 # 架构文档、Crate 契约、环境与 Spike 调研笔记
```

### 本地校验

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
for f in web/app.js web/js/*.js; do node --check "$f" || exit 1; done
cargo test --workspace
cargo test -p starfane-tmux -- --include-ignored
```

---

## 路线图

完整规划与优先级拆解见 [docs/roadmap.md](docs/roadmap.md)；当前阶段以**飞书话题群旗舰闭环与全平台统一话题模型演进**为开发主线。具体每项能力的实测分级详见顶部 [功能验证状态](#feature-verification-status)。

### v0.1 – v0.3.3 已交付基线 — 控制面、四大原生 Agent、对称同步与飞书/Slack/Discord 双向闭环 *(核心能力已实机跑通)*
- [x] BYO-`tmux` 与 `Zellij (0.44+)` 并存实时发现、7 重安全门禁、`claude` / `codex` / `agy` / `dsh` 官方 Hook 与 18 工具 stdio/HTTP MCP（`starfane emit` `<10ms`）、跨 Agent 原位 `/rewind`、`Esc` 中断、运行中/休眠态模型与思考强度切换（含 AGY Orchestrator 双模型配置）及跨端全链路子会话静默 *（`Zellij` 仅自动化测试覆盖）*
- [x] 单文件 SQLite WAL（`starfane.db`）存储与多机 `tmux` 重启保持（`starfane service install` `LaunchAgent` 与多机快照恢复已实机跑通；Linux `systemd --user` 未实机验证）
- [x] 多机联邦（`[[nodes]]`）：免安装 SSH `ControlMaster` + 三通道隔离池（`ControlFast`/`Interactive`/`Background`）与对称 Mutagen 工作区双向同步（`[sync]`）*（已实机跑通）*；对等 Peer `starfaned` 多端点切换*（仅集成测试覆盖）*
- [x] Web 控制台与全栈性能：工作区优先归组、标签页专注模式、自托管懒加载 KaTeX 公式与 Markdown 富文本预览、48 行窗口化虚拟滚动 Git Diff（`0` 高度跳变）、`gzip` + `ETag` + `SessionMetrics` 按需水合、共享 `tokio-rustls` Keep-Alive 客户端、4 Agent 一键并发按需 **AGY / Codex（含重置券兑换）/ DSH** 额度查询，以及三态主题切换
- [x] **飞书话题控制台 & Slack / Discord 双向网关**：飞书 Card 2.0 审批、`/snap` / `/stop` / `/suspend` / `/wake` / `/quota` / `/spawn`、单聊兜底与 Web 已读回执*（已实机跑通）*；**Slack Socket Mode** 与 **Discord Gateway v10** Forum/频道双向线程、按钮审批、指令、`silent = true` 隔离*（已实机跑通）*、入站图片/文件暂存转发*（自动化测试覆盖）*，以及单渠道/全局无限期静音*（已实机跑通）*

### 剩余待办主线 — 其余 IM 双向补齐与 Claude 额度
- [ ] **Slack / Discord 外发 `.md` 附件与原地翻页对齐** — 补齐超长输出的 `.md` 文件直传（Slack `files.uploadV2` / Discord multipart）与多页卡片原地翻页按钮
- [ ] **Telegram、企业微信与 QQ（OneBot v11）双向话题控制** — 将其余 3 个通道从 Mock 单测平滑接入实机双向线程/话题、交互审批与附件转发
- [ ] **Claude 账号额度按需查询** — 基于现有 `QuotaProvider` 接口接入 `Claude` 额度实现（`AGY`、`Codex`、`DSH` 均已实机接通）

### v0.4 – v0.5+ — 跨机转移、编码效率、异构组网与扩展生态 *(已交付)*
- [x] **跨主机对话转移（Session Migration）** — 支持 Handoff 续聊与 Protobuf Wire Format 路径无损重编码迁移（`starfane migrate` + Web 向导，*仅单元/迁移测试覆盖*）
- [x] **远程 SSH `Zellij (0.44+)` 纳管与 KDL 布局备份** — 远端 SSH `Zellij` 发现控制与本机 KDL 快照恢复（*仅自动化测试覆盖*）
- [x] **Web 编码效率套件与移动端扫码配对** — 跨主机会话正文全局搜索（`⌘K`）、输入框 `@file` 路径自动补全、内置只读 Git Diff 视图与行内批注一键回传、本机/远端/云端开发端口自动探测预览、以及纯 Rust QR SVG / 6 位短码一次性安全配对 *（已实机验证）*
- [x] **泛用远程打洞与远控软件传输生态适配** — `[web].presets` 扩展 **ZeroTier**、**WireGuard**、**Headscale**、**frp / Cloudflare Tunnel**（强制鉴权保护），内置只读组网探测面板（`/api/network/probe`）与 `kind = "bridge"` 远控/隧道桥接节点（适配 **ToDesk**、**向日葵**、**UU远程** 与 `cloudflared`）
- [x] **Homebrew Tap 一键分发与外部 CLI 适配器协议** — 官方 `starlitxiling/tap/starfane` Formula 自动发布同步，以及零改代码的声明式 `[[custom_agents]]` / `adapters/*.toml` 扩展协议（内置 `aider` / `opencode` / `goose` / `qwen-code` 预设）

---

## 开源协议

[MIT](LICENSE)
