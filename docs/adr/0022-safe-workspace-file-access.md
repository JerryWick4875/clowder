# ADR-0022: 会话工作区安全只读文件树/读取、公共信封与限制表

- 状态：proposed
- 日期：2026-12-20
- 相关：[ADR-0013](0013-pairing-and-environment-identity.md)、[ADR-0015](0015-target-selection.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0020](0020-server-recovery-reconnect-sync.md)、[ADR-0021](0021-external-token-authentication.md)

## 背景

#78（父 spec #71 的 S3-1）需要为已授权会话提供安全、只读的工作区文件树和文本文件读取能力，并作为唯一 file contract owner 一次性冻结公共文件信封（Common File Envelope）、浏览器 REST 路径、会话绑定字段、错误表、硬限制表与底层安全读取原语，供后续 S3-2（Git status/diff）、S3-3a/b（Web 文件/差异面板）与 S3-4a/b（引用核对）直接消费。文件访问必须在路径竞争（TOCTOU）、符号链接逃逸、FIFO/设备阻塞、跨账号/跨会话越权、代次过期、非 UTF-8 内容和响应超限下保持 fail-closed，且不得启动任何 Agent 进程或写入工作区。

## 决策

### 1. 浏览器 REST 路径与 Bearer `files` scope

- 新增两条只读会话文件接口：
  - `GET /api/sessions/{id}/files/tree`：查询参数 `expected_generation`（必填正整数）、可选 `path`（默认 `""` 表示绑定工作区根目录）、可选 `depth`（默认 `8`，允许范围 `1..=8`）。
  - `GET /api/sessions/{id}/files/read`：查询参数 `expected_generation`（必填正整数）、必填非空 `path`（相对绑定工作区根目录）。
- 查询参数严格白名单解析：拒绝重复键、非法 percent-encoding/非 UTF-8 查询值、超界 `depth`、零/缺失 `expected_generation` 以及任何未知参数（禁止调用方经查询参数覆写 `root`、`environment_id`、`instance_id` 或 `system_account`）。
- 权限与认证复用 ADR-0021 统一守卫与注册点（不修改 S2-1a 已有 token 认证契约、schema 版本、TTL、数量上限或限流规则）：
  - 在 `apps/server/src/token.rs` 激活 `files` 能力（`Capability::Files`，`IMPLEMENTED` 增至 6 项，`RESERVED` 保留 `bot`、`delegation`），并在 `accounts.capabilities` 默认值中加入 `"files"`（保持 `SCHEMA_VERSION = 6`，已有 v6 库仍合法）。
  - 上述两条路由在 `required_capability` 中显式注册为 `Capability::Files`；缺少 `files` scope 的 Bearer token 返回 `403 {"error":"forbidden"}`，Bearer 与 Cookie 冲突返回 `401 bearer_cookie_conflict`，已撤销/过期 token 返回 `401 unauthenticated`，owner 能力撤销 `"files"` 后旧 token 立即在交集校验中返回 `403 forbidden`。
  - 浏览器登录会话（owner）继续凭登录 Cookie 访问只读 GET 接口；跨账号请求（无论 Cookie 或携带 `files` scope 的 Bearer）统一返回 `404 not_found` 且 `binding: null`，不向任何 Daemon 转发。

### 2. 公共文件信封（Common File Envelope）与会话绑定

- Server 始终以持久化数据库中的 `chat_sessions` 和 `environment_identities` 为唯一事实源构造七维绑定（`FileSessionBinding`）：`account`、`session_id`、`environment_id`、`instance_id`、`system_account`、`connection_generation`、`root`（持久化规范工作区根目录）。
- 所有来自业务处理器的文件树/读取响应（成功与错误）使用统一 `FileEnvelope`：
  - `request_id`：Server 为本次请求生成的唯一不透明标识（`fil_...`）。
  - `action`：`"tree"` 或 `"read"`。
  - `ok`：布尔值。
  - `binding`：已核验归属时返回 `FileSessionBinding`，未通过归属或参数前置校验时为 `null`。
  - `path`：规范化相对路径（根目录为 `""`）。
  - `complete` / `truncated` / `truncation_reason`（`"max_depth"` | `"max_nodes"` | `"max_bytes"` | `null`）。
  - `content_kind`：`"tree"` | `"text"` | `"binary"` | `"invalid_utf8"` | `null`。
  - `nodes`：树节点数组；节点包含 `path`、`parent_path`、`name`、`kind`（`"file"` | `"directory"` | `"invalid_utf8"`）、`depth`、`size_bytes`、`readable`、`truncated`、`error`。非 UTF-8 文件名以 `kind: "invalid_utf8"`、`path: null`、`name: null`、`readable: false`、`error: "invalid_utf8"` 稳定表示，绝不做 lossy 解码。
  - `content`：仅 `content_kind == "text"` 时返回 UTF-8 字符串。
  - `size_bytes`：常规文件字节数，统一取已打开常规文件 FD 的 `fstat` 字节大小（完整文本、截断文本、二进制与无效 UTF-8 语义一致；树响应为 `null`）。
  - `digest`：仅当完整 UTF-8 文本文件（`ok == true && content_kind == "text" && complete == true && !truncated`）时返回 64 位小写十六进制 SHA-256；截断、二进制、无效 UTF-8、树或错误响应恒为 `null`，确保 S3-4a 不会为不完整/非文本内容生成引用。
  - `error`：稳定错误码（成功为 `null`）。

