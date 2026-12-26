# ADR-0015: 发送前目标选择的共享契约与状态绑定

- 状态：proposed
- 日期：2026-12-17

## 背景

#13 要在浏览器确认一次请求由哪台设备的哪个系统账号、哪个 Agent 实例和工作目录执行，并展示该实例实际提供的模型与思考强度。它复用 #11 的运行环境目录与在线调度权限，以及 #12 的 OpenCode 适配器和本地模型目录；不发送会话消息，也不提供文件浏览。浏览器不能直连 Daemon，目录检查必须绑定到同一运行环境、实例和路径，晚到响应不能污染当前选择。

## 决策

### Daemon 实例配置与目录校验

- `clowder-daemon connect` 新增可选 `--instances <路径>`（环境变量 `CLOWDER_DAEMON_INSTANCES`）指向 JSON 实例配置。每个实例声明稳定 `id`、`tool`（内置 `opencode`、`codex`、`hermes`；`CodexStubFactory` / `HermesStubFactory` 是历史注册名但实际为生产适配器工厂）、绝对路径 `binary`、隔离 `root`、`allowed_directories`，可选 `system_account`；标识必须是单个普通路径组件（拒绝 `.`、`..`）、不得重复，未知工具或相对路径（含 `binary`、`root`、允许目录）在启动连接前拒绝。
- 目录列表只包含与配对身份 `system_account` 相符的实际配置实例；`not_installed` 由实际可执行文件探测得出。目录检查先核对环境标识、实例所属系统账号，再用对应工具适配器（OpenCode / Codex / Hermes）的 `validate_directory` 核对允许根目录与符号链接逃逸，然后才启动隔离实例并调用实际 `probe_directory`。缺少模型工具或思考强度能力时只返回真实字段，不补默认或模拟选项；已禁用/弃用的模型不列为可选。
- Daemon 对目录检查只返回安全错误类别（`environment_mismatch`、`account_mismatch`、`instance_not_found`、`invalid_directory`、`not_installed`、`tool_unavailable`、`login_unavailable`、`rate_limited`、`query_failed`），不返回上游原始错误、凭据或启动日志。

### 目标探测并发与队列容量（#25）

