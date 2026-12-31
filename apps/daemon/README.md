# Daemon 守护进程

每个运行环境在对应系统账号下运行自己的 Daemon，职责见[整体架构](../../docs/architecture.md)。当前实现配对和主动 WSS 接入：`pair` 用短期一次性邀请登记候选设备与系统账号，等待已登录用户在 Web 核对并批准后保存独立可撤销的运行环境身份；`connect` 用该身份主动连接中心服务，断线自动重连，身份被撤销后停止。工具接入通过统一 Adapter seam（`src/adapter.rs`）解耦，内置 OpenCode v2.5.1 原生适配器工厂（`src/opencode.rs`）以及 Codex app-server / Hermes ACP 适配器工厂（`CodexStubFactory` / `HermesStubFactory` 是历史注册名，实际均为生产工厂）；CLI `--instances` 配置接受内置工具 `opencode`、`codex`、`hermes`。

Linux 从源码安装后，可用原系统账号运行 [systemd 用户服务](../../docs/self-hosting.md#systemd-用户服务)。模板只运行 `connect`，启用前先完成配对并准备实例配置。

## Linux 本地检查回执

按 [ADR-0042](../../docs/adr/0042-development-contract.md) 提供 Daemon 库内的执行与查询接口。以下本地探测不授权项目脚本、钩子或推送。另行授权的完整检查见[离线检查环境](#离线检查环境)。已有数据库与部署保持不变。

- 稳定执行端须先核对本人的任务与尝试、当前授权修订、会话绑定、配方和专用工作树，确保没有其他写者。用 `checks::Candidate::inspect` 核实已提交的干净关联工作树和允许的 Git 公共目录。当前试用仅支持普通索引文件，拒绝隐藏改动的索引标志、子模块与符号链接。仅接受本机固定配方，`JustfileV1` 核对项目入口文件 `justfile` 非空，不运行其中的代码。批准时按原始字节和文件模式固定输入（最多 512 KiB），启动前复验实际传入的文件句柄，结束后再核对该句柄和当前路径。超三分钟的静默配方只编入测试。
- 每个执行名额使用同一个持久私有目录（当前账号所有、权限 0700、位于候选与 Git 目录之外）。用核对过的 `Check` 调用 `LocalChecks::open`。在独立于等待连接的阻塞线程调用 `run`，以原请求调用 `lookup` 查询。`waiter_left` 单独记录等待方退出或断连。内层只接收固定的文件句柄或空输入，丢弃标准输出和错误，只保留时间、身份和退出状态。
- 同号同参只取回原记录。外层 143 或失联不会提前结算。进程异常、目标变化、终态写入失败或重开时没有终态均保留名额并标记待核对。不得删除 `checks.sqlite`、换目录或重发请求来绕过。只有真实子进程正常退出且目标复验通过才报告退出码，非零表示失败。历史 PID 只供核对，不能用于回收。

## Windows 交叉构建的范围

Windows 11 x64 目前仅限获准的隔离试用，支持前台离线核验、配对、上线和单个 OpenCode 直聊。Server 仍在 Linux 上运行。HTTPS/WSS 和聊天库分别依赖 ring 与内置 SQLite，需有目标平台的 C 构建工具。GNU 目标可用 MinGW-w64，在 Linux 开发环境从仓库根目录检查。MSVC 目标请在 Windows 上使用 MSVC x64 工具和 Windows SDK。

```bash
cargo check --locked -p clowder-daemon --target x86_64-pc-windows-gnu
cargo check --locked -p clowder-daemon --target x86_64-pc-windows-msvc
```

GNU 目标还可用对应的 MinGW-w64 链接器运行 `cargo build --locked -p clowder-daemon --target x86_64-pc-windows-gnu`。交叉检查和链接都无法证明 Windows 上的原生构建、权限或进程行为。真机验证条件见 [ADR-0038](../../docs/adr/0038-windows-daemon-trial.md)。

`src/targets/mod.rs` 与 `src/targets/launch.rs` 保留共享实例规则，Windows x64 与 Unix 共用目标探测、聊天投递、SQLite 和 OpenCode 的事件解析。Windows 只注册本次核实的 OpenCode。Windows 可查看帮助和版本。缺少 `--inspect-root` 的 `check-instances` 提示用法，冷备和 MCP 命令提示不可用，均退出 1 且不读取标准输入。远程文件、Git、审批、提问、停止、委派和 Bot 均不可用。

### Windows x64 离线核验

前台自检在 `check-instances --inspect-root <本地合成目录>` 末尾加 `--explain`。成功时在标准输出列出 Daemon 和协议版本、平台、实例的本地检查结果及不支持的能力。失败时同样在标准错误列出这些信息，标明实例不可用，只提示需要核对的字段，不回显账号或路径。省略 `--explain` 保留简短结果。

仅限 ADR-0038 已获准的专用普通本机账号和本地合成目录。使用 MSVC x64 工具和 Windows SDK，在仓库根目录运行 `cargo build --locked -p clowder-daemon --target x86_64-pc-windows-msvc`。在该账号下用 cmd 运行下例，替换示例目录与账号。实例 JSON 用 UTF-8 无 BOM，最多 64 KiB。

```cmd
target\x86_64-pc-windows-msvc\debug\clowder-daemon.exe check-instances --inspect-root "C:\测试 目录" --explain < instances.json
```

```json
{
  "instances": [{
    "id": "work",
    "system_account": "localtest",
    "binary": "C:\\测试 目录\\probe.exe",
    "root": "C:\\测试 目录\\runtime",
    "allowed_directories": ["C:\\测试 目录\\workspace"]
  }]
}
```

- 只核验一个 OpenCode 实例。账号按系统返回的本机用户名精确匹配，不带域名。拒绝提权、管理员、额外启动参数、环境变量白名单、配置来源与 Git 元数据根目录。
- 用 `--inspect-root` 单独指定普通固定 NTFS 卷上的合成目录。所有路径须在其内，用盘符绝对路径和原有大小写，不加尾部分隔符。拒绝网络、设备、重解析点、程序硬链接和检查期间的路径替换。
- 实例根目录需可列出、进入、新建文件与子目录。至少一个工作目录，每个都需可列出、进入。程序须可读、有执行权限且为 x64 Windows EXE 映像。可在合成目录内复制本次构建的程序作为测试样本。
- 通过退出 0，拒绝退出 1 并提示字段。核验不创建文件、不联网、不运行程序或检查模型。结果只反映当时的本地权限与映像格式，未验证程序身份、签名、依赖和实际启动能力。

### Windows x64 前台配对与重连

只在专用普通本机账号下操作。预先在该账号的合成目录内准备 PEM 格式的 CA 证书和独立的空状态目录，确保其他普通账号不能替换路径或修改证书。状态目录须由当前账号所有，只允许本人、SYSTEM 和本机管理员访问。使用固定 NTFS 卷上与原文件名大小写一致的盘符绝对路径，不加尾部分隔符。拒绝目录联接、重解析点、共享目录和硬链接文件。进程不会调整权限、安装服务或改动系统信任。

用 PowerShell 执行。将示例 HTTPS 地址、证书路径、设备名和状态目录替换为本次测试值。在 Web 创建邀请后，按提示输入一次性邀请，避免在命令历史或终端回显中留下邀请。

```powershell
$daemon = ".\target\x86_64-pc-windows-msvc\debug\clowder-daemon.exe"
$connection = @("--server", "https://test.example:8443", "--ca-cert", "C:\Users\localtest\trial\ca.pem", "--state-dir", "C:\Users\localtest\trial\state")
$invite = Read-Host "一次性邀请" -AsSecureString
try {
    [System.Net.NetworkCredential]::new("", $invite).Password | & $daemon pair @connection --device windows-test
} finally {
    $invite.Dispose()
}
```

在 Web 核对候选设备和账号再批准。账号来自进程令牌和本机账号记录，不能用 `--account` 指定。邀请只经标准输入传入，交互终端直接输入会被拒绝。配对完成退出 0，再运行下列命令。

```powershell
& $daemon connect @connection
```

- 默认只报告在线状态，实例为空，不接受 `--instances`，不执行任何任务。断网后自动重连，每次重连都复核身份和目录。按 Ctrl+C 退出 0，重新运行同一命令即可用原身份上线。撤销后断开并停止重连。
- `--ca-cert` 和 `--state-dir` 均须显式指定。请仅使用受信任的测试 CA，服务器地址必须与证书和配对记录一致。拒绝、过期、证书错误或身份检查失败会返回非零退出码。
- 身份文件 `identity.dpapi` 由当前用户的 DPAPI 保护并绑定账号 SID，独占的同目录临时文件只写密文，已有身份不会被覆盖。同账号其他进程仍在信任范围内。若意外中断留下 `identity.dpapi.tmp`，或签发后未能保存、解密，先在 Web 核对并撤销对应身份，再使用新的私有目录重新配对。试用结束后撤销身份并清理本次专用目录。

### Windows x64 启动一个隔离的 OpenCode

仅限上述已配对的专用普通账号。预先准备私有合成目录，内含程序、工作目录、实例根目录和 UTF-8 的实例 JSON。用离线核验示例的格式，指定唯一的工作目录。工作目录、实例根目录和身份目录互不包含，程序另放在独立目录。使用当前账号所有的私有目录与程序，路径大小写与磁盘一致。仅支持官方 npm 包 `@opencode/cli-windows-x64` 2.5.1 中的 x64 EXE（276450696 字节，SHA-256 为 `d0861603553b7c5d247c7ade3b012cfada9214fd3d12b48dc43c64299e33b049`）。

沿用上面的 PowerShell 变量。两个附加参数必须同时给出。省略时不读取实例文件，也不启动任何工具。

```powershell
& $daemon connect @connection --inspect-root "C:\测试 目录" --opencode-instance "C:\测试 目录\instances.json"
```

- 中心首次验证身份后，Daemon 核对本机账号、目录、程序和文件摘要，用指定工作目录启动本次进程。仅监听 IPv4 回环地址，临时密码由系统随机源生成。未提供模型设置时，确认接口版本、进程、地址和临时目录后显示“OpenCode 2.5.1 已就绪”，仅供本机试用，不发布实例或能力。
- 就绪检查从等待监听开始，最多 30 秒。仅当 `GET /api/info` 完整返回 503 时，Daemon 等待 100 毫秒，重新核对同一进程、监听端口和连接归属，再检查一次。不会重置截止时间。进程退出、端口变化、其他 HTTP 错误或响应不完整时拒绝启动。不会重发工作请求。
- 每次都在 `root` 内新建私有的 `run-` 子目录，隔离用户目录、数据、配置、缓存和临时文件。禁用项目配置、默认插件、自动更新与模型清单拉取。不继承宿主工具设置。无需模型时移除 `LITELLM_BASE_URL` 和 `LITELLM_API_KEY`。若已获准使用模型，只能通过 Daemon 的受控进程环境同时提供 `http://127.0.0.1:<非零端口>` 和一次性测试密钥，不在命令行、实例 JSON 或日志里填写。
- 临时断线复用同一进程。按 Ctrl+C 或撤销后清理本次进程树。启动失败、进程意外退出或未能确认清空时返回非零退出码。前台进程异常终止时由 Windows 关闭专有 Job 并终止其中的进程。不会接管或停止已有服务。退出不自动删除运行目录，试用后随本次合成目录清理。目录约束无法隔离同账号的恶意程序。

### Windows x64 前台直聊

启动命令同上。仅在上述两个受控 LiteLLM 设置都存在时，Daemon 才查询工作目录下启用的 LiteLLM 模型。冷启动时模型清单可能暂时为空，最多等 10 秒。没有可用模型或无法核对私有聊天库时退出并提示原因。

1. 等待控制台显示“OpenCode 2.5.1 已就绪，前台直聊已连接”。Daemon 会从仅上线的连接切换到声明 `windows_direct_chat` 的新连接。
2. 在 Web 刷新运行环境，明确选择 Windows 账号和 OpenCode 实例。输入配置中唯一的工作目录，如 `C:\测试 目录\workspace`。保留原大小写、反斜杠和空格。检查通过后选择实际列出的模型和变体，发消息，再在同一会话续聊。
3. 关闭第一个浏览器，在另一个浏览器用同一账号登录并查看会话历史。短暂断线会保留正在执行的轮次。重新连接后重新选择并检查目标。前台进程退出后可以查阅中心历史，下一次启动使用新的独立实例，不能接管上次的原生会话。

只开放文字直聊。创建会话时禁止原生工具操作，发送前核对目录、模型和权限。私有状态目录下的 `chat\chat.sqlite` 保存本地映射、请求和待确认事件。它依靠 NTFS 私有权限保护，内容含消息明文。不要同时打开该库。若报告私有聊天库异常，先核对前台进程、目录权限与文件完整性。不要删除数据库或日志来绕过检查。试用结束后按上述要求撤销并清理专用目录。

以下实例配置、Unix 本地状态、环境变量和工具使用说明仅适用于对应的 Unix 平台。

## 连接前核对实例

在目标 Linux 设备上用将要运行 Daemon 的普通账号执行，配置示例见[自托管指南](../../docs/self-hosting.md#配置-daemon-与真实-opencode-实例)。

```bash
clowder-daemon check-instances --explain < instances.json
```

从标准输入提供公开的实例声明。命令检查当前账号是否符合可选的 `system_account`、程序是否可执行、目录和配置来源路径是否可访问。路径不能经过符号链接。要实际使用工具，至少需有一个实例，每个实例都应有可读写的 `root` 和至少一个可读、可进入的 `allowed_directories` 工作目录。

通过时退出 0，逐个列出实例标识、工具、账号核对结果和通过的授权目录数。按提示完成配对，用 `connect --instances` 指定同一份配置，再到 Web 校验目标。检查失败退出 1，按位置或从 1 开始的序号修正后重试。用法错误退出 2。

这是本地只读检查，不读取引用配置正文或身份，不启动工具、不联网查询模型，也不保证模型在线。不带 `--explain` 时沿用下方冷备诊断的简短输出，允许空实例清单、空授权目录和只读实例根目录。

## 离线检查

`clowder-daemon check-db --snapshot /mnt/cold/state/chat.sqlite` 只校验停写后隔离、只读挂载的聊天库，不建库或清理待处理请求。诊断脚本内部调用 `clowder-daemon check-instances`，从标准输入读取公开实例 JSON，检查格式、当前账号和路径元数据，不读取引用配置正文或启动实例。两个命令通过时退出 0，不通过或未检查退出 1，用法错误退出 2。完整用法和首次连接前的例外见[离线诊断](../../deploy/README.md)。

Linux 上可用 `clowder-daemon migrate-db --snapshot /mnt/cold/state/chat.sqlite --output /srv/clowder/daemon-v5` 把 v4 聊天库升级到 v5。先停写、保留完整冷备，再只读挂载独立副本。输出目录必须不存在，其父目录应归当前账号所有且组和其他人均不可写。命令校验 v4 结构和完整性，在新目录生成独立的 `chat.sqlite`，旧会话和旧请求都保留原行为。用只读挂载的输出副本运行 `check-db`，核对通过后再配合原配对身份和实例目录一起恢复。成功退出 0，失败退出 1，参数错误退出 2。普通启动不会升级，回退需要同时还原原版程序和同一停写时刻的冷备。

## 配对与接入

在仓库根目录构建后运行；测试请始终使用独立的临时账号、数据库、状态目录和证书，不要把真实凭据写进脚本或日志。

```bash
cargo build --locked -p clowder-daemon
# 邀请代码只从标准输入读取一行；不会出现在命令行参数、URL 或日志中
printf '%s\n' "$TEST_INVITE" | cargo run --locked -p clowder-daemon -- pair \
  --server https://127.0.0.1:8443 --ca-cert ./ca.pem \
  --device my-laptop --account my-user --state-dir /tmp/clowder-daemon-state
# 配对批准并保存身份后，主动通过 WSS 接入
cargo run --locked -p clowder-daemon -- connect \
  --server https://127.0.0.1:8443 --ca-cert ./ca.pem \
  --state-dir /tmp/clowder-daemon-state
```

`pair` 的流程：

1. 从标准输入读取邀请（只读一行，避免回显）；状态目录已有 `identity.json` 时拒绝覆盖。
2. 用 `--ca-cert` 指定的 PEM CA 构建 HTTPS/WSS 信任，且不额外信任平台或内置根证书；两条 TLS 栈都校验服务器证书与 URL 主机名；仅接受 `https://主机:端口` 源地址，不跟随重定向、不走代理、拒绝地址内嵌凭据或查询参数。证书或主机名不匹配时在认领前失败并停止重试。
3. 向 `/api/daemon/pairing/claim` 提交设备名和系统账号；只有被接受的请求者会收到一次性独立认领凭证，后续 `status`/`complete` 只用该凭证而不再使用原邀请代码，并等待用户在 Web 批准或拒绝。拒绝、过期或已使用的邀请不会留下身份文件，退出码非零。
4. 批准后调用 `/api/daemon/pairing/complete` 领取一次性长期凭据，保存到受限本地文件并退出 0；认领凭证和长期凭据都不会出现在日志、输出或 URL 中。

`connect` 的流程：

- 从状态目录读取并校验 `identity.json`，使用 `Authorization: Bearer <credential>` 请求头连接 `wss://.../api/daemon/ws`；凭据不出现在 URL、日志或输出中。
- 握手后核对 `daemon_ready` 的协议版本（当前 `1`）。双方通过文本 `ping`/`{"type":"pong"}` 探活：Daemon 每秒发送探活并在约 3 秒收不到任何响应/数据时关闭当前连接并重连，因此服务端静默断网也会被识别。网络中断或服务重启后自动重连；收到 `4403`（环境已撤销）、`4409`（被更新的连接替换）或握手 `401` 时停止并返回非零退出码。证书链或主机名验证失败（包括被底层放入 IO 错误的 rustls 证书错误）会被识别为不可恢复错误并立即停止重连，输出可操作且不含凭据的错误；只有网络瞬态失败才持续重连。
- 连接本身不执行任何工具、命令或文件操作；调度接入点的权限检查见 Server 的 `/api/environments/{id}/schedulability` 与 [ADR-0013](../../docs/adr/0013-pairing-and-environment-identity.md)。后续 #13 将复用同一运行环境身份与 WSS 通道。

## 本地凭据存储与配置

长期凭据默认保存在独立的状态目录：优先 `--state-dir`，其次 `CLOWDER_DAEMON_STATE_DIR`，否则 `$XDG_STATE_HOME/clowder/daemon`，再否则 `~/.local/state/clowder/daemon`；不会回退到当前工作目录。新建目录权限设为 `0700`、`identity.json` 权限设为 `0600`（Unix）。已存在的状态目录若为符号链接、不属于当前用户或权限过宽会被直接拒绝，不会擅自 chmod 既有目录；读取时拒绝符号链接、非当前用户或权限过宽的身份文件。写入通过同目录独占临时文件 + 原子 no-clobber 硬链接发布，已有身份绝不会被并发覆盖或重命名覆盖。该文件保护同机其他用户，但无法防御同一系统账号下可读文件的进程，这种隔离应使用独立系统账号或受限环境。

| 选项 | 环境变量 | 说明 |
|---|---|---|
| `--server <URL>` | 无 | 必填；`pair`/`connect` 的 HTTPS 源地址，`connect` 必须与身份文件绑定地址一致 |
| `--ca-cert <路径>` | `CLOWDER_DAEMON_CA_CERT` | 必填；信任的 PEM CA 证书，同时用于主机名校验 |
| `--state-dir <目录>` | `CLOWDER_DAEMON_STATE_DIR` | 可选；独立受限身份存储目录 |
| `--device <设备名>` | 无 | `pair` 必填；供用户核对的设备名称 |
| `--account <系统账号>` | 无 | `pair` 必填；供用户核对的系统账号 |
| 无 | `CLOWDER_DAEMON_PROBE_TIMEOUT_SECS` | 可选；目标探测任务从入队起的总期限秒数，默认 35（略小于 Server 40 秒，经 `checked_add` 计算截止时间，极端值回退默认）。单连接 `check_directory` 使用有界准入：最多 4 个同时执行 + 12 个排队（合计 16），每实例最多 1 个执行 + 3 个排队（4），`list_instances` 独立快车道上限 4；排队等待实例槽位或执行许可超时直接返回 `query_failed`（不清理其他请求正在使用的 adapter）；取得实例槽位与执行许可后运行超时才停止并清理该实例缓存 adapter 后返回 `query_failed`。读循环非阻塞拒绝超限请求并返回 `concurrency_limit_exceeded`，不清空健康能力缓存 |
| `--instances <路径>` | `CLOWDER_DAEMON_INSTANCES` | `connect` 可选；JSON 实例配置（`instances[].id/tool/binary/root/allowed_directories/allowed_git_metadata_roots/system_account`），接受内置工具 `opencode`、`codex`、`hermes`（Codex/Hermes 工厂为历史注册名，实际为生产适配器）；`id` 为单个普通路径组件（不能是 `.`/`..`），`binary`、`root`、允许目录与可选 `allowed_git_metadata_roots` 必须为绝对路径 |

## 发送前目标选择

`connect` 通过同一 Daemon WSS 处理 Server 的 `target_request`（见 [ADR-0015](../../docs/adr/0015-target-selection.md)）：

- Daemon 在建立目标注册表前通过 `geteuid` + `getpwuid_r` 解析实际有效 UID 的系统账号，并与配对身份 `system_account` 核对；每个目标请求还携带 Server 从配对记录提供的 `expected_system_account`；Daemon 在任何实例探测、目录校验或工具启动前核对 Server 预期账号、本地配对账号、实际有效系统账号三者一致，缺失或不一致拒绝探测并返回脱敏的 `execution_account_mismatch` / `execution_account_unavailable`，不启动工具、不查询模型。执行账号核对失败时连接后输出不含账号值的脱敏本地提示；目录 schedulable 是否纳入执行身份状态留给 #14。
- `list_instances` 只返回属于实际有效系统账号的显式配置实例（实例配置 `system_account` 仅用于过滤，不得覆盖实际执行身份）；`system_account` 不匹配的实例不展示，`binary` 不存在或不可执行时标记 `not_installed`；可执行性按当前有效身份检查执行权限（`faccessat` `AT_EACCESS`），而非只看任一执行位，实际启动失败仍按 `tool_unavailable` 兜底。规范工作目录必须能无损表示为 UTF-8，否则在模型查询前返回 `invalid_directory`；已启动工具进程确认退出或连接失效后清除缓存 adapter，下次显式校验重新启动。
- `check_directory` 核对请求里的环境标识、实例与账号，再用对应工具适配器（OpenCode / Codex / Hermes）的 `validate_directory` 校验规范路径与允许目录（拒绝相对路径、目录越界与符号链接逃逸，保留目录原始字节/尾随空格），之后才启动/复用隔离实例并调用真实 `probe_directory`（OpenCode 核验 `/api/info` 版本/能力与 `/api/model`；Codex 核验 `model/list`；Hermes 核验 ACP `session/new` 模型目录）。返回实际启用的模型、实际声明的 `variants` 与由适配器探测推导出的交互/中断能力（无启用且支持 `tools` 的模型时 `interactions=[]`；工具显式声明不支持中断时 `supports_interrupt=false`；探测失败或能力不可确认时清空缓存并按 `[]` / `false` fail-closed）；缺能力不生成默认或模拟选项。
- 上游错误只投影为安全类别（`invalid_directory`、`instance_not_found`、`account_mismatch`、`not_installed`、`tool_unavailable`、`login_unavailable`、`rate_limited`、`concurrency_limit_exceeded`、`query_failed`），不包含原始响应或凭据；`not_installed` 与 `tool_unavailable` 分开报告。该能力只做目录与模型核对，不创建会话、不发送消息、不列文件。
- 并发与锁分片：移除了连接级目标注册表大锁，每个实例持有独立适配器槽位；`check_directory` 在同步准入阶段建立每实例有界 FIFO 队列（可取消/超时移除，前序请求完成后才轮到后续请求取得实例槽位与执行许可，防止后准入先执行），不同实例并行，最多 4 个同时执行；`list_instances` 不获取任何实例锁、FIFO 队列或执行许可。每连接 `probe_tasks: JoinSet` 在准入前主动回收已完成任务并保持 `len <= 20` 硬上界（超限绝不继续 spawn），`active_requests <= 20` 且全部准入/执行许可可经快照直接断言恢复。目标探测响应经独立的专用有界出站队列（容量 32）发送，与无界 `out_tx` 解耦；完成探测后先释放实例槽位与执行许可再施加有界背压，取消或断线可立即唤醒阻塞发送并回收全部许可。Server 仅在已开始写出的探测上发送新增的可兼容 `target_cancel` 控制帧（`PROTOCOL_VERSION = 1`）；Daemon 校验环境与可选连接代次，取消未开始或已开始的探测，未知或不匹配的取消静默忽略且不关闭连接。旧 Daemon 忽略未知帧。
- 出站 `sink.send` 有有界超时；写入持续阻塞时结束当前连接并清理探测任务与注册表后重连，避免背压长期阻塞心跳。
- `connect` 在断开重连等待期间持续监听 SIGTERM/SIGINT；收到一次退出信号即优雅退出并停止它启动的隔离实例进程。目标探测任务与探测注册表均属于单次 WSS 连接：主循环一旦退出，在任何可能阻塞的清理 `.await`（delegation disconnect / 本地 MCP bridge shutdown）之前立即关闭目标准入、广播取消并中止探测任务，随后才排空任务并并行停止该连接的探测注册表已启动的隔离工具实例；重连使用新注册表并恢复满额配额。活动连接收到 SIGTERM/SIGINT 时优雅退出（退出码 0）并清理已启动的隔离实例。

## Web 直聊与本地 SQLite

单条增量或最终文本最多 512 KiB（UTF-8）。Daemon 还会核对序列化后的消息大小，超过上限时仅将该轮标为 `incomplete(stream_error)`，不向共享连接写入超限帧。

`connect` 除目标选择外处理 Server 的 `chat_submit`、`chat_interaction_reply`、`chat_stop`、`chat_sync_request` 与 `chat_event_ack` 帧（见 [ADR-0016](../../docs/adr/0016-web-direct-chat.md) 与 [ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md)）：
在实例/目录/账号复核后，首次消息通过适配器 `create_session` 创建原生会话；续聊（`allow_create_session=false`）在发送 `chat_ack` 接受前即核对本地会话映射并通过 `adopt_session` 复核上游原生会话存在性与目录/模型绑定（启动轮次前再做二次防 TOCTOU 复核），本地映射缺失或上游 404 同步拒绝 `session_mapping_missing`，目录/模型漂移拒绝 `session_binding_changed`，绝不静默新建上下文。原生会话标识与上游 `inbox_id` 只保存在 Daemon 本地 `chat.sqlite`，不通过协议、Server 或 Web 传输/展示。Daemon 在受限状态目录保存独立 `chat.sqlite`（Unix 用 `create_new` 创建并设为 `0600`，权限设置失败即终止；`PRAGMA user_version = 5`），包含 `chat_sessions`、`chat_requests`（含本地私有 `inbox_id` 与 `references_json`）、`chat_outbound_events`、`chat_event_sequence` 与 `chat_session_buffers` 五张表及预期索引；已有库必须恰好为 `0600`，权限过宽直接拒绝且不自动 chmod；打开已有库前先只读不可变校验版本（拒绝 v4/v3/v2/v1/v0 与未知版本）、对象清单、字段、主键、表定义与状态 CHECK 精确约束及索引唯一性/来源/部分索引属性/键列，拒绝 WAL 与非安全路径并保持原样，错误以独立安全类别报告（`chat_state_*`）。首次请求在产生上游创建副作用前用 `IMMEDIATE` 事务插入 pending 占位取得执行权，同一会话首次映射串行化；同一 `request_id` 重传先查本地记录并核对完整绑定/文本，命中已接受或失败结果时直接回 ack、不重新依赖当前目录/实例可用性，不重复创建会话或发送 prompt；绑定不一致返回 `request_conflict`。等待既有 pending 超时返回 `request_in_progress`，查询既有 pending 失败返回 `request_unverified`；确认后异步执行该轮，页面/浏览器关闭不发取消或中断；适配器只消费真实增量、文本结束、工具、权限与终态，流断开/错误/静默超时无终态时报告 `incomplete`（外层逐事件超时默认 180 秒，测试可注入更短超时），`permission.asked` 只保留等待状态、不自动回复。实例根目录标签使用稳定 FNV-1a 摘要；普通会话创建失败不驱逐共享适配器；适配器按 `adapter_key` 串行启动、不同键并行复用；同一原生会话的活跃轮互斥在 ChatService 层跨适配器维护。依赖 `rusqlite`（MIT、bundled SQLite，与 Server 版本一致）。

Codex 每轮默认最多连续等待 180 秒。每次适配器交付本轮的开始、文本、工具或审批事件后重新计时，整轮可超过 180 秒。工具静默运行、等待审批或长时间思考期间，若一直没有这类事件，仍会超时并标记为 `incomplete`。停止请求有独立期限。超时会关闭本次使用的 Codex 进程，保留持久会话目录供后续核验，不自动重发消息。

### Bot 职责说明（#238、#239）

连接声明 `bot_prompt` 表示 Daemon 能识别和检查独立的职责字段。适配器通过 `AdapterFactory::supports_bot_prompt` 按实例明确启用，目录检查成功才返回支持。内置 OpenCode、Codex 和 Hermes 均已启用。非空职责遇到不支持的实例会在创建上游聊天会话前拒绝。

`ChatService` 为每个新轮次生成一次 `TurnRequest.text`。有职责时传入紧凑 JSON 文本 `{"bot_prompt":"职责说明","user_message":"本轮消息"}`，两项都按原字符串编码。普通直聊和空职责逐字传入用户原文。适配器按该文本发送和核对历史，Hermes 也用它计算恢复摘要。不得再次拼接 `TurnRequest.bot_prompt`。去重命中不会再打开轮次。职责只提供普通上下文，不改变模型、权限、审批或停止行为。

Clowder 聊天记录保留用户原文，不把职责拼进公开事件、诊断或日志。上游工具会在自己的会话中保留输入，OpenCode 和 Hermes 还可能为生成标题将首轮内容另发给模型。模型回答也可能复述输入。不要在职责中填写秘密。详见 [ADR-0027](../../docs/adr/0027-bot-schema-and-owner-scope.md)。

### Hermes 原生记忆试用（#445）

即使关闭记忆，Hermes 仍可能查询模型目录并使用已配置的推理服务。对网络有要求时请单独核对工具出站策略。

仅支持 Linux 上核验过的 Hermes ACP 1.0.0。实例使用可信、可读且不超过 64 MiB 的 Hermes 可执行文件，`args` 为 `["acp"]` 或空数组（独立 ACP 入口），沿用现有的安装目录和回环模型代理配置。系统需要 `/usr/bin/bwrap`、`/usr/bin/test` 和创建私有挂载及 PID 命名空间的权限。缺少这些条件时不提供记忆证明，普通直聊、未选择模式的 Bot 和其他工具沿用原行为。

连接头中的 `bot_memory` 说明 Daemon 能识别记忆绑定。成功的 `check_directory` 还须确认 ACP 的 `agentInfo` 名称和版本、可用模型、启动程序与有效配置摘要，并用空目录实际核验挂载。探测不使用 Bot 的记忆目录。Daemon 启动带绑定的聊天时会再次核对摘要和 ACP 版本，无法确认即拒绝。摘要不证明安装树的完整性，升级工具或改动实例后请重新连接并核验。

Server 按所有者、Bot、配对环境和实例分配不透明标识。Daemon 把模式、标识和证明存入 `chat_sessions.bot_memory` 和 `chat_requests.bot_memory`，重传、续聊、复用适配器及重启恢复都核对原绑定。每个会话独占 `HERMES_HOME`。`src/acp/hermes/memory.rs` 在原生模式下仅将实例根下的 `hermes-memories/<标识>` 映射到该会话的 `memories/`。关闭时不挂载这一目录。两种模式都显式设置 `memory_enabled` 和 `user_profile_enabled` 并固定空的外部 `provider`。切换只影响新会话，不删除旧记录，原有会话可能继续写入。

启动原生模式前先检查已有的 `MEMORY.md` 与 `USER.md`。单份笔记须为本人可读的 UTF-8 文件，最多 2 MiB，已有的同名 `.lock` 文件须可读写。不接受链接或共享硬链接。无法核实时拒绝本次启动，保留原文件。由管理员在停写后核对权限和备份。

这一隔离只约束 Hermes 内置记忆的自动加载和写入。同一系统账号的文件和命令权限仍然有效。工具可访问的工作区、会话历史和模型请求应按原有信任范围管理。停机后记忆目录只保留一份真实数据，冷备时应连同实例根和聊天库一起保留。

### 聊天引用二次核对（#94）

委派补充通过 `chat_submit.delegation_generation` 标明本次连接代次。Daemon 重启后按本地绑定复用原生会话，OpenCode 在受理和执行前重新核对原生绑定与模型目录。原变体消失时返回 `tool_unavailable`，不会发送提示词。旧 Server 不发送标记，此时仍按已有进程内映射或空变体识别委派，显式变体跨重启核对需要双端升级。直聊不根据请求 ID 推断来源，见 [ADR-0034](../../docs/adr/0034-delegation-supplement-source.md)。

`connect` 的 Upgrade 请求头声明 `X-Clowder-Daemon-Capabilities: delegation_interactions, chat_references, bot_prompt, delegation_supplement, bot_memory`，旧 Server 忽略未知头，旧 Daemon 缺头时 Server 视为不支持。Daemon 在 `chat_submit` 收到非空 `references` 时，只对已有本地会话且非首建会话执行二次核对：先按 `find_request`/`respond_existing` 命中持久化请求并返回原结果（不去重算摘要），再核对 `account` 非空不透明格式与其余六维绑定（`session_id`/`environment_id`/`instance_id`、`system_account == paired_system_account == actual_account`、`connection_generation == outbound.server_generation`（缺失 fail-closed）、`root == submit.directory == local_session.directory`），并按规范化顺序串行读取完整文本/Git diff 与提交的完整 SHA-256 摘要比对（总预算有界，首错中止）。核对引擎复用 FileService/GitService 的固定根 FD、安全读取与受限 Git 原语（`git_binary` 可测试注入），不持有 `Arc<ChatService>`、不形成循环；只门禁/审计/去重绑定，不改写 `TurnRequest.text`、不把路径或内容拼入 prompt。失败只映射到既有 `ChatAck.error` 白名单（`invalid_request`/`request_conflict`/`query_failed`/`tool_unavailable`），绝不映射为 `session_binding_changed` 或 `session_mapping_missing`。Daemon 本地 schema 自 v4 起在 `chat_requests` 在 `text` 后固定增加 `references_json TEXT NOT NULL CHECK (length(references_json) <= 32768)`，无 DEFAULT，旧 v3 与未知版本原样拒绝。SQLite `length()` 按 Unicode 字符计数的冻结 DDL 不改，应用层 `canonical_chat_references`/`parse_chat_references_json` 仍按 UTF-8 字节 ≤ 32 KiB fail-closed 拦截。`ReferenceVerificationEngine` 接入全局/单会话有界并发 permit（上限不超过 File/Git 全局/单会话配额，permit 移入 `spawn_blocking` 闭包直到线程退出，超限返回 `query_failed`），使用 `CancelOnDrop` 在 future 取消时终止阻塞读取/Git 子进程，并把内部 Git deadline 截断为 `remaining_budget.min(git_timeout)`。详见 [ADR-0028](../../docs/adr/0028-chat-references-wire-and-schema.md)。

### 断线保活与有界事件缓冲

`ChatService` 在 `connect` 进程内跨 WSS 重连复用。submit、interaction、stop 和真正的上游轮次都由服务级任务表托管；WSS 断开只卸载当前出站通道，不会中止建会 pending→accepted 收敛或已 claimed 的交互操作，也不会 drop `ActiveTurn`、中断 SSE、调用 `/interrupt` 或停止该适配器子进程。新连接挂载后，后续实时事件自动切换到新通道；关闭回调带本地代次，旧连接的迟到回调不能卸载新通道，managed 卸载窗口也不会重挂旧直调通道。SIGTERM/SIGINT、撤销、被替换、认证、协议或证书等致命退出统一调用 `shutdown`，中止并等待服务任务、清空 active/pending 和适配器，确保子进程退出；瞬态重连不调用。目标探测不属于该保活范围，仍随原连接取消。

每条 Daemon 聊天事件先以白名单 `ChatEventData` JSON 写入 `chat_outbound_events`，再尝试实时发送。`daemon_seq` 由 `chat_event_sequence` 的持久高水位分配，`event_id` 为稳定的 `request_id:daemon_seq`；淘汰和 ACK 清理最大行后也不会复用。生产出站聊天队列最多 256 条，socket 写入仍有 3 秒期限；无连接、队列满、receiver 关闭或写失败不会丢弃 SQLite 中的未确认事件，也不会因此取消执行。默认全部未清理缓冲最多 2048 条、8 MiB；空间不足时按序号淘汰最旧事件并将会话 `truncated`/`needs_review` 置为 sticky 标记，单条无法装入时拒绝该条并结束本轮。任何事件的编码/线缆超限（不仅是 Delta/Text）都改为 `incomplete(stream_error)`，原文不落盘并标记截断/需核对；SQLite 失败不误用该降级。只有未来明确的 Server ACK 才可调用确认窗口清理；入队或 socket 写完不算 ACK。

断连期间遇到新的权限或表单仍先登记 pending 并保存白名单等待事件，绝不自动批准、拒绝、回答或取消；重连后通过 `chat_sync_request` / `chat_sync_batch` / `chat_sync_done` / `chat_event_ack` 协议有序补发未确认事件（经同一 FIFO 聊天出站通道与 `syncing` 屏障防实时事件抢跑乱序），上报仍在内存挂起的 `active_interactions` 以及复用正常目标探测（`TargetRegistry::check_directory`）得到的真实实例能力缓存（未探测或探测失效时一律按空能力与 `supports_interrupt: false` fail-closed），供 Server 重绑当前连接代次并刷新能力。Daemon 独立记录当前 Server 连接代次（来自 `daemon_ready.connection_generation` 或当次同步请求，并与本地出站卸载代次解耦），仅接受匹配当前 Server 连接代次且不跨本地乱序缺口的 `chat_event_ack` 清理已确认缓冲，缺失或旧代次迟到 ACK 一律忽略。当缓冲发生截断或 Daemon 重启导致无法通过增量补发确认活跃轮次结果时，Daemon 在本地基于持久化的 `inbox_id` 调用 OpenCode 适配器 `adopt_session` + `recover_turn` 做保守历史段核对（遵循 ADR-0014：重叠、无 idle 或超页均判 `Incomplete`）；确认终态时只补发白名单 `Tool`/`Text`/`Terminal` 事件，仍无法确认时上报安全 `needs_verification` 状态，绝不自动重发 prompt 或伪造成功。上游原始 SSE、metadata、错误响应体/响应头、凭据、原生会话标识、`inbox_id` 与登录配置绝不进入事件缓冲或跨进程同步帧。完整约束见 [ADR-0019](../../docs/adr/0019-daemon-disconnect-buffer.md) 与 [ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md)。

### 委派子任务执行（#104，ADR-0006）

`connect` 在每一条 Daemon WSS 连接上创建独立的 `DelegationService` 与有界 delegation 出站队列（不复用 `chat_outbox` 或无界队列），处理 Server 的 `delegation_submit` 并回传 `delegation_submit_ack` / `delegation_event`。第一段在不超过 3,149,824 B 的帧内严格拒绝未知字段、未知枚举、畸形 JSON、二进制帧、非法 references 结构及其他结构/字段/超限失败，保持连接存活且零 ACK/零事件/零 SQLite/adapter/outbox 副作用；整帧 >3,149,824 B 由传输层按 #100 冻结上限关闭并重连，不按“连接存活忽略帧”处理；仅结构合法的 submit 进入第二段，按白名单错误码返回失败 ACK（`ok=false`、`interactions=[]`、`supports_interrupt=false`、`supports_delegation=false`），覆盖 environment/account、Server `connection_generation`（缺失 fail-closed 且不清理 outbox）、本地目标/规范目录、能力交集、`allow_create_session` 本地映射、幂等指纹（`request_key_conflict`）、单连接活跃 child 上限 4（`limit_exceeded`）与内部故障（`query_failed`）。`supports_delegation` 独立于 `TargetCapabilityProjection`：OpenCode 仅在真实 probe 成功、非空有效模型目录且 `supports_interrupt=true` 时发布，Codex 仅在确认 probe 后发布，Hermes 在 #102 合入前恒为 false；成功 ACK 只在 `create_session`/`adopt_session`、`effective_for_session_current` 复核与 `finish_delegation_child_accepted` 均成功后发出一次。非空 `references` 由 Server 核对父状态，目标 Daemon 只做结构/规范化校验并把规范 JSON 作为不透明父绑定元数据保存，不调用普通 chat 的引用核对路径。

OpenCode 委派保留模型目录的原始变体值。没有可选变体时，委派报文、幂等指纹和本地会话绑定中的 `variant` 均为空字符串。适配器在新建和接续会话时，按提供方和目录中的模型 `id` 精确匹配，不使用 `modelID` 别名。无可选变体的模型只在 OpenCode 原生会话中使用 `default`，不传思考强度。显式变体（含 `default`）必须在目录中列出，按原值执行。原生会话响应后再次核对目录，目录不可用、目标已变化或原生变体格式异常均不发送提示词。下一轮补充只能延续原有绑定，不能用空变体新建直聊会话。

Rust 调用方仍可用原来的三个公开字段构造 `ModelSelection`。直接调用 OpenCode 的模型发现或会话创建接口时必须指定非空变体。只有 Daemon 核实来源后才通过 `AgentAdapter` 的委派方法传入内部构造的会话请求。原有适配器可沿用创建和接续方法的默认转发。

同一 Daemon 进程记住已执行的委派子会话，补充时再次核对目录。重启后，空变体仍可由已保存的会话绑定识别。显式变体的普通 `chat_submit` 没有委派来源字段，本地保存的会话也不记录来源，此时沿用直聊续聊规则，不根据用户可填写的请求 ID 判断来源。

child 执行复用 `ChatService` 的四个 child-only seam，不产生任何 `chat_ack` / `chat_event`；接受前先登记可取消 pending placeholder，再发 ACK 与 `Status(running)`，`run_delegation_child_turn` 采用同一登记并异步 `open_turn`，汇总安全的 `Progress` / `ResultSummary`，最终只发一个 `Terminal(succeeded|failed|incomplete)`；权限或提问到达时绝不自动答复。未协商手动待办或不支持该类型时中断首轮。OpenCode（`LongLivedShared`）只做单会话 `interrupt` 并有界丢弃 `AdapterTurn`、不关闭共享进程，Codex（`PerSession`）摘除 child adapter 后 `shutdown` 并清理隔离目录。单 child 最多保留 512 行未确认事件（预留 Terminal 槽），event payload ≤16,896 B、progress ≤2,048 B、result summary ≤16,384 B；超限立即发紧凑 `Terminal(incomplete, limit_exceeded)` 并清理 child，`buffer_truncated` 仅作本地诊断，被拒绝或超限事件不消耗 `daemon_seq`。`delegation_event_ack` 只按完整六元组精确删除单行（重复、迟到、跨 child/代次 ACK 均 no-op）；duplicate submit 的有界 active/terminal 窗口重放原 ACK 且不重执行，窗口外、清理后或重启后确定性返回 `request_key_conflict`。断线立即丢弃 delegation sender、outbox 与未确认行，不持久化、不重发 submit/event。未协商首轮回执时，合法 `delegation_sync_request` 走保守恢复分支：请求 chunk 在连接读循环串行校验并累积 `0..final` 完整单轮（同连接仅一轮、不可复用，乱序/重复/超限 chunk、第二轮或过期上下文零响应且作废）；仅在收齐 final 后发送一次 `delegation_sync_done`，对每个 expected cursor 报告 `needs_verification`，reason 只使用 wire 六枚举（`daemon_restarted`/`buffer_truncated`/`history_incomplete`/`session_mapping_missing`/`session_binding_changed`/`snapshot_unavailable`），其中 `child_confirmed`/`supports_delegation` 只来自本地可证明的 request/session 映射事实，绝不信任 Server 回传的 cursor 标记；不发送 `delegation_sync_batch`、`authoritative_state`、result summary 或伪造 daemon seq/事件历史，也不把 `target_disconnected`/`server_restarted`/`result_delivery_unconfirmed` 等 Server DB 内部原因写进 done。未知或畸形 request 仍零响应零副作用；空 expected 不发空 done。delegation cursor 不影响 `daemon_ready.sync_required`（仅普通聊天 `sync_cursors` 决定）。cancel/ack 帧仍不消费/发射（取消由 #114 接管）。详见 [ADR-0006](../../docs/adr/0006-delegation-interfaces.md)。

协商 `delegation_receipt_v1` 后，完整的同步轮次可按原委派、子会话和子请求核对本机首轮回执。Daemon 在内存中最多保留 32 条已核实的原生终态，十分钟内可查。仅在原会话映射仍能确认时返回 `synced` 与原终态及可用的安全摘要。中断请求、断线、重启和缺少回执都不能证明已中止。不会重发首轮、重放事件或赋予新的操作权限。

Server 提交时选择 `manual_interactions` 且目标支持对应交互时，按委派事件顺序发送权限请求或提问，复用已有的待办答复与回执。核对会话绑定后再查原生请求全文及状态，写入前最后核对首轮是否仍有效、实例能力和取消状态。发送后回执无法确认时，保留待核对状态。首轮权限请求仅支持拒绝，表单可回答或取消。断线不重发、不代答。

### 提问与审批交互

成功的 `check_directory` 响应与 `chat_ack` 不再使用硬编码默认值，而是统一上报由 `OpenCodeAdapter::probe_directory` 基于实时 `/api/info` 与 `/api/model` 探测推导并写入共享缓存的 `interactions`（存在启用且支持 `tools` 的模型且上游允许时为 `permission`/`question`，否则为 `[]`）与 `supports_interrupt`（由 `/api/info` 探测确认，见下文与 [ADR-0018](../../docs/adr/0018-stop-status.md)）；未探测、探测失败或能力不可确认时一律 fail-closed 上报 `[]` 与 `false`。旧 Server/Daemon 缺省这些可选字段时保持协议 v1 兼容并 fail-closed。`permission.asked` 上报真实动作、原始资源、按会话规范目录解析的路径/越界标记、说明、工作目录和固定 once/reject；`form.created` 上报有界字段与选项，不转发上游 metadata、原生会话 ID 或原始错误体。资源最多 64 个、字段最多 32 个、单字段选项最多 64 个，单串最多 8 KiB、事件文本最多 32 KiB；未知表单类型仅标 unsupported，不自动回答。

Daemon 按 `(session_id, request_id)` 登记活跃请求，按 `(session_id, request_id, kind, item_id)` 保存服务期内存 pending 权限/表单（跨 WSS 重连保留）；收到事件先登记再上报，上游结算、终态、断流和超时统一清理。收到 Server 的 `chat_interaction_reply` 后，以独立每原生会话交互锁串行复核 Server 预期账号、本地配对账号、实际有效 UID、环境、活跃请求、本地 pending 和原生映射，再用适配器 `get_permission`/`get_form` 核对上游精确 ID 与 pending 状态，最后才调用 reply/cancel 并返回完整绑定的 `chat_interaction_ack`。权限只发送 once/reject，从不发送 always；提问只发送经必填、字段、选项、custom 和类型校验的回答或显式取消。未知交互、错会话、旧请求、错误环境/账号、绑定漂移和上游 404/409/410 都安全拒绝，不产生自动决定；拒绝 message 和自由文本回答不写日志。详见 [ADR-0017](../../docs/adr/0017-interaction-approval.md)。

### 主动停止与五态终态

Daemon 处理 Server 的 `chat_stop`（见 [ADR-0018](../../docs/adr/0018-stop-status.md)）：在启动/解析适配器前先登记活跃请求，并通过内部 readiness 通道在适配器解析失败、`adopt_session` 核对失败或 `open_turn` 调用失败时发布不可中断的 readiness 结果，仅在 `adopt_session` 核对通过且 `open_turn` 成功后发布可中断能力（避免排队停止先于 prompt 到达上游而误得 `not_active`），冷启动窗口内的停止请求等待结果而不会误报 `not_active`；随后按 `request_id + session_id` 查活跃请求，并核对协议白名单、环境、Server 预期账号、本地配对账号、实际有效 UID、当前活跃轮次和当前代次能力缓存。能力未知或明确不支持中断时返回 `failed`，不调用适配器；能力确认后才允许调用真实 `interrupt`（`POST /api/session/{native}/interrupt`）。`interrupted:true` 只返回 `accepted` 并清理该请求本地 pending 审批/提问，绝不自行伪造 `terminal(interrupted)`；只有上游 `session.execution.interrupted`（白名单原因 `user`/`shutdown`/`superseded`/`inactivity`）到达才上报终态。重复停止按活跃轮次幂等，`interrupted:false` 返回 `not_active`，上游错误只归为安全 `conflict`/`failed` 且不泄漏错误体；停止后自然完成先到仍以单一终态 `succeeded` 收敛，不会被迟到的中断覆盖。429/`RateLimited` 映射为 `terminal(failed, error=rate_limited)`，明确的额度/计费错误类别映射为 `quota_exhausted`，不重试、不创建新会话、不切换账号或模型。

### 安全工作区文件树与只读文件读取

`connect` 通过 `FileService`（`src/files.rs`，详见 [ADR-0022](../../docs/adr/0022-safe-workspace-file-access.md)）处理 Server 的 `file_request`（`tree`/`read`）：

- **双端绑定校验且不启动 Agent**：接触文件系统前先校验 Linux 平台（非 Linux 返回 `unsupported_platform` fail-closed）、环境标识、三方系统账号（Server `expected_system_account` / 本地配对账号 / 实际有效 UID）、`expected_generation` 与当前连接 `daemon_ready.connection_generation` 一致、实例配置存在且账号匹配，以及本地 `chat.sqlite` 的持久化 `chat_sessions` 记录（`environment_id`/`instance_id`/`directory == root`，不读取 `native_session_id`，绝不触碰或启动任何 Agent 适配器进程）。
- **Linux Descriptor-Relative FD 与防 TOCTOU**：`FileService` 启动时即把每个实例的 `allowed_directories` 从 `/` 逐段以 `fstatat(AT_SYMLINK_NOFOLLOW)` + `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` + `fstat` 固定为 `PinnedAllowedRoot`（持有 `allow_fd` 与 `(st_dev, st_ino)`）；每次请求先核验该 allow-root 路径在磁盘上仍指向同一 `(st_dev, st_ino)`（防祖先非符号链接真实目录替换），再**严格相对 `allow_fd`** 逐段打开工作区 `root_fd`。文件读取逐段打开子目录并对目标文件先 `fstatat(AT_SYMLINK_NOFOLLOW)` 再以 `openat(..., O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` 打开并立即对**同一 FD**执行 `fstat` 确认 `S_ISREG`（所有读取结果 `size_bytes` 统一取该 `fstat` 大小）后仅从该 FD 读取，FIFO/socket/设备/目录/符号链接均不阻塞直接拒绝。目录遍历在同一打开目录 FD 上执行 `fdopendir` + `readdir` + `fstatat(AT_SYMLINK_NOFOLLOW)`，常规文件实测可读性（`000` 标 `readable: false, error: "permission_denied"`），非 `ENOENT` 的 `fstatat` 错误绝不静默丢弃且含不可读子目录的树恒标 `complete: false`。
- **重复或并发查看文件树**：工作区与允许目录相同时，每次读取根目录都相对已固定的工作区目录描述符打开 `.`，各次读取的位置互相独立。重新打开文件面板仍能看到目录中的文件。
- **`.git`、非 UTF-8、超时取消与生命周期并发上限**：任何含 `.git` 组件的请求返回 `git_path_forbidden`，目录树完全隐藏 `.git`；非 UTF-8 文件名与内容返回稳定 `invalid_utf8` 状态（绝不做 lossy 解码）；含 NUL 字节文件归 `binary`。硬上限为深度 8、节点 1000、单文件 512 KiB（超限返回截断前缀且无 `digest`）、完整 UTF-8 文本计算 SHA-256（复用工作区既有 `sha2`）、序列化响应不超过 `DAEMON_WS_MAX_MESSAGE_BYTES`（超限返回紧凑 `response_too_large`）、单请求 5 秒、单会话最多 4 并发且全进程最多 16 个活动阻塞工作槽；工作 permit 移入阻塞闭包直至线程真正退出才释放，超时置位协作取消标志并立即返回 `timeout` 而不提前释放活动槽位。

直接调用 Rust 文件原语时，在初始化时用 `PinnedAllowedRoot::open` 固定每个允许目录，跨请求复用同一组句柄。原有的 `safe_read_file` 和 `safe_list_tree` 已移除，调用方需改用 `safe_read_file_pinned` 和 `safe_list_tree_pinned`，传入句柄切片和请求的取消标志。每次请求都重新固定路径会把替换后的目录当作已授权目录。

### 安全只读 Git status/diff 与 worktree 元数据

`connect` 通过 `GitService`（`src/git.rs`，详见 [ADR-0023](../../docs/adr/0023-safe-readonly-git-access.md)）处理 Server 的 `git_request`（`git_status`/`git_diff`）：

- **双端绑定校验、固定元数据根与 worktree 双向核验**：复用 Linux fail-closed 平台检查、环境/三方系统账号/`daemon_ready.connection_generation` 与本地 `chat.sqlite` 绑定核验（绝不启动 Agent 进程）。仅检查绑定工作区根自身的 `.git`（`O_NOFOLLOW`，禁止父目录自动发现与跨挂载 `st_dev`）；允许的 Git 元数据根为 `allowed_directories ∪ allowed_git_metadata_roots`（各自固定为 `PinnedAllowedRoot` FD，`allowed_git_metadata_roots` 不扩大 `FileService` 文件读取边界）。linked worktree `.git` 文件须同时满足 `gitdir` 与 `commondir` 落在允许元数据根内无符号链接、`gitdir` 严格位于 `commondir/worktrees/<name>`（inode 核验）且 `gitdir/gitdir` 严格回指 `workspace/.git`，拒绝 `objects/info/alternates`/`http-alternates` 与符号链接元数据文件。
- **执行前配置扫描、每请求私有全叶子快照 Shadow `GIT_DIR` 与防 TOCTOU**：启动任何 `git` 前以 `O_NOFOLLOW` + `st_nlink == 1` FD 读取并静态扫描 `.git/config`、`commondir/config` 与 `config.worktree`（单文件上限 256 KiB），fail-closed 拒绝 `include.*`、`includeIf.*`、`filter.*`、`core.fsmonitor`、`core.hooksPath`、`core.pager`、`core.sshCommand`、`core.attributesFile`、`core.excludesFile`、`core.worktree`、`diff.external`、`diff.*.textconv`、`credential.*` 等危险键（返回 `git_config_forbidden`）。验证后每请求原子创建私有 `0700` shadow `GIT_DIR`：写入 `0400` 白名单合成 `config`、空只读 `0500` `objects/info/` 与 `hooks/`，并将 `HEAD`、`index`、`packed-refs`、可选 `info/exclude`、`refs/**`、`reftable/**`、`objects/pack/*`、`objects/00..ff/*` 全部经 `O_NOFOLLOW` + 同 `st_dev` + **`st_nlink == 1`** 校验（拒绝指向允许根外的源硬链接，返回 `git_metadata_outside_root`；采用硬链接的本地 `git clone` 需加 `--no-hardlinks` 或 `git repack -a -d`）后以写时复制 `FICLONE`（不支持则有界流式复制，绝不用硬链接或符号链接，且 `futimens` 保留原始 `mtime`）私有快照到 shadow（总上限 256 MiB / 20,000 文件，精确计入合成 `config`/`HEAD`/`commondir`/`info/exclude` 等全部文件，ref 深度 32，受 5 秒超时与取消约束）；shadow 内零符号链接、零指向原仓库的 `/proc/self/fd` 目录链接，且不设 `GIT_COMMON_DIR`。该私有快照防御经仓库/工作区可变路径发起的并发替换、符号链接/硬链接逃逸与短暂注入 TOCTOU 以及跨 UID 访问，但不防御同一有效 UID 进程直接篡改 Daemon 自身私有临时目录或 `/proc/<pid>`（同 UID 隔离属系统账号/容器边界）。同时保留执行前/后 `reverify_before_exec` 复核。子进程清空环境并仅注入白名单只读变量，`pre_exec` 通过经 `F_DUPFD_CLOEXEC` 分配在 FD `>= 3` 的 `ws_child_fd`（兼容关闭标准输入/输出/错误 FD 的运行环境）与单一继承的 `shadow_fd` 锚定 `--git-dir=/proc/self/fd/<shadow_fd>` 与 `--work-tree=.`（由 Daemon 固定子进程的初始工作目录），固定传入 `--no-optional-locks`、`--no-pager`、`-c core.fsmonitor=false`、`-c core.hooksPath=/dev/null`、`-c include.path=/dev/null`、`-c submodule.recurse=false`、`-c status.submoduleSummary=false`、`-c diff.ignoreSubmodules=dirty`、`--no-ext-diff`、`--no-textconv` 及 `--` 后的字面 pathspec，不产生任何锁写入。
- **工作区一致性**。Linux 上每次请求使用一个独立的 inotify 队列，监视工作区目录及其上级目录本身。需要系统支持 inotify、允许监视这些目录并有可用的监视配额。无法建立或核实监视时，请求失败。检测到目录移动或监视失效时，放弃本次结果，包括已截断的差异。工作区稳定后可重新请求。此检查依赖本机文件系统事件，不保证感知远端文件系统变更，也不为 Git 子进程提供文件系统沙箱。
- **进程组强杀、输出上限与脱敏**：子进程独立成组（`setpgid(0, 0)`），超时（5 秒）、取消或 diff stdout 超过 512 KiB + 1 时立即 `kill(-pgid, SIGKILL)` 并回收整个进程组，permit 直至回收完成后释放；状态最多返回 1000 条（超限 `max_entries`）、diff 截断无 `digest`（`max_bytes`）、二进制与非 UTF-8 明确分类且不做 lossy 解码、stderr 仅映射为白名单错误码绝不外泄原文。

## 命令与退出码

```bash
cargo run --locked -p clowder-daemon -- --help
cargo run --locked -p clowder-daemon -- --version
cargo run --locked -p clowder-daemon -- migrate-db --help
cargo run --locked -p clowder-daemon -- pair --help
cargo run --locked -p clowder-daemon -- connect --help
```

无参数和 `--help` 显示帮助并返回 0；`--version` 输出 `clowder-daemon <版本> (protocol <协议版本>)`；未知、多余或缺少必填选项返回 2，错误写入标准错误且不回显输入；配对/连接运行时失败返回 1。邀请不接受命令行参数。

## 检查与测试

```bash
just check apps/daemon
cargo test --locked -p clowder-daemon
```

集成测试启动真实的 `clowder-daemon` 子进程和带临时 TLS 证书的测试服务，覆盖错误 CA/主机名（HTTPS 与 WSS 两条栈）、认领凭证隔离与失败路径、等待批准、拒绝/过期、默认受限状态目录与文件权限、既有不安全目录/符号链接拒绝且不改权限、两进程并发配对只发布一个身份、秘密不出现在输出和请求 URL、正常 pong、静默断网重连、普通断线重连、真实 401/错误 CA/错误主机名请求计数、撤销停止以及无效/权限过宽身份文件拒绝。

## Adapter Seam 与进程生命周期

### Delegation 取消传播（#114）

- **两段式严格校验与有界并发**：第一段（`parse_delegation_inbound_text`）对 `delegation_cancel` 执行 `#[serde(deny_unknown_fields)]` 与协议校验，拒绝 `current_turn`、`tree_node`、未知字段及零代次并折叠为 `Ignore`（连接存活、0 ACK、0 副作用）。第二段使用 `MAX_IN_FLIGHT_CANCEL_TASKS = 32` 信号量非阻塞调度（满载立即回发 `Rejected("limit_exceeded")`），严格校验环境、执行账号、连接代次与 child 绑定，并在 `disconnect`/`shutdown` 时广播取消信号并中止未完成任务，断线后零重放。
- **同/异 `cancel_id` 并发与 6 项不变量**：`ChatService.active_requests` 采用 `Arc<std::sync::Mutex<...>>`（无跨 `.await` 持锁）。child 在 ACK/Status(running) 前先登记 pending `(child_session_id, child_request_id)`，`run_delegation_child_turn` 采用该登记，与普通 `chat_stop` 共享同一冷启动 readiness 通道、取消门控和 `stop_forwarded` 门控——无论相同 `cancel_id` 重放还是不同 `cancel_id` 并发取消（含混合 `chat_stop` 与 `delegation_cancel`），底层 `adapter.interrupt` 最多真实调用 1 次并按各自 `cancel_id` 回发 `Cancelling`（绝不抢跑伪造 `Cancelled`）。`ActiveRequestCleanupGuard::Drop` 在正常返回、适配器/开轮失败、取消、panic unwinding 与 runtime shutdown 路径均 100% 同步发布 `Some(None)` 并同步清除 key（零残留），`TurnStatus::Interrupted` 严格单次发射权威 `DelegationEventData::Terminal { state: Cancelled }`；普通非委派 `handle_stop` 行为零改动。

`src/adapter.rs`（由 `src/lib.rs` 导出，详见 [ADR-0024](../../docs/adr/0024-daemon-adapter-seam-and-process-lifecycle.md)）为 `TargetRegistry` 与 `ChatService` 提供可替换的统一适配器接缝：

- **工厂与适配器契约**：`AdapterRegistry` 按稳定工具 ID 维护 `AdapterFactory`（内置注册 `OpenCodeAdapterFactory`、`CodexStubFactory`、`HermesStubFactory`；后两者为历史命名但实际启动真实 Codex/Hermes 生产适配器）。`TargetRegistry` 与 `ChatService` 只消费 `AdapterRegistry`、`AgentAdapter` 与 `AdapterTurn`，不再直接构造或持有 `OpenCodeAdapter`。
- **进程策略下沉与生命周期隔离**：`AdapterFactory::process_policy()` 声明 `LongLivedShared`、`PerSession` 或 `PerTurn` 复用策略；`TargetRegistry` 归属单次 WSS 连接并在断线时仅清理探测子进程，`ChatService` 跨重连常驻且绝不因重连误杀活跃轮次，仅在致命退出/信号时通过 `ChatService::shutdown()` 对所有适配器执行有界异步停机。
- **有界 Stdio 子进程管理（`BoundedStdioProcess`）与 Codex 生命周期**：
  - **受控写入与发送交付**：Unix 启动时以 `setpgid(0, 0)` 隔离进程组，固定 4 KiB 后台线程排空并丢弃 `stderr`（绝不进入日志、错误或事件；共享 stderr 排空入口创建失败快速失败，不静默继续启动 OpenCode）。进程对象独占 `stdin`，通过 `write_stdin`（Unix `O_NONBLOCK` + 默认 5s 有界超时；写者排队与每轮系统调用受同一绝对 deadline 和取消状态约束，超时/取消/错误后 fail-closed 关闭共享 `stdin` 防止半帧污染；非 Unix 保持阻塞 `write_all` 并仅在入口与写后复查状态）与 `close_stdin` 写入，内部拆分独立的 `stdin`/`lifecycle` 锁并用 `O_CLOEXEC | O_NONBLOCK` 自唤醒管道抢占阻塞写（不向子进程泄漏 FD）。Codex 客户端和 `InteractionRegistry` 审批直连响应共享发送许可与发送上下文，最终单次非阻塞 `write` 与取消/关闭通过提交锁确定先后（等待管道可写不持提交锁，提交锁内复查绝对 deadline）；异步 `spawn_blocking` 发送通过一次性交付通道在提交确认成功后才移交 `(SendControl, frame)`，提交失败（含 worker 创建 panic）立即断开通道并释放原始帧与 transport 强引用，未运行闭包只留失效接收端，不触发迟到写入，仅取消未获许可排队发送不关闭共享许可。
  - **公开入口的恢复保证**。共享进程和 `StdioTransport::spawn` 在启动子进程前建立两个常驻孤儿回收线程。`CodexAdapter::launch` 和 `with_transport` 在接管会话目录前建立独立的 `clw-recovery` 线程。建立失败时返回 `StartFailed`。两个孤儿线程每次各领取一个任务，释放列表锁后才执行回收，并在没有 `clw-recovery` 时调度停止槽。一个任务卡在 `wait` 时，另一个线程仍可推进其他任务。异步重试租约按代次释放，取消和 runtime 退出后可重新申请。
  - **自定义 transport**。建议使用 `CodexClient::try_new`。它先确认调用方进入了 Tokio runtime，且独立恢复线程或孤儿回收线程可用。条件不满足时原样交还 transport，由调用方决定何时重试或停止。兼容入口 `CodexClient::new` 在同样情况下拒绝连接，在调用线程同步执行 `stop_blocking()` 并返回已关闭的 client。使用此入口的自定义 transport 必须在该方法返回前完成有界停止和回收，包装进程的 transport 还应转发 `identity_lost()`。
  - **身份丢失**。共享进程、版本检查和启动回滚遇到 `ECHILD` 时，在 Linux 上核对 `/proc/<pid>/stat` 的父进程和启动时刻。确认身份丢失后进入 `IdentityLost` 终态，不再向旧 PID 或 PGID 发信号，也不再重试停止。此时保留会话目录，只释放匹配当前代次的所有权记录及任务引用。只有确认自行回收才发布 `stopped` 和 `shutdown_done` 并按目录策略执行删除。
  - **有界停止和清理**。优雅关闭依次执行 EOF、进程组 SIGTERM、进程组 SIGKILL 和回收。关闭、取消和 Drop 立即发布停止状态，首次关闭与后备调度共用同一 `StopSlot`，迟到的任务不会重复执行。清理请求绑定确切的尝试代次。专用线程创建失败时，Tokio blocking 回退最多等待 650 毫秒，进程操作交给最多两个独立的 `clw-reap` 线程，涵盖版本检查、原始 stdio、强制停止和自定义 transport。超时后交回驱动资格，已领取任务保留所有权，未领取任务由恢复线程续办。此预算限制调用方等待时间，内核回收本身可能更久。异步 shutdown 从入口算起最多等 3 秒启动清理，已启动时最多等到第 5 秒，确认回收后为目录清理另留 500 毫秒。在 Tokio 运行时内，`finish` 提交后台清理后直接返回。运行时外的同步调用最多等待 3 秒。
  - **可取消有界环境准备与目录所有权代次**：`CodexAdapter::launch`/`with_transport` 的环境准备（含全局所有权锁与文件系统操作）通过异步信号量限制并发 `clw-prepare` 线程数（上限 4），取消等待不堆积 OS 线程，且在获取全局所有权锁后、执行目录变更及发布新 generation 前复查取消状态，已取消的迟到准备不得覆盖新启动代次或破坏新建目录的回滚责任；准备已产环境后取消则由准备线程或 `Drop` 交独立回滚执行者处理。确定性 Chat 持久目录按进程内启动所有权代次协调（仅代次匹配且删除成功后释放记录），版本检查阶段同样具备进程组清理、可取消 `poll` 读取与可重试回滚所有者。
  - **探测写入**使用 250 毫秒总预算，包含有界队列等待和管道写入。取消与首次写入尝试串行，未尝试的探测可以复用进程，部分写入或阻塞失败则淘汰连接。聊天写入沿用请求和轮次期限，允许慢读者超过探测预算。
- **探测和聊天停机**：Codex 和 Hermes 启动前先预留后台清理线程，预留失败直接拒绝启动。取消后由预留线程完成适配器停机与隔离目录清理，探测清理期间仍占用实例和全局执行许可。Codex `--version` 的 5 秒期限包含排队时间，全进程最多保留 32 个已提交的版本任务，按时读到 EOF 且退出成功才接受输出。回收组长前清理受管进程组，独立会话持有 stdout 不会阻塞读取线程退出。Codex 非探测的临时轮次采用 1.5 秒 SIGTERM 宽限期。确认进程已退出后，先把临时目录移到同一受控根目录下的 `.clowder-retired-*` 路径，再回收 PID。只有确认自行回收后才删除内容。若此时丢失进程身份，在原路径未被接管时尝试恢复原名，否则保留移出的目录。持久会话保留原有历史。Chat 加载会话和打开轮次共享期限，反向应答和取消通知也受写入期限约束。Codex 请求取请求期限与剩余轮次期限中较早的一个。Hermes 打开轮次时取消会清理独立 gateway 和隔离 home，原会话可以重新加载。Linux 下，即使同时启动的子进程短暂继承了回环代理的监听描述符，代理停机后也不再接受连接。
- **不透明 `NativeTurnHandle` 与逐轮选项**：`AdapterTurn::turn_handle()` 返回脱敏 `NativeTurnHandle`，复用于本地 `chat.sqlite` v3 `chat_requests.inbox_id` 列（无迁移、不入公共协议），并在能力明确支持时于 `chat_stop` 与历史恢复时原样传给 `AgentAdapter::interrupt` / `recover_turn`；恢复前若当前代次没有实例能力缓存，会先用活体 `probe_directory` 确认能力，只在探测成功时写入该代次，随后仍要求实例与会话能力确认且 `adopt_session` 返回能力，失败时进入 `NeedsVerification`。`ChatTurnOptions` / `TurnRequest` / `AdapterLaunchOptions` 透传逐轮 `model`、`effort`、`config_options` 与不透明 `McpInjection` 槽（`Debug` 脱敏），OpenCode 对不支持的逐轮 model、effort、config_options 明确拒绝。
- **显式能力矩阵与按代次清空缓存**：`AdapterCapabilities` 明确声明 `interactions`、`supports_interrupt`、`supports_permission_reject_message`、`supports_history_replay`、`supports_steer`（默认 `false`，本阶段不实现外部 steer 协议）、`supports_tool_injection`、`supports_config_options` 与 `config_options`。`CapabilitiesCache` 按 `(connection_generation, instance_id)` 与 `(connection_generation, instance_id, session_id)` 缓存，会话级能力只在实例能力已确认后保守收窄实例能力，已确认空 `config_options` 不继承实例列表；切换连接代次、断连、未知/未探测或探测失败立即清空并 fail-closed。

## OpenCode v2 适配器

`src/opencode.rs`（由 `src/lib.rs` 导出）通过 `OpenCodeAdapterFactory` 接入上述 Adapter seam，提供 OpenCode v2.5.1 原生 HTTP/SSE 适配器：`opencode serve`
隔离实例启动（独立 XDG 根目录、只绑定 `127.0.0.1`、临时 Basic auth、只透传
`LITELLM_API_KEY`/`LITELLM_BASE_URL`，凭据不进日志）、显式模型与 variant 核对（不自动降级）、
允许目录校验并绑定会话、SSE 事件与最终状态关联（未知事件不算成功、断线/历史恢复必须对应当前轮）、
审批/表单/中断映射，以及只管理适配器创建会话的边界。控制面与 SSE 都只访问显式回环端点并禁用
HTTP 重定向和代理；SSE 按字节切帧后严格解码 UTF-8（支持 LF/CRLF/EOF 尾帧，拒绝坏编码和超长帧）；
公共轮次接口按所属会话和本轮 inbox 送达过滤，不暴露其他会话或旧轮内容；同会话活跃轮次互斥。
上游 stderr 不进入错误或日志，启动失败只返回安全类别与状态；上游执行/工具/历史错误只暴露
稳定安全类别与允许的 HTTP 状态，屏蔽原始 body、响应头和 provider message，HTTP 429 作为失败
处理且不换账号；会话绑定 canonical 目录与明确模型/variant，续聊和审批前重查绑定，漂移拒绝且
不发操作，stop/重复启动清除归属并停止旧子进程；普通 HTTP、模型发现、prompt、SSE ready 握手
分别有明确截止时间，长期 SSE 流不设短全局超时。过程边界、历史保守范围与共享中心契约范围见
[ADR-0014](../../docs/adr/0014-opencode-native-adapter.md) 与 [ADR-0024](../../docs/adr/0024-daemon-adapter-seam-and-process-lifecycle.md)；真实表单 wire 证据见
`docs/research/opencode-v2/fixtures/native-form-created-wire.json`（来自 #9 隔离探针
`events-raw.json`，并与 #9 第二份自建隔离记录及本机 v2.5.1 `packages/schema/src/form.ts`
核对一致）。

测试与验收入口（只使用隔离临时目录，不读取用户现有会话或全局登录文件）：

```bash
cargo test --locked -p clowder-daemon --test adapter_seam
cargo test --locked -p clowder-daemon --test opencode_adapter
# 真实双轮（需要已授权的本机 OpenCode v2.5.1 与 LiteLLM GLM 5.4 环境变量）
LITELLM_API_KEY=... LITELLM_BASE_URL=... cargo test -p clowder-daemon --test opencode_real -- --ignored --nocapture
# 可用 OPENCODE_BIN 指定已安装的 OpenCode v2.5.1 可执行文件（默认从 PATH 查找 opencode）
```

真实测试使用唯一临时 `instance/` XDG 根与 `work/` 目录，测试结束仅终止自己启动的子进程并删除临时根。
## MCP Bridge 与受认证本地 IPC（Mode A，#194）

`clowder-daemon` 内置内部子命令 `mcp-bridge`，为后续父会话跨设备委派（`#107`）提供 Clowder-owned MCP stdio 可执行、受认证本地 IPC 与 Mode A 生命周期所有权（详见 [ADR-0029](../../docs/adr/0029-mcp-bridge-ipc-and-ownership.md)）。

### 子命令用法与退出码

```bash
clowder-daemon mcp-bridge --ipc-fd 3 --bootstrap-fd 4
clowder-daemon mcp-bridge --help
```

- **严格固定 FD 参数**：仅接受 `--ipc-fd 3 --bootstrap-fd 4`（支持 `--flag=VALUE`）或单独 `--help`。任何缺参、非 `3`/`4`、互换、相等、重复、未知、多余或非 UTF-8 参数均返回退出码 **`2`**，向标准错误输出固定中文提示且**绝不回显非法输入**。
- **退出码**：`0` 表示正常退出（`stdin` EOF 或 `SIGTERM`/`SIGINT` 优雅退出）；`1` 表示运行时失败（非 Linux、启动 FD 审计失败、FD 类型/对端不匹配、bootstrap 非法、握手超时或被拒、协议违规、`Revoked`、无换行超长 stdio 行、畸形熔断或心跳失联）；`2` 表示 CLI 参数错误。

### 传输、FD 隔离、认证与私有协议 v1

- **最低 Linux 内核与平台边界**：仅支持 **Linux `>= 5.3`**（推荐 `>= 5.9` 走 `SYS_close_range` 快速路径；`5.3–5.8` 在 `close_range` 返回 `ENOSYS` 时走零堆分配、async-signal-safe 的 `/proc/self/fd` `getdents64` + `lseek(0)` rewind 全量关闭循环）。非 Linux、缺少 `/proc`、`close_range` 返回非 `ENOSYS` 错误（如 seccomp `EPERM`）或 `pidfd_open`/`pidfd_send_signal`/`poll(pidfd)` 不可用均严格 **fail-closed**，不回退到 loopback TCP、`O_CLOEXEC` 或裸 `kill(pid, ...)`。
- **零文件路径 IPC 与可证明 FD 隔离**：使用内核继承的匿名 `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC)`（固定 FD 3）与一次性匿名 `pipe2(O_CLOEXEC)` bootstrap 管道（固定 FD 4），运行期目录不产生 `.sock` 或 `.desc.json`；子进程 `env_clear()`，capability 绝不进入 `argv`、`environ`、文件系统、日志或 `Debug`。子进程初始化 Tokio runtime 前执行 `/proc/self/fd` 启动审计，**全路径（含所有错误路径）无条件关闭 `scan_dir_fd` 并复核 `fcntl(F_GETFD) == EBADF`**，严格保证阶段 1 后仅存 `{0..=4}`、阶段 2 关闭 FD 4 后进 Tokio 前仅存 `{0..=3}`。
- **握手认证顺序与宿主权威上下文**：宿主依次核验 `SCM_CREDENTIALS`（`uid/gid/pid`）→ `/proc/<pid>/exe` `(st_dev, st_ino)` → `/proc/<pid>/stat` `(ppid, starttime)` → 解析前受限 `Hello` → 常量时间 SHA-256 capability 与 `(bridge_id, parent_session_id, environment_id, connection_generation)` 四元全等 → `AtomicU8` CAS 单次兑换。`BridgeSessionContext` 唯一由宿主不可变 grant 构造，忽略工具参数中的任何身份字段。`connection.rs` 在正 `connection_generation` 连接默认挂载 `FailClosedBridgeHandler`（空工具集），并在全部正常/早退路径执行清理。
- **私有 IPC v1、解析前扫描器与强制协议校验**：私有协议位于 `apps/daemon/src/mcp_bridge.rs`（`BRIDGE_IPC_PROTOCOL_VERSION = 1`），不修改 `packages/protocol`。全部入站 JSON 在 `serde_json` 前经零递归固定栈单遍扫描器（`MAX_SCANNER_STACK_DEPTH = 24`、`MAX_OPEN_KEY_SPANS = 1_024`、有界原始字节串/转义/代理对/数字）执行解码 UTF-8 归一化（含 `\u006f\u006b` 等），对全部 30 个协议字段与所有 JSON 对象拒绝重复键并按解码键名实施 `arguments`/`payload` 子树限额（`32 KiB`/相对深度 `16`）；stdio 禁用 `read_line`，采用 `65_537 B` 有界增量读。线缆错误码冻结为闭集枚举 `Option<BridgeToolErrorCode>`（6 变体），反序列化后强制校验 `validate_ipc_response_invariants` / `validate_hello_ack_invariants`（`ok == true` 必须 `payload` object 且错误字段为 `None`；`ok == false` 必须 `payload == null` 且有效枚举 `error_code` 与非空 `error_message`；运行期拒绝 `HelloAck`）；输出经 `sanitize_tool_payload` 拦截非对象、超限与保留敏感键，敏感键检查覆盖**任意嵌套深度**的对象、数组与对象内数组（值重新序列化后由同一固定栈扫描器 `validate_json_limits_rejecting_sensitive_keys` 在转义 / `\uXXXX` 解码后按 ASCII 大小写不敏感精确匹配键名，不做子串匹配；深度 `16` / 节点 `1_024` / 字节 `32 KiB` 超限一律 fail-closed），因此 `{"meta":{"token":…}}`、`{"items":[{"credential":…}]}` 等嵌套形态均在进入 IPC / stdio 前被拒绝。

### Mode A 生命周期、账本与诚实安全边界

- **常驻 `bridge-spawner-reaper` 与非阻塞 `Drop`**：宿主独占常驻 OS 线程统一承担 `fork/exec`（`PR_SET_PDEATHSIG(SIGTERM)` + `getppid()` 竞态检查 + `setpgid(0, 0)`）与异步收尸；正常关闭 `<= 500ms`，无响应强制升级 `<= 1.5s`；`Drop` 严格 O(1) 非阻塞（关 FD → `SIGKILL(-pgid/pid)` → 至多 1 次 `waitpid(WNOHANG)`，不在 `Drop` 内重试 `EINTR`），未确认退出即移交携带稳定 `Arc<PinnedRuntimeDir>` 的 `ReapTicket` 至 reaper。
- **连接级运行目录清理交接、有界 join 与进程级 lingering owner**：`connect` 为运行目录实例另持有一个连接级 `bridge-runtime-reaper` 线程（`BridgeRuntimeCleanupGuard`，位于 `apps/daemon/src/mcp_bridge.rs`）。取消 / 早退路径 `Drop` 严格 O(1) 无阻塞移交 `ShutdownRuntime`，并把 worker 以 `try_lock` 交入进程级 lingering owner（注册表竞争时退回 detach）。正常退出 `shutdown_now()` 顺序固定且有界：先丢弃 handoff 发送端 → **先**对 reaper 做有界 `stop_and_join`（与宿主关闭一致的有界等待策略：先下发 250ms drain 期限，最多等待 750ms，仅在 `is_finished()` 后 `join`）→ **再**决定账本：只要有 residual 标记或 reaper 未确认停止，就以 `shutdown(true)` 保留 `owner.json` / `instance.lock` / 实例目录供下次启动清扫，绝不在线程仍可能使用目录时删除账本。reaper 卡在 `safe_unlinkat` / `safe_rmdir_child` 等阻塞路径时：调用方不被阻塞，无锁记录 `ReaperHandoffFailed` 并在返回的 `RuntimeCleanupExitReport` 中导出（账本清理失败同样导出 `RuntimeCleanupFailed`），worker（线程句柄 + 残量 sink）与保留的运行目录实例一起移交进程级 lingering owner 继续持有（不 detach、不丢失、不提前标完成、不重复清理），`reap_lingering()` 会 join 已退出的线程、导出累计残量并释放实例锁；`connect` 启动时调用一次 `reap_lingering()` 回收本进程此前遗留的线程。
- **空闲主机取消**。后台回收线程仅在上次无写者重叠的完整排空之后又有记录开始时，才在轮询中加锁合并残量。这样，空闲主机取消时不会因后台扫描空表而保留运行目录。有活跃授权、残量或锁竞争导致无法确认时，取消守卫仍保守保留账本，供下次启动清扫。关闭时仍会完整排空槽表。
- **无锁交接残量槽表的硬内存上限与容量观测（#204）**：`Drop` 路径在 `residuals` mutex 竞争（`WouldBlock`）时改写入 `LockFreeHandoffResiduals`——固定容量 **`64 + 1024`** 槽的两级纯原子表（槽数据 `64×8 + 1024×8 = 8,704 B`；溢出区 `Box<[AtomicU64]>` 仅在构造时分配一次，测试可用 `with_overflow_capacity` 注入 `0..=1024` 的小容量），构造后 `record` 运行期**零堆分配、零阻塞锁、零 I/O**，`Drop` 不阻塞且不覆盖任何已占用槽位（所有清槽只经精确 `clear_slot_cas` 或升序逐槽 `drain_slot_swap`）。每次 `record` 取得唯一 64 位开始序号 `records_started` 并登记完成计数 `records_finished`；每个槽保存完整 64 位 `packed`（35 位 `(pid, reason)` 键 + 低 29 位所有权 token），确认、低槽复核、精确清槽与满表回收都以完整 `packed` 比较，写者或回收者清除同键副本时依赖曾与其共存的更低槽副本，依赖沿下标递减，最终保留或由 drain 交付。满表时用固定栈上数组 `hash_indices: [u16; 4096]`（`>> 52` 覆盖全部 4096 桶）+ `packed_vals: [u64; 1088]`（合计 **16,896 B**；编译后完整栈帧可能更大）做有界扫描：命中 `my_key` 直接去重；发现高槽重复时先重读低槽完整 `packed` 全等才做精确 CAS 并把该槽 credit 直接转移给调用方；无重复且全表不相同时必须先重新预留 credit，再对第一遍全部完整 `packed` 做**第二遍逐槽复核**（遇到首个不匹配槽即释放 credit 并返回，读到空槽时记下其下标），两遍相等且 29 位 token 未发生不安全复用才证明存在“全表同时满载不同键且不含请求键”的共同时间点并上报真实饱和（`overflow_saturated_events`）。单次 `record` 主流程最多 **`MAX_RECORD_ATTEMPTS = 8`** 轮，之后只有固定上限的同键复核、至多一次对已观察到的空槽或刚回收的槽执行精确接纳 CAS（重复回收时，低槽复核读到零或高槽清除 CAS 发现槽已空，均保留对应下标）、失败后至多再一次同键复核。两次收尾同键复核都从高槽读到低槽，因此能沿低槽胜出的副本转移找到持续保留的键。并发排空可能先取走依赖链上的同键副本，此时该副本由排空交付，收尾仍按当时的槽表执行有界接纳或退让。计入确认与峰值采样，生产路径最多执行 `38C + 48` 次单字原子操作（`C` 为槽数，默认容量下为 41,392 次），实际耗时取决于平台和调度；持续对抗竞争耗尽预算时显式退让并单独累加 `overflow_contention_bailouts`（**不得称为饱和**），无法安全复用 29 位 token 时（仅当 `id - safe_token_base < 2^29` 才允许发布/以可能陈旧身份清槽，`safe_token_base` 只能由 `records_finished` 在 drain 前等于 `records_started` 在 drain 后的完整无重叠排空推进）单独累加 `overflow_token_exhausted_events` 并保守拒绝新发布（已有同键仍正常去重）；64 位开始/完成/基准计数器仍存在理论回绕前提，持续超过 `2^29` 次调用且期间没有无写者重叠的完整排空时也可能触发 token 安全退让。三类失败互斥、每次调用最多增加一个累计计数，统一按“累计计数 → `overflowed=true` → 释放剩余 credit → 完成计数”顺序发布，sticky `overflowed` 指标可由多次饱和、竞争或 token 退让合并成一条 `ReaperHandoffFailed` 残量（累计计数保留原因与次数，不宣称每次丢失都有独立 residual 条目）；`current_occupied` 计入物理槽与瞬时未归槽 credit（任意指令边界在计数器不回绕前提下满足 `S <= current_occupied <= S + W + D`，S 为物理非空槽数、W 为在途 `record` 数、D 为在途 `drain_into` 数），`peak_occupied` 为确认收尾时成功发布的单调采样峰值。每次采样至多尝试 `C` 次强 CAS，保证峰值至少达到样本值与槽数的较小者。竞争更新可使样本超出槽数的部分未被记录。该值可能因在途 credit 高估物理峰值，也可能漏掉已被 drain 的短暂峰值，`overflow_entries_recorded` 为累计成功占入溢出槽次数，含第八轮收尾接纳及随后回滚的并发重复候选；`snapshot_into` 与 `metrics` 都是非原子的点采样，`drain_into` 是升序逐槽 `swap` 交付而非整表原子清空，现有普通 `residuals` Vec 与调用方输出 Vec 仍可能扩容分配，且不把固定表零分配/最坏工作量结论推广到既有其他 `Drop` 路径。`has_any_nonblocking` 先读 `records_finished` 再观察槽/标记/credit，最后读 `records_started`，两者不等时即使槽/credit 暂时全空也保守返回 `true`（覆盖回收扫描临时释放 credit 的在途窗口；不等待写者，也不声称 `metrics`/`snapshot_into` 有跨字段原子快照语义）。容量与溢出经 `HandoffResidualMetrics`（`fast_capacity` / `overflow_capacity` / `current_occupied` / `peak_occupied` / `overflow_entries_recorded` / `overflow_saturated_events` / `overflow_contention_bailouts` / `overflow_token_exhausted_events` / `overflow_active`，仅容量与计数、`Debug` 不含路径或凭据；`overflow_observed()` 由四类累计计数任一非零驱动）观测：`McpBridgeHost::handoff_residual_metrics()`、`BridgeRuntimeCleanupWorker::handoff_residual_metrics()`，以及 `BridgeShutdownReport.handoff_metrics` / `RuntimeCleanupExitReport.handoff_metrics`；`McpBridgeHost::shutdown` 与 `BridgeRuntimeCleanupGuard::shutdown_now`（非 `Drop` 路径）只在报告中导出指标，**不新增任何 stderr 溢出提示**（仅保留测试专用脱敏格式化函数；健康关闭路径即使 fd 2 可写也输出 0 字节，背压满管道下保持有界）——`poll(fd 2, POLLOUT, 0)` 与后续 `writev` 没有原子性，共享阻塞 fd 2 在管道背压或普通文件场景下仍可能无限阻塞关闭路径，且不允许临时修改进程共享 fd 2 的 flags。非 Linux 平台 stub 仅返回默认 `64 + 1024` 容量与零计数（本机仅在 Linux 编译/测试，非 Linux 目标未实机验证）。
- **`PinnedRuntimeDir` 双锁账本与确认退出清扫**：运行期目录全程经 `PinnedRuntimeDir`（逐级 `O_NOFOLLOW | O_DIRECTORY`，绝不自动 chmod）操作；活跃实例同时持有 `inst_dirfd` 与固定 `instance.lock` 双 `flock(LOCK_EX)`，`owner.json` 与 `b*.pid.json` 原子创建并绑定 inode。启动清扫核验双锁、inode、`boot_id`、`starttime`、`exe` inode、6 段 `cmdline` 与 `live_ppid` 非活 Daemon，仅在 `poll(pidfd, POLLIN)` 确认退出后才 `safe_unlinkat` 删除账本；未确认退出（如 `D`-state 超时）时记入 `residual_pids` 并保留 `b*.pid.json`/`owner.json`/`instance.lock`/目录供下次启动继续清扫。
- **诚实安全边界**：
  1. **同 UID 隔离前提**：依赖 Linux 默认 Yama `kernel.yama.ptrace_scope >= 1`；不防御 `ptrace_scope == 0`、`CAP_SYS_PTRACE`、祖先进程或同 UID 篡改 `clowder-daemon` 可执行文件本身，`/proc/<pid>/exe` 校验是路径/二进制身份校验而非代码签名。
  2. **同 UID 账本篡改限制**：崩溃恢复账本归属同 UID 且无跨 UID MAC，不声称防恶意同 UID 删改账本破坏崩溃恢复或直接 `kill(2)`；双锁/inode/6 段 `cmdline`/`live_ppid` 仅阻断锁替换与伪造账本诱导误杀活跃 Daemon 或其活跃 bridge。
  3. **秘密内存驻留与 `D`-state**：`write_volatile` + `compiler_fence(SeqCst)` 仅尽力缩短已知明文缓冲驻留时间；不承诺对内核不可中断睡眠（`D`-state）进程即时回收（超时留 `residual_pids` 与账本）。
  4. **Mode A-only 范围**：当前 `#194` 仅交付 Mode A（Daemon 直接拥有子进程）；Mode B（OpenCode `McpInjection` 外部启动）与 `#107` B2/B7 归属 adapter owner 后续票，本票不修改 `adapter.rs`/`opencode.rs`。

## 仅核对专用工作树

`--binding-trial` 可用于已有会话，也可单独[核对新开发会话的申请范围](#新开发会话的专用实例)。以下步骤用于已有会话。

Linux 上按[隔离试用要求](../server/README.md#专用工作树绑定)准备工作树和已有会话，停止原进程、隔离其他写者后，使用配对时的私有状态目录运行 `clowder-daemon connect --server https://trial.example --ca-cert /private/ca.pem --state-dir /private/trial --binding-trial`。从可信本机管道只输入自己核实过的 `binding` 对象并关闭管道，最多 8192 字节。不要传入 Server 登记全文。不能同时使用 `--instances` 或 `CLOWDER_DAEMON_INSTANCES`。此连接不加载可执行的工具实例，不能用于普通工具工作。

此连接另行声明 [candidate_diff_v1](../../packages/protocol/README.md#专用工作树只读核对)。Server 可请求比较原绑定基线和此刻的干净 HEAD。Daemon 在同一私有快照核对提交、树和祖先关系，再读取清单与补丁。每次请求仍需通过以下检查。

核对有效 UID、配对和本地会话，逐段无链接打开已登记目录，使用原有只读 Git 快照核对当前分支、提交和树。只接受普通、无硬链接的已提交文件。逐一比较实际内容、可执行位和 Git 对象，记录 SHA-256 清单摘要。忽略文件、额外目录、子模块、转换后与原始内容不同、工作树专用配置、清单不完整均拒绝。最多检查 2 万项、256 MiB、32 层目录，沿用 5 秒时限。没有创建、修复或清理动作。同 UID 进程及挂载来源的隔离须由部署者保证。

## 离线检查环境

只有[专用工作树绑定](../server/README.md#专用工作树绑定)的独立 Linux 试用可另开 [候选检查](../server/README.md#本人运行候选检查)。普通 `--binding-trial` 不执行检查。要同时开启检查，沿用该命令与状态目录，改为在管道中传入只含两个字段的对象，`binding` 是原工作树登记，`check_recipe` 固定为 `just_check_v1`。不要将 Server 令牌或全量登记传给 Daemon。

部署者须在隔离的专用主机上完成以下准备，无法确认时保持关闭。

- 准备不可被其他写者修改的私有绝对路径状态目录（0700），与整个项目根互不包含。主机安装支持用户命名空间、`--disable-userns` 和 `--json-status-fd` 的 `/usr/bin/bwrap`。使用独立的资源配额，保证磁盘、内存和进程上限，检查前核对工具来源和版本。
- 在状态目录下预装独立的只读 Linux 根文件系统 `check-root`。准备 `/usr/bin/just` 原生程序、`/usr/bin:/bin` 工具链、必要的动态库、测试所需合成系统账号及空的 `/tmp`、`/work`、`/proc`、`/dev`。只允许已核对的离线依赖，如匹配锁文件的 `/node_modules`（工作区链接指向 `/work` 下的包）和 Cargo 离线源配置。禁止使用宿主根目录、个人数据、凭据、外部挂载、套接字或含发布配置的镜像。工具和依赖须支持只读输入和私有临时构建目录。镜像由部署者维护，本功能不下载依赖。
- 每次只把核对过的干净提交副本挂为 `/work`，其中 `justfile`、`scripts/check.sh`、`scripts/cargo-cache.sh` 必须与稳定执行端编译时的版本逐字一致。配方执行完整的 `just check`，不接受额外参数。独立网络和 PID 命名空间，全新临时目录，禁用外网，Cargo 离线。原工作树和 Git 元数据均不挂载。仅从合并输出前 2 MiB 提取本仓 Cargo 和 Vitest 按单元汇总的计数及失败步骤，原日志不保存或传输。计数供人工核对。
- 在私有状态目录的 `checks.sqlite` 中按本人和原操作号核对 `checks` 表，查看 `receipt` 中的任务、尝试、版本、启动结束时间、执行状态与 `project`。结束时如无法复核工作树，已观察到的退出码和计数仍可查。未结束或不确定时保留 `reserved` 占用，不删除记录、不换号重试。异常中断可能留下同号 `input-` 私有副本，核实已结束前保留现场。

### 本地候选提交试用

仅限[本人确认一个本地候选](../server/README.md#本人确认一个本地候选)的专用合成项目。沿用 `--binding-trial` 的管道输入，传入 `binding` 和独立核实的 `candidate_commit_v1` 两个字段。需要运行检查时另加 `check_recipe`。目录、状态、资源隔离和只读离线根 `check-root` 要求同候选检查，另需支持 `--bind-fd` 的 bubblewrap、可信的 `/usr/bin/git`、`/usr/bin/sh`、`cp` 和完整钩子依赖，预留空目录 `/hooks`、`/meta`、`/source` 和空文件 `/object`。不挂载宿主根或任何含凭据、服务、其他写者的项目。

要求标准 Git files 后端。`HEAD` 须指向已登记、未发布的独占本地分支。分支须直接指向原基线，修订时须指向本次尝试最近核实的候选提交。独立引用文件优先。执行 `git pack-refs --all` 后，同一直接引用只保存在 `packed-refs` 中也能提交，无需手工恢复文件。缺失、间接引用、目标不符或预览后目标变化时，保留现场，核实分支和暂存内容后重新预览。

须完整暂存登记的变更。只接受普通文件和已独立核实的原 `pre-commit` 与 `commit-msg`，可保留样例和 `pre-push`，其余钩子一律拒绝。合成提交者固定为 `Clowder Trial <trial@example.invalid>`。在只读工作文件和原钩子副本、临时私有 Git 元数据中执行真实 `git commit`。修订时仅对上次核实的本地提交使用 `--amend`。

原钩子通过后，Daemon 须能在公共 Git 目录独占创建 `packed-refs.lock`，从重新核对现场到更新分支期间阻止 Git 替换打包表。已有锁时停止，请核实现场，不要删除其他进程的锁。核对提交对象和现场后，在另一隔离进程中仅开放对象库及本地分支引用，按预期旧值更新目标，重新核实父提交、树和完整清单。原索引和工作文件保持原样。无推送、清理、回滚或自动重试。结果未知请保留任务、独立状态目录及仓库，按原请求核对。

### 隔离裸仓推送试用

在[本地候选提交试用](#本地候选提交试用)的同一独立环境中，部署者须预留全新的私有状态目录，隔离其他写者。仅支持本机 SHA-1 合成项目。使用本次专用的空目录 `push.git`，在状态目录下按下列方式初始化。只操作新建的试用目录，若已有同名路径立即停止。

```bash
(umask 077 && mkdir push.git &&
  env -i PATH=/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1 git init --bare --template= --initial-branch=main --object-format=sha1 push.git &&
  stat -c '%d %i' push.git)
```

两端按[本人确认离线推送](../server/README.md#本人确认离线推送)另加登记。只允许原始、可执行、大小不超过 64 KiB 的 `pre-push` 和已核实的离线依赖，禁止候选改动。运行根另备空目录 `/remote`、`/gate` 与 `cat`、`sleep`、完整 Git 收发工具。仅支持普通松散直接分支引用、空模板默认配置。拒绝额外分支、标签、打包引用、符号引用目标和自定义配置。

实际 Git 推送只使用核对过的私有 Git 快照、固定入口和裸仓的对象库及分支目录句柄。原钩子接收此次推送的两个参数和引用更新，在另一隔离环境只读访问工作副本和 Git 快照，不能接触发布环境及裸仓。钩子退出 0 并复核通过才放行，按预期旧值更新唯一分支。核对接收端回执、父提交、树和实际引用。两侧退出码及回读写入 `checks.sqlite` 的 `receipt.push`，不记录钩子原文输出。失联时用原号核对，不手动释放占用或清理未确认结束的 `push-` 副本。

## 新开发会话的专用实例

按[本人核准新开发会话](../server/README.md#本人核准新开发会话)准备独立配对、私有工作树和源文件。Linux 普通账号沿用 `connect --binding-trial` 的本机管道，传入只含三个字段的对象。分别核实 `binding`（`session_id` 固定为 `new`）、`development_v1`，再将 `codex_binary` 指向本机可信的 Codex 0.179.0 原生 ELF 文件，例如 `/opt/trial/bin/codex`。不能与普通实例清单、检查、提交或推送混用。

部署者须核实二进制来源和版本，路径须为项目外的规范绝对路径，文件名为 `codex`，由本人或 root 拥有，不能有 setuid、setgid、组写或其他人写权限。隔离二进制及上级目录，禁止其他写者。无法证明来源或隔离条件时保持关闭。此模式在登记时固定文件句柄，只在收到单独的核对请求后用清空的环境、关闭的输入执行固定的 `--version`，复核实际版本和文件身份。拒绝复用本地旧会话和普通实例，继续逐项核对已登记的干净工作树。不传递二进制路径、不启动工具会话、不接受命令或补丁。

## 离线补丁试用

在上述新会话登记中另加 `"offline_model_port": 18080`，并在 [Server](../server/README.md#单次-codex-文件审批) 明确开放单次申请。部署者仅在没有外部网络、其他写者或真实数据的全新 Linux 环境使用。除回环接口外不能有其他网卡。通过私有通道连接独立试用 Server，本机可信离线模型按 Responses 协议在 `127.0.0.1` 上提供合成响应，端口取 1024 到 65535。确保没有其他可访问的敏感服务。要求可信的系统目录、`/usr/bin/bwrap`、嵌套用户命名空间及独立绝对状态目录。

工作树副本不含 Git 元数据。固定 Codex 版本在隔离挂载中用只读沙箱与逐次审批策略启动，不继承账号环境。只有副本里的登记源文件可写。最多 16 条单文件更新，仅限不超过 64 KiB 的普通 UTF-8 文件和不超过 8 KiB 的完整统一差异。拒绝新增、删除、移动、缺失原始变更和其他原生审批。只有单次批准、原生执行结果与完整内容核对一致，才由 Daemon 在重新核验的原文件句柄上写入并回读。写入中断时可能保留部分内容，不能推断回滚。

状态目录中按新根会话号独占建目录，按待办号保留执行摘要。结束时清理临时副本。异常退出、响应丢失、换代或重启后保留现场，按原授权号和本地记录人工核对。禁止自动重试。

## 只读审核试用

按 [Server 登记](../server/README.md#本人请求独立审核)另行配对一台专用 Linux 环境。沿用离线补丁试用的主机、二进制、离线模型、命名空间与状态目录要求。使用独立无历史的模型服务。部署者事先准备独立 Git 仓库和干净的候选副本，核对同一提交和所有文件模式，禁止共享实现者的目录、对象库、凭据或运行时配置。无法隔离时保持关闭。

在本机通过 `connect --binding-trial` 管道只提供 `binding`、`review_v1: true`、`codex_binary` 与 `offline_model_port`。按本机实际目录和配对身份填写原工作树登记字段，`session_id` 固定为 `new`，仓库及独占分支与候选一致。禁止同时登记开发、检查或提交。仅使用 Codex 0.179.0。探测与执行分别核实实际提交、树和清单，将核实的文件只读挂载至隔离的 `/repo`，不挂载 Git 元数据。每次以空配置新开线程，探测不启动模型轮次。派发前在状态目录独占保存子请求号和指纹，任一审批请求都停止。断线、结果不明或重启后不自动补发，保留记录供人工核对。

## 隔离创建任务工作树

仅按 [Server 创建试用](../server/README.md#本人确认创建任务工作树) 在私有 Linux 合成项目上显式启用。以普通账号用独立的 `connect --binding-trial`，不传实例文件。私有状态目录须在项目之外，沿用同一配对与绝对路径。从本机管道传入仅含 `binding` 和 `task_worktree_v1` 的对象，核实两侧登记一致。项目使用本机文件系统、files 引用格式、普通索引和独占的干净来源分支。禁止其他写者、个人仓库、链接、子模块和额外文件。

本机保留原请求执行记录，串行核对项目。按各自元数据目录解析工作树登记的相对路径。即使目录离线，已登记的路径仍被占用。无法核实登记时停止创建。真实 Git 仅在受限的元数据快照中以固定参数创建关联工作树和分支，禁用钩子与转换。在项目内只新增本票的目录、元数据和引用，复核实际目录身份、双向指针、基线、文件内容和模式。冲突或中断保留现场，原号查询不会再次执行创建。关联工作树共享 Git 元数据，不能当作进程隔离。创建授权不包括工具执行或删除操作。

### 回收专属工作树

仅在上述隔离试用中，按[交付后回收](../server/README.md#交付后回收本人创建的工作树)另行登记 `"worktree_release_v1":true`。使用专用普通账号和私有项目，部署者须排除其他写者、额外挂载、不可见进程与其他命名空间对项目的访问。需文件系统提供目录出生时间、同账号进程占用能完整核查。任一条件无法保证就不要启用。

核对原创建回执、项目和目录身份、关联指针、实际候选与完整文件清单。只接受专属 Git 目录内原有的 HEAD、index、commondir 和 gitdir。锁、额外记录、隐藏或忽略文件、硬链接和无法识别的状态都会保留。仅在本机检查同账号进程的目录、文件描述符和映射，不外传进程信息。不可读时停止。只逐项移除核实过的文件与空目录，保留所有分支、共享对象、缓存和其他工作树。失联后只读核对原号，不会接着清理。

### 同一设备上的重任务

[双票登记](../server/README.md#同一设备的重任务排队)仍使用两套独立的单树配对和私有状态目录。每个 Daemon 只接受自己核准的工作树和动作。Server 安排顺序，执行端继续核对实际输入、完整运行钩子并独立记账。配置本地检查后同时声明 `project_lookup_v1`。新连接可按原执行号、旧代次、授权修订、任务、尝试和版本只读核对本机执行记录。专用审核端另行声明 `review_lookup_v1`，按原审核身份、子请求号、委派号和输入指纹只读核实完整的两行执行记录，不开启模型轮次或返回结论。查不到确定结束时保留占用，不重发。

另行协商 `review_receipt_v1` 后，可用独立查询号核对同一次独立审核的结果。专用实例仅在内存保留最近一次已核实的终态，十分钟内可查。原请求摘要和已有的两行执行记录都匹配时才返回结论或明确的中止状态。仅有结束凭据时只确认结束。不会把审核正文写入本机核对记录，也不会重新启动审核。

如需[查看开发设备资源](../server/README.md#查看开发设备资源)，在 Linux 工作树的 `--binding-trial` 登记中，与 `check_recipe` 或 `candidate_push_v1` 同级另加 `"resource_sample_v1":true`。默认关闭。沿用原配对、系统账号、会话与目录身份。仅在查询时读取两次 `/proc/stat` 汇总行计算约 100 毫秒内的 CPU 空闲率，从 `/proc/meminfo` 取 `MemAvailable`，对固定的工作树目录句柄调用 `fstatvfs` 取普通用户可用空间。每次最多读 512 字节的系统统计，采样超过一秒丢弃。返回前复核项目根私有权限和各目录身份、归属，失效时丢弃本次观测。不查进程或命令行，不执行 Git 或复制仓库。数据只代表本机当时所见，不能推断虚拟机或同宿主可分配的配额。

### 原实现线程只读投递

仅供无外网的合成项目试用，沿用只读审核的 Linux 隔离、离线模型与 Codex 0.179.0 要求。使用原实现端的检查登记，另在 `connect --binding-trial` 管道对象顶层提供 `review_delivery_v1`，其字段为 `codex_binary`、`offline_model_port` 和 `origin`。前两项与审核端同样核对，使用各自独立的离线模型和机器。不要加载普通实例清单。

登记前从已完成的原生实现会话核实唯一映射、账号、目录和线程号。两端均须已有相符的直聊根会话，Daemon 本地映射指向该 Codex 线程。专用线程在隔离副本的 `/repo` 下使用离线模型，历史只含合成数据。只将该线程完整的原生 `rollout-日期时间-线程号.jsonl` 放入状态目录的 `implementation/`，目录模式 0700、文件 0600，仅本人可用。停掉其他写者，不得用空白线程、普通配置或其他会话历史代替。初始记录须以完整的 `task_complete` 事件和换行结束。将实际文件的字节数 `bytes` 与 64 位小写十六进制 `sha256` 填入 `origin`，并在 [Server](../server/README.md#把选中的审核发现送回原实现线程) 登记同一对象。文件上限 8 MiB。后续原生回合追加到此文件，保留起始登记值。

预览只在私有临时副本按原号恢复线程。确认后先独占登记操作，核实同一线程、只读副本和旧回合，再发一条消息。只允许工具延续自己的历史，不挂载 Git 元数据、调度资料或可写源文件。拒绝审批，缺少明确回执时只允许按原号查本机记录。核实记录后还需重新检查原目录身份、分支、候选提交、代码树、文件清单和线程映射。任一项变化时保留待核对，恢复原状后方可核实。不可补发、替换历史或跨环境接管。
