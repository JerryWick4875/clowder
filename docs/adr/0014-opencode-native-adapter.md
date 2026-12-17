# ADR-0014: OpenCode 原生 HTTP/SSE 适配器的过程边界与契约范围

- 状态：accepted
- 日期：2026-12-17
- 相关：[ADR-0005](0005-agent-adapters.md)

## 背景

#12 为 #7 接入首个 Agent Adapter：OpenCode v2.5.1 适配器。它通过本机 `opencode serve` 的
HTTP/SSE 原生接口操作会话，需要明确几项会长期约束后续 Web 直聊和中心调度的边界：

- 上游进程如何启动、连接和隔离，凭据与环境秘密留在哪里；
- 事件词汇表和公共会话 API 放在哪个包，是否已经是共享中心契约；
- 全局 SSE 流与单个会话、单轮执行之间如何隔离，断连和历史恢复如何 fail-closed；
- 表单、审批等控制面对象的真实 wire 形状及证据来源。

这些约束目前只落在 `apps/daemon/src/opencode.rs`，没有 ADR 记录；按仓库规范，新的跨模块
数据模型和长期技术约束需要先有决定。编号 0013 已由 #11 使用，本决定使用 0014。

## 决策

### 原生接口与过程边界

- 只使用 OpenCode v2 原生 HTTP/SSE 接口，不经过 ACP 或终端文字推断。适配器只管理自己创建的
  会话（`owned_sessions`），所有会话操作先校验归属。
- 两种来源都在本机：
  1. `launch()` 启动隔离子进程 `opencode serve --hostname 127.0.0.1 --port 0`，使用独立临时
     XDG 根目录、清空环境后只透传已授权的 `PATH` 与 `LITELLM_API_KEY`/`LITELLM_BASE_URL`，
     使用临时随机 Basic auth 密码；只停止自己启动的子进程。重复 `launch()` 或实例替换先停止
     旧子进程并清除旧归属，不遗留后台进程。
  2. `connect_trusted()` 只接受显式配置的 `http://127.0.0.1:<port>` 或 `http://[::1]:<port>`，
     端口必须合法非零；不接受主机名、局域网地址或带路径/凭据的 URL。
- 控制面与 SSE 都使用同一个禁用代理与 HTTP 重定向的客户端；3xx 响应按失败关闭处理，不跟随
  跳转离开指定端点。普通 HTTP 请求、会话发现、prompt 发送和 SSE ready 握手分别有明确截止
  时间（`http_timeout`、`model_discovery_timeout`、`prompt_timeout`、`sse_ready_timeout`、
  `launch_timeout`），单轮执行由 `turn_timeout` 按阶段退出；长期复用的 SSE 流不设置短全局
  HTTP 超时，避免打断正常长流。
- 凭据只传给获准的本机实例。上游 stderr 只做有界排空并丢弃，启动异常只返回安全错误类别和
  状态（退出状态、错误 kind），不包含上游原始 stderr 或环境值；敏感持有者（可信端点、
  endpoint auth）不提供明文 `Debug`。
- 上游会话错误（`session.execution.failed`、工具失败、消息历史中的 idle/工具错误）只投影为
  结构化安全类别 `SafeError { category, http_status? }`；原始 `response.body`、响应头、
  provider message、URL 和内部配置一律不进入公开事件、历史、`TurnResult` 或测试失败输出。
  HTTP 429 与执行错误中的 429 均归类为 `RateLimited` 失败，不重试换账号或回退模型；中断
  原因只转发 `user`/`shutdown`/`superseded`/`inactivity`，未知值折叠为安全标签。

### 会话绑定与权限范围

- 创建会话时保存 canonical 工作目录和实际选定的 `providerID/id/variant`；每次发送下一轮
  （`prompt`/`open_turn`/`run_turn`）以及回复审批或表单前，先通过本机 `GET /api/session/:id`
  重新核对同一绑定。目录或模型/variant 漂移、无法读取或无法核对时拒绝该动作，且不发送
  任何 prompt 或审批回复。`stop()` 与实例替换清除已有会话归属，不对任意历史会话扩权。
- 权限范围辅助函数只对可验证的明确文件路径动作（`read`/`write`/`edit`/`patch`/`delete`）
  给出 `in_scope`；未知动作、空路径、通配符、`..` 逃逸、符号链接逃逸以及无法核对的悬空或
  缺失后代一律不给出允许范围提示。审批仍由调用方显式决定，适配器从不自动批准。

### 事件、轮次与隔离

- 原始 SSE 流是适配器私有的，不通过公共 API 暴露。`ActiveTurn::next_event()` 按目标会话过滤，
  其他 OpenCode 会话的实时正文、工具、权限、表单和终态不会到达调用方。
