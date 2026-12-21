# Clowder CLI

CLI 通过 HTTPS device flow 绑定本地 profile，再用独立的只读命令查询已授权的目标、会话与恢复状态。device flow 启动后，在同一 Server 的 `/device/confirm` 页面登录，输入 CLI 显示的 `user_code`，CLI 轮询成功后把 token 原子写入本地 profile。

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
cargo run --locked -p clowder-cli -- recovery --profile work --request REQUEST_ID
cargo run --locked -p clowder-cli -- interaction list --profile work --session SESSION_ID
cargo run --locked -p clowder-cli -- interaction reply --profile work --session SESSION_ID --interaction permission:per_race --decision once
cargo run --locked -p clowder-cli -- interaction reply --profile work --session SESSION_ID --interaction question:frm_race --decision reply --answer-json '{"color":"blue"}'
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

`chat submit` 和 `chat continue` 每次只发送一个 HTTPS POST。`--key` 是 owner-scoped client idempotency key，重复 key 和相同参数返回原 request，参数 fingerprint 改变返回 `idempotency_conflict`。Server 的作用域是 owner，profile 不会自动形成服务端命名空间。不同 profile 使用手写 key 时请自行加入 profile 前缀。网络断线不会自动重发。使用 `query request-state` 读取权威状态（恢复场景见下节「恢复查询」），使用 `query session-events --after-seq CURSOR` 按游标恢复事件，不会重复已经确认的事件。

## 恢复查询

`recovery` 用于 `chat submit`/`chat continue` 结果不确定、Daemon 离线或重连代次变化、Server 重启以及 `needs_verification` 等场景。它通过同一个只读 `GET /api/requests/{id}` 权威接口和同一份 query 执行实现读取已有 request，只校验并投影 Server 返回的字段，不新增查询栈，也不派生第二套请求状态。

```bash
cargo run --locked -p clowder-cli -- recovery --profile work --request REQUEST_ID
```

`--request` 必填，标识校验与 `query request-state` 一致。缺少 `--profile` 返回 `{"error":"missing_profile"}`，缺少 `--request` 返回 `{"error":"missing_request"}`，非法 request 标识返回 `{"error":"invalid_request"}`，额外位置参数、未知或重复参数返回 `{"error":"invalid_arguments"}`，均退出码 `2`。每次调用最多发出一个只读 `GET /api/requests/{request}`，不发送 POST，不批准交互、不回复、不停止任务、不重发请求、不切换账号、不扩大 scope，也不修改本地 profile。

成功时输出一行稳定 JSON，字段与 Server 权威状态一一对应：

| 字段 | 含义 |
|---|---|
| `request` | Server 权威 request 对象；`state` 保留 `submitting`/`accepted`/`failed`/`uncertain`，Server 重启收敛时 `error` 为 `server_restarted` |
| `session_id`、`environment_id` | 该 request 所属的会话与运行环境 |
| `connection_generation` | 当前活跃 Daemon 连接代次；离线或没有活跃连接时为 `null`，重连后由 Server 返回新的权威代次，CLI 不据此写操作 |
| `needs_verification`、`verification_reason` | Server 记录的待核对标记与原因；CLI 只报告，不自动批准或伪造成功 |
| `continuation_available`、`continuation_unavailable_reason` | 是否允许续聊及不可续聊原因；为 `false` 时 CLI 不自动续聊或换账号，需调用者按权威状态处理 |

`recovery` 的成功读取即使遇到 `request.state` 为 `uncertain`、`connection_generation` 为 `null`（离线）、代次变化或 `needs_verification`/`continuation_available: false` 也返回退出码 `0`，因为调用本身是成功的只读查询。查询失败沿用同一退出码表：网络或 TLS 失败返回 `3`（`{"error":"network"}` 或 `{"error":"client_init_failed"}`），profile 或 token 认证失败返回 `4`（过期或已撤销 token 返回 `{"error":"unauthenticated"}`），Server 拒绝、非 JSON 或响应字段缺失/类型错误返回 `5`（如 `{"error":"not_found"}`、`{"error":"invalid_response"}`）。重复执行同一请求得到相同 JSON 字节和相同退出码，token 脱敏与不落 URL/日志的规则与其它只读查询一致。

