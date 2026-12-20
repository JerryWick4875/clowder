# ADR-0016: Web 直聊的共享帧、会话持久化与请求去重

- 状态：proposed
- 日期：2026-12-17
- 相关：[ADR-0004](0004-sqlite.md)、[ADR-0009](0009-https-websocket.md)、[ADR-0014](0014-opencode-native-adapter.md)、[ADR-0015](0015-target-selection.md)、[ADR-0018](0018-stop-status.md)、[ADR-0019](0019-daemon-disconnect-buffer.md)、[ADR-0020](0020-server-recovery-reconnect-sync.md)

## 背景

#14 要在现有目标选择和 OpenCode v2 原生适配器之上落实 #7 AC04、AC05、AC07 的正常路径：用户
选好目标后直接发消息，第一条消息创建一条 Clowder 会话并持有原生会话映射；重复点击或同一请求
重传不能重复执行；浏览器关闭不取消；Server 与 Daemon 各自在本地 SQLite 保存恢复会话所需状态。
ADR-0014 约定事件词汇表留在 Daemon，跨进程传输时需要补共享 DTO 与兼容说明；ADR-0015 只覆盖目标
选择，不含消息执行与持久化格式。本决定记录新的共享帧、两端持久化和安全绑定约束；完整断网恢复
与历史补发留给 #16，提问/审批交互留给 #15。

## 决策

### 共享帧（`packages/protocol`）

- 新增文本帧 `chat_submit`、`chat_ack`、`chat_event`，不改变 `PROTOCOL_VERSION = 1`、配对/鉴权/
  心跳和现有 `target_request` / `target_response` 帧。
- `chat_submit` 由 Server 发往环境当前活跃 Daemon 连接，包含 `request_id`、`session_id`（Clowder
  会话标识）、`environment_id`、`instance_id`、规范化 `directory`、Server 从配对记录填写的
  `expected_system_account`、`allow_create_session`、`provider_id`/`model_id`/`variant` 与 `text`。
  `allow_create_session` 由 Server 根据持久化请求/会话记录决定（只有该 Clowder 会话的第一条请求为
  true），Daemon 据此在缺少本地原生映射时拒绝续聊而不是静默创建新上下文。原生会话标识与 Agent
  登录配置按父 spec #7 留在运行环境，不进入任何共享帧；浏览器不能直接构造或发送这些帧。
- Daemon 在任何实例探测、目录校验或工具启动前核对环境、Server 预期账号、本地配对账号、实际有效
  UID 账号与实例配置一致；重新用 OpenCode 适配器 `validate_directory` 校验目录（发送的是规范化目录，
  规范化结果必须逐字节一致），首次消息在适配器启动完成后、调用上游创建接口前重新核对原始规范目录；续聊先通过
  `adopt_session` 重新解析目录并要求与传入持久化规范目录逐字节一致后再核对上游绑定；变化返回
  `invalid_directory`/`session_binding_changed` 且禁止创建或发送 prompt。错误只返回白名单类别。
- `chat_ack` 回显环境、Clowder 会话和请求标识，`ok` 为真时不带原生标识（原生映射只由 Daemon
  本地 SQLite 保存），为假时只带白名单 `error`。Broker 在判断 `ok` 前统一核对帧类型、请求 ID、
  环境 ID 与会话 ID，任何错误绑定（包括成功/失败 ACK 的错误会话）返回 `Mismatch`；随后校验
  `ok`/`error` 组合，`ok:false` 缺错误、未知错误或 `ok:true` 带错误等矛盾字段归
  `InvalidResponse`，Server 保持提交结果不确定。
- `chat_event` 只承载白名单事件：`status(running)`、`delta`、`text`（仅来自
  `session.text.ended`）、`tool`（pending/called/succeeded/failed 与名称）、`permission`
  （仅 id 与白名单动作，不含原始资源或命令）和 `terminal`（succeeded/failed/interrupted/
  incomplete 及白名单错误类别）。适配器原始事件、上游错误体、响应头和 provider message 不跨进程。
- 单条 `delta` 或 `text` 最多 512 KiB（UTF-8）。Daemon WSS 的单帧和整条消息上限均为
  3 MiB + 4 KiB，覆盖 JSON 最坏六倍转义及标识和结构开销。Daemon 发送前核对内容和编码后大小，
  超限只对本轮报告 `incomplete(stream_error)`。浏览器发往 Server 的上限保持 64 KiB。
