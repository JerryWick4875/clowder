# Agent 工具接入与跨工具委派调研

2026-12-16。围绕[产品方向](../brief.md)里的两个问题展开。换设备后，用户能否看见原来的对话并继续工作？让 agy 调用另一台机器的 Codex 时，用户能否直接进入子会话？

## 结论

- **优先验证三种入口。** agy、Hermes 和 dsh 可以共用 Agent Client Protocol（ACP）v1 客户端，分别处理工具差异。Codex 优先用 App Server，Claude Code 优先验证 Agent SDK。五款工具都有结构化入口，第一轮可以先放下终端画面解析。
- **把委派的目标当作独立会话。** 用户选择一个运行环境和工具实例，或直接选择 Bot。目标工具按普通会话启动，Clowder 记录父子关系。这样用户可以单独打开子会话，能否在执行中插话再看具体工具。工具内部创建的子会话另行展示。
- **自己保留足够的会话记录。** 工具能续聊、能回放消息、能列出活跃会话是三个不同的能力。本机 dsh 能续聊，却不能通过 ACP 回放旧消息。仅靠每次打开客户端时重新查工具列表，会漏掉正在工作的会话。

已确认的技术栈、适配方式和调度入口见[整体架构](../architecture.md)。下文区分上游声明、源码观察和本机实测。具体接口参数与各工具的适配效果仍需逐项验证。

## 五款工具的能力

下表取自各工具的文档或源码。能列出已保存的会话，只说明可以发现记录。能否接管另一个进程中正在运行的会话仍需单独验证。

| 工具与建议入口 | 新建、发现、恢复与分叉 | 增量输出与交互 | 模型和思考强度 |
|---|---|---|---|
| [agy][agy] · `agy acp` | 可新建、列出、回放、续聊、分叉、关闭。可见 CLI 历史，App 和 IDE 会话不在此范围 | 回复、工具、差异、审批。取消一轮会结束未完成的工具调用并撤销待批请求 | 账号可用模型，按模型提供 `thought_level` |
| [Hermes][hermes] · `hermes acp` | [Gateway 适配器][hermes-code]支持新建、列出、回放、续聊、分叉 | 更新、审批和[澄清问题][hermes-input]。取消当前轮可能留下[后台委派][hermes-stop] | 模型按提供方选择。实测空配置返回思考强度选项，未返回模型列表 |
| [DeepSeek Harness][dsh] · `dsh --profile acp` | 新建、列出、续聊、关闭。无历史回放和新建分叉，原生子会话不在列表里 | 按已提交的消息和工具状态更新，不能依赖逐字输出。支持取消和单次审批，缺少交互式提问 | 返回模型选项，模型支持时返回 `reasoning_effort` |
| [Codex][codex] · `codex app-server` | `thread/start`、`thread/list`、`thread/read`、`thread/resume`、`thread/fork`，历史可分页 | 文本增量、可见的推理摘要、工具、文件和命令审批。支持 `turn/steer` 补充指令及 `turn/interrupt`，[工具提问接口][codex-input]仍属实验功能 | `model/list` 列举，按轮选择模型和 `effort` |
| [Claude Code][claude-ts] · Claude Agent SDK | 新建、列出、读取历史、恢复、分叉 | 支持部分消息、工具事件、`canUseTool`、用户提问、多轮输入和中断。自动放行的动作不会逐个请求审批 | 按 SDK 选项选择 `model` 和 `effort`，档位取决于模型 |

思考强度是输入选项。界面只展示上游实际提供的摘要或事件，不承诺展示完整推理过程。优先读取[会话配置选项][acp-options]，切换模型时刷新选项，避免把不同工具的同名档位当作等价设置。

### 登录、技能和工具

