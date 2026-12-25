# ADR-0031: 委派 uncertain 受认证 `resolve_delegation` 查询

- 状态：accepted
- 日期：2026-12-25

## 背景

在 S5 委派链路（父 spec #73、#100、#107）中，父 Daemon 通过 WSS `delegation_call(delegate_task)` 提交子委派时，若遇响应丢失、超时或网络抖动，父端可能拿不到 `delegation_id`。按照安全要求，父端不得自动重发 child；而既有 `get_delegation` 只能按 `delegation_id` 查询，导致父端处于 `uncertain` 时缺少受认证的只读发现路径（B4）。同时需要保持 `PROTOCOL_VERSION = 1` 与 SQLite schema v8 零变更、不新增迁移、不引入新 HTTP route 或新 WSS frame type。

## 决策

1. **唯一协议入口：`delegation_call` 新增 `resolve_delegation` action**
   - 复用既有 `DelegationCall` 帧、`request_key: Option<String>` 与 `is_valid_request_key` 合同，仅新增可选字段 `fingerprint: Option<String>`（复用 `clowder_protocol::is_valid_sha256_hex` 校验 64 位小写 SHA-256 R1 指纹）。
   - 严格区分两层输入合同：
     - **传输/严格解析层**（`serde_json::from_str::<DelegationCall>`，启用 `deny_unknown_fields`）：畸形 JSON、未知字段、重复字段（含重复 identity/request_key/fingerprint）、错误 JSON 类型及无法反序列化的 action（含旧 Server 收到未知 action）只记日志丢弃，不发 `delegation_result`、不关闭连接、零 DB 访问。
     - **Handler validation 层**：仅处理已成功解析的 DTO；JSON `null` 等价缺失。`resolve_delegation` 要求合法 `request_key` 与非 null 合法 `fingerprint`，拒绝非 null `target_handle`/`target`/`delegation_id`/`task_text`/`wait_timeout_secs`/`references`（返回 `invalid_request`）。旧 `list_targets` / `get_delegation` 保留既有的合法 `wait_timeout_secs <= 60` 兼容面，拒绝非 null `fingerprint` 与 `target_handle`（`fingerprint: null` 等价缺失并接受）；`delegate_task` 保持 #195 `target`/`target_handle` 互斥合同并拒绝非 null `fingerprint`。
   - 响应复用 `delegation_result`：命中时 `ok=true`、`error=null`（即使委派处于 `uncertain` 或 `failed`，绝不把 `record.error_code` 写入 `ok=true` 响应），`state` 或 `result_delivery_state` 为 `uncertain` 时设置 `next_action="get_delegation"`。调用方拿到 `delegation_id` 后显式调用既有 `get_delegation`。

2. **无 Schema 变更与单事务原子授权+查询 SQLite Helper**
   - SQLite 保持 schema v8，不新增表、列、索引或迁移。
   - 新增专用只读 `Store::authorize_and_find_delegation_for_resolve`，不复用无环境条件的 `find_delegation_by_idempotency`，也不沿用 HTTP 读路径的 `parent_environment_id IS NULL` 特例。
   - 在**单个 database mutex 与单个 SQLite read transaction** 内原子完成全部授权与查询（消除 capability/session 撤销与查询分离的 TOCTOU）：
     1. 派生当前认证 `environment_id` 的 owner/account 并核对 `environment_identities.status = 'active'`（已撤销返回 `environment_revoked`）；
     2. 核对 owner 当前 `delegation` capability（缺失返回 `forbidden`）；
     3. 核对 `parent_session_id` 属于该 owner 且绑定当前认证 `environment_id`（已删除、跨账户或跨环境统一返回 `not_found`）；
     4. 命中既有唯一索引 `idx_delegations_idempotency`，固定谓词 `account_id = 认证 owner`、`caller_kind = 'parent_session'`、`caller_id = parent_session_id`、`parent_session_id = 请求值`、`request_key = 请求值`、`parent_environment_id IS NOT NULL AND parent_environment_id = 当前认证环境`，并通过 `EXISTS (SELECT 1 FROM chat_sessions ...)` 再次核对父会话归属与环境，在同一读取边界内用常量时间比较判定 `Match` / `Conflict`（`idempotency_conflict`，不泄漏 ID/摘要/指纹）/ `NoRow`（`not_found`）。
   - 发送前保留 live `connection_generation` 复核：若查询期间连接被替换、断开或环境被撤销导致代次失效，静默丢弃不发送成功结果；先于事务提交的 capability 撤销、环境撤销或父会话删除严格 fail-closed。
   - 纯读零写：不创建委派、不探测目标、不发送 `delegation_submit`、不写事件、不推进状态或 epoch。同 account 跨 environment、未知 parent、未知环境或 HTTP 起源行统一返回 `not_found`（不改变旧 `get_delegation` 的既有 `binding_mismatch` 行为）。

