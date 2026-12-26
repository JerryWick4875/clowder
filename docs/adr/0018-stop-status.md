# ADR-0018: 主动停止帧、中断能力声明与五态/额度失败呈现

- 状态：proposed
- 日期：2026-12-19
- 相关：[ADR-0014](0014-opencode-native-adapter.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0017](0017-interaction-approval.md)

## 背景

#37 需要落实 #7 AC06：会话展示运行、等待、成功、失败与中断五态；按实例能力提供停止按钮；只在 Daemon/上游确认后标记中断；额度耗尽（HTTP 429 / `RateLimited`）明确显示失败且绝不自动切换账号或重试。ADR-0016 的终态单调规则和 ADR-0017 的交互能力缓存已经存在，但尚无停止请求帧、停止中的服务端权威状态与额度耗尽在协议/Web 的呈现约定。本决定不改 `PROTOCOL_VERSION = 1`，也不修改 Server schema v4。

## 决策

### 能力声明与共享帧（`packages/protocol`）

- `TargetResponse` 与 `ChatAck` 新增可选布尔字段 `supports_interrupt`（默认 `false`，仅在 `true` 时序列化）。旧 Daemon 在成功目标响应或 ACK 中省略该字段时，Server 将这次权威能力记为不支持并 fail-closed。`GET /api/sessions/{id}` 的 `target_capabilities` 返回 `{ "interactions": [...], "supports_interrupt": bool }`；`POST /api/environments/{id}/target/check` 的成功 `target_response` 与成功 `chat_ack` 都同步更新 Server 按 `(environment_id, connection_generation, instance_id)` 缓存的能力，因此刷新页面、重连或续聊后停止按钮显隐仍与当前实例能力一致。
- 为区分新代次尚未确认与明确不支持，上述详情在保留 `supports_interrupt` 布尔兼容字段的同时新增 `interrupt_capability: "supported" | "unsupported" | "unknown"`。成功目标探测、成功 `chat_ack` 和已应用的 `chat_sync_done` 完整能力上报把当前代次缓存标为已知（包括显式 `false`）；仅交互能力更新不改变中断能力的已知状态。无当前代次、无缓存或当前代次尚未收到权威声明时为 `unknown`，此时兼容布尔仍为 `false`，停止接口继续 fail-closed，绝不因三态展示扩展而放宽门控。
- 重连时，`chat_sync_done` 的 `synced` 只说明会话已同步，不能据此判断实例是否支持中断。没有 `capabilities` 投影的旧式状态若省略 `supports_interrupt`，Server 仍按 [ADR-0020](0020-server-recovery-reconnect-sync.md) 清除旧的兼容能力，但将中断能力记为 `unknown`。显式 `false` 才表示 `unsupported`，不能把协议 v1 反序列化的默认值当成声明。已探测的 Daemon 即使省略兼容布尔值，也可通过投影明确声明不支持。有效投影只收窄对应会话的能力，`needs_verification` 仍使该会话的中断能力为 `unknown`。以上规则不改变成功目标探测和成功 `chat_ack` 的缺省值语义。
- 新增 Server→Daemon `chat_stop` 与 Daemon→Server `chat_stop_ack`。两帧都显式绑定 `request_id`、`session_id`、`environment_id`、`expected_system_account` 与 `connection_generation`；`chat_stop_ack` 回显完整绑定并携带 `ok` 与白名单 `outcome`：`accepted`/`not_active`/`unauthorized`/`conflict`/`failed`。`ok` 必须等于 `outcome == accepted`；未知枚举、控制字符、超长标识或零代次被协议校验与 Server Broker 拒绝，不满足绑定或代次的 ACK 不会结清等待者。
- `accepted` 只表示 Daemon 已收到并转交上游中断调用，绝不代表任务已中断。中断终态继续使用 `ChatEventData::Terminal { status: "interrupted", error: <reason 白名单> }`；原因白名单沿用 ADR-0014 的 `user`/`shutdown`/`superseded`/`inactivity`（未知折叠为 `unknown`）。
- 新增 Server 权威事件 `stop_requested` / `stop_failed { error }`。它们与 ADR-0017 的 `interaction_claimed`/`interaction_resolved` 一样只由 Server 持久化并广播，Daemon 发送同类 `chat_event` 会被白名单拒绝（`valid_chat_event` 返回 false），不能伪造停止状态。
- 终态错误类别白名单继续只接受安全类别，并追加 `quota_exhausted`。Daemon 的 `SafeErrorCategory` 在保留 HTTP 429/执行 429 → `RateLimited` → `rate_limited` 不变的同时，把明确的额度/计费错误类别（如 `QuotaExceeded`）归为 `quota_exhausted`；`billing`/`billing_error` 也保守归入同一安全类别，以优先保证“不自动重试、不切换账号、不泄漏原始错误”而非精确区分计费语义。原始响应体、响应头、provider message、原生会话 ID 与凭据永不进入终态、日志或共享帧。

