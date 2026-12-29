# ADR-0013: 配对邀请、运行环境身份与实时目录

- 状态：proposed
- 日期：2026-12-17

## 背景

[ADR-0010](0010-login-and-pairing.md) 要求首次接入使用短期一次性邀请，由已登录用户核对设备和系统账号后确认，并为每个运行环境签发独立、可撤销的身份；Daemon 不能持有用户登录密码。#10 已经建立 HTTPS 登录、浏览器会话、同源 WSS 与受保护的 SQLite schema v1，但还没有配对、运行环境身份和实时目录。本决策落实 #7 AC02（ticket #11），只接入权限，不提供工具发现或执行入口（留给 #13）。

## 决策

### 邀请与配对状态机

- 已登录用户在 Web 创建 256 位随机邀请。邀请代码只在创建响应返回一次供页面展示；Server 数据库只保存 SHA-256 哈希，日志、邀请列表、URL 和持久化记录不保存明文。
- 邀请有有效期（`--pairing-ttl-secs` / `CLOWDER_PAIRING_TTL_SECS`，默认 300 秒），过期在读取和每个状态转换时计算。
- Daemon 从标准输入读取邀请，以 HTTPS JSON 请求体提交设备名与系统账号（`claim`）。认领在 SQLite `IMMEDIATE` 事务内把未过期 `pending` 原子改为 `claimed`，并只为被接受的请求者返回一次独立的随机认领凭证；数据库只保存该凭证的 SHA-256 哈希并绑定到对应邀请。并发认领只有一个成功，失败者不获得认领凭证。
- 已登录用户通过同源浏览器接口查看候选设备和系统账号并批准（`approve`）或拒绝（`reject`），写操作要求登录会话、同源 `Origin` 和匹配的 `X-CSRF-Token`。
- 后续 `status`/`complete` 只用认领凭证认证，并核对哈希、邀请有效期、状态及是否已有对应环境；原邀请代码、错误或跨会话凭证都不能领取长期身份。批准只记录决定，不创建运行环境。Daemon 在邀请有效期内调用 `complete`，Server 在同一 `IMMEDIATE` 事务内创建稳定的环境行、签发独立凭据、只保存哈希并把邀请标记为 `consumed`，凭据仅在该次响应返回。竞争完成、重复完成、拒绝、过期或撤销都不会产生第二个环境或第二份凭据。
- 状态值为 `pending`、`claimed`、`approved`、`consumed`、`rejected`、`expired`。拒绝/过期/重放/竞争失败均不授予调度权限。

### 运行环境身份与目录

- 每个运行环境在配对完成时获得独立的随机稳定标识；设备名与系统账号仅作展示与人工核对，跨设备同名账号、同机不同账号各自独立，重连、服务重启和换浏览器不改标识。
- Server 只保存 Daemon 凭据的 SHA-256 哈希。Daemon 在 WSS 握手使用 `Authorization: Bearer <credential>`，不使用浏览器 cookie，也不把凭据放入 URL；浏览器 cookie 不能打开 Daemon WSS，Daemon 凭据也不能访问浏览器 REST。
- Daemon 以 `--ca-cert` 指定的 PEM CA 验证 HTTPS/WSS 服务器证书与 URL 主机名，两条 TLS 栈都以该显式 CA 为唯一信任前提，不额外信任平台或内置根证书；缺少可信 CA、证书不匹配或主机名不匹配都会在认领/连接前失败并停止重试。只接受 `https://主机:端口` 源地址，不跟随重定向、不走代理。
- 长期凭据默认保存在独立受限的本地状态目录（`--state-dir` / `CLOWDER_DAEMON_STATE_DIR` / `$XDG_STATE_HOME/clowder/daemon` / `~/.local/state/clowder/daemon`）；Unix 下目录 `0700`、`identity.json` `0600`，原子写入，读取时拒绝权限过宽文件。该文件不防御同一系统账号下可读文件的进程。
- 在线状态由内存中的当前活跃连接代次决定，不持久化为真值。Server 与 Daemon 对 Daemon WSS 做有界存活检测：双方每秒发送文本 `ping` 并期待 `{"type":"pong"}` 或其他数据，约 3 秒未收到任何响应/数据时关闭/重连，Server 将环境从可调度列表离线。新连接替换旧连接时旧连接以 `4409` 关闭，旧连接结束只在自己的代次仍是当前代次时移除状态；因此较旧连接结束不会覆盖后重连状态。撤销时数据库标记 `revoked`、以 `4403` 关闭当前连接并拒绝后续握手和重连。
- 浏览器 WSS 在 `ready` 后立即推送当前完整 `directory` 快照（首次连接与重连都能直接取得正确状态），并在邀请或目录变化时继续推送，两个独立浏览器会话同时收到；前端丢弃发起于更早 WSS 更新之前、晚到的 REST 响应，避免旧 REST 覆盖实时目录。REST `/api/environments` 与 WSS 目录包含 `device_name`、`system_account`、`status`（`online`/`offline`/`revoked`）与 `schedulable`。离线与已撤销均为不可调度。
- Server 暴露 `GET /api/environments/{id}/schedulability` 作为权限 seam；内部只在数据库身份为 `active` 且当前活跃连接存在时允许调度。当前没有工作下发或工具执行入口。

