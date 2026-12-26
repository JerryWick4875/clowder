# ADR-0027：Bot schema 与 owner scope

- 状态：accepted
- 日期：2026-12-21

## 背景

用户需要保存经过在线目标校验的默认运行目标和模型配置。Bot 是单账号 owner-only 资源，Server SQLite 是配置事实源。S4-1a 是 Bot schema 的唯一 owner，后续票只消费本票定义的字段。旧 v6 数据库不能静默获得不完整的 Bot 表。

## 决策

### 数据与生命周期字段

v6 严格 schema 创建 `bots` 表，包含稳定 `id`、`account_id`、`name`、目标字段、`connection_generation`、模型字段、`prompt`、`status`、`version`、`deleted_at` 与时间字段。`prompt` 默认空字符串，`status` 初始为 `enabled`，允许值为 `enabled`、`disabled`、`deleted`，`version` 初始为 1 且必须为正数，`deleted_at` 初始为 null。`connection_generation` 必须为正数并使用显式整数转换。

`idx_bots_account_name` 是 `(account_id, name)` 的全量唯一索引，软删除后仍占用名称。Bot ID 永不复用，历史记录保留。编辑、禁用、删除接口由 #89 交付。session 关联、snapshot、会话列表、choice 和首次直聊由 #137 交付。

名称按 SQLite `BINARY` 精确匹配，长度为 1–128 个字符，拒绝首尾空白和控制字符。唯一性只在 owner 内生效，其他 owner 可以使用同名。

### 访问与创建

浏览器请求要求登录 owner。外部 Bearer 请求必须有 `bot` Capability Scope，且有效权限与 owner 当前能力求交集。缺 scope 返回 `403 forbidden`，Bearer 与 Cookie 同时出现返回 `401 bearer_cookie_conflict`。所有 Bot 读写都按 `account_id` 过滤。

创建前复用既有 target check 校验栈，验证环境 owner、active 状态、当前连接代次、实例、目录、规范目录、模型、variant 和能力。`variants` 为空时只接受字面量 `default`，非空时必须命中目录中的 variant。校验失败不写入 Bot。创建落库在 `IMMEDIATE` 事务中再次复核 Bearer 撤销、过期、owner 能力和环境 active/owner，唯一冲突返回 `409 name_taken`。

### 生命周期与软删除

- 编辑由 `PATCH /api/bots/{id}` 全量提交配置并携带 `expected_version`；省略 `prompt` 等同发送空字符串并清空原值，后续 Web 客户端必须始终回传 `prompt`。`enabled` 与 `disabled` Bot 均可编辑，编辑保持原生命周期状态（不改变 `status`），成功后 `version = version + 1` 并更新 `updated_at`。在线 target check 与写事务分开：事务内再次复核 Bearer 撤销/过期、owner 当前 `bot` 能力、owner、版本、未删除状态（`enabled` 或 `disabled`）、环境 active 归属和 owner 内名称唯一。版本不匹配返回 `409 bot_version_conflict` 且不覆盖较新配置；已删除返回 `409 bot_deleted`；禁用 Bot 编辑后仍保持 `disabled`，仍不可提交新会话。目标离线、撤销、代次漂移、模型/能力失败或未授权时整笔不落库，原配置和版本不变。
- `POST /api/bots/{id}/disable` 与 `/enable` 携带 `expected_version`，在同一 `IMMEDIATE` 事务中复核权限、owner、版本和未删除状态后迁移 `enabled`/`disabled` 并递增版本；目标状态已达成且版本一致时为幂等 no-op。禁用后所有新提交（`new_session`、`recent_session`、仅 `session_id` 续聊）返回 `409 bot_disabled` 且 `state: "failed"`，但不改动已 `accepted` 轮次或历史 session；启用恢复后历史 snapshot 仍不漂移。
- `DELETE /api/bots/{id}` 携带 `expected_version`，只写 `status = 'deleted'`、`deleted_at` 并递增版本，不物理删除行、不级联删除 session/request。Bot ID 永不复用；`idx_bots_account_name` 覆盖全量行，软删除后的名称继续占用且不可复用（同 owner 新建同名 `409 name_taken`），其他 owner 仍可用同名。已删除 Bot 对 owner 保持只读可见（列表、单条、Bot 会话列表与历史会话可读，DTO 暴露 `status: "deleted"` 与 `deleted_at`），但编辑/禁用/启用/再次删除均返回 `409 bot_deleted`；删除后新提交返回 `409 bot_deleted` 且 `state: "failed"`。跨 owner 或未知 Bot 一律 `404 not_found`。
- 生命周期接口沿用既有错误码，不新增第二套错误名：`409 bot_version_conflict`、`409 bot_disabled`、`409 bot_deleted`、`409 name_taken`、`404 not_found`、`403 forbidden`、`401 unauthenticated`、`400 invalid_bot`、`422 invalid_name`/`invalid_prompt` 及 target check 既有错误映射。禁用和软删除只影响新提交与生命周期变更，既有 `accepted` 轮次和历史读取不受影响。

### Bot 会话提交时的目标复核（#240）

快照中的连接代次记录会话创建时的连接。Bot 新建会话仍拒绝指定目标或代次。新建按已保存的 Bot 配置，续聊按原会话和快照，均通过稳定的环境 ID 找到配对账号。只有 Bot 入口省略代次时，Server 才为新请求取当前在线代次。显式续聊代次必须与在线代次一致。即使重启后代次数值相同，每个新请求也要重新检查原实例、目录、规范目录、模型与思考强度。无法核对时停止提交，用户需重新确认目标。