- 共享协议在 `PROTOCOL_VERSION = 1` 上新增可兼容的 `target_cancel` 控制帧（`type`/`request_id`/`environment_id`/可选 `connection_generation`）；Server 仅在目标请求已开始写入 WSS（首次 poll 发送 future 时原子置位 `dispatched`）后才发送取消帧，尚未开始写入的取消直接丢弃。旧 Server 不发取消帧；旧 Daemon 忽略未知帧且连接保活；新 Daemon 对未知请求、环境不匹配或代次不匹配的取消静默忽略且不关闭连接。
- Server 所有目标探测资源硬有界：全局在途上限 128（保留既有委派探测配额 64 不变）；每个连接 `check_directory` 上限 16、`list_instances` 独立快车道上限 4；每连接有界目标出站队列容量 32 与独立高优先有界取消队列容量 32（写循环优先消费取消帧）。在途超限或出站队列满时立即 fail-fast 返回 `429 concurrency_limit_exceeded` 并回滚等待表项与释放许可，`list_instances` 与 `check_directory` 互不饿死；离线与错代次校验严格先于并发许可，保持 `environment_offline` / `target_generation_mismatch` 稳定语义。取消帧队列满载时非阻塞丢弃并记录脱敏警告，由 Daemon 总期限兜底。
- Daemon 移除连接级注册表大锁，改为每实例独立 `Mutex<InstanceAdapterSlot>` 分片：`list_instances` 不获取任何实例锁或执行许可；同实例 `check_directory` 在同步准入阶段登记每实例有界 FIFO 队列（可取消/超时移除），先取得实例执行资格再竞争全局执行许可，跨实例并行（最多 4 个同时执行）；`check_directory` 准入合计 16（4 执行 + 12 排队），每实例上限 4（1 执行 + 3 排队），`list_instances` 独立上限 4；每连接 `probe_tasks: JoinSet` 在准入前主动回收已完成任务并保持 `len <= 20` 硬上界（达到上限绝不继续 spawn），`active_requests <= 20`；目标探测响应经专用有界出站队列（容量 32）发送，与无界 `out_tx` 解耦。锁序固定为实例槽位 → 执行许可，配合每实例准入上限避免慢实例占满执行许可。读循环非阻塞准入，超限立即返回 `concurrency_limit_exceeded` 且不清空已确认能力缓存；重复 `request_id` 判重先于容量拒绝并返回 `invalid_request`，登记在持锁临界区内完成且不覆盖既有取消句柄。
- 取消与超时收敛：Server 等待方取消/超时、连接替换或断开时 RAII 守卫清理等待表项并释放双层许可；仅 `dispatched` 的取消进入 `target_cancel` 队列。Daemon 主循环退出后在任何可能阻塞的清理 `.await` 之前立即关闭目标准入、广播取消并中止探测任务。Daemon 取消未开始请求不启动工具、不发响应并立即回收全部许可；取消已开始探测时 drop `launch`/`probe_directory` future（OpenCode 启动中子进程由 `ChildGuard` 立即强杀回收；Codex 版本检查以协作取消终止并回收进程组，取消后的等待在请求/连接持有的异步清理句柄中收敛而非阻塞唯一 Tokio 运行线程，释放实例执行资格/全局执行许可前等待实际启动+回收完成，RPC 取消通过 RAII 清除 pending 条目；探测请求/通知/拒绝应答共用单一有界单写者边界，探测写入 250 ms 预算覆盖排队与阻塞写，未写入取消安全、部分/阻塞写强杀并淘汰失效适配器，正常 Chat 执行写入不套用探测短超时/强杀策略；进程终止与回收在同一生命周期临界区串行化，已回收 PID 不再收信号，`fcntl` 非阻塞设置失败明确终止启动；Hermes 启动握手未完成阶段仍持有隔离 `HERMES_HOME` 所有权，取消清理在后台线程执行并保留所有权/执行资格直到收敛；每条清理句柄由探测请求或连接作用域持有并在完成后移除，不等待无关 Chat 清理，全局活动诊断记录有界；初始化成功后的停机由连接排空的后台单飞 teardown 收敛全部 gateway/agent 进程，断线/取消中断等待不会跳过清理，残留/失败显式记录），取消发生在 launch 阶段或已退出 adapter 时清理能力并停止 adapter，探测阶段仍存活的健康缓存 adapter 保留（但后续写阻塞会可靠淘汰失效 adapter）；排队等待实例 FIFO 资格、实例槽位或执行许可超时返回 `query_failed` 且不清理其他请求 adapter；运行超时清理能力并停止该实例 adapter；断线/替换/撤销在探测任务全部排空后置位关闭标记并并行停止该连接冻结的探测 adapter，绝不触碰 `ChatService` 的活跃轮次。响应发送在释放实例槽位与执行许可之后施加有界背压，取消或断线可立即唤醒阻塞发送并回收许可。
- 错误映射：Daemon 线缆新增 `concurrency_limit_exceeded`；Server `classify_target_error` 精确识别，旧 Server 折叠为 `query_failed`（502）安全 fail-closed。`GET /api/environments/{id}/instances` 与 `POST /target/check`/Bot 探测返回 `429 concurrency_limit_exceeded` 且不清空健康实例已确认能力（若同时存在能力投影校验失败或跨工具投影仍按 fail-closed 置 `blocked`，HTTP/Bot 路径先核对身份绑定，再统一处理异常投影与内容校验；已判定异常投影后，同响应缺失规范目录/非法交互字段以及后续普通失败/模型/目录错误都不会解除 `blocked`，仅新的有效实例答案可解除）；委派 `resolve_authoritative_target` 将 `TargetError::ConcurrencyLimit` 与 Daemon `concurrency_limit_exceeded` 映射为 `429 limit_exceeded` + `Retry-After: 1`（新 WSS resolve 为 `"limit_exceeded"` + `retry_after_secs: 1`；旧 WSS `delegation_call` 按 ADR-0030 维持旧合同不携带 `retry_after_secs`），仅推进目录指针 revision 为 invalid，不调用清空实例能力。Daemon 提供脱敏的 `TargetProbeMetricsSnapshot`、准入/执行许可直接快照与并发/队列/FIFO/锁分片定向测试，Server 与 Daemon 均覆盖突发取消/超时/断线无许可与表项泄漏。

### Server 到 Daemon 的绑定帧与浏览器接口