### Server 停止接口、持久化与单调终态

- 新增 `POST /api/sessions/{id}/stop`，要求登录 Cookie、同源 `Origin` 与匹配 `X-CSRF-Token`，body 为 `{ connection_generation }`。跨账号、未知会话统一 `404 not_found`；环境离线/撤销/不可用返回 `409 environment_*`；代次过期返回 `409 target_generation_mismatch`；实例未声明 `supports_interrupt` 返回 `422 interrupt_unsupported`；没有无终态的 `accepted` 活跃请求返回 `409 no_active_turn`。这些拒绝都不会发送 `chat_stop` 或伪造中断。
- 停止请求只在已存在 `chat_events` 中追加 Server 权威 `stop_requested` 事件（payload 只含 `kind`），并在同一 `IMMEDIATE` 事务里核对请求仍为 `accepted` 且尚无 `terminal`。重复点击幂等返回 `202 {state:"stop_requested", request_id}`，不追加重复标记也不重复下发。Server schema 保持 v4，表/列/CHECK/索引不变，因此没有迁移或升级；`GET /api/sessions/{id}` 的 `events` 保留停止标记，并额外返回 `active_request_id`、`stop_pending` 与 `target_capabilities.supports_interrupt`，刷新后由事件和顶层字段一致恢复“正在停止/等待确认”。
- Server 通过 `TargetBroker` 的同一代次门锁、等待表与独立 `stop_outbound` 通道发送 `chat_stop`，等待有界 ACK。一旦 `stop_requested` 已持久化并入队，出站帧由连接写循环独立持有，不依赖 HTTP 等待者存活：浏览器取消/刷新只结束等待，不会在写循环取帧前丢弃停止请求；只有连接代次替换、环境撤销或真实传输故障才中止该帧（与 ADR-0016 的聊天下发边界一致）。因此 `AlreadyPending` 幂等返回 `202` 而不重复入队，Daemon 侧另有 `stop_forwarded` 幂等保护。传输超时保留 `stop_requested` 并返回 `202`（不伪造失败或中断），明确 ACK 拒绝、代次变化或发送失败追加 `stop_failed { error: <白名单> }` 并清除待确认状态；进程崩溃后遗留标记的自动恢复不在本决定范围（留给 #16）。`stop_requested`/`stop_failed` 向会话所属账号的浏览器 WSS 广播。
- Server 从不把停止请求本身写成 `terminal(interrupted)`。只有 Daemon 上报且通过白名单/绑定/代次/请求关联校验的 `terminal` 事件才会持久化并广播；既有终态单调规则继续生效：自然完成/失败先到时保留 `succeeded`/`failed`，重复或矛盾的 `interrupted` 终态被拒绝。终态在同一事务中把该请求尚未结算的 `pending/claimed/uncertain` 交互收敛为 `expired` 并广播 `interaction_resolved`，不会误授权。

### Daemon 停止与终态

- Daemon 在解析/启动适配器之前先登记活跃请求，并通过内部 readiness 通道在适配器解析失败、`adopt_session` 核对失败或 `open_turn` 调用失败时发布不可中断的 readiness 结果，仅在 `adopt_session` 核对通过且 `open_turn` 成功后发布可中断能力（避免排队停止先于 prompt 到达上游而误得 `not_active`）；`chat_stop` 在冷启动窗口等待该结果而不是得到 `not_active`。收到 `chat_stop` 后按 `request_id + session_id` 查活跃请求，并依次核对协议白名单、环境、Server 预期账号、本地配对账号、实际有效 UID、活跃请求环境与连接（由 Broker 代次绑定保证，ACK 原样回显代次）。未知/错误会话/请求/账号/环境不调用上游，只返回白名单 outcome；同一活跃轮次的重复停止通过内存转发标记幂等返回 `accepted`，不重复调用上游。
- 核对通过后调用 OpenCode 适配器真实 `interrupt`（`POST /api/session/{native}/interrupt`）：`interrupted:true` 返回 `accepted`、清理该请求的本地 pending 审批/提问（避免停止后仍误答）并保持等待上游事件；`interrupted:false` 返回 `not_active`；上游 HTTP/传输/协议错误只折叠为 `conflict`/`failed`，不泄漏原始错误体。只有收到上游 `session.execution.interrupted`（或等效终止）并产生 `terminal(interrupted)` 才上报中断。停止与自然完成竞态时轮次单一终态先到者生效，已确认的 `succeeded` 不会被迟到中断覆盖。
- 429/`RateLimited` 的失败继续通过安全映射写入 `terminal(failed, error=rate_limited/quota_exhausted)`，不重试、不创建新会话、不切换账号/模型。