在线探测结束后，在同一连接代次门内以 `IMMEDIATE` 事务复核授权、控制权、配对身份与启用状态。新建另核对 Bot 版本并在快照记录本次代次。续聊核对原快照，保留创建时的配置与代次。提交后失联沿用不确定状态。同一请求的幂等返回与用户主动重试仍走原有核对流程，不自动重发。

### 职责说明的来源和兼容窗口（#238）

Server 只在执行新的轮次时下发职责说明。新建使用已核对版本并在同一事务保存的快照，最近会话和指定会话均使用原快照。职责说明最多 4096 个 UTF-8 字节，禁止 NUL。它作为普通上下文随 `ChatSubmit.bot_prompt` 传递，不能授予任何权限。用户原文始终独立保存在 `text`，上限仍为 6000 字节。浏览器和外部调用方不能在会话请求里指定 `bot_prompt`。职责原文不进入事件、诊断或普通日志。

非空职责需要两个条件同时成立。当前连接按 [ADR-0028](0028-chat-references-wire-and-schema.md) 的 Upgrade 头声明 `bot_prompt`，本次成功的 `check_directory` 独立返回 `supports_bot_prompt: true`。实例列表只供展示，不能代替已授权的目录检查。两处缺省均为不支持，换代后重新核对。连接已知不支持时不探测。缺少支持时返回 `422 capability_unsupported`，不创建会话、不下发执行帧。未接入的适配器默认拒绝，不改变 [ADR-0030](0030-delegation-target-handle.md) 的八项能力。

新建和续聊在探测结束后按 [ADR-0026](0026-cli-chat-submit-idempotency.md) 复核并发提交。先查账号内的 `Idempotency-Key`，再查 `request_id`。探测成功时在写事务内判重，只有未命中才验证用于新写入的 Bot 版本和生命周期。探测失败或换代时也在事务内查重。命中后须复核有效权限、会话控制权和请求内容，复用已有结果，不重复派发。未命中时保留本次错误。

用户显式重试不确定请求时仍按原绑定复核，非空职责在领取重试前重新检查目录，事务内复核授权、生命周期和快照。探测成功也只能领取探测前的同一次尝试，事务中复核原文、规范化引用和目标绑定。探测失败时同样复核权限和控制权，再核对当前状态。如果其他提交已改变尝试 ID 或状态，返回当前结果，不再领取。原尝试未变时，快照损坏、能力缺失或目标变化均保留 `uncertain`，不将可能已执行的轮次改成失败。

协议版本和数据库版本保持不变。先升级 Daemon，再升级 Server。旧 Server 不会下发职责说明，升级完成前仅使用空职责。新 Server 遇旧 Daemon 时拒绝非空职责。回退前停用非空职责提交，空职责和普通直聊省略新增字段。

### Schema 兼容

`bots` 表、列、外键和全部索引纳入 v6 严格校验。`idx_bots_account_name` 必须唯一且非 partial，`idx_bots_account` 必须非唯一且非 partial，禁止表达式、多余或 partial 索引。缺表、缺列或索引不匹配的旧库拒绝启动，检查使用只读连接并保持文件字节不变。当前没有迁移路径，需备份后以匹配版本重新初始化数据库。

`chat_sessions` 同时保存可空的 `bot_id` 外键和 `bot_snapshot` 文本，并通过表级约束拒绝只有一半关联的行。`idx_chat_sessions_bot(account_id, bot_id, updated_at)` 支持 owner 过滤列表。新建 Bot 会话先复核默认目标，再在 `start_chat_request` 的同一事务中写入关联与 snapshot。事务内要求 snapshot 完整、Bot owner/status/version 与环境 owner/active 一致。snapshot 固化 Bot 版本、目标、代次、模型和 prompt。续聊只使用 snapshot，不重新读取 Bot 配置，但仍在事务内复核 Bot 未删除且 enabled。缺少任一列、索引或约束的旧 v6 数据库按严格校验拒绝启动且字节不变。

会话读取权限仍沿用 `read_targets`。没有 `bot` scope 的 Bearer 可以读取自己有权读取的会话元数据，但响应会省略 `bot_id` 与 `bot_snapshot`，避免泄露 Bot prompt 和默认配置。Bot 会话提交则必须同时拥有 `write_sessions` 与 `bot` 的有效 scope，并在幂等、重传、恢复和重试事务内复核。

## 备选方案

- 让后续票补列。会使唯一 schema owner 失效，并在启用/删除路径上线前暴露不完整结构，拒绝。
- 使用全局名称唯一。无法满足 owner 隔离下的同名 Bot，拒绝。
- 只在 HTTP 入口校验 Bearer 和环境。在线探测期间会产生撤销与环境状态 TOCTOU，拒绝。
- 为 Bot 复制一套 target 校验。错误码和能力缓存会与既有 target check 漂移，拒绝。

## 影响

新增 `bot` scope 和 owner-scoped Bot REST DTO。创建响应返回 `id`、目标、模型、`prompt`、`status`、`version` 和 `deleted_at`。新增表与严格索引校验提高旧库启动门槛，必须使用 v6 完整 schema。目标探测仍需要在线 Daemon，离线、撤销、过期代次和不可用模型均在写入前失败。日志只记录脱敏错误类别和不透明标识，不记录 token、目录或上游原文。