- Server 事件处理必须收到已认证 Daemon WSS 的 `(environment_id, generation)`，在同一个共享代次
  门锁临界区内完成最后 Presence/Broker 代次校验、连接环境/帧环境/持久化环境核对、会话/请求关联
  校验、拒绝 `failed` 请求事件、事件持久化与广播（内部校验函数不重复取锁；锁顺序固定为代次门锁
  → 连接/等待表/本地存储）；允许 ACK 与事件紧邻的正常时序（`submitting`/`accepted`/`uncertain`
  且关联正确）；终态同时校验组合语义（`succeeded` 必须无 `error`，断流/超时等错误不得与成功组合），
  同一请求已有终态后的矛盾或重复终态拒绝持久化与广播；认证/环境/会话/请求/代次校验通过的 Daemon 执行
  事件证明该请求已被接受，写入事件的同一事务内将对应 `submitting`/`uncertain` 请求条件更新为
  `accepted` 并清除提交错误，绝不覆盖 `failed`，已 `accepted` 不可降级；标识符先按格式校验，非法值
  不写原始字段到日志。
  连接替换或撤销完成后旧代次无法再写入事件；未知请求/环境不符/字段不合白名单/旧代次的帧丢弃，
  不能把断流或未知事件变成成功。

### ADR-0016 引入的 Server schema v3 与浏览器接口（后续由 ADR-0017、ADR-0020 扩展至 v5）

- `SCHEMA_VERSION` 从 2 升为 3：`init` 在单个 `IMMEDIATE` 事务中直接创建 v3（新增
  `chat_sessions`、`chat_requests`、`chat_events` 及索引）；`serve` 严格校验 v3、至少一个账号和
  非 WAL，不迁移、不改写旧库；v2 及更旧/未知/结构不匹配数据库原样拒绝。Server 仍使用默认回滚日志
  模式与单一 SQLite 文件。
- `chat_sessions` 保存所有者账号、环境、实例、原始与规范化目录和实际模型/variant（不含原生会话
  标识）；`chat_requests` 以 `request_id` 为主键保存用户文本、目标绑定和提交状态
  （`submitting`/`accepted`/`failed`/`uncertain`）；`chat_events` 保存白名单事件的序列化 JSON 和
  每会话序号。消息文本、目录和凭据不写入日志，日志只记录不透明请求/会话/环境标识、实例标识与
  白名单结果类别。
- 浏览器接口沿用登录、同源 `Origin` 与 `X-CSRF-Token` 和账号归属隔离：
  - `GET /api/sessions` 只列当前账号且至少有一条非 `failed` 请求的会话（含设备、账号、实例、目录、
    模型与首条消息文本，不猜标题，不包含原生会话标识）；首次请求确定失败、从未建立有效会话的
    记录仍保留在数据库中供幂等重传但不进入列表，避免留下无法续聊的 ghost 会话。`GET /api/sessions/{id}`
    只返回当前账号拥有的会话、请求与已持久化事件，其他账号同 404。
    详情的会话归属、请求和事件在同一 SQLite 读取事务中查询。
  - `POST /api/sessions` 发送首条消息或续聊。首条消息携带当前环境/实例/目录/规范化目录/连接代次、
    模型/variant、`request_id` 与文本；Server 再次核对环境归属、身份 active、在线和连接代次，并把
    目标绑定交给 Daemon 复核。续聊携带 `session_id`、当前连接代次、`request_id` 与文本，Server
    使用已持久化的目标绑定并再次核对环境授权、在线与代次。`request_id` 为浏览器为一次发送尝试生成
    的稳定不透明标识（16–128 位字母数字/`-`/`_`）。
  - 所有已有 `request_id` 分支及首次续聊带 `session_id` 的请求都核对文本、会话及本次提供的完整目标
    绑定（环境/实例/目录/规范目录/模型/variant），不一致返回 `409 request_conflict`
    （`state: failed`）、不创建请求记录且不下发；命中已有请求时重新读取持久化会话，不能使用本次临时
    构造的会话。已 `accepted` 直接返回同一条会话/请求；
    `failed` 返回同一错误；`submitting` 返回 `state: submitting`；`uncertain` 通过事务条件更新
    `uncertain → submitting` 只让一个重试者取得下发权，其余请求看到 `submitting`，由 Daemon 本地
    去重。请求状态转换使用预期状态与每次下发独立 `attempt_id` 的条件更新，禁止 `accepted` 被迟到失败/超时
    或旧下发尝试覆盖；正常完成解除取消收尾守卫职责，取消时只按自身 attempt id 条件收尾；Daemon
    对仍在 pending 的重复请求等待超时返回 `request_in_progress`、无法核实本地请求状态返回
    `request_unverified`，Server 将两者条件更新为 `uncertain` 并返回结构化 `state: uncertain`，
    条件更新未命中时重读持久状态；等待 ACK 的 HTTP future 被取消时，作用域收尾把仍处于
    `submitting` 且结果未知的请求条件更新为 `uncertain`（`request_cancelled`），同请求重传仍可
    核实最终状态。Server 维护当前活动下发尝试集合并在插入/重试认领前登记；存储故障恢复后同
    `request_id` 重传若证明旧 attempt 已退出，按 `request_id + attempt_id + submitting` 条件
    收敛为 `uncertain` 再走单赢家重试，禁止仅凭时间重新下发仍在活跃执行的请求；进程重启遗留
    `submitting` 的自动启动收敛留给 #16（同 ID 重传仍可在无活动 attempt 时条件收敛）。
  - Server 将目标查询与提交帧经 `TargetBroker` 的同一代次门锁、Presence/Broker 当前代次与等待表
    发往当前 Daemon 连接；连接替换、断开或撤销使等待中的请求失效/取消，发送 future 每次推进仍按
    共享代次检查与中止规则处理。目标查询与聊天下发一旦已开始写入 WSS，由连接循环独立于浏览器 HTTP
    等待者持有直到完成；浏览器关闭、取消等待或目标请求超时只结束等待，不因此中止共享 Daemon 连接，
    聊天等待者按自身 attempt 条件收尾为 `uncertain`；环境撤销、代次失效、真实发送故障及有界写入
    期限（5 秒）超时仍中止连接。Daemon 连接使用独立读写循环，写入 Pending 时仍处理同 socket 的
    ACK、目标响应、执行事件与心跳存活，控制帧与出站写共用有界写入期限。等待超时或传输结果不明时将
    请求标为 `uncertain` 并返回明确错误，不能宣称未提交。