| 工具 | 账号与配置边界 | 给 Bot 提供技能和工具的入口 |
|---|---|---|
| agy | [复用本地 CLI 登录][agy]。直接运行时需加 `--process-per-session` 才会为每个会话启动独立工作进程。账号隔离仍需另行处理，[T3 Code 按账号分实例][t3-account] | [技能目录][agy-skills]与 [MCP 配置][agy-mcp]。按会话传入委派工具还需登录后验证 |
| Hermes | [沿用本机配置][hermes]，包括提供方、技能和记忆。共用一个配置时要验证 Bot 之间是否会读到对方的记忆 | 可传会话级 MCP 服务，Gateway 重启后恢复要重传相同配置 |
| dsh | [预置 ACP 配置][dsh-profile]选择 `deepseek-official`，与[账号登录路由][dsh-account]分开。握手成功无法证明模型可用 | [技能目录][dsh-skills]，新建和恢复时传入 stdio 或 HTTP MCP。需要用户提问时可评估 [SDK 协议][dsh-sdk]，该版缺少单轮取消和单会话关闭 |
| Codex | [App Server][codex] 支持 ChatGPT 和 API 密钥登录。应在目标系统账号下确认登录状态 | `skills/list`、配置 MCP 并用 `mcpServerStatus/list` 检查。按线程提供动态工具仍属实验功能 |
| Claude Code | [Anthropic 的 SDK 说明][claude]对第三方产品提供 claude.ai 登录和使用额度有明确限制。未经批准时按官方许可的 API 认证方式设计，不能承诺沿用订阅 | [SDK 选项][claude-ts]可设置系统提示词、工具清单、MCP、技能来源和 SubAgent |

Codex 和 Claude Code 也有独立维护的 [codex-acp][codex-acp] 和 [claude-agent-acp][claude-acp]。如果先接这两个适配器，应对照原生接口验证历史、审批和插话能力，记录适配器版本。终端兜底时只承诺可见的终端交互。

## 三个项目的源码怎么读

下列链接固定到本次查阅的提交。这里只比较实现，未运行三个产品，也未引入其代码。

### T3 Code · 从委派请求跟到远端会话

1. [接收委派][t3-mcp]时，`delegate_task` 检查调用方的会话身份，按目标环境选择本地或远端，调用方可以等待或先拿到任务引用。
2. [远端启动与记录][t3-remote]使用同一个请求标识。目标端启动普通线程，记录来源。发起端保存目标环境、线程和本轮执行的关联。服务重启后[重新跟踪未完成的委派][t3-recover]。这值得用来验证断线重试时会不会启动两个子会话。
3. [原生与委派子会话][t3-child]可操作范围不同。通过机器链接旁观远端线程有只读限制。[外部 CLI][t3-external] 用启动、等待、读取等工具，内部的 `delegate_task` 需要运行中的 T3 线程。

**对 Clowder 的启发**是让外部 CLI 也能发起有来源记录的委派。只为本次授权的调用建立关联，无需先导入全部 CLI 历史。运维 Bot 调用其他设备时也不应强制匹配 Git 项目。

### Multica · 比较同一套执行接口下的五种接法

[Backend.Execute][multi-exec] 返回执行对象，进度和最终结果分开消费。[执行中补充消息][multi-input]有独立的可用性检查。Clowder 可以据此区分「立即补充」「排到下一轮」和「当前无法发送」，同时保留会话作为任务入口。

| 工具 | 源码中的接法 | 对接时值得核对的差异 |
|---|---|---|
| agy | [打印模式与 stream-json][multi-agy] | [T3 Code 使用 ACP][t3-agy]。需要交互审批时优先测 ACP，不照搬自动放行参数 |
| Hermes | [ACP 恢复与新建][multi-hermes] | 恢复失败后检查是否换了会话，避免把新会话当成原对话 |
| dsh | [专用 profile 和 JSONL 协议][multi-dsh] | 依赖[额外的运行配置][multi-profile]。先用内置 ACP 测出具体缺口，再考虑维护专用接入 |
| Claude Code | [双向 stream-json][multi-claude] | 可作为 SDK 之外的 CLI 参考，认证条件需单独确认 |
| Codex | [App Server 标准输入输出][multi-codex] | 对照 [恢复逻辑][multi-resume]检查历史过大、恢复失败和新建的区别 |

### Orca · 把工具差异留在适配器里

[组装会话服务][orca-host]时，[注册表][orca-reg]检查声明分叉、压缩等能力的适配器有没有对应方法。[ACP 会话入口][orca-setup]分别处理新建、回放、续聊，[会话日志][orca-log]分别记录应用会话和工具会话的标识。

