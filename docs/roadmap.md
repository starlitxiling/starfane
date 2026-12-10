# Starfane 项目路线图（Roadmap）

> **当前阶段主线定位**：以**飞书话题群控制面（1 窗格 = 1 话题 + 三档超长承载 + 单聊兜底）**为旗舰参考实现，持续完善**移动侧实时审批与全平台统一话题通知闭环**——支持有局域网/EasyTier（Scheme C: Web 控制台直达）与无局域网（Scheme B: 原生云文档 / `.md` 附件）两类使用环境，并平滑演进至 **QQ、企业微信、Telegram、Discord、Slack**。

---

## 已交付基线（v0.1 – v0.3.3 · *Shipped*）

- **GitHub Releases、Homebrew Tap & `crates.io` `v0.3.3` 发布 + 4 大原生 Agent + 统一复用器并存**：workspace 全部 8 个 crate 已同步发布至 `v0.3.3`；支持 BYO-`tmux` 与 `Zellij (0.44+)` 经 `LocalMuxPool` 同时并存实时发现（`%N` vs `zj:` 命名空间）、7 重注入安全门禁、以及 `claude` / `codex` / `agy` / `dsh`（DeepSeek Harness ACP 桥接、权限预设与 `.zstd` 用量回填）官方 Hook + 18 工具 stdio/HTTP MCP（`starfane emit` 亚 10ms 热路径）；补齐跨 Agent 原位 `/rewind`（AGY/Claude 原生倒带 + Codex `thread/revert` + 终端输入清空）、运行中/休眠态模型与思考强度切换（含 AGY Orchestrator 思考/干活双模型配置）、Codex `/ultrafast`、自动派生会话隔离（`starfane-sessions` + LRU 休眠 + `codex archive`），以及跨 Agent 全链路子会话静默。
- **三阶段全栈零降级性能优化**：`/api/state` `SessionMetrics` 摘要投影 + `/metrics` 惰性水合（`gzip` 体积较基线降 `93.7%`）、`ETag` `304`、SQLite 索引与冷 handoff 降级、进程内 `flate2` 解压、SSH 三通道（`ControlFast`/`Interactive`/`Background`）+ 零 `/tmp` `EXECN` 直执、共享 `tokio-rustls` Keep-Alive HTTP 连接池（替代外呼 `curl`）、Lark/Discord/Slack 收发异步解耦、以及 48 行窗口化虚拟滚动 Git Diff（DOM 降 `98%`、`0` 高度跳变）。
- **多机联邦与零安装 SSH**：支持免安装 SSH `ControlMaster` 节点（增量 byte-offset 远端日志镜像）与多候选 Peer `starfaned` 节点混搭、运行时主机重命名、熔断退避暂停与手动恢复，以及远端 HTTP `/mcp` 与跨机文件/Diff 工具（`session_files` / `read_session_file` / `session_git_diff`）。
- **多机灵活算力路由与对称 Mutagen 同步**：支持 `[agents.<kind>]` 宿主机亲和与白名单限制（`default_host` / `allowed_hosts`）、护栏级空闲自动休眠（`[discovery].auto_suspend_idle_mins` / `auto_spawned_*` 与单节点配置），以及本地/远端实机跑通的对称 Mutagen 双向工作区同步（`[sync]`、`mutagen 0.18.1`，按工作区所在主机归组）。
- **轻量控制面与低耗运行**：事件驱动同步将闲时守护进程 CPU 降载至接近 `0%`，支持无感快速升级与 SSE 断连自动恢复。
- **Web 控制台效率增强**：工作区优先归组、标签页专注模式、游标分页对话记录 + 逐轮真实模型/推理档位标注 + 模型一键切换、提问目录大纲、`Esc` 中断快捷键、自托管懒加载 KaTeX 数学公式渲染、会话级通用「关联文档」固定面板（`[docs]`）与富文本 Markdown/公式/安全图片预览、反引号网址新标签页直跳与 4 项自选 `file://` 弹窗（SSH 预览 / Remote-SSH IDE / 本地同步副本 / 复制路径与 `scp`）、贴图与粘贴锚定、休眠/唤醒、多选/Write-in 交互直答、云端与开发端口探测、端到端 RTT 延迟测量、每日/会话 Token 与缓存命中率、**4 Agent 一键并发按需** **AGY / Codex（含用量与重置券兑换）/ DSH（钱包/API 余额）**配额查询（`Claude` 接口预留）、单 Leader SSE 复用、平板/移动端适配与三态主题。
- **跨 Agent 统一记忆与瞬时中断容错**：
  - **统一记忆库（`starfane.db` v3 + CJK FTS5）**：在单文件 SQLite WAL 中内置 `memories` 表与中英文 FTS5 全文检索，随 `starfane mcp` 暴露 `memory_search` / `memory_save` / `memory_update` / `memory_forget` 原生工具，并提供 Web「记忆」管理视图与 `~/.claude` / `~/.codex` / `~/.gemini` 只读去重扫描导入。
  - **多 Agent 瞬时错误守卫式自愈（`[recovery]`）**：双源检测 `agy` / `claude` / `codex` / `dsh` 的瞬时 `401`、`404 (NOT_FOUND)`、`429`、`5xx` 与流断连，自动按 `0` 跳过行内满意度问卷，经 7 重终端安全门禁退避注入 `continue`，触及重试上限自动熔断转人工处理。
