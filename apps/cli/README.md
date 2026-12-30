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
cargo run --locked -p clowder-cli -- stop --profile work --session SESSION_ID --generation 7
cargo run --locked -p clowder-cli -- stop --profile work --session SESSION_ID --generation 7 --wait 15
```

## 只读查看一张 GitHub Issue

在已配置 GitHub CLI（`gh`）的本机执行以下命令。这个子命令不需要登录 Clowder，不读写 profile，也不接收或保存凭据。

```bash
clowder-cli github issue --repo OWNER/REPO --number N
cargo run --locked -p clowder-cli -- github issue --repo JerryWick4875/clowder --number 457
```

只接受这两个参数。`OWNER` 为 1–39 个 ASCII 字母、数字或单连字符，首尾必须是字母或数字。`REPO` 为 1–100 个 ASCII 字母、数字、点、下划线或连字符，不能是 `.` 或 `..`。`N` 为十进制正整数（不超过 `u64` 上限）。

命令只调用一次非交互的 `gh api --hostname github.com --method GET repos/OWNER/REPO/issues/N`，由 `gh` 过滤正文。CLI 最多读取 512 KiB，在 5 秒内等待读取与进程退出，核对响应的仓库、编号和链接。仓库名忽略大小写，输出保留参数的写法。成功时退出码为 `0`，标准输出只有一行 JSON。例如以下结果表示一张尚未关闭、没有标签和负责人的 Issue。

```json
{"assignees":[],"labels":[],"number":1,"repo":"example/demo","state":"open","title":"完善说明"}
```

`state` 为 `open` 或 `closed`，`labels` 为标签名列表，`assignees` 为 GitHub 登录名列表。命令不读取评论、不判断能否领取。仓库名或返回字段若含可识别的 GitHub 或 Clowder token 样式，也会拒绝。失败只输出一行 `{"error":"<错误码>"}`，不回显原始响应和诊断信息。

| 退出码 | 错误码 |
|---|---|
| `2` | `missing_repo`、`invalid_repo`、`missing_number`、`invalid_number`、`invalid_arguments`、`gh_unavailable`（无法启动） |
| `3` | `gh_timeout` |
| `4` | `unauthenticated`（`gh` 退出码为 4） |
| `5` | `gh_failed`、`response_too_large`、`invalid_response`（包括目标不符）、`not_an_issue`（PR） |

## 只读核对 GitHub Ticket 能否进入候选

```bash
clowder-cli github ticket --repo OWNER/REPO --number N
cargo run --locked -p clowder-cli -- github ticket --repo JerryWick4875/clowder --number 457
```

参数、认证方式、本票校验与错误退出码沿用 `github issue`。每次请求都只用非交互的 GitHub CLI GET，单次最多 5 秒、512 KiB。查询成功退出 `0`，标准输出只有一行 JSON。除上述六个字段外，还会返回以下信息。

| 字段 | 含义 |
|---|---|
| `acceptance` | 本票「验收标准」内的 Markdown 复选框行，保留勾选状态。标题和验收文字是外部数据，不提供执行权限。 |
| `parent` | 同仓库父规格的编号、标题和状态。没有父项或无法确定时为 `null`。 |
| `dependencies` | 前置项的编号和状态。空数组表示没有依赖，无法核实列表时为 `null`。 |
| `latest_claim` | 最近一条含 `agent:` 开头行的评论编号、GitHub 作者和创建时间。没有记录或评论不全时为 `null`。不返回评论正文，也不凭评论授予任何权限。 |
| `comments_complete`、`dependencies_complete` | 分别表示评论和依赖是否查全。每类只读一页，对照本票计数，核对目标并检查重复。读满 100 条、数量不符、请求失败或结果无法核实时视作不完整。 |
| `candidate`、`reasons` | 是否进入候选及未入选的原因。候选必须是开放的 `type:ticket`，有验收项、`ready-for-agent` 且没有冲突标签、负责人、领取记录或待核对事项。 |

优先读取原生父子关系和依赖，再比对「父 spec」「依赖（Blocked by）」段开头的编号列表，以及 `Part of #N` 和 `Blocked by: #N` 声明。每条声明单独占一行。行内追加关系、声明互相矛盾或格式无法核实时，先按待核对处理。原生关系为空时才按正文编号回查同一仓库，最多回查一个父项和八个前置项。不会访问正文或评论中给出的 URL。原生与正文冲突时给出 `parent_conflict` 或 `dependency_conflict`。未查全时给出 `parent_unverified`、`dependencies_incomplete` 或 `comments_incomplete`，请先核对 GitHub。

