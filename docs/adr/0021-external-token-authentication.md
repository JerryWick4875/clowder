# ADR-0021: 外部 token、owner 能力 scope 与 Bearer 认证

- 状态：proposed
- 日期：2026-12-20
- 相关：[ADR-0010](0010-login-and-pairing.md)、[ADR-0013](0013-pairing-and-environment-identity.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0017](0017-interaction-approval.md)、[ADR-0018](0018-stop-status.md)

## 背景

#75 是 #70 的认证前置票。浏览器 Cookie 不能作为 CLI 和脚本的长期凭据；外部调用需要可撤销、最小权限且不访问 Daemon 专用入口的身份。本决定只建立 token 实体、Web 管理 REST/DTO、Bearer 认证和现有路由的 scope 门控，不实现 Web 管理页、CLI、device flow 或 Bot/文件/委派业务入口。

## 决策

### Server schema v6 与秘密边界

- `SCHEMA_VERSION = 6`。`accounts` 新增 `capabilities` JSON 数组，本机初始化账号默认获得五个已实现能力；新增 `external_tokens` 与 `idx_external_tokens_account`。`external_tokens` 保存稳定 id、SHA-256 `token_hash`、owner、名称、`creation_scope` JSON 数组、创建/过期/撤销时间，不保存完整 secret。
- 沿用发布前无迁移规则：`init` 直接创建 v6，`serve` 严格校验 v6；v5 及更旧/未来/结构不匹配数据库原样拒绝，不自动迁移。owner 当前能力和 token 创建快照都在同一 SQLite 中，读取与创建使用参数化查询。
- secret 为 `clw_token_` 加 256 位 OS 随机值，只经 HTTPS `Authorization: Bearer` 或创建成功响应传输。完整 secret 不出现在列表、撤销、错误体、URL、日志或 metrics；限流只使用 owner id 或来源 IP，不保存 secret。

### 能力目录与有效权限

- 已实现并可授予的 capability scope 为 `read_targets`、`write_sessions`、`control_interactions`、`control_stop`、`manage_tokens`。目录同时保留注册名 `bot`、`files`、`delegation`，但 `implemented: false`，不能授予，也不存在对应业务路由放行。
- 每个 token 的有效权限固定按 `creation_scope ∩ current_owner_effective_capabilities` 计算。全权选择 `scopes: "all"` 是创建时允许集合的显式快照，不自动获得 owner 未来新增能力；owner 能力减少后，旧 token 立即失去交集之外的权限。
- 带 `manage_tokens` 的 Bearer 创建子 token 时，Server 在同一个 `IMMEDIATE` 事务内重新检查调用 token 未撤销/未过期，并以调用 token 当前有效 scope 为授权上限。显式子集越界返回 `403 forbidden`；全权选择只快照该调用 token 当前有效集合，不能提升权限。

### TTL、数量与限流硬上限

- 外部 token TTL 固定默认 **300 秒**，与 device code 的 TTL 分别定义；本票不新增配置项。
- 每 owner 最多 **8 个 active token**（未撤销且未过期）。创建事务在 `IMMEDIATE` 临界区重新计数，超限额返回 `409 token_limit_reached`，并发创建不能越过上限。
- 使用同一泛型有界固定窗口 limiter 的三个独立实例：创建 **16 次/60 秒/owner**，撤销 **32 次/60 秒/owner**，Bearer 校验 **120 次/60 秒/来源 IP**。每个实例最多 1024 个窗口 key，过期清理；超限返回 `429 {"error":"too_many_attempts"}` 和 `Retry-After`。凡进入外部认证守卫且带 `Authorization` 的请求都在格式解析前计数，包括格式非法、非 Bearer、未知/轮换 secret 与 Bearer/Cookie 冲突；Daemon 独立入口不使用此外部 token limiter。来源 IP 计数避免轮换无效 secret 或改变格式绕过校验限流，独立实例避免校验流量驱逐管理限流状态。进程重启会清空内存窗口，但 active 数量、TTL 和撤销仍由 SQLite 强制执行。

### Web token 管理 REST/DTO

| 接口 | 成功响应 | 契约 |
|---|---|---|
| `GET /api/capabilities` | `200 {"capabilities":[...]}` | 每项只有 `name`、`implemented`；reserved 名称不代表可调用 |
| `POST /api/tokens` | `201 {"token":{...},"secret":"..."}` | body 为 `{"name":"...","scopes":["..."]}` 或 `{"name":"...","scopes":"all"}`；secret 仅此响应出现一次 |
| `GET /api/tokens` | `200 {"tokens":[...]}` | 只列当前 owner；不含 secret |
| `POST /api/tokens/{id}/revoke` | `204` | 只撤销当前 owner 的 token；跨 owner 与未知 id 均为 404 |

`token` 最小字段为 `id`、`name`、`scopes`（创建快照）、`created_at`、`expires_at`、`revoked_at`。名称为 1–64 个 Unicode 字符，去首尾空白后必须不变且无控制字符；显式 scope 为 1–5 个不重复的已实现名称。未知字段、重复 scope、空 scope、reserved scope 分别按 `400 invalid_request` 或 `422 invalid_name` / `invalid_scope` 拒绝。全局 JSON body 上限为 8 KiB。

