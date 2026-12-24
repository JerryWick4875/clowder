# Server 中心服务

Server 是浏览器和 Daemon 的统一入口，职责见[整体架构](../../docs/architecture.md)。当前实现了本机首次账号初始化、SQLite 持久账号、HTTPS 同源静态资源与 REST/WSS API、配对邀请、运行环境身份与实时目录。协议版本见[共享协议](../../packages/protocol/README.md)，整体决策见 [ADR-0004](../../docs/adr/0004-sqlite.md)、[ADR-0009](../../docs/adr/0009-https-websocket.md)、[ADR-0010](../../docs/adr/0010-login-and-pairing.md) 和 [ADR-0013](../../docs/adr/0013-pairing-and-environment-identity.md)；提问与审批见 [ADR-0017](../../docs/adr/0017-interaction-approval.md)，外部 token 与 Bearer scope 见 [ADR-0021](../../docs/adr/0021-external-token-authentication.md)。

## 本机首次初始化

`init` 只在本机写入 SQLite 数据库，不监听网络，也没有远程初始化接口。密码从标准输入读取：在终端里无回显输入两次，通过管道时读取第一行；密码不能作为命令行参数，也不会写入日志。数据库已有账号时不会覆盖，默认账号名为 `admin`，数据库文件权限在 Unix 上设为仅当前用户可读写（`0600`）。

```bash
# 在仓库根目录构建 Web 静态资源（serve 需要 apps/web/dist/index.html）
npm run build

# 交互式初始化：按提示无回显输入两次密码
cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin

# 或通过标准输入提供测试密码（不要把真实密码写进脚本或 shell 历史）
printf '%s\n' "$TEST_PASSWORD" | cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin
```

账号名为 1 到 64 个 Unicode 字符，不能包含空白或控制字符；密码至少 8 个 Unicode 字符，最多 1024 字节，保存为 Argon2id 哈希（包含随机盐）。重复初始化返回非零并提示不会覆盖已有账号。

`--database` 指向的 SQLite 数据库使用当前 schema v8（`PRAGMA user_version = 8`），同时保存账号与 owner 当前能力、外部 token、登录会话、运行环境、配对邀请、环境身份、Bot、直聊会话/请求/事件/交互/恢复状态与委派持久表（在既有 v7 14 张表基础上新增 `delegations`、`delegation_events`、`cancel_operations`、`cancel_operation_targets`、`queued_supplements` 共 5 张委派表、14 条 `ON DELETE CASCADE` 外键与 18 个显式索引，`chat_sessions` 保持原有 7 个目标列不变）。邀请代码、认领凭证、Daemon 长期凭据与外部 token secret 只保存 SHA-256 哈希。schema v8 严格校验全部表定义、`chat_requests.references_json`、`delegations.references_json TEXT NOT NULL DEFAULT '[]' CHECK (length(CAST(references_json AS BLOB)) BETWEEN 2 AND 32768 AND instr(CAST(references_json AS BLOB), X'00') = 0)`、状态 CHECK 精确约束与索引唯一性/来源/部分索引/键列及定义，任何约束或去重索引被替换、缺失或添加 DEFAULT 均原样拒绝；schema v7、v6 及更旧数据库按无迁移规则原样拒绝。详见 [ADR-0006](../../docs/adr/0006-delegation-interfaces.md)、[ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md) 与 [ADR-0021](../../docs/adr/0021-external-token-authentication.md)。

- 新数据库由 `init` 在单个 `IMMEDIATE` 事务中直接创建当前 v8 结构并设为 Unix `0600`；重复 `init` 只校验并报告已初始化，不改写文件或权限。
- `serve` 打开数据库时严格校验当前 v8 结构和至少一个账号，不迁移、不创建新表、不改 header，也不修改已有账号或数据；并在监听对外端口之前，先以单个 `IMMEDIATE` 事务将重启前遗留的 `submitting` 请求与 `claimed` 审批收敛为 `uncertain`（原因 `server_restarted`，同时追加 `interaction_resolved` 事件）。委派启动恢复分两阶段、绝不嵌套 SQLite 事务或持锁重入：事务 A 在单个 `IMMEDIATE` 事务内检查终态行的唯一父事件 `chat_events("{delegation_id}:result")`，已有父事件即收敛为 `delivered`，缺失的 `pending`/`delivering` 标记为 `delivering` 候选，原本 `uncertain` 的行保留为本次启动唯一一次受控重试候选；`submitting` 与启动时无活跃连接的 `running`/`waiting` 收敛为 `uncertain(server_restarted)` 并写一次脱敏 `verification_required`（已有更具体的 `uncertain` 原因不覆盖、终态不改）；`result_delivery_state='failed'` 保持原态并脱敏记录；`queued_supplements` 的 `dispatching` 收敛为 `uncertain`。事务 A 提交并释放锁后逐行调用既有 `project_delegation_result_to_parent` 独立事务补投影；helper 失败用新的独立 `IMMEDIATE` 事务把 `delivering` 写为 `uncertain(result_delivery_unconfirmed)`，该写入失败时启动返回错误且在绑定监听端口前退出；原本 `uncertain` 的投递重试失败保持原态且不重复追加 `verification_required`。全部恢复绝不自动重发 child、submit、event 或结果。正常登录和配对写入同一个数据库。
- `serve` 和 `init` 都会拒绝旧版本库（含 #10 的 schema v1）、未知或更高版本、结构不匹配、含非 Clowder 对象、空文件、无关 SQLite 文件，以及符号链接、目录等非常规路径；拒绝时保持文件内容、header 与权限原样。已有文件权限不会被擅自修改。
- 当前只支持 SQLite 默认回滚日志模式，不支持外部 WAL 模式或从 WAL 转换。在任何只读预检和可写打开之前，`serve` 与 `init` 会结合主文件 header 的读写版本及相邻 `-wal`/`-shm` 元数据保守识别 WAL 模式，即使主文件本身看似当前 v6 schema，也会以可操作错误拒绝，且不 checkpoint、不修改或删除主文件和 `-wal`/`-shm` 文件、不改变权限。请保持现有文件原样，并使用尚不存在的新路径重新运行 `clowder-server init` 创建新数据库。
- 当前不提供数据库迁移、回滚或额外的数据库文件：`--database` 只有一个 SQLite 文件，不创建 `<database>.pairing` 或其他配对库，也不使用跨库账号绑定摘要。详见 [ADR-0013](../../docs/adr/0013-pairing-and-environment-identity.md)。

## 配置可信 HTTPS 并启动

浏览器和局域网客户端需要信任服务器证书。请通过自己的 CA、内部 PKI 或 mkcert 等方式签发包含实际访问主机名与局域网 IP 的证书；自签未受信任证书会让浏览器报证书错误，Server 不会回退到明文 HTTP。

```bash
cargo run --locked -p clowder-server -- serve \
  --database ./clowder.db \
  --bind 127.0.0.1 \
  --port 8443 \
  --cert ./cert.pem \
  --key ./key.pem \
  --web-dir apps/web/dist
```

默认监听 `127.0.0.1`，只允许本机访问。要从局域网访问，显式传入 `--bind 0.0.0.0`（或设置 `CLOWDER_BIND=0.0.0.0`），并确保防火墙只放行可信网络；证书需要覆盖你访问时使用的主机名或 IP。`serve` 只接受显式配置的 PEM 证书链和未加密私钥，证书或私钥缺失、不可读、格式错误都会在监听前以可操作错误退出，不会以明文传递凭据。

