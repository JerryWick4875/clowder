# Clowder

[产品方向](docs/brief.md) · [整体架构](docs/architecture.md) · [技术调研](docs/research/README.md) · [Web 交互原型](docs/prototypes/web/README.md)

## 开发环境

全仓检查需要 Node.js 24.15 或更高的 24.x 版本、npm 11、Rust 稳定版（支持 2024 edition）、Clippy 和 rustfmt。使用 rustup 时可运行 `rustup toolchain install stable --component clippy,rustfmt`。如果当前终端尚未识别新安装的 Cargo，在 Linux 或 macOS 上可运行 `. "$HOME/.cargo/env"`。在根目录运行 `just setup` 安装项目依赖与钩子，`just check` 检查所有应用和共享包。

## Rust 后端

[Server](apps/server/README.md) 和 [Daemon](apps/daemon/README.md) 分开构建，共用[协议版本](packages/protocol/README.md)。Server 支持本机初始化账号和 HTTPS 服务，同源提供 Web 与 API；Daemon 目前只提供帮助和版本查询。命令、环境变量和 HTTPS 证书配置见 [Server 说明](apps/server/README.md)。

```bash
cargo build --workspace --locked
cargo test --workspace --locked
cargo run --locked -p clowder-server -- --help
cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin
cargo run --locked -p clowder-server -- serve --database ./clowder.db \
  --cert ./cert.pem --key ./key.pem --web-dir apps/web/dist
cargo run --locked -p clowder-daemon -- --version
```

`init` 在本机从标准输入或无回显终端读取密码，不接收密码参数；`serve` 必须显式配置可信 HTTPS 证书和私钥，默认只监听 `127.0.0.1`。完整的可选参数与环境变量见 [apps/server/README.md](apps/server/README.md)，占位配置见 [.env.example](.env.example)。

根目录的 `Cargo.lock` 由整个工作区共用。用 `cargo fmt --all` 格式化 Rust 代码，`cargo clippy --workspace --all-targets -- -D warnings` 检查所有目标。工具链和依赖的分工见 [ADR-0012](docs/adr/0012-rust-workspace.md)。

## Web 前端

[启动与构建](apps/web/README.md) · [共享组件](packages/ui/README.md) · [交互规范](docs/design/workbench.md) · [视觉规范与方案对比](docs/design/visual.md) · [前端工程调研](docs/research/frontend.md)

正式 Web 入口由 `clowder-server serve` 在同一个 HTTPS 地址下提供静态资源和 API：用户使用本机初始化的账号登录、查看真实的运行环境列表并看到实时连接状态，退出或会话失效后回到登录页。在仓库根目录先运行 `npm run build` 生成 `apps/web/dist/`，再用 `clowder-server serve` 访问完整流程。

`npm run storybook` 与生产入口分离，继续用示例数据预览共享控件和工作台交互，例如在「工作台」比较两套方案、在「视觉基础」查看颜色、密度和控件状态。`npm run dev` 只用于界面开发，登录和实时功能需通过同源的 `clowder-server serve` 验证。