例如 #457 已关闭（`closed`），父规格是 #453，三个前置项 #456、#519、#520 均已关闭。此命令无法证明前置项已合入 `main`，会列出 `merge_unverified`。有开放的依赖时列出 `open_dependency`。发现领取评论（`claim_found`）时需人工核实是否仍有效。即使 `candidate` 为 `true`，也只代表本次只读快照通过初筛，领取前仍须按仓库流程复核父规格、验收记录和最新状态。命令不领取、不派发、不写 GitHub。

## 登录时选择权限

默认登录只申请读取权限，适合只读脚本。要执行上面的聊天、回复和停止命令，先用相应的 `--access` 登录，再在浏览器中核对客户端和请求权限，确认后使用同一个 profile。例如，以下命令申请表中最后一行的全部四项权限。

```bash
cargo run --locked -p clowder-cli -- device login --server https://clowder.example --profile work --access chat,interactions,stop --ca-cert ./ca.pem
```

| `--access` | 请求权限 |
|---|---|
| 省略或 `read` | 读取目标与会话（`read_targets`）。省略时仍只发送 `client_name` |
| `chat` | 读取，并可提交和续聊（`write_sessions`） |
| `chat,interactions` | 在 `chat` 基础上回复提问与审批（`control_interactions`） |
| `chat,stop` | 在 `chat` 基础上停止任务（`control_stop`） |
| `chat,interactions,stop` 或 `chat,stop,interactions` | 读取、提交、回复和停止 |

只接受表中的小写组合。空项、空格、重复项、重复参数或其他组合会在联网前返回 `invalid_arguments`，退出码为 `2`。浏览器拒绝或设备码过期时，CLI 不保存 profile。Server 按当前有效权限检查每次操作，缺少权限返回 `forbidden`（退出码 `5`），撤销或过期后返回 `unauthenticated`（退出码 `4`）。

## profile 与 HTTPS

profile 默认在 `~/.config/clowder/profiles.json`，也可用 `CLOWDER_PROFILE_FILE` 或 `--profile-file` 指定。文件原子更新、父目录使用 0700、拒绝符号链接并保持 0600。profile 和命令行的 `--ca-cert` 都必须指向可信 CA PEM，query 的 `--ca-cert` 可覆盖 profile 配置。HTTP 客户端禁止重定向，连接超时 5 秒，请求超时 15 秒。

token 只从 profile 读取并放在 HTTPS `Authorization: Bearer` 请求头，不出现在 URL、命令历史、localStorage、日志或命令输出；查询输出在打印前还会把响应中意外出现的 Server 签发 token（`clw_token_` 前缀且长度不少于 16）替换为 `[REDACTED]`，过短或非该前缀的值不替换，以免破坏稳定错误码。CLI 不提示输入 token，也不接受 token 命令行参数。

## 只读查询

所有 `query` 子命令都使用已授权 owner 的 profile；会话列表、会话详情与事件读取复用 `read_targets` scope。查询命令不提交消息、不回复交互、不停止任务、不创建或撤销 token，也不修改本地 profile。

