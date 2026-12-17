# Daemon 守护进程

每个运行环境在对应系统账号下运行自己的 Daemon，职责见[整体架构](../../docs/architecture.md)。当前实现配对和主动 WSS 接入：`pair` 用短期一次性邀请登记候选设备与系统账号，等待已登录用户在 Web 核对并批准后保存独立可撤销的运行环境身份；`connect` 用该身份主动连接中心服务，断线自动重连，身份被撤销后停止。此外提供 OpenCode v2.5.1 原生适配器（见下文）；尚未读取其他 Agent 配置、发现工具或执行命令。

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
| 无 | `CLOWDER_DAEMON_PROBE_TIMEOUT_SECS` | 可选；目标探测任务从入队起的总期限秒数，默认 35（略小于 Server 40 秒，经 `checked_add` 计算截止时间，极端值回退默认）。排队等待注册表锁超时直接返回 `query_failed`（不清理其他请求正在使用的 adapter）；取得锁后执行超时停止并清理该实例缓存 adapter 后返回 `query_failed` |
| `--instances <路径>` | `CLOWDER_DAEMON_INSTANCES` | `connect` 可选；JSON 实例配置（`instances[].id/tool/binary/root/allowed_directories/system_account`），当前只接受 `opencode`；`id` 为单个普通路径组件（不能是 `.`/`..`），`binary`、`root` 与允许目录必须为绝对路径 |

## 发送前目标选择

`connect` 通过同一 Daemon WSS 处理 Server 的 `target_request`（见 [ADR-0015](../../docs/adr/0015-target-selection.md)）：

- Daemon 在建立目标注册表前通过 `geteuid` + `getpwuid_r` 解析实际有效 UID 的系统账号，并与配对身份 `system_account` 核对；每个目标请求还携带 Server 从配对记录提供的 `expected_system_account`；Daemon 在任何实例探测、目录校验或工具启动前核对 Server 预期账号、本地配对账号、实际有效系统账号三者一致，缺失或不一致拒绝探测并返回脱敏的 `execution_account_mismatch` / `execution_account_unavailable`，不启动工具、不查询模型。执行账号核对失败时连接后输出不含账号值的脱敏本地提示；目录 schedulable 是否纳入执行身份状态留给 #14。
- `list_instances` 只返回属于实际有效系统账号的显式配置实例（实例配置 `system_account` 仅用于过滤，不得覆盖实际执行身份）；`system_account` 不匹配的实例不展示，`binary` 不存在或不可执行时标记 `not_installed`；可执行性按当前有效身份检查执行权限（`faccessat` `AT_EACCESS`），而非只看任一执行位，实际启动失败仍按 `tool_unavailable` 兜底。规范工作目录必须能无损表示为 UTF-8，否则在模型查询前返回 `invalid_directory`；已启动工具进程确认退出或连接失效后清除缓存 adapter，下次显式校验重新启动。
- `check_directory` 核对请求里的环境标识、实例与账号，再用 OpenCode 适配器的 `validate_directory` 校验规范路径与允许目录（拒绝相对路径、目录越界与符号链接逃逸，保留目录原始字节/尾随空格），之后才启动/复用隔离实例并调用真实 `list_models`。返回实际启用的模型、实际声明的 `variants` 与工具能力；缺能力不生成默认或模拟选项。
- 上游错误只投影为安全类别（`invalid_directory`、`instance_not_found`、`account_mismatch`、`not_installed`、`tool_unavailable`、`login_unavailable`、`rate_limited`、`query_failed`），不包含原始响应或凭据；`not_installed` 与 `tool_unavailable` 分开报告。该能力只做目录与模型核对，不创建会话、不发送消息、不列文件。
- 出站 `sink.send` 有有界超时；写入持续阻塞时结束当前连接并清理探测任务与注册表后重连，避免背压长期阻塞心跳。
- `connect` 在断开重连等待期间持续监听 SIGTERM/SIGINT；收到一次退出信号即优雅退出并停止它启动的隔离实例进程。目标探测任务与探测注册表均属于单次 WSS 连接：断线/重连时通过连接级取消信号与任务集合取消尚未开始或进行中的探测，任务全部退出后释放该连接的注册表并停止其已成功启动的隔离工具实例；重连使用新注册表重新探测。活动连接收到 SIGTERM/SIGINT 时优雅退出（退出码 0）并清理已启动的隔离实例。

## 命令与退出码

```bash
cargo run --locked -p clowder-daemon -- --help
cargo run --locked -p clowder-daemon -- --version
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

## OpenCode v2 适配器

`src/opencode.rs`（由 `src/lib.rs` 导出）提供 OpenCode v2.5.1 原生 HTTP/SSE 适配器：`opencode serve`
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
[ADR-0014](../../docs/adr/0014-opencode-native-adapter.md)；真实表单 wire 证据见
`docs/research/opencode-v2/fixtures/native-form-created-wire.json`（来自 #9 隔离探针
`events-raw.json`，并与 #9 第二份自建隔离记录及本机 v2.5.1 `packages/schema/src/form.ts`
核对一致）。

测试与验收入口（只使用隔离临时目录，不读取用户现有会话或全局登录文件）：

```bash
cargo test -p clowder-daemon --test opencode_adapter
# 真实双轮（需要已授权的本机 OpenCode v2.5.1 与 LiteLLM GLM 5.4 环境变量）
LITELLM_API_KEY=... LITELLM_BASE_URL=... cargo test -p clowder-daemon --test opencode_real -- --ignored --nocapture
# 可用 OPENCODE_BIN 指定已安装的 OpenCode v2.5.1 可执行文件（默认从 PATH 查找 opencode）
```

真实测试使用唯一临时 `instance/` XDG 根与 `work/` 目录，测试结束仅终止自己启动的子进程并删除临时根。