### 单 SQLite 数据库与无迁移（#11 时为 schema v2）

- **单一数据库文件。** `--database` 指向的 SQLite 文件保存全部状态。本决策（#11）把 schema 从 v1 升为 v2：在既有 `accounts`、`login_sessions`、`environments` 之上新增 `environment_identities`、`pairing_invitations` 及对应索引（`idx_environment_identities_credential`、`idx_pairing_invitations_token`、`idx_pairing_invitations_claim_token`、`idx_pairing_invitations_created`），`PRAGMA user_version = 2`。邀请代码、认领凭证与 Daemon 长期凭据只保存 SHA-256 哈希，不保存明文。
  - **当前版本指针。** 当前 Server schema 已由后续 ADR 扩展为 v6（`PRAGMA user_version = 6`）：[ADR-0016](0016-web-direct-chat.md) 从 v2 升到 v3，新增 `chat_sessions`、`chat_requests`、`chat_events`；[ADR-0017](0017-interaction-approval.md) 升到 v4，新增 `chat_interactions`；[ADR-0020](0020-server-recovery-reconnect-sync.md) 升到 v5，新增 `chat_session_recovery` 以及 `chat_events` 的 `daemon_seq`、`event_id` 列和两条部分唯一去重索引；[ADR-0021](0021-external-token-authentication.md) 升到 v6，新增 owner 当前能力与 `external_tokens`。
  - **当前对象清单。** 共 11 张表和 11 个具名索引（含上述两条部分唯一去重索引）；完整表名、索引名与约束定义以 [apps/server/README.md](../../apps/server/README.md) 和 `apps/server/src/db.rs` 为准，后续版本按该处维护，不在本 ADR 重复清单。
- **由 `init` 直接创建对应版本的完整结构（不迁移）。** 在 #11 时，新数据库由 `init` 在单个 `IMMEDIATE` 事务中直接创建完整 v2 结构并设为 Unix `0600`；已有有效 v2 数据库重复 `init` 只报告已初始化，不改写文件或权限。`serve` 启动时校验当时 v2 结构与至少一个账号，不创建表、不改 header、不修改已有账号或数据；正常登录和配对按设计写入同一数据库。该原则沿用至今：当前 `init` 在单个 `IMMEDIATE` 事务中直接创建对应版本的完整结构，`serve` 严格校验该版本（含聊天表定义、状态 CHECK 与索引的精确定义）和至少一个账号，并拒绝旧版本或未知版本，详见 ADR-0016、ADR-0017、ADR-0020、ADR-0021 与 `apps/server/README.md`。
- **严格校验与保守拒绝。** `init` 和 `serve` 拒绝旧版本（例如 #10 的 v1）、未知或更高版本、空文件、无关 SQLite 文件、结构不匹配或含非 Clowder 对象的数据库，以及符号链接、目录等非常规路径；被拒绝时保持文件内容、header、表与权限原样，不写入任何 schema 变化，不删除或改写其他对象。已有文件的权限不擅自修改。`serve` 在打开数据库前先校验 Web 构建、私有路径与 TLS 配置；数据库及其同名的 `-wal`/`-shm`/`-journal` 文件不能位于公共 Web 静态根内（含符号链接与路径别名）。
- **Server 当前阶段使用默认日志模式。** 本阶段 Server 的 SQLite 数据库使用默认回滚日志模式，不启用 WAL（不预先限制未来 Daemon 的本地存储）。Server 当前不支持外部 WAL 模式或从 WAL 转换：`init` 与 `serve` 在只读预检和可写打开之前，结合主文件 header 的读写版本及相邻 `-wal`/`-shm` 元数据保守识别 WAL；检测到后以可操作错误拒绝，并保持主文件、`-wal`/`-shm` 文件和权限原样，不触发 checkpoint，也不删除这些文件。保持现有文件原样，并使用尚不存在的新路径运行 `init` 创建新数据库。
- **没有额外的数据库文件、账号绑定摘要或迁移。** 不创建 `<database>.pairing` 等第二个数据库，也不在数据库中保存跨库账号绑定摘要。当前发布前阶段不提供旧库迁移或回滚流程：新的部署直接以 `init` 创建当前版本数据库，旧库保持原样并被拒绝。所有验证只在隔离临时目录中使用临时证书、账号和数据库完成，不触碰真实数据。