### 3. 硬限制表

| 限制项 | 常量 | 硬上限 | 超限结果 |
|---|---|---|---|
| 目录树最大深度 | `FILE_TREE_MAX_DEPTH` | `8` | `depth > 8` 返回 `400 invalid_query`；遍历到达深度 8 且子目录非空时截断（`complete: false, truncated: true, truncation_reason: "max_depth"`） |
| 目录树最大节点数 | `FILE_TREE_MAX_NODES` | `1000` | 停止遍历并返回前 1000 节点（`complete: false, truncated: true, truncation_reason: "max_nodes"`） |
| 单文件最大读取字节 | `FILE_READ_MAX_BYTES` | `512 KiB`（524,288 字节） | 最多读取 512 KiB + 1 字节；超限时返回有效 UTF-8 前缀（若恰在多字节 UTF-8 边界被截断则回退至 `valid_up_to`），`complete: false, truncated: true, truncation_reason: "max_bytes", digest: null` |
| 单次序列化响应上限 | `FILE_RESPONSE_MAX_BYTES` | `DAEMON_WS_MAX_MESSAGE_BYTES`（3 MiB + 4 KiB） | Daemon 发送前校验序列化 JSON 字节数；超限改回紧凑错误 `413 response_too_large`；Server 端同样校验协议上限 |
| 单请求超时 | `FILE_REQUEST_TIMEOUT_SECS` | `5 秒` | Server 与 Daemon 双重限时；超时后发出协作取消信号并立即返回 `504 timeout`，清理本次 `request_id` 等待并丢弃迟到响应，不终止共享 Daemon WSS 连接；Daemon 侧阻塞工作槽位随真实阻塞任务生命周期保持占用直至任务实际退出，绝不在超时返回时提前释放 |
| 单会话并发上限 / 全局并发上限 | `FILE_MAX_CONCURRENT_PER_SESSION` / `FILE_MAX_CONCURRENT_GLOBAL` | `4` / `16` | Server 按会话限 4 并发；Daemon 原子同时约束单会话 4 与全进程 16 个活动阻塞工作槽（permit 移入阻塞闭包，超时任务退出前持续占槽，防止后台任务累积 DoS），超限返回 `429 concurrency_limit_exceeded` |
| 相对路径长度/段数 | `FILE_MAX_PATH_BYTES` / `FILE_MAX_PATH_COMPONENTS` | `4096 字节` / `64 段` | 拒绝并返回 `400 invalid_path` |

### 4. 协议帧与双端校验（保持 `PROTOCOL_VERSION = 1`）

- 新增文本帧 `file_request`（Server→Daemon）与 `file_response`（Daemon→Server），不改变 `PROTOCOL_VERSION = 1`：
  - `file_request` 携带 `request_id`、`session_id`、`environment_id`、`instance_id`、请求侧 `expected_system_account`（仅请求校验，不在响应回显）、`expected_generation`、`root`、`action`、`path`、`max_depth`。
  - `file_response` 回显 `request_id`、`session_id`、`environment_id`、`instance_id`、`connection_generation`、`root`、`action`、`path` 与完整结果/错误字段。
- Server `TargetBroker` 在共享 `generation_gate` 内校验 Presence 与 Broker 当前代次与 `expected_generation` 完全一致后才登记 `request_id` 并入队；请求取消或超时只清理当前 `request_id` 的等待记录，迟到 `file_response` 在 `complete_file` 中找不到等待者直接丢弃。响应返回前再次核验代次、全字段绑定与 `validate_file_response` 语义不变式，任一不符返回 `502 target_mismatch`。
- Daemon `FileService` 在接触文件系统前按严格 fail-closed 顺序校验：
  1. 平台检查（PD07）：仅 Linux 支持，非 Linux 直接返回 `unsupported_platform`；
  2. 协议帧字段、`environment_id`、三方系统账号（Server `expected_system_account` == 本地配对账号 == 实际有效 UID 账号）；
  3. `expected_generation` 必须等于当前连接在 `daemon_ready` 收到的 `connection_generation`（缺失或不一致返回 `generation_mismatch`）；
  4. 实例配置存在且 `system_account` 匹配；
  5. 查询 Daemon 本地 `chat.sqlite` 的持久化 `chat_sessions` 记录（只投影 `clowder_session_id/environment_id/instance_id/directory`，不读取 `native_session_id`、不触碰或启动任何 Agent 适配器/子进程），核对 `environment_id`、`instance_id` 与 `directory == root` 逐字节一致，否则返回 `session_binding_mismatch`；
  6. 校验相对路径、`.git` 拒绝规则与 `max_depth`，获取每会话并发槽位后在有界超时内执行底层 FD 操作。

