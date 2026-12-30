# Glossary

项目术语。spec、ticket、测试名、代码命名都用这里的词；不要混用同义说法。

| Term | Definition |
|---|---|
| Spec | 带 `type:spec` 标签的 GitHub issue：一个场景/功能的详细规格 |
| Ticket | 带 `type:ticket` 标签的 GitHub issue：一个可独立完成并验收的功能项，含 AC |
| Development Task | 开发任务，属于一位用户、围绕一个仓库的一张 **Ticket** 持续跟踪的工作，可有多次尝试和多个 **Session** |
| Development Batch | 开发批次，本人确认的有序开发任务清单，每张票的目标与动作固定，共用指定数量的开发名额 |
| Operation Receipt | 操作回执，标明一次开发操作的请求、实际目标和可核实结果的记录 |
| AC | Acceptance criterion：可观察、可验证的验收标准，如 `AC01`（跨 issue 引用写 `#123 AC01`） |
| Pairing Invitation | 配对邀请，已登录用户在 Web 创建、通过标准输入交给目标系统账号下 Daemon 的短期随机一次性邀请；Server 只保存哈希，认领和完成都在事务内原子进行 |
| Environment Identity | 运行环境身份，Server 在配对完成时为运行环境签发的独立可撤销身份；环境标识在重连、重启和换浏览器后保持稳定，跨设备同名账号与同机不同账号各自独立 |
| Daemon Credential | 守护进程凭据，运行环境身份对应的长期随机凭据，保存在 Daemon 本机受限存储中，通过 WSS 的 Authorization 请求头发送，可单独撤销 |
| Built-in Account | 内置账号，用户通过 `clowder-server init` 在本机创建、用账号密码登录 Server 的身份；当前为单账号持久保存 |
| Login Session | 登录会话，内置账号登录 Server 后得到的有限期访问状态；退出、过期或撤销后失效，同一登录会话的 WebSocket 同时关闭 |
| External Token | 外部 token，owner 为 CLI 或脚本创建的有限期、可撤销身份；完整 secret 只在创建成功响应出现一次，Server 只保存 SHA-256 摘要，通过 HTTPS Bearer 请求头使用 |
| Device Code | 设备码，CLI device flow 使用的短期一次性随机码；只能由登录 Web 的 owner 通过 CSRF 确认，过期、取消、拒绝和重放均不签发 token |
| User Code | 用户设备码，与 Device Code 独立生成的易读短码；只用于登录 Web 查询待确认请求，不可兑换 Bearer token |
| Device Flow | 设备绑定流程，CLI 创建 Device Code 并轮询，登录 Web 的 owner 查看 User Code 后确认或拒绝的一次性绑定流程 |
| CLI Profile | CLI profile，保存 HTTPS Server origin、外部 token 和可选 CA 路径的本地 0600 JSON 记录；写入拒绝符号链接并采用原子替换 |
| Capability Scope | 能力范围，外部 token 可调用的权限名称；当前全部 8 项已实现：`read_targets`、`write_sessions`、`control_interactions`、`control_stop`、`manage_tokens`、`files`、`bot`、`delegation` |
| Common File Envelope | 公共文件信封，S3-1 定义并由后续文件/Git/Web 面板共用的统一 REST 响应结构，包含 `request_id`、`action`、`ok`、`binding`、`path`、`complete`/`truncated`/`truncation_reason`、`content_kind`、`nodes`/`content`/`size_bytes`、`digest` 与稳定 `error` |
| Session File Binding | 会话文件绑定，由 Server 持久化会话与配对记录派生并在 Daemon 本地 `chat.sqlite` 双重核验的七维工作区上下文（`account`/`session_id`/`environment_id`/`instance_id`/`system_account`/`connection_generation`/`root`） |
| Descriptor-Relative Read | 描述符相对读取，Daemon 在 Linux 上以逐段 `O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC` 固定工作区 root FD 后，所有目录枚举与文件打开均相对父 FD 执行并在同一打开 FD 上完成 `fstat` 与 `read` 的防 TOCTOU 读取原语 |
| Creation Scope | 创建快照，token 创建时显式保存的 capability scope 集合；全权 token 也是当时允许集合的快照，不自动获得未来新增能力 |
| Effective Scope | 有效权限，每次授权时计算的 `Creation Scope ∩ owner 当前有效能力`；带 `manage_tokens` 的 token 铸造新 token 时还不能超过调用 token 的 Effective Scope |
| Client Idempotency Key | 客户端幂等键，按 owner 隔离并持久化映射到一次 chat request；相同 key 只能复用相同参数 fingerprint |
| Request State | 请求状态，Server SQLite 中 chat request 的权威状态，CLI 只读查询恢复时不得触发写操作 |
| One-way door | 难回滚的改动（数据迁移、对外契约、权限/安全模型、删除公开能力），需维护者审批合并 |
| ADE | Agent Development Environment，Agent 开发环境 |
| Client | 客户端，用户通过桌面应用、浏览器或手机访问 Clowder 的入口 |
| PWA | Progressive Web App，渐进式 Web 应用，用户可将 Web 工作台安装到手机主屏幕 |
| OIDC | OpenID Connect，用户可以通过已配置的外部身份服务登录 Clowder 的认证协议 |
| Server | 中心服务，统一管理运行环境、Bot、会话和审批，协调跨环境调度 |
| Daemon | 守护进程，在获准的系统账号下主动连接中心服务，管理该运行环境中的工具和进程 |
| Environment | 运行环境，由一台设备及其上的一个操作系统账号确定 |
| Agent Tool | 用户在运行环境中使用的 Agent 工具，如 Claude Code 或 Codex |
| Agent Instance | 工具实例，运行环境中可单独选择的一套 Agent 工具配置。同一种工具可分别配置多个登录账号 |
| Agent Adapter | 工具适配器，Daemon 通过它启动和控制 Agent 工具，识别可用能力并转换会话事件 |
| Adapter Factory | 适配器工厂，Daemon 中按稳定工具标识注册的工厂抽象，负责目录校验、进程池化策略与适配器实例启动 |
| Adapter Capability Matrix | 适配器能力矩阵，按 `(connection_generation, instance_id)` 与 `(connection_generation, instance_id, session_id)` 缓存并默认 fail-closed 的显式能力声明，会话能力只能收窄已确认的实例能力，涵盖交互、中断、拒绝附言、历史回放、插话、工具注入与 `config_options` |
| Native Turn Handle | 不透明原生轮次句柄，适配器打开单轮时返回并仅保存在 Daemon 本地 SQLite（复用 `chat_requests.inbox_id` 列）的关联句柄，用于中断与历史恢复，不进入公共协议或日志 |
| Process Lifecycle Policy | 进程生命周期策略，由各适配器工厂声明的子进程复用边界（`LongLivedShared`、`PerSession`、`PerTurn`），配合有界清理防止重连误杀或进程泄漏 |
| Bounded Stdio Process | 有界 Stdio 子进程，独占并管理 `stdin`，通过受控的 `write_stdin`/`close_stdin` 使用输入管道，按 EOF、`SIGTERM`、`SIGKILL`、回收的顺序有界关闭 |
| MCP Injection Slot | 不透明 MCP 注入槽（`McpInjection`），在适配器启动与会话创建/恢复选项中预留的工具无关扩展槽，`Debug` 脱敏载荷，供委派与后续探针使用 |
| ACP | Agent Client Protocol，客户端与 Agent 工具交互的协议 |
| MCP | Model Context Protocol，Agent 可通过它发现和调用 Clowder 提供的调度工具 |
| Session | 会话，承载一次任务的消息、执行过程和结果 |
| Session Organization | 会话整理信息，按账号和根会话保存的标题、置顶和归档偏好，共用独立修订号 |
| SubAgent | 受另一个 Agent 委派、在子会话中完成部分工作的 Agent |
| Delegation | 委派，由已认证父会话或获准 HTTP 调用方在目标运行环境中发起、带幂等指纹、配额上限、独立生命周期与结果投递状态的跨工具子会话调度记录 |
| Controller Epoch | 控制权代次，委派记录中单调递增的整数版本（起始为 1），用于栅栏校验控制权移交、取消与补充消息操作 |
| Bot | 拥有持久身份的机器人，用户可为其配置默认运行环境、Agent 工具、模型、提示词、技能、工具和跨会话记忆模式 |
| Bot Reminder | Bot 每日提醒，按 UTC 小时和分钟设置，每个 Bot 最多一条，仅供用户查看，不自动发起会话 |
| Bot Session Snapshot | Bot 会话快照，首次直聊成功时写入会话的 Bot 版本、目标、连接代次、模型和提示词，用于后续续聊时保持配置不漂移 |
| Bot Scope | 外部 token 的 `bot` Capability Scope，允许 owner 代表自己访问 Bot 管理接口；每次授权仍与 owner 当前能力求交集 |
| Memory Provider | 记忆服务接口，Clowder 通过它接入可替换的外部记忆服务，供获准的 Bot 存取跨会话记忆 |
| Panel | 面板，工作台中的独立界面区域，如对话、文件预览或终端 |
| Layout | 布局，可保存和复用的面板组合与排列方式 |

维护规则：

- 在需求澄清或写 spec 时，把新术语补进本表
- 已废弃的术语标 `deprecated`，不要直接删
- 和 ADR 冲突时，在 ADR 里说明并更新这里
