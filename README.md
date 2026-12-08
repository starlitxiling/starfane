<p align="center">
  <img src="assets/logo.svg" width="96" height="96" alt="starfane logo" />
</p>

<h1 align="center">starfane</h1>

<p align="center">
  <strong>Lightweight, single-binary Rust control plane for coordinating Claude Code, Codex CLI, Antigravity (<code>agy</code>), and optional shell panes across <code>tmux</code>, <code>zellij</code> (0.44+), and federated remote hosts.</strong>
</p>

<p align="center">
  English · <a href="README.zh-CN.md">简体中文</a>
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
  <a href="#feature-verification-status">🧪 Verification Status</a> ·
  <a href="#one-prompt-interactive-agent-setup-recommended">🤖 Interactive AI Setup (Top)</a> ·
  <a href="#manual-installation">🛠 Manual Install</a> ·
  <a href="#why-starfane">✨ Why starfane</a> ·
  <a href="#privacy--zero-telemetry-guarantee">🔒 Privacy</a> ·
  <a href="#configuration">⚙️ Config</a> ·
  <a href="#roadmap">🗺 Roadmap</a>
</p>

---

## Live Web Console

<p align="center">
  <img src="assets/preview.png" width="100%" alt="starfane embedded Web console showing Claude Code, Codex CLI, AGY, and shell sessions inside tmux" />
</p>

---

<a id="feature-verification-status"></a>

## Feature Verification Status

> To set accurate expectations, this table clearly separates features **verified in daily real-machine use** from those **covered only by automated tests / CI** or **mock-only / unverified against real external services**:
>
> - **✅ Live Verified**: End-to-end verified in real-world daily workflows on Apple Silicon macOS (local host + remote macOS SSH host) with real coding CLIs, `tmux`, browser UI, and live Feishu traffic, plus automated tests.
> - **🧪 Test-Covered**: Covered by Rust unit/integration tests and GitHub Actions CI (`ubuntu-24.04` / `macos-15`), **not yet battle-tested** across long-running real deployments or the target OS.
> - **🚧 Unverified Live**: Implemented and tested only against local mocks, stubs, or unit tests — **not yet verified against real third-party APIs, external daemons, or target OSes**. Expect edge cases; issues and PRs are welcome.

| Capability Area | Feature / Module | Status | Verification Basis & Honest Caveats |
| :--- | :--- | :--- | :--- |
| **Platforms & Auto-Start** | macOS Apple Silicon (`aarch64-apple-darwin`) + `starfane service install` (`LaunchAgent`) | **✅ Live Verified** | Built, installed, auto-started via `LaunchAgent`, and used daily on Apple Silicon Macs |
| **Platforms & Auto-Start** | Linux (`x86_64` / `aarch64`) build & test suite | **🧪 Test-Covered** | Verified in GitHub Actions CI (`ubuntu-24.04`) only; not live-tested on a real Linux desktop or server |
| **Platforms & Auto-Start** | Linux `systemd --user` (`starfane service install`) & macOS Intel (`x86_64`) | **🚧 Unverified Live** | Unit generation tests only; not tested live on `systemd --user` or Intel Macs |
| **Platforms & Auto-Start** | Homebrew Tap (`brew install starlitxiling/tap/starfane`) | **✅ Live Verified** | `Formula/starfane.rb` pinned to verified GitHub Release SHA256s and synced to `starlitxiling/homebrew-tap` (`service do` stanza syntax-checked; daily macOS auto-start uses `starfane service install` `LaunchAgent`) |
| **Multiplexers & Agents** | `tmux` (local & SSH remote) + `agy`, `claude`, `codex`, `shell` panes | **✅ Live Verified** | Daily discovery, 7-point gate, suspend/wake, interactive multi-choice & Write-in, transcript/scrollback |
| **Multiplexers & Agents** | Declarative External CLI Adapters (`[[custom_agents]]` / `adapters/*.toml`, presets for `aider`, `opencode`, `goose`, `qwen-code`) | **🧪 Test-Covered** | Unit & integration tests cover preset expansion, L4 spawn/suspend/wake, process matching & JSON hook normalization |
| **Multiplexers & Agents** | Multi-agent transient `401` / `404` / `429` / `5xx` / stream-disconnect fault tolerance (`[recovery]`) | **✅ Live Verified** | Guarded auto-`continue` with 7-point gate, inline CLI feedback survey skip (`0`), backoff & hourly circuit breaker |
| **Multiplexers & Agents** | `zellij` (`>= 0.44`, local, remote SSH & KDL layout backup/restore) | **🧪 Test-Covered** | Unit and mock CLI tests pass; not yet battle-tested in daily `zellij` workflows |
| **Storage & Reboot Survival** | Single-file SQLite WAL (`~/.local/state/starfane/starfane.db`) | **✅ Live Verified** | Auto-migrates legacy `state.json` / `usage_daily.json` / `audit.jsonl` / `tmux-backups` + retention pruning |
| **Storage & Reboot Survival** | Unified Cross-Agent Memory (`memories` + CJK FTS5 in `starfane.db` v3, local core-memory auto-sync, tombstones & edit locks) | **✅ Live Verified** | Read-only auto-sync of local Claude auto-memory, Codex consolidated summaries & AGY rules/knowledge + 4 shared MCP tools (`memory_search`/`save`/`update`/`forget`) |
| **Storage & Reboot Survival** | Multi-host `tmux` layout & agent backup/restore (`preserve` / `suspended` / `active`, `--all-hosts`) | **✅ Live Verified** | Empty-live protection + Feishu topic continuity verified across local & remote SSH restarts |
| **Web Console & Quotas** | Embedded Web UI (desktop/mobile, themes, TOC, image paste, Nerd Font/PUA compat, SSE, client-to-hub & end-to-end RTT, usage analytics, **AGY** quota) | **✅ Live Verified** | Verified across desktop/mobile/Windows browsers, headless Playwright checks, and daily live use |
| **Web Console & Quotas** | Per-session Linked Docs panel (`[docs]`) + clickable inline URLs & local/remote `file://` chooser & SSH preview | **✅ Live Verified** | Built-in matchers for Feishu/Lark (opt-in `lark-cli` title backfill live-verified), Tencent Docs, DingTalk, Notion, Yuque, Google Docs, Confluence & custom domains; remote `file://` supports new-tab SSH preview, VS Code/Cursor Remote-SSH & `scp` |
| **Web Console & Quotas** | Cross-host transcript full-text search (`⌘K`), composer `@file` autocomplete, built-in Git Diff inline review, dev port auto-discovery, mobile QR / 6-digit pairing | **✅ Live Verified** | End-to-end verified against live local daemon & headless/desktop/mobile browser checks plus unit/HTTP tests |
| **Web Console & Quotas** | Claude & Codex on-demand account quota | **🚧 Unverified Live** | Stub / interface reserved in `QuotaProvider`; only **AGY** quota fetching is implemented |
| **Federation & Networking** | Zero-install SSH `ControlMaster` (`kind = "ssh"`, discovery, log mirror, suspend/wake, remote backup) | **✅ Live Verified** | Daily live multi-host orchestration and circuit-breaker recovery over SSH |
| **Federation & Networking** | EasyTier private mesh (`allow_easytier` / `presets = ["easytier"]`), read-only network probe (`GET /api/network/probe`) & `AccessGate` | **✅ Live Verified** | Daily remote Web console access & Feishu card deep-links over EasyTier + `AccessGate` tests |
| **Federation & Networking** | Tailscale / ZeroTier / WireGuard / Headscale / frp / Cloudflare Tunnel presets (`[web].presets`) & `scoped_tokens` | **🧪 Test-Covered** | Automated CIDR/Host & mandatory tunnel `auth_enabled` guard tests; not live-tested on public reverse tunnels |
| **Federation & Networking** | Transport-agnostic `kind = "bridge"` hosts (ToDesk, Sunlogin, UU Remote, `cloudflared`, `frp`, custom relay) | **🧪 Test-Covered** | Verified via mock non-stdin bridge discovery, 7-point gate & chunked Base64+SHA256 file roundtrip tests |
| **Federation & Networking** | Peer `starfaned` federation (`kind = "peer"`, Split Ownership, multi-endpoint failover) | **🧪 Test-Covered** | Verified in integration/loopback tests (`ssh_conduit_v2.rs`); not live-tested across WAN |
| **Federation & Networking** | Cross-host session migration (`starfane migrate` — Native Protobuf rewrite & Handoff) | **🧪 Test-Covered** | Automated unit/migration tests pass; limited real cross-machine production mileage |
| **Federation & Networking** | Mutagen bidirectional file sync (`[sync]`) | **🚧 Unverified Live** | Not live-tested against a real `mutagen` CLI/daemon |
| **Notifications & Mobile** | Feishu / Lark (`[feishu]` via `lark-cli`: Topic-Per-Pane, Card 2.0 approvals, `/snap`/`/stop`/`/suspend`/`/wake`/`/quota`/`/spawn`, P2P fallback, `overflow_mode = "web"`) | **✅ Live Verified** | Daily live interactive usage over `lark-cli` Bot & Card 2.0 WebSocket callbacks |
| **Notifications & Mobile** | Feishu `overflow_mode = "doc"` / `"attachment"` / `"cards"` | **🧪 Test-Covered** | Automated tests pass; `"web"` is the primary live-verified overflow path |
| **Notifications & Mobile** | Slack, Discord, Telegram, WeCom, QQ (OneBot v11), Generic Webhook, macOS native notifications | **🚧 Unverified Live** | Tested against local mock HTTP servers in `notify_channels.rs` only — not verified against live external bots/webhooks/macOS |
| **Hooks, MCP & Playbooks** | `starfane emit` (`<10ms`), `install`/`uninstall`/`doctor`, stdio MCP (`list_sessions`, `spawn_session`, etc.) | **✅ Live Verified** | Daily production use across `claude`, `codex`, and `agy` |
| **Hooks, MCP & Playbooks** | Feature Pipeline (`starfane pipeline`), Two-Speed Debug (`starfane debug`), `handoff`/`review` Evidence Gate | **🧪 Test-Covered** | Verified via `tools/fake-agent` & integration tests; limited daily production mileage |