- 浏览器 WSS 新增 `chat_event` 推送（含会话、请求、序号和事件），仅发给会话所属登录账号的连接；
  服务端广播 lag 时发送 `chat_resync` 提示前端重新获取详情；断开或晚到响应不改变已持久化状态。

### Daemon 本地 SQLite 与执行生命周期

- Daemon 在受限状态目录保存独立 `chat.sqlite`（Unix 新建用 `create_new` + `0600`，权限设置失败即
  终止初始化，`PRAGMA user_version = 2`），`chat_sessions`（Clowder 会话到原生会话、环境、
  实例、目录、模型映射）和 `chat_requests`（稳定请求标识、绑定字段、文本、pending/accepted/failed
  状态与安全错误）之外，#38 新增 `chat_outbound_events`、`chat_event_sequence` 与
  `chat_session_buffers`；有界缓冲、序号和截断语义见 ADR-0019。判断主文件是否存在之前先拒绝任何 `-wal`/`-shm` 文件（含符号
  链接），新建路径在创建文件后、打开 SQLite 前再次确认；发现这些文件返回 `WalUnsupported`，不创建
  主文件、不改动这些文件。已有数据库先用只读不可变连接严格校验版本、对象清单、字段、
  主键、表定义与状态 CHECK 精确约束（与当前版本预期 SQL 规范化匹配，且规范化保留单引号字符串
  字面量的大小写与空白）、`PRAGMA index_list`/
  `index_xinfo` 的索引唯一性/来源/部分索引属性与键列，再打开读写；拒绝无关 v0、未知版本、同名
  错误结构或唯一/部分索引、错误 CHECK、WAL 模式/`-wal`/`-shm` 文件与非安全路径，保持文件原样，错误映射为独立安全
  类别（如 `chat_state_unsupported_version` / `chat_state_invalid_schema` /
  `chat_state_permission_failed`），不再借用协议错误。该文件与身份凭据一样不进入仓库或被读取为
  全局 Agent 配置。选择 `rusqlite` 与 Server 已有版本一致（MIT，活跃维护，bundled SQLite，不新增
  额外 SQLite 传递依赖），用于本地受限状态存储；备选为手写/SQLite C API 绑定或序列化 JSON 文件，
  前者维护成本高、后者缺少事务约束/原子去重；安全风险为 bundled SQLite 的攻击面与本地文件内容
  敏感性，通过受限目录/文件权限、严格 schema 校验、参数化查询、仅本机合成/用户数据及不启用 WAL
  控制。
