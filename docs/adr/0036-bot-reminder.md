# ADR-0036: 在 Server 保存单个 Bot 的每日 UTC 提醒

- 状态：proposed
- 日期：2026-12-28

## 背景

用户要在不同设备查看同一提醒。修改时间或恢复提醒后，需要区分新计划与此前已经错过的到期点。按 [ADR-0004](0004-sqlite.md)，Server 的 SQLite 保存跨端共享的设置。

## 决策

- v10 增加严格表 `bot_reminders`。主键 `bot_id` 引用 [ADR-0027](0027-bot-schema-and-owner-scope.md) 中全局唯一且不复用的 Bot，归属以 `bots.account_id` 为准。其余字段只有 UTC 当天的分钟数 `minute_utc`（0–1439）、`enabled`、最近一次更改提醒时的 Bot 版本 `revision` 和该修订的生效时间 `effective_at`（Server Unix 秒）。读取不建行。其他 Bot 编辑保留该修订和生效时间。
- 登录浏览器同源带 CSRF 向 `POST /api/bots/{id}/reminder` 提交 `{hour, minute, enabled, expected_version}`。小时、分钟分别是 0–23、0–59 的整数。单次 `IMMEDIATE` 事务按账号与 Bot 核对未删除状态和预期版本，再保存并递增 Bot 版本。版本相同且内容未变时原样返回。跨账号或未知返回 404，已删除或旧版本返回 409。禁用的 Bot 仍可编辑计划。
- 浏览器的 Bot 响应增加 `reminder`，未设置为 null，旧 Server 缺少该字段时 Web 隐藏入口。已设置时返回小时、分钟、启停状态和 `next_at`。读取时按服务端 UTC 计算严格晚于当前时间及生效时间的下一个到期点，暂停或 Bot 未启用时为 null。提醒不接收任务正文，不创建会话或请求，不访问 Daemon。
- 延续 [ADR-0035](0035-session-organization.md) 的 Linux 冷备升级边界。仅 `migrate-db` 可在私有副本按原版本核对完整结构、完整性和外键。v8 先补空的会话整理表，v9 保留已有整理记录，两者均在同一事务内增加空提醒表并校验 v10，成功后发布到全新目录。`init`、`serve`、`check-db` 只接受当前 v10，旧库保持原样。

### 工作台到期提醒（#447）

[浏览器活动摘要](0032-session-activity.md)在同一读取事务中按账号取提醒，顶层可附加 `due_reminders`，每项为 `{bot_id, name, environment_id, status, revision, due_at}`。每个 Bot 只取本修订生效后、截至 Server 当前 UTC 时间最近的一次。以 Bot、提醒修订和到期点区分。已删除的 Bot 和已暂停的计划不展示，禁用的 Bot 可解释原因。无到期项时省略该字段。旧 Web 忽略新字段，新 Web 遇旧 Server 按空列表处理。沿用活动摘要刷新，不影响会话、待办计数与系统通知，也不保存到期记录。

用户选择在线可用的提醒时，工作台沿用新会话的离开确认和 Bot 选择，直到手动发送才按原流程创建会话。

## 备选方案

复用 Bot 更新时间会让改名遮住已到期的提醒。持久化每次到期记录会引入清理和判重负担。直接改写旧库会破坏原版本的回退点。

## 影响

协议仍为 1，Daemon 聊天库仍为 v4。先部署 Server 再更新 Web。升级前保留原安装、两侧原数据与同批独立冷备。失败或中断时隔离本次输出，另选新目录重试。回退时停止写入并隔离新增数据，用原安装和同批冷备恢复到新目录。回退会丢失切换后的修改。禁止原地降级或同时启动相同身份。详见[冷备操作](../self-hosting.md#从-server-v8-或-v9-冷备生成-v10-副本)。
