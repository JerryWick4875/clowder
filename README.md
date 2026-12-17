# Clowder

[产品方向](docs/brief.md) · [整体架构](docs/architecture.md) · [技术调研](docs/research/README.md) · [Web 交互原型](docs/prototypes/web/README.md)

## 开发环境

全仓检查需要 Node.js 24.15 或更高的 24.x 版本、npm 11、Rust 稳定版（支持 2024 edition）、Clippy 和 rustfmt。使用 rustup 时可运行 `rustup toolchain install stable --component clippy,rustfmt`。如果当前终端尚未识别新安装的 Cargo，在 Linux 或 macOS 上可运行 `. "$HOME/.cargo/env"`。在根目录运行 `just setup` 安装项目依赖与钩子，`just check` 检查所有应用和共享包。

## Rust 后端

[Server](apps/server/README.md) 和 [Daemon](apps/daemon/README.md) 分开构建，共用[协议版本](packages/protocol/README.md)。当前两个程序只提供帮助和版本查询，不启动服务或连接设备。

```bash
cargo build --workspace --locked
cargo test --workspace --locked
cargo run --locked -p clowder-server -- --help
cargo run --locked -p clowder-daemon -- --version
```

根目录的 `Cargo.lock` 由整个工作区共用。用 `cargo fmt --all` 格式化 Rust 代码，`cargo clippy --workspace --all-targets -- -D warnings` 检查所有目标。工具链和依赖的分工见 [ADR-0012](docs/adr/0012-rust-workspace.md)。

## Web 前端

[启动与构建](apps/web/README.md) · [共享组件](packages/ui/README.md) · [交互规范](docs/design/workbench.md) · [视觉规范与方案对比](docs/design/visual.md) · [前端工程调研](docs/research/frontend.md)

在仓库根目录用 `npm run dev` 启动 Web，或用 `npm run storybook` 单独体验组件。在 Storybook 的「工作台」比较两套方案，在「视觉基础」查看颜色、密度和控件状态。所有场景均使用示例数据，尚未接入中心服务。
