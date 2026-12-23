# ADR-0028：聊天引用 wire、能力通告与 Server v7 / Daemon v4 schema

- 状态：accepted
- 日期：2026-12-23
- 关联：[ADR-0016](0016-web-direct-chat.md)、[ADR-0022](0022-safe-workspace-file-access.md)、[ADR-0023](0023-safe-readonly-git-access.md)、[ADR-0026](0026-cli-chat-submit-idempotency.md)、[ADR-0027](0027-bot-schema-and-owner-scope.md)

## 背景

S3 需要允许用户把安全文件预览或只读 Git diff 作为聊天引用提交，同时保证引用完整、可核对、不可重放陈旧 `submitted` 之外的持久化差异，且不把文件内容、快照、inode、Git object、原始路径诊断或凭据写入请求、响应或日志。`PROTOCOL_VERSION = 1` 必须保持，旧 Daemon 无引用能力时不能悄悄降级执行。

## 决策

### 统一 wire 与规范化（`packages/protocol`）

- 新增 `ReferenceKind { File, Diff }` 与 `ChatReference { kind, path, digest, binding: FileSessionBinding, diff_scope: Option<GitDiffScope>, baseline: Option<String> }`，不使用 `skip_serializing_if`，`null` 字段始终存在。`ChatSubmit` 增加 `#[serde(default)] references: Vec<ChatReference>`。
- 结构校验：`file` 非空相对路径且 `diff_scope`/`baseline` 为 null；`diff` 要求 `diff_scope` 存在且 `baseline == diff_scope.baseline_str()`，空 path 表示整仓 diff；`digest` 为完整 UTF-8 bytes 的 64 位小写 SHA-256。路径沿用 `validate_relative_file_path`（拒绝空段、`.`、`..`、前后 `/`、反斜杠、控制字符、NUL、`.git` 组件；≤4096 bytes、≤64 段）。0 字节完整文本接受空字节摘要。
- 限制：最多 8 项、单项规范化 UTF-8 JSON ≤ 8 KiB、总数组 ≤ 32 KiB；先拒绝逻辑目标 `(kind, path, diff_scope)` 重复（即使 digest 不同也返回 `409 request_conflict`），再按槽位 `(kind.as_str(), path, diff_scope.unwrap_or(""), baseline.unwrap_or(""), digest, binding.account, session_id, environment_id, instance_id, system_account, connection_generation 数值序, root)` 排序；排序后的数组是唯一持久化、fingerprint、投影与重放形式。
- HTTP 入口在 `apps/server/src/server.rs` 使用独立 `deny_unknown_fields` DTO（顶层与嵌套 `binding`）；协议层 `FileSessionBinding` 保持非 HTTP 帧的向前兼容。

### 能力通告与兼容

- 保持 `PROTOCOL_VERSION = 1`。Daemon 在 `connect_once` 构造 WSS Upgrade 请求时发送 `X-Clowder-Daemon-Capabilities: chat_references`；Server 在 `daemon_websocket` 按 allowlist 解析并传给 `TargetBroker`，写入当前 `ConnectionEntry.supports_chat_references`。缺头/未知 token 为 false；连接替换、generation gate、断开和失效时能力位随 connection entry 原子更新，不沿用旧连接的 true。`DaemonReady` 不承载能力通告。
- Server 仅在非空引用时要求该位为 true；旧 Daemon 返回 `409 tool_unavailable` JSON 且不下发 `ChatSubmit`；无引用请求保持既有兼容。伪 Daemon 测试通过 Upgrade header 模拟新旧连接。
- **三态能力判定与恢复语义**：`TargetBroker::supports_chat_references(env, generation)` 返回 `Result<bool, TargetError>`：`Ok(true/false)` 表示当前在线连接正是该 generation 且声明/未声明能力；断线为 `Err(Unavailable)`，generation 已被替换为 `Err(GenerationMismatch)`。Server 在 `send_chat` 仅 `Ok(false)` 返回 `409 tool_unavailable`，断线/换代分别返回 `environment_offline`/`target_generation_mismatch`；`dispatch_chat_request_inner` 仅对明确当前在线的不支持连接按新请求 `failed (tool_unavailable)` 处理（`uncertain`/stale submitting 重放遇旧 Daemon 降级保守保持 `uncertain`），断线/换代统一 `mark_chat_request_uncertain`，不把可能已执行过的 `uncertain` 请求永久标为 `failed (tool_unavailable)`。