同一个 ACP 方法也可能表达不同意图。[agy 的问题][orca-agy]和 [Hermes 的澄清请求][orca-hermes]都可能借用权限请求传递，不能一律当成允许或拒绝执行命令。[dsh 的模型选择][orca-dsh]还要区分提供方和模型名。

[Bot 自动化启动][orca-bot]会查找 Bot 及其目录，允许沿用身份并单独选择执行配置。Clowder 可以保留这种区分，让用户从全局 Bot 列表发消息，由系统定位实际运行环境。

## 本机概念验证

在 Linux 上用临时用户目录和隔离的网络命名空间运行。只开放隔离环境内的回环连接，没有使用现有登录、个人对话或真实模型服务。以下版本来自本机命令。

| 工具 | 做了什么 | 观察结果 |
|---|---|---|
| agy 1.5.32 | `agy acp` 初始化，未登录时列出和新建 | 声明支持加载、续聊、分叉等能力。后两次请求均返回 `-32000 Authentication required`，登录后行为未测 |
| Hermes 1.0.0 · `2e0157d` | `hermes acp` 新建空会话、挂载测试 MCP、分叉、续聊、加载 | 收到工具发现请求和新的分叉 ID，续聊与加载均返回配置。没有验证带消息的历史回放 |
| dsh 0.2.2-rc.5 | 新建空会话后立即查列表，关闭后再查，随后恢复 | 第一次未列出，关闭后列出且可恢复。新建和恢复均触发 MCP 工具发现 |
| Codex 0.178.0 | 启动 App Server，初始化、创建线程、查询 MCP | 返回线程 ID，工具列表包含测试工具。另测了下面的委派和续聊 |
| Claude Code | 在当前命令搜索路径查找 `claude` | 未找到，仅核对文档和源码 |

### dsh 能否调用 Codex 并取回结果

实验用真实 CLI、真实本地会话存储和一个临时 [MCP 工具][mcp]。本地程序模拟两端的模型接口，指定工具调用并生成随机标记。这样可以检查数据是否走完一圈，无法判断真实模型会不会主动选对工具。

1. **结果回传通过。** 用 ACP 的 `session/new` 把测试委派工具交给 dsh。dsh 发起 MCP 调用后，工具通过 Codex App Server 创建线程并发起一轮对话。Codex 的文本增量、dsh 下一次模型请求里的工具结果和最终回复包含同一随机标记。
2. **分别重启后续聊通过。** 重启 dsh，按原 ID 续聊，下一次模型请求仍包含上一轮标记。重启 Codex App Server，按原线程 ID 恢复并收到新标记。父子关联由实验程序保留，未验证分布式恢复。
3. **拒绝委派通过。** 测试工具在启动 Codex 前拒绝请求。没有创建子线程，dsh 将工具调用标为失败，但父轮仍以 `end_turn` 结束。因此父轮结束、委派成功和用户目标达成要分别判断。此次没有触发原生人工审批。

Codex 报告当前隔离环境无法提供嵌套沙箱所需的用户命名空间。实验没有让 Codex 运行命令或修改文件，不能据此判断命令沙箱、远程文件操作或权限隔离有效。

## 还需用真机验证的场景

[ACP v1 子会话协议][acp-child]允许接收原生子会话事件，但客户端不能直接向这种子会话发提示词。结合[回放与续聊的区别][acp-session]和上面的实验，建议用两台设备验证独立会话委派。

让外部启动的 agy 通过获准的 MCP 工具选择另一台设备、系统账号和 Codex 实例。用户在工作台进入子会话，回答一次提问，拒绝一次文件修改，再回到父会话看结果。中途让客户端断开并换设备，核对同一请求只产生一个子会话、原消息仍可见、未决审批仍能找到。另测[取消当前轮][acp-cancel]后哪些后台工作还在运行。

跨设备调度、真实模型决策、登录复用、多账号隔离和 Windows 环境尚未实测。测试前应限定可调用的目标和工作目录，凭据留在各自的运行环境里。

