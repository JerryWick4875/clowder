# ADR-0025：CLI device flow 与 profile

- 状态：accepted
- 日期：2026-12-20

## 背景

CLI 需要在不复制浏览器 Cookie 的情况下绑定到 owner。绑定过程会短暂产生可兑换的 device code 和一次性 Bearer secret，因此必须有明确的单胜状态机、浏览器登录与 CSRF 边界、HTTPS 信任边界和安全 profile 落盘规则。当前 Server 使用 schema v6 无迁移策略，旧库必须原样拒绝。

## 决策

CLI 通过 HTTPS `POST /api/device/flow` 创建 300 秒有效的一次性 device code。响应同时给出独立生成的易读 `user_code`。浏览器登录后先用 `GET /api/device/flow?user_code=...` 查看 client name、请求 scope 和有效期，再通过同源 Origin、Cookie 和 `X-CSRF-Token` 调用 `POST /api/device/flow/confirm`。确认请求只接收 `user_code`。Bearer token、Daemon 凭据和未登录请求不能确认。

确认和轮询在 Server 的 device-flow gate 下串行化。确认会在数据库提交前登记 secret，数据库失败时清理登记。secret 只存在当前 `AppState`，有 300 秒 TTL、1000 条容量上限和惰性清理。重启时未领取的 approved 记录被标为 expired，关联 token 被撤销，因此重启不会凭空恢复 secret。轮询只允许 approved 且未过期记录兑换一次，随后状态为 consumed。

四个入口的限流契约固定为：create 每来源 IP 30 次/60 秒，poll 每来源 IP 120 次/60 秒，cancel 每来源 IP 30 次/60 秒，confirm 复用 token 创建限流 16 次/60 秒/owner。未过期待确认码最多 1000 条，创建时惰性清理。超过限额返回 `429 {"error":"too_many_attempts"}` 和窗口剩余秒数 `Retry-After`（1–60）。过期、取消、拒绝、重放和未知码分别返回结构化的 `device_code_expired`、`device_code_unavailable`、终态状态、`device_code_not_found`，不签发新 token。

数据库继续使用无迁移 schema v6。`device_codes` 表、status CHECK、唯一 user code 和过期索引属于 v6 的完整结构校验。已有旧 v6 数据库若缺少该表或约束会被拒绝且文件不修改，不存在旁路迁移。

CLI profile 是 JSON 文件，默认位于 `~/.config/clowder/profiles.json`，可由 `CLOWDER_PROFILE_FILE` 或 `--profile-file` 指定。文件和父目录必须是安全的常规路径，profile 文件精确为 Unix `0600`，父目录为 `0700`，拒绝符号链接，写入使用随机临时名、同步和原子 rename，所有失败路径清理临时文件。profile 只保存 HTTPS origin、Bearer secret 和可选 CA 文件。Bearer secret 只放在 Authorization 请求头，不出现在 URL、命令历史、浏览器存储、JSON 日志或 Debug 输出。

CLI 退出码固定为 `0` 成功、`2` 参数或本地安全校验失败、`3` 网络或 TLS 失败、`4` profile 或认证失败、`5` device flow 或服务端请求失败。查询输出始终为机器可读 JSON。HTTP 客户端拒绝重定向，连接超时 5 秒，请求超时 15 秒，且只接受无 userinfo、无 path/query/fragment 的 HTTPS origin。

## 备选方案

- 让确认页接收 URL 中的 device code。未采用，因为 device code 是轮询秘密，不能进入浏览器历史或地址栏。
- 将待领取 secret 写入 SQLite。未采用，因为数据库只保存摘要，secret 生命周期必须短且重启后不可恢复。
- 重启后继续允许 approved 记录轮询。未采用，因为 secret 只在进程内，继续轮询会产生无法兑换或误发 token 的歧义。

## 影响

[ADR-0041](0041-lan-http.md) 补充了浏览器访问规则。局域网 HTTP 入口不接受 CLI 设备授权，包括浏览器确认。

Server v6 校验增加 device_codes status CHECK 校验，启动会清理未领取的 approved 记录。Web 需要独立 `/device/confirm` 路由并复用现有登录/CSRF。CLI profile 旧权限或 HTTP origin 会被拒绝，用户需修正文件权限或使用可信 CA。本决策收录为 ADR-0025。

## 验证

Server 集成测试覆盖 pending、确认、轮询一次性消费、过期、取消、并发确认、CSRF、Bearer 隔离和错误映射。CLI 测试覆盖 profile 权限、HTTPS、符号链接和原子写。Web 测试覆盖独立路由、详情展示、确认/拒绝终态、错误态和不写入 URL/localStorage。V01 与后续真实命令输出记录在本票 `report-3.md` 和 `evidence-3/`。