### 持久化 schema（M1：Server v7 / Daemon v4，无迁移）

- Server `SCHEMA_VERSION = 7`：`chat_requests` 在 `text` 后、`state` 前增加 `references_json TEXT NOT NULL CHECK (length(references_json) <= 32768)`，无 DEFAULT；同时更新 `V3_SCHEMA_SQL` 与 `CHAT_REQUESTS_TABLE_DEF`，保持 `V1..V6` 顺序执行，严格表结构/列序/CHECK/索引校验。旧 v6、未来版本和结构不匹配均原样拒绝，文件字节、header、权限与 hash 不变。
- Daemon `PRAGMA user_version = 4`：`chat_requests` 在 `text` 后、`status` 前增加同形 `references_json` 列，无 DEFAULT；`CHAT_REQUESTS_TABLE_SQL`、`SCHEMA_SQL`、`check_table` expected 与 `normalize_sql` 全量同步。旧 v3 及未知/不匹配 schema 返回 `ChatStoreError::UnsupportedSchema`/`InvalidSchema` 并保持原文件与 hash。
- 两端 `ChatRequestRecord`/`RequestRow`、SELECT、INSERT、匹配、恢复、JSON 投影和 schema 测试显式读取该列；空引用写规范化值 `[]`。
- **SQLite `length()` 安全备注**：冻结 DDL 中 `CHECK (length(references_json) <= 32768)` 由 SQLite 按 Unicode 字符数计数而非 UTF-8 字节数；本票不修改已冻结 v7/v4 DDL。应用层 `canonical_chat_references` / `parse_chat_references_json` 仍按 UTF-8 字节 `len() <= 32768`（以及单项 8 KiB / 8 项）严格 fail-closed 拦截，超出字节上限的值不会写入或从 DB 接受。

### 提交顺序、核对与重放

- `send_chat` 固定顺序：Files scope 检查 → 解析/严格校验/重复拒绝/排序/规范化 JSON → 以规范化引用计算 fingerprint 并查 `Idempotency-Key` → 查 `request_id`/`find_chat_request` → `uncertain`/stale `submitting` 重试直接重放持久化 `references_json` 并跳过在线 digest 预核对 → 新请求才串行在线核对后同事务写 request/fingerprint/references_json → dispatch 从 DB 恢复引用。
- **跨 generation 的 `uncertain` 重试后果（移交 #98）**：ACK 丢失后 Daemon 重连导致 Server generation 变化时，Server 对 Daemon 从未收到的旧 `uncertain` 请求仍直接重放持久化 `references_json`（其中 `binding.connection_generation` 为旧 generation）；Daemon 二次核对发现 `binding.connection_generation != outbound.server_generation` 时按 fail-closed 返回 `ChatAck.error = request_conflict`，Server 将请求收敛为 `failed` 并在 HTTP 返回 `409 {"error":"request_conflict","state":"failed"}`。客户端（#98）应使用**新的 `request_id`** 新建请求并基于当前 generation 重新选择/构造引用，而不是反复重试同一 `request_id`（同一 `request_id` 重试只会重复得到确定冲突）。若旧请求此前已到达 Daemon，则仍按先 `find_request`/`respond_existing` 命中返回既有结果，不重新核对。
- 仅已有持久化且非 ghost 会话（普通续聊、Bot `recent_session` 有效 session）允许非空引用；普通新会话、Bot `new_session`、首轮失败 ghost 在触达 Daemon 前返回 `409 request_conflict`（`state: failed`）。
- Server 核对七维：`account == context.username`、session owner/持久化、`environment_id`/`instance_id`、`system_account` 配对身份、`connection_generation` 为正且等于当前 Broker generation、`root == submit.directory == persisted session.canonical_directory` 且通过 `valid_canonical_directory`。Daemon 不核 Server 用户名，只核 `account` 非空不透明格式与其余六维（`system_account == paired_system_account == actual_account`；generation 与 `outbound.server_generation` 一致且 None fail-closed；`root == submit.directory == local_session.directory`）。
- 引用核对串行逐项、最多占一个 file/Git 并发槽、首错中止，Server 与 Daemon 各有 20 秒有界总预算；预算耗尽映射稳定失败且不自动重发。Daemon 抽出无环只读 `ReferenceVerificationEngine`/binding 检查，复用 FileService/GitService 的固定根 FD 与安全文件/Git 原语（`git_binary` 测试可注入），不持有 `Arc<ChatService>`；Daemon 仅门禁/审计/去重绑定，不改写 `TurnRequest.text`、不拼 prompt。
- Daemon 先 `find_request`/`respond_existing`（命中返回已有结果），再对新请求做二次核对；同一 request_id 已有不同引用返回 `request_conflict`。

