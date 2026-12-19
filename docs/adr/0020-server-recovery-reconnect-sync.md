# ADR-0020: Server 重启收敛、重连同步协议、跨端去重与待核对降级

- 状态：proposed
- 日期：2026-12-19
- 相关：[ADR-0014](0014-opencode-native-adapter.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0017](0017-interaction-approval.md)、[ADR-0018](0018-stop-status.md)、[ADR-0019](0019-daemon-disconnect-buffer.md)

## 背景

#16 落地了 Server 侧有界事件页与 `/events` 游标读取，#38 落地了 Daemon 断线保活与本地有界事件缓冲（`chat.sqlite`）。但仍缺少双端跨进程恢复闭环：Server 重启后遗留的 `submitting` 请求与 `claimed`（提交中）审批尚无启动自动收敛；Daemon 重连后无法把断线期间的缓冲事件有序补发并由 Server 严格去重与显式 ACK 清理；缓存截断或 Daemon 重启导致增量补发无法确认结果时，尚无基于 OpenCode 适配器的保守历史快照核对与 `needs_verification` 降级；续聊前尚需同步核对上游原生映射与绑定，避免先返回 202 才在后台失败。本决定在保持 `PROTOCOL_VERSION = 1` 且不修改 Web/认证/配对的前提下定义上述契约。

## 决策

### 1. Server 启动原子收敛

- `clowder-server serve` 在校验并打开数据库之后、监听端口对外提供服务之前，必须在单个 `IMMEDIATE` 事务内执行 `Store::recover_on_startup`：
  - 将所有重启前遗留的 `chat_requests.state = 'submitting'` 收敛为 `state = 'uncertain', error = 'server_restarted'`；
  - 将所有重启前遗留的 `chat_interactions.state = 'claimed'` 收敛为 `state = 'uncertain', outcome = 'server_restarted'`，并在同一事务中向 `chat_events` 追加 Server 权威的 `interaction_resolved` 事件（保留原有 `decision` 与脱敏 `answer_summary`）。
- 任一步骤失败则整个事务回滚且阻止服务启动。Server 与 Daemon 均**绝不自动重发命令或审批，也不伪造成功**；`uncertain` 请求只允许用户显式沿用原 `request_id` 重试并由双端去重。
- 已配对运行环境目录与已记录会话继续从同一 SQLite 恢复：重启后已配对环境初始为 `offline` / 不可调度，Daemon 重连后恢复 `online`。

### 2. 重连同步协议（保持 `PROTOCOL_VERSION = 1`）

- **向后兼容字段扩展**：
  - `DaemonReady` 新增可选正整数字段 `connection_generation`（新 Server 在握手时写入当前分配的连接代次，旧 Server 省略、旧 Daemon 忽略）与可选布尔字段 `sync_required`（缺省为 `false`，仅 `true` 时序列化）。当环境存在至少一条已持久化会话时，Server 发送 `sync_required: true` 并紧随发送 `chat_sync_request`；无会话或旧 Server 省略 `sync_required`，旧 Daemon 忽略未知字段。
  - `ChatEventFrame` 新增可选 `event_id`（`<request_id>:<daemon_seq>`）与 `daemon_seq`（正整数 `1..=i64::MAX`），缺省时省略。新 Server 校验两者要么同时缺省（兼容旧 Daemon），要么同时存在且 `event_id == "{request_id}:{daemon_seq}"`。
- **新增同步帧**：
  - Server→Daemon `chat_sync_request`：绑定 `environment_id`、`connection_generation`、`expected_system_account` 及按 `MAX_CHAT_SYNC_SESSIONS`（512）分块的会话游标列表 `{ session_id, last_daemon_seq, active_request_id?, unverified_request_id?, has_accepted_request }`。超过一块时附带可选且必须成组出现的 `sync_round_id`、`chunk_index`、`chunk_count`、`final_chunk`，严格校验索引和总数。旧端省略整组字段时保持单块兼容语义。
  - Daemon→Server `chat_sync_batch`：绑定 `environment_id`、`connection_generation`、`expected_system_account` 及最多 `MAX_CHAT_SYNC_BATCH_EVENTS`（128）条且协议校验器直接校验整批序列化字节数不超过 `DAEMON_WS_MAX_MESSAGE_BYTES` 的有序事件（每会话 `daemon_seq` 严格递增，禁止 Server 权威事件类型）。
  - Daemon→Server `chat_sync_done`：汇报每会话同步结果 `state: synced | needs_verification`、白名单 `reason`（`buffer_truncated` / `daemon_restarted` / `history_incomplete` / `session_mapping_missing` / `session_binding_changed` / `snapshot_unavailable`）、可选 `unverified_request_id`、当前仍在 Daemon 内存挂起的 `active_interactions` 列表以及复用正常目标探测（`TargetRegistry::check_directory` → `OpenCodeAdapter::probe_directory` 结合实时 `/api/info` 与 `/api/model` 推导，无启用且支持 `tools` 的模型时不声明交互能力）得到的该实例真实能力（`interactions`、`supports_interrupt`；`chat_ack` 与 `chat_sync_done` 均读取同一共享缓存，未探测、探测失败或能力不可确认时清除缓存并一律 fail-closed 上报空能力与 `false`）。
  - Server→Daemon `chat_event_ack`：绑定 `environment_id`、`connection_generation`、`session_id`、精确 `event_id` 与该事件的 `through_daemon_seq`。Server 仅对确实已持久化或幂等核验的当前事件发送 ACK，Daemon 只删除匹配 `(session_id, event_id, daemon_seq)` 的单行。最高持久化序号只作为重放读取游标，不代表可清理水位。重复事件也必须 kind 与规范化 payload 完全一致，否则拒绝为冲突。Daemon 独立维护当前 Server 连接代次（来自 `daemon_ready.connection_generation` 或同连接首个有效 `chat_sync_request`，与本地出站卸载代次分离），仅接受匹配当前 Server 连接代次的 ACK。