---

## One-Prompt Interactive Agent Setup (Recommended)

Skip reading the whole page first—copy this **interactive wizard prompt** to Claude Code, Codex CLI, or Antigravity (`agy`). Your agent will inspect your local environment **read-only**, present structured choices (including single platforms, multi-channel combinations, or custom setups), give **direct clickable authorization links** whenever a notification app/token is needed, and ask for your confirmation before installing tools or writing configs.

```text
Help me deploy and configure starfane (https://github.com/starlitxiling/starfane) on this machine via an interactive setup wizard.
Follow this strict workflow: inspect read-only first -> present clear options and wait for my choices -> give direct portal links if manual authorization is needed -> show a preview/diff before writing configs. Do not install packages, edit hooks, or enable outbound notifiers without my confirmation.

### Step 1: Read-Only Environment Audit
Inspect and summarize (without modifying any files):
- OS / architecture, brew / git / rustc & cargo (>= 1.82) availability
- Terminal multiplexers: tmux and zellij (>= 0.44) versions + any running sessions
- Installed coding agent CLIs: claude / codex / agy
- Optional integrations & private mesh: lark-cli auth status; detected EasyTier (10.144.144.x) or Tailscale (100.64.x / fd7a:) interfaces

### Step 2: Interactive Choices (Wait for My Reply; Support Combinations & "Custom")
Present these 6 choice groups cleanly (marking recommended defaults) and wait for me to reply with my selections or custom requirements:

1. **Install Method**
   - [A] Prebuilt GitHub Release binary (`v0.3.2` Recommended — macOS Apple Silicon/Intel & Linux x86_64/ARM64: https://github.com/starlitxiling/starfane/releases/latest)
   - [B] Install via Cargo (`cargo install starfane` from crates.io `v0.3.0`, or clone `main` & `cargo build --release --bin starfane`; ask permission before installing Rust 1.82+ if missing)
   - [C] Homebrew Tap (`brew install starlitxiling/tap/starfane` — macOS & Linux)
   - [Custom] Custom install prefix or `release-fast` local build

2. **Agent Scope & Session Persistence** (multi-select; default = all detected CLIs)
   - [A] Hook & register official stdio MCP for detected claude / codex / agy CLIs [Live Verified in tmux; Zellij is Test-Covered]
   - [B] Also surface plain shell / monitor / script panes ([discovery] include_shell_panes = true)
   - [C] Enable periodic tmux layout backup & auto-restore on restart ([tmux.backup] enabled + auto_restore_on_start) [Live Verified]
   - [Custom] Selected agents only or repo-scoped install (`--scope project`)

3. **Web Console Access, Port & UI Language**
   - [A] Loopback only (Safest default: 127.0.0.1:27418 + per-boot token auth, zero network exposure) [Live Verified]
   - [B] Private mesh access (bind 0.0.0.0 with detected EasyTier [Live Verified] or Tailscale [Test-Covered] presets & optional custom port)
   - [Custom] Custom port / allowed_cidrs / reverse-proxy allowed_hosts / read-only scoped_tokens
   - UI Language: `lang = "zh"` (Simplified Chinese default) or `lang = "en"` (English)

4. **Notification & Mobile Interaction Channels** (single, multi-select combination like `1+2` / `1+7`, skip, or custom)
   - [0] None (zero outbound connections, completely silent default)
   - [1] Feishu / Lark [Live Verified] (Flagship two-way console: private Topic-Per-Pane group with live `patch` anchor cards, `@bot` / card-form replies, and P2P fallback assistant)
   - [2] Slack [Live Verified] (Two-way Socket Mode Interactive Bot + Block Kit cards, or Incoming Webhook / Bot Web API)
   - [3] Discord [Live Verified] (Two-way Gateway v10 Forum/Channel threads + interactive approvals, or Rich Embed Webhook)
   - [4] Telegram [Unverified Live — mock tested] (Bot API, optional Forum Topic `thread_id` & custom API base)
   - [5] WeCom / Enterprise WeChat [Unverified Live — mock tested] (Group Robot Webhook)
   - [6] QQ [Unverified Live — mock tested] (OneBot v11: NapCat / Lagrange / LLOneBot group/private)
   - [7] macOS Native Notification and/or Custom Webhook [Unverified Live — mock tested]
   - [Custom] Multi-channel per-project/per-host routing (`[[notify_routes]]`), multi-profile Feishu, or custom mute/digest timers

5. **Oversized Output Strategy** (only if notifications are enabled; choose based on private-mesh access)
   - [A] web [Live Verified] (Recommended with EasyTier/Tailscale/LAN: short inline, medium collapsed, oversized in-card pagination + Web Console `open_url` button)
   - [B] doc [Test-Covered] (Recommended without LAN/mesh: auto-creates Feishu Cloud Doc + falls back cleanly to `.md` attachment on error)
   - [C] attachment [Test-Covered] (Uploads full `.md` file directly in-thread)
   - [D] cards [Test-Covered] (Sequential multi-card continuation)
   - (If Feishu is chosen: ask whether I want you to run `lark-cli` to create a private Topic Group `"Starfane 控制台"` and enable the P2P fallback assistant.)

6. **Multi-Host Federation** (optional)
   - [A] Local host only (Default)
   - [B] Zero-install SSH remote hosts [Live Verified] (`kind = "ssh"` reusing ~/.ssh/config ControlMaster)
   - [C] Peer `starfaned` hosts [Test-Covered] (`kind = "peer"` with Split Ownership local credential isolation)
   - [Custom] Mixed SSH + Peer fleet and custom host display names

### Step 3: Manual Authorization Links & Secret Hygiene
Whenever a chosen integration requires manual portal setup, bot permissions, or webhook/token creation, pause and give me the direct official link plus the minimal required scopes before proceeding. Never echo raw secrets or write them into any git repo (use env vars `*_env` or `chmod 600 ~/.config/starfane/config.toml`):
- Feishu / Lark Open Platform (enable Bot + `im:message`, `im:chat:create`, `cardkit:card:write`, optional `docx:document` for `doc` overflow, plus `lark-cli` login): https://open.feishu.cn/app (Global Lark: https://open.larksuite.com/app )
- Slack Apps (Incoming Webhook or Bot Token `chat:write`): https://api.slack.com/apps
- Discord Developer Portal / Channel Integrations -> Webhooks: https://discord.com/developers/applications
- Telegram BotFather (`/newbot`): https://t.me/BotFather
- WeCom Admin Console (or Group -> Add Robot): https://work.weixin.qq.com/wework_admin/frame
- QQ OneBot v11 (NapCatQQ): https://github.com/NapNeko/NapCatQQ
- Private Mesh (optional remote Web console): EasyTier https://easytier.cn/ | Tailscale https://tailscale.com/download

### Step 4: Preview, Apply & Verify
1. Show `starfane doctor`, `starfane install --all --dry-run`, and the proposed `~/.config/starfane/config.toml` changes for confirmation.
2. Back up any existing `config.toml` to `config.toml.bak`, apply approved edits, and run `starfane daemon --detach --restart`.
3. Verify `http://127.0.0.1:<port>/api/health`, run a test notification if enabled (`POST /api/feishu/test` or `/api/notifiers/<id>/test`), and print `starfane web --print-url --no-open`.
```

<details>
<summary>🔗 Direct Authorization & Setup Links (Feishu/Lark, Slack, Discord, Telegram, WeCom, QQ, Mesh)</summary>

| Platform | Direct Official Link | Verification & Required Setup Notes |
| :--- | :--- | :--- |
| **Feishu / Lark** | [open.feishu.cn/app](https://open.feishu.cn/app) · [Lark](https://open.larksuite.com/app) | **Live Verified.** Enable Bot capability; minimal scopes `im:message`, `im:chat:create`, `cardkit:card:write` (plus user `docx:document` if using `overflow_mode = "doc"`); pair with `lark-cli` |
| **Slack** | [api.slack.com/apps](https://api.slack.com/apps) | **Unverified Live (mock-tested only).** Enable Incoming Webhooks or Bot Token (`STARFANE_SLACK_WEBHOOK` / `STARFANE_SLACK_BOT_TOKEN`) |
| **Discord** | [discord.com/developers/applications](https://discord.com/developers/applications) | **Unverified Live (mock-tested only).** Channel Settings → Integrations → Webhooks (`STARFANE_DISCORD_WEBHOOK`); supports forum `thread_id` |
| **Telegram** | [t.me/BotFather](https://t.me/BotFather) | **Unverified Live (mock-tested only).** Create bot via `/newbot` (`STARFANE_TG_TOKEN`); supports forum `thread_id` |
| **WeCom** | [work.weixin.qq.com](https://work.weixin.qq.com/wework_admin/frame) | **Unverified Live (mock-tested only).** Add Group Robot in chat and copy Webhook URL (`STARFANE_WECOM_WEBHOOK`) |
| **QQ (OneBot v11)** | [github.com/NapNeko/NapCatQQ](https://github.com/NapNeko/NapCatQQ) | **Unverified Live (mock-tested only).** Expose local/LAN OneBot v11 HTTP API (e.g. `http://127.0.0.1:3000`) with `group_id` / `user_id` |
| **Private Mesh** | [easytier.cn](https://easytier.cn/) · [tailscale.com/download](https://tailscale.com/download) | **EasyTier: Live Verified · Tailscale: Test-Covered.** Enable `presets = ["easytier"]` or `["tailscale"]` for private mobile Web console & card deep-links |

</details>

---

## Why `starfane`?

Most coding-agent orchestrators wrap providers in one-shot headless `exec` / `-p` subprocesses or lock you into a heavy desktop Electron shell. `starfane` takes the opposite approach:

- **Zero Headless, BYO-`tmux` & `zellij` (0.44+)**: Keep your real, long-lived interactive `claude`, `codex`, and `agy` panes running in `tmux` *(live verified)* or `zellij >= 0.44` *(test-covered)* via a unified `TerminalMux` abstraction—plus opt-in plain `shell` panes (monitors, scripts, dev terminals) via `[discovery] include_shell_panes = true`. `starfane` attaches unobtrusively via official hooks and stdio MCP, and spawns new interactive panes cleanly inside `~/.agent_session` (or any path you specify).
- **Sub-10ms Hook Hot Path**: `starfane emit` is pure `std` Rust with zero async runtime startup overhead, posting events over a local Unix socket (`starfaned.sock`) and falling back to an on-disk spool if the daemon is restarting.
- **Single-File SQLite WAL Storage (`starfane.db`)**: Persists daemon state, daily token ledger, audit logs, hook events, and multi-host `tmux` snapshots in `<state_dir>/starfane.db` with automatic one-time migration from legacy JSON/JSONL files and built-in retention pruning.
- **Full History, Bilingual UI & Glyph-Safe Embedded Web Console**: Zero-build native ES Modules (`web/app.js` + `web/js/*.js`) with ETag `304` static serving, deployment-time UI language selection (`[web] lang = "zh" | "en"` or `starfane daemon --lang zh|en`, defaulting to `"zh"` with no in-UI switch clutter), cursor-paginated full conversation transcript (load earlier pages / load all), full terminal scrollback capture (`tmux capture-pane -S -` / `zellij dump-screen --full`) rendered in 200-line `content-visibility: auto` chunks, Prompt TOC, image paste dispatch, slash-command autocomplete, and automatic offscreen `<canvas>` Nerd Font probing + PUA compatibility glyph mapping (plus custom `[web] terminal_font` or `~/.config/starfane/fonts/terminal.woff2` / `.ttf` loading) to eliminate missing-glyph tofu boxes.
- **Multi-Host Federation (`[[nodes]]`)**: Mix zero-install **SSH ControlMaster** hosts (`kind = "ssh"`, *live verified*; optional remote `zellij >= 0.44` support is *test-covered*) with **Peer `starfaned`** federation (`kind = "peer"`, *test-covered*, multi-candidate outbound `endpoints` failover & transcript proxying) in one host-grouped sidebar with runtime host renaming (`POST /api/hosts/{id}/rename`).
- **Opt-In Pluggable Notification Routing & Split Ownership**: Silent by default on fresh installs, **live verified** with two-way `[feishu]` Card 2.0 via `lark-cli` (including interactive permission/multi-choice/Write-in approval cards, topic shortcut commands `/snap`/`/stop`/`/suspend`/`/wake`/`/quota`/`/spawn` + anchor quick actions, inbound `image`/`file`/`post`-image staging, Web read-receipts & unread-to-Inbox escalation, and consumer diagnostics). Pluggable `[[notifiers]]` adapters (`telegram`, `discord`, `slack`, `wecom`, `qq` OneBot v11, `webhook`, `macos`) and `[[notify_routes]]` / `.starfane/team.toml` routing exist and pass mock integration tests *(🚧 unverified live against real external services)*. **Split Ownership** (`node_local` vs `hub`) keeps work credentials isolated on local/peer hosts and prevents duplicate alerts.
- **Native `tmux` & `Zellij` Backup & Reboot Restore**: Built-in `[tmux.backup]` saves deduplicated multi-host `tmux` session/window/split-layout and local `Zellij` KDL layout snapshots into `starfane.db`, can auto-restore missing sessions on daemon start (`auto_restore_on_start = true`), preserves/suspends/resumes `agy --resume` / `claude --resume` / `codex resume` sessions (`--mode preserve|suspended|active`), and integrates with `starfane service install` (`LaunchAgent` *live verified* on macOS; `systemd --user` *unverified live*).
- **Swarm, Subagents & Evidence-Gated Playbooks**: Automatically folds native subagents and Swarm workers under parent sessions, surfaces live context-window utilization and generation throughput (`tok/s`), and provides **Feature Pipeline** (`Plan → Implement → Test & Review → Report`) and **Two-Speed Debug** (`Triage → Deep RCA`) with deterministic G1/G2/G3 verification *(test-covered)*.
- **Network-Agnostic `AccessGate`**: Precompiled IPv4/IPv6 `allowed_cidrs`, exact & `*.suffix` wildcard `allowed_hosts` (reverse-proxy friendly), named `presets` (`easytier` *live verified*, `tailscale` *test-covered*), and `[[web.scoped_tokens]]` (*test-covered*) while strictly rejecting untrusted LAN and public traffic with `403 Forbidden`.

---

## Privacy & Zero-Telemetry Guarantee

`starfane` is **100% local-first** and will **never collect, transmit, fingerprint, or monetize any user data**:

- **Zero Telemetry — Not Even Opt-Out**: `starfane` contains no analytics SDKs (no PostHog, Sentry, Axiom, or external OTLP sinks), no crash reporters, no update-check phone-home requests, and no external web CDNs or third-party fonts. The embedded Web console enforces a strict `Content-Security-Policy` (`default-src 'self'; connect-src 'self'`).
- **Your Prompts, Code, & Credentials Stay Local**: `starfane` never uploads your prompts, transcripts, source code, file paths, usage counts, or hashes of your local `claude` / `codex` / `agy` authentication tokens. It never runs or requires a hosted cloud relay.
- **Zero Default Outbound Network Traffic**: Out of the box (`[[nodes]] = []`, `[[notifiers]] = []`, `[feishu] enabled = false`), `starfaned` makes **zero outbound network connections**—everything stays on your local Unix socket (`starfaned.sock`), loopback interface, and local state files (`~/.local/state/starfane/`).
- **Explicit, Auditable Network Boundaries**: Outbound traffic occurs *only* to destinations you explicitly configure in `~/.config/starfane/config.toml`—your own remote SSH/federated hosts (`crates/starfane-daemon/src/nodes.rs`) or your own notification endpoints (`crates/starfane-daemon/src/notify.rs`, `lark.rs`). Multi-host **Split Ownership** (`node_local` by default) ensures work-machine notification credentials never leave that machine.
- **Don't Trust—Verify**: `starfane` is a compact, zero-`node_modules` Rust workspace that works fully offline / air-gapped. You can audit every outbound call in minutes—and we commit never to introduce default-on or silent telemetry in future releases.

---

## Architecture

<p align="center">
  <img src="assets/architecture.png" width="100%" alt="starfane Architecture Diagram (BYO tmux, starfaned daemon, Control Surfaces)" />
</p>

## Playbooks & Evidence Gate

<p align="center">
  <img src="assets/workflow.png" width="100%" alt="starfane Feature Pipeline and Two-Speed Debug Workflows with G1/G2 Evidence Gate" />
</p>

---

## Manual Installation

#### Prerequisites

- **Rust `1.82+`** and Cargo *(currently verified live on macOS Apple Silicon; CI checks Linux `ubuntu-24.04`)*
- **`tmux`** *(live verified)* and/or **`zellij` `>= 0.44`** *(optional; test-covered)*
- One or more interactive coding CLIs installed and authenticated: [`claude`](https://docs.anthropic.com/en/docs/claude-code), [`codex`](https://developers.openai.com/codex/cli), or `agy`
- *(Optional)* `lark-cli` if you enable two-way Feishu notifications & quote-reply commands

#### 1. Install

**Prebuilt Binaries (GitHub Releases — `v0.3.2`, Recommended)**:

Download `starfane-<tag>-<target>.tar.gz` from [GitHub Releases](https://github.com/starlitxiling/starfane/releases/latest) (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`):

```bash
tar -xzf starfane-*.tar.gz
mkdir -p ~/.local/bin
install -m 755 starfane-*/starfane ~/.local/bin/starfane
```

**Install from `crates.io` (`v0.3.0`) or Build from Source (Rust `1.82+`)**:

```bash
# From crates.io:
cargo install starfane

# Or from git main:
git clone https://github.com/starlitxiling/starfane.git
cd starfane
cargo build --release --bin starfane
mkdir -p ~/.local/bin
install -m 755 ./target/release/starfane ~/.local/bin/starfane
```

**Homebrew Tap (macOS Apple Silicon / Intel & Linux)**:

```bash
brew tap starlitxiling/tap
brew install starlitxiling/tap/starfane
```

Verify `~/.local/bin` is on your `PATH`, then inspect your environment:

```bash
starfane doctor
```

### 2. Install Official Hooks & MCP Registration

Preview changes safely with `--dry-run` first (backs up existing configs automatically and preserves non-starfane hooks, status lines, and Codex `notify` settings):

```bash
starfane install --all --dry-run
starfane install --all
```

> Use `--agent claude`, `--agent codex`, or `--agent agy` to configure individual agents, or `--scope project` inside a repository. Run `starfane uninstall --all` at any time for clean, byte-preserving rollback.

### 3. Start the Daemon & Open the Web Console

```bash
starfane daemon --detach
starfane web
```

Print the resolved console URL without opening a browser:

```bash
starfane web --print-url --no-open
```

---

## Configuration

Create `~/.config/starfane/config.toml` (missing files use safe `127.0.0.1` + token-auth defaults and zero active notifiers):

```toml
[web]
bind = "127.0.0.1"              # Use "0.0.0.0" only when exposing to a private mesh / reverse proxy
port = 27418                    # Override if needed; change to any custom port you prefer
lang = "en"                     # Web console UI language at deployment: "zh" (default) or "en" (no in-UI switch)
auth_enabled = true             # Require per-boot token (or scoped_tokens); false only behind trusted CIDRs
allowed_cidrs = []              # Network-agnostic IPv4/IPv6 CIDRs (e.g. ["10.88.0.0/16", "fd00::/8"])
allowed_hosts = []              # Exact or *.suffix Host/Origin allowlist (e.g. ["console.example.com", "*.ts.net"])
presets = []                    # Optional named presets: ["easytier", "tailscale", "zerotier", "wireguard", "headscale", "frp", "cloudflare_tunnel"]
                                # Note: "frp" and "cloudflare_tunnel" strictly require auth_enabled = true
zerotier_cidrs = []             # Optional ZeroTier CIDRs (used with presets = ["zerotier"]; local zt* subnets auto-detected)
wireguard_cidrs = []            # Optional WireGuard CIDRs (used with presets = ["wireguard"]; local wg* subnets auto-detected)
allow_easytier = true           # Legacy preset toggle (still supported alongside presets/allowed_cidrs)
easytier_cidrs = ["10.144.144.0/24"]
allow_tailscale = false         # Legacy preset toggle (100.64.0.0/10, fd7a:115c:a1e0::/48, *.ts.net)
terminal_font = ""              # Optional local font prepended in Web terminal (e.g. "JetBrainsMono Nerd Font")
                                # Or drop a font at ~/.config/starfane/fonts/terminal.woff2 (or .ttf)

# Optional scoped tokens (read-only viewer or peer federation clients)
# [[web.scoped_tokens]]
# label = "viewer"
# token_env = "STARFANE_VIEWER_TOKEN"
# read_only = true

[notify]
watch_window_secs = 90
escalate_after_secs = 180
away_digest_after_secs = 600    # Coalesce multi-session completions while away
cooldown_secs = 120

[gate]
user_inactive_secs = 15
paste_settle_ms = 250
ack_timeout_ms = 4000
max_pointer_len = 300

# Feishu Topic-Per-Pane Console & Two-Way Cards (synthesizes logical notifier "feishu-default"; Live Verified via lark-cli)
[feishu]
enabled = false
lark_cli = "lark-cli"
chat_id = ""                    # Dedicated private Topic Group ID (`chat_mode = "topic"`, 1 pane = 1 topic)
allow_open_ids = []
allow_chat_ids = []             # Include both topic group and P2P chat IDs
topic_mode = true               # Update per-pane topic root anchor cards in place via `im messages patch`
thread_scope = "pane"           # Grouping scope: "pane" (default) | "window" | "session"
overflow_mode = "web"           # Oversized output: "web" (live verified) | "doc" | "attachment" | "cards" (others test-covered)
web_base_url = ""               # Optional reachable Web console URL (e.g. "http://10.144.144.2:27418")
doc_parent_token = ""           # Optional destination folder/wiki token for `overflow_mode = "doc"`
p2p_fallback_enabled = true     # Route free-text P2P messages to a dedicated local agent and reply in P2P
p2p_fallback_agent = "agy"      # Fallback agent: "agy" | "claude" | "codex"
p2p_fallback_cwd = ""           # Defaults to $HOME when empty
p2p_fallback_tmux_session = "starfane-p2p"
mention_in_topic_replies = true # Prepend <at user_id="...">...</at> in topic replies for mobile push notifications
mention_open_ids = []           # Explicit recipient open_ids (empty auto-uses topic/operator or allow_open_ids)

# Opt-in pluggable notifiers (non-Feishu adapters are mock-tested only / unverified live: telegram / discord / slack / wecom / qq / webhook / macos)
# [[notifiers]]
# id = "feishu-work"
# kind = "feishu"
# profile = "work"              # Optional `lark-cli --profile <name>`
# chat_id = "oc_xxx"
# ownership = "node_local"      # Default: only notifies for local sessions (keeps credentials isolated)
#
# [[notifiers]]
# id = "tg-ops"
# kind = "telegram"
# bot_token_env = "STARFANE_TG_TOKEN"
# chat_id = "-1001234567890"
# thread_id = 42                # Optional forum topic `message_thread_id`
# api_base_url = "https://api.telegram.org" # Optional proxy/override
# ownership = "hub"             # Can also notify for SSH zero-install hosts
#
# [[notifiers]]
# id = "discord-ops"
# kind = "discord"
# webhook_url_env = "STARFANE_DISCORD_WEBHOOK"
# username = "starfane"         # Optional webhook display name (default: "starfane")
# thread_id = "1234567890123456789" # Optional forum/thread ID (?thread_id=...)
# ownership = "hub"
#
# [[notifiers]]
# id = "slack-ops"
# kind = "slack"
# webhook_url_env = "STARFANE_SLACK_WEBHOOK" # Incoming Webhook mode (Block Kit)
# ownership = "hub"
#
# [[notifiers]]
# id = "slack-bot"
# kind = "slack"
# bot_token_env = "STARFANE_SLACK_BOT_TOKEN" # Or Bot Web API `chat.postMessage` mode
# channel = "C01234567"
# api_base_url = "https://slack.com/api"
# ownership = "hub"
#
# [[notifiers]]
# id = "wecom-ops"
# kind = "wecom"
# webhook_url_env = "STARFANE_WECOM_WEBHOOK" # WeCom Group Robot webhook (markdown / mentioned_list)
# ownership = "hub"
#
# [[notifiers]]
# id = "qq-ops"
# kind = "qq"
# api_base_url = "http://127.0.0.1:3000"     # OneBot v11 HTTP API (NapCat / Lagrange / LLOneBot)
# group_id = "123456789"                     # `group_id` and/or `user_id` (or use `webhook_url_env`)
# bot_token_env = "STARFANE_QQ_ONEBOT_TOKEN" # Optional Bearer access token
# ownership = "hub"
#
# [[notifiers]]
# id = "hook-ops"
# kind = "webhook"
# url = "https://hooks.example.com/starfane"
# secret_env = "STARFANE_WEBHOOK_SECRET"     # Optional Authorization: Bearer token
#
# [[notifiers]]
# id = "macos-local"
# kind = "macos"
# sound = "Glass"               # Optional macOS Notification Center sound
#
# [[notify_routes]]
# node = "tencent"
# project = "workflow"          # Also supports `cwd`, `agent`, `event_kinds`
# notifiers = ["tg-ops", "discord-ops", "slack-ops", "wecom-ops", "qq-ops"]

[paths]
claude = "claude"
codex = "codex"
agy = "agy"
tmux = "tmux"
zellij = "zellij"

[discovery]
include_shell_panes = false     # Set true to include plain tmux/zellij shell/script panes (`shell`)

[tmux]
socket_name = ""                # Optional `tmux -L <name>`

[tmux.backup]
enabled = false                 # Enable periodic tmux layout & agent-resume snapshots (persisted in starfane.db)
interval_secs = 300             # Minimum 10s when enabled
max_snapshots = 20              # Rolling per-host snapshot retention count in <state_dir>/starfane.db
auto_restore_on_start = false   # Restore latest snapshot on daemon startup when tmux is empty
restore_agents = true           # Re-launch saved `agy` / `claude --resume` / `codex resume` sessions
restore_bypass_permissions = false
restore_mode = "preserve"       # "preserve" (pre-shutdown state) | "suspended" | "active"
exclude_sessions = []

[zellij]
enabled = true                  # Auto-discover Zellij (>= 0.44) sessions alongside tmux (test-covered only; not live battle-tested)

[node]
id = "local"
display_name = "Local"          # Mutable at runtime via POST /api/hosts/{id}/rename

# Multi-host federation: mix zero-install SSH ControlMaster (live verified) & peer starfaned daemons (test-covered)
# [[nodes]]
# id = "gpu-box"
# display_name = "GPU Server"
# kind = "ssh"
# ssh_target = "ubuntu@gpu-box" # user@host or ~/.ssh/config alias
# zellij_enabled = true         # Default true: remote Zellij (>= 0.44) discovery/control (test-covered)
# zellij_bin = "zellij"         # Optional remote zellij binary override (default: "zellij")
# include_shell_panes = true
# notify_ownership = "hub"      # Default for SSH nodes
#
# [[nodes]]
# id = "mac-work"
# display_name = "Work Mac"
# kind = "peer"
# endpoints = ["http://10.144.144.2:27418", "http://100.64.0.2:27418"]
# token_env = "STARFANE_MAC_WORK_TOKEN"
# notify_ownership = "node_local" # Peer node Split Ownership (integration/loopback tests only; unverified across WAN)
#
# # Optional: transport-agnostic command bridge node (ToDesk / Sunlogin / UU Remote / cloudflared / frp / custom)
# [[nodes]]
# id = "office-pc"
# display_name = "Office Workstation"
# kind = "bridge"
# bridge_provider = "cloudflared" # "todesk" | "sunlogin" | "uuremote" | "cloudflared" | "frp" | "custom"
# exec_cmd = ["ssh", "-o", "ProxyCommand=cloudflared access ssh --hostname %h", "dev@ssh.example.com"]
#
# # Optional: declarative external coding CLI adapter (or place individual files in ~/.config/starfane/adapters/*.toml)
# [[custom_agents]]
# id = "aider"
# preset = "aider"                # Built-in presets: "aider" | "opencode" | "goose" | "qwen-code"
```

### Single Overseas VPS for Claude Code (`[agents.claude]` + Auto-Suspend + Mutagen Sync)

> **Verification Note**: `kind = "ssh"` routing and idle suspend/wake are **✅ Live Verified**. Peer mode (`kind = "peer"`) is **🧪 Test-Covered** only, and `[sync]` (Mutagen bidirectional file sync) is currently **🚧 Unverified Live** (not yet tested with a live `mutagen` CLI/daemon).

To pin Claude Code sessions to a single overseas VPS while keeping `codex`/`agy` local, automatically reclaim VPS RAM when sessions sit idle, and optionally mirror project directories over SSH:

```toml
# Route Claude Code to your VPS by default (optionally lock down allowed hosts)
[agents.claude]
default_host = "us-vps"
allowed_hosts = ["us-vps"]        # Optional allowlist; omit or [] to allow fallback to local

# Option A: Zero-install SSH ControlMaster node
[[nodes]]
id = "us-vps"
display_name = "US VPS"
kind = "ssh"
ssh_target = "ubuntu@us-vps"      # user@host or ~/.ssh/config alias
auto_suspend_idle_mins = 60       # Opt-in: suspend idle sessions after 60m (when no human is watching)

# Option B: Peer starfaned node with optional `ssh_target` for Mutagen file sync
# [[nodes]]
# id = "us-vps"
# display_name = "US VPS"
# kind = "peer"
# endpoints = ["http://10.144.144.9:27418"]
# token_env = "STARFANE_US_VPS_TOKEN"
# ssh_target = "ubuntu@us-vps"    # Enables outbound Mutagen sync from local starfaned
# auto_suspend_idle_mins = 60

# Optional local Mutagen bidirectional file sync (🚧 Unverified Live; requires local `mutagen` CLI)
[sync]
mutagen_bin = "mutagen"           # Or set `[paths].mutagen`; empty falls back to "mutagen" in $PATH
sync_mode = "two-way-resolved"
default_ignores = [".git", "node_modules", "target", ".venv", "__pycache__", "dist", ".DS_Store"]
timeout_secs = 20
```

> **Zero Intrusion on Claude Code**: Mutagen runs **outbound from your local `starfane` daemon** over SSH to `nodes[].ssh_target`—Claude Code itself is never patched or wrapped, and if `mutagen` is not installed locally the Web console hides all sync controls automatically. Suspending or closing a session pauses/terminates its managed Mutagen sync only when no other live session shares the same directory.

> **Project-Scoped Notification Routing (`.starfane/team.toml`)**: Repositories can declare `[notify] notifiers = ["feishu-work"]` (or `[[notify.routes]]`) referencing **logical notifier IDs only**; credential/URL/secret keys in `.starfane/team.toml` are rejected at parse time.

> **Security Note**: `starfaned` compiles `AccessGate` once at startup and enforces `peer_ip_gate` (loopback `127.0.0.0/8` / `::1`, configured `allowed_cidrs`, and enabled presets), `Host` / same-origin `Origin` checks, and constant-time primary / scoped token authorization on every request. Untrusted LAN (`192.168.x.x`, `10.17.x.x`, `172.16.x.x`) and public IP requests are rejected with `403 Forbidden`.

---

## CLI Reference

| Command | Description |
| :--- | :--- |
| `starfane doctor` | Read-only check of CLIs, hooks, MCP, Codex trust hashes, `tmux` (`history-limit`), `zellij` (`>= 0.44`), daemon, and config |
| `starfane install [--all \| --agent X]` | Install marked hooks & MCP registrations with automatic backups (`--dry-run` supported) |
| `starfane uninstall [--all \| --agent X]` | Cleanly revert starfane-managed hook and MCP entries |
| `starfane daemon [--detach \| --foreground]` | Run the `starfaned` control-plane daemon (`--port`, `--lang zh\|en`, `--web-dir`; stores state in `<state_dir>/starfane.db`) |
| `starfane service <install\|uninstall\|status>` | Install, remove, or inspect OS auto-start service (macOS `LaunchAgent` **live verified**; Linux `systemd --user` **unverified live**) |
| `starfane web [--print-url] [--no-open]` | Open or print the Web console URL |
| `starfane ls [--all] [--project P]` | List active tmux/zellij/remote sessions, models, context usage, throughput, and pipelines |
| `starfane tmux backup [--host ID \| --all-hosts] [--force]` | Capture local or all-hosts `tmux` + local `Zellij` KDL layout snapshots into `starfane.db` (works offline for `local`) |
| `starfane tmux restore [--host ID] [--file P] [--mode preserve\|suspended\|active] [--no-agents] [--dry-run]` | Recreate missing `tmux` & `Zellij` sessions/layouts and resume saved agent sessions |
| `starfane tmux backups [--host ID \| --all-hosts]` | List saved `tmux` / `Zellij` layout snapshots or multi-host restore readiness |
| `starfane migrate <session> --to <host> [--dir P] [--mode native\|handoff] [--sync rsync\|none] [--no-suspend] [--dry-run]` | Migrate a live or suspended session across hosts (test-covered; Native state rewrite or Handoff + optional `rsync`) |
| `starfane handoff --from A --to B` | Hand off a compact structured context packet between sessions (test-covered) |
| `starfane pipeline new "<utterance>"` | Parse natural-language stage/model bindings and launch a `feature` pipeline (test-covered) |
| `starfane debug "<symptom; bindings>"` | Launch a Two-Speed Debug pipeline (`continue <id>` / `stop <id>`; test-covered) |
| `starfane review <show\|feedback\|verdict\|precision>` | Inspect evidence-gated `review.v1` findings and historical precision (test-covered) |
| `starfane mcp --agent <claude\|codex\|agy>` | Run stdio MCP server (invoked automatically by registered agents) |
| `starfane emit --agent X` | Sub-10ms synchronous hook event forwarder (invoked by agent hooks) |

### MCP Tools (`starfane mcp`)

Registered agents (`claude`, `codex`, `agy`) receive 10 first-class stdio MCP tools:

- **`list_sessions`** — list live sessions, panes, models, states, and pipeline stages
- **`spawn_session`** — spawn a live interactive `claude` / `codex` / `agy` tmux session (`agent`, optional `model`, `effort`, `project_root`, `tmux_session`, `name`, `prompt`) and return `session_id`, `pane_id`, `tmux_target`, `tmux_label`, `agent`, `model`, `effort`, and `cwd`
- **`create_handoff` / `read_inbox` / `ack_handoff`** — structured cross-agent handoffs and inbox delivery
- **`submit_review` / `submit_falsifier_verdict` / `submit_triage` / `report_milestone`** — evidence-gated review, falsifier, triage, plan, RCA, and final-report submissions
- **`start_pipeline`** — parse natural-language bindings and start a human-confirmed Feature or Debug pipeline

Key new Web/Federation REST endpoints include `GET /api/hosts`, `POST /api/hosts/{id}/rename`, `GET /api/notifiers`, `POST /api/notifiers/mute`, `POST /api/notifiers/{id}/test`, cross-host session migration (`POST /api/sessions/{id}/migrate/preflight`, `POST /api/sessions/{id}/migrate`, `GET /api/migrations`), cursor-paginated `GET /api/sessions/{id}/transcript?limit=&before=&all=1`, and full-history `GET /api/panes/{pane_id}/preview?lines=&before_line=&all=1`. The Web console also provides the **Session Details -> Migrate** wizard and uses single-leader multi-tab `BroadcastChannel` SSE sharing to avoid HTTP/1.1 per-origin connection limits.

---

## Workspace Layout

```text
crates/
  starfane-proto      # Shared protocol types, HostRecord/HostId, wire schemas, and state transitions (serde-only)
  starfane-emit       # std-only hook collector hot path (<10ms) with offline disk spool
  starfane-adapters   # claude / codex / agy hook install, event normalization, L4 spawn args, doctor checks
  starfane-tmux       # TerminalMux trait, tmux + Zellij (>= 0.44) backends, ExecTransport (local & SSH), 7-point gate, backup/restore
  starfane-evidence   # G1/G2 deterministic evidence verifier for review / triage / rca
  starfane-binding    # Natural-language per-stage agent/model binding parser
  starfane-daemon     # tokio + axum daemon (REST/SSE, AccessGate, NotifyRouter, NodeProvider federation, transcript telemetry, MCP, Feishu)
bin/starfane          # Single CLI entry point
tools/fake-agent      # Interactive TUI + hook sandbox harness
web/                  # Zero-build embedded Web console (HTML/CSS + native ESM)
  index.html
  app.css
  app.js              # ES module entry point & router
  js/                 # Modular frontend: i18n, constants, store, dom, markdown, terminal, api, topbar, composer, workspace, views, overlays
tests/fixtures/       # Anonymized real-world hook payload fixtures (41 cases)
docs/                 # Architecture specs, crate contracts, research notes
```

### Development & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
for f in web/app.js web/js/*.js; do node --check "$f" || exit 1; done
cargo test --workspace
cargo test -p starfane-tmux -- --include-ignored
```

---

## Roadmap

See [docs/roadmap.md](docs/roadmap.md) for the full milestone breakdown. The current primary track focuses on the **Feishu Topic-Per-Pane flagship experience and unified multi-platform threaded notifications**. For exact real-world validation vs test-only coverage per capability, see [Feature Verification Status](#feature-verification-status).

### v0.1 – v0.3 Phase 1 — Control Plane, Federation & Feishu Topic Console *(Core Live-Verified)*
- [x] BYO-`tmux` pane discovery, 7-point safety injection gate, and official `claude` / `codex` / `agy` hooks + stdio MCP (`starfane emit` `<10ms`) *(`Zellij 0.44+` support is test-covered only)*
- [x] Single-file SQLite WAL (`starfane.db`) metadata storage & multi-host `tmux` reboot survival (`starfane service install` `LaunchAgent` and multi-host layout/agent backup/restore *live verified* on macOS; Linux `systemd --user` *unverified live*)
- [x] Multi-host federation (`[[nodes]]`): zero-install SSH `ControlMaster` with incremental log mirroring and circuit-breaker pause/probe *(live verified)*; Peer `starfaned` multi-endpoint failover & transcript proxy *(test-covered only)*
- [x] Web console enhancements: full transcript/terminal scrollback chunking, Prompt TOC, suspend/wake (`--resume`), multi-choice & Write-in interactive prompts, daily/session token & cache-hit analytics, on-demand **AGY** quota (`claude` / `codex` quota stubs only), and Light/Dark/System theme switching
- [x] **Feishu Topic-Per-Pane Console (`1 pane = 1 topic`)**: in-place `patch` anchor status card (reused across `/clear` or restarts), 3-tier progressive output (`web` mode *live verified*; `doc` / `attachment` / `cards` *test-covered*), plus dedicated P2P fallback assistant & topic `@bot`/card-form replies

### v0.3 Phase 2 — Interactive Mobile Approvals & 6-Platform Thread Parity *(Current Main Track)*
- [x] **Interactive Feishu Approvals, Controls & Rich Media** — Card 2.0 permission/multi-choice/Write-in callbacks, topic controls (`/snap`, `/stop`, `/suspend`, `/wake`, `/quota`, `/spawn`), Web read-receipts & unread-to-Inbox escalation, inbound `image`/`file`/`post` staging across local/SSH/Peer hosts, and Web console `lark-cli` consumer diagnostics *(live verified)*
- [ ] **Unified Thread & Overflow Model Across 6 Platforms** — Bring and live-verify the same anchor + 3-tier + pagination/attachment model across **QQ (OneBot v11)**, **WeCom**, **Telegram (Forum Topics)**, **Discord (Threads)**, and **Slack (Channel Threads)** *(currently implemented and unit-tested against local mock servers only; unverified live)*

### v0.4 – v0.5+ — Cross-Host Migration, Developer Ergonomics, Overlay Transports & Ecosystem *(Mostly Shipped)*
- [x] **Cross-Host Session Migration** — Handoff resume plus Protobuf wire-format path re-encoding (`starfane migrate` + Web UI Session Details -> Migrate wizard; *test-covered only*)
- [x] **Remote SSH `Zellij (0.44+)` & KDL Layout Backup** — SSH `Zellij` discovery/control and local `Zellij` KDL layout snapshot & reboot restore *(test-covered only)*
- [x] **Web Git Diff Review, `@file` Autocomplete, Dev Ports, Cross-Host Search & Mobile QR Pairing** — Built-in read-only unified Git Diff viewer with inline review dispatch, composer `@file` path autocomplete, local/remote listening port auto-discovery, cross-host transcript full-text search (`⌘K`), and zero-dep QR SVG + 6-digit short-code one-time pairing *(live verified)*
- [x] **Heterogeneous Overlay Presets & Remote-Desktop Bridge Adapter** — Extended `[web].presets` (**ZeroTier**, **WireGuard**, **Headscale**, **frp**, **Cloudflare Tunnel** with mandatory `auth_enabled` guard), read-only `/api/network/probe` diagnostics, and `kind = "bridge"` command transport for **ToDesk**, **Sunlogin (向日葵)**, **UU Remote**, and `cloudflared`
- [x] **Homebrew Tap & Declarative External CLI Adapter Protocol** — Official `starlitxiling/tap/starfane` formula + release auto-sync, and zero-code `[[custom_agents]]` / `adapters/*.toml` adapter protocol (`aider`, `opencode`, `goose`, `qwen-code` presets)
- [ ] **Claude & Codex On-Demand Quota Providers** — Wire account quota fetchers into the existing `QuotaProvider` interface

---

## License

[MIT](LICENSE)
