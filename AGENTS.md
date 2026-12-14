# Starfane Workspace Engineering & Fast Iteration Rules

本仓库为 `starfane` Rust/Web 控制面项目。日常开发与验证遵循以下分级构建与测试约定，避免本地无谓消耗 CPU / 磁盘（本机保留零 `target/` 或仅作离线备用）。

## 1. 构建、部署与存储策略

- **纯前端（`web/`）调试与视觉微调（零编译、零磁盘占用）**：直接使用 `--web-dir web` 从磁盘加载静态资源，改完刷新浏览器即可验收：
  ```bash
  ~/.local/bin/starfane daemon --detach --restart --web-dir web
  ```
  > 前端定稿交付前，仍需执行一次 Rust release 构建以刷新内嵌前端资产并通过 `embedded_assets_present` 检查。
- **日常 Rust 迭代与全量验证（默认首选：`mac-xiling` 远程编译）**：通过 SSH + `rsync` 把未提交代码同步到局域网 Apple Silicon 主机 `mac-xiling` 完成增量编译与测试，并把独立二进制原子安装到 `~/.local/bin/starfane`（替代指向 `target/` 的软链）：
  ```bash
  ./scripts/remote-build.sh deploy-fast   # 远程 release-fast 增量编包 + 安装 + 重启 LaunchAgent/daemon
  ./scripts/remote-build.sh deploy        # 远程 release (LTO) 编包 + 安装 + 重启 LaunchAgent/daemon
  ./scripts/remote-build.sh check         # 远程 node --check + cargo fmt + cargo clippy（构建后自动裁剪过期产物）
  ./scripts/remote-build.sh verify        # 远程 check + 全量 cargo test --workspace（测试后自动清理大体积测试二进制）
  ./scripts/remote-build.sh prune-remote  # 手动裁剪远端过期 hash / 增量缓存 / 冲突 profile
  ./scripts/remote-build.sh disk-remote   # 查看远端 target/ 与磁盘占用
  ./scripts/remote-build.sh clean-remote  # 全量清空远端 target/
  ./scripts/remote-build.sh clean-local   # 安全清空本机 target/（确认 ~/.local/bin/starfane 非软链后执行）
  ```
- **提交与云端 CI 出包（`.github/workflows/ci.yml` + `scripts/install-from-ci.sh`）**：`git push` 到 `main` 或发起 PR 后，GitHub Actions 自动在 `ubuntu-24.04` 跑 `node --check` / `fmt` / `clippy` / `cargo test --workspace --locked`，并在 `macos-15` 编译 `aarch64-apple-darwin` release 产物。可直接从最新 CI 拉取校验后安装到 `~/.local/bin/starfane`：
  ```bash
  ./scripts/install-from-ci.sh --wait
  ```
- **本地 Cargo 构建（离线备用）**：仅在断网或无法连通 `mac-xiling` / GitHub 时在本机执行；`Cargo.toml` 已将 `[profile.dev]` / `[profile.test]` 的 `debug = 0` 以避免 macOS `.rcgu.o` 体积膨胀，本地跑完测试后建议执行 `cargo clean --profile dev` 释放空间（macOS 首次可执行 `./scripts/setup-macos-codesign.sh` 创建固定本地代码签名证书，避免重编译后 TCC 授权重置）：
  ```bash
  cargo build --profile release-fast --bin starfane
  install -m 755 ./target/release-fast/starfane ~/.local/bin/starfane
  ./scripts/codesign-macos.sh ~/.local/bin/starfane
  ~/.local/bin/starfane service install   # 若已安装 LaunchAgent；否则用 daemon --detach --restart
  ```
  正式本地 release 兜底：
  ```bash
  cargo build --release --bin starfane
  install -m 755 ./target/release/starfane ~/.local/bin/starfane
  ./scripts/codesign-macos.sh ~/.local/bin/starfane
  ~/.local/bin/starfane service install
  ```

## 2. 分层测试策略

- **常规业务 / API / UI 改动**：
  1. 若改动了前端 JS，先执行语法检查：`for f in web/js/*.js web/app.js; do node --check "$f"; done`
  2. 执行格式、Lint 与快速单元测试（推荐用 `./scripts/remote-build.sh test -p starfane-daemon --lib` 或 `check` 在远端执行）。
- **何时必须跑全量 `cargo test --workspace`**（可通过 `./scripts/remote-build.sh verify` 或 GitHub CI 执行）：
  - 修改了 `nodes.rs`、SSH 通道/熔断、tmux/zellij 探测、发现与同步链路、或 `crates/starfane-proto` / `crates/starfane-adapters` / `crates/starfane-tmux`；
  - 准备 `git push` 或发布新版本之前。

## 3. 交付前不变约束

- 仍须严格遵守全局验收标准：每次最终修改后必须运行对应层级的检查且零失败；涉及 Web 页面/样式/交互修改时，必须完成无头浏览器截图与零控制台报错自检。