- 共享协议新增 `target_request` / `target_response` 文本帧；线上 JSON 的 `type` 字段对应 Rust 的 `message_type`。请求字段为 `type`、`request_id`、`environment_id`、`expected_system_account`（仅用于请求侧身份核对，由 Server 从配对记录填充，禁止浏览器指定，不在响应中回显）、`action` 以及目录检查时的 `instance_id`、`directory`。Daemon 响应只回显 `type`、`request_id`、`environment_id`、`action`、`ok`、`instances`、`instance_id`、`directory`、`canonical_directory`、`models` 与 `error`。
- 执行身份绑定：Daemon 在任何实例探测、目录校验或工具启动前核对 Server 预期账号、本地配对账号、实际有效 UID 系统账号三者一致；缺失或不一致拒绝探测并返回脱敏 `execution_account_mismatch` / `execution_account_unavailable`，不启动工具、不查询模型。实例配置 `system_account` 仅用于过滤，不得覆盖实际执行身份。
- 代次门锁与撤销：Server 只在当前活跃且身份为 `active` 的已配对运行环境对应的当前 Daemon WSS 连接上发送，并在接收时核对目标绑定字段；Presence 与 Broker 的代次注册、释放、撤销、请求登记及数据库归属撤销共享同一 `generation_gate`（锁顺序始终为代次门锁 → 等待表锁，禁止持同步锁跨 await），注册只接受更新的连接代次；连接替换、断开或撤销时立即清空等待方、发出失效通知并作废旧请求；撤销成功时 Server 直接失效 Broker 连接，不等待 WebSocket handler 退出，handler 退出仍按代次幂等清理；数据库撤销失败保留原连接。数据库撤销按登录账号归属在同一事务内校验，非所属账号返回 404 且不清理 Broker/Presence。
- 出站发送与中止（与 #14 聊天共享连接契约）：出站队列项携带请求标识与连接代次；目标查询与聊天下发使用同一统一发送路径，发送 future 的每次推进都在共享同步代次门锁内先核对 Presence 与 Broker 当前代次、连接失效以及尚未开始写入时的取消/等待状态，随后在同一临界区内轮询一次发送 future，返回 `Pending` 即释放门锁。尚未开始写入（尚未 poll 过发送 future）的请求在取消/失效时直接丢弃；一旦已经 poll 过发送 future 且返回 `Pending`，帧可能已被 WebSocket 编码/发送层接收但底层写入未完成，此时由连接循环持有至写入完成，HTTP 等待者取消或目标请求超时不再终止共享连接，避免连带取消其他会话；仅连接替换/环境撤销/失效通知、真实发送失败或有界写入期限（5 秒）超时终止该连接并释放对应代次（丢弃 socket、之后不再对该 socket 执行任何操作），让 Daemon 重连且其他等待方失败；实际已写入底层连接的字节不可撤回。Server 的 Daemon 连接拆分为独立读写循环：写入因传输背压 `Pending` 时读取循环仍持续处理目标响应、聊天 ACK 与执行事件及心跳存活，心跳/关闭控制帧与出站写都受有界写入期限约束；Daemon 侧出站 `sink.send` 同样设有有界超时，写入持续阻塞时结束当前连接并执行探测任务/注册表清理后重连。
- 等待方取消与超时：请求 future 被取消或超时时，作用域守卫在同一个代次门锁内按“代次门锁 → 等待表锁”顺序清除等待记录并发出请求级取消通知；超时操作借用 `&mut receiver` 保持接收方生命周期与守卫清理有序。Server 目标请求固定超时由 `TargetBroker::with_timeout` 短超时测试覆盖等待清理与 HTTP `504 target_timeout` 映射（未做真实 40 秒等待）；Daemon 探测任务从请求入队起设有总期限（默认 35 秒，略小于 Server 40 秒；可用 `CLOWDER_DAEMON_PROBE_TIMEOUT_SECS` 调整并用于测试；截止时间用 `checked_add` 计算，极端配置回退默认）。排队等待实例槽位或执行许可超时直接返回 `query_failed`，不清理其他请求可能正在使用的 adapter；取得实例槽位与执行许可后执行超时才停止并清理该实例缓存 adapter 再返回 `query_failed`。
- 响应与能力校验：Broker 返回请求实际使用的连接代次，HTTP 响应只使用该代次、不重读当前代次；返回前若 Presence 当前代次已不一致则返回目标失效错误。实例目录响应核对每个实例的账号与配对记录一致、工具/标签/状态白名单、格式受约束且实例标识不重复；模型目录核对 `(provider_id, id)` 唯一性以及 `name` 非空/去首尾空白/长度/无控制字符、`variants` 非空去空白/长度/无控制字符/不重复；规范目录必须是非空绝对路径且不含控制字符，异常返回目标不一致。
- 浏览器接口沿用 #10 登录会话与 #11 配对/撤销权限：
  - 环境目录、WSS 快照与邀请列表均按当前登录账号隔离：只有当前账号创建的配对邀请及其已消费邀请对应的环境可见；快照包含环境的 `connection_generation`（在线 Daemon 当前连接代次，离线为 `null`），连接替换时随目录更新推送。
  - `GET /api/environments/{id}/instances`：仅当前登录账号创建配对邀请并完成接入、身份 `active` 且在线（存在当前活跃 Daemon 连接）的运行环境可查询；其他账号或无所有关系的环境返回 404 且不向 Daemon 转发。返回环境设备/系统账号、连接代次与实例列表（含工具、系统账号、可用状态）。
  - `POST /api/environments/{id}/target/check`：要求登录会话、同源 `Origin` 与匹配 `X-CSRF-Token`，请求体 `{instance_id, directory, connection_generation}`（`connection_generation` 必填有效正整数，缺失/非法返回 `400 invalid_target`）；`instance_id` 使用与 Daemon 一致的标识白名单（非法返回 `400 invalid_target`）；`directory` 全空白、超过 4096 字符或含控制字符返回 `422 invalid_directory`，否则仅用 `trim()` 判断非空、原样发送并用于绑定（不静默改写尾随空格）。返回 `{target: {environment_id, instance_id, directory, canonical_directory, connection_generation}, models}`；Broker 在共享代次门锁与连接表临界区内同时核对 Presence 与 Broker 当前代次及浏览器选定代次，不一致返回 `409 target_generation_mismatch` 且不向 Daemon 转发；出站发送 future 每次推进时在同一代次门锁内再次核对 Presence 与 Broker 两者当前代次并轮询一次发送。Broker 返回请求实际使用的连接代次，HTTP 响应只使用该代次，不再重读当前代次；返回前若 Presence 当前代次已不一致则返回目标失效错误。明确错误包括 `invalid_directory` / `instance_not_found` / `tool_not_installed` / `tool_unavailable` / `login_unavailable` / `rate_limited` / `environment_offline` / `environment_revoked` / `target_unavailable` / `target_timeout` / `target_mismatch` / `target_generation_mismatch`。连接失效路径已有自动化验证；504 超时通过 `TargetBroker::with_timeout` 短超时测试覆盖等待清理与 HTTP 错误映射（未做真实 40 秒等待）；日志只记录白名单错误类别。