## 备选方案

- **共用长期令牌或把用户密码交给 Daemon**：违背 ADR-0010 的独立撤销要求，泄露单个环境会暴露全部环境或用户账号。
- **在浏览器里直接显示/保存 Daemon 长期凭据**：让浏览器成为长期凭据持有者，扩大泄露面；本方案让凭据只经 HTTPS 完成响应送到 Daemon，浏览器永远看不到。
- **批准时立即创建环境并保存可再次读取的明文凭据**：Server 需要临时或长期保存明文凭据，且 Daemon 中途退出会留下无主环境；本方案把环境创建、凭据签发和邀请消费合并到一次完成事务。
- **保留 #10 的 schema v1 并新增相邻配对库**：需要派生私有文件、跨库账号绑定摘要与两库关系维护，增加额外关联与备份路径；当前发布前明确不需要兼容旧库，因此 #11 改用单一的 schema v2，后续版本扩展沿用同一单文件与无迁移规则。
- **保留 v1 → v2 自动迁移与回退流程**：发布前无需兼容旧数据，迁移会引入额外的不可逆升级、回滚与备份承诺；当时由 `init` 直接创建 v2，旧版本库原样拒绝；后续版本沿用同一规则，由 `init` 直接创建对应版本的完整结构，旧版本库原样拒绝。
- **把在线状态写入 SQLite**：进程崩溃会留下过期的“在线”行；在线状态由当前连接代次在内存中维护，数据库只持久化撤销等真值。

## 影响

[ADR-0041](0041-lan-http.md) 补充了浏览器访问规则。双入口允许 HTTP 浏览器创建和确认一次性邀请，Daemon 仍全程校验证书并使用加密连接。

- 与既有文档/ADR 的关系：与 [ADR-0003](0003-server-and-daemons.md)、[ADR-0004](0004-sqlite.md)、[ADR-0009](0009-https-websocket.md)、[ADR-0010](0010-login-and-pairing.md) 无冲突。ADR-0004 规定 Daemon 用本地 SQLite 保存执行记录和待回传结果；本 ticket 尚无执行记录，因此 Daemon 目前只在受限文件中保存身份凭据（符合“独立且受限的本地存储”）；#13 引入本地执行记录时应使用独立 Daemon SQLite 数据库。Server 的账号、会话与配对状态按本决策放在同一个 SQLite 文件中（#11 时为 schema v2，后续版本扩展见 ADR-0016、ADR-0017、ADR-0020 与 `apps/server/README.md`）。ADR-0010 提到离线节点无法立即获知撤销：本 ticket 没有离线工作执行，Daemon 断线时持续重连，重连后凭据被拒或收到 `4403` 即停止；#13 若允许离线继续已有工作，必须另行限制授权范围和有效期。
- [ADR-0012](0012-rust-workspace.md) 约定协议版本只用于本地诊断、握手差异留待首次接入协议确定；本决策把 `PROTOCOL_VERSION` 保持为 1，并在 `daemon_ready` 握手核对该值，不一致时 Daemon 停止连接，属于按原约定补全，不冲突。
- ADR-0009 的重连序号补发与写操作核对针对调度消息；本 ticket 只实现连接身份和目录状态核对，工作消息序号与补发作为 #13 的对接契约。
- Web 复用 `@clowder/ui` 现有组件（Button、Badge、Empty、Input、Switch、AlertDialog），只增加创建邀请、候选确认、目录状态与撤销、失败提示，不提供工具执行入口。
- 后续 #13 应在服务端使用同一运行环境身份与 `schedulability` 检查后再经当前活跃 Daemon WSS 下发工作，并在 Daemon 端重新核对本地权限、资源与参数。
