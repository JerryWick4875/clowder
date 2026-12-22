# ADR-0014: OpenCode 原生 HTTP/SSE 适配器的过程边界与契约范围

- 状态：accepted（#92 按 S6 设计冻结 v0.3 D2 修订 `env_clear`/`HOME` 隔离与受控配置来源规则，One-way door）
- 日期：2026-12-17；修订 2026-12-22
- 相关：[ADR-0005](0005-agent-adapters.md)、[ADR-0024](0024-daemon-adapter-seam-and-process-lifecycle.md)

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
     XDG 根目录、清空环境后由受控启动器按下方「受控启动、环境与配置来源（#92 修订）」构造环境
     （原「透传已授权的 `PATH` 与 `LITELLM_API_KEY`/`LITELLM_BASE_URL`」规则被其取代），使用临时
     随机 Basic auth 密码；只停止自己启动的子进程。重复 `launch()` 或实例替换先停止旧子进程
     并清除旧归属，不遗留后台进程。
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

### 受控启动、环境与配置来源（#92 修订，One-way door）

本节取代上面关于「清空环境后只透传已授权的 `PATH` 与 `LITELLM_API_KEY`/`LITELLM_BASE_URL`」的
旧规则；`env_clear` 与隔离 XDG/HOME 仍保留，环境由受控启动器完整构造，不再做宿主环境透传。
D2 属 One-way door，本节修订须维护者在合并时显式批准。
对应实现见 `apps/daemon/src/{targets.rs,adapter.rs,opencode.rs}` 与 `packages/protocol` 的 v1
兼容能力 DTO（`PROTOCOL_VERSION = 1`，不迁移 Server/Daemon SQLite schema）。

- **受控启动器生成的环境**：`HOME`、`XDG_*`、`TMPDIR`、`OPENCODE_PASSWORD`（随机）与固定的
  `OPENCODE_DISABLE_*`/`OPENCODE_CONFIG_PROJECT_DISABLE`/`OPENCODE_FLAGS` 只由启动器生成；
  `HOME`、`CODEX_HOME`、`HERMES_HOME` 由每实例/每会话启动器生成（OpenCode `HOME` 为每实例，Codex/Hermes 为每会话），浏览器和普通 target request 不能
  指定。模型凭据仅限启动器从 Daemon 自身受限环境透传的两个固定名
  `LITELLM_API_KEY`/`LITELLM_BASE_URL`（后续可由 `credential_broker_loopback` 提供），从不来自
  `InstanceDef` 字段、`args`、`env_allowlist` 或 `config_sources`，不进入日志、帧或摘要；
  `OPENCODE_CONFIG_CONTENT` 禁止（会透传给 MCP 子进程）。
- **`InstanceDef.env_allowlist`**：最多 32 项，名字匹配 `^[A-Z][A-Z0-9_]{0,63}$`、按字典序去重、
  且必须在按工具登记的允许表内（OpenCode 当前仅 `LANG`、`OPENCODE_DISABLE_AUTOUPDATE`、
  `OPENCODE_DISABLE_DEFAULT_PLUGINS`、`OPENCODE_DISABLE_MODELS_FETCH`、`TMPDIR`）。值只能由
  受控启动器产生，不能透传宿主环境。始终拒绝 `HOME`、`XDG_*`、`CODEX_HOME`、`HERMES_HOME`、
  `OPENCODE_PASSWORD`、`OPENCODE_CONFIG_CONTENT`、`LITELLM_API_KEY`、任何 provider key
  （`*_API_KEY`）、`LD_PRELOAD`、`LD_LIBRARY_PATH`、`PATH`、`SHELL`、`BASH_ENV`。
- **`InstanceDef.args`**：最多 64 项，每项 1–1024 字节，禁止空项、NUL、ASCII 控制字符与换行；
  拒绝 shell 与包装器入口（`sh`/`bash`/`zsh`/`dash`/`fish`/`cmd`/`powershell`/`pwsh`、
  `env`/`xargs`/`eval`/`exec`/`nohup`、`busybox`/`setsid`/`script`/`timeout` 的 basename 与绝对
  路径；可 canonicalize 时同时按 canonical basename 拒绝软链绕过）和 `-c`、`/c`、`-Command`、
  `-e`、命令替换、重定向、管道、shell 连接语义。argv 逐项 `execve`，永远不经过 shell；启动后仍
  按回环 URL 复核监听地址。
- **只读 `ConfigSource`**：`opencode_project` 只接受 `root` 内安全相对路径的 `opencode.json`
  （拒绝 `..`、控制字符、绝对前缀与 `opencode.local.json`，canonical 后仍位于 `root` 内）；`opencode_global`
  只接受绝对规范化只读 `opencode.json`。两者在启动前都重新校验（边界、文件名、
  `opencode_static_config_allowed`），并把校验通过的内容复制为每实例受控只读快照
  `<instance_root>/config-snapshots/<sha256>/opencode.json`（快照根与 hash 目录 `0700`、文件 `0444`，
  `create_new` 写入、拒绝且不跟随符号链接、限定在实例根内）；`OPENCODE_CONFIG` 与生成的 XDG 配置目录内
  只读软链都指向该快照，**不指向原始工作区/宿主文件**。每次 `launch()` 都从原文件重新校验并刷新快照，
  失败仍 `StartFailed` 不 spawn；原工作区/global 文件不是运行期 live 配置源，启动后对其写入 `mcp`
  不会被 `opencode serve` 热加载（run-and-prove F1）。`codex_auth_read_only_mount`（`auth.json`）、
  `hermes_config_read_only`（`config.yaml`）、`hermes_installs_read_only_link`（`installs`
  目录软链）按工具绑定绝对规范化路径，拒绝跨工具使用；`credential_broker_loopback` 禁止 `path`，
  只接受 `http://127.0.0.1:<port>` 或 `http://[::1]:<port>`（端口非零，无 userinfo/query/
  fragment/路径）。禁止复制凭据，禁止指向完整宿主 `$HOME` 本身或把目录本身当作凭据文件。
- **第三方 MCP 进程边界（D1/D6）**：OpenCode 2.5.1 没有原生 env 白名单，MCP 子进程继承
  `opencode serve` 全部环境（V04）。因此第三方 MCP 只由独立无凭据的清环境包装器
  （`env -i`）启动：`command` 数组逐项 argv，经 `PUT /api/experimental/mcp/{server}` 注入
  **location（工作目录）级**且只是易失注入，不宣称 session 级；配置里不使用 `environment`
  字段。PUT 同步阻塞，显式 `timeout.startup` 并配更短 Daemon deadline；reload/重启/evict 后按
  摘要重放；必须经 `GET /api/mcp?location[directory]` 与 `mcp.status.changed` 对账后才报
  `Connected`；`status.error`/stderr 不进入错误、摘要或日志；替换按
  `(instance_id, canonical_location, server_id)` 串行停止旧子进程，进程标记包含
  `CLOWDER_MCP_INSTANCE`/`CLOWDER_MCP_LOCATION`/`CLOWDER_MCP_SERVER`，清理只触及同一 location
  的同一 server（退出时做全实例清理）；扫描整棵进程树（leader、descendant、独立 pgid、孤儿）
  执行 SIGTERM→SIGKILL，仅对组长在树内的 pgid 发组信号，残留进入
  `Incomplete/NeedsVerification` 而不是报成功。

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