### Web 五态与呈现

- Web 明确渲染 `running`/`waiting`/`succeeded`/`failed`/`interrupted` 五态（含“等待处理/等待审批”“正在停止，等待确认”“已提交，等待执行”子态），状态元素带 `data-state`，颜色只使用 `--success`/`--warning`/`--danger`/`--accent` 等主题变量与 Lucide 图标。等待停止确认时显示“正在停止，等待确认”，绝不显示“已中断”；只有权威详情或 WSS 的 `terminal(interrupted)` 到达后才显示“已中断”。
- 停止按钮仅在 `target_capabilities.supports_interrupt === true` 且存在无终态的 `accepted` 活跃请求时出现（缺失/旧端一律隐藏）；环境离线、连接未就绪或无有效代次时按钮禁用并说明原因。点击后立即进入可见忙碌态（`aria-busy`、禁用重复点击），POST 只带当前连接代次；自然完成先到时终态覆盖并移除停止态，服务端 4xx/失败或迟到响应只提示原因并核对详情，不伪造终态。停止状态和错误按 `session_id::request_id` 隔离，切换会话不串。
- Web 仅把在线当前代次的 `interrupt_capability: supported/unsupported` 当作权威结果并更新已确认能力；`unknown` 不覆盖历史确认值。若此前已确认支持，保留停止按钮但禁用，并以 `aria-describedby` 关联“当前连接尚未确认能力”的原因，直到权威 `supported` 恢复可用或 `unsupported` 隐藏；没有已知支持能力时不显示可点击按钮。旧 Server 缺少三态字段时，回退到原有“环境在线且有有效代次则布尔值为权威，离线/无代次保留已确认值”的兼容行为。
- `rate_limited`/`quota_exhausted` 失败显示“执行失败（额度耗尽）”及“不会自动切换账号、模型或自动重试”的说明，提交阶段 429 错误也显示同类安全文案；不展示上游原始错误体/响应头。

## 备选方案

- **把 `"interrupt"` 混入 `interactions` 数组**：交互回复与主动停止的控制语义、权限和等待表不同；采用独立 `supports_interrupt` 布尔字段，同时保留 #36 的 `target_capabilities.interactions` 不变，避免旧 Daemon 把“能看到审批”误当成“能停止”。
- **点击停止就立即写 `interrupted` 或依赖 `chat_stop_ack` 判定中断**：会伪造未生效的中断并破坏终态单调规则；只接受权威 `terminal(interrupted)`。
- **为停止状态新增 Server 表/列并升 schema v5**：需要新的无迁移门禁且收益有限；用现有 `chat_events` 追加 Server 权威事件并在详情派生 `stop_pending` / `active_request_id`，保持 v4 严格结构与既有库拒绝规则不变。
- **看到 429 自动切换账号/模型或重试**：违反 ADR-0014 与 #7 范围；只呈现安全失败类别，由用户决定是否手动重试或另选实例。

## 影响

- 更新 `packages/protocol`、Server、Daemon、Web 的 README 与跨端测试；`PROTOCOL_VERSION` 保持 1，Server schema 保持 v4。
- 混合部署时旧 Daemon 省略 `supports_interrupt`，新 Server 拒绝停止（`422 interrupt_unsupported`）且不发送未知帧；旧 Server 不发送 `chat_stop`，新 Daemon 的聊天/交互保持兼容。
- 断线保活、重启恢复、历史游标补发、长期授权/自动账号接力仍属 #16 系列或其他 ticket，不在本决定内。