创建越权为 `403 forbidden`，active 上限为 `409 token_limit_reached`；重复撤销为 `409 token_revoked`，未知/跨 owner 撤销为 `404 not_found`。存储错误统一 `500 internal_error`，不回显输入或 secret。

### Browser/Bearer 互斥与路由注册

- 受保护 API 同时出现 Bearer 和任何浏览器 `Cookie` 时返回 `401 bearer_cookie_conflict`，不选择其中任一身份。缺失、格式错误、未知、过期或已撤销 Bearer 返回 `401 unauthenticated`。
- 浏览器写操作继续要求登录 Cookie、同源 `Origin` 和匹配的 `X-CSRF-Token`。Bearer 写操作不使用 Cookie，因此不要求 Origin/CSRF；scope 不足、Browser-only、Daemon-only、device confirm 或未注册路由统一 `403 forbidden`。
- Bearer 不能打开浏览器 WSS、访问登录会话/退出或配对管理接口，不能确认 device flow；首版 device confirm 必须由登录 Web + CSRF 完成。外部 Bearer 也不能访问 `/api/daemon/*`；Daemon WSS 仍只验证独立 Daemon 凭据。
- `apps/server/src/token.rs` 是唯一路由 scope 注册点，未注册路径 fail-closed。当前映射为：

| 已实现入口 | scope |
|---|---|
| capability 与 token 管理 REST | `manage_tokens` |
| 环境目录、schedulability、实例与 target/check | `read_targets` |
| 会话列表、详情与事件游标查询 | `read_targets` |
| 会话发起、续聊及既有请求重传 | `write_sessions` |
| 交互回复 | `control_interactions` |
| 主动停止 | `control_stop` |

当前没有独立 `read_sessions` 名称，因此会话只读查询复用 `read_targets`；写会话不能替代读取权限。配对、环境撤销和浏览器实时 WSS 仍属 Browser-only，不在外部 Bearer 范围。

### 撤销与既有轮次

- 每次新请求都重新查询 token 的撤销、过期和 owner 当前能力；撤销后下一次授权检查立即失败。token 管理创建还在事务内复核调用 token，防止撤销与 mint 竞争提权。
- 入口检查不是控制操作的唯一授权边界。Bearer 新发送（含 stale 恢复与 `uncertain` 重试）、stop 标记和交互 claim 都在各自的 SQLite `IMMEDIATE` 事务内，按 token id 与 owner 再次检查未撤销、未过期及当前有效 scope，然后才写权威控制状态。Browser 请求不做 Bearer 复核。
- 撤销与上述控制写入通过同一个 Store/SQLite 写事务线性化，不额外持有跨 await 的全局锁：若撤销先提交，后进入事务的控制返回 `401 unauthenticated`，不得创建/恢复请求、claim 交互、追加 stop 事件或向 Daemon 入队；若控制状态先提交，该控制已在撤销前建立，可继续既有出站与 ACK/终态结算。后续全新请求仍被入口拒绝。
- 撤销只影响后续授权和新控制建立，不改写既有 `chat_requests` 或 `chat_events`。已 `accepted` 轮次继续保持原状态与终态单调规则，不能因 token 撤销被伪造为 `failed`。
- 并发撤销由条件更新保证只有一个 204 赢家，其他请求得到 409；并发创建由事务计数保证 active 上限。

## 备选方案

- **复用浏览器 Cookie 或 Daemon 凭据**：无法提供独立的 scope、撤销和入口隔离，未采用。
- **只在 token 创建时计算一次有效权限**：owner 能力减少后旧 token 会保留过宽权限；采用每次认证取交集。
- **Bearer 的 `manage_tokens` 直接继承 owner 全部能力**：会形成提权链；采用调用 token 有效 scope 作为第二重上限并在事务内复核。
- **保留 v5 并自动迁移**：违反当前发布前无迁移约定；采用 v6 严格拒绝旧库。
- **为 reserved scope 预先开放空路由**：会让调用方误以为 Bot/文件/委派已可用；只登记目录名称，不授予、不放行。

## 影响

[ADR-0041](0041-lan-http.md) 补充了浏览器访问规则。局域网 HTTP 入口不提供外部令牌管理或 Bearer 认证。

- S2-1b 只消费上述 REST/DTO 实现 TokenManagement 页面；S2-1c 实现 device flow 时必须复用 Browser + CSRF confirm 门控，不得让 Bearer 确认。
- 后续会话/CLI 票复用这里的 Bearer context、scope 注册点和错误语义，不新增第二套认证或查询栈。新增业务入口必须显式登记 scope；Bot、文件、委派在各自 spec 实现前仍不可调用。
- 本票不替换浏览器登录、不实现 device code、CLI profile、Web 页面或自动恢复/重发逻辑。`One-way door` 的 schema 与权限模型变更需要维护者审批合并及独立安全验证。