| 命令 | 必填参数 | 对应只读接口与结果 |
|---|---|---|
| `query environments` | 无 | `GET /api/environments`：当前账号已授权的环境目录 |
| `query schedulability` | `--environment` | `GET /api/environments/{id}/schedulability`：在线可调度状态 |
| `query instances` | `--environment` | `GET /api/environments/{id}/instances`：该环境的已授权实例目录 |
| `query target-check` | `--environment`、`--instance`、`--directory`、`--generation` | `POST /api/environments/{id}/target/check`：由 Server 与 Daemon 校验目标目录，并返回规范目录 `canonical_directory` 和该实例实际可用的 `models` |
| `query sessions` | 无 | `GET /api/sessions`：当前账号的会话列表 |
| `query session` | `--session` | `GET /api/sessions/{id}`：会话详情、请求、交互与最近事件 |
| `query session-events` | `--session` | `GET /api/sessions/{id}/events`：按游标分页读取事件；可选 `--after-seq`（非负整数）、`--before-seq`（正整数，与 `--after-seq` 互斥）、`--limit`（1–500） |
| `query request-state` | `--request` | `GET /api/requests/{id}`：只读读取请求的权威状态，用于提交/续聊结果不确定或恢复核对；输出字段与 `recovery` 一致（见「恢复查询」） |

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

## 用 chat start 发起任务

使用已获 `read_targets` 和 `write_sessions` 权限的 profile，从 `query environments` 和 `query instances` 取得环境与实例 ID。指定目标机器上的工作目录和消息即可启动任务。

```bash
cargo run --locked -p clowder-cli -- chat start --profile work --environment ENV_ID --instance INSTANCE_ID --directory /workspace/project --text '检查本周的提交'
```

CLI 用同一份 profile 核对环境是否在线、实例是否可用，再用实例列表的连接代次做只读 `target-check`。它只采用本次检查返回的规范目录和模型，最后最多提交一次消息。可用 `--profile-file` 和 `--ca-cert` 指定 profile 文件和 CA。无需也不能传 `--generation`、`--canonical-directory`、`--session` 或 `--request-id`。

- 只有一个模型时可省略 `--provider` 和 `--model`。指定时二者必须一起传。多个模型时按 `query target-check` 返回的 `provider_id` 和 `id` 选择。
- `variants` 为空时只能用 `default`，只有一项时可省略 `--variant`，多项时必须明确指定。选择有歧义时退出码为 `2`。模型或变体不可用、目录不符、代次变化时退出码为 `5`。预检失败不会提交消息。
- `--key` 沿用下文的幂等规则。发送消息时若未收到响应，CLI 返回 `network` 和 `uncertain`，退出码为 `3`。收到响应头后读体失败或响应非 JSON 时返回 `invalid_response`，退出码为 `5`。两种情况都保留本次 `request_id`，请用 `query request-state --profile work --request REQUEST_ID` 只读核对。CLI 不自动重试或切换账号。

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

`interaction list` 只投影权威会话详情中的 `session_id`、`pending_interaction_count`（含 `pending`/`claimed`/`uncertain`）、`interactions` 与 `target_capabilities`：`interactions` 每项按白名单保留 `interaction_id`、`request_id`、`environment_id`、`connection_generation`、`kind`、`item_id`、`state`、`spec`、`decision`、`answer_summary`、`outcome`、`created_at`、`updated_at`（`spec` 作为 Server 权威字段整体保留）；`target_capabilities` 只保留 `interactions`、`supports_interrupt`、`interrupt_capability`、`capabilities`。顶层、交互项与 `target_capabilities` 中的未知字段不输出，响应缺少或类型错误字段返回 `{"error":"invalid_response"}`、退出码 `5`。