### 5. Linux Descriptor-Relative FD 原语与 `.git` / 非 UTF-8 规则

- **固定 allow-root FD 与工作区 root FD（防祖先真实目录替换 TOCTOU）**：Daemon 在 `FileService` 启动时即把每个实例配置的 `allowed_directories` 从 `/` 逐段以 `fstatat(AT_SYMLINK_NOFOLLOW)` + `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` + `fstat(S_ISDIR)` 固定为 `PinnedAllowedRoot`（持有已打开 `allow_fd` 与不可变 `(st_dev, st_ino)`，不再依赖字符串 `canonicalize` 后二次从 `/` 打开）。每次请求先把绑定 `root` 与 `pinned.canonical_path` 做相对后缀拆解，核验磁盘上当前 `pinned.canonical_path` 仍解析到同一 `(st_dev, st_ino)`（若 `/allowed` 被替换为另一个非符号链接真实目录则立即返回 `invalid_directory`），再**严格相对 `pinned.fd`** 逐段 `openat(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` 打开工作区 `root_fd`，从根源消除 allow-root 到 workspace 间的目录替换越权窗口。
- **读取（`files/read`）**：从 `root_fd` 逐段 `openat` 中间目录（`O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`），对目标文件先 `fstatat(AT_SYMLINK_NOFOLLOW)` 提前拒绝符号链接与非常规文件（FIFO/socket/设备/目录），再以 `openat(parent_fd, leaf, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` 打开，立即对**同一 FD**执行 `fstat` 确认 `S_ISREG` 并记录 `st_size`，仅从该同一 FD 执行有界 `read`（每块检查协作取消标志）。无写入端的 FIFO 在 `O_NONBLOCK` 下立即返回并由 `fstat` 拒绝，绝不阻塞。
- **目录树（`files/tree`）**：从 `root_fd` 逐段打开起点目录后，在已打开目录 FD 上通过 `fdopendir` + `readdir` + `fstatat(dirfd, name, AT_SYMLINK_NOFOLLOW)` 枚举（每步检查协作取消标志）；`.git` 完全隐藏；符号链接与 FIFO/socket/设备绝不跟随也不暴露为可读节点；常规文件通过 `openat(O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` + `fstat(S_ISREG)` 实测可读性，权限不足（如 `000`）标记 `readable: false, error: "permission_denied"`；`fstatat` 仅忽略明确并发删除（`ENOENT`），对权限/I/O 错误（如无执行位 `0444` 目录上的 `EACCES`）拒绝静默吞错：起点目录直接返回错误，子目录标记 `readable: false, error: "permission_denied"|"unreadable"` 且整棵树标记 `complete: false`。子目录一律以 `openat(dirfd, name, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` + `fstat` 进入，并发目录交换无法逃逸到绑定根目录之外。
- **阻塞工作生命周期与超时取消**：Daemon 在启动阻塞工作前原子获取 `(per-session <= 4, global <= 16)` 工作 permit 并将其移入阻塞闭包；超时或连接取消时置位协作取消标志（所有遍历/读取循环在下一检查点立即退出）并立即返回 `timeout`，但若底层阻塞 syscall 尚未返回，工作 permit 持续占用直至该线程真正退出，防止超时后反复重入突破并发上限造成 DoS。
- **`.git` 隔离**：任何路径组件为 `.git` 的 `files/tree` 或 `files/read` 请求在 Server 与 Daemon 双端均返回 `403 git_path_forbidden`；`.git` 访问严格留给 S3-2 受限 Git action。
- **文本/二进制/无效 UTF-8 分类**：含 `0x00` 字节归 `binary`；其余经严格 `std::str::from_utf8` 校验，仅当在 512 KiB 截断边界切中多字节码点时截取 `valid_up_to` 前缀并标 `truncated`，真实非法字节序列一律归 `invalid_utf8`（`content: null, digest: null`），绝不使用 `from_utf8_lossy`。

