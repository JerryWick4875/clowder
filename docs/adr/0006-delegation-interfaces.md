# ADR-0006: MCP、CLI 和 HTTP API 共用调度逻辑

- 状态：accepted（2026-12-23 按 #100 开工前置治理门 `P0-CLI` 修订委派入口范围：S5 永久排除外部 CLI 直接发起/参与委派与 `cli_user`，其余契约不变）
- 日期：2026-12-16；修订 2026-12-23
- 相关：[ADR-0021](0021-external-token-authentication.md)、[ADR-0026](0026-cli-chat-submit-idempotency.md)

## 背景

用户既希望从工作台发起委派，也希望在外部命令行中让一个 Agent 调用另一台设备上的 Agent。脚本和自动化服务同样需要启动、查询和跟进会话。若每个入口分别处理目标选择、权限和重试，同一动作可能产生不同结果。

## 决策

Clowder 通过 MCP 向 Agent 提供调度工具，通过 CLI 服务于人和脚本，通过 HTTP API 服务于客户端和外部集成。三个入口共用 Server 的调度逻辑，按调用身份和授权范围提供查询可用工具实例与 Bot、发起委派、发送消息、查询进度、等待结果和取消等操作。其中委派操作在 S5 内不经 CLI 入口，见下节。

跨工具委派在目标运行环境中启动独立会话。Server 记录委派关系，用户可以直接进入子会话。外部 CLI 没有可核实的父会话时保留调用来源，允许获准的调用方查询结果，无需先导入外部历史（该场景已随 CLI 排除退出 S5 范围，见下节）。

### 委派入口范围（2026-12-23 修订，`P0-CLI`）

本节只收口上文与委派相关的 CLI 措辞；MCP 与 HTTP API 两个入口，以及「共用调度逻辑、切换入口不增加权限」的原则不变。

- **委派的调用方（caller）与控制者（controller）身份只有三种**：`parent_session`（已认证父 Daemon WSS 发起）、`http_browser`（登录 Cookie + CSRF 的 Web 请求）、`http_token`（外部 Bearer token，见 ADR-0021）。不存在 `cli_user`，也不为 CLI 预留第四种身份。
- **S5 永久排除外部 CLI 直接发起/参与委派与 `cli_user`**：`apps/cli` 在 S5 内不提供委派命令，不作为委派入口。上文「通过 CLI 服务于人和脚本」对委派操作不适用；「外部 CLI 没有可核实的父会话时保留调用来源」仅保留为历史背景。无父 WSS 连接的 HTTP 调用方按 `http_browser | http_token` 记录调用来源。
- **未来如需外部 CLI 委派入口，另立 spec 与 ADR**，复用上述 HTTP 契约与 Bearer 身份；不阻塞 S5，S5 不为其预留字段或枚举值。

## 备选方案

- **只提供 MCP。** Agent 接入直接，普通脚本和外部服务需额外实现 MCP 客户端。
- **提供 MCP 和 CLI。** 可以满足本机脚本使用，远端服务集成仍需安装和运行 CLI 或实现 MCP。
- **在 S5 内保留外部 CLI 委派入口与 `cli_user` 身份。** 需要为 CLI 另定可核实的父会话/调用来源、幂等键作用域与控制者隔离规则，S5 的身份与幂等契约会随之扩大；父 spec `#73` 已把外部 CLI 直接委派列为范围外，故不保留，未来按需另立 spec/ADR。

## 影响

- 各入口共用目标解析、权限判断和重复请求处理。切换入口不增加权限。由目标 Daemon 在执行前核对实际资源和动作。
- 等待超时不表示子会话失败。调用方可按原请求查询进度，结果不明确时先核对再考虑重试。参见[跨 Agent 调度](../research/delegation.md)与[本地实验](../research/experiments.md)。
- 具体工具名、命令参数、HTTP 路径和认证方式另行设计。
- S5 内协议与 Server 不引入 `cli_user`，`apps/cli` 不新增委派命令，维持 ADR-0025、ADR-0026 的登录、会话与查询范围；外部 CLI 委派入口留待未来 spec/ADR。

