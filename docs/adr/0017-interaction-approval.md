# ADR-0017: 提问与审批的交互帧、持久化和单胜仲裁

- 状态：proposed
- 日期：2026-12-18
- 相关：[ADR-0014](0014-opencode-native-adapter.md)、[ADR-0015](0015-target-selection.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0018](0018-stop-status.md)

## 背景

#14 已让 Daemon 上报简化的权限等待事件，但浏览器不能查看真实作用范围，也不能把决定发回原请求。#15 的后端范围需要共享提问/审批结构、Server 权威待办、多个客户端同时响应的单胜仲裁，以及 Daemon 对活跃轮次和原生会话绑定的复核。主动停止、Web 操作控件、断线补发和长期授权不在本决定范围。

## 决策

### 共享协议与能力

- 保持 `PROTOCOL_VERSION = 1`。`ChatEventData` 追加 `question`、`interaction_claimed`、`interaction_resolved`，并扩充 `permission`：权限包含原始动作/资源、可验证解析路径、越界标记、说明、工作目录与固定 `once/reject`；提问包含标题、字段、选项、必填/custom、cancellable 与 unsupported。上游 metadata、原生会话 ID、完整 source、凭据和原始错误体不进入共享事件。
- 权限资源最多 64 个，表单字段最多 32 个、每字段选项最多 64 个；单串最多 8 KiB，事件文本合计最多 32 KiB。回答单值最多 8 KiB、合计最多 32 KiB；详情只保存最多 256 字节的脱敏回答摘要。表单类型只接受 `string` 与 `multiselect`；其他类型保留为 unsupported，不允许回答，但可显式取消。
- Server→Daemon 使用 `chat_interaction_reply`，Daemon→Server 使用 `chat_interaction_ack`。两帧都显式包含 `interaction_id`、`request_id`、`session_id`、`environment_id`、`expected_system_account`、交互 kind 和决定。决定闭合为 `once/reject/reply/cancel`；权限只允许 once/reject，提问只允许 reply/cancel，不提供 always。回复携带经校验的 answer/message；ACK 只携带 ok 与白名单 outcome：`applied/not_pending/expired/unsupported/unauthorized/conflict/failed`。
- `target_response` 在成功的 `check_directory` 上增加 `interactions`。当前 OpenCode 适配器实际上报 `permission`、`question`，不声称 interrupt。新 Daemon 也在成功的 `chat_ack` 中可选上报同一能力集合，Server 按 `(environment_id, connection_generation, instance_id)` 缓存，因此重连或 Server 重启后已有会话续聊仍可响应交互。旧 Daemon 省略字段时能力为空，REST 返回 422 unsupported，且不会收到新帧。事件内部的交互类别字段命名为 `interaction_kind`，避免与 `ChatEventData` 自身的 `kind` 判别字段冲突。

### ADR-0017 引入的 Server schema v4 与权威状态机（后续由 ADR-0020 扩展至 v5）

- `SCHEMA_VERSION` 从 3 升为 4；`init` 在一个 IMMEDIATE 事务中直接创建 v4，`serve` 严格校验。v3 及更旧/未知结构原样拒绝，不迁移、不改 header、不保留另一份数据库。
- 新增 `chat_interactions`，以 `(session_id, interaction_id)` 为主键，保存 request/environment/代次、kind/item、脱敏 `spec_json`、状态、决定、回答摘要、outcome 和时间。`interaction_id` 由 Server 按 `permission:<permission_id>` 或 `question:<form_id>` 派生。状态与 `chat_events` 序号在同一个 SQLite 事务提交。
- 唯一持久化状态机为：
  - `pending → claimed`：首个合法 REST 响应在 Presence/Broker 共享代次门锁内重新核对当前代次，并通过 IMMEDIATE 事务中的 `UPDATE ... WHERE state='pending'` 与代次条件取得下发权；门锁持有到 CAS 提交，连接替换与撤销必须等待。并发输家得到 409 和当前状态，不下发。
  - `claimed → applied | expired | not_pending | failed`：只有匹配当前代次且处于 claimed 的 ACK 可以结算；unsupported/unauthorized/conflict/failed 均映射为 failed，并保留具体 outcome。
  - `claimed → uncertain`：WSS 下发结果不明、连接失效或 20 秒 ACK 超时；不得回退 pending，也不得继续宣称已授权。
  - 请求终态在同一事务把该请求的 pending/claimed/uncertain 交互收敛为 expired。`reject` 不是独立状态，而是 `applied + decision=reject`；回答/取消成功同样是 applied，由 decision 区分。
- claimed 写入 `interaction_claimed`，最终写入 `interaction_resolved`；两者都向同账号浏览器 WSS 广播。Daemon 不能伪造这两个 Server 权威事件。

### 浏览器 REST 与详情