### 授权、投影与错误映射

- `BearerControlAuth` 扩展为小型固定能力集合（`Vec<Capability>`），空集合 fail-closed 返回 `TokenScopeExceeded`；在单次事务复核 `WriteSessions` +（Bot 会话）`Bot` +（引用请求）`Files`。`start_chat_request` 在 `Idempotency-Key`/`request_id` 命中时先读取持久化请求与 session `bot_id`，以实时有效能力复核持久化引用所需 `Files` 与 Bot 会话所需 `Bot`（缺权限返回 `TokenScopeExceeded`/403），再比较 fingerprint；HTTP 命中分支亦做防御性 scope 复核。带引用的新请求、历史 `references_json != "[]"`、Bot+引用、在线核对前后、`Idempotency-Key` 命中、`request_id` 命中、`resubmit_uncertain_chat`、`respond_submitting_chat` 均复核 Files scope；无引用请求保持原权限。
- `chat_request_json_for_context` 投影规范化 `references`，覆盖 `POST /api/sessions` 与 `GET /api/sessions/{id}`、`GET /api/requests/{id}`；Bearer 缺 `Files` 省略 `references` 字段（与 ADR-0027 隐藏 Bot 字段一致），不返回空数组伪装；存储的 `references_json` 损坏或非规范化时解析失败也省略该字段（fail-closed 投影，不伪装为空引用）。响应不含文件内容或 Git diff body。
- 仅 `POST /api/sessions` 路由级 `DefaultBodyLimit = 80 KiB`，其他路由保持 8 KiB。解析成功但规范化总引用 >32 KiB 返回稳定 `400 {"error":"invalid_request","state":"failed"}`；畸形 JSON 或 HTTP DTO 未知字段走 Axum `JsonRejection` 路径，返回 `400 {"error":"invalid_request"}`（**无 `state` 字段**），>80 KiB body 返回 `413 payload_too_large`，三者稳定区分（#98 错误映射需按“无 `state` 的 400”处理畸形 JSON/未知字段）。
- `tool_unavailable` 固定映射 HTTP 409。Daemon 二次核对失败只折叠到既有 `ChatAck.error` 白名单：非法形状/截断/二进制/无效 UTF-8/非普通文件/非 Git 仓库/权限/符号链接/危险 Git 配置/越界 Git 元数据 → `invalid_request`；stale digest、binding/generation 不匹配、逻辑重复、已有请求引用不同 → `request_conflict`；timeout/concurrency/git_unavailable/受限查询失败 → `query_failed`；旧能力 → `tool_unavailable`。禁止映射为 `session_binding_changed`/`session_mapping_missing`，避免一次 stale 永久归档会话。

## 备选方案

- 用 `DaemonReady` 通告引用能力：Server→Daemon 方向且旧端字段不可靠，拒绝。
- 在旧 schema 上追加列或迁移：两端 schema 已有严格版本/结构校验且为 one-way schema，拒绝。
- 允许 Server 只校验摘要不做在线完整读取：无法阻止 truncated/binary/stale/offline/permission 引用，拒绝。
- 将失败映射到会话归档错误：会让一次文件变化永久终止续聊，拒绝。

## 影响与验证

- 修改 `packages/protocol`、`apps/server`、`apps/daemon` 与协议/Server/Daemon README；新增本 ADR 记录并补充 Server v7 / Daemon v4 schema 演进与引用契约。ADR-0016 的历史文字（其 schema 演进链停留在 v5）不在本票修改范围，本票未修改 ADR-0016。不改变 `PROTOCOL_VERSION`，不新增协议错误枚举，不改 Web 或父 spec。
- 测试覆盖 wire/路径/摘要/complete-only/stale/permission/scope/idempotency/recovery、伪 Daemon Upgrade header 能力锁、80 KiB 路由限额、>32 KiB 稳定错误、8 项串行单槽首错中止、Rust/TS 排序（`diff < file`、generation 数值序、null 保留、binding 未知字段拒绝）、Bearer 三能力与历史/幂等/uncertain Files 复核、新会话/Bot/ghost 409、ACK 丢失 uncertain 重放、Daemon 错误白名单非归档映射，以及 v6/v3/未来版本拒绝与 v7/v4 DDL 全量断言。
