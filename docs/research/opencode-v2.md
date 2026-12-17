# OpenCode v2 接入调研

2026-12-17。用本机安装的 OpenCode CLI v2.5.1 在隔离的临时配置、数据目录和临时工作目录里做实测，对照本机参考源码（`anomalyco/opencode` 提交 `d98c6c18`，release: v2.5.1）。目标是为后续适配器实现提供可复现的原生接口、作用域边界和注意事项。

证据按来源分为四类：**提交版实测**（用当前仓库 `docs/research/opencode-v2/probe-*.mjs` 实跑并保留的结果）、**手动实测**（首轮调研用临时脚本在隔离 XDG 目录跑出、保留在本地 `.scratch/oc-probe/` 的原始记录；仓库中的脱敏 fixture 均取自这里）、**源码/OpenAPI**（只读参考源码或保存的 OpenAPI 文档得到的约束）、**未验证**（没有可复核记录或本次未触发）。未标明具体来源的接口说明不应视为已验证行为。[脱敏事件样例](opencode-v2/fixtures/)来自真实运行；探测脚本见[这里](opencode-v2/)。

## 验收结果

| AC | 结果 | 证据 |
|---|---|---|
| AC01 — 版本、入口、启动清理与实例边界 | PASS（默认模型/不存在目录等边界见正文） | 提交版实测：补改前 `probe-native.mjs`/`probe-controls.mjs` 隔离复跑，补改后无模型 smoke；手动实测：`/api/info`、`models`、`auth list`、`integration`、`debug paths`、模型目录与 `variants=[]`、ACP `session/new` 默认模型与 `effort` 选项、`service` 生命周期；见 AC01 小节与 fixtures |
| AC02 — 隔离目录同会话首轮与续聊、增量与工具关联 | PASS | 手动实测：`native-two-turn.json` 来自首轮手动 core 探测的真实记录；`acp-two-turns.json` 来自手动 ACP 探测。修订后由调度者以真实 v2.5.1 + 已获准 LiteLLM GLM 5.4 运行 `probe-native.mjs`：退出 0，两轮均 `session.execution.succeeded`，写/读工具 `completed`，两个 `session.text.ended` 均带 `sessionID`/`assistantMessageID`/`ordinal`；其他真实样例仍为首轮记录 |
| AC03 — 中断、提问、审批、断线重连、历史查询、异常退出 | PASS（部分边界未验证） | 手动实测：`native-interrupt.json`、`native-question.json`、`native-permission.json`、`native-reconnect.json`、`native-restart.json`、`acp-controls.json`、`acp-two-turns.json`；逐项区分见“未验证项与后续”。`wait`、不存在绝对目录、ACP stdin EOF 未验证 |

## 结论

- **版本与入口。** 本机 `opencode v2.5.1`。常用入口是 `opencode serve`（v2 HTTP API + SSE）、`opencode acp`（ACP stdio JSON-RPC，内部启动私有 standalone server）、`opencode run`（单次非交互）、`opencode service`（本机后台服务管理）、`opencode api`（调用运行中服务的 OpenAPI 方法）。每个实例应使用独立的 `XDG_CONFIG_HOME`、`XDG_DATA_HOME`、`XDG_CACHE_HOME`、`XDG_STATE_HOME`。
- **模型与依赖条件。** 发布构建中 LiteLLM provider 默认关闭：设置 `OPENCODE_FLAGS=litellm` 或配置 `experimental.litellm: true` 后，才会从 `LITELLM_API_KEY`/`LITELLM_BASE_URL`（或其 `LITELLM_PROXY_*` 别名）发现模型。手动实测仅使用已验证的 `litellm/glm--glm-5.4` 完成双轮工具调用；该模型 `variants=[]`，没有可选思考强度。ACP `session/new` 默认模型是 `opencode/muse-ember-1.1-free`，其 `configOptions` 有 `model`、`effort`、`mode`（`effort` 含 minimal/low/medium/high/xhigh/max/default）；切到 `litellm/glm--glm-5.4` 后只有 `model`、`mode`，没有 `effort` 选项，强行设置 `effort=high` 返回 `-32602`。
- **推荐接入方式：原生 v2 HTTP API + SSE。** 原生接口完整暴露了会话、增量、工具关联、审批、提问表单、中断、历史查询和活跃状态；ACP 封装覆盖了主要聊天能力，但会丢失审批拒绝时的反馈消息，提问依赖客户端声明表单 elicitation 能力，且 ACP 进程退出会结束其私有 server。ACP 可作为兼容入口或较简单的聊天接入，不建议作为需要审批反馈与断线恢复的主适配器。
- **断线与异常退出不能只靠事件流。** `/api/event` 是易失 SSE 流，断开期间的事件不会补发；手动实测 `/api/experimental/session/:id/log` 返回 200 但只给出 `log.synced`，隔离测试库的 `event` 表为空（`event_sequence` 有少量行）。重连后必须用 `GET /api/session/:id/message` 等历史接口重建状态。`opencode serve` 前台在 SIGKILL 后不会自动恢复未完成轮次；隔离测试的后台 service 模式（`opencode serve --service`）在重启时会自动续跑并注入重启提示，但源码明确其恢复是 at-least-once，外部副作用可能重复。
- **清理范围。** probe 只终止本次启动的子进程/本次隔离 XDG 下的后台测试 service；SIGINT/SIGTERM 由共享处理执行清理并退出，**不承诺 SIGKILL 能清理**（SIGKILL 无法捕获，子进程和 service 可能存活，需按运行目录里的记录手动处理）。共享库用 `mkdtemp` 在调用者给定父目录下创建唯一子目录，不递归删除调用者提供的任何现有目录。

## 实测范围与隔离方式