- 新增 `POST /api/sessions/{id}/interactions/{interaction_id}/reply`，要求登录、同源 Origin 与匹配 `X-CSRF-Token`。body 为 `{decision, answer?, message?}`。路径不包含原生 ID；request/environment/账号由 Server 持久化绑定决定。
- 成功认领返回 `202 {state:"claimed"}`；已 claimed/已结算/过期/终态/旧代次返回 409；非法决定、非法答案、必填缺失、不支持能力/字段和不可取消分别返回 422 白名单错误；跨账号、跨会话和未知交互统一 404。HTTP 202 只表示已认领，最终状态以持久化详情和 WSS 事件为准。
- `GET /api/sessions/{id}` 在同一个 SQLite 读取事务中读取会话归属、请求、事件和 interactions，返回 `latest_seq`、`pending_interaction_count` 与当前在线目标的 `target_capabilities.interactions`。`pending_interaction_count` 统计 `pending`、`claimed`、`uncertain` 三种尚未结算的交互。自由文本回答不入库；选项回答摘要只存显示 label，自定义回答只存字符数。

### Daemon 活跃绑定与转发

- Daemon 以 `(session_id, request_id)` 登记当前活跃请求，以 `(session_id, request_id, kind, item_id)` 保存内存 pending 权限/表单；收到事件时先登记再上报，收到上游结算、轮次结束、断流或超时时清理。该表不是 `chat_requests` 的持久 pending 状态。#38 起它随 ChatService 跨 WSS 重连保留；Daemon `chat.sqlite` v2 的等待事件缓冲见 ADR-0019。
- 每个原生会话使用独立交互锁串行处理回复；不复用整轮执行锁。处理时依次核对 Server 预期账号、本地配对账号、实际有效 UID、环境、活跃请求、本地 pending 和原生映射，再调用 `get_permission`/`get_form` 核对上游精确 ID、原生会话与 pending 状态，最后才 reply/cancel。
- 任何页面关闭、断线、未知 ID、错会话、旧请求或绑定漂移都不自动允许、拒绝、回答或取消。上游 get/reply/cancel 的 404/409/410 映射为 not_pending；其他错误只返回白名单 outcome。拒绝 message 和自由文本回答不写日志。

## 备选方案

- **只在 `chat_events` 追加审批结果**：无法在并发 REST 请求间提供条件更新和唯一权威状态，未采用。
- **把 ActiveTurn 的私有 permissions/forms 直接共享给连接任务**：会引入跨任务可变状态与锁耦合；采用独立活跃/pending 表和交互锁。
- **沿用 v3 原地加表或自动迁移**：违反当前发布前无迁移约定；采用 v4 严格拒绝旧库。
- **让 ACK 只回显 interaction_id**：无法抵御错请求/错环境/旧代次响应；采用完整绑定回显并在 Broker 与 Store 双层复核。Broker 等待项也以 `(request_id, session_id, interaction_id)` 为内部复合键，允许不同会话复用相同上游 item ID。

## 影响

- `packages/protocol`、Server、Daemon 的 README 与跨端测试同步更新；Web 本次只消费既有历史/实时数据，不新增操作界面。
- 混合部署依赖能力上报；旧 Daemon 缺省无能力，因此 Server 本地拒绝回复，不发送未知帧。新 Daemon 与旧 Server 间既有聊天/目标选择保持协议版本 1。
- ACK 超时留下 uncertain，完整重连恢复与补发仍属 #16；本决定不自动重放可能已经生效的决定。

### 委派首轮的手动待办（#557）

沿用 [ADR-0032](0032-session-activity.md) 的待办和 [ADR-0042](0042-development-contract.md) 的权限上限。仅独立 HTTPS 服务、本人登录浏览器主动发起的根委派、原连接有效时开放。Daemon 在升级头声明 `delegation_interactions`，Server 根据同代次探测与委派来源在 `delegation_submit` 中选择性发送 `manual_interactions: true`。旧端缺省关闭。Daemon 复核实例、会话和本地请求后，才用同一有序 `delegation_event` 发送 `interaction`，内容限既有提问与权限事件，继续遵守委派事件大小上限。取消、断线或无法核验时不重放。

Server 在现有首轮请求号下按需登记已接收的子轮与待办。委派事件列表只保留等待状态，详情在子会话查看。首轮终态同步写入子轮并使未结算项过期。父会话仍为初始控制者。本人通过调用树首次接管后，须重新核对委派、子会话、请求、当前代次和待办，方可手动答复一次。再次接管或已取消时不再允许处理旧待办。表单可回答或取消，权限请求可以拒绝。现有能力没有证明可以授予某个资源上的一次性操作，首轮不下发允许，避免提升只读权限。对于委派首轮，执行端返回 `failed` 时无法确定外部请求是否已经生效，交互记为 `uncertain`，不自动重试。未收到明确执行结果时保留待核对或中断。无新增数据库结构。回退前先结束在途委派，旧端遇交互沿用中断策略。

### 开发会话的单次文件申请（#594）

沿用 `chat_interactions` 的权限待办、事务认领与结算。专用根会话不开放聊天，原生标识不出 Daemon。集中待办只给原登录提供核对入口。补丁与回执保存在同一开发任务的授权快照中，只在原开发入口核对和答复。本人确认操作时校验待办号与完整资源，按 [ADR-0042](0042-development-contract.md) 仅派发一次。迟到回执不能结算，结果不明时不重新开放待办。