- 每个 `chat_submit` 先核对连接身份、请求标识与基本字段格式，再查本地请求表：命中已有请求时核对
  完整绑定与文本并返回持久化结果，不重新依赖当前目录/实例可用性，数据库查询失败明确失败且不会
  继续首次创建路径；绑定不一致返回 `request_conflict`。首次请求在产生任何上游创建副作用前通过
  `IMMEDIATE` 事务插入 `pending` 占位原子取得执行权，同一 Clowder 会话的首次原生映射再用会话锁
  串行化；并发同请求在有限等待后读取同一持久化结果，只产生一次上游 `create_session` 与一次
  prompt；等待既有 pending 超时返回 `request_in_progress`，查询既有 pending 失败返回
  `request_unverified`，均不当作确定拒绝。只有 `allow_create_session` 为真且不存在本地会话映射
  时才可调用 `create_session`；续聊缺少映射返回确定错误 `session_mapping_missing` 且不调用
  `create_session`/prompt，首条消息重传仍先按原请求身份与持久记录去重。普通会话创建失败不驱逐仍
  可能被其他会话使用的共享适配器；适配器按 `adapter_key` 串行启动、不同键可并行复用；同一原生
  会话的活跃轮互斥由 ChatService 跨适配器维护，适配器恢复归属入口 `adopt_session` 收窄为
  `pub(crate)` 且只从可信持久化映射调用；失败终态类别共用同一安全转换函数。完成或失败时条件更新
  pending；上次进程遗留的 pending 在打开数据库时按失败关闭，避免重复创建。持久化确认后发送
  ack，再由 Daemon 服务级任务表异步执行该轮，页面关闭、浏览器断线或 Daemon WSS 断开都不会触发
  取消/中断指令；#38 起活跃轮次与适配器跨重连保留，事件先进入本地有界缓冲，详见 ADR-0019。
  跨进程补发与去重由 #39 决定，历史补查仍按各自 ticket 处理。
- Daemon 使用 OpenCode 适配器 `open_turn`/`ActiveTurn` 消费真实增量、文本结束、工具、权限与终态；
  `session.text.delta` 只作为增量，最终文本只接受 `session.text.ended`；`permission.asked` 只展示
  并保留等待状态，从不自动回复；流关闭、解析/流错误或超时在无本终态时报告 `incomplete`，永不报告
  成功。每个 Clowder 会话与请求在本地隔离，同一适配器可并行运行不同会话，同一会话并发由适配器
  既有活跃轮互斥约束。
- 适配器 `create_session` 改为 `&self` 并内部保护已拥有会话映射，新增 `adopt_session` 在 Daemon
  重启或缓存重建后通过上游 `GET /api/session/:id` 核对规范目录与模型/variant 后重新建立归属；
  否则拒绝该轮。每轮逐事件外层超时默认 180 秒（测试可注入更短超时），静默流或等待授权一直无终态
  时报告 `incomplete(error: timeout)`，不会推测成功；`permission` 等待状态在超时前已按事件展示。
  实例根目录由模型选择的稳定 FNV-1a 标签派生（不依赖 Rust `DefaultHasher` 的跨版本稳定性），
  后续可改为持久化实际实例根目录。

### Web 交互与状态

