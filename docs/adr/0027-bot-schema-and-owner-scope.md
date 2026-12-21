# ADR-0027：Bot schema 与 owner scope

- 状态：accepted
- 日期：2026-12-21

## 背景

用户需要保存经过在线目标校验的默认运行目标和模型配置。Bot 是单账号 owner-only 资源，Server SQLite 是配置事实源。S4-1a 是 Bot schema 的唯一 owner，后续票只消费本票定义的字段。旧 v6 数据库不能静默获得不完整的 Bot 表。

## 决策

### 数据与生命周期字段

v6 严格 schema 创建 `bots` 表，包含稳定 `id`、`account_id`、`name`、目标字段、`connection_generation`、模型字段、`prompt`、`status`、`version`、`deleted_at` 与时间字段。`prompt` 默认空字符串，`status` 初始为 `enabled`，允许值为 `enabled`、`disabled`、`deleted`，`version` 初始为 1 且必须为正数，`deleted_at` 初始为 null。`connection_generation` 必须为正数并使用显式整数转换。

`idx_bots_account_name` 是 `(account_id, name)` 的全量唯一索引，软删除后仍占用名称。Bot ID 永不复用，历史记录保留。编辑、禁用、删除接口由 #89 交付，本票不实现。session 关联、snapshot、会话列表、choice 和首次直聊由 #137 交付，本票不实现。

名称按 SQLite `BINARY` 精确匹配，长度为 1–128 个字符，拒绝首尾空白和控制字符。唯一性只在 owner 内生效，其他 owner 可以使用同名。

### 访问与创建

浏览器请求要求登录 owner。外部 Bearer 请求必须有 `bot` Capability Scope，且有效权限与 owner 当前能力求交集。缺 scope 返回 `403 forbidden`，Bearer 与 Cookie 同时出现返回 `401 bearer_cookie_conflict`。所有 Bot 读写都按 `account_id` 过滤。

创建前复用既有 target check 校验栈，验证环境 owner、active 状态、当前连接代次、实例、目录、规范目录、模型、variant 和能力。`variants` 为空时只接受字面量 `default`，非空时必须命中目录中的 variant。校验失败不写入 Bot。创建落库在 `IMMEDIATE` 事务中再次复核 Bearer 撤销、过期、owner 能力和环境 active/owner，唯一冲突返回 `409 name_taken`。

### Schema 兼容

`bots` 表、列、外键和全部索引纳入 v6 严格校验。`idx_bots_account_name` 必须唯一且非 partial，`idx_bots_account` 必须非唯一且非 partial，禁止表达式、多余或 partial 索引。缺表、缺列或索引不匹配的旧库拒绝启动，检查使用只读连接并保持文件字节不变。当前没有迁移路径，需备份后以匹配版本重新初始化数据库。

## 备选方案

- 让后续票补列。会使唯一 schema owner 失效，并在启用/删除路径上线前暴露不完整结构，拒绝。
- 使用全局名称唯一。无法满足 owner 隔离下的同名 Bot，拒绝。
- 只在 HTTP 入口校验 Bearer 和环境。在线探测期间会产生撤销与环境状态 TOCTOU，拒绝。
- 为 Bot 复制一套 target 校验。错误码和能力缓存会与既有 target check 漂移，拒绝。

## 影响

新增 `bot` scope 和 owner-scoped Bot REST DTO。创建响应返回 `id`、目标、模型、`prompt`、`status`、`version` 和 `deleted_at`。新增表与严格索引校验提高旧库启动门槛，必须使用 v6 完整 schema。目标探测仍需要在线 Daemon，离线、撤销、过期代次和不可用模型均在写入前失败。日志只记录脱敏错误类别和不透明标识，不记录 token、目录或上游原文。
