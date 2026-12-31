# Server 中心服务

Server 是浏览器和 Daemon 的统一入口，职责见[整体架构](../../docs/architecture.md)。当前实现了本机首次账号初始化、SQLite 持久账号、HTTPS 同源静态资源与 REST/WSS API、配对邀请、运行环境身份与实时目录。协议版本见[共享协议](../../packages/protocol/README.md)，整体决策见 [ADR-0004](../../docs/adr/0004-sqlite.md)、[ADR-0009](../../docs/adr/0009-https-websocket.md)、[ADR-0010](../../docs/adr/0010-login-and-pairing.md) 和 [ADR-0013](../../docs/adr/0013-pairing-and-environment-identity.md)；提问与审批见 [ADR-0017](../../docs/adr/0017-interaction-approval.md)，外部 token 与 Bearer scope 见 [ADR-0021](../../docs/adr/0021-external-token-authentication.md)。

Linux 从源码安装后，可用原系统账号运行 [systemd 用户服务](../../docs/self-hosting.md#systemd-用户服务)。模板只运行 `serve`，启用前先完成账号初始化。

## 单仓选票试用

仅适用于[独立纯 HTTPS 试用实例](../../docs/adr/0042-development-contract.md#单仓只读试用538)。默认关闭。请先在隔离机器或独立系统账号下准备私有的数据目录、独立域名和证书，用 `clowder-server init --database /private/trial.db --username alice` 新建账号，使用全新口令和独立配对。不要复用曾经开放 HTTP 的身份、数据库或配对。仅停掉 HTTP、换端口或换一份旧库副本都不满足隔离条件。Server 无法推断外部部署历史，部署者须核实并明确登记隔离条件。不能确认就不要开启。

启动 `clowder-server serve --ticket-trial --database /private/trial.db --cert /private/trial.pem --key /private/trial.key --web-dir apps/web/dist` 时，从可信本机私有管道一次性输入一份登记 JSON 并关闭管道（最多 8192 字节，禁止终端明文输入）。以下两种登记只能选一种。示意值须换成已核实的登记。两者均不读取 gh 登录。

### 公开仓库匿名只读

只查看一个公开仓库时，先独立核对其准确全名与 GitHub 数字 ID，并核对本次隔离库的本人账号及 ID。

```json
{
  "isolated_https": true, "public_read_v1": true,
  "account_id": 1, "username": "alice",
  "repo": "demo/client", "repo_id": 99
}
```

只接受这六个字段。不能提供令牌、安装身份、工作树或替身配置。每次主动按号读取前后均匿名核对仓库的公开性、名称和 ID。读取父项和前置后，重读本票并比对完整响应。返回的 `body_digest` 是本票正文摘要，进入只读确认页时连同票面信息一起核对。限流、改名、转为私有或内容不完整时，请核对仓库并稍后重读。停止实例即可撤销登记。

- 公开响应的每项前置含稳定的 `issue_id`。本票、父规格和全部前置之间的票号或稳定 ID 重复时停止读取。正文补查的前置只供展示。为限制匿名请求，一次仅核对原生依赖总数不超过 3 的票，更多依赖保留原有阻塞。
- 仅核实本仓工作流的一种压缩合入。前置以完成为由关闭，完整时间线在唯一一次关闭前只指向一个同仓 PR。PR 已合入 main，合入后五秒内票和时间线均记录关闭。PR 正文的「关联 spec / ticket」节有独立的 `- Closes #票号`，原始单父合入提交与 PR 标题、正文和基线相符，该提交只关联这个 PR。记录缺失、出现多个候选或其他流程时保留 `merge_unverified`。
- 固定当次 main 完整提交号。若它与合入提交不同，用固定两端的比较摘要核对共同祖先。比较只取第二页的整组统计，避开首页的文件补丁，不依赖分页提交清单，也不跟随分页链接。仅支持一组相互一致的线性压缩合入。每张 PR 的头提交须区别于基线和已知主干提交，合入提交与它的唯一父提交到当次主干的距离相差一。已关闭前置之间若共用同一关闭事件、PR 身份、头提交或合入提交，或有任何一项无法核实，整组不显示合入凭据。复查主干、前置和票面，成功时在对应项添加 `delivery`，包含 PR 号 `pull`、合入提交 `merge` 和核对的 `main`。只解除已核实的前置阻塞。确认页会重新请求全部证据，不会领取。

### GitHub App 单仓登记

部署者在可信本机单独准备 [GitHub App 安装身份](https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app)，仅该仓库，权限只有 Issues 和 Metadata 读取。由可信签发者核对安装、仓库和实际授权并提供本次短期令牌的身份摘要。Server 不负责签发或续期，不读取个人账号、gh 或 CLI 的配置。

凭据不得进入命令行、环境变量、Web 根目录、会话或日志。

```json
{
  "isolated_https": true, "account_id": 1, "username": "alice",
  "repo": "demo/client", "repo_id": 99, "installation_id": 17,
  "identity_sha256": "<签发时登记的摘要>",
  "permissions": {"issues": "read", "metadata": "read"},
  "token": "<本次安装令牌>"
}
```

- `account_id` 是该库内置账号的 ID，`repo_id` 和 `installation_id` 为 GitHub 数字 ID。摘要用十进制安装 ID、英文冒号、令牌依次拼接，无换行，取 UTF-8 字节的 SHA-256 小写十六进制。令牌与摘要要分别核对，不能从未核实的令牌现场推定身份和权限。[安装可见仓库接口](https://docs.github.com/en/rest/apps/installations#list-repositories-accessible-to-the-app-installation)用于在线核对该令牌和唯一仓库。安装 ID 与授权明细以可信签发登记为准。

### 共同的读取限制

- 未指定试用参数时没有新权限。试用参数与 HTTP、双入口互斥。缺登记、用户不符或摘要不符将拒绝启动。停止实例即可撤销这次登记。使用安装身份时还应在 GitHub 侧撤销令牌。重启可沿用隔离库，须重新提供有效登记。重启前页面须刷新。
- 本人登录后，登录响应和会话查询的 `account.ticket_trial` 包含 `repo` 与本次进程的随机 `revision`。公开只读登记另含 `public_read_v1: true`。浏览器以同源 Cookie 和 `X-CSRF-Token` 调用 `POST /api/github/ticket`，仅提交 `repo`、`revision`、正整数 `number` 和随机 `request_id`。不接受 Bearer。每次点选只向 `api.github.com` 发有限次 GET，单次请求限 5 秒和 512 KiB，整次读取限 15 秒。身份、仓库、内容或时效无法核实时停止。
- 成功返回同一请求号、登记修订、票据与父规格的稳定 ID 和核对摘要，沿用 [CLI 候选规则](../cli/README.md#只读核对-github-ticket-能否进入候选)，仅上述公开路径额外核对前置合入。试用要求父规格有验收标准、实现决策、不在本次范围、待确认问题四节。进入确认页时再次读取并核对内容。单仓选票本身不建任务、不领取、不派发。

## 专用工作树绑定

在上面的 GitHub App 单仓登记中额外设置 `binding`，才允许本人预览、确认和查询一个占用。未设置时仍然只能选票。试用限同一台 Linux 主机、单一 Server 数据库和本地文件系统。先准备私有项目根（本人所有、0700）、独立仓库和已存在的专用工作树。普通仓库和关联工作树都可以，分支必须专用，不能是 main 或 master。先在独立试用环境中为这个工作树建立本人的普通直聊根会话，确认两端都已保存会话，结束正在运行的工具并停止该 Daemon。

部署者须核实仓库、系统账号、实例与本地 Git 元数据的对应关系。只允许已隔离的工作树和元数据，不得复用个人目录、共享分支、其他配对或仍可写入的工具。无法排除其他写者时不要登记。不要让运行工具的账号接触 Server 的私有输入。下面是单独的 `binding` 值示意。

```json
{
  "isolated_linux": true, "username": "alice", "repo": "demo/client", "repo_id": 99,
  "session_id": "<根会话 ID>", "environment_id": "<运行环境 ID>",
  "instance_id": "opencode-work", "system_account": "dev", "uid": 1001,
  "project": "/private/project", "directory": "/private/project/work",
  "common_dir": "/private/project/main/.git", "branch": "feat/demo",
  "directories": [[10, 20], [10, 21], [10, 22], [10, 23]],
  "config_sha256": "<公共 Git 目录中 config 文件的 SHA-256 小写十六进制>"
}
```

依次对项目根、工作树、实际 Git 目录和公共 Git 目录运行 `stat -c '%d %i'`，将设备号和 inode 作为十进制整数对填入 `directories`。关联树的 Git 目录是公共目录中 `worktrees` 下回指该工作树的目录。普通仓库最后两项均为该仓库的 `.git`。填写完整绝对路径。对已经核对过的公共配置取 `sha256sum`。两端分别授权同一目标。[Daemon](../daemon/README.md#仅核对专用工作树) 只接收上述对象，不接收任何安装身份或凭据。

在选票确认页核对工作树并确认基线。浏览器沿用上面的 HTTPS 登录与同源保护，向 `POST /api/github/binding` 发送登记仓库、修订、票号、请求号和 `action`。预览 `inspect` 和确认 `confirm` 都携带选票响应中的 `ticket_digest`，重新读取候选和工作树。确认复用预览请求号并提交预览返回的 `confirmation`，限原登录，两分钟内有效一次。核对失败返回 409，不能继续。成功保存任务、尝试、根会话、原始基线与占用。不会领取或派发。

工作台通过同一接口的 `overview` 只读查询当前占用，提交 `repo`、`revision`、`request_id` 和 `action`，无需票号。Server 按本人和已登记的物理工作树定位任务，核对仓库、目录身份、分支、配对与根会话。无占用时返回 `task: null`，目标不符或查询中任务发生变化时返回 409。记录中的 HEAD 和 Git 树仅表示最近保存的版本。换代、结果未知或隔离替身的领取无法完整核实时标为待核对。此操作不向 Daemon 派发，也不写入票据。

`lookup` 按本人、仓库和票号只读查询，返回任务号、绑定请求号、目标和原基线。查不到时返回 404。断线后先查询并核对原请求号，查不到也不自动重发。重启或换代后仍保留占用，旧确认失效。查询只展示已记录的事实，不证明工作树此刻仍干净。当前试用不提供释放、删除或接管入口。退出试用时停掉两端，移除两端的登记及试用参数，保留隔离库与现场。

### 审阅已提交的候选

仅登记本人的 HTTPS 浏览器可通过同源、带 CSRF 的 `POST /api/github/candidate` 请求本次差异。请求体只接受 `repo`、`revision`、`number`、新 `request_id` 和绑定结果的 `task_id`、`bound_request`。Server 从原始绑定取基线，核对当前尝试、安装身份、登录、配对、根会话与连接代次。只读比较后再次核实安装身份、票据所属仓库、票号和稳定 ID。已领取的票还要复核原领取回执、评论和负责人。最后核对实际候选和本地授权。响应含绑定、版本、文件清单和[受限补丁](../../packages/protocol/README.md#专用工作树只读核对)。未知字段或查询参数返回 400。未登记或身份不符时拒绝，版本变化、工作树不干净、缺能力或核对失败返回 409。只返回本次快照，不保存或派发后续动作。

## 单票领取替身

仅限[隔离验证](../../docs/adr/0042-development-contract.md#单票领取替身539)。默认没有发布端。只读安装令牌不能领取。另起独立 Linux 试用，沿用上面的绑定登记，换用合成账号、仓库、安装 ID 和数据。把 `token` 和 `identity_sha256` 都置为空字符串，保留只读权限声明，另加：

```json
"claim_sandbox": {
  "socket": "/private/trial/mock.sock",
  "number": 42, "issue_id": 582, "actor": "tester", "actor_id": 123
}
```

仅登记者可以指定替身。部署者须确保套接字和上级目录私有，替身无凭据、无外网、只服务登记仓库和指定来源票，默认只能模拟领取，不能从其他会话或工具访问。不能保证隔离或操作归属时不要登记。替身由验证方提供，使用 Unix 套接字上的 HTTP，不发送凭据，不连接真实 GitHub。读取接口沿用 GitHub 的安装仓库、票据、评论和依赖 GET，另由 `GET /user` 提供模拟发布人的 `login` 和数字 `id`。

`POST /claims` 一次只做一项。JSON 包含 `operation`（领取请求号，后续项追加英文冒号和动作名）、`repo`、`repo_id`、`number`、`issue_id`、`actor`、`actor_id`、`task_id`、`attempt_id`、`action` 和 `value`。按顺序添加负责人（Assign）、添加 in-progress（AddProgress）、移除 ready-for-agent（RemoveReady）、追加评论（Comment）。禁止替换整组标签或负责人。替身独立核实身份和目标，按操作号持久去重，仅在能确认该项由本次操作完成时以 200 返回同一对象（追加评论时另带实际数字 `comment_id`），`GET /claims/{operation}` 只读查询同一回执。无法确定归属时拒绝确认。真实 GitHub 不提供这组保证。

Web 绑定成功后用同一接口的 `inspect_claim` 取得独立预览，向本人展示本次负责人、具体标签和评论。勾选三项后使用 `claim` 提交原预览、原票据摘要和确认内容。领取预览和首写前需为领取评论预留位置。单页满 100 条时无法证明读取完整，已有 99 条评论就返回 409（`claim_comment_limit`），不写入。普通只读选票的完整性检查不变。不确定时按票号 `lookup`，对照原领取请求号、最近一项和远端核对状态。即使远端内容相同也不自行恢复或补发。当前试用不派发实现，也不能将替身的记录转为真实授权。停用时关闭替身与两端试用实例。

## 范围外问题登记替身

仅在上述私有替身支持[登记与核对](../../docs/adr/0042-development-contract.md#范围外问题登记替身544)时，在 `claim_sandbox` 里另加 `"reports": true`。不配置时保持关闭。沿用模拟发布人、账号、绑定和试用库。只接受已核实的领取与本次现场，既不读取日志，也不更改来源票、任务进度或检查历史。停用时移除该字段并重启试用实例。

Web 沿用 `POST /api/github/binding` 的仓库、修订、票号和请求号，设 `action` 为 `report`。另传 `report` 对象，含 `task_id`、`claim_request` 与 `operation`。后者的 `action` 可以是以下三种。

- `inspect` 带 `draft`，只收 `kind`（`bug` 或 `question`）、`title`、`steps`、`actual`、`expected` 和 `impact`。返回本人核对用的完整内容和两分钟内一次有效的 `confirmation`。
- `create` 沿用预览请求号，带 `confirmation` 和其余完整预览 `approval`。写前再次读取领取，核对完整任务快照和当前授权。同一内容或仍有待核对请求时拒绝新写入。回复冲突、超时或缺少新票编号时，按原号核对，不重试。
- `lookup` 可带 `original` 查原请求号，省略时查本次尝试最近的一条。替身只读核对成功后，在本地保存原号对应的新票编号和稳定 ID。来源、发布身份、回执或新票有一项无法核实，就不返回链接。

替身必须独立核实原票、发布身份和操作归属，按操作号持久去重。`POST /reports` 收取与领取相同的 `operation`、仓库、来源票、身份、任务和尝试字段，另带 `claim_request` 与 `issue`（`title`、`body`、`labels`）。用一次操作新建待分类问题，成功返回 200、原请求对象及新增的 `created`（数字 `number`、`id`）。`GET /reports/{operation}` 返回相同回执。Server 再通过替身的 `GET /repos/{repo}/issues/{number}` 核对新票内容、创建人和状态。新票的 API 地址（`url`）、网页地址（`html_url`）和仓库地址（`repository_url`）都须与登记仓库及回执中的票号相符，缺失或冲突时保留待核对。只有隔离替身具备此契约，真实 GitHub 写入保持关闭。

## 离线检查

`clowder-server check-db --snapshot /mnt/cold/clowder.db` 只核对停写后隔离、只读挂载的副本，检查当前结构和内置账号是否存在。含证书、安装产物的完整检查见[离线诊断](../../deploy/README.md)。

## 从只读冷备升级

Linux 上显式执行 `clowder-server migrate-db --snapshot /mnt/cold/clowder.db --output /private/new`。仅支持完整的、已初始化的 v8、v9、v10 或 v11 冷备，要求只读挂载和全新的输出目录。命令只在私有副本上升级，成功时发布含 v12 `clowder.db` 的新目录并退出 0。升级失败退出 1，用法错误退出 2。详见[停写、核对和失败恢复](../../docs/self-hosting.md#从冷备升级两侧数据库)。

v12 保留 v11 的 `bot_memory`、v10 的 `bot_reminders` 和 v9 的 `session_organization`。Server 的 `Store` 按账号和根会话读写，缺省无标题、未置顶、未归档、修订 0。每次按预期修订仅设置一个字段，成功返回新修订，冲突需先重读。现有会话、历史、任务和待办保持原样。见 [ADR-0035](../../docs/adr/0035-session-organization.md)。

v12 在同一数据库新增 [开发任务存储](src/db/development.rs)。新建库和升级副本的 `development_requests` 初始为空，不新增授权。仅在 `serve` 启动恢复时，当前仍为 `Sent` 的操作改为 `Unknown`（待核对），修订加一，保留原归属与占用，不重发。普通读取、打开连接和只读检查不会触发恢复。试验库（−548）不能启动或升级。普通部署不提供开发任务入口。详见 [ADR-0042](../../docs/adr/0042-development-contract.md)。可用 `cargo test --locked -p clowder-server --lib db::development` 在临时库复验并发、重启和回执处理。

## 本机首次初始化

`init` 只在本机写入 SQLite 数据库，不监听网络，也没有远程初始化接口。密码从标准输入读取：在终端里无回显输入两次，通过管道时读取第一行；密码不能作为命令行参数，也不会写入日志。数据库已有账号时不会覆盖，默认账号名为 `admin`，数据库文件权限在 Unix 上设为仅当前用户可读写（`0600`）。

```bash
# 在仓库根目录构建 Web 静态资源（serve 需要 apps/web/dist/index.html）
npm run build

# 交互式初始化：按提示无回显输入两次密码
cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin

# 或通过标准输入提供测试密码（不要把真实密码写进脚本或 shell 历史）
printf '%s\n' "$TEST_PASSWORD" | cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin
```

账号名为 1 到 64 个 Unicode 字符，不能包含空白或控制字符；密码至少 8 个 Unicode 字符，最多 1024 字节，保存为 Argon2id 哈希（包含随机盐）。重复初始化返回非零并提示不会覆盖已有账号。

`--database` 指向的 SQLite 数据库使用当前 schema v12（`PRAGMA user_version = 12`），同时保存账号与 owner 当前能力、外部 token、登录会话、运行环境、配对邀请、环境身份、Bot、直聊会话/请求/事件/交互/恢复状态与委派持久表和会话整理信息（保留 v8 的 `delegations`、`delegation_events`、`cancel_operations`、`cancel_operation_targets`、`queued_supplements` 共 5 张委派表、14 条 `ON DELETE CASCADE` 外键与 18 个显式索引，`chat_sessions` 保持原有 7 个目标列不变）。邀请代码、认领凭证、Daemon 长期凭据与外部 token secret 只保存 SHA-256 哈希。schema v12 严格校验全部表定义、`chat_requests.references_json`、`delegations.references_json TEXT NOT NULL DEFAULT '[]' CHECK (length(CAST(references_json AS BLOB)) BETWEEN 2 AND 32768 AND instr(CAST(references_json AS BLOB), X'00') = 0)`、状态 CHECK 精确约束与索引唯一性/来源/部分索引/键列及定义，任何约束或去重索引被替换、缺失或添加 DEFAULT 均原样拒绝；常规打开原样拒绝 v11 及更旧数据库。详见 [ADR-0006](../../docs/adr/0006-delegation-interfaces.md)、[ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md) 与 [ADR-0021](../../docs/adr/0021-external-token-authentication.md)。

- 新数据库由 `init` 在单个 `IMMEDIATE` 事务中直接创建当前 v12 结构并设为 Unix `0600`；重复 `init` 只校验并报告已初始化，不改写文件或权限。
- `serve` 打开数据库时严格校验当前 v12 结构和至少一个账号，不迁移、不创建新表、不改 header，也不修改已有账号或数据；并在开始处理请求之前，先以单个 `IMMEDIATE` 事务将重启前遗留的 `submitting` 请求与 `claimed` 审批收敛为 `uncertain`（原因 `server_restarted`，同时追加 `interaction_resolved` 事件）。委派启动恢复分两阶段、绝不嵌套 SQLite 事务或持锁重入：事务 A 在单个 `IMMEDIATE` 事务内检查终态行的唯一父事件 `chat_events("{delegation_id}:result")`，已有父事件即收敛为 `delivered`，缺失的 `pending`/`delivering` 标记为 `delivering` 候选，原本 `uncertain` 的行保留为本次启动唯一一次受控重试候选；`submitting` 与启动时无活跃连接的 `running`/`waiting` 收敛为 `uncertain(server_restarted)` 并写一次脱敏 `verification_required`（已有更具体的 `uncertain` 原因不覆盖、终态不改）；`result_delivery_state='failed'` 保持原态并脱敏记录；`queued_supplements` 的 `dispatching` 收敛为 `uncertain`。事务 A 提交并释放锁后逐行调用既有 `project_delegation_result_to_parent` 独立事务补投影；helper 失败用新的独立 `IMMEDIATE` 事务把 `delivering` 写为 `uncertain(result_delivery_unconfirmed)`，该写入失败时启动返回错误且在开始处理请求前退出；原本 `uncertain` 的投递重试失败保持原态且不重复追加 `verification_required`。全部恢复绝不自动重发 child、submit、event 或结果。正常登录和配对写入同一个数据库。
- `serve` 和 `init` 都会拒绝旧版本库（含 #10 的 schema v1）、未知或更高版本、结构不匹配、含非 Clowder 对象、空文件、无关 SQLite 文件，以及符号链接、目录等非常规路径；拒绝时保持文件内容、header 与权限原样。已有文件权限不会被擅自修改。
- 当前只支持 SQLite 默认回滚日志模式，不支持外部 WAL 模式或从 WAL 转换。在任何只读预检和可写打开之前，`serve` 与 `init` 会结合主文件 header 的读写版本及相邻 `-wal`/`-shm` 元数据保守识别 WAL 模式，即使主文件本身看似当前 v12 schema，也会以可操作错误拒绝，且不 checkpoint、不修改或删除主文件和 `-wal`/`-shm` 文件、不改变权限。请保持现有文件原样，并使用尚不存在的新路径重新运行 `clowder-server init` 创建新数据库。
- 不提供原地升级或降级。`--database` 只有一个 SQLite 文件，不创建 `<database>.pairing` 或其他配对库，也不使用跨库账号绑定摘要。详见 [ADR-0013](../../docs/adr/0013-pairing-and-environment-identity.md)。

## 配置可信 HTTPS 并启动

浏览器和局域网客户端需要信任服务器证书。请通过自己的 CA、内部 PKI 或 mkcert 等方式签发包含实际访问主机名与局域网 IP 的证书；自签未受信任证书会让浏览器报证书错误，Server 不会回退到明文 HTTP。

```bash
cargo run --locked -p clowder-server -- serve \
  --database ./clowder.db \
  --bind 127.0.0.1 \
  --port 8443 \
  --cert ./cert.pem \
  --key ./key.pem \
  --web-dir apps/web/dist
```

默认监听 `127.0.0.1`，只允许本机访问。要从局域网访问，显式传入 `--bind 0.0.0.0`（或设置 `CLOWDER_BIND=0.0.0.0`），并确保防火墙只放行可信网络；证书需要覆盖你访问时使用的主机名或 IP。HTTPS 入口只接受显式配置的 PEM 证书链和未加密私钥，证书或私钥缺失、不可读、格式错误都会在监听前以可操作错误退出，不会以明文传递凭据。

`serve` 在同一个 HTTPS 地址下提供 `apps/web/dist` 静态资源和 `/api`，静态文件请求会校验路径并限制在构建目录内。启动时会在绑定端口前 canonicalize 现有 Web 根目录、SQLite 数据库和 HTTPS 私钥：如果数据库、其相邻 `-wal`/`-shm`/`-journal` 文件或私钥落在静态根目录内（包括符号链接或路径别名），`serve` 会以可操作错误拒绝启动，避免私有数据被静态路由公开。同源主屏安装清单 `/manifest.webmanifest` 使用 `application/manifest+json`，与入口页和根目录的图标一样返回 `Cache-Control: no-store`。可切换的配置项如下（命令行参数优先于环境变量）：

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--database <路径>` | `CLOWDER_DATABASE` | `clowder.db` | 已初始化的当前 schema v12 SQLite 数据库（账号/owner 能力、外部 token、会话、配对、目录、Bot、直聊/恢复与委派状态）；旧版本库会被原样拒绝；未初始化时拒绝启动并提示先运行 `init` |
| `--bind <IP>` | `CLOWDER_BIND` | `127.0.0.1` | HTTP 必须指定允许的 IPv4 字面量，HTTPS 单独运行时也支持通配绑定 |
| `--port <端口>` | `CLOWDER_PORT` | HTTPS `8443` 或 HTTP `8080` | 监听端口；`0` 由系统分配端口并打印实际地址 |
| `--http` | 无 | 关闭 | 开启局域网明文工作台 |
| `--https-port <端口>` | 无 | 无 | 配合 `--http` 在同一 IP 启用加密入口，须在 1 到 65535 之间并与 HTTP 端口不同 |
| `--cert <路径>` | `CLOWDER_TLS_CERT` | 无（启用 HTTPS 时必填） | PEM 证书链 |
| `--key <路径>` | `CLOWDER_TLS_KEY` | 无（启用 HTTPS 时必填） | PEM 私钥 |
| `--web-dir <路径>` | `CLOWDER_WEB_DIR` | `apps/web/dist` | Web 构建目录，必须包含 `index.html` |
| `--session-ttl-secs <秒>` | `CLOWDER_SESSION_TTL_SECS` | `43200`（12 小时） | 登录会话有效期的秒数，必须大于 0 |
| `--pairing-ttl-secs <秒>` | `CLOWDER_PAIRING_TTL_SECS` | `300`（5 分钟） | 配对邀请从创建到认领、批准与完成的有效秒数，必须大于 0 |

## 显式开启局域网 HTTP 工作台

**同网人员可能读取或修改密码、会话、一次性配对邀请和工作数据，进而操作接入设备。** 仅在能承担此风险的局域网使用，限制路由与防火墙，不向公网发布或转发端口。地址检查无法阻止端口转发。优先使用 HTTPS。

完成上面的构建与账号初始化后任选一条命令。将 `192.168.1.20` 换成 Server 实际的私有 IPv4，浏览器直接打开 `http://192.168.1.20:8080`。省略地址和端口时沿用环境变量，未配置时监听 `127.0.0.1:8080`。

```bash
# 仅 HTTP，无设备接入
cargo run --locked -p clowder-server -- serve --http --bind 192.168.1.20

# 同一工作台使用 HTTP 和 HTTPS 两个入口
cargo run --locked -p clowder-server -- serve --http --bind 192.168.1.20 \
  --https-port 8443 --cert ./server.pem --key ./server.key
```

- 仅限回环和 RFC1918 私有 IPv4 直连。Server 核对实际对端、Host、端口与 Origin，拒绝代理转发头。明文入口独有的公开 `GET /api/lan-web` 返回 `{"http":true,"https_port":null}`，双入口时端口为数字。
- 仅 HTTP 时不要设置证书和私钥参数或对应环境变量。双入口沿用原有证书配置来源。端口冲突或证书配置错误会使整个服务启动失败。移除 `--http` 和 `--https-port`，按原 HTTPS 方式启动即可关闭明文入口。
- 双入口共用一个工作台。浏览器可以手动配对，邀请也会通过明文返回。Daemon 仍连接 `https://192.168.1.20:8443`，须通过 `--ca-cert` 校验证书和地址。外部 Bearer、令牌管理与 CLI 设备授权均限 HTTPS。
- HTTP 使用独立的 `clowder_lan_session` 和 `clowder_lan_csrf`，不带 Secure。会话 Cookie 仍为 HttpOnly，两个 Cookie 都使用 SameSite=Strict。两个入口独立登录、恢复和退出，不能跨入口使用会话。登录有效期与限流规则保持一致。见 [ADR-0041](../../docs/adr/0041-lan-http.md)。

## 命令与退出码

```bash
cargo run --locked -p clowder-server -- --help
cargo run --locked -p clowder-server -- --version
cargo run --locked -p clowder-server -- init --help
cargo run --locked -p clowder-server -- serve --help
```

- 无参数、`--help`、`--version` 与子命令 `--help` 写入标准输出并返回 `0`。
- 参数无效、缺少必填配置（如证书/私钥）、数据库尚未初始化或 Web 构建缺失返回 `2`，错误写入标准错误且不回显敏感输入。
- 运行时错误（如端口占用）返回 `1`。
- `--version` 继续输出 `clowder-server <版本> (protocol <协议版本>)`。

## 登录、会话与 API

- `POST /api/auth/login`：公开入口，但要求同源 `Origin`（以及存在时的 `Sec-Fetch-Site: same-origin`），请求体限制为 8 KiB。未知账号与错误密码返回相同的 `401 {"error":"invalid_credentials"}`；同一来源超过 5 次失败尝试/60 秒返回 `429 {"error":"too_many_attempts"}` 和 `Retry-After`，限流表有上限并会清理过期记录。登录响应返回账号名和 `csrf_token`。
- 登录时若查询账号或写入登录会话失败，客户端仍收到 `500 internal_error`。Server 错误日志会区分这两个阶段，SQLite 提供扩展错误码时会记录数字字段 `sqlite_extended_code`，不附带数据库路径、错误原文或认证材料。
- HTTPS 登录成功后设置会话 cookie：`clowder_session` 使用 `Secure; HttpOnly; SameSite=Strict; Path=/` 和有限的 `Max-Age`；数据库只保存令牌的 SHA-256 哈希。`clowder_csrf` 保存给同源前端使用的 CSRF 令牌（不含 `HttpOnly`，不会用于认证）。
- `GET /api/auth/session`：需要登录，返回当前账号和 `csrf_token`；页面刷新后靠它恢复登录状态。
- `POST /api/auth/logout`：需要登录、同源 `Origin` 和匹配会话的 `X-CSRF-Token`。服务端删除登录会话、清除 cookie，并立即关闭该登录会话的所有已打开 WebSocket；其他登录会话不受影响。撤销结果写入 SQLite，重启服务后旧会话仍被拒绝。
- 除登录、HTTP 入口信息、HTTPS 下公开的设备授权请求和 Daemon 专用接口外的所有 `/api` 路径经过统一默认拒绝守卫：Browser-only 路径要求登录会话，未登录返回 `401 {"error":"unauthenticated"}`，已登录但路径不存在返回 `404 {"error":"not_found"}`；外部 Bearer 只能进入 ADR-0021 显式登记且具备有效 scope 的路由，其余路径返回 `403 forbidden`。没有远程初始化入口。

### 外部 token 与 Bearer scope

以下 REST 仅限 HTTPS，供 Web TokenManagement 页面和 CLI device flow 使用。完整认证契约见 [ADR-0021](../../docs/adr/0021-external-token-authentication.md)，device flow 见 [ADR-0025](../../docs/adr/0025-device-flow-cli.md)。

- `GET /api/capabilities`：返回全部已实现 scope（`read_targets`、`write_sessions`、`control_interactions`、`control_stop`、`manage_tokens`、`files`、`bot`、`delegation`），`reserved` 当前为空。Bot 相关接口按 owner 过滤，Bearer 请求需要 `bot` scope；委派相关接口按 owner 过滤，外部 Bearer 发起委派需 `delegation` + `write_sessions`（携带非空 `references` 另需 `files`），查询委派详情、事件、会话委派树与整棵树需 `delegation` + `read_targets`（查看 `references` 另需 `files`）。
- `POST /api/tokens`：浏览器需要 Cookie、同源 Origin 与 CSRF；带 `manage_tokens` 的 Bearer 也可创建。body 为 `{"name":"...","scopes":["read_targets"]}` 或 `{"name":"...","scopes":"all"}`，`201` 返回最小 token DTO 与一次性 `secret`。默认 TTL 300 秒，每 owner 最多 8 个 active token；完整 secret 不在 SQLite、列表、URL、日志或错误体出现，数据库只保存 SHA-256 摘要。
- `GET /api/tokens`：只列当前 owner 的 `id`、`name`、创建快照 `scopes`、`created_at`、`expires_at`、`revoked_at`，不返回 secret。有效权限始终为创建快照与 owner 当前能力的交集；全权选择也是创建时快照。Bearer 创建子 token 还不能超过调用 token 当前有效 scope。
- `POST /api/tokens/{id}/revoke`：成功 `204`，未知/跨 owner `404 not_found`，重复撤销 `409 token_revoked`。撤销后下一次 Bearer 检查立即 `401`，不改写已 accepted 请求状态。Bearer 新发送/重试、stop 与交互回复还在各自权威控制写入的 `IMMEDIATE` 事务内复核撤销、TTL、owner 当前能力与所需 scope；撤销先提交时返回 `401`，不落控制状态也不向 Daemon 入队，控制状态先提交时允许该已建立操作完成既定出站与结算，不伪造 accepted 失败。
- Bearer 与任何浏览器 Cookie 同时出现返回 `401 bearer_cookie_conflict`。Bearer 写操作不要求 Origin/CSRF，但不能访问配对、浏览器 WSS、device confirm 或 `/api/daemon/*`。创建/撤销/校验限流分别为 16 次/60 秒/owner、32 次/60 秒/owner、120 次/60 秒/来源 IP，超限返回 `429 too_many_attempts` 与 `Retry-After`。所有进入外部认证守卫且带 Authorization 的请求都在格式解析前计数，包括格式非法、非 Bearer 与 Bearer/Cookie 冲突，轮换 secret 或格式不能绕过。
- 路由 scope：`manage_tokens` 管理 token；`read_targets` 读取环境/实例/目标并查询会话与事件；`write_sessions` 发起、续聊与重传会话请求；`control_interactions` 回复交互；`control_stop` 停止；`files` 读取会话绑定工作区文件树、文本文件、只读 Git status/diff 及校验/查看委派引用；`bot` 管理 owner-scoped Bot；`delegation` 发起、接管、取消、入队补充指令与查询委派（`POST /api/delegations`、`POST /api/delegations/{id}/takeover`、`POST /api/delegations/{id}/cancel`、`POST /api/delegations/{id}/supplements`、`GET /api/delegations/{id}`、`GET /api/delegations/{id}/events`、`GET /api/sessions/{id}/delegations`、`GET /api/delegations/{id}/tree`）。未登记路由对 Bearer 默认拒绝。

### Bot 管理

`POST /api/bots`、`GET /api/bots` 和 `GET /api/bots/{id}` 是 owner-scoped Bot 接口。浏览器请求需要登录和写请求 CSRF，外部 Bearer 请求需要 `bot` scope。所有结果按当前 owner 过滤，跨 owner 或未知 Bot 返回 `404 not_found`。

创建请求字段为 `name`、`environment_id`、`instance_id`、`directory`、正整数 `connection_generation`、`model.provider_id`、`model.id`、`model.variant`，以及可选 `prompt`（最多 4096 字节，拒绝 NUL 字节，允许换行、回车和制表符）。响应的 `bot` DTO 返回 `id`、owner 目标字段、`canonical_directory`、模型、`prompt`、`status`、`version`、`deleted_at`、`created_at` 和 `updated_at`。名称为 1–128 个字符，拒绝首尾空白和控制字符，owner 内精确匹配且永久占用。`201` 创建成功，`400 invalid_bot`（含未知字段）、`400 invalid_target`（如实例标识非法或代次为 0）、`401` 未认证、`403 forbidden`、`404 not_found`、`409 name_taken` 及其他在线目标/代次错误（如 `environment_offline`、`environment_revoked`、`environment_unavailable`、`target_generation_mismatch`）、`422 invalid_name`/`invalid_prompt`/`invalid_directory`/`model_unavailable` 和 `502 query_failed` 等错误按统一 error DTO 返回。

创建 Bot 前，Server 先确认环境归属当前 owner、身份为 `active` 且在线，并核对连接代次。当前 Daemon 检查实例和目录，Server 校验返回的规范目录、模型目录和能力信息，并按模型目录核对所选模型与 `variant`。离线返回 `409 environment_offline`，已撤销或非 active 返回 `409 environment_revoked`/`environment_unavailable`，代次过期返回 `409 target_generation_mismatch`。`variants` 为空时 variant 必须是 `default`，非空时必须命中目录。目标探测日志只记录不透明标识、已校验的实例标识和白名单结果类别，不记录目录、原始上游错误或凭据。

在线校验通过后，`IMMEDIATE` 写事务内只复核数据库状态：Bearer 撤销/过期/owner 当前能力、环境归属与 `active` 状态、owner 内名称唯一；任一失败均不落库。若在线探测后、写事务前环境被撤销或不再归属当前 owner/非 active，事务复核返回 `404 not_found`（区别于探测前已知的 `409 environment_revoked`）；Bearer 已撤销/过期返回 `401`，owner 当前能力撤减返回 `403`，名称竞争返回 `409 name_taken`。schema v12 严格校验包含 `bots` 表、`chat_sessions.bot_id`、`chat_sessions.bot_snapshot` 及 Bot 会话索引，旧库缺少表、列或索引会拒绝启动且不改写原文件。

生命周期写接口（owner + 外部 Bearer `bot` scope；浏览器写请求要求同源 Origin 与 CSRF）：

- `PATCH /api/bots/{id}`：全量替换编辑 Bot。请求体与创建相同，另必填正整数 `expected_version`；省略 `prompt` 等同发送空字符串并清空原值，后续 S4-2 客户端必须始终回传 `prompt`。`enabled` 与 `disabled` Bot 均可编辑且编辑保持原状态（不改变 `status`），成功原子递增 `version` 返回 `200 {"bot": ...}`。Server 先在线重查目标/目录/模型/能力，再在 `IMMEDIATE` 事务中复核 Bearer 撤销/过期/owner 能力、owner、版本、未删除状态（`enabled` 或 `disabled`）、环境 active 归属与 owner 内名称唯一。版本不匹配返回 `409 bot_version_conflict` 且保留较新配置；已删除返回 `409 bot_deleted`。离线、撤销、代次漂移、目标/模型校验失败、缺 scope 或未授权都不落库，原配置与版本保持不变。禁用 Bot 编辑成功后仍保持 `disabled`，仍禁止新提交但历史会话保持可读。`400 invalid_bot`（非法 JSON/未知字段或 `expected_version` 为 0）、`422 invalid_name`/`invalid_prompt` 沿用创建校验。
- `POST /api/bots/{id}/disable` 与 `POST /api/bots/{id}/enable`：请求体 `{"expected_version": <正整数>}`。分别把状态迁移为 `disabled` / `enabled` 并递增版本，返回 `200 {"bot": ...}`；已是目标状态且版本匹配时幂等返回原记录不递增版本。版本不匹配返回 `409 bot_version_conflict`，已删除返回 `409 bot_deleted`。禁用阻止所有新提交（`new_session`、`recent_session`、仅 `session_id` 续聊等，均返回 `409 bot_disabled` 且 `state: "failed"`），但不取消已 `accepted`/运行中的轮次、不改历史 session；启用后可恢复提交且历史 snapshot 仍不漂移。
- `DELETE /api/bots/{id}`：请求体 `{"expected_version": <正整数>}`。只标记软删除（`status: "deleted"`、设置 `deleted_at`、递增版本），不物理删除行、不级联历史会话，返回 `200 {"bot": ...}`。Bot ID 与名称永久占用、不可复用（同 owner 新建同名返回 `409 name_taken`，其他 owner 仍可用同名）；删除后新提交返回 `409 bot_deleted` 且 `state: "failed"`。已删除 Bot 仍保留为 owner 可读记录：`GET /api/bots`、`GET /api/bots/{id}`、`GET /api/bots/{id}/sessions` 和历史会话读取均返回 `200`（DTO 携带 `status: "deleted"` 与 `deleted_at`），但编辑/禁用/启用/再次删除均返回 `409 bot_deleted`。跨 owner 或未知 Bot 一律 `404 not_found`。

### Hermes 原生记忆

登录浏览器同源带 CSRF 向 `POST /api/bots/{id}/memory/check` 发送 `expected_version` 和当前 `connection_generation`，通过时返回 `{"supported":true}`。向 `POST /api/bots/{id}/memory` 提交相同字段及 `mode`（`native` 或 `off`）时再次在线核对，成功返回更新后的 Bot。版本冲突或连接变化返回 409，缺少能力证明返回 422。浏览器的 `memory_mode` 为 null 表示未设置，保留工具默认行为。

新会话和续聊每次都复核目标。新建按当前修订冻结选择，原会话保留原选择。更换环境或实例后，原绑定无法匹配时先在新目标核验并保存，旧数据不迁移。响应中的 `bot_snapshot.memory_mode` 表示本会话的选择，需结合成功终态核对。Server 不读取原生笔记文件。限制见 [ADR-0039](../../docs/adr/0039-hermes-bot-memory.md)。

### 每日提醒

登录浏览器带同源 Origin 和 CSRF 调用 `POST /api/bots/{id}/reminder`，只提交 `{"hour":9,"minute":30,"enabled":true,"expected_version":1}`。UTC 小时范围 0–23，分钟范围 0–59，两者须为整数。时间无效或多余字段返回 400，跨账号或未知 Bot 返回 404，已删除或旧版本返回 409。只在提醒变化时递增 Bot 版本，禁用的 Bot 仍可修改提醒。无需目标在线，不探测目录、不发起会话。

成功返回 `{"bot": ...}`。浏览器的 Bot 列表、详情和写入结果包含 `reminder`，未设置为 null，已设置为 `{hour, minute, enabled, next_at}`。Server 按读取时的 UTC 计算下一次到期的 Unix 秒，暂停或 Bot 未启用时为 null。Bearer 无权调用此写接口，原有响应也不增加该字段。见 [ADR-0036](../../docs/adr/0036-bot-reminder.md)。

浏览器的 `GET /api/session-activity` 在同一读快照中另列当前账号的 `due_reminders`。有 Bot 能力且存在到期提醒时返回该数组，每项为 `{bot_id, name, environment_id, status, revision, due_at}`。按 Server UTC 计算，`due_at` 为提醒修订生效后最近一次已到期的 Unix 秒，错过多日也只列一次。暂停或删除后不列出，Bot 禁用时返回 `disabled` 供界面说明。提醒不计入会话活动和待办，不另存记录。新旧 Web 和 Server 之间可忽略缺失或新增的字段。

### Bot 会话与首次直聊

`GET /api/bots/{id}/sessions` 返回当前 owner 的 Bot 会话，跨 owner 或未知 Bot 返回 `404 not_found`。`POST /api/sessions` 可带 `bot_id` 和 `choice`。`choice` 只能是 `new_session` 或 `recent_session`。新会话会在写入前重新在线校验 Bot 默认目标，并在同一事务写入 `bot_id` 与不可变 `bot_snapshot`。校验失败不创建 session。多会话时 `recent_session` 必须显式提供 `session_id`，省略 `session_id` 仅在恰好一个历史会话时选中，多会话返回 `409 choice_required`，无会话返回 `409 no_session`。`new_session` 不接受目标覆盖字段。续聊读取 session snapshot，Bot 后续配置变化不会漂移。Bearer Bot 提交同时需要 `write_sessions` 与 `bot` 有效 scope，缺少任一 scope 返回 `403 forbidden`，撤销后返回 `401`。禁用和删除的新提交（含新 `request_id` 续聊）分别返回 `409 bot_disabled` 与 `409 bot_deleted`，均带 `state: failed`；同一 `request_id` 重传已存在的 `submitting`/`uncertain` 请求时，预检及事务窗口内命中禁用/删除（事务回滚、不改请求行）返回 `409` 且 `state: uncertain`，保留请求 ID 供显式重试。幂等键和 request-state 继续复用现有 chat 写链。

职责说明来自首次提交时的 Bot 快照。会话提交正文自带 `bot_prompt` 会返回 `400 invalid_request`。非空职责要求当前 Daemon 声明 `bot_prompt`，且本次目录检查支持。可从 `POST /api/environments/{id}/target/check` 响应顶层的 `supports_bot_prompt` 查看结果。新请求缺少支持时返回 `422 capability_unsupported`，不新建会话或执行轮次，已存在的不确定请求仍待核对。若同一请求已在探测期间提交，Server 复核权限、控制权和内容后返回已有结果。较慢的探测失败或 Bot 编辑不会把已接受的请求改报为失败。内置 OpenCode、Codex 和 Hermes 均已启用，仍须核对当前连接和目录。普通直聊和空职责不依赖该能力。参见 [ADR-0027](../../docs/adr/0027-bot-schema-and-owner-scope.md)。

重连后可直接从原 Bot 新建或继续会话。`new_session` 不能指定 `connection_generation`，新快照记录本次在线代次。`recent_session` 和仅传 Bot 会话 `session_id` 的续聊若省略代次，Server 从原环境的在线连接取值，保留原快照的配置和创建代次。显式过时代次返回 `409 target_generation_mismatch`。每个新请求都按原配对账号重新检查实例、目录、模型与思考强度，规范目录变化返回 `502 target_mismatch`，请重新确认目标。校验或授权失败时不派发、不新建会话。普通直聊仍需显式代次。Server 取得写事务后复核控制权和授权有效期。并发提交同一 Bot 请求时，后到的提交返回已有状态，即使状态为 `uncertain` 也不会自动重发。重试时，若目录检查期间另一次尝试已接手，Server 复核授权和控制权后返回当前结果。原文或引用在检查期间改变时返回 `409 request_conflict` 并保留待核对状态。

### 委派契约与 API（S5-1a，#100）

#### Controller epoch 接管（#112）

`POST /api/delegations/{id}/takeover` 接收严格的 JSON `{ "expected_controller_epoch": <正整数> }`，请求体上限为 4 KiB（超限返回 `413 {"error":"frame_too_large"}`），携带任意 query 参数返回 `400 {"error":"invalid_query"}`，非法路径 `{id}` 返回 `400 {"error":"invalid_delegation"}`，未知字段、重复字段与非规范正整数均返回 `400 {"error":"invalid_request"}`。登录浏览器严格先执行同源 Origin 与 CSRF 校验（`403 cross_origin` / `403 invalid_csrf`），外部 Bearer 需要有效 `delegation` scope（不额外要求 `write_sessions`）。成功响应返回新旧控制者与 `controller_epoch` 及 `controller_changed` 事件序号；终态优先返回 `409 already_terminal`，epoch 竞争失败返回 `409 stale_controller_epoch`，跨账号或未知委派返回 `404 not_found`，`i64::MAX` 溢出返回 `500 internal_error`。

委派子会话的 `POST /api/sessions`、`POST /api/sessions/{id}/stop`、`POST /api/sessions/{id}/interactions/{interaction_id}/reply` 与嵌套 `POST /api/delegations` 写入需要规范正十进制整数请求头 `X-Controller-Epoch`。该请求头严格在 `require_browser_mutation`（CSRF/Origin）之后、正文解析、幂等检查和目标探测之前解析；普通非委派会话不要求该请求头。上述全部五个写端点不启用 CORS，`OPTIONS` 预检不返回任何 `Access-Control-Allow-*` 响应头（匿名 `401`、Bearer `403`、浏览器 `405`）。旧控制者后续新写入统一返回 `409 stale_controller_epoch`（含 `reply` 先于 `chat_interactions` 单胜仲裁），但已提交在途 chat 操作与 3 个 Daemon / 父投影结算入口（`confirm_delegation_child_session`、`append_daemon_delegation_event`、`project_delegation_result_to_parent`）保持豁免以保证正常收敛与单次 `<delegation_id>:result` 回父。

协议冻结下的 legacy WSS 嵌套委派（depth-2 / depth-3）只在外层委派仍为 `parent_session`、epoch 为 `1` 且 `controller_id` 等于外层 `parent_session_id` 时放行，接管后一律 fail-closed 返回 `stale_controller_epoch`（其余 WSS 校验分别按实际错误码处理：旧 `connection_generation` 静默丢弃、`environment_mismatch`、`execution_account_mismatch`、`binding_mismatch`、`not_found`、`already_terminal`）。`LegacyPublicCompat` 只服务受信的旧 Store 兼容调用，不构成 HTTP/WSS 安全边界。

#### 下一轮补充指令持久队列（#116）

`POST /api/delegations/{id}/supplements` 是下一轮补充指令队列的唯一写入口（不启用 CORS，`OPTIONS` 与非 `POST` 不返回任何 `Access-Control-Allow-*` 响应头），由 Server SQLite `queued_supplements` 独占维护，Daemon 不建第二队列，直接消费 Server 物化后的 `chat_submit`（`allow_create_session = false`、`references = []`）并沿用既有 `request_id` 去重与串行执行。**本端点仅支持在当前轮结束后按 `seq ASC` FIFO 物化到下一轮，绝不宣称或实现轮中插话（`supports_steer` 恒非 `"supported"`）。**

- **冻结校验优先级**：认证与 Cookie/Bearer 冲突（`401 unauthenticated` / `401 bearer_cookie_conflict`）→ 浏览器同源 Origin 与 CSRF（`403 cross_origin` / `403 invalid_csrf`）→ 空 query（`400 invalid_query`）→ `{id}` 格式（`400 invalid_delegation`）→ 外部 Bearer 双 scope（`delegation` + `write_sessions`）与 owner `delegation` 能力前置校验（`403 forbidden`，先于 `404`）→ 原始请求体上限 `16,384 B`（精确 `16,384 B` 放行，`16,385 B` 及任意更大体量含 `1 MiB` 与 chunked 统一映射为 `413 {"error":"frame_too_large"}`，零 extractor/路径/内部诊断泄漏）→ 必填 `Idempotency-Key` 请求头（`400 invalid_idempotency_key`）→ 严格 `deny_unknown_fields` JSON `{ "text": "<非空且 UTF-8 <= 6,000 B>", "expected_controller_epoch": <正整数> }`（`400 invalid_request` / `422 limit_exceeded`）→ 单个 `IMMEDIATE` 事务内复核 capability、owner 隔离（`404 not_found`）、`#112` controller epoch CAS（`409 stale_controller_epoch`，先于幂等与状态）、4 列指纹 `(text, controller_kind, controller_id, controller_epoch)` 幂等重放（冲突返回 `409 idempotency_conflict`）、状态门控与 NB-01 一致性。
- **可入队边界与 D1 Option A 说明**：仅允许在 `running`/`waiting` 且非 `needs_verification`、无未决 `child`/`tree` 取消、活跃队列（`queued`/`dispatching`/`uncertain`）`< 16` 条时新增入队（超限返回 `429 limit_exceeded`），同事务原子追加 `supplement_queued` 事件并返回 `202 Accepted`（幂等重放命中已收敛项返回 `200 OK`）。`submitting` 返回 `409 binding_mismatch`，`uncertain`/`needs_verification` 返回 `409 delegation_uncertain`。采用 D1 Option A 边界：终态（含 `succeeded`）的新 `Idempotency-Key` 一律返回 `409 already_terminal`（当前控制者合法旧 key 同指纹重放仍幂等成功）；已在 `running`/`waiting` 入队的项在初始轮 `succeeded` 且父结果 `delivered` 后按 FIFO 逐轮物化；受 `#112` `reject_terminal=true` 约束，已物化 Turn 2 期间通过 HTTP 调用 `stop_chat` / `reply_chat_interaction` 仍返回 `409 already_terminal`（已知跨票边界）。
- **状态机、Epoch 失效、取消与前序阻断**：`takeover_delegation` 同事务将旧 epoch `queued` 项主动置为 `epoch_invalidated`（立即释放配额与同步 `#110` 投影），物化认领前 G1 再次防御失效；`#114` `child`/`tree` 取消与初始轮 `Terminal(Cancelled)` 将 `queued` 置 `cancelled`；`current_turn` 续聊轮中断或前序轮 `failed`/`interrupted`/`needs_verification`/`incomplete` 保留队列原态并严格阻断后续物化。
- **补充失败与续聊**：Daemon 确认原生会话映射丢失（`session_mapping_missing`）或绑定变化（`session_binding_changed`）时，Server 在同一事务中记录聊天请求失败、队列项失败（`binding_mismatch`）和子会话不可续聊的原因。后续队列项继续等待。已过期的失败回执不能改写这些记录。
- **物化、Target Generation Fencing 与重启/Sync 恢复**：`materialized` 表示 Server 已将队头确定性绑定为 `req_{queue_id}` 且 Daemon 已受理该 `chat_submit`，**不代表该轮已成功执行完成**；仅在该轮收到权威 `Terminal(succeeded)` 后才会物化下一条。物化认领 G4 严格要求目标在线且 `delegations.target_connection_generation == live_generation` 且 NB-01 一致，代次未对齐时保持 `queued` 不动等待合法 `chat_sync_done(Synced)` 收敛。`dispatching` 遇超时、断线、换代、任务中止或 Server 重启均收敛为 `uncertain` 并永久阻塞 FIFO 队头、绝不自动重发 `chat_submit`；若 Daemon 确已执行并通过实时事件或重连 `chat_sync_batch`（含崩溃窗口下的严格绑定 `Duplicate`）回放 `Terminal(succeeded)`，Server 幂等收敛队头为 `materialized`（仅首次写唯一 `supplement_materialized` 事件）并在事务提交且退出 `generation_gate` 后受控触发下一条物化；启动恢复若将初始轮父结果投递从非 `delivered` 收敛为 `delivered`，则通过去重 pending 机制在目标就绪并完成合法 `chat_sync_done(Synced)` 后触发队头物化。Web 端消费可直接复用 `#110` `GET /api/delegations/{id}/tree` 与 `GET /api/sessions/{id}/delegations` 的既有 `queued_supplements` 只读投影。

详见 [ADR-0006](../../docs/adr/0006-delegation-interfaces.md)。Server 启用 `delegation` capability scope，提供以下按账号隔离的 HTTP 端点，并与已认证 Daemon WSS 共享委派调度、配额（最大深度 3、单父会话活跃并发 4、累计 16）、R1 规范化幂等指纹与 `supports_delegation` fail-closed 能力门控：

- `POST /api/delegations/target/resolve`（S5 #195，详见 [ADR-0030](../../docs/adr/0030-delegation-target-handle.md)）：支持登录浏览器（Cookie + 同源 Origin + CSRF）与外部 Bearer（需要有效 `delegation` + `write_sessions` scope，嵌套父会话同样遵循 `X-Controller-Epoch`）。请求体严格 `{parent_session_id, target}`（拒绝未知字段与 `request_key`），响应带 `Cache-Control: no-store`，返回 Server 进程内存签发的 46 字符不透明 `th_` `target_handle`（256-bit CSPRNG、TTL 120s、成功一次性消费、重启即失效，不写 SQLite，保持 schema v12）、`expires_at`（Unix 秒）与严格 `resolved_target`（含 64 位 SHA-256 `catalog_digest` 与全部 8 项三态能力 + `tool_source`）。按 `(environment_id, connection_generation, instance_id, requested_directory)` 维护唯一目录快照指针与单调 `revision`（单项 ≤ 256 models、≤ 32 variants/model、≤ 64 KiB，总计 ≤ 8 MiB）；`TargetResponse.capabilities` 为 `present-invalid` 时无条件返回 `422 capability_unsupported`（不回落 `list_instances` 缓存）；句柄内存限额为全局 active/tombstone 各 4096、每账户 active 64、每父会话 active 16、单条 ≤ 4 KiB、总计 ≤ 16 MiB（tombstone 保留 300s、后台每 5s 清理），并与旧 HTTP/WSS 创建入口共用频率账本（每账户 30/60s、每父会话 8/60s；HTTP 超限返回 `429 limit_exceeded` + `Retry-After`）。
- `POST /api/delegations`：支持登录浏览器（Cookie + 同源 Origin + CSRF）与外部 Bearer（需要有效 `delegation` + `write_sessions` scope，非空 `references` 额外需要 `files` scope）。请求体上限 `81,920 B`（超限返回 `413 frame_too_large`），`task_text` 上限 `6,000 B`，拒绝未知字段与正文内 `request_key`，必填 `Idempotency-Key` 请求头，且必须在 `target` 与 `target_handle` 之间严格二选一（两者共用权威解析器、目录快照门控与频率账本）。按 `(account_id, caller_kind, caller_id, parent_session_id, request_key)` 执行 R4 幂等预查（先于在线检查与 probe，句柄幂等命中或指纹冲突不消费未消费句柄，先按持久化引用实时复核 Bearer `files` scope，再校验不含代次的 11 字段 R1 指纹，冲突返回 `409 idempotency_conflict`）。句柄兑换固定按 `handle mutex(redeeming) → 无锁 probe → generation_gate 复核与同步 SQLite IMMEDIATE create/CAS → 释放 gate → handle mutex(used/恢复)` 执行，提交后不可回退重放，过期/重放/兑换中分别返回 `409 target_handle_expired` / `target_handle_used` / `target_handle_redeeming`。空引用允许父环境离线并仅对目标环境执行 `target_connection_generation` 代次门控与在线校验；非空引用额外在线校验父会话文件/Git 绑定与摘要。收到目标 `delegation_submit_ack(ok=true)` 后，在同一 `IMMEDIATE` 事务原子创建 `chat_sessions`（仅写入既有 7 个目标列）并回填 `child_session_id`。
  - HTTP 和父 Daemon 发起的委派共用同一套确认流程。收到匹配的成功 `delegation_submit_ack` 后，Server 复核目标连接代次并提交子会话绑定，再处理同一连接紧随其后的首个事件。确认前到达的事件不能建立绑定，只有连续写入或完全重复的事件才会收到回执。Server 在登记提交时确定截止时间。截止前已匹配的确认可以稍后结算，到达截止时间后不再接受确认。提交超时或断线时保留待核对状态，不自动重发。
- `POST /api/delegations/lookup`（#254）供浏览器在创建响应丢失后只读核对。使用原账号登录，携带同源 Origin、CSRF 和单个原 `Idempotency-Key` 请求头（沿用创建校验，1–200 字节，无控制字符或首尾空白）。正文仅接受 JSON 对象 `{"parent_session_id":"原根会话 ID"}`，不带查询参数或 `X-Controller-Epoch`。所有响应均为 `Cache-Control: no-store`。
  - 在同一读事务内核对登录、账号的 `delegation` 权限、根会话归属和服务端派生的浏览器调用方。命中返回 `200` 和 `{"delegation_id":"…","state":"running"}`（以实际状态为准）。未命中、跨账号、其他入口、错父会话和子会话均返回 `404 not_found`。可以手动再查，未找到不代表创建失败。查询不验证新任务参数，创建发生幂等冲突时不能把原记录当成新任务。
  - 认证中间件的错误优先。登录失效返回 `401`，有效 Bearer、无权限或同源、CSRF 校验失败返回 `403`。缺失、重复或非法键返回 `400 invalid_idempotency_key`，非法正文（含重复或额外字段）返回 `400 invalid_request`，读取失败返回 `500 internal_error`。查询不消费句柄、不派发、不重试。
- `GET /api/delegations/{id}`：支持登录浏览器与外部 Bearer（需要有效 `delegation` + `read_targets` scope），返回当前 owner 的委派详情、双维度状态（`state` 与 `result_delivery_state`）、控制权元信息（`controller_kind`/`controller_id`/`controller_epoch`；其中 `http_token` 时的 `controller_id = token:<token_id>` 仅作不透明标识，绝非 Bearer secret）与 `result_summary`。Bearer 缺少 `files` scope 时省略 `references` 字段（fail-closed）；跨账号或未知委派统一返回 `404 not_found`。
- `GET /api/delegations/{id}/events`：支持登录浏览器与外部 Bearer（需要有效 `delegation` + `read_targets` scope），支持 `after_seq`（`>= 0`）或 `before_seq`（`>= 1`，两者互斥；省略返回最近一页）与 `limit`（`1..=200`，默认 `50`）分页返回每委派 512 条 FIFO 留存窗口内的事件；当 `after_seq > 0 && after_seq < min_available_seq` 时返回 `410 cursor_expired`。
- `GET /api/sessions/{id}/delegations`（S5-4a，#110）：只读整树聚合投影，按 chat session 列出该 owner 下 `parent_session_id == session id` 的根委派树（`roots`，按 `created_at ASC, id ASC` 稳定排序），每棵根树完整嵌套 depth <= 3 的所有孩子（同一排序），不新增 schema/表/索引，也不修改 #100 既有 3 个端点行为。路径 `id` 非法返回 `400 invalid_session`；会话不存在或属于其他账号统一返回 `404 not_found`；匿名返回 `401 unauthenticated`；浏览器 Cookie 按登录账号校验 owner capability；外部 Bearer 需要 `delegation` + `read_targets`（缺任一 `403 forbidden`），账号缺少 `Delegation` capability 也返回 `403 forbidden`。查询参数严格白名单：`limit`（`1..=100`，默认 `20`；非整数/越界返回 `400 invalid_limit`）与 `cursor`（上一页 `next_cursor` 的不透明 base64url 编码，解码后校验 `(created_at, id)`；非法返回 `400 invalid_cursor`）；未知参数、缺失 `=`、重复参数（含重复 `cursor`/`limit`）均返回 `400 invalid_query`，`after_seq` 等不属于本端点的参数同样拒绝。keyset 分页基于不可变 `(created_at, id)`：本页最多 `limit` 个根节点；有下一页时 `has_more=true` 且 `next_cursor` 为本页最后一个根的游标，否则 `has_more=false` 且 `next_cursor=null`；翻页期间新增/更新其他行不会造成已返回根节点重复或漏项。无委派时返回 `{"session_id","roots":[],"has_more":false,"next_cursor":null}`。
- `GET /api/delegations/{id}/tree`（S5-4a，#110）：只读返回该 delegation 所属**整棵** `root_delegation_id` 树（depth <= 3），owner-scoped；`id` 格式非法返回 `400 invalid_delegation`，不存在或属于其他账号返回 `404 not_found`；鉴权与 `GET /api/delegations/{id}` 一致（Cookie 会话按 owner capability `Delegation`，Bearer 需要 `delegation` + `read_targets`）。响应为 `{"root_delegation_id":"dlg_...","tree":<node>}`，从任意子节点查询都解析到同一 root 完整树。
- 树节点 `<node>` 复用 `GET /api/delegations/{id}` 的详情字段（含 `state`、`result_delivery_state`、`result_summary`、`error_code`、`next_action`、`target_snapshot`、`controller_kind/controller_id/controller_epoch`、`child_session_id`/`child_request_id`、时间戳等；`references` 仍仅在含 `files` scope 或浏览器会话时返回，Bearer 缺 `files` 时省略该键；不返回 task 文本、幂等 key、指纹、request key、token secret、原生标识或 stderr/诊断），并额外提供只读 `queued_supplements`、`cancel_operations` 与 `children`：
  - `queued_supplements`：仅该 delegation 行的队列项，按 `seq ASC` FIFO 返回，元素字段固定为 `queue_id`、`seq`、`state`、`text`、`controller_epoch`、`error_code`、`materialized_request_id`、`created_at`、`updated_at`（不返回 `idempotency_key`、`controller_id` 等内部字段）；写入路径对同一 delegation 的活跃队列限制为最多 16 条，历史行保持 FIFO 全量只读投影。
  - `cancel_operations`：与该 delegation 关联的取消操作（同一 owner、同一 `root_delegation_id` 下 `target_delegation_id` 等于该节点，或 `cancel_operation_targets.delegation_id` 命中该节点），按 `created_at DESC, cancel_id DESC` 最多返回最近 20 条（表可增长，超出部分截断）；元素字段为 `cancel_id`、`scope`、`status`、`expected_controller_epoch`、`error_code`（当前 `cancel_operations` 表无该列，固定 `null`）、`created_at`、`updated_at`、`targets`；`targets` 按 `delegation_id ASC` 稳定排序，仅含该 owner 的 `delegation_id` 与 `outcome`（不返回 target 的 `error_code` 或 `idempotency_key`）。
  - `children`：子节点数组，按 `created_at ASC, id ASC` 稳定排序；叶子节点为 `[]`；防御性限制深度 <= 3 并阻断环路/重复节点。无队列/取消/孩子时对应字段为 `[]`。两条只读端点使用 SQLite 只读事务与绑定参数查询（批量按 root 取子树/队列/取消行，避免逐节点无界 N+1），不写库、不追加事件、不探测目标、不下发 Daemon 帧、不重试或推进状态；错误响应只返回统一错误码，不泄漏 SQL/路径/内部诊断。GLOSSARY 无新增术语（词表 N/A）。
- Daemon WSS 委派帧：支持 13 个严格 `deny_unknown_fields` 委派帧（原有 11 帧加上 #195 新增的 `delegation_target_resolve`/`delegation_target_resolved`）；新 `delegation_target_resolve` 由 Server 从可信 WSS 连接绑定环境/代次/系统账号并返回 `delegation_target_resolved`（限流 429 时携带 `error:"limit_exceeded"` 与 `retry_after_secs:u64`），旧 `delegation_call(delegate_task)` 支持 `target` 与 `target_handle` 二选一并在限流时严格返回旧 `delegation_result { ok:false, error:"limit_exceeded" }`（不带 `retry_after_secs`）；`delegation_call(resolve_delegation)`（S5 #210，详见 [ADR-0031](../../docs/adr/0031-delegation-uncertain-lookup.md)）提供受认证父 Daemon 只读查询：先执行只读 `connection_generation` 检查（旧代次始终静默丢弃），再在任何 owner/session/DB 访问前获取每连接 Resolve 预算（最多 4 并发、每秒最多 30 次，超限返回 `limit_exceeded`，所有成功/错误/早退/取消/panic/断连路径释放并清理，不跨 generation 复用）；在单一 database mutex 与 SQLite read transaction 内经专用只读 helper `authorize_and_find_delegation_for_resolve` 原子完成环境 owner/account 派生、`environment_identities` 活跃校验、owner `delegation` capability 校验、parent session 归属与环境校验，以及命中既有 `idx_delegations_idempotency`（不改 schema v12/DDL/索引）的 delegation 查询（强制 `caller_kind='parent_session'`、`caller_id=parent_session_id`、非 NULL 当前认证 `parent_environment_id`、`chat_sessions EXISTS` 与 64 位小写 SHA-256 R1 `fingerprint` 常量时间比对），并在发送前复核 live `connection_generation`（失效静默丢弃）；命中返回 `ok:true, error:null`（含 `uncertain`/`failed` 投影不降级，`uncertain` 附 `next_action:"get_delegation"`），同 scope 指纹不符返回 `idempotency_conflict`（不泄漏 ID/摘要/指纹），跨账号/跨环境/未知或已删 parent/HTTP 起源行统一返回 `not_found`，纯读零写零 submit；严格解析失败（畸形 JSON、未知/重复字段、类型错误、未知 action）保持静默丢弃、连接不关且零 DB；每连接使用有界 Resolve 输出队列（最多 8 条 / 128 KiB，超限确定性关闭连接 `4429 resolve_queue_full` 并停止限流器，保留写超时与断连清理）；`send_bounded_delegation_result` / `send_bounded_resolve_result` 保留 `limit_exceeded`/`frame_too_large` 并将其他结果结构校验错误降级为 `internal_error`；**缩小威胁模型与残余风险（Follow-up #215）**：Server 不持有也不新增 parent-session 凭据，不提供同账号同环境兄弟 parent 的 Server 级凭据隔离，该隔离（parent binding、recovery tuple 隔离、工具可见性与同环境兄弟 parent 拒绝测试）由 #107 bridge 承接并跟踪于 #215；父侧 `delegation_call` 核对父环境与父会话归属及活跃代次，`delegate_task` 同步等待超时后收敛返回有界 `uncertain` 句柄；子终态按单次写入投影到父会话 `chat_events`（事件 ID `<delegation_id>:result`），绝不覆写已结算终态。恢复采用保守 profile：每条 Daemon WSS 连接最多一轮不可复用的委派同步 round，仅在存在 expected cursor 时按 `target_connection_generation ASC, updated_at ASC, id ASC` 选最多 512 个非终态 cursor（`submitting`/`running`/`waiting`/`uncertain`）发送 `delegation_sync_request`（`sync_round_id` 为合法 delegation id，如 `dsync_<24hex>`；空集合不发 request、不建 round、不发空 done；委派 cursor 绝不触发 `daemon_ready.sync_required`，该标志只由普通聊天 `sync_cursors` 决定）；超出行留待后续连接，round 超时使用协议常量 `DEFAULT_SYNC_WAIT_TIMEOUT_SECS=30`（上限 60）并将当前代次仍非终态的行收敛为 `uncertain(sync_wait_timeout)`，同时作废 context。连接 teardown 对匹配 `target_connection_generation` 的当前代次非终态行写 `uncertain(target_disconnected)`，不污染被 4409 替换的新代次。未协商首轮回执时，`delegation_sync_done` 只接受当前 round 精确匹配 expected 的 `needs_verification`（wire 六枚举原因；`synced`/缺失/额外/重复/final 前 done 均拒绝且零写入），只有该 done 可在同一 `IMMEDIATE` 事务内原子推进新 generation（回滚时 generation 与 lifecycle 一起回滚），并保留 `supports_delegation` 能力缓存更新；`done(needs_verification)` 写一次脱敏 `verification_required`、绝不写父结果，已 `uncertain` 的行保留更具体的原因，不重复写验证事件。推进代次时，同一事务封口旧代次的未决取消目标和专属停止标记，即使旧连接稍后才清理，新代次的 ACK 也不能结算旧操作。同代次同步保留原有取消状态，`submitting + child_confirmed=true` 先物化 child session 再单条 UPDATE 同时写入 `state='uncertain'`、`child_session_id`、`child_confirmed_at` 等字段满足 DB CHECK。生产 `delegation_sync_batch` 无条件零 ACK、零写入（即使带 `verified_delegation_id`）；普通 `delegation_event` 固定按 generation/binding → 512 行窗口 exact duplicate（窗口内完全重复仍精确 ACK，含终态或 `uncertain` 行）→ 严格 `last_daemon_seq+1` 连续 → terminal 单调 → lifecycle `uncertain` guard 的单事务顺序处理，提交后才 ACK；过窗/缺口/回退/冲突零 ACK 零写入，lifecycle `uncertain` 下新的普通事件零写入、不推进高水位、零 ACK 且禁止清除 uncertain。

连接声明 `delegation_receipt_v1` 后，Server 可在 `delegation_sync_request` 中指定 `receipts: true`。本轮 `synced` 须携带原首轮回执，核实授权环境、系统账号、实例、父子会话、子请求、委派号和更高的连接代次后，在同一事务中记录终态。已结算的结果不覆写。父会话沿用原结果号，无法证明时仍待核对。没有新数据库表或自动重派。

### 邀请与运行环境目录（浏览器会话）

以下浏览器写操作都需要登录会话、同源 `Origin` 和匹配的 `X-CSRF-Token`，否则分别返回 `401` / `403`。

- `POST /api/pairing/invitations`：创建短期随机邀请（默认 300 秒）。`201` 返回 `{ "invitation": { "id", "status": "pending", "created_at", "expires_at" }, "code": "<256-bit>" }`。邀请代码只在这次响应返回；数据库只保存 SHA-256 哈希，后续列表、日志和 URL 都不会出现代码。
- `GET /api/pairing`：列出邀请状态与候选信息：`id`、`status`（`pending` / `claimed` / `approved` / `expired` / `consumed` / `rejected`）、`device_name`、`system_account`、`created_at`、`expires_at`、`environment_id`。
- `POST /api/pairing/{id}/approve`：只允许批准未过期且已被 Daemon 认领的邀请。批准后仍需 Daemon 在邀请有效期内完成交换；`409 {"error":"invitation_expired"}` 或 `409 {"error":"invitation_unavailable"}` 不授予身份。
- `POST /api/pairing/{id}/reject`：拒绝未完成邀请；拒绝后不能批准或完成，`approve`/`complete` 均返回 `409`。
- `GET /api/environments`：只返回当前登录账号创建配对邀请并完成接入的运行环境目录，每项包含 `id`、`name`、`device_name`、`system_account`、`status`（`online` / `offline` / `revoked`）、`schedulable`。同一设备的不同系统账号、不同设备的同名账号各有独立的稳定 `id`；目录与邀请列表均按当前登录账号隔离（仅该账号创建的配对邀请/已消费邀请），来自同一数据库的 `environments`、`environment_identities` 与 `pairing_invitations`；每项包含 `connection_generation`（在线连接代次，离线为 `null`），连接替换时通过 WSS 目录更新推送。
- `POST /api/environments/{id}/revoke`：仅允许当前登录账号撤销其配对邀请所属的运行环境（同事务校验归属；其他账号返回 `404 not_found` 且不影响连接与等待请求）；本人撤销幂等，数据库撤销与 Broker/Presence 失效在同一代次门锁内完成，失败保留原连接。立即关闭当前在线 Daemon 连接（关闭码 `4403`）、拒绝新连接和重连，目录更新为 `revoked` 且不可调度；其他环境（包括同设备其他账号）不受影响。
- `GET /api/environments/{id}/schedulability`：返回 `{ "environment_id", "status", "schedulable" }`；只有当前活跃连接身份为 `online` 时为 `true`，`offline`/`revoked` 为 `false`。该检查是后续调度（#13）复用的权限 seam，当前不提供任何工具执行入口。
- `GET /api/environments/{id}/instances`：只允许查询当前登录账号可见（由该账号创建的已消费配对邀请所对应）、身份 `active` 且在线（存在当前活跃 Daemon 连接）的运行环境；未获准环境与不存在环境一样返回 `404 not_found` 且不会转发给任何 Daemon。通过该环境的当前 Daemon WSS 请求实际实例目录，返回 `{ "environment": { "id", "device_name", "system_account", "connection_generation" }, "instances": [{ "id", "tool", "tool_label", "system_account", "status" }] }`。Server 核对每个实例标识格式合法且不重复、工具为内置工具 `opencode` / `codex` / `hermes` 且标签与共享表一致、实例 `system_account` 与已配对记录一致；`status` 为实际探测的 `available`、`not_installed` 或 `tool_unavailable`。离线/已撤销分别返回 `409 environment_offline` / `environment_revoked`，无 Daemon 连接返回 `503 target_unavailable`；并发准入或 Daemon `concurrency_limit_exceeded` 返回 `429 concurrency_limit_exceeded`。
- `POST /api/environments/{id}/target/check`：需要登录、同源 `Origin` 与匹配 `X-CSRF-Token`，请求体 `{ "instance_id", "directory", "connection_generation" }`（`connection_generation` 必填正整数，缺失/非法返回 `400 invalid_target`）。`instance_id` 必须是合法的单个普通标识（1-64 位字母、数字、`.`、`_`、`-`，不能是 `.` 或 `..`），否则返回 `400 invalid_target`；`directory` 全空白、超过 4096 字符或含控制字符返回 `422 invalid_directory`，其余只判断非空、不做去除空格的改写，原样发送并绑定。Server 把 `request_id`、`environment_id`、`instance_id`、`directory` 一起发给该环境当前 Daemon 连接并核对逐项回显；返回 `{ "target": { "environment_id", "instance_id", "directory", "canonical_directory", "connection_generation" }, "models": [{ "provider_id", "id", "name", "variants", "tools" }] }`。错误映射为 `400 invalid_target`、`404 instance_not_found`（含实例配置账号不匹配）、`422 invalid_directory`、`409 tool_not_installed` / `tool_unavailable` / `login_unavailable` / `environment_offline` / `environment_revoked` / `execution_account_mismatch` / `execution_account_unavailable`、`429 rate_limited` / `concurrency_limit_exceeded`、`502 query_failed` / `target_mismatch`、`503 target_unavailable` / `504 target_timeout`。目标探测全局最多 128 个在途请求，每个连接 `check_directory` 上限 16、`list_instances` 独立快车道上限 4，出站目标队列上限 32、独立目标取消队列上限 32；在途超限或出站队列满时立即 fail-fast 返回 `429 concurrency_limit_exceeded` 且不清空已确认的实例能力缓存；`resolve_authoritative_target` 对同类容量拒绝映射为 `429 limit_exceeded` + `Retry-After: 1`（仅推进目录指针失效，不清空实例能力）。仅已开始写出的目标请求被取消或超时才会经独立高优先队列发送 `target_cancel` 控制帧，尚未写出直接丢弃；离线与代次不匹配校验始终先于并发许可。HTTP/Bot 探测路径先核对请求/响应身份绑定，再统一处理异常投影与内容校验：跨工具投影与 `PresentInvalid` 一样无论 `ok` 与否都 fail-closed 置 `blocked`，同响应内缺失规范目录或非法交互字段也不能掩盖异常投影；普通失败清理不得解除既有 `blocked`（仅符合契约的新有效实例答案可解除），普通 `429 concurrency_limit_exceeded`（无能力投影）保留健康已确认能力。Presence 与 Broker 的代次注册/释放/撤销与请求登记共享同一代次门锁，连接替换、断开或撤销时等待中的请求立即失败并发出失效通知；撤销还直接失效 Broker 连接而不依赖 handler 退出。目标查询与聊天下发共用同一 Daemon WSS 与统一发送路径：出站队列项携带请求标识与连接代次，发送 future 每次推进时在共享同步代次门锁内核对 Presence/Broker 当前代次、连接失效与尚未开始写入时的请求取消/等待状态，并在同一临界区轮询一次发送，返回 Pending 即释放门锁；尚未开始写入（尚未 poll 过发送 future）的请求在取消/失效时直接丢弃；一旦已开始写入（已 poll 过发送 future，帧可能已进入 WebSocket 编码缓冲），由连接循环持有至写入完成，HTTP 等待者取消或目标请求超时不再终止共享连接，也不会连带取消其他会话任务；仅连接替换/环境撤销/失效通知、真实发送失败或有界写入期限（5 秒）超时终止连接并释放代次，之后不再复用该 socket，旧未写出帧不会经后续 socket 操作刷出；等待方取消的清理同样先取得该代次门锁（统一锁顺序：代次门锁 → 等待表锁），超时借用接收方以保持生命周期有序，因此取消与发送推进不能交错。Daemon 连接使用独立读取循环与写入循环，写入因背压 Pending 时仍持续处理同一 socket 的响应/ACK/事件与心跳存活；心跳与关闭控制帧同样受有界写入期限约束。Server 对模型目录核对 `(provider_id, id)` 唯一性，模型 `name` 与 `variants` 的非空/去首尾空白/长度/控制字符/重复规则，并核对规范目录非空、为绝对路径且不含控制字符，异常返回 `502 target_mismatch`；Server 从配对记录读取 `record.system_account` 作为 `expected_system_account` 填入所有实例列表与目录校验的 Daemon 请求（不接受浏览器指定），Daemon 在探测前核对 Server 预期、本地配对与实际有效 UID 账号三者一致；Broker 在代次门锁与登记/入队临界区内核对 Presence、Broker 与预期代次，不匹配返回 `409 target_generation_mismatch` 且不转发；响应中的 `connection_generation` 始终取请求实际代次（不重读当前代次）；日志只记录不透明环境/请求标识、已校验实例标识、动作与白名单结果类别，不记录目录、未经约束的上游错误文本或凭据。共享帧与绑定细节见 [ADR-0015](../../docs/adr/0015-target-selection.md)。

### 根会话标题、置顶与归档（浏览器会话）

登录浏览器在 `GET /api/sessions`、`GET /api/bots/{id}/sessions` 和 `POST /api/sessions` 的成功回执中可以读取根会话的 `organization`。缺省值为 `{"title":null,"pinned":false,"archived":false,"revision":0}`。子会话和 Bearer 响应省略该字段。标题只用于展示和搜索，不进入消息、Bot 快照或模型上下文。

带同源 Origin 和 CSRF 的 `POST /api/sessions/{id}/title` 接受 `{"title":"发布准备","expected_revision":0}`，成功返回 `200 {"title":"发布准备","revision":1}`。标题不得包含控制字符，去除两端空白后最多 80 个 Unicode 标量，空串清空标题。非空标题须包含可见内容，不能仅用零宽字符等遮住摘要。非法输入返回 400，非本人会话、未知会话和子会话返回 404。旧修订返回 `409 revision_conflict`，须重读目录并确认后再提交。

同源浏览器带 CSRF 向 `POST /api/sessions/{id}/pinned` 提交 `{"pinned":true,"expected_revision":1}`，成功返回 `200 {"pinned":true,"revision":2}`。取消置顶提交 `false`。每次仅写目标布尔值，缺少字段、类型不符或夹带其他字段均返回 400。权限和冲突规则同标题。三项共用修订号，均不改活动时间、待办和 Server 目录顺序。

同源浏览器带 CSRF 向 `POST /api/sessions/{id}/archived` 提交 `{"archived":true,"expected_revision":2}`，成功返回 `200 {"archived":true,"revision":3}`。格式和权限规则同置顶。在同一写事务中先核对修订，再核对会话最新请求已成功或中断，且没有未结束请求、待核对记录或未结算交互。旧修订返回 `409 revision_conflict`，活动不符返回 `409 session_not_ended`。移回时提交 `false`，只需通过修订和权限核对。归档不删除数据、不停止工作，Server 继续返回所有会话和活动摘要。

### 会话活动（浏览器会话）

同源登录浏览器通过 `GET /api/session-activity` 一次读取当前账号在 `GET /api/sessions` 中可见的会话活动。成功返回 `200` 和 `{"items":[]}`，按最近活动时间倒序，同秒按会话 ID 升序。响应使用 `Cache-Control: no-store`。未登录返回 `401`，有效 Bearer 或跨源访问返回 `403`，读取失败返回 `500`。

每项包含 `session_id`、`updated_at`（Unix 秒）、`phase`（`waiting`、`running`、`completed`、`failed`、`interrupted`、`idle` 或 `unknown`）、`pending`、`processing_count` 和 `needs_verification`。只收到提交回执时状态为 `unknown`。已领取的交互只计入处理中，结果不确定时应先核对详情。离线时不列出可处理项，断线本身不会结束会话。

`pending` 按创建时间、交互 ID 升序列出当前轮可处理的 `interaction_id` 和 `kind`（`permission` 或 `question`）。提问必须能取消或能合法提交所有必填项，才会列入待办。仅当前浏览器控制者可见子会话待办，子项还含 `delegation_id`、`parent_session_id` 和 `controller_epoch`。回复前须重读树和详情，核实控制者及代次后沿用原回复接口的 `X-Controller-Epoch`。详见 [ADR-0032](../../docs/adr/0032-session-activity.md)。

当前轮存在仅缺实例能力证明的交互时，摘要会标记 `needs_verification`，并附加可选的 `capability_checks` 数组。每项沿用待办字段并带 `connection_generation`，不计入 `pending`。读取列表不会触发目标探测。

同源登录浏览器可带 `X-CSRF-Token` 和 `{"connection_generation": 2}`（用摘要给出的代次）向 `POST /api/sessions/{id}/interactions/{interaction_id}/check` 发起只读核对。子会话另带 `X-Controller-Epoch`。按会话绑定的实例、目录和模型复用下述探测，结果只用于该会话的交互。代次不符返回 `409`。返回 `204` 只表示核对请求结束，交互可能仍不可用或已被处理。客户端重新读取摘要和详情后才可显示操作，答复仍走原接口。

Daemon 重连时，若同步确认原活跃请求仍有可处理的待办，但尚缺本代次实例能力证明，Server 会在后台用已有的 `check_directory` 核对绑定目标。同一连接下，相同实例和目录共用探测。只有模型目录为空时才会在约 1.2 秒和再过 2.2 秒后各补查一次。核对不阻塞同步。只有账号、目录、模型和代次匹配且工具明确支持时，原会话才能恢复相应交互。会话声明只能收窄实例能力。会话明确支持的待办仍须核对实例，同一目标可以共用有效的核对结果。后续实例检查即使未声明能力，也会使先前的恢复结果及尚在途的核对失效，晚到的同步分片同样不能复用。每次核对前都要确认该目标仍有待处理的有效交互。不会自动批准、拒绝或补发决定，已领取或结果不明的交互不会回到待办。

### Web 直聊（浏览器会话）

详见 [ADR-0016](../../docs/adr/0016-web-direct-chat.md)。以下接口支持浏览器会话；外部 Bearer 按上节 scope 表进入对应读写入口。浏览器写接口同时要求同源 `Origin` 与匹配的 `X-CSRF-Token`，Bearer 写接口不使用 Cookie/CSRF。

- `GET /api/sessions`：只列出当前登录账号且至少含一条非 `failed` 请求的会话（按更新时间倒序；仅失败请求的 ghost 会话保留用于幂等但不列出），含会话/环境/设备/账号/实例/目录/模型与首条消息文本，不生成猜测标题；不保存/返回原生会话标识（映射只留在运行环境 Daemon 本地 SQLite）。
- 会话详情中的归属、请求状态和事件来自同一个 SQLite 读取事务。Daemon WSS 的消息和单帧上限均为 3 MiB + 4 KiB，允许单条 512 KiB 的回复文本经过 JSON 转义。浏览器入站限制保持 64 KiB。
- `GET /api/sessions/{id}`：返回当前账号拥有的会话、请求列表（含状态 `submitting`/`accepted`/`failed`/`uncertain`）、同一读取事务中的权威 `interactions` 与**有界最近一页**白名单事件历史；非所属账号与不存在一样返回 `404 not_found`。事件页默认最多 200 条（按 `seq` 升序），响应字段包含 `events`、`latest_seq`（该会话已持久化的最大序号）、`last_seq`（本页最后一条事件的序号，空页为 0）、`has_more`（在返回页之前是否还有更早事件）与 `next_cursor`（向前取更早页时传给 `before_seq` 的序号；没有更早页为 `null`）。同一读取事务还返回 `pending_interaction_count`（包含 `pending/claimed/uncertain`）、`active_request_id`、`stop_pending`、`needs_verification`、`verification_reason`、`continuation_available`、`continuation_unavailable_reason` 与 `target_capabilities`（`interactions` + 兼容布尔 `supports_interrupt` + 三态 `interrupt_capability: supported/unsupported/unknown`；无当前代次或当前代次尚无权威中断能力声明时为 `unknown`，布尔保持 `false`，停止门控仍 fail-closed）。重连同步（`chat_sync_request` / `chat_sync_batch` / `chat_sync_done` / `chat_event_ack`）与实时事件均在共享代次门锁内按 `(session_id, daemon_seq)` 和 `(session_id, event_id)` 严格幂等去重：重复补发只有 kind 与规范化 payload 完全一致才算 Duplicate，不同内容拒绝且不发送清理 ACK；`chat_event_ack` 只确认精确事件，最高持久化序号只作为重放游标；旧代次和跨环境帧一律拒绝；`chat_sync_done` 仅把仍在 Daemon 挂起的 `pending` 交互重绑到当前代次，绝不回退已结算或 `uncertain` 交互；无法确认的轮次记录 `needs_verification` 并保守写入 `terminal(incomplete, error: "needs_verification")`；续聊因映射缺失或绑定漂移被拒时返回 `409`（`session_mapping_missing`/`session_binding_changed`）并持久化独立不可续聊原因。详见 [ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md)。
  - 重连同步时，`synced` 不代表已探测实例。旧式状态没有 `capabilities` 投影时，Server 刷新实例兼容字段。省略 `supports_interrupt` 会清除旧的中断能力，详情返回 `unknown`，显式 `false` 返回 `unsupported`。带投影的状态只收窄对应会话的能力。`needs_verification` 仍返回 `unknown`。未确认和明确不支持时均返回 `supports_interrupt: false`，拒绝停止且不下发 `chat_stop`。详见 [ADR-0018](../../docs/adr/0018-stop-status.md)。
- 已登录浏览器读取上述会话详情时，顶层还会返回 `is_delegation_child`。Server 在核对会话归属的同一读事务中检查已确认的子会话关系，供 Web 判断是否显示根会话的委派入口。未找到或无权查看的会话仍返回 404，Bearer 响应不增加此字段。该标记不授予委派权限。
- `GET /api/sessions/{id}/events`：按 `seq` 查询当前账号拥有会话的事件页，跨账号/未知会话与详情一致返回 `404 not_found`，未登录返回 `401`。查询参数：`after_seq=<非负整数>` 增量读取 `seq > after_seq` 的事件（升序），`before_seq=<正整数>` 向前读取 `seq < before_seq` 的事件（取最近的至多 `limit` 条并按 `seq` 升序返回），两者不能同时提供且不能重复；不传游标时返回最近一页。`limit` 默认 200、合法范围 `1..=500`，越界、非整数或重复参数返回 `400 {"error":"invalid_limit"}`，非法/重复/冲突游标返回 `400 {"error":"invalid_cursor"}`，未知查询参数返回 `400 {"error":"invalid_query"}`。响应为 `{ "session_id", "events", "latest_seq", "last_seq", "has_more", "next_cursor" }`：`has_more` 表示当前方向上是否还有下一页；`next_cursor` 在本页存在下一页时作为同方向下一次请求的游标（`after_seq` 方向为本页最后一条 `seq`，`before_seq`/默认方向为本页第一条 `seq`），否则为 `null`；`last_seq` 是本页最后一条事件序号（空页为 0）。分页读取、归属校验与 `latest_seq` 在一次 SQLite 读取事务内完成，单次响应事件数始终不超过 `limit`。
- `GET /api/requests/{id}`：只读返回当前 owner 的权威 request-state、会话/环境、当前连接代次、`needs_verification` 和 `continuation_available`。它复用现有 `read_targets` scope 与 Store 查询栈，不触发批准、重发、切换账号或扩大 scope。
- `GET /api/sessions/{id}/files/tree` 与 `GET /api/sessions/{id}/files/read`：只读查询已授权会话绑定工作区内的有限深度目录树或常规文本文件（详见 [ADR-0022](../../docs/adr/0022-safe-workspace-file-access.md)）。浏览器会话凭登录 Cookie 访问；外部 Bearer 必须具备有效 `files` scope，缺失返回 `403 forbidden`，Bearer 与 Cookie 冲突返回 `401 bearer_cookie_conflict`，跨账号或未知会话返回 `404 not_found`（`binding: null`）。查询参数：`expected_generation`（必填正整数，与当前活跃 Daemon 连接代次比对，不符返回 `409 generation_mismatch`）、`path`（目录树可选且默认 `""`，读取必填非空相对路径）、`depth`（仅目录树可选，`1..=8`，默认 `8`）；任何未知/重复参数（含尝试覆写 `root`/`environment_id`/`instance_id`/`system_account`）返回 `400 invalid_query`。Server 严格使用持久化 `chat_sessions` 与配对记录构造七维绑定（`account`/`session_id`/`environment_id`/`instance_id`/`system_account`/`connection_generation`/`root`），前置拒绝路径穿越（`400 invalid_path`）与任意 `.git` 组件（`403 git_path_forbidden`），在 `TargetBroker` 共享 `generation_gate` 下执行每会话最多 4 个并发（`429 concurrency_limit_exceeded`）与 5 秒超时（`504 timeout`），请求取消或超时只清理该 `request_id` 并丢弃迟到响应。响应采用统一 `FileEnvelope`（`request_id`/`action`/`ok`/`binding`/`path`/`complete`/`truncated`/`truncation_reason`/`content_kind`/`nodes`/`content`/`size_bytes`/`digest`/`error`），仅完整 UTF-8 文本返回 SHA-256 `digest`，不启动 Agent 且不写文件。
- `GET /api/sessions/{id}/git/status` 与 `GET /api/sessions/{id}/git/diff`：只读查询已授权会话绑定工作区的 Git 状态与固定基线 diff（详见 [ADR-0023](../../docs/adr/0023-safe-readonly-git-access.md)）。复用 S3-1 的 `files` scope 检查、七维 `FileSessionBinding`、跨账号 `404 not_found`（`binding: null`）、每会话 4 并发与 5 秒超时丢弃迟到响应机制。`git/status` 仅接受必填正整数 `expected_generation`；`git/diff` 接受 `expected_generation`、可选 `scope`（`staged` | `unstaged`，默认 `unstaged`，对应固定基线 `head_to_index` / `index_to_worktree`）与可选相对 `path`（前置拒绝路径穿越与 `.git` 组件），拒绝未知/重复或覆写绑定/基线的参数（`400 invalid_query`）。响应采用复用公共信封字段的 `GitEnvelope`，返回 `repo`、`status_entries`（含 `staged`/`unstaged`/`untracked`/`renamed`/`binary`/`submodule`/`invalid_utf8`）、`baseline`、`content` 与完整 UTF-8 diff 的 SHA-256 `digest`（截断/二进制/无效 UTF-8/`git_status`/错误均为 `null`）；Daemon 侧错误按白名单映射（`not_a_git_repository` 422、`git_metadata_outside_root` 403、`git_config_forbidden` 403、`invalid_git_metadata` 422、`git_unavailable` 503、`git_failed` 422），未通过校验的响应返回 `502 target_mismatch`。
- `POST /api/sessions/{id}/stop`：需要登录、同源 Origin 与 CSRF，body 为 `{connection_generation}`。Server 校验账号归属（跨账号/未知会话统一 `404`）、环境在线/活跃、当前连接代次、实例 `supports_interrupt` 与存在无终态的 `accepted` 活跃请求；环境离线/撤销/不可用返回 `409 environment_*`，代次过期返回 `409 target_generation_mismatch`，无中断能力返回 `422 interrupt_unsupported`，无活跃轮次返回 `409 no_active_turn`，均不下发帧也不伪造中断。通过后在现有 `chat_events` 追加 Server 权威 `stop_requested` 事件（不升级 schema）并向同账号 WSS 广播，经 Broker 代次门锁发送绑定 `request_id/session_id/environment_id/connection_generation/expected_system_account` 的 `chat_stop` 并等待 `chat_stop_ack`；停止标记一旦持久化并入队，出站帧由连接写循环独立持有（浏览器取消/刷新只结束等待而不丢弃帧，仅代次替换、撤销或真实传输故障中止）；重复点击幂等返回 `202 {state:"stop_requested", request_id}` 且不重复入队。ACK 只确认已收到/已转交，不把状态改写为 `interrupted`；只有 Daemon 上报且通过白名单校验的 `terminal(interrupted)` 才持久化并广播，自然完成/失败先到时保持 `succeeded`/`failed`，终态同时将未结算交互收敛为 `expired`。ACK 拒绝或发送失败追加 `stop_failed` 清除待确认状态；传输超时保留 `stop_requested` 等待权威终态。对于 `#114` 委派 `current_turn` 的专属 `cancel:{cancel_id}:stop_requested` 标记，等待超时后同一连接代次到达合法 `chat_stop_ack` 时按单调方向迟到收敛：`Accepted` 仅将目标由 `unconfirmed(cancel_unconfirmed)` 升为 `cancelling`（不伪造终态），拒绝类 ACK（`Failed`/`Unauthorized`/`Conflict`/`NotActive`）将目标收敛为 `failed` 并仅单点写入专属 `cancel:{cancel_id}:stop_failed` 事件（迟到 `NotActive` 与在途生命周期分支隔离，统一落 `failed(invalid_state_transition)` 与 `stop_failed("not_active")`，绝不写成 `unconfirmed(delegation_uncertain)`）；同代次合法 ACK 在唤醒等待者前就由本次注册保留首帧。等待者正常收到 ACK 时直接结算，若超时先发生，独立任务在超时事务提交后核对原 `cancel_id` 和委派 ID，再消费备份。后续帧不能抢先落库，已投递的 ACK 不会再按会话和轮次查找新操作，普通停止也不会把拒绝传给后续取消。已派发 `current_turn` 的派发与超时结算/已匹配 ACK 消费由独立于 HTTP 等待者的任务收尾，HTTP 等待被取消仍完成结算且无重复事件、广播或通知；本次交接与 HTTP 结算的同目标 `delegation_updates` 合并为恰好一次，独立迟到 ACK 仍按实际更新通知一次，重复帧零通知；交接消费的第二事务写失败整事务回滚并显式返回 `500 internal_error`（无部分写入或虚假广播），独立迟到入口记录脱敏错误类别。跨代次、错系统账号、错 `request_id`、标记不再活跃、普通 ADR-0018 `event_id IS NULL` 停止标记及其他非 `unconfirmed(cancel_unconfirmed)` 状态一律 no-op（0 写 0 广播）。终态错误类别白名单包含 `rate_limited`/`quota_exhausted`，Server 不自动重试或切换账号/模型。详见 [ADR-0018](../../docs/adr/0018-stop-status.md)。
- `POST /api/sessions/{id}/interactions/{interaction_id}/reply`：需要登录、同源 Origin 与 CSRF，body 为 `{decision, answer?, message?}`。Server 校验账号/会话/请求/环境/当前代次、实例能力与脱敏规格快照，在 IMMEDIATE 事务中以 `pending → claimed` 条件更新保证多客户端仅一个赢家，再发送 `chat_interaction_reply`；赢家返回 `202 {state:"claimed"}`，竞争输家、重复/过期/终态/旧代次返回 409，非法决定/答案/不支持能力返回 422，跨账号/跨会话/未知交互返回 404。claimed/resolved 事件向同账号浏览器 WSS 广播；匹配 ACK 后按白名单 outcome 结算，20 秒超时或传输结果不明为 uncertain，绝不回退 pending 或伪装已授权。自由文本回答不持久化，详情只保留选项 label 或自定义回答字符数。详见 [ADR-0017](../../docs/adr/0017-interaction-approval.md)。
- `POST /api/sessions`：发送首条消息或续聊。首条消息请求体包含 `request_id`、`environment_id`、`instance_id`、`directory`、`canonical_directory`、`connection_generation`、`model {provider_id,id,variant}`、`text`；续聊包含 `request_id`、`session_id`、`connection_generation`、`text`。`request_id` 为浏览器生成、16–128 位字母数字/`-`/`_` 的稳定请求标识。Server 在发送边界再次核对环境归属、身份 `active`、在线、连接代次与目标格式，通过当前代次门锁向 Daemon 发送 `chat_submit` 并等待 `chat_ack`；所有已有请求分支及首次续聊带 `session_id` 的请求均核对文本、会话与提供的完整目标绑定，不一致返回 `409 request_conflict`、不创建请求记录且不下发；接受后返回 `202`（同一 `request_id` 重传返回同一条持久化会话/请求且不重复下发），确定失败返回 `state: "failed"`，提交中返回 `state: "submitting"`，`uncertain` 经条件更新只允许一个重试者重新下发；Daemon 返回 `request_in_progress` 或 `request_unverified` 时按 `uncertain` 结构化返回并保留请求 ID，ACK 的会话绑定错误由 Broker 统一按 `target_mismatch` 保持不确定，Broker 并校验 ACK 的 `ok`/`error` 组合（缺失/未知错误或矛盾字段归 `InvalidResponse` 保持不确定）；每次下发分配独立 `attempt_id`，状态转换与取消收尾同时校验该标识；仅在确认请求已离开本次 `submitting` 状态后才解除取消守卫职责，其他异常返回路径按当前 attempt 条件收尾为 `uncertain`，收尾失败记录安全类别 `request_settlement_failed` 并返回结构化 uncertain；HTTP 等待任务被取消时只把属于同一 attempt 且仍 `submitting` 的请求条件更新为 `uncertain(request_cancelled)`；状态条件更新未命中时重读持久状态，禁止 `accepted` 被迟到失败/超时或旧 attempt guard 覆盖；Server 维护活动下发尝试集合，存储恢复后同 ID 重传若旧 attempt 已退出则按 `request_id + attempt_id + submitting` 条件收敛为 uncertain 再走唯一重试权，禁止按时间重新下发活跃请求；已开始写入 WSS 的聊天下发与目标查询统一由连接循环独立持有，浏览器取消只结束等待而不中止连接（撤销/代次失效/真实发送故障或有界写入超时仍中止）；独立读取循环保证写入 Pending 期间仍可处理 ACK/响应/事件。Server 校验终态组合语义（succeeded 必须无 error），并拒绝已产生终态后的矛盾/重复终态；认证/环境/会话/请求/代次校验通过的 Daemon 执行事件在同一事务内将对应 submitting/uncertain 请求条件更新为 accepted 并清除提交错误，绝不覆盖 failed，已 accepted 不可降级。进程重启后 `serve` 在监听前原子将遗留 `submitting` 请求与 `claimed` 审批收敛为 `uncertain(server_restarted)`（见 [ADR-0020](../../docs/adr/0020-server-recovery-reconnect-sync.md)）；运行中仅在确认旧 attempt 无活动执行者后于同 ID 重传时条件收敛。Server 按持久化请求顺序决定 `allow_create_session` 并通过协议下发，续聊缺失本地映射时 Daemon 返回 `session_mapping_missing`。Server 只接受经认证的当前 Daemon 连接代次发出、环境/会话/请求关联一致且请求非 `failed` 的白名单 `chat_event`，先校验标识格式再写日志，持久化后推送给会话所属账号的浏览器 WSS；广播 lag 时发 `chat_resync`；断流/未知事件不能变成成功。日志只记录不透明请求/会话/环境标识、实例标识与白名单结果/错误类别，不记录文本、目录或凭据。
- **委派首轮待办**　独立 HTTPS 服务仅为本人浏览器主动发起的根委派启用已协商的 OpenCode 交互。在已协商的首轮运行期间，即使提前接管也不能向子会话直接发送普通消息。后续指令沿用补充队列和终态限制。首次提问或权限请求在子会话登记同号首轮和待办，浏览器详情的 `initial_delegation` 给出请求号、委派编号、父会话和是否允许答复。控制权默认归父会话。会话活动以 `takeover_checks` 提示接管，首次由本人接管后才显示可答复的待办。复用原答复接口，在事务中检查控制权、连接代次和取消状态。拒绝 Bearer 和一次性授权。只有明确的成功回执才结束等待，首轮终态使未结算项过期。父会话和委派事件列表不含待办详情。见 [ADR-0017](../../docs/adr/0017-interaction-approval.md)。

- **委派补充**　Server 领取队列项后核对当前连接声明的 `delegation_supplement` 能力，并在下发的 `chat_submit` 中写入该连接的 `delegation_generation`。用户入口不能指定此字段。旧 Daemon 未声明能力时不下发，补充失败并显示 `target_unavailable`，聊天请求记为 `tool_unavailable`。连接断开或换代仍按原有不确定状态处理。建议先升级 Daemon 再升级 Server，见 [ADR-0034](../../docs/adr/0034-delegation-supplement-source.md)。
- **聊天引用（#94）**：`POST /api/sessions` 可选 `references` 数组（最多 8 项、单项规范化 JSON ≤ 8 KiB、总规范化 JSON ≤ 32 KiB；仅该路由的 `DefaultBodyLimit` 提升到 80 KiB，其他路由保持 8 KiB）。HTTP 入口使用独立严格 DTO，顶层与嵌套 `binding` 均拒绝未知字段；`reference` 的 `file` 要求非空相对路径且 `diff_scope`/`baseline` 为 null，`diff` 要求 `diff_scope`=`staged`/`unstaged` 且 `baseline` 匹配，`digest` 为完整 UTF-8 内容的 64 位小写 SHA-256；相同逻辑目标 `(kind, path, diff_scope)` 重复返回 `409 request_conflict`，规范化排序元组在 Rust/TypeScript 间一致（`diff` < `file`，generation 数值序，null 字段固定保留）。仅已有持久化且非 ghost 会话（含有效 Bot `recent_session`）允许非空引用；普通新会话、Bot `new_session` 与 ghost 在触达 Daemon 前返回 `409 request_conflict`。Server 与 Daemon 双重核对七维/六维绑定及完整内容摘要：Server 串行逐项（最多占一个 file/Git 并发槽、首错中止、20 秒总预算）在线校验后持久化；带引用请求、历史 request/idempotency 命中与 uncertain/stale submitting 重试均要求 Bearer 同时具备 `write_sessions` +（适用时 `bot`）+ `files`，缺少 `files` 的 Bearer 读取 `GET /api/sessions/{id}` 与 `GET /api/requests/{id}` 时省略 `references` 字段。`ChatSubmit` 增加 `references`，Daemon 的 `X-Clowder-Daemon-Capabilities` 头未声明 `chat_references` 时 Server 返回 `409 tool_unavailable` 且不下发；能力位随连接代次原子替换和失效。能力判定区分三态：仅当前 generation 在线连接明确不支持时返回 `tool_unavailable`；离线/换代分别走 `environment_offline`/`target_generation_mismatch` 或 dispatch 的 `uncertain` 恢复分支，不把 `uncertain` 重放误标 `failed(tool_unavailable)`。幂等/request_id 命中在比较 fingerprint 前按持久化引用/Bot 会话实时复核 `Files`/`Bot` scope（空能力集合 fail-closed 返回 403 forbidden），避免权限 Oracle。引用请求/响应不保存或返回文件内容、快照、inode、Git object 或原始诊断；`references_json` 损坏或非规范化时投影省略 `references` 字段（fail-closed，不返回空数组伪装无引用）；Daemon 二次核对失败折叠到既有 `ChatAck.error` 白名单且绝不映射为 `session_binding_changed`/`session_mapping_missing`。`POST /api/sessions` 畸形 JSON 或 HTTP DTO 未知字段走 `JsonRejection` 路径，返回 `400 {"error":"invalid_request"}`（无 `state` 字段；>80 KiB 返回 `413 payload_too_large`），区别于可解析但规范化引用 >32 KiB 的 `400 {"error":"invalid_request","state":"failed"}`。跨 generation 的 `uncertain` 重试中，Daemon 对从未收到的旧 generation 引用重放会在二次核对时返回 `request_conflict`（`binding.connection_generation != outbound.server_generation`），请求以 `409 {"error":"request_conflict","state":"failed"}` 收敛；客户端需使用新的 `request_id` 新建请求，不要重复重试同一 `request_id`（供 #98 消费）。详见 [ADR-0028](../../docs/adr/0028-chat-references-wire-and-schema.md)。
- `Idempotency-Key` 可选但建议由 CLI 总是发送。Server 按 `(owner, key)` 持久化 chat request 映射，fingerprint 包含会话、目标、代次、模型、文本与规范化引用。相同 key 与 fingerprint 返回原请求，参数改变返回 `409 idempotency_conflict`，并发命中也不会额外下发。`chat_idempotency` 及索引属于当前 schema v12 的完整结构，由 `init` 创建、由 `serve` 严格校验，缺表的旧库原样拒绝启动。映射随所属 chat request 级联清理。

### CLI device flow

- `POST /api/device/flow` 接收 `{client_name, scopes?}`，返回一次性 `device_code`、`user_code`、确认页地址、300 秒过期时间和轮询间隔。
- `POST /api/device/flow/poll` 接收 `{device_code}`，返回 `pending`、`denied`、`cancelled`、`expired`、`consumed` 或一次性的 `authorized`。`authorized` 才包含完整 token secret。
- 登录浏览器以同源 Origin、Cookie 和 `X-CSRF-Token` 调用 `POST /api/device/flow/confirm`，接收 `{user_code, decision, scopes?}`。Bearer 请求始终返回 `403 forbidden`。
- `GET /api/device/flow?user_code=...` 只向登录浏览器展示 client name、requested scopes 和有效期，不接收 device code。
- `POST /api/device/flow/cancel` 只允许仍为 pending 的 device code 取消。create/poll/cancel 按来源 IP 分别限制为 30/120/30 次每 60 秒，confirm 复用 owner token 创建限流。超限返回 `429 too_many_attempts` 和 `Retry-After` 窗口剩余秒数（1–60）。

### 委派取消传播（`POST /api/delegations/{id}/cancel`，#114）

取消请求按以下三层顺序校验，遇到错误立即返回。

1. **路由鉴权（`api_guard`）**。带 `Authorization` 时，先按来源 IP 限速（`429`），再拒绝同时带 Cookie 的请求（`401 bearer_cookie_conflict`），随后验证 Bearer（`401 unauthenticated`）并检查 `delegation` 权限。缺少该权限时，即使 URL 带查询参数，也返回 `403 forbidden`。未带 `Authorization` 时检查浏览器会话，未登录返回 `401 unauthenticated`。
2. **请求校验（`cancel_delegation_http`）**。浏览器请求先检查同源 Origin 和 CSRF（`403 cross_origin` 或 `403 invalid_csrf`）。随后按顺序检查以下各项。
   - URL 不得带查询参数（`400 invalid_query`），路径中的 `{id}` 必须合法（`400 invalid_delegation`）。
   - Bearer 必须同时具备 `delegation` 和 `control_stop`。只有 `delegation` 时，带查询参数的请求先返回 `400 invalid_query`。URL 合法时返回 `403 forbidden`，不检查幂等键，也不读取请求体。
   - 必须提供合法的 `Idempotency-Key`（`400 invalid_idempotency_key`）。请求体最多 4 KiB，声明长度或实际读取量超限均返回 `413 frame_too_large`。
   - JSON 只接受 `scope`（`current_turn`、`child` 或 `tree`）和 `expected_controller_epoch`（正整数），两项都必填。格式或字段不合法返回 `400 invalid_request`。
3. **写入事务（`IMMEDIATE`）**。复核账号权限和 Bearer 的两项权限，再核对委派归属。按 #112 校验 `(controller_kind, controller_id, expected_controller_epoch)`，不匹配返回 `409 stale_controller_epoch`。这一步先于幂等重放和终态检查。同一幂等键的四项指纹均匹配时，在途和终态后都可重放，不写库、不发帧。更换 `scope` 或其他指纹不匹配时返回 `409 idempotency_conflict`。

- **冻结响应契约与初始轮/续聊轮显式区分**：`confirmed`/`failed` 返回 `200 OK`，`accepted`/`partially_confirmed`/`unconfirmed` 返回 `202 Accepted`（严格遵循 **`accepted ≠ terminal`**，ACK 绝不伪造委派终态）。响应返回 `cancel_id`、`root_delegation_id`、`target_delegation_id`、`scope`、`status`、`expected_controller_epoch`、`idempotent_replay`、`target_turn_kind`、`terminates_delegation_on_interrupt`、`cancelled_supplements_count`、`created_at`、`updated_at` 与按 `delegation_id ASC` 排序的 `targets[]`。`current_turn` 复用 ADR-0018 `chat_stop`（不发 `delegation_cancel`），经 `chat_events` 专属 `event_id = "cancel:{cancel_id}:stop_requested"` 建立持久 1-to-1 `(cancel_id <-> (child_session_id, request_id))` 绑定，使首次与任意次幂等重放均恒等返回 `target_turn_kind`/`terminates_delegation_on_interrupt`：初始委派轮（`"initial_delegation_turn"` / `true`）仅由权威 `delegation_event(Terminal)` 收敛，权威 `Cancelled` 同事务终态化、清残留 `queued` 并拒绝后续续聊（`409 already_terminal`）；续聊轮（`"continuation_turn"` / `false`）仅由匹配 `owned_request_id` 的 `chat_event(Terminal)` 收敛，保持委派非终态、不动 `queued` 且开放后续续聊。
- **排他所有权与跨 Scope 并发**：目标轮若已有活跃 `stop_requested`（含普通 `POST /api/sessions/{child}/stop` 写入的 `event_id IS NULL` 标记）或存在 `>= 2` 条活跃 `chat_requests`，`current_turn` fail-closed 返 `409 invalid_state_transition`；反之 `current_turn` 落专属标记后普通 `stop_chat` 命中 `AlreadyPending`（`202`，0 写 0 帧）。同委派最多 1 个未终结 `current_turn`；允许未决 `current_turn` 时以新 key 升级为 `child`/`tree`（若 `delegation_event(Terminal)` 先于续聊 `chat_event(Terminal)` 到达，同事务将续聊 `current_turn` 原子封口为 `unconfirmed(already_terminal)` 并仅关闭其专属 `cancel:{cancel_id}:stop_failed("not_active")`，迟到 `chat_event` 严格 no-op）；禁止未决 `child`/`tree` 时降级新建 `current_turn`（`409 invalid_state_transition`）。
- **整树剪枝、聚合与失败边界**：`tree` 从根 `D` 按确定性 BFS（根首位且目标去重）展开同账号同 `root_delegation_id` 子树（depth `<= 3`）；根 `D` 仅按当前请求者 epoch 校验、永不标 `epoch_fenced`；严格后代按接管状态剪枝为 `epoch_fenced`（0 帧、0 事件、0 队列变更），剪枝仅限自身子树，其余未接管 sibling 照常继续。每个目标在独立 `IMMEDIATE` 事务内原子结算；任一结算写失败回滚该目标并直接返 `500 internal_error`（绝不返旧快照）。`NotActive` 落 `failed(invalid_state_transition)` 后单调不可逆。
- **重启/断线封口零重发与 `#116` 边界**：Server 启动恢复（Phase A）与连接 teardown/sync 超时在同一事务内收敛/封口未决取消目标（离线/未知封口为 `unconfirmed(delegation_uncertain)` 并仅单点关闭归属 `cancel:{cancel_id}:stop_failed("target_unavailable")`，绝不触碰同会话其他普通 `stop_chat` marker，绝不按 `D.state` 误结算无终态的续聊 `current_turn`），重连后 **0 自动重发**。`#114` 仅在 `child` 受理、`tree` 非 fenced 节点受理与权威 `Terminal(Cancelled)` 3 处将 `queued_supplements` 的 `queued` 置为 `cancelled`，不实现 `#116` 队列入队与物化。

### 配对与 Daemon WSS（不依赖浏览器 cookie）

Daemon 端点绕过浏览器会话守卫，但不能使用浏览器 cookie 认证；邀请代码只放在 HTTPS 请求体，长期凭据只放在 WSS `Authorization: Bearer <credential>` 请求头。

- `POST /api/daemon/pairing/claim`：请求体 `{ "invite", "device_name", "system_account" }`。在一个 `IMMEDIATE` 事务内把未过期的 `pending` 邀请原子保留为 `claimed`，并记录候选设备和系统账号。只有被接受的请求者会收到一次独立的 256 位随机 `claim_credential`（响应 `{ "status": "claimed", "claim_credential": "..." }`）；数据库只保存它的 SHA-256 哈希。重复/并发认领、过期、已拒绝或已消费返回 `404`/`409` 且不返回认领凭证；设备名与系统账号会做长度和字符校验。
- `POST /api/daemon/pairing/status`：请求体 `{ "claim_credential" }`，按认领凭证的哈希查找对应邀请并返回有效状态（过期在读取时计算为 `expired`）。原邀请代码、错误凭证或跨会话凭证返回 `400`/`404`。
- `POST /api/daemon/pairing/complete`：请求体 `{ "claim_credential" }`。仅在对应邀请 `approved` 且未过期、且尚无环境绑定时，于同一 `IMMEDIATE` 事务内创建运行环境行、签发独立的 256 位凭据并只保存哈希、把邀请标记为 `consumed`，并在这一次响应中返回 `{ "environment_id", "credential", "device_name", "system_account" }`。重复完成或使用其他会话/原邀请代码都不会产生第二个环境或第二份凭据。
- `GET /api/daemon/ws`：需要 `Authorization: Bearer <credential>`；未知、已撤销或仅持有浏览器 cookie 的连接在握手时返回 `401`。握手成功后服务端先发送 `{"type":"daemon_ready","protocol":1,"environment_id":"...","connection_generation":<正整数>}`（该环境存在持久化会话时同时附带 `"sync_required":true` 并紧随发送 `chat_sync_request`；旧端忽略可选字段）。服务端按当前活跃连接代次核对状态：较新连接替换旧连接时旧连接以 `4409` 关闭，旧连接结束不会把新连接状态覆盖为离线；环境撤销时以 `4403` 关闭，重连被 `401` 拒绝。如果写入前发现 `resolve_delegation` 的排队结果属于已失效的连接，服务端会丢弃该结果，按撤销或替换原因向旧连接发送对应的关闭帧。双方每秒发送文本 `ping`、以 `{"type":"pong"}` 应答；服务端在约 3 秒内没有收到任何响应/数据时以 `4408` 关闭连接并将环境从可调度列表移除。

### 浏览器 WebSocket

- `GET /api/ws`：WSS 或局域网 WS 握手要求登录、同源 `Origin`（以及存在时的 `Sec-Fetch-Site: same-origin`）。连接建立后先发送 `{"type":"ready"}`，随后立即发送当前 `{"type":"directory","environments":[...],"invitations":[...]}` 快照（首次连接与重连都直接取得正确快照，不依赖 REST 竞态）；邀请或目录发生变化时向每个已登录浏览器连接推送新的完整快照（结构同上述 REST 响应，不含邀请代码或凭据），支持 `ping`/`pong`。退出登录、会话过期或服务端轮询发现会话无效时以 `4401`（`session_revoked`）关闭；存储故障时 REST 返回 `500 {"error":"internal_error"}`，已建立连接以 `1011` 关闭以便重连。配对/目录写入失败返回 5xx，不伪装成 401。

响应带有 CSP、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer` 等安全头。HTTPS 另加 HSTS。`clowder-server serve` 的 tracing 日志写到 stderr，读取 `RUST_LOG` 过滤（未设置或无效时回退 `info`），保持人读格式、级别与既有字段，关闭 target、时间与颜色；成功写出的每个事件为单行，完整事件正文中的控制字符与 Unicode 行/段分隔符做一次可见转义并恰以一个 LF 结束。既有事件按白名单只记录事件类别、数字与随机环境、邀请、请求、会话、Bot 等不透明标识及白名单结果或错误类别，不记录密码、cookie、邀请代码、Daemon 凭据或请求体。数据库只保存邀请与 Daemon 凭据的 SHA-256 哈希。

## Windows 直聊目录试用

仅在获准的隔离试用中使用。Linux Server 按[协议](../../packages/protocol/README.md#Windows-直聊目录)核对当前连接和单个可用 OpenCode 实例。成功探测后，首发、续聊和不确定重试须使用同一目录。连接换代后先在新会话面板重新选择实例并校验目录，再回到原会话续聊。目录不匹配返回 `422 invalid_directory`，探测回显不符返回 `502 target_mismatch`。文件和 Git 请求返回 `501 unsupported_platform`，不转发给 Windows。Windows 连接的聊天确认与重连同步不能启用审批或中断。Windows 会话不能发起或接收委派。浏览器查询此类会话详情时返回 `delegation_dispatch_allowed: false`，委派探测和创建均返回 `422 capability_unsupported`。仍须由 Daemon 在本机核实账号、目录和程序，本次不提供 Windows 工具运行能力。

## 检查与测试

```bash
just check apps/server
cargo test --locked -p clowder-server
```

`init` 遇到数据库读写错误时，标准错误会标明阶段。`open_for_init` 包括创建或打开数据库、建表与校验，`create_initial_account` 表示写入内置账号。SQLite 返回错误码时还会显示 `sqlite_extended_code`。例如，`778` 表示写入失败（`SQLITE_IOERR_WRITE`），仅凭这个值无法判断磁盘是否已满。

Server 集成测试需要可写的本地临时目录，文件系统须支持硬链接，且有足够的空间、可用 inode 和单文件大小额度来写入数据库及回滚日志。公共测试辅助函数在 `init` 失败后记录目录状态，Linux 下还会采集当时的可用字节、可用 inode 与进程单文件大小上限。限制单个子进程的文件大小也能触发写入失败。排查时请保留首次错误与这些数值，再分别使用默认临时目录和独立的 `TMPDIR` 运行 `cargo test --locked -p clowder-server --test target_selection` 做对照。事后剩余空间和重跑成功都无法说明首次失败的原因。

集成测试会启动真实的 `clowder-server` 子进程，使用临时 SQLite、临时 CA/证书、临时 Web 目录和测试账号，覆盖首次初始化与 Unicode 计数规则、密码不落盘明文、schema 版本保护、单一当前 v12 schema 且无额外数据库文件、旧 v5/v4/v1/无关/结构不匹配/符号链接数据库原样拒绝、当前 v12 主文件叠加未 checkpoint 的 WAL 更高版本时保持主文件、`-wal`/`-shm` 文件及权限原样拒绝、静态根目录与数据库/私钥重叠及符号链接别名、默认回环与 `0.0.0.0`、证书错误、未登录拒绝、统一登录错误、限流、存储故障 5xx/1011 与退出撤销失败、会话过期、退出撤销打开的 WebSocket、重启持久化、日志脱敏、静态文件路径穿越/符号链接逃逸，以及配对邀请的创建/认领/批准/拒绝/过期/并发竞争/一次性消费、候选与目录 WSS 推送、两个独立浏览器会话同见目录、旧连接关闭不覆盖重连状态、独立凭据撤销、认领凭证与原邀请代码/跨会话隔离、离线/已撤销不可调度、WSS 静默断开检测、旧代次关闭不影响新代次、首次/重连目录快照和秘密不出现在日志、列表与 URL；`session_recovery` 还覆盖事件游标有界分页与 `after_seq`/`before_seq` 连续补齐、跨账号与非法游标/上下界拒绝、长会话中详情事件页之外的待办/停止/活跃状态一致性、首浏览器断开后后台继续与第二登录恢复历史/待办/续聊沿用同一会话，以及重启收敛、重连同步去重与精确事件 ACK、低序号缺口补发、快照终态事务恢复、能力刷新清零与待核对降级。`token_auth` 还覆盖一次性 secret 与摘要落库、owner scope 交集、全权快照、mint 防提权、Bearer/Cookie 互斥、CSRF、逐路由 allow/deny、Daemon/device confirm 隔离、撤销立即生效且 accepted 不降级、多账号隔离、active 上限、格式轮换不可绕过的限流和并发创建/撤销竞态。Server lib 测试另枚举完整注册路由的 scope/拒绝策略，并以真实 Store/handler/Broker 和确定性 barrier 驱动撤销与 stop、交互回复、新发送，断言撤销先提交时返回 401、不落控制状态且无 Daemon 出站。

## 保存验收草稿

在[本人运行候选检查](#本人运行候选检查)的独立 HTTPS 登记里另加 `"proof_drafts":true`。默认关闭。去掉此字段并停止试用即可停用。草稿随私有试用库保留，不升级数据库或 Daemon。Web 在「查询检查记录」下提供入口。

仅登记本人通过同源 HTTPS 和 CSRF 调用 `POST /api/github/proof`。请求体限 64 KiB。

- `target` 含[候选差异](#审阅已提交的候选)请求的 `repo`、`number`、`revision`、`task_id`、`bound_request` 和新 `request_id`。另传 `check_request` 指向本次尝试中真实结束的检查。
- `operation.action` 为 `lookup` 时读当前标准及最新草稿。预览用 `inspect`，带回 `digest`、`previous` 和按票面顺序填写的 `draft`。本人核对后用 `confirm`、预览的请求号和一次性 `confirmation` 确认保存，两分钟内同一登录有效。用 `archive` 回看指定检查最近一次保存的历史草稿，只供对照。
- 只接受不超过 20 条标准，每条最多 1,024 字节。草稿只收短文本、指定复现命令、前后两份可选的截图摘要及其脱敏确认。界面变动缺任一截图都待验。只允许纯文档或无行为变化填写免验理由。保存前请人工检查摘要与附件，过滤器无法识别所有隐私。
- `boundary_result` 是关键边界的汇总结论，和逐项结论一样填 `PASS`、`FAIL` 或 `BLOCKED`。缺省为待验，任一失败优先。只根据明确选择的结论汇总，请核实描述与结论一致。
- CI 草稿另填 `ci`。用 `trigger` 记录触发方式，`negative` 和 `negative_result` 记录负向用例、实际拦截情况和结论。`run`、`baseline` 分别填本仓库本次和基线的不同运行编号（十进制字符串）或 `https://github.com/<登记仓库>/actions/runs/<编号>`。新增工作流填 `new_workflow: true`，省略基线运行，在变更前证据中注明新增。只校验输入格式与完整性，运行归属和实际执行情况由本人核对。
- 草稿摘要绑定票面信息和本票完整正文的摘要。普通选票接口不返回正文。仅改动实现指引也须重新整理，旧草稿可从历史回看。
- 无效格式返回 400，未授权返回 403。读当前结果、预览和确认时均复核票据、原领取、当前检查和实际版本。发生变动、失权或并发更新时拒绝，无法核实返回 409。保存响应丢失时按原检查查询并对照保存请求号，不自动重试。重跑保留旧记录，新检查从空草稿开始。另一次本地提交会使旧检查只供回看。检查历史仅在当前任务对应最新检查时返回可供核对的 `proof_check`。

每次确认在 `development_requests` 追加非当前记录，保留本次尝试、原始基线、分支、提交、树、清单、检查回执、票据摘要、操作者、上次草稿号及逐项证据。不会执行填写的命令、读取工作区附件、上传或写入 GitHub。后续独立发布须复核草稿版本、原图摘要和发布目标，另获授权。

## 发布草稿 PR 验收证据

同时开启[保存验收草稿](#保存验收草稿)和[本人确认草稿 PR](#本人确认草稿-pr)，再在同一个 `claim_sandbox` 添加 `"proof_publication": true`。仅用于无凭据的单仓离线试用。先完成确认领取、提交、推送和草稿 PR，运行检查并确认保存本次齐备的证据。也可以在提交后先完成检查及保存，再推送、建草稿 PR。停用时移除此开关，保留试用库和替身记录。无迁移，不接入本机 gh 账号。

本人同源 HTTPS 浏览器带 CSRF 向 `POST /api/github/publication` 提交与检查相同的仓库、票号、授权修订、任务号、请求号和动作，另带 `publication.bound_request` 与 `publication.check_request`。限 14 MiB。

- `inspect` 预览本次检查最新齐备的报告、附件角色与摘要、实际 PR、版本和身份。只有 `confirm` 携带原请求号、两分钟内同登录的一次性 `confirmation` 及 `publication.images`，按所列顺序提供 PNG 的标准 Base64 数组。每张最多 5 MiB、4000 万像素，限静态 PNG，不接受文本、EXIF 等额外元数据。无附件传空数组。不给文件路径。原图只交给隔离替身，Server 库仅保存摘要及发布记录。
- `history` 按 `publication.original` 查询原号，省略时取本次尝试最近一次。结果不明或部分完成时保留占用，只能核对，不补传。未核实的记录不带 `receipt`。`uploaded` 只表示替身登记的份数。按 `attachment_issues` 中的 `baseline`、`candidate` 对照实际评论，`missing` 表示缺失，`mismatch` 表示摘要不一致，`unverified` 表示无法核实。拒绝重发相同证据。修改报告后重新预览并单独确认，新评论保留旧记录。不改变 PR 的草稿状态。
- 未授权返回 403，不能核实当前候选、身份、报告修订、附件或目标时拒绝写入并返回 409。原请求响应中断先核对原号，不能依据 HTTP 状态推断外部写入。

部署者须确保原 Unix 发布替身按原号持久登记每项效果，分别核对身份、归属、预期版本与唯一开放草稿并拒绝重复。无法保证时不开启。以下接口均限同一套接字，不向公网请求模拟地址。

- `POST /publications` 接收预览的 `command` 和确认的 `images`，依次记录附件和一条评论。命令包括操作、任务、尝试、领取、推送、草稿、检查及保存号，原票摘要、发布人、目标、PR、报告正文 `body` 和有序 `files`（`role`、`sha256`）。返回 200 和操作记录，含原 `command`、按顺序添加 `url` 的 `attachments` 与 `comment_id`。未完成时保留已写项。按 `GET /publications/{operation}` 回读同一操作记录。
- `GET /repos/{repo}/issues/comments/{comment_id}` 另从实际评论返回 `id`、`url`、`operation`、`actor`、`actor_id`、`pull`、`body` 与 `attachments`。替身须从已存图片实际核对摘要。每张图用独立的 `https://github.com/user-attachments/assets/<小写 UUID>`，正文依次用两个换行追加 `![角色](地址)`。只有两份回读都完整匹配且原草稿、推送、候选和票据仍可核实，才返回评论与图片地址。

## 同一设备的重任务排队

一个隔离试用库只管理一台 Linux 设备的一个资源组。保留原单份登记。要同时处理两张票，将两份完整的[单票替身](#本人运行候选检查)登记按顺序放进同一对象的 `resource_group_v1` 数组，经原 `--ticket-trial` 可信管道提交，合计不超过 8192 字节。只在部署者已确认共享同一设备时使用。两份都要提供 `claim_sandbox` 和 `binding`，并按需登记 `check_recipe` 或 `candidate_push_v1`，使用同一账号和仓库，分别核准不同票、工作树、独占分支、根会话与配对。每个专用 Daemon 单独登记自己的目标和配方。不能混用真实凭据、自动建树或普通工具。推送和审核仍需各自的额外登记。

从 GitHub 选票分别绑定两张票，按票号查询各自进度。会话列表概览沿用第一份登记。每张票的检查、推送、独立审核分别预览和确认。开发任务按活跃绑定计数，设备按确认顺序一次只派发一项重任务。到队首复核原登录、配对、连接、票据、版本和现场，失败则保留未派发记录。正常结束和失败都释放名额。检查、推送和审核原响应中的 `resource` 给出开发任务数 `active`、当前占用者 `holder` 和该类最近一次请求 `latest`。等待和占用分别按毫秒计时，包含核对所需时间，以查询时为准。

重启后不派发旧等待项。已取得执行权但结束不明时保留名额。按原票查询时，历史和名额来自同一数据库快照。按原身份、操作与版本核对执行记录。检查结果未知须核实内层退出和原工作树，推送结果未知须同时核实候选、钩子退出、Git 退出和实际远端。独立审核按原号向专用审核端核对。旧的 `review_lookup_v1` 只核实结束。不会自动重试或把待核对的任务改为成功。无法核实的请求请保留现场，停止后续派发。切换登记或回退版本前先停用试用并核实所有在途动作。

### 取消未取得执行权的请求

本人使用原 HTTPS Web 登录、Origin 和 CSRF 校验，向原 `POST /api/github/check`、`/api/github/push` 或 `/api/github/review` 提交 `action: "cancel"`。保留 `repo`、`number`、`task_id`、登记 `revision`，`request_id` 填排队时的原请求号。推送另附 `push.bound_request`，审核另附 `review.bound_request` 和 `review.check_request`。不传确认码、命令或其他动作。

仅原请求仍在排队时才写入取消回执，和取得执行权互斥。响应中的 `cancellation` 为 `cancelled` 时可按原号重读。已取得执行权返回 `acquired`，结束待核对返回 `uncertain`，已结束返回 `ended`，其他未派发返回 `not_dispatched`。不会向 Daemon 发送停止请求。响应丢失只用 `history` 查询检查、推送记录或按 `review.original` 查原审核。

### 查看开发设备资源

仅限上述隔离试用。在需要查看的单票登记中，已有 `check_recipe` 或 `candidate_push_v1` 时，另加 `"resource_sample_v1":true`，并在对应的[开发设备](../daemon/README.md#同一设备上的重任务)上单独开启。默认关闭。登记只对该工作树有效，另一张票单独授权。

本人在 HTTPS Web 查询检查、推送或审核记录时，`history` 响应的 `resource.sample` 给出一次 Linux 观测。按原开发设备取值，不能指定主机或路径。等待采样最多两秒。无授权、失联、连接换代、工作树身份变化、读取失败或两端时钟相差过大时返回 `null`，原队列和回执仍可查。不保存样本、不合并机器容量、不据此更改名额或停止任务。停用或退回旧版本前去掉两端额外登记。

## 本人运行候选检查

仅供[专用工作树绑定](#专用工作树绑定)的隔离试用。先按 [Daemon 说明](../daemon/README.md#离线检查环境)准备可信的私有运行环境。Server 登记在 `binding` 同级另加 `"check_recipe":"just_check_v1"`。两端默认均关闭。只在明确获准执行该项目的独立环境中开启。

如需在隔离替身领取，先完成领取。领取只接受初始绑定，先检查就不能再用本次绑定领取。已开始领取时，须四项全部回读一致且领取评论仍能核实。检查保留原领取请求和回执。

绑定后在 Web 点「核对候选版本」，核对基线、分支、实际提交、代码树和清单摘要，再点「确认运行 just check」。同一登录会话的确认有效期为两分钟。每次重跑须重新核对和确认。改用新版本时，先在产品外按原流程提交到绑定的专用分支。未提交内容和忽略文件均会阻止启动。试用只记录本地检查，不能批准提交、推送或发布。

`POST /api/github/check` 只接受登记本人的同源 HTTPS 浏览器和 CSRF。提交 `repo`、`revision`、`number`、`task_id`、`request_id`、`action`，其中 `inspect` 预览，`confirm` 复用请求号并带本次 `confirmation`，`history` 查本次尝试的全部检查。输入非法返回 400，未授权返回 403，任务不匹配返回 404，无法复核返回 409。确认成功只表示已登记。每次运行在 `development_requests` 保留单独快照，不迁移数据库。

检查已派发时，任务概览显示「检查 · 已派发」，下一步由执行端处理。结果未知时显示「检查 · 待核对」，由本人核对原记录。检查正常结算后恢复原步骤，已领取的任务仍用原领取号核实。

浏览器断开不会停止检查。用「查询绑定」和「查询检查记录」对照原请求号。执行中显示未完成。执行端失联、Server 重启缺少终态或等待超过六小时均须保留现场，禁止重发。可在隔离主机只读核对[本地记录](../daemon/README.md#离线检查环境)。支持原号查询的执行端还可通过网页核实结束。重启或重新配对不会自动恢复执行权。停用时停止两端，去掉额外登记并保留试用库和执行记录。

### 本人确认一个本地候选

仅限无真实凭据的独立 HTTPS 试用、领取替身及专用 Linux 合成项目。先完成[专用工作树绑定](#专用工作树绑定)的环境准备。部署者须保证本票使用未发布的独占分支，隔离普通工具与其他写者。两端分别从可信本机管道在 `binding` 同级登记相同的 `candidate_commit_v1` 对象。它包含按 UTF-8 字节排序的 `files` 数组（相对基线的完整变更路径，1 至 100 个），以及原钩子文件的 SHA-256 小写十六进制摘要 `pre_commit`、`commit_msg`。核实所有文件、项目规范、钩子及依赖，禁止登记个人信息、凭据或由候选控制的钩子。部署条件见 [Daemon 说明](../daemon/README.md#本地候选提交试用)。默认关闭。读票、领取、检查和提交均不相互授权。

本人绑定干净基线后，在隔离环境完成并暂存预期文件。进入 Web 选票页查询绑定，填写合规中文提交说明，核对实际文件清单、树、工作树、分支和基线，再明确确认本地提交。若需要领取，请在首次本地操作前领取。提交后可按原票查询记录，另行查看候选差异和运行已授权的检查。修订须在同一尝试、同一连接上重新核对和确认，限上次已核实的本地候选。

`POST /api/github/commit` 限登记的 HTTPS 浏览器本人和同源 CSRF，使用 `inspect`、`confirm`、`history`。确认只对当前登录、请求号、任务、登记、票据、两分钟内核对的版本与说明有效。未暂存、额外文件、钩子变化或分支不符时请保留现场核对。结果未知时只查询原请求，禁止重复提交。无数据库迁移，停用时撤掉两端的提交登记并保留原试用记录。

### 本人确认离线推送

只在[本地候选试用](#本人确认一个本地候选)里开启。两端另行核实并登记同一 `candidate_push_v1` 对象，包含领取替身登记的票号 `number`、原 `pre-push` 文件的 SHA-256 小写十六进制摘要 `pre_push` 和[独立裸仓](../daemon/README.md#隔离裸仓推送试用)的目录身份 `remote`（设备号和 inode 组成的数组）。仅限本次票号对应的独占分支，如 `feat/42-demo`。禁止使用真实仓库、凭据和已有数据。未登记时关闭。

`POST /api/github/push` 限登记本人的同源 HTTPS 浏览器及 CSRF。沿用检查入口的任务和请求字段，另传 `push.bound_request`。先 `inspect`，核对仓库、独占分支、基线、本次已核实的候选提交及树、预期旧值和钩子摘要。本人在同一登录下两分钟内用原请求号和本次 `confirmation` 确认 `confirm`。确认仅允许这次推送。首推要求分支不存在，修订只允许替换本次尝试上次推送成功的提交。检查过的手工提交不能替代本次本地提交回执。

成功派发后用 `history` 核对执行记录，可传 `push.original` 指定原请求号，否则核对最近一次。操作记录保留启动和结束时间、钩子及 Git 的退出码、完成时远端提交。当前回读仅供核对。失联、换代或结果不明时保留原占用，不重发、不按相同提交推断成功。停用时去掉双端推送登记，保留试用库、执行记录与裸仓。无数据库迁移。

### 暂停本票并交接

仅在单票离线推送替身的 `claim_sandbox` 另加 `"handoff": true`。默认关闭，不接受资源组、批次或真实凭据。须已核实本次领取和候选推送，尚未创建草稿 PR。预览和确认时，同一次尝试中仍有问题登记待核对就返回 409。请按原登记号查询结果，核实后再预览交接。保留私有工作树、原记录和离线裸仓。停用前请先核对在途操作。

本人 HTTPS Web 调用 `POST /api/github/handoff`，沿用推送的登录、同源、CSRF、请求号、任务和登记校验。每次在 `handoff` 传 `bound_request` 与 `claim_request`。预览和确认另传 `done`、`left`、`blockers`。两分钟内用原号及一次性确认值，传回逐项核对的 `approved`（`comment`、`unassign`、`add`、`remove`）。Server 核对分支、提交和最近检查，不接收自填版本或检查结果。查询用 `history`，可指定 `handoff.original`，省略则查本次尝试。

替身只受理一次 `POST /handoffs`。按操作号去重，在写入时比对发布人、仓库和票的稳定 ID、原领取回执、分支和提交、票据摘要、评论余量和原负责人及标签。只追加六行评论，清空本人，将 in-progress 换回 ready-for-agent，保留其他标签和原评论。须逐项记录已发生的效果，完整执行后返回 `{command, comment_id}` 并支持 `GET /handoffs/{operation}` 原号读取。回读同时核对账本、实际评论、票据和分支。部分写入、目标变化或响应丢失只保留记录供核对，不补发、回滚或恢复原尝试的执行权。

### 本人确认草稿 PR

仅在[离线推送试用](#本人确认离线推送)的 Server 上给 [领取替身](#单票领取替身) 的 `claim_sandbox` 另加 `"draft_pr": true`。须先完成领取、本次候选提交和推送。沿用同一私有 Unix 套接字，不接收真实凭据。停用时移除开关并保留隔离库和替身记录。无数据库迁移。部署者须核实替身独占本票和分支、能核对同一裸仓和隔离主干、完整列出相关 PR 并提供下列保证，否则保持关闭。

- `GET /repos/{repo}/draft-target/{number}` 返回完整的 `target` 和 `pulls`。前者包含 `repo`、`repo_id`、`number`、`issue_id`、独占分支 `branch`、主干 `base`（固定 main）和 `base_sha`、远端候选 `head`、`tree` 与完整的父提交数组 `parents`。主干仍须为原基线且是唯一父提交。后者列出本票或分支的所有 PR，含关闭的记录，不能分页。创建前必须为空。
- `POST /drafts` 接收上述 `target`，另含 `operation`、`task_id`、`attempt_id`、`claim_request`、`push_request`、`actor`、`actor_id`、`ticket_digest`、`parent`、`parent_id`（字符串）、`title`、`body` 与固定的 `draft: true`。替身独立核对发布人、领取归属、父规格和推送目标，仅在版本不变且仍没有相关 PR 时原子创建一次，持久记录操作。返回 200、原请求对象和新增的 `created`（数字 `id`、`number` 与规范的 `url`）。`GET /drafts/{operation}` 返回相同回执。另从实际 PR 构造 `pulls` 条目，字段与回执相同，另带 `state`。仅唯一、开放、逐项一致的草稿可核实。

Web 通过同源 HTTPS 本人登录和 CSRF 使用 `POST /api/github/draft`，沿用检查入口的请求字段，另传 `draft.bound_request`、`draft.claim_request`。`inspect` 生成中文模板，`confirm` 限同一次登录、同一请求号和两分钟内有效的单次确认。未授权返回 403，版本、归属或唯一性无法核实返回 409。只用 `history` 查询，`draft.original` 可指定原号。结果不明时保持待核对，不能重发。核实后保留编号与地址。地址仅用于核对，禁止在真实仓库执行。附件、评审、转 Ready 和合并均未授权。

## 本人核准新开发会话

仅适用于[独立 HTTPS 试用](../../docs/adr/0042-development-contract.md#仅为新开发会话核准申请范围593)中的 Linux 普通账号。沿用[单票领取替身](#单票领取替身)的无凭据登记，仅调用 GET。沿用[专用工作树绑定](#专用工作树绑定)的项目隔离、目录身份和基线要求，跳过原来的直聊会话准备步骤。使用全新的专用实例 ID，如 `codex-development`，将 `binding.session_id` 固定为 `new`，在 `binding` 同级加上以下登记。

```json
"development_v1": {"codex_version":"0.179.0","files":["src/main.rs"]}
```

双方分别核实这份固定清单。只接受 1 至 16 个已跟踪、普通、非可执行的源文件。相对路径按 ASCII 排序且不重复，最多 240 字节。各段只含字母、数字、点、短横线和下划线，不能以点开头。后缀限 `.rs`、`.ts`、`.tsx`、`.js`、`.mjs`、`.py`、`.go`、`.c`、`.cpp`、`.h`。不登记敏感文件、配置或钩子。此模式不能同时打开检查、提交、推送或范围外问题登记。执行端按 [Daemon 说明](../daemon/README.md#新开发会话的专用实例)另行登记。普通会话、旧版客户端和只读核对模式均不会取得开发授权。

登记本人的 HTTPS 浏览器在 `account.ticket_trial` 看见 `development_v1: true`。沿用同源、带 CSRF 的 `POST /api/github/binding`，请求始终包含 `repo`、`number`、`revision`、`request_id`，仅接受以下三种 `action`。

- `inspect_development` 带选票返回的 `ticket_digest`，核对新根会话号、目标、基线、版本和文件后取得两分钟内有效的一次确认。
- `authorize_development` 带原请求号、票据摘要、`confirmation` 和原样的 `development_v1`。重新核验后，在同一事务内保存根会话、任务、尝试和独占记录。重复确认只回读已保存的结果。不会启动工具会话、领取、审批补丁或写文件。
- `lookup_development` 只带上述公共字段和原请求号。结果包含任务号、尝试号、根会话、授权范围和 `needs_review`。账号或原号不符无法查询。同账号的其他登录只能查看历史，不影响原授权。原登录复核现场失败、连接换代或重启后，保留记录和占用并标为待核对。即使放回原工作树，原号查询和重复确认也不会恢复授权。查无记录也不要重新提交。

停用时两端撤下登记并停止试用实例。首次启动、重启和旧库升级均不自动启动工具。仅新增 v12 请求快照的可选字段，不迁移数据库。

## 单次 Codex 文件审批

仅在上面的单票试用中，另在 `development_v1` 同级明确设置 `"development_patch_v1": true`，并按 [Daemon 说明](../daemon/README.md#离线补丁试用)登记隔离执行端。当前票号和票据 ID 必须与领取替身登记一致。双方同代次声明支持时，原登录本人才能另行启动一轮离线 Codex。只批准申请范围时不启动工具。

仍用同源 HTTPS 浏览器、CSRF 和 `POST /api/github/binding`。原授权号与修订共同标识每一步。

- `patch_inbox` 仅查询本登录的待办索引，带当前登记的仓库、登记修订与查询号，不填票号。
- `run_patch` 带票号与原授权号。另传 `patch`，含任务号 `task_id`、尝试号 `attempt_id` 和当前步骤 `revision`。仅初次启动不带 `answer`。后续必须在 `answer.patch` 原样回传展示的待办，在 `answer.decision` 选择 `once` 或 `reject`。同文件的新申请有独立待办号。仅回传补丁答复时允许最多 24 KiB 的 JSON 请求体，以容纳 8 KiB 原始差异及转义。其他绑定操作仍限 8 KiB。
- `lookup_development` 仍用原授权号查询。待办对应的 `patches` 包含原始差异、改动前后摘要、已核实回执及副本上固定检查的退出码（如有）。原登录以外的查询不返回补丁。同一试用的现场查询依次核对，等待执行端空闲不会撤销原授权。取得执行权后响应丢失、断线或重启，先按原号核对。无法结算时保留原占用和现场，不重派。

开发待办沿用 `chat_interactions` 的单胜认领。旧 Token、普通聊天、委派、会话通知和只读检查均不能代签。仅使用新建的独立试用库。回退时先停用试用并独立核对现场，再撤下双方登记，不要把补丁记录交给旧版程序。

## 本人请求独立审核

只在上述「发布草稿 PR 验收证据」的隔离替身试用启用。部署者在 Server 的 `--ticket-trial` 顶层登记一台专用的 [只读审核实例](../daemon/README.md#只读审核试用)。`review_v1` 是含 `environment_id`、`system_account`、`instance_id` 的对象。要求本人另行配对的独立环境，与实现环境不同，不能借用普通工具实例。试用仅限无凭据的合成项目。

同一登录经 HTTPS 同源、带 CSRF 的 `POST /api/github/review` 提交本次任务定位和 `review` 中的 `bound_request` 与 `check_request`。先用 `inspect` 重新探测，核对本次完整的非二进制文本差异、票据与父约束、唯一开放草稿、已发布报告以及回读的附件链接与摘要。审核输入最多 128 KiB，不传图片、日志或实现对话。确认前再次探测和回读。本人选择该实例后，`confirm` 携带原请求号、一次性确认及 `review.instance_id`。需要本人拥有委派能力。

同一次尝试同一提交只可派发一次。专用子会话没有普通聊天入口，不开放补充、接管或审批。未知时按 `history` 查询，`review.original` 可指定原号。只核对本次请求，不能凭回执推断通过。撤回双方登记前停止试用并核对在途操作。详见 [ADR-0042](../../docs/adr/0042-development-contract.md#在独立副本请求一次只读审核563)。

若双方另行协商 `review_receipt_v1`，`history` 可按原请求向同一专用实例只读核对，在凭据匹配时找回本次结论或确认已中止。仅核实结束可释放名额，结论仍待核对。同一账号的其他登录先核实结束后，仍有效的原登录可在回执有效期内按原号找回本次结论或确认中止。查询不会重新占用设备，也不会影响后续任务的名额。回执不刷新原审核代次，历史结论不能用于新候选，也不会自动批准或写入草稿。

审核输入按「父 spec」下的明确对应关系选取父验收项，例如 `#3（对应 #3 AC01）`。只写父票号时，父规格须恰有一项可确认的验收标准。父验收项须各占一行，并使用唯一 AC 编号。关联含糊、编号不匹配或共享约束涉及兄弟验收项时拒绝派发。

可先检查并保存证据，再推送、建立草稿和发布。审核时单独核对当前任务及发布关联的最新检查，不把推送或草稿请求当成检查号。相同提交重跑检查后仅可回查历史。按原审核号查询时，`check_request` 可传原号或最近的检查号，响应中的 `check_request` 和版本始终来自原审核，`current_check` 是本次尝试最新的检查号。省略 `original` 时只查本次尝试当前提交的审核。

## 并行开发汇总

`POST /api/github/binding` 的 `oversight` 沿用 `overview` 的输入和本人限制。返回 `tasks`，只列出当前登记的单票或同一资源组内两份登记的有效绑定。按任务和尝试核对原请求及版本，设备名额来自服务端记录。读取期间任务、资源或待核对记录变化时返回 409，请重查。未结算的独立操作在 `pending` 中逐项列出动作 `step` 和原请求 `request`，与主任务记录分开。已确认中止的审核只在版本记录中标记 `interrupted`，不占用名额。草稿只标创建时的提交和树，外部状态仍需在原入口核实。此查询不采样、不执行操作、不签发确认。

批次模式仍使用 `batch_status`。每项的 `stage` 区分运行、排队、等待评审、返修、待核对、待本人动作和已结束，`reason` 说明具体原因。暂停和恢复仍以原登录、原批次和开关修订为准。

## 开发批次

本功能仅在独立 HTTPS 隔离试用中使用。按[创建工作树](#本人确认创建任务工作树)配好两端与专用空库。只给 Server 的可信管道增加下列字段。Daemon 仍只允许原清单、原基线的工作树操作，不启动工具。Server 仅在该独立登记下使用无凭据的[领取替身](#单票领取替身)。

```json
"batch_v1": [
  {"number": 42, "dependencies": [], "files": ["src/a.rs"]},
  {"number": 43, "dependencies": [], "files": ["src/b.rs"]},
  {"number": 44, "dependencies": [42], "files": ["src/c.rs"]}
]
```

逐项对应 `task_worktree_v1.tickets` 中按升序登记的票号。部署者核实每张票涉及的非空仓库相对文件清单和额外前置票。路径相同的任务串行，文件清单不授权写入。前置须在登记范围内。额外前置不能覆盖 GitHub 自身的依赖判断。未选中的前置不自动加入。缺少可信范围或替身不能核实以下读写条件时不要启用。

只允许本人的 HTTPS Web 使用 `POST /api/github/binding`。沿用单票同源与登录校验、仓库、修订和请求号。批次模式关闭原单票写入口。专用库仅管理一批。

- `inspect_batch` 在 `approvals` 指定按升序选择的 `numbers` 和正整数 `slots`，名额不超过已选数量。一次最多 16 张，须均可领。核对现场后返回每票独立的根会话和五项动作。两分钟内以原登录和请求号提交 `start_batch`，携带 `confirmation` 和 `approvals`，后者包含原 `slots` 和顺序一致的 `actions` 数组。重复确认只查原批次。冲突或无法核实返回 409。
- `batch_status` 仅查本人已登记批次。Server 按可执行票号升序占位，复核原目标、当前主干、前置、文件冲突与剩余名额。逐项执行已批准的新分支工作树创建和四项领取。每项领取前按原创建号复验工作树和基线。本人仍需另外处理实现、审核和交付。领取失败、部分完成或失联均保留在途占用，不能换号重发或自动撤销。关闭页面后继续调度。退出原登录、撤销配对、换代或重启使旧授权失效。
- 仍有排队项时，批次响应的 `control` 包含 `paused`、开关修订 `revision` 和当前登录能否操作的 `enabled`，没有排队项时为 `null`。仅原登录可提交 `pause_batch` 或 `resume_batch`，`approvals` 只填批次 `id` 和开关 `revision`。每次切换递增修订。旧修订、重复切换或授权失效返回 409。响应丢失时只查原批次。
- 暂停与占位在同一数据库串行。已占位的建树和领取继续，仍核对评审、返修和释放结果。暂停先完成时不接新票，恢复后重新核对原候选并只补空位。重启保留暂停状态，旧授权不能恢复。调度存储异常时停止并记录脱敏错误。已确认的领取仍可查看，其余在途任务标为待核对并保留名额，存储恢复后也不自动重发。

断线或重启后，用原登录重新进入「GitHub 选票」，点击「查询批次」（`batch_status`）。保持原登记、配对、替身套接字和工作树不变。新查询会按原创建号检查执行记录、工作树身份和版本，按原领取号逐项核对已发出的操作、当前负责人和票面，再核对交付阶段。只有原尝试和任务修订仍匹配才更新进度。

- 只核实了建树或部分领取时，查看原分支、请求和已核实的步数，按原票逐项人工核对。缺少记录、有人接管、现场变化或交付证明不符时保留名额，结果待核对。不要换号重试。
- 核实已领取后，本人可继续在原任务处理评审或返修，再查询批次。调度结束后，即使只刷新了浏览器，原登录每次查询也会继续核对仍占名额的交付。只有正式释放或核实验收合入才腾出名额。查询不会建树、补发领取、推送或合并，也不会恢复重启前的调度权。排队项仍保留暂停状态。本轮调度已结束时，排队项优先显示暂停、依赖、文件冲突或名额限制。没有这些限制时会提示本人核对未派发的票，恢复领取不会重启已结束的调度。
- 单票试用与批次分开。单票仍从「查询绑定」进入，按原号查推送、检查或审核记录，核对验收和合并结果。查询不能代替新的授权。

替身只通过同一个私有 Unix 套接字额外提供以下只读结果。无真实凭据，所有读取均须由可信替身按稳定 ID、实际记录和独立仓库核实。替身须保证领取写入只在核准的原票、负责人、前态和未变基线上生效。所有历史回执必须保留，不能从浏览器或候选代码接收完成信号。

- `GET /claims/{评论操作号}/completion` 返回 `claim`（原 Comment 完整回执，包括任务、尝试、评论号）、`base`、`tree`（获准基线与树）、`branch` 和 `state`。仍需独立回读四项领取及原票。试用替身保持原领取投影稳定，验收和释放结果单独记账。评审中 `review`、返修 `rework` 保留名额和绑定。正式释放 `released` 只腾名额。验收合入 `merged` 另须 `accepted: true`、实际 `merge_commit` 和 `merge_tree`，确认该次验收和交付均属于原领取。单独关票或转 Ready 均不满足。
- `GET /history/main` 和 `GET /history/{完整提交号}` 返回 `repo`、`repo_id`、当前提交 `oid`、`tree` 和第一父提交 `parent`（根提交为 null）。按当前主干往前最多核对 16 个提交，再读主干。合入提交必须区别于授权输入，树与实际历史一致。缺少证明、归属变化或版本不符时保留占用。前置合入已包含在批准的基线时才可自动补位。主干已前进时，完成项仍能腾出名额，后续票须重新核对基线，不能自行切换。
- 停用时停止两端与替身，保留原库和项目核实在途效果。未引入数据库迁移或新配对协议。回退按同批冷备恢复，禁止沿用本次确认。

## 本人确认创建任务工作树

按 [ADR-0042](../../docs/adr/0042-development-contract.md#从确认的基线创建任务工作树535) 单独启用。仅限隔离 Linux 合成项目。沿用 [HTTPS 试用与单票领取替身](#单票领取替身) 的本机登记，保留空凭据、专用账号、独立配对和本机替身，只读核对仓库、用户和票据。不要开启领取、报告、开发、审核、检查、提交或推送能力。

- 用 [binding](#专用工作树绑定) 登记来源工作树、专用分支、配置与目录身份。改用独立的空闲实例，设 `session_id` 为 `new`，无需预建会话。限非 root 账号和本人 0700 项目，排除其他写者和普通工具。
- Server 的 `--ticket-trial` 管道另加 `"task_worktree_v1":{"base":"<来源 HEAD 的完整小写提交号>","tickets":[[42,582],[43,583]]}`。票号与稳定 ID 均为正整数，各自唯一，按票号升序登记 1 至 32 对，第一对与 `claim_sandbox.number`、`claim_sandbox.issue_id` 一致。两端分别核准相同清单。[Daemon](../daemon/README.md#隔离创建任务工作树) 不加载可执行实例。
- 本人的 HTTPS 浏览器在 `POST /api/github/binding` 用 `inspect_creation` 和 `create_worktree` 预览及确认，沿用原请求号、票据摘要、两分钟一次性确认和同源校验。来源与基线必须干净且保持不变。分支和项目根下的新目录均为 `clowder-<仓库 ID>-<票 ID>`。每张票保留独立的根会话、任务、尝试、分支和工作树。确认只授权本次创建。
- 按原票号用 `lookup_creation` 核对原请求，结果为 `created`、`conflict`、`partial` 或 `unknown`。成功须核对本机记录及现场。未核实或部分完成时保留现场与占用，禁止换号重发、重置和清理。停用时两端退出试用，保留项目、数据库和原执行记录供核对。旧登记默认关闭。

## 交付后回收本人创建的工作树

仅在上述隔离创建试用中，双方在本机管道与 `task_worktree_v1` 同级另加 `"worktree_release_v1":true`。从创建起保持登记、配对与连接有效。限本人单独创建的票，不能与批次合用。Daemon 须满足[独占条件](../daemon/README.md#回收专属工作树)。按 [ADR-0042](../../docs/adr/0042-development-contract.md#交付后回收本次任务工作树572) 核对，缺少证明时保留现场。

- 固定的任务分支没有单票推送许可。外部在隔离替身完成交付，本入口不执行领取、提交、推送或合并。部署者需保证原替身只读提供真实合入状态和对应的完整外部记录，核对期间排除其他写者。沿用下文草稿、证据、审核、Ready、验收和外部压缩合并的读取格式。用 `draft-target` 唯一已合入的 PR 定位原任务、尝试与合入记录。核对建稿、审核、Ready 账本、候选的唯一父、实际合入提交及树、已关闭的本票、主干推送 CI、验收回执、发布账本和实际报告评论（含附件）。按原发布规则完整核对报告正文，按原验收规则逐项比对实际结果、证据和验收评论。UI 报告还须在实际评论中核实前后两张图。缺项、格式不符或版本不一致时保留现场。此操作只有 GET 请求，不要求启用单票写入权限。
- `POST /api/github/binding` 的 `inspect_release` 只收原仓库、票号、登记修订与请求号。返回 `release` 中的保留原因或待确认范围。`bytes` 是目录内文件字节数，含关联指针，不代表可用磁盘增量。仅 `ready` 允许本人在两分钟内用同一请求号和单独的确认码提交 `release_worktree`。重新核对身份、交付与本机现场后，只执行一次。成功仅移除本票工作树与专属 Git 登记，释放占用。
- 未知、部分完成或中断保留现场与记录。用原票号再查 `inspect_release` 只查原回执。核对成功后 `removed` 表示原操作已完成，同路径的新目录不受影响。撤下登记前先核对在途操作，保留同批冷备。此操作不可撤销。

## 保存独立审核结论

仅当[本人请求独立审核](#本人请求独立审核)试用的同一个 `claim_sandbox` 显式登记 `review_verdict: true` 时开启。替身必须实现下述条件写入和按原号核对。原审核仍使用独立实例和新线程，要求它只返回一个 JSON 对象，`spec` 和 `quality` 各为 `PASS`、`FAIL` 或 `BLOCKED`，`findings` 是数组。顶层和每一条发现都必须是具名 JSON 对象，不能以字段顺序代替字段名，重复键也会拒绝。每项含 `axis`（`spec` 或 `quality`）、`severity`（`BLOCKER`、`SUGGESTION` 或 `NITPICK`）、`position`、`problem`、`basis`、`suggestion`。最多 32 项，文本限定为单行纯文本，每项每字段最多 768 字节，整体仍受原回复 16 KiB 限制。缺失或越界时无法判定。

在原 `POST /api/github/review` 通过 `history` 查看审核号、轮次、证据修订、两维结果与发现。本人用 `inspect` 预览草稿全文，`review.original` 指向原审核号，`review.dispositions` 逐项传入 `action` 和 `reason`，无发现传空数组。处置限已修改、拒绝或暂不修改。BLOCKER 不能直接拒绝。逐项核对后以相同参数、写入请求号和一次性确认调用 `confirm`。审核实例和结论均不能由调用方指定。仅双维均通过、无阻塞且无已修改待复审项的轮次才可在核实写入后显示通过。

验收表和报告栏记录创稿时的情况。保存本轮结论时，仅在「评审」小节列出候选提交、已回读的验收报告链接和双维结论。可从该链接核对逐项结果与证据。本票验收以本人另行确认后的票据记录为准。旧模板的原始记录保留，按原号查询时如与当前模板不符，不能据此推进或改写。

替身在同一私有套接字接收一次 `POST /verdicts`。按 `operation` 记账，原子核对本次归属、发布人、唯一未关闭草稿、`draft_request`、`pull`、`target`、原文 `before`、证据发布号 `publication`、`proof_request` 和完整实际评论 `comment`（含附件），仅把草稿正文替换为 `body`，成功时原样返回命令。按 `GET /verdicts/{operation}` 返回原命令。建稿回执保持原文，实际草稿查询返回更新后的全文。只有账本、草稿、提交与证据回读一致才能确认。失联、回读不符时查原审核号，不重试写入。旧检查和证据的结论不能沿用。撤下试用前核实在途动作。见 [ADR-0042](../../docs/adr/0042-development-contract.md#本人核对独立审核结论564)。

## 在原草稿 PR 复审修订版

同一任务、同一次尝试在原独占分支[推送修订版](#本人确认离线推送)后，沿用原草稿。本人按原入口依次确认新版检查、保存报告、发布和独立审核。新的审核副本必须与本次提交、树和清单相符。仍须本人核对本轮处置并单独确认保存。新结论通过前不能转 Ready。

- 替身的 `GET /drafts/{operation}` 必须保留首版回执。查询 `draft-target` 时，顶层 `target` 和唯一实际 PR 的 `target` 必须同时指向最新远端提交与树。实际 PR 的 `operation` 和 `push_request` 保留创稿时原号。仓库、票、分支、主干、父提交、PR 身份及归属保持不变。替身只返回首版目标时不能复审。
- 发布命令保留 `draft_request`，使用新 `push_request`、版本、检查号和保存号。替身写入前须同时核对实际 PR、远端、原创建和历次评审账本，拒绝额外改动。复审保存命令的 `before` 是刚核实的完整正文，只替换评审小节。概述中的提交保留创稿时版本。当前复审以评审小节所列提交、报告和结论为准。
- 每次发布使用独立的评论。Server 在确认回执时核对评论地址。若已由另一次发布占用，本轮保持待核对，不能复审。替身恢复独立评论后按原号重新核对，不补发。旧记录有重复地址时只认最早的发布，仍须核对实际评论。
- 按原号使用 `history`。草稿查询的 `creation` 是原创建回执。以 `publication.original` 查已确认的旧版发布时，核对原账本和实际评论，`historical: true` 表示历史证据。以 `review.original` 查旧版审核，`status: historical` 仅供查阅双维结论和已保存处置，无当前通过标记。两种查询可用原检查号或最新检查号。写入结果不明时只查原号，不补发、不另建 PR。

## 本人核对后转 Ready

仅在[保存独立审核结论](#保存独立审核结论)的同一个无凭据 Linux 替身显式登记 `claim_sandbox.ready_pr: true`。部署者须核实替身能从实际隔离仓库和完整的最新运行记录提供下列事实，并能原子核对所有条件。无法保证时保持关闭。

- `GET /repos/{repo}/pulls/{number}/ci` 按 PR 号返回 `pull`（建稿回执中的 `created`）、`target`、`title`、实际 `merge_tree` 和 `checks`。须从当前 main 和远端候选计算合并树。沿用单父限制，main 仍为候选的唯一父提交，合并树须等于候选树。冲突、主干前进或候选变化时暂停，须重新核对候选、检查、取证和评审。
- 每项含 `workflow`、`job`、正整数运行号 `run` 和次数 `attempt`、`result`、实际验证的候选 `head`、主干 `base` 和合并树 `tree`。替身按同一个 PR、目标和标题返回各项最新一次，包含未完成、失败和取消的运行，禁止截断或只选成功项。运行中用 `pending`。按[本仓工作流](../../.github/workflows)，`ci / check` 和 `pr-title / title` 均须 `success`。同一主干只改标题或正文时，`ci-base-change / base-change-check` 可缺省或为 `skipped`。重名、未知、版本不符和任何失败都不放行。Server 逐项核实后按上述工作流顺序保存和复查，数组顺序变化不影响同一批运行的判定。
- `POST /ready` 接收单次 `operation`、原已核实的完整 `verdict` 命令和上述 `ci`。替身须按号持久记账，原子核对实际发布人、任务与领取、唯一开放草稿及完整正文、审核记录、目标版本、实际报告与附件和 CI 快照，只把 `draft` 改为 `false`。成功时返回 200 和原命令，`GET /ready/{operation}` 只读返回同一命令。建稿回执保持不变，实际 PR 查询返回最新状态。

本人在原 `POST /api/github/review` 上用 `inspect`，除原绑定与检查号外传 `review.original` 原审核号和 `review.ready` 已保存结论的写入号，不传实例或处置。仅全部通过才返回两分钟有效的一次确认。`confirm` 带相同参数、请求号和确认。CI 未通过时返回 `ready.status=blocked` 和可核实的运行，版本或证据无法核实时返回 409。结果不明用 `history` 只传原审核定位，不传 `ready`，按原操作核对账本与实际 PR。仅回读一致才标 `ready`，否则待核对，不重发。转 Ready 后，草稿与当前版本发布的 `history` 只在原号、已确认的转换、当前 PR、报告和 CI 仍可核实时返回原回执。旧版发布仍按原账本和实际评论核对，不要求当前 PR 和 CI 与旧版一致。历史查询不能确认待核对的转换，也不会重新开放写入。撤下登记前核对在途操作。没有真实外写、数据库迁移或合并授权。见 [ADR-0042](../../docs/adr/0042-development-contract.md#仅在隔离替身确认转为正式-pr567)。

## 回写本票验收

仅在 [Ready 试用](#本人核对后转-ready) 的同一个无凭据替身显式登记 `claim_sandbox.ticket_acceptance: true`。替身须能逐个操作记账，并在每次写入时原子核对实际身份、仓库与票号及其稳定 ID、领取和已完成的步骤、Ready 对应的 PR、候选与主干、完整报告、附件及 CI。不能保证就保持关闭。见 [ADR-0042](../../docs/adr/0042-development-contract.md#仅在隔离替身回写本票验收568)。

- 本人通过原 `POST /api/github/review` 的 `inspect` 传入原绑定、检查、审核号 `review.original` 和 `review.acceptance.ready`（转 Ready 的操作号）。沿用同源校验和两分钟一次性确认。仅限当前报告逐项通过的本票。验收区按报告顺序从 `- [ ] AC01 ` 连续编号，每项一行，含重复小节、已勾选项或无法逐行核实的内容时停止。
- 核对后用同一请求号、确认和 `confirm` 提交，另传 `review.acceptance.approved`，按预览顺序列出每一项的 `id`。每个标识为绑定本次确认、顺序、原文和证据的 64 位十六进制摘要。完整 `criterion` 留在预览中供本人核对，确认请求仍受 8 KiB 上限约束。缺项、重复、调序或跨预览使用均拒绝。不能代传评论或正文。每次 `POST /acceptance` 只授权一个 `action`，携带本步 `operation`、先前步骤号数组 `previous`、原 `ready` 命令和共同的 `plan`。替身须验证先前步骤的顺序、原号、内容及现场，防止并发与重复操作。
- `comment` 仅追加尚不存在的 `plan.comment`。`check` 只把验收区 `plan.criteria` 中对应的勾选位改为小写 x。其余字节原样保留。前后正文须分别符合 `plan.before`、`plan.after`（正文字符串按 serde_json 编码后取 SHA-256 小写十六进制）。`release` 只移除 `in-progress`。各步成功返回 200 和 `{"command":原命令,"comment_id":证据评论号}`，`GET /acceptance/{operation}` 只读返回同一对象。
- 结果不确定或票据变化就停止。`history` 只传原审核定位，核实各步账本、实际评论与当前票面。缺失或不一致时 `acceptance.status` 为 `unknown`。已核实部分为 `partial`，另行确认后可继续尚未发出的步骤。全部核实为 `complete`。查询不重发，未确认的步骤不视为完成。回退前先核对在途写入。没有数据库迁移、真实 GitHub 写入、关票或合并权限。

## 核对压缩合并

仅在[回写本票验收](#回写本票验收)的同一无凭据 Linux 单票替身另行登记 `claim_sandbox.squash_merge: true`。登记人须是本人维护者。资源组、真实平台和已有登记没有合并权限。见 [ADR-0042](../../docs/adr/0042-development-contract.md#在单票替身核对压缩合并569)。

本人在 `POST /api/github/review` 使用原绑定、检查与审核号，`review.squash` 传 Ready 操作号。先 `inspect`，仅当最新检查、独立评审、证据、Ready、本票三项验收、仓库规则和实际版本全部符合时才允许 `confirm`。沿用同一请求号和两分钟内有效的一次确认。重新核对时发现变化返回 409。规则无法保证时只显示 `blocked`，由维护者在外部核对处理。只在替身的私有套接字提供以下契约。

- `GET /repos/{repo}/pulls/{number}/squash` 返回原 `target`、`pull`、`actor`、`actor_id`、正整数规则修订 `revision`。须明确 `maintainer`、`allowed`、`squash`、`atomic` 全为真且 `delete_branch` 为假。涉及额外审批时，未经维护者批准必须拒绝。
- `POST /squashes` 只发一次。命令含 `operation`、完整 `rules`、`ready`、验收操作号数组 `previous`、`plan` 与 `comment_id`。替身须按原号记账，在同一次条件更新中比对全部身份、规则、验收、证据、检查和 PR，锁定候选与 main，确认单父及实际待合并树。压缩提交沿用 `ready.ci.title` 和 `ready.verdict.body` 全文。草稿模板中的占位文字不授予权限，结论以回读的证据和验收为准。不得删除资源。不能保证时禁用写入。响应与 `GET /squashes/{operation}` 都为 `{command, sha}`。
- `draft-target` 须保留唯一原 PR，外层 `target.base_sha` 更新为实际主干。PR 原目标保持不变，状态为 `merged`，另有 `merge` 包含 `method: squash`、`actor`、`actor_id`、`operation`、`sha`、原 `ready`、`release` 操作号和 `external`。仅没有本地请求时接受维护者的外部合并记录，不能凭相同代码树结算其他请求。
- `GET /repos/{repo}/commits/{sha}` 从实际提交读取 `repo_id`、`sha`、`tree`、`parents`、`title`、`body`，给出当前 `main` 及该提交是否在其历史中 `on_main`。同一路径加 `/ci` 返回该合入版本的最新主干运行，含 `repo_id`、`sha`、`tree`、`branch: main`、`event: push`、`workflow: ci`、`job: check`、`run`、`attempt` 和 `result`，不得只选择成功结果。本票按原号独立读取。

`history` 只传原审核定位。结果不明保留原意图，不补发。已合入、代码树、本票和主干 CI 分开显示。后续失败或待核对不撤销合入事实。回退前停写并核实在途请求，保留工作树、分支和记录。无数据库迁移、配对协议变更或真实 GitHub 合并。

### 核对父规格（隔离试用）

在已开启 `squash_merge` 的单票 `claim_sandbox` 中另行登记 `spec_acceptance`。例如下列登记只允许在本票 42 的本地合并已核实后验收父规格 3。子票 41 已拆分，由 42 实际交付。

```json
{"number":3,"issue_id":543,"children":[{"number":41,"issue_id":581,"replacements":[42]},{"number":42,"issue_id":582}]}
```

无凭据替身须提供同仓库 GitHub 原生子项短页和完整计数、真实票面与评论、#568、#569 的原号账本、实际 PR、主干提交和对应推送 CI。每张票按「父 spec」声明关联一个父 AC，沿用审核时的语法。仅有一个父 AC 时可只写父票号。拆分票不计作通过，登记人须在原票留一条「已拆分，替代票 #42」格式的评论，多票用「、」分隔。替代票须属于同一父 AC 且有完整交付。无法证明清单完整、替代关系或实际验收时不能关闭。

核对各子票的历史评审时，沿用原评审账本中的审核号、轮次和逐项处置。每张子票须有独立审核号，评审正文须能从创稿模板、当轮候选、报告地址、公开发现和处置逐字重建，与原号账本、实际 PR 及合入提交一致。任一维度不通过、仍有阻塞、已修改待复审、记录缺失或相互冲突均不能确认。私有审核答复仍只留在原 Server。

本人在 `POST /api/github/review` 沿用原绑定、检查和审核号。先以 `inspect` 传 `review.spec.merge`（原合并号），查 `spec.rows` 与 `spec.children`。仅 `preview` 允许确认，须在两分钟内用原请求号带上 `confirmation` 和按顺序排列的 `review.spec.approved`（各父 AC 的 `id`）发送 `confirm`。未知时以 `history` 只传原审核定位，`partial` 可重新预览，`complete` 表示三步均核实。

从 `GET /repos/{repo}/issues/{number}/spec-revision` 取得父项和仓库标识（`number`、`issue_id`、`repo_id`）、登记人（`actor`、`actor_id`）、正整数版本 `revision` 和 `atomic: true`。版本须覆盖整个验收范围，原生关系、票面、交付、证据、权限或账本任一变化均须更新。替身在同一版本内原子复核授权、身份、原生清单、全部交付和原操作链后，才可对 `POST /spec-acceptance` 的单步请求追加证据评论、仅勾选指定行或关闭指定父项。按 `GET /spec-acceptance/{operation}` 回读原命令和评论号，另查实际效果。无此保证不要启用。未知结果只查询原审核，未派发的后续步骤重新确认。停用前先核实在途操作，不改旧登记或数据库结构。

### 把选中的审核发现送回原实现线程

只在已开启 `review_verdict` 的 HTTPS 单票替身试用中使用。部署者另行核实 [Daemon 的原线程登记](../daemon/README.md#原实现线程只读投递)，在 `--ticket-trial` 顶层提供 `review_delivery_v1` 对象，填入原生记录的初始字节数 `bytes` 和对应的 `sha256`。本人直聊根会话两端的模型均须为 `offline`、`gpt-5.4`、`default`。登记只适用于这次尝试绑定的专用实现实例。原绑定和普通聊天入口保持不变。

在工作台同源、本人登录且带 CSRF 的 `POST /api/github/review` 上扩展以下步骤。工作台操作见[送回审核发现与复审](../web/README.md#送回审核发现与复审)。

1. 在领取结果中核对本次尝试 `attempt_id` 和实现会话。查本轮已保存结论，`review_delivery_v1: true` 表示 Server 已登记并能核对投递记录。返回 `delivery_operation` 时只能用该号查询原投递。保留 `repo`、票号 `number`、`revision`、`task_id`，以及 `review` 的 `bound_request`、`check_request` 和原审核号 `original`。
2. 生成并保存新 `request_id`，用 `action: "inspect"`，在 `review` 内增加 `"delivery":{"selected":[1,3]}`，编号从 1 开始，非空且严格递增。不可夹带其他动作或自填正文。仅在 `status: "preview"` 时展示预览。核对任务、版本 `head/tree/manifest`、轮次 `round`、审核号 `operation` 与 `delivery` 中的尝试 `attempt_id`、环境 `environment_id`、实例 `instance_id`、实现会话 `session_id`、所选编号 `selected`、完整消息 `text` 和投递号 `operation`。
3. 本人单次确认后，带上返回的 `confirmation`，仅改 `action` 为 `"confirm"`。同一审核轮次最多投递一次。投递不批准任何命令、补丁或后续动作。
4. 响应丢失、断线或 `unknown` 时只查原号。用 `action: "history"` 和新的查询号，保留原审核号，将 `review.delivery` 整体换为 `{"original":"原投递号"}`。仅 `delivered` 表示核实已送达。查无记录、409 和其他未核实结果都应标为待核对，禁止自行重发。待核对时须由实现端同时证明本机回执、原目录身份与原候选版本。已核实送达后，即使版本变更也可按原审核号与投递号只读核对历史。

修订后，在同一草稿 PR 重新检查并发布证据，沿用[本人请求独立审核](#本人请求独立审核)发起复审。`POST /api/github/check` 的 `history` 在可查看审核时通过 `review_history` 返回同一次尝试、同一审核目标下旧提交已保存的审核号 `operation`、轮次 `round` 和检查号 `check`。详情用原审核号和检查号查询，旧结论只作历史。

停用前先核对在途操作。两端撤去登记并停止试用，保留同批记录。没有数据库迁移或真实平台写入。