- 正式入口在目标选择面板暴露“已校验目标”（环境、设备、账号、实例、目录、连接代次、模型/variant）；
  只有模型与所需思考强度都有效时才可发送。新增会话列表、历史与消息区：列表可重新打开会话，切换
  会话分别保留草稿、错误与重试记录，晚到的详情响应按选择代次丢弃；提交响应晚到时只更新原会话
  列表/草稿/提交记录，只有选择代次仍匹配才修改当前视图与提示；渲染详情要求会话 ID 匹配当前选择。
  首次 POST 成功若当前打开的会话 ID 等于响应会话 ID（包括列表先返回 `submitting` 记录后用户打开
  它），合并响应请求并刷新详情但不得强制切到其他会话；首次确定失败后重新获取权威会话列表并移除
  已确认不可见的 ghost 会话，仅保护列表请求发起之后由本地 POST 确认的新会话；当前会话收到未知请求
  事件或仍为 `submitting`/`uncertain` 的请求事件时重新获取权威请求记录；单条请求状态更新按原位置
  替换，只有完整详情快照负责决定请求顺序。
  输入框支持 Shift+Enter 换行，Enter 发送在 `isComposing`/组词期间不触发；提交中按提交键禁用重复
  点击并显示忙碌（切换到其他会话仍可操作），响应体只解析一次并同时提取 `error` 与 `state`：
  结构化状态优先，明确失败保留输入并释放请求 ID，`uncertain` 保留同一 `request_id` 与“重试提交”，
  `submitting` 保留同一 `request_id` 与“继续提交”；重试记录对已有会话以 `session_id` 为稳定绑定，
  新会话使用完整目标绑定，按钮文案/提示/复用判断共用同一匹配结果，切换或清空顶部目标不得影响
  已有会话重试 ID。顶部目标变化只递增新会话选择代次，已有会话选择不变；已有会话提交成功只看当前
  `activeSessionId` 是否仍等于原会话（不因 A→B→A 的选择代次阻断），合并响应请求并刷新详情，合
  并请求状态时终止态不回退（旧快照不能把 `accepted` 覆盖为 `submitting`），刷新同会话保留已确认
  详情。草稿维护单调编辑版本与所属目标，提交捕获对应版本与目标；成功后仅清理仍属该次提交且
  未被重新编辑的草稿，保留后续编辑，切换目标/会话不误清或遗留。草稿变化后区分上一次提交结果与
  当前新消息，复用 ID 提示只由当前草稿与发送绑定一致的 `retryForDraft` 生成，并提供恢复上次提交
  文本的核对路径。发送条件要求实时连接为 `connected`，
  首次连接建立时刷新已打开会话详情；重新登录重置事件游标并可与新连接首条事件正常显示。会话列表
  GET 响应按会话 ID 与本地列表合并，慢返回不覆盖期间 POST 已创建的会话。WSS 收到的 `chat_event`
  用逐事件队列保留同一渲染周期内每条事件，消费后由回调释放；仅当前会话保留事件批次并在详情加载
  后合并，当前会话 pending 缓冲按数量与 UTF-8 字节数设置上限，超限不保留载荷并在详情返回后从
  持久化历史补齐；未打开会话不缓存事件载荷，打开时从持久化历史恢复；详情与实时事件按
  会话 ID 和 `seq` 合并去重，旧快照不能覆盖已合并事件；服务端检测到广播缺口发 `chat_resync`，
  Web 提示并重新加载当前详情。明确终态（成功/失败/中断）后取消当前“等待授权”提示但保留授权
  历史，流中断未知时继续保留等待提示；矛盾终态（如 `succeeded` 带错误或已 `incomplete` 后出现
  `succeeded`）保守显示未确认完成；`accepted` 尚未收到运行事件显示“已提交，等待执行”，收到
  `status(running)` 或实际输出后才显示“运行中”。Web 不传输、不展示原生会话标识。
- 首次提交结果不确定时刷新列表。匹配本地请求的执行事件再次刷新列表，只有仍处于原选择时自动
  进入会话。详情和执行事件确认提交后，按请求标识和提交绑定清除相应提示与重试记录，保留后续编辑。
  合并事件后按请求核对状态，同一序号已在快照中也要核对。首次失败且权威列表已移除当前会话时
  回到新会话并保留原草稿。
- 历史与实时事件按请求/会话重建消息、工具记录、待授权与终态：只按实际事件显示，不猜标题/进度；
  等待授权显示“等待授权”与白名单动作及后续提供处理入口的说明（无操作按钮）；`incomplete` 显示
  “流已中断，未确认完成”而不是完成。

### 事件游标、有界分页与刷新恢复（#16）