3. **限流、有界输出队列、锁序与错误降级边界**
   - 固定优先级（实现复评 N1）：先做只读 `connection_generation` 检查（旧 generation 始终静默丢弃，优先于限流），再在任何 owner/session/Store/DB 访问前获取每连接 Resolve 预算（每连接最多 4 并发、每秒最多 30 次滑动窗口）。超限返回 `limit_exceeded`；RAII permit 在所有成功、错误、早退、generation 丢弃、取消和 task panic/drop 路径释放；连接断开时清理窗口状态并关闭限流器，绝不跨 generation 复用。
   - 每连接独立的有界 Resolve 输出队列（`RESOLVE_RESULT_QUEUE_MAX_MESSAGES = 8` 条、`RESOLVE_RESULT_QUEUE_MAX_BYTES = 128 KiB`，与单帧 32 KiB 预算对齐）：阻塞/慢写端场景下内存严格有上限；任一上限触达时确定性关闭限流器、丢弃后续 Resolve 帧，并向连接循环发送单次合并关闭信号（WSS 关闭码 `4429`，reason `resolve_queue_full`），不 panic、不无限增长，并保留写超时、generation fencing 与断连资源清理；不影响旧 action 与正常突发语义。
   - 锁序固定为 `当前连接 generation 只读检查 → Store database mutex → SQLite read transaction → 发送前 generation 复核 → 有界输出队列`，database mutex 不跨 await。
   - `send_bounded_delegation_result` / `send_bounded_resolve_result` 共用编码逻辑，保留 `limit_exceeded` 与 `frame_too_large` 原错误码，其他结果结构校验错误统一降级为 `internal_error`（复评 N2）。审计日志仅记录脱敏 `call_digest`、`parent_digest`、`generation`、`outcome` 与耗时桶，不记录明文 key、fingerprint、ID 或原始 JSON。

4. **缩小后的威胁模型、残余风险裁决（#215）与重启边界**
   - **缩小后的威胁模型与残余风险（安全裁决已接受，Follow-up #215）**：Server 只认证 WSS 的 owner/account/environment/system account 与活跃 `connection_generation`，**不持有、也不新增 Server 级 parent-session credential**，因此 **Server 不提供同一 account、同一 environment 下兄弟 `parent_session_id` 的凭据级隔离**。`parent_session_id` 是受信父 Daemon 的断言；Server 仅校验该会话存在且属于当前认证 account 与 environment，跨 account 与跨 environment 由 Server 严格 fail-closed。
   - **#107 / #215 必须承接的边界**：同一 account、同一 environment 下兄弟 parent 的隔离是已知并经安全裁决接受的残余风险，跟踪于 **#215**（归 #107 承接）：#107 受认证本地 IPC bridge 必须强制 parent-session binding 与工具可见性隔离，绝不将 recovery tuple（`request_key` + `fingerprint`）暴露给兄弟 parent 或通用工具调用方，并补齐同环境兄弟 parent 伪造 `parent_session_id` 的拒绝测试。若未来产品要求 Server 级直接隔离同环境兄弟 parent，须另票设计 parent-session capability/token，不在 #210/#107 隐式引入。
   - **Server 重启**：SQLite v8 持久化保存 delegation 行、`request_key` 与 `fingerprint`，Server 重启恢复后即可再次只读 Resolve，不自动重发 child。
   - **Daemon 重启边界（留 #107）**：#210 不实现、不测试 #107 的 durable recovery journal、Resolve sender/result route、MCP 工具注入或 Daemon 重启恢复；Daemon 重启后的 B4 端到端恢复必须等待 #107 另行修订并冻结 journal 原子提交、fsync/崩溃语义、容量淘汰、死信与清理规则。

## 备选方案

- **新增不透明持久查询 handle（含新 SQLite 表/列或 schema v9）**：会迫使升级 schema、引入迁移/清理与额外状态同步复杂度，违背 #210 保持 schema v8 与最小改动范围的约束，因此未采用。
- **在 Server 引入独立 parent-session 凭据系统**：会改变父会话认证架构并扩大跨票边界，超出 #210 范围；若后续维护者需要 Server 级兄弟 parent 凭据隔离，应另票设计。
- **复用 `get_delegation` 支持按 `request_key` 查询或新增 HTTP 路由**：会破坏 `get_delegation` 的 delegation-id-only 语义并扩大 HTTP 攻击面，因此未采用。

## 影响

- `clowder-protocol` 保持 `PROTOCOL_VERSION = 1`；旧 Server 收到 `"resolve_delegation"` 时在严格解析层静默丢弃且连接保持打开，调用方保持 `uncertain`。
- `clowder-server` 保持 SQLite schema v8 与既有 DDL/索引零改动；#112/#114/#115/#116/#195 及既有 HTTP/WSS 动作合同零回归。
- #107 后续消费 `resolve_delegation` 时必须遵守“仅在持有脱敏 recovery tuple 时查询、收到 `not_found` 保持 `uncertain` 绝不自动重发 child、收到 `idempotency_conflict` 停止并报冲突”的契约，并独立完成 durable journal 与 Daemon 重启恢复的端到端验证。