- 日志只记录不透明环境标识、请求标识、已校验实例标识、动作与白名单结果类别；未经约束的上游错误文本、目录内容、凭据或邀请不会写入日志。

### Web 状态与交互

- 正式入口使用 `@clowder/ui` 的 `ChoiceSelect`、`Input`、`Button`、`Badge`、`Empty` 组合目标选择面板：选择环境后核对设备、系统账号与稳定 `environment_id`，按该环境加载实际实例并标注工具名称、账号与未安装状态；选中可用实例后输入工作目录校验，只展示响应中实际返回的模型及其声明的思考强度选项。
- 实例目录状态以 `{environmentId, generation, instances}` 目录对象保存；渲染与提交时同步校验目录、选中实例和校验绑定是否属于当前环境、实例、原始目录与连接代次，只有匹配时才展示实例/选中实例/校验结果/模型参数并启用提交。浏览器为实例请求和目录检查维护递增请求序号，并在环境切换、实例切换、环境状态/连接代次变化、被移出目录或实时连接中断时使旧序号失效；晚到响应（含错误体读取）与错绑定的响应一律丢弃，校验绑定包含环境连接代次，任何环境签名（含连接代次）变化都无条件清空实例选择、校验结果、模型与参数选项。代次冲突响应会作废选择并重新加载实例；实时连接恢复或同一在线环境的 Daemon 连接代次变化后重新加载实例目录并要求重新校验目录。目标选择器不提供已撤销环境（原运行环境管理目录仍保留撤销记录）。离线/已撤销、空目录、空实例、未安装/未登录、工具暂时不可用、无效目录、超时/目标不可用/目标不一致、网络失败与登录失效分别显示可读提示，键盘选择与深浅色沿用共享组件。
- 当前不发送消息、不创建会话、不浏览文件，也不把原型示例数据接入正式入口。