- **Server schema v4 不变**：`chat_events` 已有主键 `(session_id, seq)` 为游标范围扫描提供有序索引，不新增表、列或迁移。`GET /api/sessions/{id}` 在同一 SQLite 读取事务中读取归属、请求、待办、能力相关派生状态（`active_request_id`/`stop_pending` 依据完整历史计算）与**最近一页有界事件**（默认 200 条），并返回 `latest_seq`、`last_seq`、`has_more`、`next_cursor`；响应不再无上限返回全部事件。兼容窗口：既有消费方读取 `events` 与既有字段保持兼容，需要完整历史的消费方按游标翻页。
- **事件游标接口**：新增 `GET /api/sessions/{id}/events`，要求登录 Cookie 且跨账号/未知会话统一 `404 not_found`。查询参数 `after_seq`（`>= 0`）按升序增量读取缺失事件，`before_seq`（`>= 1`）按升序返回更早的事件页，均不能与另一个游标同时提供；`limit` 默认 200、合法范围 `1..=500`。非法游标返回 `400 {"error":"invalid_cursor"}`，非法 limit 返回 `400 {"error":"invalid_limit"}`，未知参数返回 `400 {"error":"invalid_query"}`。响应 `{ "session_id", "events", "latest_seq", "last_seq", "has_more", "next_cursor" }`：`has_more` 表示请求方向上仍有下一页；`next_cursor` 存在下一页时作为同方向下一次请求的游标（`after_seq` 方向为本页最后一条 `seq`，`before_seq`/默认方向为本页第一条 `seq`），否则为 `null`；`last_seq` 为本页最后一条事件序号（空页为 0）。归属检查、事件页与 `latest_seq` 在同一读取事务完成。
- **Web 恢复与合并**：打开/刷新会话时使用有界详情页并在首页返回后结束详情级加载态，随后以 `before_seq` 分批向前补齐更早历史（单批最多自动 5 页，剩余由“加载更早历史”按钮按需继续）；打开/切换以及后续非增量详情刷新在 `history_complete=false` 且 `has_more=true` 时都会自动继续下一批最多 5 页（每批有界，避免 epoch 取消或交互更新后的后台补齐停滞）。加载/失败/重试及手动加载/同步失败状态可见可访问，重试成功后焦点回到消息历史区域；刷新重连或 `chat_resync` 时使用已确认的 `last_seq` 以 `after_seq` 分页补齐缺失事件并合并最新请求/待办/能力快照。增量接口 404 按旧 Server 无端点回退；500/网络等真实失败显示错误与“重试补齐事件”且不静默推进游标，只有随后详情解析与合并成功后才清除该同步错误（详情失败时保留错误入口）；合并 fresh 详情页时仅在 `fresh.events` 为空或页首 `seq <= 当前 last_seq + 1` 时接受其 `last_seq`，否则保留原游标。事件只按 `seq` 合并去重，`last_seq` 只由服务端持久化页响应推进，实时 WSS 事件不推进游标以免漏条；旧快照不能覆盖已合并的较新事件，请求终态与已处理待办（`applied`/`rejected` 对应的 `applied + decision`/`expired` 等）只向前收敛，不会回到 `pending`、重复生效或重新发送回复。
- **范围边界**：本决定不涉及 Daemon 断线本地缓存（#38）、Server 重启收敛与重连补发（#39）或 Web 断线待核对引导（#40）；不改变 `PROTOCOL_VERSION`、`packages/protocol`、`apps/daemon` 或认证/配对模型。

## 兼容窗口与升级顺序

- 新增文本帧不改变 `PROTOCOL_VERSION = 1`。混合部署时旧 Daemon 忽略未知 `chat_submit` 帧，新
  Server 的提交按超时进入 `uncertain`，不会执行或重复执行；旧 Server 不发送 chat 帧，新 Daemon
  心跳/目标选择保持兼容。建议先升级 Daemon 再升级 Server，回退反向。
- Server schema v3 不迁移 v2：按 ADR-0013 的发布前规则，新部署用 `init` 创建 v3，旧库保持原样
  被拒绝。Daemon `chat.sqlite` 当前 v2，v1 及未知版本均拒绝；无迁移规则不变。
- 协议/持久化格式变化需要同时更新 `packages/protocol` README、两端 README 与跨端测试。

## 备选方案

- **浏览器直连 Daemon 或把原始 OpenCode 事件透传给浏览器**：扩大权限与泄密面，且无法按账号归属
  持久化历史；未采用。
- **只靠浏览器内存/去重防止重复发送**：关闭页面、刷新或重传会丢失；采用 Server/Daemon 双层
  稳定 `request_id` 持久去重。
- **把聊天状态放 Server 或 Daemon 单边**：Server 重开后无法列出历史/还原请求，Daemon 重启后丢失
  原生会话映射；采用两端各自 SQLite 与各自职责。
- **重连时自动恢复/补发本轮**：跨进程补发属于 #39；上游执行流无法确认终态时仍保守报
  `incomplete`，Daemon WSS 断线保活则按 ADR-0019 继续执行，不引入未经验证的自动重放。

## 影响

- 更新 `apps/server`（schema v3、会话/消息 REST 与浏览器 WSS 推送、Daemon 帧路由）、
  `apps/daemon`（本地 `chat.sqlite`、ChatService、连接循环处理 chat 帧）、
  `apps/web`（目标回调、会话列表/历史/消息区与输入边界）、`packages/protocol` 与对应 README。
- #15 只需在现有 `permission` 等待事件和工具/终端事件上补充提问/审批/中断/失败完整交互；#16
  在此基础上补充跨设备恢复、游标补发与去重续传。