- 所有实例只绑定回环：`opencode serve --hostname 127.0.0.1 --port 0`；ACP 内部启动的 standalone server 默认绑定 `127.0.0.1` 的随机端口（[server-process.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/server-process.ts#L72-L78)、[standalone.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/services/standalone.ts#L14-L33)）。每个测试只清理自己启动的子进程；没有停止或修改本机已有服务。
- 每个探测使用独立临时根目录承载 XDG 配置/数据/缓存/状态和临时工作目录；共享库 `createRunRoot` 把命令行参数只当父路径，用 `mkdtemp` 建唯一 `<probe>-<随机字符串>` 目录（如 `native-…`、`acp-…`），并在其中写入 `.probe-owned` 和 `processes.log`。不会预删父路径、同名已存在路径或任何已有文件；参数为文件系统根 `/` 时直接拒绝。临时文件只包含合成标记，例如 `probe-note.txt` 和仅用于触发默认 `*.env` 审批规则的合成 `.env`。审批测试仅在临时路径读取无副作用文件；中断和异常退出测试仅执行临时 `sleep`。
- 需要调用模型时，沿用运行环境中已配置的 `LITELLM_API_KEY` 与 `LITELLM_BASE_URL`（base URL 可带 `/v1`）；没有把凭据或真实配置写入脚本、fixture 或本文档。模型统一为 `litellm/glm--glm-5.4`，默认 agent 为 `build`。提交版 ACP 脚本对每个新 session（含 `sid`、`sid2`、`sid3`）都显式选择并确认该模型，确认失败即中止，不会回落到默认模型；原生脚本也核对会话返回的模型。
- 审批策略仅在当前测试步骤对确切会话、一次、指定临时合成文件的 `read` 返回 `once`：校验会话 ID、工具名、操作类型与目标路径；未知、重复、不同会话、越界目标全部拒绝，从不选择 `always`，不修改全局或持久权限。策略与原生 controls 使用同一套共享判断函数，并由无模型 smoke 覆盖。
- 未读取用户正在使用的工作会话、账号数据或真实配置；没有执行 commit/push、`gh` 或真实运维操作。本文记录的命令范围仅限文末列出的提交版 probe 与 smoke 验证命令；首轮手动探测脚本保存在本地 `.scratch/oc-probe/`，未入库，不把当时所有命令都算作本文记录的命令。

## 验证记录（初次探测、提交版补改前、本轮补改后）

- **初次真实探测（手动实测，未入库脚本）**：在隔离 XDG 目录和临时工作目录使用 `litellm/glm--glm-5.4` 完成 core 双轮、features（审批/提问/中断/目录过滤）、decline、disconnect、restart、managed-restart、service 生命周期、ACP；原始 `result.json`、`events-raw.json` 和 OpenCode 日志保存在 `.scratch/oc-probe/`。本仓库 9 个 fixture 均从这些原始记录抽取脱敏。
- **提交版脚本补改前**：只对 `probe-native.mjs` 和 `probe-controls.mjs` 做过一次隔离真实模型复跑（结果在 `.scratch/opencode-v2/native/`、`.scratch/opencode-v2/controls/`，复跑得到的会话 ID 和合成 token 与 fixture 不同，未替换 fixture）；其余五个提交版脚本当时没有真实模型复跑记录，其 fixture 来自上面的手动探测。
- **本轮补改后**：修改了 `lib.mjs` 与全部 probe 的入参/清理、后台 service 清理、SSE 异常处理、权限策略、ACP 模型确认、ACP 取消的拒绝处理、结果写入失败退出、原生双轮断言和失败退出码。开发进程没有重新调用模型，改用无模型 `smoke-lifecycle.mjs` 验证临时目录/信号清理/权限策略/取消故障与成功路径/结果写入失败脱敏/原生双轮校验/失败退出码，并执行了 `node --check`、9 个 fixture JSON 解析和 `git diff --check`（退出码与计数见最终报告）。调度者随后以真实 v2.5.1 + 已获准 LiteLLM GLM 5.4 运行修订后的 `probe-native.mjs`：退出 0，两个终态均 `session.execution.succeeded`，写/读工具 `completed`，写读标记与文件结果匹配，两个 `session.text.ended` 都带 `sessionID`/`assistantMessageID`/`ordinal`；其他真实样例仍是首轮记录，不宣称新版全部真实接口已重跑。旧 fixture 保留原有真实来源，只修正了能从原始记录核对出的路径脱敏与审批顺序摘录（见文末）。

## AC01：版本、入口、启动清理与实例边界

### 版本与启动清理（手动实测 + 源码/未验证标注）

| 入口或命令 | 结果 | 清理或退出 |
|---|---|---|
| `opencode --version`（隔离 XDG） | `opencode v2.5.1`，退出码 0（手动实测） | 无进程 |
| `opencode --help` | 列出 `serve`、`acp`、`run`、`api`、`service`、`models`、`auth`、`session`、`debug` 等（手动实测） | 无进程 |
| `opencode serve --hostname 127.0.0.1 --port 0` | 输出 `server listening on http://127.0.0.1:<port>`；`GET /api/info` 200（手动实测） | 对本次启动的子进程发 `SIGTERM`，退出码 143，端口关闭（手动实测；提交版脚本改用共享 `stopChild`，同时检查 `exitCode` 与 `signalCode`，已退出进程立即返回） |
| `opencode service start/status/stop`（隔离 XDG 与配置端口） | start/status 打印 `http://127.0.0.1:<port>`；未认证 `GET /api/info` 为 401；stop 后 status 为 `stopped`，端口关闭（手动实测） | 只停止本次隔离目录注册的服务；提交版在唯一 run 目录下校验注册文件路径/回环 URL，并在 SIGINT/SIGTERM 清理时只对同一隔离 XDG 执行 `opencode service stop` |
| `opencode acp`（stdio） | 回复 `initialize`，`agentInfo={"name":"OpenCode","version":"2.5.1"}`（手动实测） | `SIGTERM`：本次手动测试向 ACP 子进程发 SIGTERM，进程退出码 143，日志显示内部 `serve --stdio` 收到 `signal=SIGTERM` 后 shutdown（手动实测）。**stdin EOF**：本次只发送了 SIGTERM，没有单独观测 stdin 关闭后的退出，标为未验证，不作为已验证清理方式 |
| `opencode run --standalone --model litellm/glm--glm-5.4 --format json "…"` | 退出码 0，stdout 为逐行事件 JSON（`step_start`、`text`、`step_finish`）；在全新隔离 XDG 目录运行后未生成 `service.json` 注册文件（手动实测） | `--standalone` 使用私有 standalone server，不启动后台服务 |
| `opencode models` | 设置 `OPENCODE_FLAGS=litellm` 时 23 行（10 个 `litellm/*` + 13 个 `opencode/*`）；不设置时 13 行且无 `litellm/*`（手动实测） | 使用临时配置 `cli.json` 禁用后台服务 |

隔离目录由 `opencode debug paths` 验证：`data`、`cache`、`config`、`state` 均落在指定 XDG 目录下，`db` 位于 `data/opencode/opencode.db`，`tmp` 为系统 `/tmp/opencode`（手动实测）。`opencode serve` 前台运行若未设置 `OPENCODE_PASSWORD` 会在 stdout 打印随机密码；设置 `OPENCODE_PASSWORD` 后不打印，由客户端用 HTTP Basic `opencode:<password>` 认证。实测未带认证请求 `/api/info` 返回 401（手动实测）。

### 实例识别、登录状态、模型与思考强度

| 项目 | 上游提供的内容（实测） | 源码/边界说明 | Clowder 需要补的部分 |
|---|---|---|---|
| 实例识别 | `GET /api/info`：`version`、`pid`、`hostname`、`urls`、`paths.tmp`、`capabilities.persistentPty`（手动实测）；ACP `initialize`：`agentInfo{name,version}`、`agentCapabilities`、`authMethods`、`_meta.steering`（手动实测） | `/api/info` 没有稳定实例 ID；hostname 是机器级信息，不适合作为账号/实例标识。后台服务注册文件 `$XDG_STATE_HOME/opencode/service.json` 另有随机 UUID `id`、`version`、`url`、`pid` 和 `password`（0600），见 [service-registration.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/services/service-registration.ts#L14-L46) | 由 Clowder 保存自己的 Agent Instance ID，并绑定配置根目录、进程/服务端点、版本和权限范围；不要在日志导出注册文件。实例隔离靠独立 XDG 目录 + 独立进程/环境变量，不是系统级隔离 |
| 登录状态 | `opencode auth list --format json` 返回 `[{"id":"litellm","name":"LiteLLM","connections":[{"type":"env","name":"LITELLM_API_KEY"}]}]`（手动实测）；插件加载后 `GET /api/integration?location[directory]=…` 返回同一连接及 `methods`（`oauth`/`key`/`env`）（手动实测） | 没有统一“已登录”布尔值；上游按 integration 连接记录来源。内置 LiteLLM 插件从 `LITELLM_API_KEY` 或 `LITELLM_PROXY_API_KEY` 与 `LITELLM_BASE_URL` 或 `LITELLM_PROXY_URL` 读取，base URL 末尾 `/v1` 会被归一化（[litellm.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/plugin/provider/litellm.ts#L26-L33)）。发布构建需 `litellm` flag。环境变量来源的连接不能通过 `auth logout` 断开 | 适配器应把“provider 已连接/模型可用”判断为：模型列表包含目标模型且成功完成一次最小轮次。环境变量来源需由 Clowder 在实例进程环境中注入；不要把 `auth export` 用于导出凭据 |
| 模型 | `GET /api/model?location[directory]=…` 完成发现后返回 `litellm/glm--glm-5.4`：`capabilities.tools=true`、输入 `text`/`image`、输出 `text`、`limit.context=1048576`、`limit.output=131072`、`variants=[]`、`status=active`、`enabled=true`（手动实测；首次手动 core 探测未带 location/未等待发现，返回空列表，因此该次 `result.json.model.missing=true`）；初始冷 location 可能先返回空列表，需轮询或等待 `model.updated`/插件加载 | 会话创建时显式传 `model: {providerID, id}`；传入后会话记录 `variant:"default"`（即使 `variants=[]`）。`opencode run` 用 `--model provider/model#variant`。ACP `session/new` 不接受 model 参数，默认是 `opencode/muse-ember-1.1-free`（上游托管免费模型），其 `configOptions` 含 `model`/`effort`/`mode`；必须在 `session/new` 后调用 `session/set_config_option` 设 `model=litellm/glm--glm-5.4`，并确认返回 `currentValue` | 模型必须显式选择并持久化；每个新会话（含 ACP 新建/加载/恢复）都确认目标模型；冷启动等待模型发现完成后再建会话；不要假设默认模型就是 LiteLLM |
| 思考强度 | 切到 `litellm/glm--glm-5.4` 后其 `variants` 为空；LiteLLM `/model/info` 对该模型返回 `supports_reasoning: null`；ACP 在切换后 `configOptions` 只有 `model` 与 `mode`，没有 `effort`；调用 `session/set_config_option effort=high` 返回 `-32602 Invalid params: effort not found: high`（手动实测）。**默认模型** `opencode/muse-ember-1.1-free` 的 `session/new` 确实提供 `effort` 选项（minimal/low/medium/high/xhigh/max/default，手动实测）。模型实际仍产出 reasoning 事件与 reasoning token | OpenCode 由模型 `variants` 生成思考强度选项，LiteLLM 插件的 `variants` 取决于 `supports_reasoning`（[litellm.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/plugin/provider/litellm.ts#L318-L372)）；ACP 仅在 `variants.length>0` 时给出 `effort` 选项（[config-option.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/config-option.ts#L18-L70)） | 思考强度是由模型目录/上游声明的可选项，不是固定三档，也不能从默认模型的选项推断目标模型。适配器只能在 `variants` 非空时展示档位，并在 `model.updated`/`config_option_update` 后刷新；对当前 `glm--glm-5.4` 应标记“无可选强度”，不要发送 `effort` 值 |
| 目录约束 | `GET /api/location?location[directory]=…` 返回 `{directory, project:{id, directory, canonical}}`（手动实测）。会话列表 `?directory=` 按精确目录过滤（手动实测）；会话接口按会话记录里的 `location` 取作用域，不依赖请求头。ACP `session/new` 相对 `cwd` 报 `-32602` 绝对路径错误（手动实测）；用另一独立仓库目录 `session/load` 报 `session … does not belong to cwd: …`（手动实测） | `POST /api/session` 传相对目录实测返回 HTTP 500 `UnknownError`（手动实测，服务日志 `Path is not absolute: relative`）；**传不存在的绝对目录**本次没有保留可复核的响应记录，标为未验证，不把“会返回 200/subpath”作为结论。ACP `additionalDirectories` 必须为绝对路径且不含 `*`/`?`，会转成 `external_directory` 的 allow 规则并写入会话 metadata（[directories.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/directories.ts#L14-L72)，未实测授权后外部目录工具调用） | 适配器必须在创建会话前校验目录存在、为绝对路径且位于允许范围；目录是会话级作用域，权限规则也按会话叠加；跨目录使用新会话或显式授权，不能仅靠切换请求目录头 |

实测的 `POST /api/session/{id}/permission` 等会话接口使用会话自身 location（[session-location.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/server/src/middleware/session-location.ts#L16-L30)）；location 查询也接受 URL 编码的 `x-opencode-directory` 头（[location.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/server/src/location.ts#L55-L67)）。

## AC02：同会话双轮真实交互

首轮用手动脚本在临时目录里对 `litellm/glm--glm-5.4` 连续发两轮提示词；证据见 [native-two-turn.json](opencode-v2/fixtures/native-two-turn.json)（手动实测，非提交版 `probe-native.mjs` 的复跑）。第一轮要求用 `write` 创建 `probe-note.txt`（合成标记 `T1-D64CEE0D`）并回复 `TURN1_OK <标记>`；第二轮在同一 session 要求用 `read` 读取该文件并回复 `TURN2_OK <文件中的标记> <新合成标记>`。修订后的 `probe-native.mjs` 由调度者以真实 v2.5.1 + 已获准 LiteLLM GLM 5.4 复跑验收：退出 0，两轮终态均 succeeded，写/读工具 completed，写读标记与文件结果匹配，两个 `session.text.ended` 都带 `sessionID`/`assistantMessageID`/`ordinal`（fixture 仍取自首轮手动记录）。

- **会话标识与持久化。** 创建的 session ID 形如 `ses_…`；第一轮 prompt 返回的 inbox item ID 与服务端生成的 user message ID 相同（形如 `msg_…`）。第二轮复用同一 `sessionID`，返回新的 inbox/message ID。两轮结束后文件内容为 `MARKER=T1-D64CEE0D\n`，第二轮回复 `TURN2_OK T1-D64CEE0D T2-ADF55F4F`，证明上下文和文件状态连续。
- **事件顺序与关联（手动实测）。** 第一轮关键事件顺序（省略全局 `provider.updated`/`model.updated` 等广播，以及 `session.usage.updated`/`session.renamed`/`session.instructions.updated` 等辅助事件）为：`session.inbox.enqueued` → `session.execution.started` → `session.inbox.delivered` → `session.step.started`（带 `assistantMessageID`）→ `session.step.first-token` → `session.reasoning.started` → `session.reasoning.delta`* → `session.tool.input.started`（`name=write`，`id=call_…`）→ `session.reasoning.ended` → `session.tool.input.ended` → `session.tool.called`（同一 `id`/`assistantMessageID`，`input` 含 `path`/`content`，`executed=false`）→ `session.step.streamed` → `session.tool.success`（同一 `id`，`content` 含模型可读结果）→ `session.step.ended`（`finish=tool-calls`）→ 第二个 `session.step.started`（新的 `assistantMessageID`）→ `session.step.first-token` → `session.text.started`（`ordinal=0`）→ `session.text.delta`* → `session.text.ended`（完整文本 `TURN1_OK T1-D64CEE0D`）→ `session.step.streamed` → `session.step.ended`（`finish=stop`）→ `session.execution.succeeded`（无 `reason` 字段）。第二轮结构相同，只有 `read` 工具调用和两段文本增量。
- **消息记录顺序。** `GET /api/session/:id/message?order=asc&limit=200` 第一轮返回 `[user, assistant(reasoning + tool write completed), assistant(text), idle(succeeded)]`；第二轮追加 `[user, assistant(reasoning + tool read completed), assistant(text), idle(succeeded)]`。`session.tool.called` 事件本身不带工具名，工具名在 `session.tool.input.started.name` 或落库后的 assistant content 中；`id` 和 `assistantMessageID` 是跨事件关联键。`session.text.delta` 是易失增量，`session.text.ended` 和最终消息是可重放的全量值（源码也标注 delta 为 live-only，见 [session-event.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/schema/src/session-event.ts#L416-L452)）。
- **标题。** 随后台异步标题 agent 生成了自然语言标题（事件 `session.renamed`，ACP 为 `session_info_update`），但正确性检查只依赖 session ID、事件/消息内容和文件结果，不要求进度标题。
- **ACP 双轮对照。** `acp-two-turns.json` 来自手动 ACP 探测（`opencode acp` 在同一会话完成同样的 write/read 双轮，见 [acp-two-turns.json](opencode-v2/fixtures/acp-two-turns.json)）。ACP 把增量表示为多条 `session/update` 通知：`agent_thought_chunk`、`tool_call`（pending）→ `tool_call_update`（in_progress）→ `tool_call_update`（completed）、`agent_message_chunk`（文本分片需拼接）、`usage_update`；`session/prompt` 返回 `{stopReason:"end_turn", usage:{inputTokens, outputTokens, totalTokens, thoughtTokens, cachedReadTokens}}`。ACP 通知不提供原生事件的总序号，工具名在 `tool_call.name`，工具关联靠 `toolCallId`；在同进程 `session/load` 时按历史消息重放 `user_message_chunk`、`agent_thought_chunk`、`tool_call`+`tool_call_update`、`agent_message_chunk`。提交版 `probe-acp.mjs` 现在在每个 `session/new` 后显式选择并确认 `litellm/glm--glm-5.4`；本轮真实模型复跑只针对 `probe-native.mjs`，ACP 脚本补改仅经无模型 smoke 验证，未用真实模型重跑。

## AC03：中断、提问、审批、重连、历史与异常退出

逐项实测结论与差异如下；脱敏样例在对应 fixture 中。

| 能力 | 原生 v2 HTTP API（手动实测） | ACP 封装（手动实测） | 结论与注意 |
|---|---|---|---|
| 中断 | `POST /api/session/:id/interrupt` 返回 `{"interrupted":true}`；空闲时返回 `{"interrupted":false}`。事件依次出现 `session.tool.failed` → `session.step.failed{error:{type:"aborted",message:"Step interrupted"}}` → `session.execution.interrupted{reason:"user"}`；消息中工具状态 error，idle `outcome="interrupted"`（[native-interrupt.json](opencode-v2/fixtures/native-interrupt.json)） | 发送 `session/cancel` 通知（非请求），正在等待的 `session/prompt` 返回 `{stopReason:"cancelled", usage:…}`；对应 `tool_call_update` 状态 `failed`；之后同一会话继续 prompt 正常返回 `end_turn`（[acp-controls.json](opencode-v2/fixtures/acp-controls.json)） | 原生中断会把未完成执行标为 interrupted/user 并保留历史；ACP 取消以 `cancelled` stopReason 结束本轮并标失败。两者都只取消当前轮，不证明外部副作用可撤销；后台 shell/子会话行为见源码（ACP 会继续跟踪后台任务，[turn.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/turn.ts#L336-L389)） |
| 提问 | `question` 工具产生 `form.created`（`form.metadata.kind="question"`，`metadata.tool` 指向 message/call；字段 `q0` 为 string+options red/blue+custom）。待处理时 `GET /api/session/:id/form` 数量 1，`GET …/form/:formID` 状态 `pending`。`POST …/form/:formID/reply` 传 `{answer:{"q0":"blue"}}` 后出现 `form.replied`、`tool.success`（消息 metadata `answers:[["blue"]]`），模型回复 `QUESTION_OK blue`。用 `DELETE …/form/:formID?message=…` 取消则 `form.cancelled` → `tool.failed` → 模型继续回复并 `execution.succeeded`（[native-question.json](opencode-v2/fixtures/native-question.json)） | 客户端声明 `clientCapabilities.elicitation.form` 时，agent 发 JSON-RPC 请求 `elicitation/create{mode:"form",sessionId,toolCallId,message:"Questions",requestedSchema}`；requestedSchema 含 `q0` 的 `oneOf` 选项和 `q0_custom` 自由输入。回复 `{action:"accept",content:{"q0":"blue"}}` 后工具 completed、模型回复 `QUESTION_OK blue`。未声明该能力时没有 elicitation 请求，问题被适配器自动取消并带说明反馈，工具 `failed`，模型在文本中说明无法显示并请用户直接回复，prompt 仍 `end_turn`（[acp-controls.json](opencode-v2/fixtures/acp-controls.json)） | 提问由 `question` 工具触发，上游先经过 `question` 动作的权限规则，再创建表单。ACP 只转发表单种类为 `question`/`websearch.provider`、不含凭据字段且可表示的表单；其他表单会被取消（[elicitation.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/elicitation.ts#L22-L95)）。适配器要支持原生 `form.*` 或声明 ACP 表单能力，否则提问退化为文本 |
| 审批 | 会话级规则可覆盖默认 agent：`POST /api/session` 传 `permissions:[{action:"read",resource:"*",effect:"ask"}]` 后读取临时文件触发 `permission.asked`（含 `id`、`action`、`resources`、`save`、`metadata`、`source{tool,messageID,id}`）；`GET /api/session/:id/permission` 待处理数为 1。回复 `{decision:"once"}` 后工具 success、模型读到合成内容；回复 `{decision:"reject", message:"…"}` 后 `permission.replied` → `tool.failed`（`error.type="permission.rejected"`）→ 模型带着拒绝反馈继续回复并 `execution.succeeded`；不带 `message` 的 reject 则是 `tool.failed` → `step.failed{aborted}` → `execution.interrupted{reason:"user"}`（[native-permission.json](opencode-v2/fixtures/native-permission.json)）。手动记录中 `session.tool.input.started{name:read}` 与 `session.tool.called` 先于 `permission.asked`，`source.id` 与工具 `id` 相同（fixture 已补入原始顺序摘录）。 | `session/request_permission` 请求携带 `sessionId`、`toolCall`（含绝对 `locations` 与 `rawInput`）和选项 `once`(allow_once)/`always`(allow_always)/`reject`(reject_once)。选 `reject` 后 `tool_call_update failed`，`session/prompt` 直接返回 `{stopReason:"cancelled"}`，模型无后续回复；选 `once` 后工具 completed、模型读到内容并 `end_turn`。拒绝响应没有反馈消息字段（[acp-controls.json](opencode-v2/fixtures/acp-controls.json)） | 原生审批是 `permission.asked/replied` 配对，decision 为 `once`/`always`/`reject`，可选反馈 `message` 决定模型是否继续。原生 `resources` 可能是相对路径（本次为 `probe-note.txt`）；ACP 已转绝对路径并附 diff/工具信息。ACP 的 reject 等价于原生无反馈 reject，会取消本轮；如果 Clowder 需要让模型“知道被拒原因”，应走原生接口。`always` 的保存与自动放行只做了源码核对，未实测。提交版 probe 只允许对确切会话/工具/临时文件返回一次 `once`，其余请求拒绝，且不设置 `always` 或全局允许（无模型 smoke 覆盖） |
| 断开后重新连接 | 在 `shell sleep 5` 运行中关闭 `/api/event` 客户端；断开期间会话完成并记录 idle/outcome；重新建立 `/api/event` 只收到 `server.connected`，没有任何补发事件。`GET /api/session/:id/message` 能恢复完整 user/assistant(tool completed)/assistant(text)/idle 记录；`GET /api/experimental/session/:id/log?after=0` 返回 200 但仅 `{"type":"log.synced","seq":23,"aggregateID":"ses_…"}`（手动实测，[native-reconnect.json](opencode-v2/fixtures/native-reconnect.json)）；对同一批隔离测试库查询 SQLite：`event` 表 0 行、`event_sequence` 有行（手动实测）。`POST /api/experimental/session/:id/wait` 只查到 OpenAPI 定义（204，等待会话在当前进程空闲，空闲立即返回），**没有保留可复核的调用结果，标为未验证** | ACP 客户端发送 SIGTERM 退出会带走该进程和内部 standalone server（手动实测日志显示内部 `serve --stdio` 收到 SIGTERM）；重新启动新的 `opencode acp` 进程后 `initialize` → `session/list` 找到会话 → `session/load` 重放 25 条 `session/update`（完整历史）并返回 `configOptions`；随后在同一 session 继续 prompt 成功返回 `end_turn`（[acp-two-turns.json](opencode-v2/fixtures/acp-two-turns.json)） | 原生 SSE 契约是易失的：慢消费者超过容量会断流，断线期间事件丢失（[event-feed.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/server/src/event-feed.ts#L1-L150)、[bus.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/bus.ts#L144-L150)）。当前 CLI 的 `Bus` 未启用持久化（`persist` 默认 false，且 `server-process` 不传 `events.persist`），所以 session log 不能用于补齐。重连后必须以会话消息历史为准重建；ACP 的“重连”是重启进程后 `session/load` 重放 |
| 历史查询 | `GET /api/session?directory=…` 返回该目录下会话；`GET /api/session/:id` 返回 model/outcome/time/location 等；`GET /api/session/:id/message?order=asc&limit=200` 返回投影后的消息（支持 `limit/order/cursor/type`）；服务日志记录不存在会话 `GET /api/session/ses_nope` 返回 404（手动实测；错误名 `SessionNotFoundError` 来自 OpenAPI/schema，而不是保留的响应体）。已有接口 `GET /api/experimental/session/:id/export?sanitize=true`、`GET /api/session/:id/diff` 未在本次实测。 | `session/list` 返回 `sessionId`、`cwd`、`title`、`updatedAt` 和分页 cursor；`session/load` 重放历史；`session/fork` 返回新 sessionId；`session/close` 返回 `{}`；`session/resume` 返回 configOptions（源码显示不重放历史） | 历史查询接口齐全；标题由后台异步生成，不能作为完成判据。分页 cursor 和 export/diff 仅核对 schema/源码，未做运行时验证 |
| 异常退出 | `opencode serve` 前台进程在 `sleep 6` 工具调用中被 `SIGKILL` 后，用同一数据目录重启：第一轮历史保留；第二轮 user 消息与 assistant 工具消息仍在，工具状态停在 `running`；没有本轮 idle，`session.outcome` 仍是上一轮的 `succeeded`，`active` 为空，没有重启提示；随后发新 prompt 可成功，旧 `running` 工具仍留在历史（手动实测，[native-restart.json](opencode-v2/fixtures/native-restart.json)）。隔离的后台 service 模式在 `SIGKILL` 后由 `opencode service start` 重启：启动后出现 `synthetic` 消息“The server restarted while you were working. Continue from where you left off without repeating completed work.”（`metadata.notice="restart"`），原 shell 工具失败，模型重新执行 shell 并完成回复，最终 `execution.succeeded`（手动实测，约 22 秒含 sleep 8） | ACP 的私有 server 随 ACP 进程结束而终止（手动实测 SIGTERM；SIGKILL 下的清理未验证）；重启 ACP 进程实测能加载历史并继续，但 ACP 没有暴露异常退出后的“未完成轮次自动续跑”语义；会话里若存在 `running` 工具需要客户端按历史自行对账 | 源码：启动恢复逻辑 `SessionRestart` 只在传入 lifecycle 的 managed service 模式安装（[process.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/server/src/process.ts#L131-L137)），`serve` 前台、`--stdio`/ACP 私有 server 都不安装。managed service 恢复写入“继续未完成工作”的 synthetic 输入，源码注明恢复是 at-least-once，崩溃前已发生的外部副作用可能重复（[restart.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/session/execution/restart.ts#L10-L90)）；不能把自动续跑当作恰好一次 |

## 原生接口与 ACP 封装的差异和选用依据

| 维度 | 原生 v2 HTTP + SSE | ACP（`opencode acp`） |
|---|---|---|
| 进程模型 | 显式启动/管理 `opencode serve` 或后台 service，实例可长期独立运行 | 一个 ACP 客户端进程对应一个私有 standalone server；客户端 SIGTERM 断开即结束（stdin EOF 未验证） |
| 能力覆盖 | 会话/模型/agent/消息/中断/审批（含反馈消息）/表单/合成消息/分叉/活跃查询/导出等完整 HTTP 接口 | 覆盖 initialize/auth、session new/load/list/resume/fork/close/delete/prompt/cancel/config/mode；不含原生全部控制 |
| 事件粒度 | 原生事件带 `sessionID`、`assistantMessageID`、工具 `id`、文本 ordinal；区分 live-only delta 与全量 ended；含 step/execution 边界 | `session/update` 通知：文本/思考分片、工具 pending/in_progress/completed/failed、usage、配置更新；无全局序号 |
| 审批 | `permission.asked/replied`，支持 `once`/`always`/`reject` 和拒绝反馈 `message` | `session/request_permission`，只能选 once/always/reject；无反馈消息，reject 使本轮 `cancelled` |
| 提问 | `form.created/replied/cancelled`，支持任意表单字段和取消说明 | 仅在客户端声明 `elicitation.form` 时转发表单；否则自动取消并让模型继续；仅支持特定表单类型 |
| 历史与重连 | SSE 易失，靠 `GET /api/session/:id/message` 等重建；无持久 event log（当前构建） | `session/load` 重放历史；需要重启 ACP 进程后加载 |
| 额外差异 | 可直接由 Clowder 进程托管、绑定回环端口和 Basic auth、独立 XDG 目录；可配合 managed service 获得异常重启续跑 | 提供标准 ACP 封装，便于复用 ACP 客户端代码；厂商扩展 `_session/steering`、子会话 `opencode/session/child_update`（源码可见，未实测） |

**选用依据：** 按 ADR-0005，工具按实际能力选择原生或 ACP。OpenCode v2 原生接口在审批反馈、表单提问、中断语义、历史恢复和进程生命周期控制上更完整，适合作为 #12 的主适配器；ACP 可作为额外的兼容入口，但在需要拒绝原因、表单能力协商、跨重启恢复或长时间独立服务的场景需接受上述语义降级或另做补偿。

## 给 #12 的接口与注意事项

以下均为 v2.5.1 手动实测或源码/OpenAPI 确认的精确入口；默认 base URL 为 `http://127.0.0.1:<port>`，所有 HTTP 请求带 `Authorization: Basic base64("opencode:"+password)`（未认证返回 401）。

### 启动与实例隔离

```bash
# 每个实例一套目录；不要把真实用户配置/数据库复制进来
export XDG_CONFIG_HOME="$INSTANCE_ROOT/config" \
       XDG_DATA_HOME="$INSTANCE_ROOT/data" \
       XDG_CACHE_HOME="$INSTANCE_ROOT/cache" \
       XDG_STATE_HOME="$INSTANCE_ROOT/state"
export OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_CONFIG_PROJECT_DISABLE=1
export OPENCODE_FLAGS=litellm          # 或配置 experimental.litellm: true
export OPENCODE_PASSWORD='<临时随机密码>' # 或通过配置/后台服务注册获得
export LITELLM_API_KEY='<由 Clowder 注入的环境变量>' LITELLM_BASE_URL='<已含或可省略 /v1>'
opencode serve --hostname 127.0.0.1 --port 0
# 清理：仅终止自己启动的 pid（SIGTERM）；后台服务用同 XDG 下 opencode service stop
```

- 后台服务（`opencode service start`）使用 `$XDG_STATE_HOME/opencode/service.json` 注册，字段 `{id,version,url,pid,password}`，密码在文件内（0600）；`service status` 只输出 URL，`service get password`/注册文件不要写日志。probe 的唯一 `<probe>-<随机字符串>` 目录与隔离 XDG 能避免复用已有真实服务；即使父路径误指向真实目录，也不会读取或停止上级 XDG 已有的注册 service。
- ACP 入口：`opencode acp`，NDJSON JSON-RPC over stdio；客户端能力建议 `{fs, terminal, elicitation:{form:{}}, session:{compaction:{}}, _meta:{"opencode/child-session-updates":true}}`（字段名见 `capabilities.ts` 与 fixture；注意是 `opencode/child-session-updates`）。退出客户端会结束私有 server（SIGTERM 手动实测；stdin EOF 未验证）。

### 原生接口清单（#12 所需）

| 用途 | 方法与路径 | 实测/源码要点 |
|---|---|---|
| 服务信息/版本 | `GET /api/info`（`server.info`） | 返回 version/pid/hostname/urls/paths/capabilities；无稳定实例 ID（手动实测） |
| 模型发现 | `GET /api/model?location[directory]=…`（查询参数可 URL 编码） | 冷 location 可能为空，需等待插件激活/`model.updated`；目标的 `variants` 决定思考强度（手动实测） |
| Provider/integration 状态 | `GET /api/integration?location[directory]=…`、CLI `opencode auth list --format json` | 看 `connections`（env/stored credential）和 `methods`；无布尔登录状态（手动实测） |
| 位置解析 | `GET /api/location?location[directory]=…` | 返回 `{directory, project:{id,directory,canonical}}`（手动实测） |
| 创建会话 | `POST /api/session` | body `{id?, parentID?, title?, agent?, model?:{providerID,id,variant?}, location:{directory}, metadata?, permissions?:[{action,resource,effect}]}`；返回 `{data:{id,projectID,model,agent,location,time,…}}`；相对目录返回 500（手动实测），不存在绝对目录未验证 |
| 列出/读取会话 | `GET /api/session?directory=&order=&limit=&cursor=&search=&archived=`、`GET /api/session/:id` | 列表按目录精确过滤；不存在会话状态码 404（手动实测，日志）；错误名 `SessionNotFoundError` 见 OpenAPI；`session.active` 返回当前进程运行中的会话 |
| 修改会话 | `PATCH /api/session/:id`、`POST /api/session/:id/model`（body `{model:{providerID,id,variant?}}`）、`POST /api/session/:id/agent`、`POST /api/session/:id/fork`、`DELETE /api/session/:id` | 模型/agent 切换可用；删除会级联子会话（源码） |
| 发消息/开始运行 | `POST /api/session/:id/prompt` | body `{id?, text, files?, agents?, skills?, delivery?, resume?, metadata?}`；返回 `{data: SessionInbox.User}`，含生成的 `id`/`sessionID`/`delivery`；**只表示排队，不等待完成**。支持 `id` 幂等（同 id 重发返回原项；换会话/类型冲突 409，源码） |
| 等待完成 | `POST /api/experimental/session/:id/wait` | OpenAPI 定义为等待会话在本进程停止运行，空闲立即返回（204）；本次没有保留调用结果，**未验证**。已实测的完成信号是 `session.execution.*` 终态 |
| 文本/工具/步骤事件 | `GET /api/event`（SSE；`?types=...` 过滤） | 首事件 `server.connected{stream}`；连接断开期间事件不补发；慢消费者溢出会断流（容量 4096，源码）。关键事件：`session.inbox.enqueued/delivered`、`session.execution.started/succeeded/failed/interrupted`（手动实测中 `succeeded` 无 `reason` 字段；`interrupted` 带 `reason:"user"`，`reason` 取值 `user`/`shutdown`/`superseded`/`inactivity` 来自源码；`failed` 未在保留样例中触发，使用 `error` 字段，`reason` 枚举只属于 `interrupted`）、`session.step.started/first-token/streamed/ended/failed`、`session.text.started/delta/ended`、`session.reasoning.*`、`session.tool.input.started/delta/ended`、`session.tool.called`、`session.tool.progress`、`session.tool.success/failed` |
| 关联 | 以上事件公共字段 | `sessionID` 定位会话；`assistantMessageID` 关联同一 step 的文本/工具；工具事件用 `id`（形如 `call_…`）关联 `tool.input.*`/`tool.called`/`tool.success/failed`；`session.tool.called` 不含工具名，需结合 `tool.input.started.name` 或消息 content；reasoning/文本/tool input 的 `delta` 是易失片段，终态以 `*.ended` 与消息历史为准 |
| 中断 | `POST /api/session/:id/interrupt`（可选 `?resume=true`） | 返回 `{interrupted:boolean}`；空闲时 false；当前轮标 interrupted/user，未完成工具标失败（手动实测） |
| 审批列表/查询 | `GET /api/session/:id/permission`、`GET /api/session/:id/permission/:requestID` | 返回 pending `Permission.Request[]`；请求字段 `{id,sessionID,action,resources,save?,metadata?,source?,message?}`；`source` 指向触发工具/消息（手动实测） |
| 审批回复 | `POST /api/session/:id/permission/:requestID/reply` | body `{decision:"once"/"always"/"reject", message?}`；`message` 会作为模型可见反馈（reject+message 使模型继续；无 message 则本轮 interrupted）；`always` 仅在 `save` 非空时保存项目级权限（源码，未实测） |
| 表单（提问） | `GET /api/session/:id/form`、`GET /api/session/:id/form/:formID`、`POST …/form/:formID/reply` body `{answer:{key:value}}`、`DELETE …/form/:formID?message=` | 表单事件 `form.created{form}`、`form.replied{id,answer}`、`form.cancelled{id}`；question 表单字段键为 `q0`…，`metadata.kind="question"`、`metadata.tool` 指向调用；待处理表单列表与详情状态 `pending`；取消可带说明反馈（手动实测） |
| 消息历史 | `GET /api/session/:id/message?order=asc&limit=200&cursor=&type=` | 返回 `{data:PublicSessionMessage[], cursor:{previous?,next?}}`；消息类型含 `user`、`assistant`（`content` 中 `text`/`reasoning`/`tool`，tool `state.status` 为 `streaming/running/completed/error`）、`idle{outcome}`、`system`、`synthetic`、`shell`、`compaction` 等；工具 `content` 文本不保证等于模型原始输出，仅作为结果展示/关联（手动实测 + schema） |
| 会话 durable log | `GET /api/experimental/session/:id/log?after=&follow=` | 实测只返回 `log.synced`（当前 CLI 未开启 bus 持久化）；SQLite `event` 表为空；不要依赖它做断线补齐 |
| 其他可用接口 | `POST /api/session/:id/synthetic`、`POST /api/session/:id/fork`、`POST /api/session/:id/shell`、`POST /api/session/:id/command`、`GET /api/session/:id/diff`、`GET /api/experimental/session/:id/export?sanitize=true` | 存在且见 OpenAPI/源码；本次未逐一实测，按需验证 |

### 作用域与注意事项（#12 易踩点）

1. **实例与配置作用域。** 每个 OpenCode 实例必须独立 XDG 目录；config 根目录、SQLite `data/opencode/opencode.db`、服务注册 `state/opencode/service.json` 都按 XDG 根隔离。一个系统账号下多个实例仍共享系统权限与文件可见性，不是 OS 沙箱。
2. **目录与权限作用域。** 会话绑定绝对目录；原生 API 对相对目录返回 500，不存在绝对目录行为未验证；Clowder 应在创建前校验存在、绝对且在允许范围。会话权限规则在 agent 规则之后按“最后匹配生效”叠加，可用 `permissions` 把默认 `allow` 降为 `ask`/`deny`；审批 `resources` 可能是相对路径，展示/授权前按会话目录解析并核对是否在允许范围。
3. **模型与思考强度。** 不要依赖默认模型；显式 `providerID/id`。`variant:"default"` 不代表存在可选档位；只有目标模型 `variants` 非空才提供思考强度；ACP 默认模型的 `effort` 选项不能当作目标模型能力。LiteLLM flag 必须由实例环境或配置开启；env key 由 Clowder 注入子进程，不落盘、不进日志。
4. **事件流。** 只把 `/api/event` 当实时提示，不当可靠队列；消费端要能处理断流并重新订阅，随后用消息历史对齐。至少保存 `sessionID`、`assistantMessageID`、工具 `id` 的关联；不要把 `session.tool.called` 当工具名来源，不要在未见 `session.text.ended` 时把半截 delta 当最终回复。全局事件流会夹杂其他 location/会话事件，必须按 `sessionID` 过滤。
5. **审批与提问。** 同时支持 `permission.*` 与 `form.*`；按 ADR-0005，无法识别的交互不能自动当成允许执行。审批只对显示给用户的确切会话、操作和目标路径返回一次 `once`；重复、不同会话、未知或越界请求必须拒绝，不写持久全局 allow。审批回复要保留请求的 `decision` 和可选反馈 `message`，并避免重复回复（已结算的请求会被移除，list 返回 pending 集合）。对无界面/无法展示的客户端，取消表单要带说明，避免模型卡在等待。`form.created` 与 `permission.asked` 都可能有 `source`/`metadata.tool` 指向同一工具调用，注意去重与展示顺序（手动实测中审批事件出现在 `tool.called` 之后，表单事件出现在 `question` 工具调用之后）。
6. **断线、重启与副作用。** 前台 `serve`/ACP 私有 server 在 SIGKILL 后不会自动收尾：会话可能出现 `running` 工具、缺失 idle/终态、`outcome` 仍为旧值，但后续新 prompt 仍可运行；适配器应在启动/重连时用消息历史核对并标记未知/待核对，避免重复执行。若选择后台 managed service，可依赖其 boot 恢复 synthetic 续跑，但恢复是 at-least-once，外部副作用（命令、网络、文件）可能重复，且需要自己管理 service 的注册/清理。ACP 客户端的断线等价于进程重启，必须重新 `session/load`。
7. **清理与信号范围。** `serve` 或 ACP 子进程只向自己启动的 PID 发信号并等待退出；`stopChild` 同时检查 `exitCode`/`signalCode`，已退出或已被信号终止的进程立即返回，不等待未来 `exit`；超时后才升级 SIGKILL。后台服务只用同隔离 XDG 的 `opencode service stop`，或按本次唯一 run 目录内注册文件核对 pid 后终止。不要按端口或名字杀其他 OpenCode 进程，不要触碰用户已有服务。SIGINT/SIGTERM 共享清理只处理本次启动的资源并以 130/143 退出；**SIGKILL 无法清理**：如果父进程被 SIGKILL，先查看唯一 `<probe>-<随机字符串>` 目录的 `processes.log` 和 `[probe] runRoot=…` stderr 行，确认 PID 属于本次运行后再终止，后台服务用同一隔离 XDG 手动 `opencode service stop`；不要删除调用者提供的父目录，只删除本次 `mkdtemp` 创建的目录。

## 未验证项与后续

- **仅源码/OpenAPI 或未验证：** `POST /api/session` 传入不存在的绝对目录的实际响应；`POST /api/experimental/session/:id/wait` 的实际阻塞/空闲返回；ACP `stdin` EOF 后的退出行为；`permission.reply` 的 `always` 保存及跨会话自动放行；`session.permission.create` 直接评估接口；`session.permissions` 更新/删除；`session/export`、`session/diff`、`session.move`、`session/command`、`session/shell`、`session.synthetic` 的完整行为；ACP `_session/steering` 扩展、子会话 `opencode/session/child_update`、MCP servers（stdio/http）、`additionalDirectories` 授权后的实际外部目录工具调用、ACP 后台 shell/子会话续跑；`SessionRestart` 在超过重试上限（默认 10）时的 `RESUME_EXHAUSTED` 行为；`session/load` 的 `session/resume` 不重放细节；`opencode run` 的 `--fork/-c/--worktree/--file` 参数细节。
- **未验证的部署条件：** 真实多账号/多用户配置隔离、真实本地 OAuth/浏览器登录（本次只用 env key）、Windows 路径、远程/隧道访问、MCP 工具的审批与提问、模型支持 `variants` 时的思考强度切换、长上下文压缩、超出配额/真实计费失败、真实目标上的审批（按范围只测临时路径和无副作用操作）。
- **环境限制：** 本次在本地受限沙箱中运行，默认 `$HOME/.local/share/opencode` 不可写，因此全程使用隔离 XDG 目录；没有用用户已有的 OpenCode 服务/会话/登录配置，也没有测试真实用户服务重启后的行为（后台服务只在隔离实例上验证）。开发进程没有重新调用模型；无模型 smoke 覆盖清理/信号/权限策略/取消故障与成功路径/结果写入失败/原生双轮校验/失败退出码。修订后的 `probe-native.mjs` 已由调度者以真实 v2.5.1 + 已获准 LiteLLM GLM 5.4 复跑（退出 0、两轮 succeeded），但不表示新版全部真实接口都已重跑；其他真实样例仍是首轮记录。

## 可复现命令与脚本

以下脚本位于 [opencode-v2/](opencode-v2/)，参数只被当作**父目录**：脚本用 `mkdtemp` 在其中创建唯一 `<probe>-<随机字符串>` 子目录（如 `native-…`、`acp-…`），不删除或覆盖父目录里已有内容；实际运行目录会打印到 stderr（`[probe] runRoot=…`）并写入 `processes.log`。运行真实模型前在进程环境中准备好 `LITELLM_API_KEY` 与 `LITELLM_BASE_URL`（脚本不读取也不打印其值）。所有脚本自行启动/清理自己创建的进程，只绑定 `127.0.0.1`；未认证/无凭据时不会回落到默认模型。

```bash
# 0. 无模型生命周期/策略/失败路径 smoke（只使用临时目录）
node docs/research/opencode-v2/smoke-lifecycle.mjs

# 1. 同会话双轮写入/读取与事件关联（生成 native-two-turn 类证据）
node docs/research/opencode-v2/probe-native.mjs .scratch/opencode-v2/native

# 2. 审批（reject+message / once）、提问（回答/取消）、中断、目录过滤
node docs/research/opencode-v2/probe-controls.mjs .scratch/opencode-v2/controls

# 3. 原审批拒绝无反馈分支
node docs/research/opencode-v2/probe-decline.mjs .scratch/opencode-v2/decline

# 4. SSE 断开后在无连接期间完成、重连不补发、消息历史恢复
node docs/research/opencode-v2/probe-reconnect.mjs .scratch/opencode-v2/reconnect

# 5. 隔离后台 service：SIGKILL 后自动续跑与 synthetic 重启提示
node docs/research/opencode-v2/probe-service.mjs .scratch/opencode-v2/service

# 6. 前台 serve：SIGKILL 重启后留下 dangling running 工具
node docs/research/opencode-v2/probe-restart.mjs .scratch/opencode-v2/restart

# 7. ACP：initialize、双轮、history load、审批、提问（含无 elicitation 能力）、取消、进程重启重连
node docs/research/opencode-v2/probe-acp.mjs .scratch/opencode-v2/acp
```

清退范围说明：脚本不会承诺在 SIGKILL 后自清理；SIGINT/SIGTERM 由共享 `createCleanup` 关闭 ACP 客户端/SSE 流、停止本次子进程（必要时超时升级 SIGKILL）和本次隔离 XDG 下的 service，然后以 130/143 退出。若发生 SIGKILL 或意外中断，按 stderr 打印的 `runRoot` 查看 `processes.log` 与隔离目录，只手动停止其中确认属于本次运行的 PID，或对同一隔离 XDG 执行 `opencode service stop`。
七份 probe 的失败/清理路径在本轮补改后已用 `OPENCODE_BIN` 指向假二进制做过无模型 smoke（最外层 catch 均以非零退出，输出不含原始凭据/base URL，父目录 sentinel 保留）；`probe-native.mjs`/`probe-controls.mjs` 补改前各有一次真实模型复跑记录，修订后的 `probe-native.mjs` 另由调度者以真实 v2.5.1 + 已获准 LiteLLM GLM 5.4 复跑验收（退出 0、两轮 succeeded），其余旧 fixture 来自首轮手动实测（原始退出码：ACP/服务/SIGTERM 相关子进程退出 143；`opencode run --standalone`、`opencode models`、`opencode --version` 退出码 0）。

### 事件样例的重生与脱敏

脚本输出的 `result.json`（以及本地调试用的 `events-raw.json`）只留在本次唯一 run 目录，不直接复制进仓库。可复现流程是：运行上面的 probe 生成新的 `result.json`，再按下表从真实记录中抽取与 AC 相关的字段写入 fixture；不要改写事件类型、顺序、状态或 ID 关联。路径占位约定：测试工作目录替换为 `<workdir>`，临时根替换为 `<base>`，仓库根替换为 `<repo>`，其他仓库目录替换为 `<other-repo>`，home 替换为 `<home>`，回环端口替换为 `<port>`；已知且无敏感信息的合成测试文件名按原始记录恢复为 `<workdir>/probe-note.txt`、`<workdir>/.env` 等，不整段抹掉文件名。

| fixture | 真实来源 | 抽取与脱敏 |
|---|---|---|
| `native-two-turn.json` | 首轮手动 core 探测 `.scratch/oc-probe/native-core/result.json` 与 `events-raw.json`（非提交版 11:48 复跑） | 保留公开 user/assistant 文本、事件类型顺序、工具 `id`/`assistantMessageID`、状态与 usage；`reasoning` 只保留事件类型与消息 content 的 `{type:"reasoning"}`，不保留思考文本；工作目录替换为 `<workdir>`，其中 `probe-note.txt` 文件名按原始记录保留；原始 core 记录的 `model.missing=true` 是因为该次未带 location/等待发现，模型字段见手动 features 记录 |
| `native-interrupt.json`、`native-permission.json`、`native-question.json` | 首轮手动 features 探测 `.scratch/oc-probe/native-features/result.json` 与 decline 探测 `.scratch/oc-probe/native-decline/result.json`（非提交版脚本） | 保留审批/表单事件、pending 状态、决策/答案、工具状态、公开回复文本和 ID 关联；`permission.resources` 只保留 `probe-note.txt` 等合成文件名；按原始记录补入 `session.tool.input.started`/`session.tool.called` 在 `permission.asked` 之前的事件摘录及 `source.id` 关联；不保留思考文本或测试目录绝对路径 |
| `native-reconnect.json` | 首轮手动 disconnect 探测 `.scratch/oc-probe/native-disconnect/result.json` | 保留断开前后事件类型、会话 outcome/time、恢复文本、消息与 `log.synced`；省略会话 location 路径；`event` 表为空来自对隔离测试库的 SQLite 只读查询 |
| `native-restart.json` | 首轮手动 restart 探测 `.scratch/oc-probe/native-restart/result.json`（standalone serve）与 managed-restart 探测 `.scratch/oc-probe/managed-restart/result.json`（managed service） | 保留 SIGKILL 前后事件类型、消息类型/公开文本、synthetic 重启提示、dangling `running` 工具与 service 停止状态；保留 version/pid/URL 并将端口替换为 `<port>`，省略其他环境信息 |
| `acp-two-turns.json`、`acp-controls.json` | 首轮手动 ACP 探测 `.scratch/oc-probe/acp/result.json`（非提交版探针） | `acp-two-turns.json` 的 `sessionNew`/`setModel` 是从原始 `configOptions` 抽取的摘要字段（默认模型含 `effort`，切换后不含）；保留公开文本、工具 `toolCallId`/名称/状态、usage、配置选项与 ID 关联；`agent_thought_chunk` 只保留 `sessionUpdate` 与 `messageId`，不保留 content 思考文本（共 23 条：turn1 11、turn2 4、loadReplay 3、process2Turn 5）；`cwd` 与另一仓库路径替换为 `<workdir>`/`<other-repo>`；`acp-controls.json` 的权限位置按原始记录保留合成文件名 `<workdir>/.env` |
| `service-lifecycle.json` | 首轮手动的隔离 service start/status/stop 运行与注册文件字段检查（`.scratch/oc-probe/service/*.out` 等） | 只保留退出码、状态、`http://127.0.0.1:<port>`、注册文件键名与非敏感字段；不保留密码值、主机名或账号信息 |

生成脚本已内置同样的约束：`probe-acp.mjs` 对 `agent_thought_chunk` 只输出 `sessionUpdate` 与 `messageId`；`lib.mjs` 的 `summarizeEvent` 对 `session.reasoning.delta` 只输出 `deltaLen`，不输出 `delta`；原生 probe 的消息映射只对公开 `text` content 输出文本，`reasoning` 仅保留 `type`；各 probe 在写 `result.json` 前用 `redact` 把测试工作目录、测试根目录、仓库根目录、其他仓库目录、home、回环端口和凭据/私有 URL 环境变量值替换为占位符。抽取 fixture 时再核对不含模型思考文本、OS 用户名/主目录、hostname、密码值或真实工作数据。现有 `acp-two-turns.json` 的 23 条 `agent_thought_chunk` 只保留 `sessionUpdate` 与 `messageId`，与首轮手动 ACP 原始结果对照，抽取的事件数量（turn1 19、turn2 10、loadReplay 12、process2Load 25、process2Turn 7）一致；该 fixture 的摘要是字段抽取结果，不声称与原始脚本输出逐字段同构。

## 参考源码入口

以下路径指向本次只读核对的本机参考源码提交 `d98c6c183c72d0f9aa66108721b2a27c04936df2`（`release: v2.5.1`）：

- ACP 与 CLI 入口：[commands/handlers/acp.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/commands/handlers/acp.ts)、[acp/service.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/service.ts)、[acp/turn.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/turn.ts)、[acp/permission.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/permission.ts)、[acp/elicitation.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/elicitation.ts)、[acp/config-option.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/config-option.ts)、[acp/replay.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/acp/replay.ts)
- 服务进程与生命周期：[server-process.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/server-process.ts)、[services/standalone.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/services/standalone.ts)、[services/service-config.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/services/service-config.ts)、[services/service-registration.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/cli/src/services/service-registration.ts)、[server/process.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/server/src/process.ts)
- 事件流与恢复：[server/event-feed.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/server/src/event-feed.ts)、[core/bus.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/bus.ts)、[core/session/execution/restart.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/session/execution/restart.ts)
- 模型/权限/配置：[core/plugin/provider/litellm.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/plugin/provider/litellm.ts)、[core/plugin/agent.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/plugin/agent.ts)、[core/permission.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/permission.ts)、[core/permission/policy.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/core/src/permission/policy.ts)、[schema/config/flag.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/schema/src/config/flag.ts)
- 协议：[protocol/groups/session.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/protocol/src/groups/session.ts)、[protocol/groups/event.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/protocol/src/groups/event.ts)、[protocol/groups/permission.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/protocol/src/groups/permission.ts)、[protocol/groups/message.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/protocol/src/groups/message.ts)、[schema/session-event.ts](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/schema/src/session-event.ts)