## 协议兼容窗口与升级顺序

- 新增 `target_request` / `target_response` 文本帧不改变既有 `PROTOCOL_VERSION = 1`、配对路径、WSS 鉴权、心跳和目录消息；它们只在新的目标选择接口中使用，不持久化。
- 混合部署表现：新 Server + 旧 Daemon（同为协议 1）时旧 Daemon 只响应 ping，忽略未知目标帧，等待中的目标请求按超时错误（`504 target_timeout`）结束，不会执行探测或工具；旧 Server + 新 Daemon 时旧 Server 不发送目标帧，新 Daemon 的连接与心跳保持兼容；若任一目标帧缺少必填语义字段（例如 `expected_system_account`），新 Daemon 按失败关闭拒绝探测并返回脱敏 `execution_account_mismatch`，不会猜测或回退。
- 新增的 `target_cancel` 帧同样保持 `PROTOCOL_VERSION = 1`：仅新 Server 对新 Daemon 发送；新 Server 对旧 Daemon 时旧 Daemon 忽略未知帧、Server 仍清等待表并丢弃迟到响应；旧 Server 对新 Daemon 不发取消帧，行为兼容。
- 推荐先升级 Daemon、再升级 Server；回退时先回退 Server、再回退 Daemon（或作为同一部署一起回退）。无需协议版本升级或数据库迁移；连接在升级/回退后重新握手并按当前能力处理，旧 Server 不再提供目标选择接口。

## 备选方案

- **浏览器直连 Daemon**：绕过 Server 的登录、配对和撤销检查，且需要在浏览器保存或转发 Daemon 凭据，与 ADR-0010/0013 冲突。
- **Server 预先缓存实例与模型目录**：无法反映工具未安装、登录失效、目录权限或模型目录变化，容易展示过期或模拟选项。
- **只按环境 id 校验响应**：切换实例或目录后，晚到的同环境响应会污染新目标，故请求标识、动作、实例和路径一起绑定。

## 影响

- 新接口是后续发送会话与调度入口的前置核对 seam；发送会话在 #14 等后续 ticket 中复用这里的绑定与权限检查。
- Daemon 在建立目标注册表前通过可信操作系统接口（`geteuid` + `getpwuid_r`）取得实际有效 UID 对应的系统账号，并与配对身份绑定的 `system_account` 核对；无法确认或不一致时拒绝全部目标探测（列表/目录校验）并返回脱敏的 `execution_account_unavailable` / `execution_account_mismatch`，不启动工具、不查询模型。实例配置的 `system_account` 仍用于过滤，但不得覆盖实际执行身份，展示与执行账号以实际有效系统账号为准。执行账号核对失败时 Daemon 在连接后输出不含账号值的脱敏本地提示，目标请求全部被拒绝；Server 目录的 schedulable 字段当前仍按在线状态计算，是否纳入执行身份可用性留给 #14 明确契约。
- Daemon 本地实例配置是用户显式提供的运行环境配置，不读取用户全局 Agent 配置或凭据；OpenCode 适配器仍只操作自己启动的隔离实例，凭据不出现在日志、响应或状态目录之外的位置。目标探测注册表与任务归属于单次 WSS 连接：断线或重连时取消尚未执行的排队探测，连接任务全部退出后释放该连接的探测注册表，从而按适配器析构清理该连接已成功启动的隔离工具实例；重连后使用新注册表重新探测。同一连接内若已启动工具进程被确认退出或连接失效，清理缓存的 adapter，下次显式校验重新启动。规范目录使用 `to_str()` 无损检查，无法表示为 UTF-8 时在调用模型查询前返回 `invalid_directory`。
- 代次不变量：Presence 分配严格递增的连接代次，Broker 注册、释放、撤销与请求登记在同一 `generation_gate` 下进行；注册表仅接受比现有条目更新的代次，因此正常递增路径不会出现“Presence 已注册而 Broker 拒绝旧代次注册”的可达状态。