- **有序防乱序与代次门锁**：
  - Daemon 收到 `daemon_ready(sync_required=true)` 时在有界 FIFO 聊天出站通道挂载 `syncing` 屏障，同步期间新事件继续先落盘 SQLite 但不抢跑实时发送。带轮次元数据时按 `chunk_index` 串行处理所有分块，每块发送显式 `chat_sync_done`，仅 `final_chunk=true` 后在统一锁顺序 `store.conn → outbound` 下按 `daemon_seq` 升序排空同步期间新增事件并解除屏障。单连接实时 `try_send` 遇满失败时置 `live_gap` 暂停同连接后续实时帧，避免 Server ACK 越过缺口序号。
  - Server 处理 `chat_event`、`chat_sync_batch` 与 `chat_sync_done` 均先校验协议白名单与 `(environment_id, connection_generation, expected_system_account)`，并在共享代次门锁 `with_generation_current` 内完成校验、持久化与广播；旧代次迟到帧和跨环境会话一律拒绝。`chat_sync_done` 仅把仍为 `pending` 且经 Daemon 确认存活的 `active_interactions` 重新绑定到当前 `connection_generation`，绝不回退 `claimed`/`applied`/`expired`/`uncertain` 状态，并对每个已应用会话无条件刷新实例能力缓存（包括空列表与 `supports_interrupt: false`，确保旧缓存能力清零、fail-closed；在释放代次门锁后调用 `TargetBroker::set_capabilities` 以遵守单一锁顺序）。
  - 每轮同步在本地捕获一次 high-water。重放严格限制为 `daemon_seq <= high_water`，最终排空严格限制为 `daemon_seq > high_water`，并排除本轮批次已发送或最终排空已处理的 `event_id`。延迟 ACK 和 high-water 之后生成的 `snapshot_rows` 都遵守同一互补集合，不能在 `chat_sync_done` 后重复作为实时事件发送。

### 3. 双端 schema 升级与严格幂等去重（无迁移规则）

- **Server schema v5（`PRAGMA user_version = 5`）**：
  - `chat_events` 新增可空列 `daemon_seq INTEGER CHECK (daemon_seq IS NULL OR daemon_seq > 0)` 与 `event_id TEXT`，并建立两条部分唯一索引：`idx_chat_events_session_daemon_seq`（`ON chat_events(session_id, daemon_seq) WHERE daemon_seq IS NOT NULL`）与 `idx_chat_events_session_event_id`（`ON chat_events(session_id, event_id) WHERE event_id IS NOT NULL`）。
  - 新增 `chat_session_recovery (session_id PRIMARY KEY REFERENCES chat_sessions(id) ON DELETE CASCADE, needs_verification INTEGER NOT NULL DEFAULT 0 CHECK (needs_verification IN (0, 1)), verification_reason TEXT, continuation_unavailable_reason TEXT, updated_at INTEGER NOT NULL)`。历史待核实字段与当前续聊不可用字段正交保存。
  - 严格沿用发布前无迁移规则：`init` 在单事务创建 v5；`serve` 与 `init` 拒绝 v4 及更旧/未来版本、表/CHECK/部分唯一索引被篡改、WAL 模式或非常规路径，并保持文件原样。
  - Server 写入 `chat_events` 前先按 `(session_id, daemon_seq)` 与 `(session_id, event_id)` 判重（早于终态重复检查）：完全一致的重复补发归类为幂等 `Duplicate`，不二次落盘、不二次广播浏览器 WSS，只 ACK 当前匹配的事件；同序号但 `request_id`/`event_id` 矛盾的帧拒绝。`last_daemon_seq` 仅是非破坏性重放提示，Daemon 重连会按序重放该会话全部 `acked = 0` 行，避免序号缺口跳过低位事件。
- **Daemon `chat.sqlite` schema v3（`PRAGMA user_version = 3`）**：
  - `chat_requests` 新增本地私有列 `inbox_id TEXT`（在 `open_turn` 打开上游轮次后立即记录），与 `native_session_id` 一样严格留在 Daemon 本机 `0600` 数据库内，绝不通过协议或日志外泄。
  - 沿用无迁移规则：拒绝 v2、v1、v0、未来版本、结构或索引篡改、WAL 及非 `0600` 权限，原样不改动文件。