- **飞书话题控制台 + Slack / Discord 双向网关**：
  - **飞书 1 窗格 = 1 话题**、三档渐进式输出、Card 2.0 审批、单聊兜底、`@提醒` 与单渠道/全局无限期静音（`9007199254740991`）均已实机跑通；
  - **Slack Socket Mode 与 Discord Gateway v10** 已实机跑通 1 窗格 = 1 线程/Forum 帖（状态 Tag、锚点原地编辑、按钮审批、`/snap`/`/stop`/`/suspend`/`/wake`/`/bind`/`/spawn`/`/mute` 与 `silent = true` 测试隔离），入站图片/文件下载暂存转发已完成自动化测试覆盖。

---

## v0.3 Phase 2 — 全平台统一话题交互与移动审批闭环（*当前主线*）

围绕「**一套统一状态卡与三档超长抽象，映射到 6 大协同平台**」推进，并首先做透飞书的审批与控制台交互闭环：

### P0 · 飞书旗舰闭环深化（Feishu-First · *Shipped*）

- [x] **飞书交互审批与选择卡片**
  - 基于 `starfane_tmux::parse_interactive_prompt` 与 `Notice.interactive_prompt`，将终端识别到的 `needs_permission` 审批提示、多选题 / 多问向导、以及 Write-in 自由补充直接映射为飞书 Card 2.0 按钮（`prompt_option` / `prompt_key`）与顶层 `wi_form` 表单（`prompt_writein`）。
  - 点击或提交后结合实时屏幕重采复用控制面同一套 7 重安全门禁直达本机或远端 SSH / Peer 窗格，并在 250ms 后自动原地 `patch_card` 刷新原卡片状态。
- [x] **飞书会话控制与快捷指令**
  - 在话题内支持快捷指令（`/snap`、`snap`、`/term`、`/cancel`、`/stop`（无 `P-id` 时发送 `Ctrl+C`）、`/suspend`、`/wake`、`/resume`、`/quota`、`/spawn <agent> [host] [dir]` 及中文等价词）与窗格锚点卡快捷操作（`📸 快照`、`💤 休眠` / `⚡ 唤醒`、`📊 额度`、`🌐 Web 控制台`）。
- [x] **富媒体双向与高可用可观测性**
  - 支持在话题内与单聊发送图片（`image`）、文件（`file`）或富文本内嵌图片（`post`），经 `/tmp` 安全下载至 `Core::inputs_dir()` 并通过 `Core::stage_input_files_for_session` 在本机或远端 SSH / Peer 场景暂存后转发给 Agent 消费。
  - 通过 `FeishuDiagnosticsTracker`（`feishu_diag.rs`）采集 `lark-cli` 消费进程（`im.message.receive_v1` / `card.action.trigger`）状态、30s 心跳、重启次数及近期投递/回调延迟与失败样本，经 `GET /api/notifiers`（`feishu_diagnostics`）在 Web 控制台通知设置气泡内展示。

### P1 · 六平台统一话题与超长策略对齐（Unified Notifier Threads）

基于已落地的 `NotifierThreadEntry` 注册表与 `ThreadScope` / `OverflowMode` 模型，将「锚点卡 + 三档输出 + 原地分页/附件 + 快捷审批」逐一接入各平台原生能力：

- [ ] **QQ（OneBot v11）**：群/私聊引用消息映射窗格会话；超长输出走**合并转发消息（Forward Msg）** 或上传 `.md` 群文件；支持轻量序号快捷审批与自由回复。
- [ ] **企业微信（WeCom）**：支持自建应用模板卡片按钮回调 + Webhook 推送；超长输出自动附带 `.md` 附件或 Web 直达链接；支持应用消息上下行关联窗格。
- [ ] **Telegram**：基于 Forum Topics（`message_thread_id`）实现一窗格一话题 + `editMessageText` / `editForumTopic` 更新锚点 + `InlineKeyboard` 翻页/审批 + `sendDocument` 上传 `.md`。
- [~] **Discord**：Gateway v10 1 窗格 1 帖 Forum Tag、Embed 原地编辑、Button 交互审批、命令、无限期静音已实机跑通；入站图片/文件附件转发已完成自动化测试；待补齐超长 `.md` 文件附件直传与多页交互翻页。
- [~] **Slack**：Socket Mode 1 窗格 1 线程、`chat.update` 原地更新、Block Kit 审批按钮、Slash/线程命令、无限期静音已实机跑通；入站图片/文件附件下载转发已完成自动化测试；待补齐 `files.uploadV2` `.md` 上传与多页翻页按钮。

---

## v0.4 — 跨机器对话转移与多 Agent 能力补全（*已完成除 Claude 额度外全部项*）

