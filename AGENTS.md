# Starfane Workspace Engineering & Fast Iteration Rules

本仓库为 `starfane` Rust/Web 控制面项目。日常开发与验证遵循以下分级构建与测试约定，避免无效的全量 LTO 编译和重型集成测试等待。

## 1. 构建与本地重启策略

- **日常开发与功能迭代**：优先使用 `[profile.release-fast]`（增量编译、并行 codegen、无 LTO）：
  ```bash
  cargo build --profile release-fast --bin starfane
  ./target/release-fast/starfane daemon --detach --restart
  ```
- **纯前端（`web/`）调试与视觉微调**：优先使用 `--web-dir web` 直接从磁盘加载静态资源，改完刷新浏览器即可验收，无需每次改动都重新编译内嵌资产：
  ```bash
  ./target/release-fast/starfane daemon --detach --restart --web-dir web
  ```
  > 前端定稿交付前，仍需执行一次 Rust 构建以刷新内嵌前端资源并通过 `embedded_assets_present` 检查。
- **正式发布 / 同步 `~/.local/bin/starfane`**：由于本机 `~/.local/bin/starfane` 软链指向 `target/release/starfane`，仅在最终交付需要更新正式二进制、发版打包或用户明确要求时执行：
  ```bash
  cargo build --release --bin starfane
  ./target/release/starfane daemon --detach --restart
  ```

## 2. 分层测试策略

- **常规业务 / API / UI 改动**：
  1. 若改动了前端 JS，先执行语法检查：`for f in web/js/*.js web/app.js; do node --check "$f"; done`
  2. 执行格式、Lint 与快速单元测试（~5–6s）：
     ```bash
     cargo fmt --all -- --check
     cargo clippy --workspace --all-targets -- -D warnings
     cargo test -p starfane-daemon --lib
     ```
  3. 针对改动模块可先跑定向用例（如 `cargo test -p starfane-daemon --lib <module>`）。
- **何时必须跑全量 `cargo test --workspace`**：
  - 修改了 `nodes.rs`、SSH 通道/熔断、tmux/zellij 探测、发现与同步链路、或 `crates/starfane-proto` / `crates/starfane-adapters` / `crates/starfane-tmux`；
  - 准备 `git push` 或发布新版本之前。

## 3. 交付前不变约束

- 仍须严格遵守全局验收标准：每次最终修改后必须运行对应层级的检查且零失败；涉及 Web 页面/样式/交互修改时，必须完成无头浏览器截图与零控制台报错自检。
