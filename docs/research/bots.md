# Bot 与跨会话记忆

用户在手机上对「家庭运维」说「把家里的代理切到备用节点」。第二天，用户另开会话询问昨晚切换后的稳定性。Bot 要知道「家里」指哪台设备，能找到上次变更记录，还要重新查询当前状态。上次批准切换的记录只说明当时发生了什么。

**建议让 Bot 拥有独立身份，支持在主会话里持续交流，也允许单独开启任务会话。** 每个 Bot 可以沿用工具原生记忆，也可以接入外部记忆服务。下面的源码观察只说明对应版本的实现，跨设备效果仍待验证。

## Bot 的身份、目录和会话

Orca 的 [Bot 记录](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/shared/bots/bot-record-schemas.ts#L153-L190)有独立标识、主目录、默认工具、启动选项和权限模式。此处主机标识限定为本机。它在 [Bot 目录](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/bots/bot-home.ts#L138-L192)中分别保存职责说明、记忆索引和专题文件，自动生成给工具读取的入口文件。

Orca [启动自动化任务](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/shared/bots/bot-agent-setup.ts#L29-L55)时，只有新对话能单独选择工具和模型，原有对话沿用原工具。它也[分开配置](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/shared/bots/bot-record-schemas.ts#L224-L238)项目技能、是否沿用宿主的 MCP 服务和可用的项目凭据。

下面以「家庭运维」为例，说明 Clowder 可以怎样把这些配置用到跨设备任务中。

| 用户要做什么 | 建议保留的状态 |
|---|---|
| 直接找到「家庭运维」 | 工作台按稳定标识列出 Bot。改名保留身份。配置里记录职责提示词、默认运行环境、Agent 工具、模型、技能和可调用的工具 |
| 从手机发起任务 | 在默认运行环境里为 Bot 准备专用目录，放职责说明、技能和长期资料。会话另有临时目录，用户无需选择 Git 项目。已有项目只按授权挂载 |
| 临时换模型做诊断 | 新会话保存实际生效的工具、模型和配置版本，保持 Bot 默认值。切换工具时重新核对技能、权限和记忆范围。不能恢复原对话时可另开会话并带入经确认的摘要 |
| 让 Bot 管理多台设备 | Bot 默认在家里的小主机上运行，通过获准的工具操作路由器，委派另一台机器上的 Bot 复测连通性。目标端分别核对调用方、设备和允许的动作，凭据只交给获准操作该资源的连接器 |

建议让用户配置每个 Bot 的并发上限，超限时明确显示排队状态。每个会话分别保留消息、原生会话标识、审批和结果。只读巡检可以与手动诊断并行。两个会话都要改同一路由器时，建议由目标端按资源排队，轮到执行时重读当前配置。若已经变化，展示新差异再请求确认。只在某个 Bot 内排队，挡不住其他 Bot 同时修改这台设备。

技能可以教 Bot 怎么查延迟。允许查哪些设备、能否改配置，由实际执行工具的一端判断。若通用命令行也能直接改路由器，就要同时限制它能用的账号和凭据。无法落实只读限制的组合，先不开放无人值守巡检。

## 哪些信息值得跨会话保留

原生记忆的适用范围因工具而异，不能从工作目录推断。

- [Claude Code 的自动记忆](https://code.claude.com/docs/en/memory#storage-location)默认保存在本机，同一仓库的不同工作树共用。清理过期的对话记录时会保留这些记忆文件。
- Multica 在[任务配置](https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/internal/daemon/execenv/codex_memory.go#L223-L240)中默认关闭 Codex 原生记忆，允许显式保留。它给 [Hermes 的任务目录](https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/internal/daemon/execenv/hermes_memory.go#L17-L54)接入按 Agent 与 Hermes 配置区分的持久记忆目录，源码也指出同一 Agent 的并发写入可能互相覆盖。

只依赖原生记忆，能沿用现成工具的习惯，但换工具后需要另想办法找回资料。把完整历史交给每个新会话，既消耗上下文，又可能把私聊内容带给不相关的任务。建议按下面的范围取用信息。

| 范围 | 家庭运维示例 | 建议读写方式 |
|---|---|---|
| 会话记录 | 昨晚切换前后的检查结果、用户当次批准的动作 | 原会话可回看。其他会话按权限查询变更摘要，实时状态重新测量 |
| 工具原生记忆 | Hermes 在本机积累的操作习惯 | 按运行环境、Bot、工具实例和配置分开。验证能隔离后再启用。避免直接同步账号目录，无法隔离时优先关闭原生记忆 |
| Bot 私有记忆 | 用户说「家里」通常指客厅路由器 | 由 Clowder 按 Bot 标识保存。新会话只读取与本次目标相关且允许交给当前工具的条目 |
| 用户主动共享的记忆 | 让家庭运维和备份 Bot 都知道周末的维护时段 | 用户可以选定条目，在所有获准会话、某个项目或指定 Bot 之间共享，默认只读，分别授权修改。共享同一条记录，方便更正和撤销。委派本身不授予访问权 |

小规模可先用用户自托管的结构化记录，按设备、主题和关键词筛选，再限制送入模型的总长度。先检查访问范围，再检索和排序。只有用常见别名提问经常漏掉相关条目时，再比较语义检索的收益和维护索引的成本。

## 只用工具原生记忆

运维 Bot 选用 Hermes 并沿用其原生记忆时，关闭 Clowder 的外部记忆接入。Clowder 不为这个 Bot 提供外部记忆工具，不检索或注入外部记忆，也不把对话交给外部服务提取或写入记忆。工作台仍可按权限回看会话。关闭接入不会删除已有记忆。

[Hermes 的原生记忆](https://hermesagent.com/docs/user-guide/features/memory)会在新会话中加载 `MEMORY.md` 和 `USER.md`。建议为每个 Bot 指定独立的 Hermes 主目录，同一目录下的多个写入进程排队运行。还要检查 [Hermes 配置](https://hermesagent.com/docs/user-guide/profiles)中是否另设了外部记忆服务。若已配置，提示用户处理，避免擅自修改现有环境或误报「仅原生」。

用户从手机换到电脑操作同一个 Hermes 实例，仍可沿用原生记忆。若换了运行设备、系统账号或工具，提示用户原生记忆可能不可用，不自动复制或启用外部服务。用户要求完全关闭跨会话记忆时，还需核实工具能否停用原生记忆和历史检索。

## 能否直接用第三方记忆服务

可以让自托管的第三方服务负责存储和检索。建议由 Server 按会话身份确定 Bot 和可访问的记忆范围，在中心 SQLite 保存对应关系、来源和共享授权。每条记忆只在一个地方维护正文。换设备或工具时，同一个 Bot 继续使用原来的记忆库，受委派的其他 Bot 只能读取获准共享的内容。

| 候选 | 如何接入 | 适用场景与代价 |
|---|---|---|
| Basic Memory | Server 通过[本地 MCP](https://docs.basicmemory.com/local/mcp-tools-local)限定项目，使用[笔记工具](https://docs.basicmemory.com/reference/mcp-tools-reference)读写，修改和删除时可校验旧版本 | 适合 Bot 按需记笔记。用户能直接查看和备份 [Markdown 原文](https://docs.basicmemory.com/reference/technical-information)。使用[本地语义搜索](https://docs.basicmemory.com/concepts/semantic-search)需要下载模型 |
| Mem0 OSS | Rust 通过 [REST API](https://docs.mem0.ai/open-source/features/rest-api)增删改查，由 Server 设定用户与 Agent 范围 | 适合从对话中[自动提取事实](https://github.com/mem0ai/mem0/blob/01e71093f862b7a76d83384433f7be3a955da06e/mem0/memory/main.py#L790-L792)。[自托管服务](https://docs.mem0.ai/open-source/setup)附带 PostgreSQL 和 pgvector，默认使用 OpenAI 模型做推理和向量化 |
| Hindsight | 按 Bot 分配[记忆库](https://hindsight.ai/oss/developer/api/memory-banks)，按[来源文档](https://hindsight.ai/oss/developer/api/documents)更新或删除提取结果 | 适合从巡检记录和对话中[提取事实](https://hindsight.ai/oss/developer/retain)。[生产部署](https://hindsight.ai/oss/developer/installation)建议另管 PostgreSQL 和向量扩展，提取事实需要模型推理 |

建议先用 Basic Memory 验证「家里指客厅路由器」能否跨工具沿用。由当前 Agent 按需写笔记，无需另配提取模型。如果希望独立服务主动整理历史，优先试 Mem0 OSS。自托管时也要核对模型请求发往哪里，避免默认发送完整会话或运维凭据。

以上仅核对官方文档和源码，尚未部署。项目名、过滤条件和记忆库标识都由 Server 指定，不允许 Agent 直连并自行切换范围。接入前要验证跨 Bot 隔离、撤销共享、删除后索引和摘要是否残留，以及服务离线时的行为。

## 记错了、写冲突了，或用户要求忘掉

Orca 的[记忆历史](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/shared/bots/bot-memory-history.ts#L12-L44)区分用户、会话、自动整理和撤销，保存增删内容。[改写记忆文件](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/bots/bot-memory-record.ts#L120-L175)时会核对原文，遇到并发修改就重新读取，连续失败则报错。T3 Code 在[回退 Claude 对话](https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L15394-L15441)时也检查记忆文件当前内容，只有内容仍与当时的写入结果相符，才尝试恢复或删除该文件。

建议让用户能直接查看「为什么记住这件事」「谁能看到」「如何更正或忘掉」。

1. **记录来源。** 用户明确要求记住的事实可直接保存，模型推断或外部告警产生的内容先作为建议。每条带来源会话和消息引用、写入者、更新时间、适用设备、有效期和版本。查看原消息另查权限。过滤凭据，向模型提供记忆时标明这是参考资料。任何条目都不能改变工具权限。
2. **保留更正。** 两个会话都读到第 3 版，用户已把设备别名改为第 4 版。旧会话提交第 3 版上的改动时，独立条目可以继续写，同一条的冲突显示双方来源，等用户选择。过期事实停止自动带入。
3. **说明删除范围。** 撤销共享只移除对应访问权。忘掉一条记忆时，清理正文、历史中的副本、摘要、索引和缓存，保留不含正文的删除标记，拒绝离线会话按旧版本写回。单列原始对话、工具原生记忆、已发出的上下文和备份中仍可能存在的副本及可清理范围。

## Bot 如何主动工作

Orca 的[自动化定义](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/shared/automations/automation-definition.ts#L68-L101)包含事件、时区、重复规则和错过执行时的处理方式。其主动巡检会[检查近期执行记录](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/bots/bot-look-around-schedule.ts#L23-L50)，并在 [Claude 调用工具时](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/bots/bot-look-around-policy.ts#L273-L311)拒绝写入等未获准的操作。

建议把主动工作拆成可单独开关的三种来源。无论从哪里开始，都给用户一个能打开、暂停和追问的会话。

| 来源 | 示例 | 建议的限制 |
|---|---|---|
| 定时 | 每天早上检查代理 | 保存时区和计划时刻。设备离线错过多轮时只补最近一次仍有意义的检查 |
| 事件 | 监控服务报告连续超时 | 校验来源，按事件标识去重，同一故障合并告警。事件正文只作诊断材料 |
| 主动跟进 | 切换半小时后复测，必要时请另一个 Bot 从外网验证 | 记录原任务、下次检查时间、停止条件和调用上限。回到原任务汇报，避免两个 Bot 相互反复委派 |

触发后先检查 Bot 是否暂停、目标是否在线、授权是否仍有效。以触发规则和本次计划时刻或事件标识为依据，重试时找回已有会话。重启后若无法确定上次切换是否成功，先查实设备状态。例行成功只留记录，异常或需要改配置时通知用户，附测量结果和待批动作。

## 尚未验证的完整场景

- 让仅用原生记忆的 Hermes Bot 记住测试别名。换客户端另开会话，核对别名仍可用，外部记忆服务收到的请求为零。换运行环境后检查提示，并确认没有自动启用外部接入。
- 同一系统账号下创建两个 Bot，分别写入不同测试标记。让第一个 Bot 换工具，第二个 Bot 换到同一仓库的另一个工作树。核对私有标记只在获准的会话中出现，再测试共享和撤销。
- 同时打开手动会话和定时巡检，先更正再删除设备别名。让离线的旧会话恢复写入，核对旧值没有重新出现，并分别检查原生记忆和 Clowder 检索结果。
- 对同一次超时重复投递告警，在提交切换后、收到结果前断开连接。检查重连后能否找到原会话、确认设备现状并避免第二次切换。再撤销目标授权，确认后续巡检停止访问。
