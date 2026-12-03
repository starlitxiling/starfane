# Starfane 项目路线图（Roadmap）

> **当前阶段主线定位**：以**飞书话题群控制面（1 窗格 = 1 话题 + 三档超长承载 + 单聊兜底）**为旗舰参考实现，持续完善**移动侧实时审批与全平台统一话题通知闭环**——支持有局域网/EasyTier（Scheme C: Web 控制台直达）与无局域网（Scheme B: 原生云文档 / `.md` 附件）两类使用环境，并平滑演进至 **QQ、企业微信、Telegram、Discord、Slack**。

---

## 已交付基线（v0.1 – v0.3 · *Shipped*）

- **GitHub Releases & `crates.io` `v0.3.0` 发布与统一复用器抽象**：workspace 核心包已升级发布至 `v0.3.0`；支持 BYO-`tmux` 与 `Zellij (0.44+)` 实时窗格发现、7 重注入安全门禁、以及 `claude` / `codex` / `agy` 官方 Hook + stdio MCP（`starfane emit` 亚 10ms 热路径）。
- **多机联邦与零安装 SSH**：支持免安装 SSH `ControlMaster` 节点（增量 byte-offset 远端日志镜像）与多候选 Peer `starfaned` 节点混搭、运行时主机重命名、熔断退避暂停与手动恢复。
- **单台海外 VPS 跑 Claude Code 组合方案**：支持 `[agents.<kind>]` 宿主机亲和与白名单限制（`default_host` / `allowed_hosts`）、护栏级空闲自动休眠（`[discovery].auto_suspend_idle_mins` 与单节点 `[[nodes]].auto_suspend_idle_mins`，自动避让人类活跃观察/子会话/流水线/`resume_id`/Peer 分裂所有权），以及本地控制面出向驱动的可选 Mutagen 双向文件同步（`[sync]`、`sync.rs`、`/api/sync*`，本机无 `mutagen` 时自动隐藏）。
- **轻量控制面与低耗运行**：事件驱动同步将闲时守护进程 CPU 降载至接近 `0%`，支持无感快速升级与 SSE 断连自动恢复。
- **Web 控制台效率增强**：游标分页对话记录、提问目录大纲、会话级通用「关联文档」固定面板（`[docs]`：内置飞书/Lark、企微/腾讯文档、钉钉、Notion、语雀、Google Docs、Confluence 及自定义域名）、反引号网址新标签页直跳与本机/远端 `file://` 应用选择及按需 SSH 安全预览、粘贴/图片原位锚定、休眠/唤醒会话（`--resume`）、多选/多问/Write-in 交互直答、远程浏览器客户端→主站与远端节点端到端 RTT 延迟测量、每日/会话 Token 消耗与缓存命中率统计、AGY 账号额度按需查询（`Claude` / `Codex` 接口已预留）、多标签页单 Leader SSE 复用（突破浏览器同源 6 连接上限并降低后台轮询开销）、平板端（`769–1180px`）专项适配与侧栏分组窗口去重，以及「跟随系统 / 日间 / 夜间」三态主题切换。
- **跨 Agent 统一记忆与瞬时中断容错**：
  - **统一记忆库（`starfane.db` v2 + CJK FTS5）**：在单文件 SQLite WAL 中内置 `memories` 表与中英文 FTS5 全文检索，随 `starfane mcp` 暴露 `memory_search` / `memory_save` / `memory_update` / `memory_forget` 原生工具，并提供 Web「记忆」管理视图与 `~/.claude` / `~/.codex` / `~/.gemini` 只读去重扫描导入。
  - **多 Agent 瞬时错误守卫式自愈（`[recovery]`）**：双源检测 `agy` / `claude` / `codex` 的瞬时 `401`、`404 (NOT_FOUND)`、`429`、`5xx` 与流断连，自动按 `0` 跳过行内满意度问卷，经 7 重终端安全门禁退避注入 `continue`，触及重试上限自动熔断转 Web/飞书人工处理。
- **飞书话题群控制面与统一消息模型（Phase 1 已上线）**：
  - **1 窗格 = 1 话题（`ThreadScope::Pane`）**：私有话题群内为每个窗格建立独立话题，首条**窗格状态锚点卡**支持 14 天窗口内通过 `im messages patch` 原地更新状态、模型、目录与最新动态（仅在变化时刷新）；同一窗格 `/clear` 或重启 Agent 后自动复用原话题，并支持话题内自动 `@提醒`（`mention_in_topic_replies` / `mention_open_ids`）确保移动端强提醒推送触达。
  - **三档渐进式输出与可配置超长策略（`[feishu].overflow_mode`）**：
    - 短输出（`<= 1,200` 字 / `<= 18` 行）直接内联展示，零点击即读；
    - 中输出（`<= 10,000` 字）一行摘要 + 单面板默认折叠；
    - 超长输出支持四种按需配置模式：`web`（默认，卡片内 **`展开第 2/N 页`** 原地分页 + Web 控制台 `open_url` 直达）、`doc`（无局域网友好，自动生成飞书云文档全文并在失败时自动降级为 `.md` 附件 / 续卡）、`attachment`（话题内直发完整 `.md` 附件）、`cards`（多卡片连续输出）。
  - **单聊兜底助手（P2P Fallback）与群内交互**：私聊发送任意自然语言自动拉起/复用本机独立兜底 Agent（默认 `agy` @ `starfane-p2p`）并直接回投至私聊、不污染话题群；话题内通过 `@机器人`、引用卡片或卡片输入表单直接回复对应窗格。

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
- [ ] **Discord**：基于 Forum / Text Thread（`thread_id`）+ 首楼 Embed 状态实时更新 + Button / Select 交互组件 + `.md` 文件附件直传。
- [ ] **Slack**：基于 Channel Thread（`thread_ts`）+ `chat.update` 更新锚点状态 + Block Kit 审批/翻页按钮 + `files.uploadV2` 附件。

---

## v0.4 — 跨机器对话转移与多 Agent 能力补全（*中期规划 / 部分已交付*）

- [x] **跨主机对话与项目转移（Session Migration）**
  - 安全休眠源机器会话后，支持将进行中的对话迁移至另一台机器接续（支持 Web 控制台「会话详情 -> 转移主机」向导与 `starfane migrate` CLI）：
    - **结构化交接（Handoff）续聊**：自动整理任务上下文、目标与产出路径在新机器开启干净会话；
    - **原生会话无损迁移**：基于 Protobuf Wire Format（Tag + Varint 长度）递归重编码路径字段并同步更新外层长度前缀，避免纯文本替换破坏二进制记录或手工建软链，并内置安全 `rsync` 代码同步与六阶段实时进度回执。
- [ ] **Claude & Codex 账号额度查询接入**
  - 基于已预留的 `QuotaProvider` 后端插件接口与 Web/API 模型，接入 `Claude` 与 `Codex` 账户的按需额度窗口查询（保持不后台轮询原则）。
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