`interaction reply` 必填 `--session`、`--interaction`、`--decision`（`once`/`reject`/`reply`/`cancel`）；`--answer-json` 为提问回答的 JSON 对象（值只能是字符串或字符串数组），`--message` 只随 `reject`/`cancel` 等允许的 Server 规则传递。缺少 `--profile`、`--session`、`--interaction` 或 `--decision` 分别返回 `missing_profile`/`missing_session`/`missing_interaction`/`missing_decision`；非法标识、未知或重复参数、非法决定、非法 `--answer-json` 或 `--message` 返回对应稳定错误码，均退出码 `2` 且不发请求。权限/提问种类、必填字段、选项、自定义回答与是否可取消仍由 Server 权威校验；Server 的 `409`（竞争输家、已认领、已结算、过期、旧代次或 `environment_offline`/`environment_revoked`/`environment_unavailable` 等环境类原因）和 `422`（`invalid_decision`、`invalid_answer`、`missing_required_answer`、`unsupported`、`not_cancellable` 等）原样输出结构化 JSON 并退出码 `5`，不会自动重发或改写决定。

回复成功时 Server 返回 `202 {"state":"claimed"}`，CLI 原样输出并退出码 `0`；这只表示已认领，最终状态以再次执行 `interaction list` 或 `query session` 读到的权威 `state`/`decision`/`outcome` 为准。只读 scope（例如只有 `read_targets`）的 token 回复交互得到 Server `403 {"error":"forbidden"}`、退出码 `5`；过期或已撤销 token 返回 `401 {"error":"unauthenticated"}`、退出码 `4`。回复网络中断只返回 `{"error":"network"}`、退出码 `3` 且不自动重试；退出码 `5` 且 `error` 为 `invalid_response` 时同样表示认领结果未知（例如响应头已到但响应体读取失败或不是 JSON）。这两种情况都应先执行 `interaction list` 刷新权威状态再决定是否重试。token 仍只放 `Authorization` 请求头，输出前递归脱敏响应中意外出现的 `clw_token_` secret，profile 不会被修改。

## 停止与五态终态核对

`stop` 复用既有 `POST /api/sessions/{id}/stop` 与 `GET /api/sessions/{id}`（[ADR-0018](../../docs/adr/0018-stop-status.md)），不新增 Server 路由、状态机或查询栈。停止需要 `control_stop` scope；只有 `read_targets` 的只读 token 调用会得到 Server `403 {"error":"forbidden"}`，映射为 `{"state":"failed",...,"error":"forbidden"}`、退出码 `5`，且不落停止标记、不发送 `chat_stop`。

```bash
cargo run --locked -p clowder-cli -- stop --profile work --session SESSION_ID --generation 7
cargo run --locked -p clowder-cli -- stop --profile work --session SESSION_ID --generation 7 --wait 15
```

`--profile`、`--session`、`--generation`（正整数）必填；可选 `--wait <秒>` 必须是 `1..=30` 的整数。缺少或非法参数在本地返回 `missing_profile` / `missing_session` / `invalid_session` / `invalid_generation` / `invalid_wait`，未知或重复参数、额外位置参数返回 `invalid_arguments`，均退出码 `2` 且不发任何请求；退出码 `2` 的本地校验错误只输出 `{"error":"<稳定错误码>"}`，不包含 `state`/`session_id`/`request_id`，进入 profile/客户端/网络阶段后才使用下表的 `state` 信封。`--profile-file`、`--ca-cert` 与 profile/HTTPS 规则同其它命令。

每次 `stop` 调用只发送一次 `POST /api/sessions/{session}/stop`，body 只有 `{"connection_generation": <正整数>}`；token 只放 `Authorization: Bearer` 请求头，不出现在 URL、body、输出或日志，输出前仍递归把响应中出现的 `clw_token_` secret 替换为 `[REDACTED]`，profile 不会被修改。Server `202 {"state":"stop_requested","request_id":...}` 只表示停止请求已接受；CLI 不把 `accepted` 或 `chat_stop_ack` 当作 `interrupted`，不自动重试或重发 POST。重复执行同一停止在 Server 待确认期间幂等返回同一 `request_id`，CLI 每次调用仍只发出自己的那一次 POST，不追加重复标记或重复下发。