### 6. 稳定错误表

| 错误码 | HTTP 状态 | 来源 | 含义 |
|---|---|---|---|
| `unauthenticated` | `401` | Server `api_guard` | 缺失/无效/过期/已撤销登录会话或 Bearer token |
| `bearer_cookie_conflict` | `401` | Server `api_guard` | 同时携带 Bearer 与 Cookie |
| `too_many_attempts` | `429` | Server `api_guard` | 外部 token 校验限流超限 |
| `forbidden` | `403` | Server `api_guard` | Bearer 缺少 `files` scope |
| `not_found` | `404` | Server | 会话/环境不存在或不属于当前账号 |
| `invalid_query` | `400` | Server | 缺失/非法/重复查询参数或试图覆写绑定字段 |
| `invalid_path` | `400` | Server / Daemon | 绝对路径、`..`/`.`/`\\`/控制字符/超长路径/读空路径 |
| `git_path_forbidden` | `403` | Server / Daemon | 任意路径组件为 `.git` |
| `environment_offline` | `409` | Server | 绑定环境离线 |
| `environment_revoked` | `409` | Server | 绑定环境已撤销 |
| `generation_mismatch` | `409` | Server / Daemon | `expected_generation` 与当前连接代次不匹配 |
| `concurrency_limit_exceeded` | `429` | Server / Daemon | 超过每会话 4 个并发文件请求 |
| `file_not_found` | `404` | Daemon | 目标文件或目录不存在 |
| `symlink_not_allowed` | `403` | Daemon | 目标路径或祖先/根目录为符号链接 |
| `non_regular_file` | `422` | Daemon | 读取目标为目录、FIFO、socket 或设备文件 |
| `not_a_directory` | `422` | Daemon | 目录树目标不是目录 |
| `permission_denied` | `403` | Daemon | 操作系统 `EACCES`/`EPERM` |
| `unreadable` | `422` | Daemon | 其他读取 I/O 失败 |
| `response_too_large` | `413` | Daemon / Server | 序列化响应超过 `DAEMON_WS_MAX_MESSAGE_BYTES` |
| `timeout` | `504` | Server / Daemon | 单请求超过 5 秒超时 |
| `unsupported_platform` | `501` | Daemon | 非 Linux 平台 fail-closed（PD07） |
| `session_binding_mismatch` | `409` | Daemon | 本地 `chat.sqlite` 会话映射缺失或与请求绑定不符 |
| `instance_not_found` / `account_mismatch` / `execution_account_*` / `environment_mismatch` / `invalid_directory` | `404` / `409` / `422` | Daemon | 实例、执行账号、环境或允许根目录校验失败 |
| `target_unavailable` | `503` | Server | 下发或等待期间 Daemon 连接不可用 |
| `target_mismatch` | `502` | Server | Daemon 响应未通过绑定或语义白名单校验 |
| `internal_error` | `500` | Server | Server 存储或内部故障 |

## 备选方案

- **基于路径字符串 canonicalize 后再 `std::fs::read`**：存在经典 TOCTOU 窗口，目录交换或符号链接替换可读取工作区外文件，且直接打开 FIFO 会阻塞工作线程；未采用。
- **通过 Agent 适配器读取文件**：会触发 Agent 子进程启动与工具执行面扩大，违反只读且不启动 Agent 约束；未采用。
- **对非 UTF-8 文件名或内容使用 `from_utf8_lossy`**：会静默篡改数据且构造出无法定位真实 inode 的假路径；改为显式 `invalid_utf8` 稳定状态。
- **仅在 Server 侧校验代次或会话绑定**：Daemon 侧失去独立安全边界；采用 Server 与 Daemon 双重校验（`chat.sqlite` + `daemon_ready.connection_generation` + 三方系统账号）。

## 影响

- `apps/daemon` 复用工作区既有依赖 `sha2 = "0.10"`（与 `apps/server` 相同版本，无新增第三方包或传递依赖）计算完整 UTF-8 文件 SHA-256。
- 保持 `PROTOCOL_VERSION = 1` 与 Server `SCHEMA_VERSION = 6`：旧 Daemon 忽略未知 `file_request` 帧，Server 按 5 秒超时返回 `504 timeout` 且不触碰文件或启动 Agent；新 Daemon 连接旧 Server（缺 `connection_generation`）时对 `file_request` 按 `generation_mismatch` fail-closed 拒绝。建议先升级 Daemon 再升级 Server。
- 同步更新 `packages/protocol/README.md`、`apps/server/README.md`、`apps/daemon/README.md` 与 `GLOSSARY.md`；S3-2 与 S3-3a/b 直接消费本决定冻结的公共信封、绑定结构、错误码和限制表。