- [x] **跨主机对话与项目转移（Session Migration）**
  - 安全休眠源机器会话后，支持将进行中的对话迁移至另一台机器接续（支持 Web 控制台「会话详情 -> 转移主机」向导与 `starfane migrate` CLI）：
    - **结构化交接（Handoff）续聊**：自动整理任务上下文、目标与产出路径在新机器开启干净会话；
    - **原生会话无损迁移**：基于 Protobuf Wire Format（Tag + Varint 长度）递归重编码路径字段并同步更新外层长度前缀，避免纯文本替换破坏二进制记录或手工建软链，并内置安全 `rsync` 代码同步与六阶段实时进度回执。
- [ ] **Claude 账号额度查询接入**
  - 基于已预留的 `QuotaProvider` 后端插件接口与 Web/API 模型，接入 `Claude` 账户的按需额度窗口查询（保持不后台轮询原则；`AGY`、`Codex` 与 `DSH` 均已实机交付）。
- [x] **Web 端编码效率与全局检索**
  - 内置只读 Git Diff 视图（`GET /api/sessions/{id}/git-diff`，支持未跟踪新文件安全预览）与逐行批注一键回传 Agent、输入框 `@file` 跨本机/远端工作区路径自动补全（`GET /api/sessions/{id}/files`）、本机/远端开发监听端口自动探测与一键预览/SSH 隧道复制（`GET /api/sessions/{id}/ports`），以及跨联邦主机的会话正文全局搜索（`GET /api/sessions/search`，`⌘K / Ctrl+K` 快捷唤起）。

---

## v0.5+ — 多端接入与生态扩展（*已交付核心能力*）

- [x] **便捷移动接入（扫码 / 6 位短码快速配对）**：纯 Rust 零外部依赖 QR SVG 编码器 + 单次消费配对票据（`POST /api/pair/create` / `POST /api/pair/redeem`），内置恒定时间校验、单 IP 滑窗防爆破限流（`429`）与错输自动销毁保护，支持扫码免输 Token 直连或移动端输入 6 位短码完成认证。
- [x] **远程 `Zellij` 纳管与布局备份**：在 `nodes.rs` 落地零额外 RTT 的远端 SSH `Zellij (0.44+)` 发现与全量控制对等（支持 `[[nodes]]` 配置 `zellij_enabled` / `zellij_bin`），并在 `backup.rs` 补齐本机 `Zellij` KDL 布局快照保存与重启自动恢复（`starfane tmux backup | restore | backups`）。
- [x] **泛用远程打洞与远控软件传输生态适配（超越 Tailscale / EasyTier）**：面向不使用 Tailscale / EasyTier 的用户扩展异构组网与远控接入能力：
  - 组网/隧道类：`[web].presets` 新增 **`zerotier`**、**`wireguard`**、**`headscale`**、**`frp`** 与 **`cloudflare_tunnel`**（反向隧道强制校验 `auth_enabled = true` 防裸奔），并提供只读环境探测面板（`GET /api/network/probe`）。
  - 消费级远控终端传输适配器（`[[nodes]] kind = "bridge"`）：落地 `BridgeNodeProvider`（`bridge_provider = "todesk" | "sunlogin" | "uuremote" | "cloudflared" | "frp" | "custom"`），支持任意命令桥接复用 `tmux` / `zellij` 发现、7 重安全注入门禁、休眠/唤醒及带 SHA-256 校验的分块 Base64 文件暂存/拉取。
- [x] **无编译一键分发与声明式外部 CLI 扩展协议**：提供 GitHub Releases 四架构预编译包与官方 Homebrew Tap（`brew install starlitxiling/tap/starfane` + `Formula/starfane.rb` 自动同步流水线），并开放零改 Rust 代码的声明式外部编码 CLI 适配器协议（`[[custom_agents]]` 与 `~/.config/starfane/adapters/*.toml`，内置 `aider` / `opencode` / `goose` / `qwen-code` 预设及 JSON Hook 归一化）。
- [ ] **可插拔语音转文字（`[stt]` · 轻量外部适配）**：**不将数百 MB 语音模型打入 Rust 单二进制**，保持控制面轻量与零模型体积膨胀；通过极薄 `[stt]` 适配层统一兼容 OpenAI `/v1/audio/transcriptions` 协议（直连硅基流动 `SenseVoiceSmall`、Groq Whisper v3 Turbo、OpenAI，或本机/局域网 `whisper-server` / `mlx-whisper` 纯离线推理，并可选外部 CLI 命令模式）：
  - **上下文热词强化**：自动注入当前会话 `cwd`、仓库名与常用技术词作为识别 `prompt`，提升中英混排与代码术语准确率。
  - **IM 语音条直通（不受浏览器 HTTPS 限制）**：复用现有 `im/` 媒体下载链路，在飞书 / Slack / Discord 收到语音消息时自动下载音频转写并回执转发给绑定窗格。
  - **Web 端可选按需录音**：仅在已配置 `[stt]` 且浏览器处于 Secure Context（`localhost` / `https://`）时在输入框旁显示录音按钮，转写结果优先回填输入框确认后再发送（非 Secure Context 或未配置时继续无痛复用系统听写/输入法语音）。