## 交互列表与回复

`interaction` 复用 Server 既有会话详情与交互回复 REST，不新增查询栈或第二套交互状态。`interaction list` 使用 `read_targets` scope，只读 `GET /api/sessions/{id}`；`interaction reply` 使用 `control_interactions` scope，只发送一次 `POST /api/sessions/{id}/interactions/{interaction_id}/reply`，由 Server 在 `pending → claimed` 条件更新中完成单胜仲裁，CLI 不自动重试、不自行判定赢家，也不根据 `202` 推断最终结果。

```bash
cargo run --locked -p clowder-cli -- interaction list --profile work --session SESSION_ID
cargo run --locked -p clowder-cli -- interaction reply --profile work --session SESSION_ID --interaction permission:per_race --decision once
cargo run --locked -p clowder-cli -- interaction reply --profile work --session SESSION_ID --interaction permission:per_race --decision reject --message 'no thanks'
cargo run --locked -p clowder-cli -- interaction reply --profile work --session SESSION_ID --interaction question:frm_race --decision reply --answer-json '{"color":"blue"}'
cargo run --locked -p clowder-cli -- interaction reply --profile work --session SESSION_ID --interaction question:frm_race --decision cancel
```

`interaction list` 只投影权威会话详情中的 `session_id`、`pending_interaction_count`（含 `pending`/`claimed`/`uncertain`）、`interactions`（每项保留 `interaction_id`、`state`、`decision`、`answer_summary`、`outcome`、`spec` 等 Server 字段）与 `target_capabilities`，未知字段不输出，响应缺少或类型错误字段返回 `{"error":"invalid_response"}`、退出码 `5`。

`interaction reply` 必填 `--session`、`--interaction`、`--decision`（`once`/`reject`/`reply`/`cancel`）；`--answer-json` 为提问回答的 JSON 对象（值只能是字符串或字符串数组），`--message` 只随 `reject`/`cancel` 等允许的 Server 规则传递。缺少 `--profile`、`--session`、`--interaction` 或 `--decision` 分别返回 `missing_profile`/`missing_session`/`missing_interaction`/`missing_decision`；非法标识、未知或重复参数、非法决定、非法 `--answer-json` 或 `--message` 返回对应稳定错误码，均退出码 `2` 且不发请求。权限/提问种类、必填字段、选项、自定义回答与是否可取消仍由 Server 权威校验；Server 的 `409`（竞争输家、已认领、已结算、过期、旧代次或 `environment_offline`/`environment_revoked`/`environment_unavailable` 等环境类原因）和 `422`（`invalid_decision`、`invalid_answer`、`missing_required_answer`、`unsupported`、`not_cancellable` 等）原样输出结构化 JSON 并退出码 `5`，不会自动重发或改写决定。

回复成功时 Server 返回 `202 {"state":"claimed"}`，CLI 原样输出并退出码 `0`；这只表示已认领，最终状态以再次执行 `interaction list` 或 `query session` 读到的权威 `state`/`decision`/`outcome` 为准。只读 scope（例如只有 `read_targets`）的 token 回复交互得到 Server `403 {"error":"forbidden"}`、退出码 `5`；过期或已撤销 token 返回 `401 {"error":"unauthenticated"}`、退出码 `4`。回复网络中断只返回 `{"error":"network"}`、退出码 `3` 且不自动重试；退出码 `5` 且 `error` 为 `invalid_response` 时同样表示认领结果未知（例如响应头已到但响应体读取失败或不是 JSON）。这两种情况都应先执行 `interaction list` 刷新权威状态再决定是否重试。token 仍只放 `Authorization` 请求头，输出前递归脱敏响应中意外出现的 `clw_token_` secret，profile 不会被修改。
