# Clowder CLI

CLI 通过 HTTPS device flow 绑定本地 profile，再用独立的只读命令查询已授权的目标与会话。device flow 启动后，在同一 Server 的 `/device/confirm` 页面登录，输入 CLI 显示的 `user_code`，CLI 轮询成功后把 token 原子写入本地 profile。

```bash
cargo run --locked -p clowder-cli -- device login --server https://clowder.example --profile work --profile-file ~/.config/clowder/profiles.json --ca-cert ./ca.pem
cargo run --locked -p clowder-cli -- query environments --profile work --ca-cert ./ca.pem
cargo run --locked -p clowder-cli -- query schedulability --profile work --environment ENV_ID
cargo run --locked -p clowder-cli -- query instances --profile work --environment ENV_ID
cargo run --locked -p clowder-cli -- query target-check --profile work --environment ENV_ID --instance INSTANCE_ID --directory /workspace/project --generation 7
cargo run --locked -p clowder-cli -- query sessions --profile work
cargo run --locked -p clowder-cli -- query session --profile work --session SESSION_ID
cargo run --locked -p clowder-cli -- query session-events --profile work --session SESSION_ID --after-seq 0 --limit 50
cargo run --locked -p clowder-cli -- chat submit --profile work --environment ENV_ID --instance INSTANCE_ID --directory /workspace/project --canonical-directory /workspace/project --generation 7 --provider litellm --model glm--glm-5.4 --text 'hello' --key turn-1
cargo run --locked -p clowder-cli -- chat continue --profile work --session SESSION_ID --generation 7 --text 'continue' --key turn-2
cargo run --locked -p clowder-cli -- query request-state --profile work --request REQUEST_ID
```

## profile 与 HTTPS

profile 默认在 `~/.config/clowder/profiles.json`，也可用 `CLOWDER_PROFILE_FILE` 或 `--profile-file` 指定。文件原子更新、父目录使用 0700、拒绝符号链接并保持 0600。profile 和命令行的 `--ca-cert` 都必须指向可信 CA PEM，query 的 `--ca-cert` 可覆盖 profile 配置。HTTP 客户端禁止重定向，连接超时 5 秒，请求超时 15 秒。

token 只从 profile 读取并放在 HTTPS `Authorization: Bearer` 请求头，不出现在 URL、命令历史、localStorage、日志或命令输出；查询输出在打印前还会把响应中意外出现的 Server 签发 token（`clw_token_` 前缀且长度不少于 16）替换为 `[REDACTED]`，过短或非该前缀的值不替换，以免破坏稳定错误码。CLI 不提示输入 token，也不接受 token 命令行参数。

## 只读查询

所有查询都使用已授权 owner 的 profile；会话列表、会话详情与事件读取复用 `read_targets` scope。查询命令不提交消息、不回复交互、不停止任务、不创建或撤销 token，也不修改本地 profile。

| 命令 | 必填参数 | 对应只读接口与结果 |
|---|---|---|
| `query environments` | 无 | `GET /api/environments`：当前账号已授权的环境目录 |
| `query schedulability` | `--environment` | `GET /api/environments/{id}/schedulability`：在线可调度状态 |
| `query instances` | `--environment` | `GET /api/environments/{id}/instances`：该环境的已授权实例目录 |
| `query target-check` | `--environment`、`--instance`、`--directory`、`--generation` | `POST /api/environments/{id}/target/check`：由 Server 与 Daemon 校验目标目录，并返回规范目录 `canonical_directory` 和该实例实际可用的 `models` |
| `query sessions` | 无 | `GET /api/sessions`：当前账号的会话列表 |
| `query session` | `--session` | `GET /api/sessions/{id}`：会话详情、请求、交互与最近事件 |
| `query session-events` | `--session` | `GET /api/sessions/{id}/events`：按游标分页读取事件；可选 `--after-seq`（非负整数）、`--before-seq`（正整数，与 `--after-seq` 互斥）、`--limit`（1–500） |

`target-check` 是只读校验入口：它只在 `read_targets` scope 下触发 Daemon 校验允许目录并查询模型，不写数据库、不创建会话。CLI 不提供任意目录浏览或文件列举命令，也不在本地读取或枚举 `--directory`；目录是否已知、是否在实例允许范围内只由 Server 与 Daemon 判定，被拒绝时返回 `invalid_directory`。模型列表随 `target-check` 返回，没有独立的模型或目录浏览命令。

## JSON 与退出码

每次查询调用只在标准输出打印一行机器可读 JSON，不向标准错误写日志。查询成功时原样输出 Server 的 JSON 响应（解析后按稳定键序重新序列化）；失败时输出 `{"error":"<稳定错误码>"}` 或 Server 的结构化错误 JSON。重复执行同一请求得到相同 JSON 字节和相同退出码。

| 退出码 | 含义 | 典型场景 |
|---|---|---|
| `0` | 成功 | 查询返回 2xx JSON |
| `2` | 参数或本地安全校验失败 | 缺少或重复参数、未知查询（包括任何目录浏览命令）、非法环境/实例/会话标识、空白或超长目录、非法游标或 `--limit`、非正 `--generation` |
| `3` | 网络或 TLS 错误 | 连接失败、超时、证书不受信任、`--ca-cert` 不可读或无效、`client_init_failed` |
| `4` | profile 或认证错误 | profile 不存在、权限不是 0600、符号链接或路径不安全、token 格式无效、Server 返回 `401 unauthenticated`（含过期或已撤销 token） |
| `5` | device flow 或服务端请求失败 | 参数通过本地校验但 Server/Daemon 拒绝（如 `invalid_directory`、`forbidden`、`not_found`）、5xx、非 JSON 响应、429 限流 |

过期或已撤销 token 的查询返回 `{"error":"unauthenticated"}`、退出码 `4`，不会自动刷新 token、重试写操作或修改 profile。

## chat submit、续聊与恢复

`chat submit` 和 `chat continue` 每次只发送一个 HTTPS POST。`--key` 是 owner-scoped client idempotency key，重复 key 和相同参数返回原 request，参数 fingerprint 改变返回 `idempotency_conflict`。Server 的作用域是 owner，profile 不会自动形成服务端命名空间。不同 profile 使用手写 key 时请自行加入 profile 前缀。网络断线不会自动重发。使用 `query request-state` 读取权威状态，使用 `query session-events --after-seq CURSOR` 按游标恢复事件，不会重复已经确认的事件。