[agy]: https://antigravity.google/docs/ide/extensions/acp/
[agy-mcp]: https://antigravity.google/docs/cli/mcp/
[agy-skills]: https://antigravity.google/docs/skills/
[hermes]: https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/website/docs/user-guide/features/acp.md
[hermes-code]: https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/acp_adapter/gateway_server.py#L137-L151
[hermes-input]: https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/acp_adapter/gateway_server.py#L1140-L1197
[hermes-stop]: https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/website/docs/user-guide/features/delegation.md#L224
[dsh]: https://github.com/deepseek-ai/deepseek-harness/blob/9c2670d3bce5275e0d1610272958121af87787bb/packages/acp/acp/README.md#L58-L82
[dsh-profile]: https://github.com/deepseek-ai/deepseek-harness/blob/9c2670d3bce5275e0d1610272958121af87787bb/packages/bundle/acp-app/README.md
[dsh-account]: https://github.com/deepseek-ai/deepseek-harness/blob/9c2670d3bce5275e0d1610272958121af87787bb/packages/llm/llm-deepseek-account/README.md
[dsh-skills]: https://github.com/deepseek-ai/deepseek-harness/blob/9c2670d3bce5275e0d1610272958121af87787bb/packages/skill/skill-filesystem/README.md
[dsh-sdk]: https://github.com/deepseek-ai/deepseek-harness/blob/9c2670d3bce5275e0d1610272958121af87787bb/packages/sdk/protocol/README.md
[codex-input]: https://github.com/openai/codex/blob/58c431d48970ad6c3cbfba8098be01933634bbf7/codex-rs/app-server-protocol/src/protocol/common.rs#L2028-L2032
[codex]: https://developers.openai.com/codex/app-server/
[claude]: https://code.claude.com/docs/en/agent-sdk/overview
[claude-ts]: https://code.claude.com/docs/en/agent-sdk/typescript
[codex-acp]: https://github.com/agentclientprotocol/codex-acp/blob/1e3de7b654dba706d141ffb364b58dc25fa311ed/README.md
[claude-acp]: https://github.com/agentclientprotocol/claude-agent-acp/blob/4443eb471401a3669f69da85730a3e5da8800524/README.md
[acp-session]: https://agentclientprotocol.com/protocol/v1/session-setup
[acp-child]: https://agentclientprotocol.com/protocol/v1/subagents
[acp-cancel]: https://agentclientprotocol.com/protocol/v1/prompt-turn
[acp-options]: https://agentclientprotocol.com/protocol/v1/session-config-options
[mcp]: https://modelcontextprotocol.io/specification/2025-11-25/server/tools
[t3-account]: https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/docs/user/providers-antigravity.md#L49-L56
[t3-mcp]: https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/server/src/mcp/OrchestratorMcpService.ts#L3264-L3283
[t3-remote]: https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/server/src/peer/RemoteDelegation.ts#L351-L473
[t3-recover]: https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/server/src/peer/RemoteDelegation.ts#L1242-L1277
[t3-child]: https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/docs/user/subagents.md#L7-L21
[t3-external]: https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/docs/user/outside-agents.md#L38-L41
[t3-agy]: https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/server/src/provider/Drivers/AntigravityDriver.ts#L675-L777
[multi-profile]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/internal/daemon/dsh_profile.go#L22-L64
[multi-exec]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/agent.go#L18-L24
[multi-input]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/agent.go#L220-L238
[multi-agy]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/antigravity.go#L1221-L1244
[multi-hermes]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/hermes.go#L727-L777
[multi-dsh]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/dsh.go#L18-L69
[multi-claude]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/claude.go#L1816-L1857
[multi-codex]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/codex.go#L394-L412
[multi-resume]: https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/server/pkg/agent/codex.go#L1938-L2000
[orca-host]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/runtime/agent-session/installation/structured-agent-session-host-assembly.ts#L75-L82
[orca-reg]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/native-chat/agent-session-wire/providers/structured-agent-registry.ts#L14-L52
[orca-setup]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/acp/protocol/acp-session-setup.ts#L166-L213
[orca-log]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/native-chat/agent-session-journal/journal-domain-acp-history.ts#L18-L46
[orca-agy]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/acp/acp-dialects/antigravity-question-requests.ts#L31-L66
[orca-hermes]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/acp/acp-dialects/hermes-dialect.ts#L87-L98
[orca-dsh]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/acp/acp-dialects/dsh-dialect.ts#L23-L66
[orca-bot]: https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/main/automations/bot-run-target.ts#L32-L63