### 4. 缓存截断/Daemon 重启的保守快照核对与续聊校验

- 当会话缓冲发生截断（`truncated/needs_review`）或 Daemon 重启导致 `active_request_id` 不在内存活跃表且未在未截断缓冲中见终态时：
  - 若 `inbox_id` 存在且本地原生映射有效，Daemon 仅在本地调用 `OpenCodeAdapter::adopt_session` 与 `recover_turn(native_session_id, inbox_id)`（严格遵循 ADR-0014：单页上限 200 条、仅当本轮 user 消息是 idle 段内唯一已投递 prompt 且有明确 idle 终态时才确认，重叠/无 idle/超页一律判 `Incomplete`）。
  - 核对确认终态（`succeeded`/`failed`/`interrupted`）时，仅将白名单 `Tool`/`Text`/`Terminal` 投影写入本地缓冲（分配新单调 `daemon_seq`，清除该请求残缺未确认行，若不触发新淘汰则清除本会话截断标记）并通过 `chat_sync_batch` 补发，绝不透传原生会话 ID、`inbox_id`、上游原始历史体、工具内容或错误体。
  - 核对仍为 `Incomplete`、缺少 `inbox_id`、映射缺失或绑定漂移时，Daemon 绝不补发未确认成功终态也不自动重发 prompt，而是通过 `chat_sync_done` 上报 `needs_verification` 与安全 `reason`；Server 持久化 `chat_session_recovery` 并对仍无终态的 `accepted` 请求追加保守 `terminal(incomplete, error: "needs_verification")` 且收敛未结算交互为 `expired`。
  - 若同一请求后续快照核实成功，Daemon 在 `chat_sync_batch.verified_request_id` 中携带该请求凭证。Server 仅当该会话仍有对应 `needs_verification` 保守终态时，在同一事务中删除保守终态并写入真实终态。普通 `chat_event` 或第二个矛盾终态仍被拒绝。删除保守 terminal、写入真实 terminal、清除历史 recovery 记录，以及过期打开交互必须在同一 `IMMEDIATE` 事务中提交；清除历史 recovery 不依赖后续 `chat_sync_done`，因此提交后重启仍保持一致状态。批次失败会回滚并保留保守终态和待核对标志；无证明的普通 `chat_sync_done(synced)` 不清除历史待核对。
- **续聊映射与绑定同步校验**：
  - 收到续聊 `chat_submit`（`allow_create_session = false`）时，Daemon 在 `finish_accepted` 与返回 `chat_ack(ok: true)` 之前先核对本地会话映射并调用 `adapter.adopt_session` 验证上游原生会话存在及规范目录、模型/variant 未漂移；`run_turn_inner` 启动前继续保留二次核对防 TOCTOU 替换。
  - 本地映射缺失或上游 404 同步返回 `session_mapping_missing`，目录或模型/variant 漂移返回 `session_binding_changed`，本地记录绑定不一致返回 `session_mismatch`；Server 映射为 `409 Conflict`（`state: "failed"`）并记录会话恢复状态。成功续聊只清除本次实际解决的映射/绑定原因，不清除历史 `history_incomplete` 或 `buffer_truncated`。保守 terminal 后游标继续携带 `unverified_request_id`，只有同一请求的快照核实结果才允许清除待核对状态。
  - `GET /api/sessions/{id}` 在同一 SQLite 读取事务中新增返回 `needs_verification`、`verification_reason`、`continuation_available` 与 `continuation_unavailable_reason`（`GET /api/sessions` 同步返回 `needs_verification`/`verification_reason`），保持向后兼容，供 #40 Web 展示使用。

## 备选方案

- **在 `daemon_ready` 中内联全部会话游标**：会话较多时单帧过大且可能影响仅做配对/探活的既有消费方；改为 `daemon_ready.sync_required` + 分块 `chat_sync_request`。
- **仅靠内存去重或单表无唯一索引去重**：Server 重启后内存去重会失效，无法保证 SQLite 级强一致；改为 v5 部分唯一索引 + 事务内显式判重。
- **把上游历史或 `inbox_id` 交给 Server 核对**：违反 ADR-0014 与父 spec #7 的原生标识与凭据边界；全部核对留在 Daemon 内部完成。
- **重连后自动重发 `uncertain` 请求或审批**：可能造成非幂等命令与审批重复生效；严格禁止自动重发。

## 影响

- Server schema 升至 v5、Daemon `chat.sqlite` 升至 v3，沿用无迁移规则，需同步更新 `packages/protocol/README.md`、`apps/server/README.md`、`apps/daemon/README.md` 及 ADR-0016/0019 引用。
- `PROTOCOL_VERSION` 保持 1：旧 Daemon 省略 `daemon_seq`/`event_id` 并忽略 `chat_sync_request` 仍可正常工作；新 Daemon 连接旧 Server 时省略同步握手并保持常规事件发送。建议先升级 Daemon 再升级 Server。
- Web 端待核对视觉提示与不可续聊引导由 #40 承接，本决定不改动 `apps/web/`、登录鉴权与配对流程。