`serve` 在同一个 HTTPS 地址下提供 `apps/web/dist` 静态资源和 `/api`，静态文件请求会校验路径并限制在构建目录内。启动时会在绑定端口前 canonicalize 现有 Web 根目录、SQLite 数据库和 HTTPS 私钥：如果数据库、其相邻 `-wal`/`-shm`/`-journal` 文件或私钥落在静态根目录内（包括符号链接或路径别名），`serve` 会以可操作错误拒绝启动，避免私有数据被静态路由公开。可切换的配置项如下（命令行参数优先于环境变量）：

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--database <路径>` | `CLOWDER_DATABASE` | `clowder.db` | 已初始化的当前 schema v8 SQLite 数据库（账号/owner 能力、外部 token、会话、配对、目录、Bot、直聊/恢复与委派状态）；旧版本库会被原样拒绝；未初始化时拒绝启动并提示先运行 `init` |
| `--bind <IP>` | `CLOWDER_BIND` | `127.0.0.1` | 监听地址；局域网访问需显式设为 `0.0.0.0` |
| `--port <端口>` | `CLOWDER_PORT` | `8443` | 监听端口；`0` 由系统分配端口并打印实际地址 |
| `--cert <路径>` | `CLOWDER_TLS_CERT` | 无（必填） | PEM 证书链 |
| `--key <路径>` | `CLOWDER_TLS_KEY` | 无（必填） | PEM 私钥 |
| `--web-dir <路径>` | `CLOWDER_WEB_DIR` | `apps/web/dist` | Web 构建目录，必须包含 `index.html` |
| `--session-ttl-secs <秒>` | `CLOWDER_SESSION_TTL_SECS` | `43200`（12 小时） | 登录会话有效期的秒数，必须大于 0 |
| `--pairing-ttl-secs <秒>` | `CLOWDER_PAIRING_TTL_SECS` | `300`（5 分钟） | 配对邀请从创建到认领、批准与完成的有效秒数，必须大于 0 |

## 命令与退出码

```bash
cargo run --locked -p clowder-server -- --help
cargo run --locked -p clowder-server -- --version
cargo run --locked -p clowder-server -- init --help
cargo run --locked -p clowder-server -- serve --help
```

- 无参数、`--help`、`--version` 与子命令 `--help` 写入标准输出并返回 `0`。
- 参数无效、缺少必填配置（如证书/私钥）、数据库尚未初始化或 Web 构建缺失返回 `2`，错误写入标准错误且不回显敏感输入。
- 运行时错误（如端口占用）返回 `1`。
- `--version` 继续输出 `clowder-server <版本> (protocol <协议版本>)`。

## 登录、会话与 API

- `POST /api/auth/login`：公开入口，但要求同源 `Origin`（以及存在时的 `Sec-Fetch-Site: same-origin`），请求体限制为 8 KiB。未知账号与错误密码返回相同的 `401 {"error":"invalid_credentials"}`；同一来源超过 5 次失败尝试/60 秒返回 `429 {"error":"too_many_attempts"}` 和 `Retry-After`，限流表有上限并会清理过期记录。登录响应返回账号名和 `csrf_token`。
- 登录成功后设置会话 cookie：`clowder_session` 使用 `Secure; HttpOnly; SameSite=Strict; Path=/` 和有限的 `Max-Age`；数据库只保存令牌的 SHA-256 哈希。`clowder_csrf` 保存给同源前端使用的 CSRF 令牌（不含 `HttpOnly`，不会用于认证）。
- `GET /api/auth/session`：需要登录，返回当前账号和 `csrf_token`；页面刷新后靠它恢复登录状态。
- `POST /api/auth/logout`：需要登录、同源 `Origin` 和匹配会话的 `X-CSRF-Token`。服务端删除登录会话、清除 cookie，并立即关闭该登录会话的所有已打开 WebSocket；其他登录会话不受影响。撤销结果写入 SQLite，重启服务后旧会话仍被拒绝。
- 除 `POST /api/auth/login` 与 `/api/daemon/*` 外的所有 `/api` 路径经过统一默认拒绝守卫：Browser-only 路径要求登录会话，未登录返回 `401 {"error":"unauthenticated"}`，已登录但路径不存在返回 `404 {"error":"not_found"}`；外部 Bearer 只能进入 ADR-0021 显式登记且具备有效 scope 的路由，其余路径返回 `403 forbidden`。没有远程初始化入口。

### 外部 token 与 Bearer scope

以下 REST 已就绪，供 Web TokenManagement 页面和 CLI device flow 使用。完整认证契约见 [ADR-0021](../../docs/adr/0021-external-token-authentication.md)，device flow 见 [ADR-0025](../../docs/adr/0025-device-flow-cli.md)。

- `GET /api/capabilities`：返回全部已实现 scope（`read_targets`、`write_sessions`、`control_interactions`、`control_stop`、`manage_tokens`、`files`、`bot`、`delegation`），`reserved` 当前为空。Bot 相关接口按 owner 过滤，Bearer 请求需要 `bot` scope；委派相关接口按 owner 过滤，外部 Bearer 发起委派需 `delegation` + `write_sessions`（携带非空 `references` 另需 `files`），查询委派详情、事件、会话委派树与整棵树需 `delegation` + `read_targets`（查看 `references` 另需 `files`）。

### Bot 管理

`POST /api/bots`、`GET /api/bots` 和 `GET /api/bots/{id}` 是 owner-scoped Bot 接口。浏览器请求需要登录和写请求 CSRF，外部 Bearer 请求需要 `bot` scope。所有结果按当前 owner 过滤，跨 owner 或未知 Bot 返回 `404 not_found`。

创建请求字段为 `name`、`environment_id`、`instance_id`、`directory`、正整数 `connection_generation`、`model.provider_id`、`model.id`、`model.variant`，以及可选 `prompt`（最多 4096 字节，不能含控制字符）。响应的 `bot` DTO 返回 `id`、owner 目标字段、`canonical_directory`、模型、`prompt`、`status`、`version`、`deleted_at`、`created_at` 和 `updated_at`。名称为 1–128 个字符，拒绝首尾空白和控制字符，owner 内精确匹配且永久占用。`201` 创建成功，`400 invalid_bot`（含未知字段）、`401` 未认证、`403 forbidden`、`404 not_found`、`409 name_taken`/目标状态错误、`422 invalid_name`/`invalid_prompt`/`invalid_directory`/`model_unavailable` 和 `502 query_failed` 等错误按统一 error DTO 返回。

创建前与写事务内都会复用 target check 在线校验环境归属、active 状态、代次、实例、目录、模型、variant 和能力。`variants` 为空时 variant 必须是 `default`，非空时必须命中目录。校验失败不会落库。schema v8 严格校验包含 `bots` 表、`chat_sessions.bot_id`、`chat_sessions.bot_snapshot` 及 Bot 会话索引，旧库缺少表、列或索引会拒绝启动且不改写原文件。

生命周期写接口（owner + 外部 Bearer `bot` scope；浏览器写请求要求同源 Origin 与 CSRF）：

- `PATCH /api/bots/{id}`：全量替换编辑 Bot。请求体与创建相同，另必填正整数 `expected_version`；省略 `prompt` 等同发送空字符串并清空原值，后续 S4-2 客户端必须始终回传 `prompt`。`enabled` 与 `disabled` Bot 均可编辑且编辑保持原状态（不改变 `status`），成功原子递增 `version` 返回 `200 {"bot": ...}`。Server 先在线重查目标/目录/模型/能力，再在 `IMMEDIATE` 事务中复核 Bearer 撤销/过期/owner 能力、owner、版本、未删除状态（`enabled` 或 `disabled`）、环境 active 归属与 owner 内名称唯一。版本不匹配返回 `409 bot_version_conflict` 且保留较新配置；已删除返回 `409 bot_deleted`。离线、撤销、代次漂移、目标/模型校验失败、缺 scope 或未授权都不落库，原配置与版本保持不变。禁用 Bot 编辑成功后仍保持 `disabled`，仍禁止新提交但历史会话保持可读。`400 invalid_bot`（非法 JSON/未知字段或 `expected_version` 为 0）、`422 invalid_name`/`invalid_prompt` 沿用创建校验。
- `POST /api/bots/{id}/disable` 与 `POST /api/bots/{id}/enable`：请求体 `{"expected_version": <正整数>}`。分别把状态迁移为 `disabled` / `enabled` 并递增版本，返回 `200 {"bot": ...}`；已是目标状态且版本匹配时幂等返回原记录不递增版本。版本不匹配返回 `409 bot_version_conflict`，已删除返回 `409 bot_deleted`。禁用阻止所有新提交（`new_session`、`recent_session`、仅 `session_id` 续聊等，均返回 `409 bot_disabled` 且 `state: "failed"`），但不取消已 `accepted`/运行中的轮次、不改历史 session；启用后可恢复提交且历史 snapshot 仍不漂移。
- `DELETE /api/bots/{id}`：请求体 `{"expected_version": <正整数>}`。只标记软删除（`status: "deleted"`、设置 `deleted_at`、递增版本），不物理删除行、不级联历史会话，返回 `200 {"bot": ...}`。Bot ID 与名称永久占用、不可复用（同 owner 新建同名返回 `409 name_taken`，其他 owner 仍可用同名）；删除后新提交返回 `409 bot_deleted` 且 `state: "failed"`。已删除 Bot 仍保留为 owner 可读记录：`GET /api/bots`、`GET /api/bots/{id}`、`GET /api/bots/{id}/sessions` 和历史会话读取均返回 `200`（DTO 携带 `status: "deleted"` 与 `deleted_at`），但编辑/禁用/启用/再次删除均返回 `409 bot_deleted`。跨 owner 或未知 Bot 一律 `404 not_found`。

### Bot 会话与首次直聊

`GET /api/bots/{id}/sessions` 返回当前 owner 的 Bot 会话，跨 owner 或未知 Bot 返回 `404 not_found`。`POST /api/sessions` 可带 `bot_id` 和 `choice`。`choice` 只能是 `new_session` 或 `recent_session`。新会话会在写入前重新在线校验 Bot 默认目标，并在同一事务写入 `bot_id` 与不可变 `bot_snapshot`。校验失败不创建 session。多会话时 `recent_session` 必须显式提供 `session_id`，省略 `session_id` 仅在恰好一个历史会话时选中，多会话返回 `409 choice_required`，无会话返回 `409 no_session`。`new_session` 不接受目标覆盖字段。续聊读取 session snapshot，Bot 后续配置变化不会漂移。Bearer Bot 提交同时需要 `write_sessions` 与 `bot` 有效 scope，缺少任一 scope 返回 `403 forbidden`，撤销后返回 `401`。禁用和删除分别返回 `409 bot_disabled` 与 `409 bot_deleted`，均带 `state: failed`。幂等键和 request-state 继续复用现有 chat 写链。
- `POST /api/tokens`：浏览器需要 Cookie、同源 Origin 与 CSRF；带 `manage_tokens` 的 Bearer 也可创建。body 为 `{"name":"...","scopes":["read_targets"]}` 或 `{"name":"...","scopes":"all"}`，`201` 返回最小 token DTO 与一次性 `secret`。默认 TTL 300 秒，每 owner 最多 8 个 active token；完整 secret 不在 SQLite、列表、URL、日志或错误体出现，数据库只保存 SHA-256 摘要。
- `GET /api/tokens`：只列当前 owner 的 `id`、`name`、创建快照 `scopes`、`created_at`、`expires_at`、`revoked_at`，不返回 secret。有效权限始终为创建快照与 owner 当前能力的交集；全权选择也是创建时快照。Bearer 创建子 token 还不能超过调用 token 当前有效 scope。
- `POST /api/tokens/{id}/revoke`：成功 `204`，未知/跨 owner `404 not_found`，重复撤销 `409 token_revoked`。撤销后下一次 Bearer 检查立即 `401`，不改写已 accepted 请求状态。Bearer 新发送/重试、stop 与交互回复还在各自权威控制写入的 `IMMEDIATE` 事务内复核撤销、TTL、owner 当前能力与所需 scope；撤销先提交时返回 `401`，不落控制状态也不向 Daemon 入队，控制状态先提交时允许该已建立操作完成既定出站与结算，不伪造 accepted 失败。
- Bearer 与任何浏览器 Cookie 同时出现返回 `401 bearer_cookie_conflict`。Bearer 写操作不要求 Origin/CSRF，但不能访问配对、浏览器 WSS、device confirm 或 `/api/daemon/*`。创建/撤销/校验限流分别为 16 次/60 秒/owner、32 次/60 秒/owner、120 次/60 秒/来源 IP，超限返回 `429 too_many_attempts` 与 `Retry-After`。所有进入外部认证守卫且带 Authorization 的请求都在格式解析前计数，包括格式非法、非 Bearer 与 Bearer/Cookie 冲突，轮换 secret 或格式不能绕过。
- 路由 scope：`manage_tokens` 管理 token；`read_targets` 读取环境/实例/目标并查询会话与事件；`write_sessions` 发起、续聊与重传会话请求；`control_interactions` 回复交互；`control_stop` 停止；`files` 读取会话绑定工作区文件树、文本文件、只读 Git status/diff 及校验/查看委派引用；`bot` 管理 owner-scoped Bot；`delegation` 发起与查询委派（`POST /api/delegations`、`GET /api/delegations/{id}`、`GET /api/delegations/{id}/events`、`GET /api/sessions/{id}/delegations`、`GET /api/delegations/{id}/tree`）。未登记路由对 Bearer 默认拒绝。

### 委派契约与 API（S5-1a，#100）

#### Controller epoch 接管（#112）

`POST /api/delegations/{id}/takeover` 接收严格的 JSON `{ "expected_controller_epoch": <正整数> }`，请求体上限为 4 KiB，未知字段、查询参数和非规范整数均返回 `400 invalid_request`。登录浏览器仍先执行同源 Origin 与 CSRF 校验，Bearer 需要 `delegation` scope。成功响应返回新旧控制者和 epoch，以及 `controller_changed` 事件序号。终态优先返回 `409 already_terminal`，epoch 竞争失败返回 `409 stale_controller_epoch`，跨账号按 `404 not_found` 处理。

委派子会话的 `POST /api/sessions`、`/stop`、`/reply` 和嵌套 `POST /api/delegations` 写入需要 `X-Controller-Epoch`。该请求头在 CSRF/Origin 之后、正文解析、幂等检查和目标探测之前严格解析。普通非委派会话不要求该请求头。五个写端点不启用 CORS，`OPTIONS` 不会获得放行响应。旧控制者后续新写入统一返回 `409 stale_controller_epoch`，已提交操作仍允许 Daemon 结算。

协议冻结下的 legacy WSS 嵌套委派只在外层委派仍为 `parent_session`、epoch 为 `1` 且 controller id 等于父会话 id 时放行。接管后 fail-closed。`LegacyPublicCompat` 只服务受信的旧 Store 调用，不构成 HTTP/WSS 安全边界。

详见 [ADR-0006](../../docs/adr/0006-delegation-interfaces.md)。Server 启用 `delegation` capability scope，提供 3 个 owner-scoped HTTP 端点，并与已认证 Daemon WSS 共享委派调度、配额（最大深度 3、单父会话活跃并发 4、累计 16）、R1 规范化幂等指纹与 `supports_delegation` fail-closed 能力门控：

- `POST /api/delegations`：支持登录浏览器（Cookie + 同源 Origin + CSRF）与外部 Bearer（需要有效 `delegation` + `write_sessions` scope，非空 `references` 额外需要 `files` scope）。请求体上限 `81,920 B`（超限返回 `413 frame_too_large`），`task_text` 上限 `6,000 B`，拒绝未知字段与正文内 `request_key`，必填 `Idempotency-Key` 请求头。按 `(account_id, caller_kind, caller_id, parent_session_id, request_key)` 执行幂等命中（先按持久化引用实时复核 Bearer `files` scope，再校验不含代次的 11 字段 R1 指纹，冲突返回 `409 idempotency_conflict`）。空引用允许父环境离线并仅对目标环境执行 `target_connection_generation` 代次门控与在线校验；非空引用额外在线校验父会话文件/Git 绑定与摘要。收到目标 `delegation_submit_ack(ok=true)` 后，在同一 `IMMEDIATE` 事务原子创建 `chat_sessions`（仅写入既有 7 个目标列）并回填 `child_session_id`。
- `GET /api/delegations/{id}`：支持登录浏览器与外部 Bearer（需要有效 `delegation` + `read_targets` scope），返回当前 owner 的委派详情、双维度状态（`state` 与 `result_delivery_state`）、控制权元信息（`controller_kind`/`controller_id`/`controller_epoch`；其中 `http_token` 时的 `controller_id = token:<token_id>` 仅作不透明标识，绝非 Bearer secret）与 `result_summary`。Bearer 缺少 `files` scope 时省略 `references` 字段（fail-closed）；跨账号或未知委派统一返回 `404 not_found`。
- `GET /api/delegations/{id}/events`：支持登录浏览器与外部 Bearer（需要有效 `delegation` + `read_targets` scope），支持 `after_seq`（`>= 0`）或 `before_seq`（`>= 1`，两者互斥；省略返回最近一页）与 `limit`（`1..=200`，默认 `50`）分页返回每委派 512 条 FIFO 留存窗口内的事件；当 `after_seq > 0 && after_seq < min_available_seq` 时返回 `410 cursor_expired`。
- `GET /api/sessions/{id}/delegations`（S5-4a，#110）：只读整树聚合投影，按 chat session 列出该 owner 下 `parent_session_id == session id` 的根委派树（`roots`，按 `created_at ASC, id ASC` 稳定排序），每棵根树完整嵌套 depth <= 3 的所有孩子（同一排序），不新增 schema/表/索引，也不修改 #100 既有 3 个端点行为。路径 `id` 非法返回 `400 invalid_session`；会话不存在或属于其他账号统一返回 `404 not_found`；匿名返回 `401 unauthenticated`；浏览器 Cookie 按登录账号校验 owner capability；外部 Bearer 需要 `delegation` + `read_targets`（缺任一 `403 forbidden`），账号缺少 `Delegation` capability 也返回 `403 forbidden`。查询参数严格白名单：`limit`（`1..=100`，默认 `20`；非整数/越界返回 `400 invalid_limit`）与 `cursor`（上一页 `next_cursor` 的不透明 base64url 编码，解码后校验 `(created_at, id)`；非法返回 `400 invalid_cursor`）；未知参数、缺失 `=`、重复参数（含重复 `cursor`/`limit`）均返回 `400 invalid_query`，`after_seq` 等不属于本端点的参数同样拒绝。keyset 分页基于不可变 `(created_at, id)`：本页最多 `limit` 个根节点；有下一页时 `has_more=true` 且 `next_cursor` 为本页最后一个根的游标，否则 `has_more=false` 且 `next_cursor=null`；翻页期间新增/更新其他行不会造成已返回根节点重复或漏项。无委派时返回 `{"session_id","roots":[],"has_more":false,"next_cursor":null}`。
- `GET /api/delegations/{id}/tree`（S5-4a，#110）：只读返回该 delegation 所属**整棵** `root_delegation_id` 树（depth <= 3），owner-scoped；`id` 格式非法返回 `400 invalid_delegation`，不存在或属于其他账号返回 `404 not_found`；鉴权与 `GET /api/delegations/{id}` 一致（Cookie 会话按 owner capability `Delegation`，Bearer 需要 `delegation` + `read_targets`）。响应为 `{"root_delegation_id":"dlg_...","tree":<node>}`，从任意子节点查询都解析到同一 root 完整树。
- 树节点 `<node>` 复用 `GET /api/delegations/{id}` 的详情字段（含 `state`、`result_delivery_state`、`result_summary`、`error_code`、`next_action`、`target_snapshot`、`controller_kind/controller_id/controller_epoch`、`child_session_id`/`child_request_id`、时间戳等；`references` 仍仅在含 `files` scope 或浏览器会话时返回，Bearer 缺 `files` 时省略该键；不返回 task 文本、幂等 key、指纹、request key、token secret、原生标识或 stderr/诊断），并额外提供只读 `queued_supplements`、`cancel_operations` 与 `children`：
  - `queued_supplements`：仅该 delegation 行的队列项，按 `seq ASC` FIFO 返回，元素字段固定为 `queue_id`、`seq`、`state`、`text`、`controller_epoch`、`error_code`、`materialized_request_id`、`created_at`、`updated_at`（不返回 `idempotency_key`、`controller_id` 等内部字段）；写入路径对同一 delegation 的活跃队列限制为最多 16 条，历史行保持 FIFO 全量只读投影。
  - `cancel_operations`：与该 delegation 关联的取消操作（同一 owner、同一 `root_delegation_id` 下 `target_delegation_id` 等于该节点，或 `cancel_operation_targets.delegation_id` 命中该节点），按 `created_at DESC, cancel_id DESC` 最多返回最近 20 条（表可增长，超出部分截断）；元素字段为 `cancel_id`、`scope`、`status`、`expected_controller_epoch`、`error_code`（当前 `cancel_operations` 表无该列，固定 `null`）、`created_at`、`updated_at`、`targets`；`targets` 按 `delegation_id ASC` 稳定排序，仅含该 owner 的 `delegation_id` 与 `outcome`（不返回 target 的 `error_code` 或 `idempotency_key`）。
  - `children`：子节点数组，按 `created_at ASC, id ASC` 稳定排序；叶子节点为 `[]`；防御性限制深度 <= 3 并阻断环路/重复节点。无队列/取消/孩子时对应字段为 `[]`。两条只读端点使用 SQLite 只读事务与绑定参数查询（批量按 root 取子树/队列/取消行，避免逐节点无界 N+1），不写库、不追加事件、不探测目标、不下发 Daemon 帧、不重试或推进状态；错误响应只返回统一错误码，不泄漏 SQL/路径/内部诊断。GLOSSARY 无新增术语（词表 N/A）。
- Daemon WSS 委派帧：支持 11 个严格 `deny_unknown_fields` 委派帧（`delegation_call`/`delegation_result`/`delegation_submit`/`delegation_submit_ack`/`delegation_event`/`delegation_event_ack`/`delegation_cancel`/`delegation_cancel_ack`/`delegation_sync_request`/`delegation_sync_batch`/`delegation_sync_done`）；父侧 `delegation_call` 核对父环境与父会话归属及活跃代次，`delegate_task` 同步等待超时后收敛返回有界 `uncertain` 句柄；子终态按单次写入投影到父会话 `chat_events`（事件 ID `<delegation_id>:result`），绝不覆写已结算终态。恢复采用保守 profile：每条 Daemon WSS 连接最多一轮不可复用的委派同步 round，仅在存在 expected cursor 时按 `target_connection_generation ASC, updated_at ASC, id ASC` 选最多 512 个非终态 cursor（`submitting`/`running`/`waiting`/`uncertain`）发送 `delegation_sync_request`（`sync_round_id` 为合法 delegation id，如 `dsync_<24hex>`；空集合不发 request、不建 round、不发空 done；委派 cursor 绝不触发 `daemon_ready.sync_required`，该标志只由普通聊天 `sync_cursors` 决定）；超出行留待后续连接，round 超时使用协议常量 `DEFAULT_SYNC_WAIT_TIMEOUT_SECS=30`（上限 60）并将当前代次仍非终态的行收敛为 `uncertain(sync_wait_timeout)`，同时作废 context。连接 teardown 对匹配 `target_connection_generation` 的当前代次非终态行写 `uncertain(target_disconnected)`，不污染被 4409 替换的新代次。`delegation_sync_done` 只接受当前 round 精确匹配 expected 的 `needs_verification`（wire 六枚举原因；`synced`/缺失/额外/重复/final 前 done 均拒绝且零写入），只有该 done 可在同一 `IMMEDIATE` 事务内原子推进新 generation（回滚时 generation 与 lifecycle 一起回滚），并保留 `supports_delegation` 能力缓存更新；`done(needs_verification)` 写一次脱敏 `verification_required`、绝不写父结果，已 `uncertain` 的行只推进代次、不覆写更具体原因、不重复事件，`submitting + child_confirmed=true` 先物化 child session 再单条 UPDATE 同时写入 `state='uncertain'`、`child_session_id`、`child_confirmed_at` 等字段满足 DB CHECK。生产 `delegation_sync_batch` 无条件零 ACK、零写入（即使带 `verified_delegation_id`）；普通 `delegation_event` 固定按 generation/binding → 512 行窗口 exact duplicate（窗口内完全重复仍精确 ACK，含终态或 `uncertain` 行）→ 严格 `last_daemon_seq+1` 连续 → terminal 单调 → lifecycle `uncertain` guard 的单事务顺序处理，提交后才 ACK；过窗/缺口/回退/冲突零 ACK 零写入，lifecycle `uncertain` 下新的普通事件零写入、不推进高水位、零 ACK 且禁止清除 uncertain。

### 邀请与运行环境目录（浏览器会话）

以下浏览器写操作都需要登录会话、同源 `Origin` 和匹配的 `X-CSRF-Token`，否则分别返回 `401` / `403`。

- `POST /api/pairing/invitations`：创建短期随机邀请（默认 300 秒）。`201` 返回 `{ "invitation": { "id", "status": "pending", "created_at", "expires_at" }, "code": "<256-bit>" }`。邀请代码只在这次响应返回；数据库只保存 SHA-256 哈希，后续列表、日志和 URL 都不会出现代码。
- `GET /api/pairing`：列出邀请状态与候选信息：`id`、`status`（`pending` / `claimed` / `approved` / `expired` / `consumed` / `rejected`）、`device_name`、`system_account`、`created_at`、`expires_at`、`environment_id`。
- `POST /api/pairing/{id}/approve`：只允许批准未过期且已被 Daemon 认领的邀请。批准后仍需 Daemon 在邀请有效期内完成交换；`409 {"error":"invitation_expired"}` 或 `409 {"error":"invitation_unavailable"}` 不授予身份。
- `POST /api/pairing/{id}/reject`：拒绝未完成邀请；拒绝后不能批准或完成，`approve`/`complete` 均返回 `409`。
- `GET /api/environments`：只返回当前登录账号创建配对邀请并完成接入的运行环境目录，每项包含 `id`、`name`、`device_name`、`system_account`、`status`（`online` / `offline` / `revoked`）、`schedulable`。同一设备的不同系统账号、不同设备的同名账号各有独立的稳定 `id`；目录与邀请列表均按当前登录账号隔离（仅该账号创建的配对邀请/已消费邀请），来自同一数据库的 `environments`、`environment_identities` 与 `pairing_invitations`；每项包含 `connection_generation`（在线连接代次，离线为 `null`），连接替换时通过 WSS 目录更新推送。
- `POST /api/environments/{id}/revoke`：仅允许当前登录账号撤销其配对邀请所属的运行环境（同事务校验归属；其他账号返回 `404 not_found` 且不影响连接与等待请求）；本人撤销幂等，数据库撤销与 Broker/Presence 失效在同一代次门锁内完成，失败保留原连接。立即关闭当前在线 Daemon 连接（关闭码 `4403`）、拒绝新连接和重连，目录更新为 `revoked` 且不可调度；其他环境（包括同设备其他账号）不受影响。
- `GET /api/environments/{id}/schedulability`：返回 `{ "environment_id", "status", "schedulable" }`；只有当前活跃连接身份为 `online` 时为 `true`，`offline`/`revoked` 为 `false`。该检查是后续调度（#13）复用的权限 seam，当前不提供任何工具执行入口。
- `GET /api/environments/{id}/instances`：只允许查询当前登录账号可见（由该账号创建的已消费配对邀请所对应）、身份 `active` 且在线（存在当前活跃 Daemon 连接）的运行环境；未获准环境与不存在环境一样返回 `404 not_found` 且不会转发给任何 Daemon。通过该环境的当前 Daemon WSS 请求实际实例目录，返回 `{ "environment": { "id", "device_name", "system_account", "connection_generation" }, "instances": [{ "id", "tool", "tool_label", "system_account", "status" }] }`。Server 核对每个实例标识格式合法且不重复、工具为 `opencode`、实例 `system_account` 与已配对记录一致；`status` 为实际探测的 `available`、`not_installed` 或 `tool_unavailable`。离线/已撤销分别返回 `409 environment_offline` / `environment_revoked`，无 Daemon 连接返回 `503 target_unavailable`。
- `POST /api/environments/{id}/target/check`：需要登录、同源 `Origin` 与匹配 `X-CSRF-Token`，请求体 `{ "instance_id", "directory", "connection_generation" }`（`connection_generation` 必填正整数，缺失/非法返回 `400 invalid_target`）。`instance_id` 必须是合法的单个普通标识（1-64 位字母、数字、`.`、`_`、`-`，不能是 `.` 或 `..`），否则返回 `400 invalid_target`；`directory` 全空白、超过 4096 字符或含控制字符返回 `422 invalid_directory`，其余只判断非空、不做去除空格的改写，原样发送并绑定。Server 把 `request_id`、`environment_id`、`instance_id`、`directory` 一起发给该环境当前 Daemon 连接并核对逐项回显；返回 `{ "target": { "environment_id", "instance_id", "directory", "canonical_directory", "connection_generation" }, "models": [{ "provider_id", "id", "name", "variants", "tools" }] }`。错误映射为 `400 invalid_target`、`404 instance_not_found`（含实例配置账号不匹配）、`422 invalid_directory`、`409 tool_not_installed` / `tool_unavailable` / `login_unavailable` / `environment_offline` / `environment_revoked` / `execution_account_mismatch` / `execution_account_unavailable`、`429 rate_limited`、`502 query_failed` / `target_mismatch`、`503 target_unavailable` / `504 target_timeout`。Presence 与 Broker 的代次注册/释放/撤销与请求登记共享同一代次门锁，连接替换、断开或撤销时等待中的请求立即失败并发出失效通知；撤销还直接失效 Broker 连接而不依赖 handler 退出。目标查询与聊天下发共用同一 Daemon WSS 与统一发送路径：出站队列项携带请求标识与连接代次，发送 future 每次推进时在共享同步代次门锁内核对 Presence/Broker 当前代次、连接失效与尚未开始写入时的请求取消/等待状态，并在同一临界区轮询一次发送，返回 Pending 即释放门锁；尚未开始写入（尚未 poll 过发送 future）的请求在取消/失效时直接丢弃；一旦已开始写入（已 poll 过发送 future，帧可能已进入 WebSocket 编码缓冲），由连接循环持有至写入完成，HTTP 等待者取消或目标请求超时不再终止共享连接，也不会连带取消其他会话任务；仅连接替换/环境撤销/失效通知、真实发送失败或有界写入期限（5 秒）超时终止连接并释放代次，之后不再复用该 socket，旧未写出帧不会经后续 socket 操作刷出；等待方取消的清理同样先取得该代次门锁（统一锁顺序：代次门锁 → 等待表锁），超时借用接收方以保持生命周期有序，因此取消与发送推进不能交错。Daemon 连接使用独立读取循环与写入循环，写入因背压 Pending 时仍持续处理同一 socket 的响应/ACK/事件与心跳存活；心跳与关闭控制帧同样受有界写入期限约束。Server 对模型目录核对 `(provider_id, id)` 唯一性，模型 `name` 与 `variants` 的非空/去首尾空白/长度/控制字符/重复规则，并核对规范目录非空、为绝对路径且不含控制字符，异常返回 `502 target_mismatch`；Server 从配对记录读取 `record.system_account` 作为 `expected_system_account` 填入所有实例列表与目录校验的 Daemon 请求（不接受浏览器指定），Daemon 在探测前核对 Server 预期、本地配对与实际有效 UID 账号三者一致；Broker 在代次门锁与登记/入队临界区内核对 Presence、Broker 与预期代次，不匹配返回 `409 target_generation_mismatch` 且不转发；响应中的 `connection_generation` 始终取请求实际代次（不重读当前代次）；日志只记录不透明环境/请求标识、已校验实例标识、动作与白名单结果类别，不记录目录、未经约束的上游错误文本或凭据。共享帧与绑定细节见 [ADR-0015](../../docs/adr/0015-target-selection.md)。

### Web 直聊（浏览器会话）

详见 [ADR-0016](../../docs/adr/0016-web-direct-chat.md)。以下接口支持浏览器会话；外部 Bearer 按上节 scope 表进入对应读写入口。浏览器写接口同时要求同源 `Origin` 与匹配的 `X-CSRF-Token`，Bearer 写接口不使用 Cookie/CSRF。

- `GET /api/sessions`：只列出当前登录账号且至少含一条非 `failed` 请求的会话（按更新时间倒序；仅失败请求的 ghost 会话保留用于幂等但不列出），含会话/环境/设备/账号/实例/目录/模型与首条消息文本，不生成猜测标题；不保存/返回原生会话标识（映射只留在运行环境 Daemon 本地 SQLite）。
- 会话详情中的归属、请求状态和事件来自同一个 SQLite 读取事务。Daemon WSS 的消息和单帧上限均为 3 MiB + 4 KiB，允许单条 512 KiB 的回复文本经过 JSON 转义。浏览器入站限制保持 64 KiB。
- `GET /api/sessions/{id}`：返回当前账号拥有的会话、请求列表（含状态 `submitting`/`accepted`/`failed`/`uncertain`）、同一读取事务中的权威 `interactions` 与**有界最近一页**白名单事件历史；非所属账号与不存在一样返回 `404 not_found`。事件页默认最多 200 条（按 `seq` 升序），响应字段包含 `events`、`latest_seq`（该会话已持久化的最大序号）、`last_seq`（本页最后一条事件的序号，空页为 0）、`has_more`（在返回页之前是否还有更早事件）与 `next_cursor`（向前取更早页时传给 `before_seq` 的序号；没有更早页为 `null`）。同一读取事务还返回 `pending_interaction_count`（包含 `pending/claimed/uncertain`）、`active_request_id`、`stop_pending`、`needs_verification`、`verification_reason`、`continuation_available`、`continuation_unavailable_reason` 与 `target_capabilities`（`interactions` + 兼容布尔 `supports_interrupt` + 三态 `interrupt_capability: supported/unsupported/unknown`；无当前代次或当前代次尚无权威中断能力声明时为 `unknown`，布尔保持 `false`，停止门控仍 fail-closed）。重连同步（`chat_sync_request` / `chat_sync_batch` / `chat_sync_done` / `chat_event_ack`）与实时事件均在共享代次门锁内按 `(session_id, daemon_seq)` 和 `(session_id, event_id)` 严格幂等去重：重复补发只有 kind 与规范化 payload 完全一致才算 Duplicate，不同内容拒绝且不发送清理 ACK；`chat_event_ack` 只确认精确事件，最高持久化序号只作为重放游标；旧代次和跨环境帧一律拒绝；`chat_sync_done` 仅把仍在 Daemon 挂起的 `pending` 交互重绑到当前代次并按每个已应用会话完整刷新实例能力（含空能力与 `supports_interrupt: false` 的 fail-closed 清零），绝不回退已结算或 `uncertain` 交互；无法确认的轮次记录 `needs_verification` 并保守写入 `terminal(incomplete, error: "needs_verification")`；续聊因映射缺失或绑定漂移被拒时返回 `409`（`session_mapping_missing`/`session_binding_changed`）并持久化独立不可续聊原因。详见 [ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md)。
- `GET /api/sessions/{id}/events`：按 `seq` 查询当前账号拥有会话的事件页，跨账号/未知会话与详情一致返回 `404 not_found`，未登录返回 `401`。查询参数：`after_seq=<非负整数>` 增量读取 `seq > after_seq` 的事件（升序），`before_seq=<正整数>` 向前读取 `seq < before_seq` 的事件（取最近的至多 `limit` 条并按 `seq` 升序返回），两者不能同时提供且不能重复；不传游标时返回最近一页。`limit` 默认 200、合法范围 `1..=500`，越界、非整数或重复参数返回 `400 {"error":"invalid_limit"}`，非法/重复/冲突游标返回 `400 {"error":"invalid_cursor"}`，未知查询参数返回 `400 {"error":"invalid_query"}`。响应为 `{ "session_id", "events", "latest_seq", "last_seq", "has_more", "next_cursor" }`：`has_more` 表示当前方向上是否还有下一页；`next_cursor` 在本页存在下一页时作为同方向下一次请求的游标（`after_seq` 方向为本页最后一条 `seq`，`before_seq`/默认方向为本页第一条 `seq`），否则为 `null`；`last_seq` 是本页最后一条事件序号（空页为 0）。分页读取、归属校验与 `latest_seq` 在一次 SQLite 读取事务内完成，单次响应事件数始终不超过 `limit`。
- `GET /api/requests/{id}`：只读返回当前 owner 的权威 request-state、会话/环境、当前连接代次、`needs_verification` 和 `continuation_available`。它复用现有 `read_targets` scope 与 Store 查询栈，不触发批准、重发、切换账号或扩大 scope。
- `GET /api/sessions/{id}/files/tree` 与 `GET /api/sessions/{id}/files/read`：只读查询已授权会话绑定工作区内的有限深度目录树或常规文本文件（详见 [ADR-0022](../../docs/adr/0022-safe-workspace-file-access.md)）。浏览器会话凭登录 Cookie 访问；外部 Bearer 必须具备有效 `files` scope，缺失返回 `403 forbidden`，Bearer 与 Cookie 冲突返回 `401 bearer_cookie_conflict`，跨账号或未知会话返回 `404 not_found`（`binding: null`）。查询参数：`expected_generation`（必填正整数，与当前活跃 Daemon 连接代次比对，不符返回 `409 generation_mismatch`）、`path`（目录树可选且默认 `""`，读取必填非空相对路径）、`depth`（仅目录树可选，`1..=8`，默认 `8`）；任何未知/重复参数（含尝试覆写 `root`/`environment_id`/`instance_id`/`system_account`）返回 `400 invalid_query`。Server 严格使用持久化 `chat_sessions` 与配对记录构造七维绑定（`account`/`session_id`/`environment_id`/`instance_id`/`system_account`/`connection_generation`/`root`），前置拒绝路径穿越（`400 invalid_path`）与任意 `.git` 组件（`403 git_path_forbidden`），在 `TargetBroker` 共享 `generation_gate` 下执行每会话最多 4 个并发（`429 concurrency_limit_exceeded`）与 5 秒超时（`504 timeout`），请求取消或超时只清理该 `request_id` 并丢弃迟到响应。响应采用统一 `FileEnvelope`（`request_id`/`action`/`ok`/`binding`/`path`/`complete`/`truncated`/`truncation_reason`/`content_kind`/`nodes`/`content`/`size_bytes`/`digest`/`error`），仅完整 UTF-8 文本返回 SHA-256 `digest`，不启动 Agent 且不写文件。
- `GET /api/sessions/{id}/git/status` 与 `GET /api/sessions/{id}/git/diff`：只读查询已授权会话绑定工作区的 Git 状态与固定基线 diff（详见 [ADR-0023](../../docs/adr/0023-safe-readonly-git-access.md)）。复用 S3-1 的 `files` scope 检查、七维 `FileSessionBinding`、跨账号 `404 not_found`（`binding: null`）、每会话 4 并发与 5 秒超时丢弃迟到响应机制。`git/status` 仅接受必填正整数 `expected_generation`；`git/diff` 接受 `expected_generation`、可选 `scope`（`staged` | `unstaged`，默认 `unstaged`，对应固定基线 `head_to_index` / `index_to_worktree`）与可选相对 `path`（前置拒绝路径穿越与 `.git` 组件），拒绝未知/重复或覆写绑定/基线的参数（`400 invalid_query`）。响应采用复用公共信封字段的 `GitEnvelope`，返回 `repo`、`status_entries`（含 `staged`/`unstaged`/`untracked`/`renamed`/`binary`/`submodule`/`invalid_utf8`）、`baseline`、`content` 与完整 UTF-8 diff 的 SHA-256 `digest`（截断/二进制/无效 UTF-8/`git_status`/错误均为 `null`）；Daemon 侧错误按白名单映射（`not_a_git_repository` 422、`git_metadata_outside_root` 403、`git_config_forbidden` 403、`invalid_git_metadata` 422、`git_unavailable` 503、`git_failed` 422），未通过校验的响应返回 `502 target_mismatch`。
- `POST /api/sessions/{id}/stop`：需要登录、同源 Origin 与 CSRF，body 为 `{connection_generation}`。Server 校验账号归属（跨账号/未知会话统一 `404`）、环境在线/活跃、当前连接代次、实例 `supports_interrupt` 与存在无终态的 `accepted` 活跃请求；环境离线/撤销/不可用返回 `409 environment_*`，代次过期返回 `409 target_generation_mismatch`，无中断能力返回 `422 interrupt_unsupported`，无活跃轮次返回 `409 no_active_turn`，均不下发帧也不伪造中断。通过后在现有 `chat_events` 追加 Server 权威 `stop_requested` 事件（不升级 schema）并向同账号 WSS 广播，经 Broker 代次门锁发送绑定 `request_id/session_id/environment_id/connection_generation/expected_system_account` 的 `chat_stop` 并等待 `chat_stop_ack`；停止标记一旦持久化并入队，出站帧由连接写循环独立持有（浏览器取消/刷新只结束等待而不丢弃帧，仅代次替换、撤销或真实传输故障中止）；重复点击幂等返回 `202 {state:"stop_requested", request_id}` 且不重复入队。ACK 只确认已收到/已转交，不把状态改写为 `interrupted`；只有 Daemon 上报且通过白名单校验的 `terminal(interrupted)` 才持久化并广播，自然完成/失败先到时保持 `succeeded`/`failed`，终态同时将未结算交互收敛为 `expired`。ACK 拒绝或发送失败追加 `stop_failed` 清除待确认状态；传输超时保留 `stop_requested` 等待权威终态。终态错误类别白名单包含 `rate_limited`/`quota_exhausted`，Server 不自动重试或切换账号/模型。详见 [ADR-0018](../../docs/adr/0018-stop-status.md)。
- `POST /api/sessions/{id}/interactions/{interaction_id}/reply`：需要登录、同源 Origin 与 CSRF，body 为 `{decision, answer?, message?}`。Server 校验账号/会话/请求/环境/当前代次、实例能力与脱敏规格快照，在 IMMEDIATE 事务中以 `pending → claimed` 条件更新保证多客户端仅一个赢家，再发送 `chat_interaction_reply`；赢家返回 `202 {state:"claimed"}`，竞争输家、重复/过期/终态/旧代次返回 409，非法决定/答案/不支持能力返回 422，跨账号/跨会话/未知交互返回 404。claimed/resolved 事件向同账号浏览器 WSS 广播；匹配 ACK 后按白名单 outcome 结算，20 秒超时或传输结果不明为 uncertain，绝不回退 pending 或伪装已授权。自由文本回答不持久化，详情只保留选项 label 或自定义回答字符数。详见 [ADR-0017](../../docs/adr/0017-interaction-approval.md)。
- `POST /api/sessions`：发送首条消息或续聊。首条消息请求体包含 `request_id`、`environment_id`、`instance_id`、`directory`、`canonical_directory`、`connection_generation`、`model {provider_id,id,variant}`、`text`；续聊包含 `request_id`、`session_id`、`connection_generation`、`text`。`request_id` 为浏览器生成、16–128 位字母数字/`-`/`_` 的稳定请求标识。Server 在发送边界再次核对环境归属、身份 `active`、在线、连接代次与目标格式，通过当前代次门锁向 Daemon 发送 `chat_submit` 并等待 `chat_ack`；所有已有请求分支及首次续聊带 `session_id` 的请求均核对文本、会话与提供的完整目标绑定，不一致返回 `409 request_conflict`、不创建请求记录且不下发；接受后返回 `202`（同一 `request_id` 重传返回同一条持久化会话/请求且不重复下发），确定失败返回 `state: "failed"`，提交中返回 `state: "submitting"`，`uncertain` 经条件更新只允许一个重试者重新下发；Daemon 返回 `request_in_progress` 或 `request_unverified` 时按 `uncertain` 结构化返回并保留请求 ID，ACK 的会话绑定错误由 Broker 统一按 `target_mismatch` 保持不确定，Broker 并校验 ACK 的 `ok`/`error` 组合（缺失/未知错误或矛盾字段归 `InvalidResponse` 保持不确定）；每次下发分配独立 `attempt_id`，状态转换与取消收尾同时校验该标识；仅在确认请求已离开本次 `submitting` 状态后才解除取消守卫职责，其他异常返回路径按当前 attempt 条件收尾为 `uncertain`，收尾失败记录安全类别 `request_settlement_failed` 并返回结构化 uncertain；HTTP 等待任务被取消时只把属于同一 attempt 且仍 `submitting` 的请求条件更新为 `uncertain(request_cancelled)`；状态条件更新未命中时重读持久状态，禁止 `accepted` 被迟到失败/超时或旧 attempt guard 覆盖；Server 维护活动下发尝试集合，存储恢复后同 ID 重传若旧 attempt 已退出则按 `request_id + attempt_id + submitting` 条件收敛为 uncertain 再走唯一重试权，禁止按时间重新下发活跃请求；已开始写入 WSS 的聊天下发与目标查询统一由连接循环独立持有，浏览器取消只结束等待而不中止连接（撤销/代次失效/真实发送故障或有界写入超时仍中止）；独立读取循环保证写入 Pending 期间仍可处理 ACK/响应/事件。Server 校验终态组合语义（succeeded 必须无 error），并拒绝已产生终态后的矛盾/重复终态；认证/环境/会话/请求/代次校验通过的 Daemon 执行事件在同一事务内将对应 submitting/uncertain 请求条件更新为 accepted 并清除提交错误，绝不覆盖 failed，已 accepted 不可降级。进程重启后 `serve` 在监听前原子将遗留 `submitting` 请求与 `claimed` 审批收敛为 `uncertain(server_restarted)`（见 [ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md)）；运行中仅在确认旧 attempt 无活动执行者后于同 ID 重传时条件收敛。Server 按持久化请求顺序决定 `allow_create_session` 并通过协议下发，续聊缺失本地映射时 Daemon 返回 `session_mapping_missing`。Server 只接受经认证的当前 Daemon 连接代次发出、环境/会话/请求关联一致且请求非 `failed` 的白名单 `chat_event`，先校验标识格式再写日志，持久化后推送给会话所属账号的浏览器 WSS；广播 lag 时发 `chat_resync`；断流/未知事件不能变成成功。日志只记录不透明请求/会话/环境标识、实例标识与白名单结果/错误类别，不记录文本、目录或凭据。
- **聊天引用（#94）**：`POST /api/sessions` 可选 `references` 数组（最多 8 项、单项规范化 JSON ≤ 8 KiB、总规范化 JSON ≤ 32 KiB；仅该路由的 `DefaultBodyLimit` 提升到 80 KiB，其他路由保持 8 KiB）。HTTP 入口使用独立严格 DTO，顶层与嵌套 `binding` 均拒绝未知字段；`reference` 的 `file` 要求非空相对路径且 `diff_scope`/`baseline` 为 null，`diff` 要求 `diff_scope`=`staged`/`unstaged` 且 `baseline` 匹配，`digest` 为完整 UTF-8 内容的 64 位小写 SHA-256；相同逻辑目标 `(kind, path, diff_scope)` 重复返回 `409 request_conflict`，规范化排序元组在 Rust/TypeScript 间一致（`diff` < `file`，generation 数值序，null 字段固定保留）。仅已有持久化且非 ghost 会话（含有效 Bot `recent_session`）允许非空引用；普通新会话、Bot `new_session` 与 ghost 在触达 Daemon 前返回 `409 request_conflict`。Server 与 Daemon 双重核对七维/六维绑定及完整内容摘要：Server 串行逐项（最多占一个 file/Git 并发槽、首错中止、20 秒总预算）在线校验后持久化；带引用请求、历史 request/idempotency 命中与 uncertain/stale submitting 重试均要求 Bearer 同时具备 `write_sessions` +（适用时 `bot`）+ `files`，缺少 `files` 的 Bearer 读取 `GET /api/sessions/{id}` 与 `GET /api/requests/{id}` 时省略 `references` 字段。`ChatSubmit` 增加 `references`，旧 Daemon 无 `X-Clowder-Daemon-Capabilities: chat_references` Upgrade 头（或含未知 token）时 Server 返回 `409 tool_unavailable` 且不下发；能力位随连接代次原子替换和失效。能力判定区分三态：仅当前 generation 在线连接明确不支持时返回 `tool_unavailable`；离线/换代分别走 `environment_offline`/`target_generation_mismatch` 或 dispatch 的 `uncertain` 恢复分支，不把 `uncertain` 重放误标 `failed(tool_unavailable)`。幂等/request_id 命中在比较 fingerprint 前按持久化引用/Bot 会话实时复核 `Files`/`Bot` scope（空能力集合 fail-closed 返回 403 forbidden），避免权限 Oracle。引用请求/响应不保存或返回文件内容、快照、inode、Git object 或原始诊断；`references_json` 损坏或非规范化时投影省略 `references` 字段（fail-closed，不返回空数组伪装无引用）；Daemon 二次核对失败折叠到既有 `ChatAck.error` 白名单且绝不映射为 `session_binding_changed`/`session_mapping_missing`。`POST /api/sessions` 畸形 JSON 或 HTTP DTO 未知字段走 `JsonRejection` 路径，返回 `400 {"error":"invalid_request"}`（无 `state` 字段；>80 KiB 返回 `413 payload_too_large`），区别于可解析但规范化引用 >32 KiB 的 `400 {"error":"invalid_request","state":"failed"}`。跨 generation 的 `uncertain` 重试中，Daemon 对从未收到的旧 generation 引用重放会在二次核对时返回 `request_conflict`（`binding.connection_generation != outbound.server_generation`），请求以 `409 {"error":"request_conflict","state":"failed"}` 收敛；客户端需使用新的 `request_id` 新建请求，不要重复重试同一 `request_id`（供 #98 消费）。详见 [ADR-0028](../../docs/adr/0028-chat-references-wire-and-schema.md)。
- `Idempotency-Key` 可选但建议由 CLI 总是发送。Server 按 `(owner, key)` 持久化 chat request 映射，fingerprint 包含会话、目标、代次、模型、文本与规范化引用。相同 key 与 fingerprint 返回原请求，参数改变返回 `409 idempotency_conflict`，并发命中也不会额外下发。`chat_idempotency` 及索引属于当前 schema v8 的完整结构，由 `init` 创建、由 `serve` 严格校验，缺表的旧库原样拒绝启动。映射随所属 chat request 级联清理。

### CLI device flow

- `POST /api/device/flow` 接收 `{client_name, scopes?}`，返回一次性 `device_code`、`user_code`、确认页地址、300 秒过期时间和轮询间隔。
- `POST /api/device/flow/poll` 接收 `{device_code}`，返回 `pending`、`denied`、`cancelled`、`expired`、`consumed` 或一次性的 `authorized`。`authorized` 才包含完整 token secret。
- 登录浏览器以同源 Origin、Cookie 和 `X-CSRF-Token` 调用 `POST /api/device/flow/confirm`，接收 `{user_code, decision, scopes?}`。Bearer 请求始终返回 `403 forbidden`。
- `GET /api/device/flow?user_code=...` 只向登录浏览器展示 client name、requested scopes 和有效期，不接收 device code。
- `POST /api/device/flow/cancel` 只允许仍为 pending 的 device code 取消。create/poll/cancel 按来源 IP 分别限制为 30/120/30 次每 60 秒，confirm 复用 owner token 创建限流。超限返回 `429 too_many_attempts` 和 `Retry-After` 窗口剩余秒数（1–60）。

### 配对与 Daemon WSS（不依赖浏览器 cookie）

Daemon 端点绕过浏览器会话守卫，但不能使用浏览器 cookie 认证；邀请代码只放在 HTTPS 请求体，长期凭据只放在 WSS `Authorization: Bearer <credential>` 请求头。

- `POST /api/daemon/pairing/claim`：请求体 `{ "invite", "device_name", "system_account" }`。在一个 `IMMEDIATE` 事务内把未过期的 `pending` 邀请原子保留为 `claimed`，并记录候选设备和系统账号。只有被接受的请求者会收到一次独立的 256 位随机 `claim_credential`（响应 `{ "status": "claimed", "claim_credential": "..." }`）；数据库只保存它的 SHA-256 哈希。重复/并发认领、过期、已拒绝或已消费返回 `404`/`409` 且不返回认领凭证；设备名与系统账号会做长度和字符校验。
- `POST /api/daemon/pairing/status`：请求体 `{ "claim_credential" }`，按认领凭证的哈希查找对应邀请并返回有效状态（过期在读取时计算为 `expired`）。原邀请代码、错误凭证或跨会话凭证返回 `400`/`404`。
- `POST /api/daemon/pairing/complete`：请求体 `{ "claim_credential" }`。仅在对应邀请 `approved` 且未过期、且尚无环境绑定时，于同一 `IMMEDIATE` 事务内创建运行环境行、签发独立的 256 位凭据并只保存哈希、把邀请标记为 `consumed`，并在这一次响应中返回 `{ "environment_id", "credential", "device_name", "system_account" }`。重复完成或使用其他会话/原邀请代码都不会产生第二个环境或第二份凭据。
- `GET /api/daemon/ws`：需要 `Authorization: Bearer <credential>`；未知、已撤销或仅持有浏览器 cookie 的连接在握手时返回 `401`。握手成功后服务端先发送 `{"type":"daemon_ready","protocol":1,"environment_id":"...","connection_generation":<正整数>}`（该环境存在持久化会话时同时附带 `"sync_required":true` 并紧随发送 `chat_sync_request`；旧端忽略可选字段）。服务端按当前活跃连接代次核对状态：较新连接替换旧连接时旧连接以 `4409` 关闭，旧连接结束不会把新连接状态覆盖为离线；环境撤销时以 `4403` 关闭，重连被 `401` 拒绝。双方每秒发送文本 `ping`、以 `{"type":"pong"}` 应答；服务端在约 3 秒内没有收到任何响应/数据时以 `4408` 关闭连接并将环境从可调度列表移除。

### 浏览器 WebSocket

- `GET /api/ws`：WSS 握手要求登录、同源 `Origin`（以及存在时的 `Sec-Fetch-Site: same-origin`）。连接建立后先发送 `{"type":"ready"}`，随后立即发送当前 `{"type":"directory","environments":[...],"invitations":[...]}` 快照（首次连接与重连都直接取得正确快照，不依赖 REST 竞态）；邀请或目录发生变化时向每个已登录浏览器连接推送新的完整快照（结构同上述 REST 响应，不含邀请代码或凭据），支持 `ping`/`pong`。退出登录、会话过期或服务端轮询发现会话无效时以 `4401`（`session_revoked`）关闭；存储故障时 REST 返回 `500 {"error":"internal_error"}`，已建立连接以 `1011` 关闭以便重连。配对/目录写入失败返回 5xx，不伪装成 401。

响应带有 CSP、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer` 和 HSTS 等安全头。日志只记录事件类别和数字/随机环境或邀请编号，不记录密码、cookie、邀请代码、Daemon 凭据或请求体。数据库只保存邀请与 Daemon 凭据的 SHA-256 哈希。

## 检查与测试

```bash
just check apps/server
cargo test --locked -p clowder-server
```

集成测试会启动真实的 `clowder-server` 子进程，使用临时 SQLite、临时 CA/证书、临时 Web 目录和测试账号，覆盖首次初始化与 Unicode 计数规则、密码不落盘明文、schema 版本保护、单一当前 v6 schema 且无额外数据库文件、旧 v5/v4/v1/无关/结构不匹配/符号链接数据库原样拒绝、当前 v6 主文件叠加未 checkpoint 的 WAL 更高版本时保持主文件、`-wal`/`-shm` 文件及权限原样拒绝、静态根目录与数据库/私钥重叠及符号链接别名、默认回环与 `0.0.0.0`、证书错误、未登录拒绝、统一登录错误、限流、存储故障 5xx/1011 与退出撤销失败、会话过期、退出撤销打开的 WebSocket、重启持久化、日志脱敏、静态文件路径穿越/符号链接逃逸，以及配对邀请的创建/认领/批准/拒绝/过期/并发竞争/一次性消费、候选与目录 WSS 推送、两个独立浏览器会话同见目录、旧连接关闭不覆盖重连状态、独立凭据撤销、认领凭证与原邀请代码/跨会话隔离、离线/已撤销不可调度、WSS 静默断开检测、旧代次关闭不影响新代次、首次/重连目录快照和秘密不出现在日志、列表与 URL；`session_recovery` 还覆盖事件游标有界分页与 `after_seq`/`before_seq` 连续补齐、跨账号与非法游标/上下界拒绝、长会话中详情事件页之外的待办/停止/活跃状态一致性、首浏览器断开后后台继续与第二登录恢复历史/待办/续聊沿用同一会话，以及重启收敛、重连同步去重与精确事件 ACK、低序号缺口补发、快照终态事务恢复、能力刷新清零与待核对降级。`token_auth` 还覆盖一次性 secret 与摘要落库、owner scope 交集、全权快照、mint 防提权、Bearer/Cookie 互斥、CSRF、逐路由 allow/deny、Daemon/device confirm 隔离、撤销立即生效且 accepted 不降级、多账号隔离、active 上限、格式轮换不可绕过的限流和并发创建/撤销竞态。Server lib 测试另枚举完整注册路由的 scope/拒绝策略，并以真实 Store/handler/Broker 和确定性 barrier 驱动撤销与 stop、交互回复、新发送，断言撤销先提交时返回 401、不落控制状态且无 Daemon 出站。