### S5-1a 冻结契约补充（#100）

- **统一身份与取消枚举**：`DelegationPrincipalKind = parent_session | http_browser | http_token`（无 `cli_user`）；`DelegationCancelScope = current_turn | child | tree`（无 `tree_node`，WSS `delegation_cancel` 仅允许 `child | tree`）。
- **11 帧委派协议与 `supports_delegation`**：保持 `PROTOCOL_VERSION = 1`，所有委派 WSS 帧与嵌套 DTO 均严格拒绝未知字段（`deny_unknown_fields`），包含 `delegation_call`、`delegation_result`、`delegation_submit`、`delegation_submit_ack`、`delegation_event`、`delegation_event_ack`、`delegation_cancel`、`delegation_cancel_ack`、`delegation_sync_request`、`delegation_sync_batch`、`delegation_sync_done`；`TargetInstanceView`、`TargetResponse`、`DelegationSubmitAck` 与 `DelegationSyncStatus` 携带可选 `supports_delegation`（缺省 `false`，fail-closed）。
- **3 个 HTTP 端点与 scope**：启用外部 token 的 `delegation` capability scope，提供 `POST /api/delegations`（请求体上限 `81,920 B`、`task_text` 上限 `6,000 B`，必填 `Idempotency-Key`，外部 Bearer 需 `delegation` + `write_sessions`）、`GET /api/delegations/{id}` 与 `GET /api/delegations/{id}/events`（外部 Bearer 需 `delegation` + `read_targets`，`limit` 范围 `1..=200` 默认 `50`，512 条 FIFO 留存与 `410 cursor_expired`）。非空 `references` 额外要求 `files` scope（`GET` 无 `files` 时隐藏 `references` 字段）。
- **R1 规范化幂等指纹与 Schema v8**：11 字段固定键序指纹剥离 `target_connection_generation` 与 `references[*].binding.connection_generation`，跨代次与引用输入顺序不变；SQLite 升级到 schema v8，新增 5 张委派表（14 条 `ON DELETE CASCADE` 外键、18 个显式索引，保留 `chat_sessions` 既有 7 个目标列不变）。

### 浏览器丢失创建响应后的核对（#254）

浏览器用户可在原根会话通过 `POST /api/delegations/lookup` 核对原幂等键。沿用登录、同源和 CSRF 校验，在同一只读事务内复核登录、账号的委派权限和根会话归属，按账号、`http_browser`、服务端派生的 `account:{account_id}`、父会话和键精确匹配。仅返回已有委派的 ID 与状态，不支持 Bearer、嵌套委派或自动重发，不改变 [ADR-0031](0031-delegation-uncertain-lookup.md) 的父 Daemon 查询或控制权规则。

查询不接收新任务参数，命中只能证明原键已有记录。创建若返回 `idempotency_conflict`，不可将旧记录关联到新意图。未命中也不能判断原请求执行失败。

### 工作台核对委派首轮终态（#566）

沿用协议 1。支持 `delegation_receipt_v1` 的 Daemon 在连接请求中声明能力。Server 只在这种连接的 `delegation_sync_request` 中请求终态。Daemon 对完整一轮中的同一委派、子会话、子请求及已确认的本机映射，才可在原 `delegation_sync_done` 条目中附带已核实的终态和安全摘要。进程内最多保留最近 32 份、核对期限 10 分钟。旧端、缺证、超限、过期或重启后仍沿用待核对分支。断线、发出中断指令或仅收到中断请求的回执都不证明上游已中止。

仅在当前代次和本轮准确集合内，Server 复核原目标、原会话与请求，按原委派原子登记终态，沿用已有父结果投递和待办结算。已入库终态不可改写。控制者和代次不变。无事件重放、补派、自动答复或原生父工具恢复。不改变数据库结构，回退后未核实结果继续待核对。