- 单轮累计只接受本轮 `session.inbox.delivered` 之后的文本、工具、提问/审批、表单与显式执行
  终态；同会话旧轮或另一轮送达前的事件被忽略，另一轮送达会在本轮尚无终态时判
  `Incomplete`。事件解析异常或流错误同样标记本轮不完整，后续终态不能把它翻成成功。
- 历史恢复按 idle 标记切分轮次段：仅当本轮的 user 消息是该段内唯一已投递 user prompt、且段内
  有本轮 idle 标记时才恢复成功。v2.5.1 两次 idle 之间可以有多条已投递 user prompt，未投递的
  不会进入历史，单看用户条数不能把下一条 idle 断言给其他轮次；因此重叠或歧义历史一律保守判
  `Incomplete` 且不返回未确认的文本/工具。历史查询当前只取 `order=asc&limit=200` 的一页，
  未做游标分页；超出该页导致无法定位本轮时按 `Incomplete` 处理。
- 同一适配器实例内同一会话的活跃轮次互斥；并发打开会返回协议错误。审批与表单的待决条目只在
  本轮内按同会话的 reply/cancel 清除，适配器从不自动授权。
- SSE 使用字节缓冲按帧边界（LF、CRLF、EOF 尾帧）切分后严格解码 UTF-8，不按 HTTP chunk 做
  有损转码；坏编码、超长字段或超长帧按协议错误拒绝。

### 表单 wire 与证据

- OpenCode v2.5.1 的表单选项是对象 `{value, label, description?}`，与固定源码
  `packages/schema/src/form.ts` 的 `Form.Option` 一致，也由 #9 隔离探针真实 wire 日志确认；
  #9 的两份自建隔离记录与固定源码、实际证据多点一致。仓库内
  `docs/research/opencode-v2/fixtures/native-form-created-wire.json` 只从
  `.scratch/m1-batch/9/work/.scratch/oc-probe/native-features/events-raw.json` 投影
  `form.created` 的 `id/created/type/data.form` 相关字段并去掉本机路径，作为真 wire 证据；
  旧的 `native-question.json` 是研究摘要投影，其裸字符串 options 不当作原生 wire 输入，适配器
  拒绝裸字符串 options。
- 增删表单字段或选项形状时，必须同时更新 schema 依据和 wire fixture，保留准确出处与脱敏。

### 对共享中心契约的范围

- 本阶段事件词汇表、`TurnResult`、审批/表单结构放在 `apps/daemon/src/opencode.rs`，是 Daemon
  的公共适配器接口，**不是**已经冻结的跨应用共享契约。按 `apps/` 之间不互相依赖的规则，Web 和
  中心只能通过 Daemon 的公共 API（后续的传输接口）消费，不能直接依赖 Daemon 内部模块。
- 当 Web 直聊或中心调度真正需要这些类型跨进程/跨包传输时，再在 `packages/protocol` 或新的
  共享包中抽取稳定 DTO，并另写 ADR 说明兼容窗口；本次不提前创建共享包，也不改 Web/中心。
- 原生 HTTP/SSE 的过程管理、隔离与 fail-closed 规则由本 ADR 约束；后续 #13 及后台服务、
  插件市场不在本次范围。

## 备选方案

- **全部走 ACP**：会丢失原生表单、审批、历史和 inbox 关联语义，也无法保留已实测的 v2 能力。
- **把全局 SSE 流或原始事件直接暴露给调用方**：其他会话的正文、工具和权限会泄漏到调用侧，
  也把单轮关联责任推给上层，未采用。
- **原样转发上游错误对象或 provider message**：会泄漏响应体、响应头、密钥、URL 和内部配置；
  只保留安全类别与允许的 HTTP 状态，未采用原始错误透传。
- **按 HTTP chunk 有损解码 UTF-8**：会把跨分片的汉字替换成 U+FFFD，直接破坏中文主路径，未采用。
- **接受表单 options 为裸字符串**：与 v2.5.1 schema 和真实 wire 冲突，会掩盖真实协议错误，未采用。
- **给整个 reqwest 客户端设短全局超时**：会打断正常长流；改为按操作/阶段设置截止时间。

## 影响

- `apps/daemon/README.md`、ADR-0005 与本 ADR 共同说明适配器的原生接口、过程边界和真实证据来源。
- 公共测试覆盖跨 chunk 汉字、CRLF/EOF 尾帧、坏编码/超长帧、重定向不离开端点、凭据不落日志、
  其他会话/旧轮事件隔离、同会话并发、跨轮历史恢复、合成泄漏标记脱敏、HTTP/执行 429 不换账号、
  目录/模型漂移正负回归、重复 launch/stop 进程清理、卡住的本地 stub 截止时间、长流复用和断流
  历史核对。
- 后续接入 Web 直聊或中心调度时，需要先补 Daemon 对外传输契约和共享 DTO 的 ADR，不在本适配器
  内直接跨 `apps/` 依赖；长历史分页若后续需要完整恢复再单独补实现与回归。