`--wait` 冻结语义：不带 `--wait` 时，收到 `202` 后立即输出 `accepted` 并退出 `0`。带 `--wait N` 时，CLI 在接受后只读轮询 `GET /api/sessions/{session}`（每 `100ms` 一次，最长等待 `N` 秒，上限 `30` 秒），只投影该 `request_id` 的权威事件与顶层 `stop_pending`，不发送第二个 POST、不重发停止、不修改 Server 状态。`POST .../stop` 由 `control_stop` 授权，而轮询的会话详情沿用既有 `read_targets` scope，因此使用 `--wait` 的 token 必须同时具备 `read_targets` 与 `control_stop`；只有 `control_stop` 时 `POST` 可被接受，但首次详情读取返回 `403 forbidden`，CLI 输出 `uncertain`、`error: "forbidden"`、退出码 `5`，不会重发停止或伪造终态：

| 结果 `state` | 条件 | JSON 字段 | 退出码 |
|---|---|---|---:|
| `accepted` | `POST` 返回有效 `202 stop_requested`，未带 `--wait` | `session_id`、`request_id` | `0` |
| `unconfirmed` | `--wait` 到时仍未见到该请求的权威终态或 `stop_failed` | `session_id`、`request_id`、`stop_pending`（权威详情中的布尔值） | `0` |
| `interrupted` | 权威详情出现该请求 `terminal(status="interrupted")` | `session_id`、`request_id`、`terminal_status: "interrupted"`、`error`（原因，如 `user`，缺失为 `null`） | `0` |
| `failed`（终态先到） | 权威终态为 `failed` / `succeeded` / `incomplete`（停止未生效或自然完成先到） | `session_id`、`request_id`、`terminal_status`、`error`（终态安全类别或 `null`） | `5` |
| `failed`（停止失败） | 权威详情出现该请求 `stop_failed` 且尚无终态 | `session_id`、`request_id`、`error`（如 `not_active` / `conflict`） | `5` |
| `failed`（服务端拒绝） | `POST` 非 2xx 且响应含稳定 `error`，如 `interrupt_unsupported`（`422`）、`environment_offline`/`environment_revoked`（`409`）、`no_active_turn`（`409`）、`target_generation_mismatch`（`409`）、`forbidden`（`403`） | `session_id`、`request_id: null`、`error` | `5`（`401` 为 `4`，`error: "unauthenticated"`） |
| `uncertain`（发送结果不明） | `POST` 网络/TLS 失败，或 `2xx` 响应体非 JSON/缺少合法 `stop_requested`/`request_id` | `session_id`、`request_id: null`、`error: "network"` 或 `"invalid_response"` | 网络 `3`；响应 `5` |
| `uncertain`（等待核对失败） | `--wait` 期间的只读详情请求网络失败、认证失败、Server 拒绝或响应结构非法；此时 `request_id` 已知，但无法确认终态 | `session_id`、`request_id`、`error`（`network` / `unauthenticated` / 服务端稳定错误码 / `invalid_response`） | 网络 `3`；认证 `4`；其它 `5` |

profile 不可用或客户端初始化失败发生在发出任何网络请求之前，分别输出 `{"state":"failed","session_id":...,"request_id":null,"error":"<profile错误码>"}`（退出码 `4`）或 `error: "client_init_failed"`（退出码 `3`），不伪造已接受停止。服务端结构化拒绝、`stop_failed`、非中断终态与等待超时均原样区分，不会被合并成 `interrupted`；只有轮到该 `request_id` 的权威 `terminal(status="interrupted")` 才输出 `interrupted`，调用方无需也不应把 `accepted` 推断为已中断。

当 `--wait` 超时得到 `unconfirmed` 且 `stop_pending` 为 `false` 时，不代表停止已经解决或终态已确认：会话详情 `events` 只返回最新 200 条，若等待期间同一会话提交了新轮次或事件累积超过一页，目标请求的终态可能落在页外，顶层 `stop_pending` 也只反映当前活跃请求。CLI 不会据此伪造 `interrupted`；请先用 `query request-state --request REQUEST_ID` 与 `query session-events --session SESSION_ID` 按游标核对权威请求和事件，再决定是否手动操作。
