# Clowder

[产品方向](docs/brief.md) · [整体架构](docs/architecture.md) · [自用启动](docs/self-hosting.md) · [技术调研](docs/research/README.md) · [Web 交互原型](docs/prototypes/web/README.md)

## 开发环境

全仓检查需要 Node.js 24.15 或更高的 24.x 版本、npm 11、Rust 稳定版（支持 2024 edition）、Clippy 和 rustfmt。使用 rustup 时可运行 `rustup toolchain install stable --component clippy,rustfmt`。如果当前终端尚未识别新安装的 Cargo，在 Linux 或 macOS 上可运行 `. "$HOME/.cargo/env"`。在根目录运行 `just setup` 安装项目依赖与钩子，`just check` 检查所有应用和共享包。

## Linux 自用安装

在干净的 Git 检出中，用普通用户运行：

```bash
deploy/install.sh --prefix "$HOME/clowder-$(git rev-parse HEAD)"
```

安装器从当前提交用 `cargo build --locked --release` 和 `npm ci` 构建，在同一文件系统校验后一次发布 `bin/`、`web/`、`manifest.json` 和 `SHA256SUMS`。可指定空目录或尚不存在的目录，父目录须已存在。相同产物可复用，冲突会退出。当前协议为 1，Server 数据库为 v8，Daemon 聊天库为 v4。

按[自用启动说明](docs/self-hosting.md)准备可信 HTTPS、在安装目录外初始化、登录并配对。升级时另装新目录，回退前停机并选回原程序和匹配的状态备份。安装器不注册服务或迁移数据库。需要常驻时可分别启用 Server 和 Daemon 的 [systemd 用户服务](docs/self-hosting.md#systemd-用户服务)。

## Rust 后端

[Server](apps/server/README.md) 和 [Daemon](apps/daemon/README.md) 分开构建，共用[协议版本](packages/protocol/README.md)。Server 支持本机初始化账号、HTTPS 服务、配对邀请与运行环境目录；Daemon 通过一次性邀请完成配对后，用独立可撤销凭据主动连接 WSS。当前不包含工具发现、执行命令或文件操作。命令、环境变量和 HTTPS 证书配置见 [Server 说明](apps/server/README.md) 与 [Daemon 说明](apps/daemon/README.md)。

```bash
cargo build --workspace --locked
cargo test --workspace --locked
cargo run --locked -p clowder-server -- --help
cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin
cargo run --locked -p clowder-server -- serve --database ./clowder.db \
  --cert ./cert.pem --key ./key.pem --web-dir apps/web/dist
cargo run --locked -p clowder-daemon -- --version
# 在目标系统账号下读取标准输入的邀请代码，等待 Web 批准后保存受限身份文件
cargo run --locked -p clowder-daemon -- pair --server https://127.0.0.1:8443 \
  --ca-cert ./ca.pem --device my-laptop --account my-user
# 使用已保存的运行环境身份主动连接 WSS，断线自动重连
cargo run --locked -p clowder-daemon -- connect --server https://127.0.0.1:8443 \
  --ca-cert ./ca.pem
```

`init` 在本机从标准输入或无回显终端读取密码，不接收密码参数；`serve` 必须显式配置可信 HTTPS 证书和私钥，默认只监听 `127.0.0.1`。数据库使用单一 SQLite 当前 schema v8，由 `init` 直接创建，同时保存账号、登录会话、配对、运行环境目录、直聊会话/消息状态与引用；`serve` 严格校验当前结构和账号，不迁移、不改写旧库，旧版本、无关或结构不匹配的数据库会被原样拒绝。当前只支持默认回滚日志模式；检测到主文件 WAL header 或相邻 `-wal`/`-shm` 时会原样拒绝且不 checkpoint，请保持文件原样并使用尚不存在的新路径运行 `init` 创建新数据库。当前不提供迁移或回滚流程。完整的可选参数与环境变量见 [apps/server/README.md](apps/server/README.md)，占位配置见 [.env.example](.env.example)。

根目录的 `Cargo.lock` 由整个工作区共用。用 `cargo fmt --all` 格式化 Rust 代码，`cargo clippy --workspace --all-targets -- -D warnings` 检查所有目标。工具链和依赖的分工见 [ADR-0012](docs/adr/0012-rust-workspace.md)。

## Linux 离线诊断

从源码目录运行 [deploy/doctor.sh](deploy/README.md)，分别核对安装产物、角色配置和冷备。两个程序共用 [packages/offline](docs/adr/0033-offline-snapshot.md) 的只读检查入口。开发环境自检仍用 `just doctor`。

按[双系统重启与同版本恢复](docs/self-hosting.md#双系统重启与同版本恢复)验证原配对、历史和真实续聊。只备份 Server 无法找回 Daemon 的原生会话映射和工具数据。

## Web 前端

[启动与构建](apps/web/README.md) · [共享组件](packages/ui/README.md) · [交互规范](docs/design/workbench.md) · [视觉规范与方案对比](docs/design/visual.md) · [前端工程调研](docs/research/frontend.md)

正式 Web 入口由 `clowder-server serve` 在同一个 HTTPS 地址下提供静态资源和 API：用户使用本机初始化的账号登录、创建一次性配对邀请、核对候选设备和系统账号后批准或拒绝、查看实时运行环境目录（区分设备与系统账号，显示在线、离线、已撤销并可撤销）以及实时连接状态，退出或会话失效后回到登录页。在仓库根目录先运行 `npm run build` 生成 `apps/web/dist/`，再用 `clowder-server serve` 访问完整流程。

`npm run storybook` 与生产入口分离，继续用示例数据预览共享控件和工作台交互，例如在「工作台」比较两套方案、在「视觉基础」查看颜色、密度和控件状态。`npm run dev` 只用于界面开发，登录和实时功能需通过同源的 `clowder-server serve` 验证。
