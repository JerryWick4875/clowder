# Clowder

[产品方向](docs/brief.md) · [整体架构](docs/architecture.md) · [技术调研](docs/research/README.md) · [Web 交互原型](docs/prototypes/web/README.md)

Clowder 是个人自托管的 Agent 工作台。你可以从浏览器连接自己的设备，选择工具实例、工作目录和模型，发出第一条消息。无需先创建 Bot。

## Linux 快速开始

**体验产品**　按[从安装到首次对话](docs/self-hosting.md)的步骤，用普通账号在一台机器上启动 Server 和 Daemon。准备可信 HTTPS 后即可创建内置账号并登录。示例用 OpenCode 直聊。

- 已有可信的 Linux x86_64 本地包和独立取得的预期摘要，可[离线安装](deploy/README.md#从本地包安装)，无需 Rust 或 Node.js。目前没有正式版下载或自动更新。
- 没有包时，可[从源码安装](docs/self-hosting.md#从源码安装)。维护者可将本地安装[打包交付](deploy/README.md#生成-linux-离线包)。

**局域网访问**　可以[直接用内网 IP 打开 HTTP 工作台](docs/self-hosting.md#局域网-http-工作台)。只试登录可用纯 HTTP，调度设备可用 [`deploy/serve-lan.py`](deploy/README.md#局域网双入口) 同时启动 HTTP 与 HTTPS，Daemon 仍核对证书。密码、会话、邀请和操作可能被同网人员读取或篡改。请限制防火墙，不向公网发布。HTTP 下通过站内待办查看提醒。

需要常驻时，可分别启用 [systemd 用户服务](docs/self-hosting.md#systemd-用户服务)。更换版本前请在两侧执行[只读预检](deploy/README.md#切换前只读预检)，按步骤[试用与回退](docs/self-hosting.md#更换版本与回退)。

**开发源码**　按[开发环境](#开发环境)安装依赖并运行全仓检查。

## 开发环境

全仓检查需要 Node.js 24.15 或更高的 24.x 版本、npm 11、Rust 稳定版（支持 2024 edition）、Clippy 和 rustfmt。使用 rustup 时可运行 `rustup toolchain install stable --component clippy,rustfmt`。如果当前终端尚未识别新安装的 Cargo，在 Linux 或 macOS 上可运行 `. "$HOME/.cargo/env"`。在根目录运行 `just setup` 安装项目依赖与钩子，`just check` 检查所有应用和共享包。

Server 的许多测试都会初始化独立账号。工作区仅在 Cargo 测试配置中为 `argon2` 开启编译优化，保留原有账号校验参数。首次测试需要编译这个优化版本，后续可复用。常规开发构建和发布构建沿用原配置。

推送前，Lefthook 并行检查 Rust 和其余单元。每组逐个单元执行类型检查和测试，避免两个 Cargo 进程争用同一构建目录。任一检查失败都会阻止推送。可用 `lefthook run pre-push` 在本地复现。合并前仍须通过完整 CI。

### 多工作树共用 Cargo 缓存（可选）

同一用户在可信的本机工作树之间串行开发时，可在启动 Agent 或推送队列的终端中运行 `export CLOWDER_CARGO_CACHE=1`（脚本不读取 `.env`）。需要支持目录锁的本地文件系统、Linux 的 `flock` 和支持 `cargo clean --workspace` 的 Cargo。未设置或设为 `0` 时保留原有行为。

- `just check`、`lint`、`typecheck`、`test` 及对应钩子共用 `${XDG_CACHE_HOME:-$HOME/.cache}/clowder-cargo-v1/<仓库标识>/target`。标识由 Git 公共目录的绝对路径生成。也可以把 `CLOWDER_CARGO_CACHE` 设为仓库外的私有绝对目录，替换缓存根目录。并发队列要独立运行时，每队列指定不同目录。
- 检查从首次 Rust 构建到脚本退出一直持锁，其他使用者排队。切换工作树路径、分支名或游离 HEAD 时，先清理当前工作区成员的构建产物，保留第三方依赖。同一分支内仍按 Cargo 的文件时间戳等规则判断是否重编译，恢复旧时间戳的源码后应先清理缓存。
- CI 或已有 `CARGO_TARGET_DIR`、`CARGO_BUILD_TARGET_DIR`、`CARGO_BUILD_BUILD_DIR` 时沿用原设置。直接运行 `cargo` 不会使用此机制。请勿将其他工具的输出指向托管目录，也不要从该目录启动长期服务。

**磁盘维护**。缓存没有硬上限。定期用 `df -h` 和 `du -sh` 检查，空间紧张时暂停新任务。确认没有其他使用者后，在仓库根目录将下方 `slot` 设为日志里 `Locking Cargo cache` 打印的路径，先预览，再去掉 `--dry-run` 执行。锁被占用时命令会失败，等队列空闲后再试。保留锁所在目录。

```bash
slot=/absolute/cache/root/clowder-cargo-v1/repository-id
flock -n "$slot" env CARGO_BUILD_BUILD_DIR="$slot/target" cargo clean --target-dir "$slot/target" --dry-run
```

旧工作树的 `target/` 不会自动迁移或删除。逐个确认分支已合并、工作树干净、Agent 和队列已释放且没有进程使用产物。核对目录是该树独有的普通目录、未跟踪且没有符号链接或挂载重定向后，才在该树根目录用上面的清理命令替换为本树路径（`slot="$PWD"`）。旧工具不参与目录锁，无法确认空闲时保留。

## Rust 后端

[单仓选票试用](apps/server/README.md#单仓选票试用)默认关闭。独立 HTTPS 试用实例的本人可从 Web 按号查看 GitHub 票据、父规格约束和依赖。公开仓库可单独登记匿名只读，核对前置的交付 PR、合入提交和当次 main 版本，无需 GitHub App 或 gh 登录，不能与工作树或领取替身混用。Server 与 CLI 共用 [packages/github](packages/github) 的解析规则，读取身份各自独立。

独立 HTTPS 试用中，本人可为[新开发会话](apps/server/README.md#本人核准新开发会话)核准专用 Linux 工作树、Codex 版本和可申请修改的源文件清单。已有会话的权限不变，确认不会启动工具会话或修改文件。双方另行登记后，原登录可启动一轮离线 Codex，从[待办逐次核对文件补丁](apps/web/README.md#逐次审批补丁)并查询回执。

双方另行登记[候选检查](apps/server/README.md#本人运行候选检查)后，本人可在 Web 核对已绑定工作树的干净提交，确认在独立离线环境执行一次完整的 `just check`，按请求查看检查结果和重跑记录。

在单仓草稿 PR 和证据发布的隔离试用中，本人可另行登记[独立只读审核](apps/server/README.md#本人请求独立审核)。核对候选、票据、差异和证据后，可选用已探测的离线实例，在同版本副本上开启一次全新审核。替身另行启用[结论保存](apps/web/README.md#保存独立审核结论)后，本人可逐项核对双维评审结果和未解决阻塞项，确认后写入草稿 PR 正文。

[Server](apps/server/README.md) 和 [Daemon](apps/daemon/README.md) 分开构建，共用[协议版本](packages/protocol/README.md)。Server 支持本机初始化账号、HTTPS 服务、配对邀请与运行环境目录；Daemon 通过一次性邀请完成配对后，用独立可撤销凭据主动连接 WSS。在线后可选择已配置的工具实例发起会话、处理审批，在会话中只读查看文件和 Git 差异。命令、环境变量和 HTTPS 证书配置见 [Server 说明](apps/server/README.md) 与 [Daemon 说明](apps/daemon/README.md)。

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

`init` 在本机从标准输入或无回显终端读取密码，不接收密码参数；`serve` 默认使用 HTTPS，需显式配置证书和私钥，默认只监听 `127.0.0.1`。用户可[显式开启局域网 HTTP 工作台](apps/server/README.md#显式开启局域网-http-工作台)，密码、会话和工作内容会明文传输。Daemon 和 CLI 仍需 HTTPS。数据库使用单一 SQLite 当前 schema v12，由 `init` 直接创建，同时保存账号、登录会话、配对、运行环境目录、直聊会话、消息、引用、会话整理信息、Bot 设置与开发任务。仅在另行登记的[专用工作树绑定试用](apps/server/README.md#专用工作树绑定)中可确认基线和查询占用。升级不新增任务或授权。`serve` 严格校验当前结构和账号，不迁移、不改写旧库，旧版本、无关或结构不匹配的数据库会被原样拒绝。Linux 用户可用 `migrate-db` [单独升级只读 v8、v9、v10 或 v11 冷备](docs/self-hosting.md#从冷备升级两侧数据库)，生成新目录并保留原件。当前只支持默认回滚日志模式。检测到主文件 WAL header 或相邻 `-wal`/`-shm` 时会原样拒绝且不 checkpoint，请保持文件原样并使用尚不存在的新路径运行 `init` 创建新数据库。换回原版本需要原程序和匹配的[停机备份](docs/self-hosting.md#停写并分开保存)。完整的可选参数与环境变量见 [apps/server/README.md](apps/server/README.md)，占位配置见 [.env.example](.env.example)。

Bot 管理支持在通过能力核验的 Linux Hermes 1.0.0 上试用内置记忆。选择只改变后续新会话，关闭保留原记录。该功能按 Bot 分开自动加载，不限制文件工具的系统权限。旧安装需先在副本上[升级 Server v12 和 Daemon v5](docs/self-hosting.md#从冷备升级两侧数据库)。详见 [Daemon 启动条件](apps/daemon/README.md) 和 [记忆决策](docs/adr/0039-hermes-bot-memory.md)。

根目录的 `Cargo.lock` 由整个工作区共用。用 `cargo fmt --all` 格式化 Rust 代码，`cargo clippy --workspace --all-targets -- -D warnings` 检查所有目标。工具链和依赖的分工见 [ADR-0012](docs/adr/0012-rust-workspace.md)。

## Linux 离线诊断

确认停写后，用 `deploy/backup.py` 在各自机器上分别保存并只读检查 [Server 冷备](deploy/README.md#生成-server-冷备)和 [Daemon 冷备](deploy/README.md#生成-daemon-冷备)。从匹配版本的源码目录运行 [deploy/doctor.sh](deploy/README.md#linux-离线诊断)，分别核对安装产物、角色配置和冷备。两个程序共用 [packages/offline](docs/adr/0033-offline-snapshot.md) 的只读检查入口。开发环境自检仍用 `just doctor`。

按[双系统重启与同版本恢复](docs/self-hosting.md#双系统重启与同版本恢复)验证原配对、历史和真实续聊。只备份 Server 无法找回 Daemon 的原生会话映射和工具数据。

## Web 前端

[启动与构建](apps/web/README.md) · [共享组件](packages/ui/README.md) · [交互规范](docs/design/workbench.md) · [视觉规范与方案对比](docs/design/visual.md) · [前端工程调研](docs/research/frontend.md)

正式 Web 入口由 `clowder-server serve` 在同一个 HTTPS 地址下提供静态资源和 API：用户使用本机初始化的账号登录、创建一次性配对邀请、核对候选设备和系统账号后批准或拒绝、查看实时运行环境目录（区分设备与系统账号，显示在线、离线、已撤销并可撤销）以及实时连接状态，退出或会话失效后回到登录页。安装产物已包含 Web。开发时在仓库根目录先运行 `npm run build` 生成 `apps/web/dist/`，再用 `clowder-server serve` 访问完整流程。

`npm run storybook` 与生产入口分离，继续用示例数据预览共享控件和工作台交互，例如在「工作台」比较两套方案、在「视觉基础」查看颜色、密度和控件状态。`npm run dev` 只用于界面开发，登录和实时功能需通过同源的 `clowder-server serve` 验证。
