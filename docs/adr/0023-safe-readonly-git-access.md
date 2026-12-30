# ADR-0023: 会话工作区安全只读 Git status/diff 链与 worktree 元数据约束

- 状态：proposed（S3-2 已按本决策完成实现，待维护者终审合入后转为 accepted）
- 日期：2026-12-20
- 相关：[ADR-0013](0013-pairing-and-environment-identity.md)、[ADR-0015](0015-target-selection.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0021](0021-external-token-authentication.md)、[ADR-0022](0022-safe-workspace-file-access.md)

## 背景

#79（父 spec #71 的 S3-2）需要为已授权会话提供安全、只读的 Git `status` 与 `diff` 查询能力，并作为 S3-1 之后的唯一 Git contract owner 一次性冻结 Git 协议帧、Git REST 响应结构、允许的 Git 元数据根目录（metadata root）定义、受限进程环境/参数、配置预扫描规则与稳定错误表，供后续 S3-3b（Web Git diff 面板）和 S3-4a（完整 diff SHA-256 引用核对）直接消费。

与普通只读文件读取不同，Git 子进程会在只读命令中自动发现父目录 `.git`、解析 worktree 指针、写入可选索引锁（`index.lock`）、执行仓库或外置配置里的 `include.*` / `filter.*` / `core.fsmonitor` / `diff.external` / `diff.*.textconv` / `core.hooksPath` / `core.pager`、甚至在 `git status` 中进入 submodule 工作树触发子仓库的 `filter.*`。V03 实机探针（Git 2.53.0，Linux）同时验证了两项关键事实：

1. 在 Git 2.53.0 中传入空值 `-c include.path=` 会触发 `error: relative config includes must come from files`（退出码 `128`），必须使用 `-c include.path=/dev/null`；更重要的是，仓库本地 `.git/config` 内的 `[include]` 与 `[filter.*]` 仍会在 CLI 覆盖参数下执行，因此**执行前对配置文件做静态预扫描并拒绝危险键是强制防线，不可省略**。
2. 仅设 `-c submodule.recurse=false -c status.submoduleSummary=false` 不足以阻止 `git status` 进入脏 submodule 工作树执行子仓库 `filter.*.clean`；叠加 `--ignore-submodules=dirty` 与 `-c diff.ignoreSubmodules=dirty` 后，子仓库工作树过滤器完全不执行，同时主仓仍可准确报告 submodule gitlink commit 变化（`submodule: true`）。

## 决策

### 1. 浏览器 REST 路径、查询白名单与 Bearer `files` scope

- 在 S3-1 文件接口旁新增两条只读 Git 接口：
  - `GET /api/sessions/{id}/git/status`：查询参数仅允许必填正整数 `expected_generation`。
  - `GET /api/sessions/{id}/git/diff`：查询参数允许必填正整数 `expected_generation`、可选 `scope`（`"unstaged"` | `"staged"`，默认 `"unstaged"`）、可选 `path`（默认 `""` 表示当前 scope 的整仓 diff；非空时为绑定工作区内相对路径）。
- 查询参数复用 S3-1 严格白名单规则：拒绝未知键、重复键、非法 percent-encoding、非 UTF-8、零或缺失 `expected_generation`、`scope` 非法值以及任何试图覆写 `root`/`environment_id`/`instance_id`/`system_account`/`baseline`/`git_dir` 的参数，返回 `400 invalid_query`。
- `path` 在 Server 与 Daemon 双端复用 `validate_relative_file_path(path, true)` 校验：拒绝绝对路径、`.`/`..`、`\`、控制字符、超长/超段路径（`400 invalid_path`）以及任何 `.git` 路径组件（`403 git_path_forbidden`）。
- 权限与认证复用 ADR-0021 与 ADR-0022（不修改 S2-1a token 认证、TTL、限流、DTO 或撤销契约）：
  - 在 `apps/server/src/token.rs::required_capability` 中将 `GET /api/sessions/{id}/git/status` 与 `GET /api/sessions/{id}/git/diff` 注册为 `Capability::Files`；非 `GET` 方法或未知子路径保持 fail-closed（`None` → `403 forbidden`）。
  - 缺少 `files` scope 或 owner 能力已撤销 `"files"` 的 Bearer 返回 `403 {"error":"forbidden"}`；Bearer 与 Cookie 冲突返回 `401 bearer_cookie_conflict`；跨账号或未知会话统一返回 `404 not_found` 且 `binding: null`，不向 Daemon 转发。

### 2. 消费公共信封的 Git REST 响应（`GitEnvelope`）

- Server 始终以持久化 `chat_sessions` 与 `environment_identities` 构造与 S3-1 完全一致的七维 `FileSessionBinding`（`account`/`session_id`/`environment_id`/`instance_id`/`system_account`/`connection_generation`/`root`）。
- `GitEnvelope` 复用 S3-1 公共信封基础字段（`request_id`、`action`=`"git_status"`|`"git_diff"`、`ok`、`binding`、`path`、`complete`、`truncated`、`truncation_reason`、`content_kind`、`content`、`size_bytes`、`digest`、`error`），并补充 S3-2 拥有的 Git 结构化字段：
  - `content_kind`：`"git_status"` | `"diff"` | `"binary"` | `"invalid_utf8"` | `null`。
  - `repo`（成功时存在）：`{ is_worktree, branch, head_oid, unborn, clean }`。
  - `diff_scope`（仅 `git_diff`）：`"staged"` | `"unstaged"`。
  - `baseline`（仅 `git_diff`）：固定为 `"head_to_index"`（`staged`）或 `"index_to_worktree"`（`unstaged`）；绝不接受外部自定义 ref 或修订范围。
  - `status_entries`（仅 `git_status`）：每项包含 `path`（非法 UTF-8 路径为 `null`）、`orig_path`（重命名/复制原路径）、`staged`（HEAD→index 状态）、`unstaged`（index→worktree 状态）、`untracked`、`renamed`、`binary`、`submodule`、`invalid_utf8`。状态枚举固定为 `unmodified`、`modified`、`added`、`deleted`、`renamed`、`copied`、`type_changed`、`unmerged`、`untracked`。
  - `binary`、`submodule`、`renamed`：汇总布尔标记，便于 S3-3b 与 S3-4a 直接判定。
  - `digest`：**仅当** `action == "git_diff" && ok && content_kind == "diff" && complete && !truncated` 时返回 64 位小写十六进制 SHA-256（对完整 UTF-8 diff 内容计算）；`git_status`、截断 diff、二进制 diff、无效 UTF-8 diff 或错误响应恒为 `null`，确保 S3-4a 只消费完整文本 diff 摘要。

### 3. 允许的 Git 元数据根目录（Metadata Root）与 Worktree 双向校验

- 在 Daemon `InstanceDef` 中新增向后兼容可选字段 `allowed_git_metadata_roots: Vec<PathBuf>`（`#[serde(default)]`，`load_instances` 校验全部为绝对路径）。该字段**仅**授权只读 Git 元数据（`gitdir`/`commondir`），不扩大 `FileService` 的 `allowed_directories` 文件读取范围。
- 允许的 metadata root 集合为该实例的 `allowed_directories ∪ allowed_git_metadata_roots`。`GitService` 启动时以与 `FileService` 相同的 Linux 逐段 `O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `fstat` 方式将全部 allow-root 与 metadata-root 固定为 `PinnedAllowedRoot`（记录 `allow_fd` 与不可变 `(st_dev, st_ino)`）。
- **禁止父目录发现与越权挂载**：
  - 先相对固定 `allowed_directories` FD 打开绑定工作区 `workspace_fd`，核验其允许根 `(st_dev, st_ino)` 未被替换且沿途每一目录组件均无符号链接、无跨挂载点（`st_dev == pinned.dev`）。
  - 仅通过 `fstatat(workspace_fd, ".git", AT_SYMLINK_NOFOLLOW)` 检查工作区根自身：不存在直接返回 `not_a_git_repository`（绝不向父目录探测）；符号链接直接返回 `symlink_not_allowed`；非常规文件/目录返回 `invalid_git_metadata`。
- **普通仓库（`workspace/.git` 为真实目录）**：
  - 相对 `workspace_fd` 以 `O_DIRECTORY | O_NOFOLLOW` 打开 `gitdir_fd`，确认 `st_dev` 一致、落入允许 metadata root、存在常规文件 `HEAD` 与真实目录 `objects`、且不含越界 `commondir` 文件或 `objects/info/alternates`。此时 `commondir == gitdir`。
- **Linked Worktree（`workspace/.git` 为常规文件）**：
  - 以 `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `fstat(S_IFREG)` 读取不超过 4096 字节的 `gitdir: <path>` 单行指针。
  - 在允许 metadata root 集合内以无符号链接、同设备 `st_dev` 方式打开 `gitdir_fd`；超出范围或跨挂载返回 `git_metadata_outside_root`，遇符号链接返回 `symlink_not_allowed`。
  - 在 `gitdir_fd` 内以无符号链接常规文件方式读取 `commondir`（解析后同样须落在允许 metadata root 内、无符号链接、同 `st_dev`），并执行**双向校验**：
    1. `gitdir` 必须严格位于 `commondir/worktrees/<single_component>` 下，且通过 `commondir_fd` 逐段 `openat(O_DIRECTORY | O_NOFOLLOW)` 核对 `(st_dev, st_ino)` 与 `gitdir_fd` 一致；
    2. `gitdir/gitdir` 必须为常规文件（无符号链接），其解析路径必须严格回指 `workspace/.git`，且对应父目录与 `.git` 文件 inode 与已固定的 `workspace_fd` / `workspace/.git` 完全一致；
    3. 拒绝 `commondir/objects/info/alternates`、`commondir/objects/info/http-alternates`（及 `gitdir/objects/info/` 同名文件），拒绝关键元数据入口（`HEAD`、`config`、`config.worktree`、`commondir`、`gitdir`、`info/attributes`、`info/exclude`、`objects` 及 `objects/pack`、`objects/00..ff`）为符号链接。

### 4. 执行前配置扫描、每请求私有全叶子快照 Shadow `GIT_DIR` 与受限 Git 子进程

- **配置预扫描与白名单合成（执行任何 `git` 前必跑）**：相对已验证的 `gitdir_fd` 与 `commondir_fd` 以 `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `fstat(S_IFREG)` 检查并读取 `config` 与 `config.worktree`（单文件上限 `GIT_CONFIG_SCAN_MAX_BYTES = 256 KiB`，超限、符号链接、非常规文件、含 NUL 字节或语法畸形一律 fail-closed 拒绝）。解析器按 Git 大小写无关节/键规则拒绝以下危险项（返回 `403 git_config_forbidden`）：
  - 任意 `include.*`、`includeIf.*`、`filter.*`、`credential.*`、`alias.*`、`pager.*`、`difftool.*`、`mergetool.*` 节；
  - `core.fsmonitor`、`core.hooksPath`、`core.pager`、`core.sshCommand`、`core.editor`、`core.askPass`、`core.gitProxy`、`core.attributesFile`、`core.excludesFile`、`core.worktree`、非关闭值的 `core.bare`；
  - `diff.external`、`diff.*.textconv`、`diff.*.command`、`diff.*.cachetextconv`、`merge.*.driver`、`gpg.program`、`uploadpack.*`、`receive.*` 及 `remote.*.uploadpack` / `remote.*.receivepack` / `remote.*.proxy`。
  - 扫描同时仅提取 8 个只读格式白名单键（`core.filemode`、`core.ignorecase`、`core.precomposeunicode`、`core.symlinks`、`core.autocrlf`、`core.eol`、`extensions.objectformat`、`extensions.refstorage`），绝不采纳或透传 `extensions.worktreeConfig`、任何路径键或可执行键。
- **每请求私有全叶子快照 Shadow `GIT_DIR`（消除经仓库路径的 config / alternates / objects / pack / refs / reftable 执行期 TOCTOU）**：
  - 仅靠执行前后 inode/SHA-256 复核，或仅持有 `objects/`、`objects/pack/`、`refs/`、`reftable/` 的顶层目录 FD，都无法阻止 `spawn` 后把内部叶子目录项（如 `config`、`config.worktree`、`objects/info/alternates`、`objects/ab/<oid>`、`objects/pack/*.pack`、`refs/heads/*`、`reftable/*`）替换为指向允许根外部的符号链接，令 Git 在重解析子路径时越权读取或执行外部命令。
  - 因此每次验证后由 Daemon 通过 `mkdtemp` 原子创建私有 `0700` shadow `GIT_DIR`（核验 `st_uid == geteuid()` 与精确 `0700` 模式，全部内容经 `openat`/`mkdirat` 相对 `shadow_fd` 创建，请求结束 `Drop` 自动清理），**不创建任何指向原仓库的符号链接或 `/proc/self/fd` 目录链接，也不使用硬链接（避免原地写穿透）**：
    - **源硬链接 fail-closed 拒绝（`st_nlink == 1`）**：所有进入配置扫描、worktree 指针校验与 shadow 快照的源常规文件（`config`、`config.worktree`、`HEAD`、`index`、`packed-refs`、`info/exclude`、`refs/**`、`reftable/**`、`objects/pack/*`、`objects/00..ff/*` 及 linked worktree `.git`/`commondir`/`gitdir`）均在 `O_NOFOLLOW` 打开前、打开后与读取/复制后核验 `st_nlink == 1`；任何 `st_nlink != 1` 的硬链接文件一律 fail-closed 返回 `403 git_metadata_outside_root`（绝不静默跳过或复制进 shadow），杜绝攻击者在允许目录内通过硬链接将根外对象或元数据带入私有快照。安全取舍：Linux 下无法在不遍历整盘的前提下可靠枚举某一 inode 的全部硬链接路径，因此对本地硬链接克隆（如未加 `--no-hardlinks` 的 `git clone /local/path`）同样 fail-closed 拒绝；此类本地克隆需使用 `git clone --no-hardlinks` 或 `git repack -a -d` 解除对象硬链接。
    - `config`（`0400` 私有文件）：严格由上述 8 个白名单格式键 + 固定禁用项合成，彻底隔绝原始 `commondir/config` 与 `config.worktree`；
    - `HEAD` 与可选 `info/exclude` 经校验后按有界读取所得的字节重写为 `0400` 私有文件，使用新文件的 `mtime`。`info/attributes` 保持排除。
    - `index` 与可选 `packed-refs` 经 `openat(O_NOFOLLOW)` + `fstat(S_IFREG && st_dev == expected_dev && st_nlink == 1)` 校验后，采用与对象和引用叶子相同的复制路径，优先尝试 Linux `FICLONE`（写时复制 reflink），失败时回退到有界流式复制。两条路径均核对目标 FD 的实际 `st_size` 并复核源 FD 的 `st_nlink == 1`。reflink 按目标实际大小计费，流式复制逐块计费，并补计目标超出已计费的字节。复制路径通过 `futimens` 保留源时间戳，设置失败返回 `git_failed`。其中 `index` 的源 `mtime` 用于保持 Git 的 racy-git 检测语义。
    - `objects/`：私有 `0700` 目录，内含**空只读 `0500` `objects/info/`**（结构性阻断 `alternates` 与 `http-alternates`）；对 `objects/pack/` 与 `objects/00..ff/` 逐项 `O_NOFOLLOW` + 同 `st_dev` + `st_nlink == 1` 遍历，遇任意符号链接拒绝 `symlink_not_allowed`，遇硬链接拒绝 `git_metadata_outside_root`，将合法 pack/idx/rev/bitmap/mtimes/`multi-pack-index` 与松散对象叶子文件全部私有快照复制（`0400`）到 shadow 内；
    - `refs/` 与 `reftable/`：逐层 `O_DIRECTORY | O_NOFOLLOW` + 同 `st_dev` + `st_nlink == 1` 递归遍历（最大深度 32），遇任意符号链接、硬链接或非常规文件直接拒绝，将全部叶子文件私有快照复制（`0400`）到 shadow 内；若 linked worktree 使用 `reftable` refStorage，则在私有 shadow 根下镜像 `common/` 与 `wt/`（`wt/commondir` 仅写 `../common`，整个 shadow 内仍零符号链接、零原仓库路径）；
    - `hooks/`：空只读 `0500` 目录；
    - 单次快照的字节预算为 `256 MiB`，文件数预算为 `20,000`（精确计入包括合成 `config`、`HEAD`、`commondir`、`info/exclude` 在内的全部 shadow 文件），ref 深度上限为 `32`。在目录、文件及分块循环和 `FICLONE` 调用前后检查请求期限与取消标志。`FICLONE` 在阻塞任务中同步执行，内核调用挂起时工作线程要等待返回。请求的异步等待仍可到期并返回 `timeout`。阻塞任务持续占用并发槽，直到调用返回、发现超时或取消、丢弃私有快照并退出。此路径在启动 Git 子进程前结束。该取舍允许慢文件系统暂时占用现有工作槽，也将未完成的快照、文件描述符及其清理保留在同一个任务中。
    - **零原仓库路径/FD 暴露**：除使用 `reftable` 的 linked worktree 在 shadow 内部使用 `../common` 外不写入 `commondir` 文件；全场景不设置 `GIT_COMMON_DIR` 环境变量；子进程仅继承单一 `shadow_fd`（`>= 3`），对原仓库 `.git/`、`commondir/` 及任何内部叶子无任何路径或 FD 引用。
- **安全边界（明确硬链接取舍与同 UID 限制）**：
  - Shadow `GIT_DIR` 的 `0700`/`0400` 权限提供跨系统账号访问控制，并在全叶子 `O_NOFOLLOW` + 同 `st_dev` + `st_nlink == 1` 私有快照后**防御通过仓库或工作区可变路径发起的并发替换、符号链接/硬链接根外逃逸与短暂注入 TOCTOU**。
  - **本机制不宣称对同一有效 UID 的恶意进程不可变**：与 ADR-0022 及 Daemon 本地凭据存储边界一致，同一系统账号下的进程仍可直接访问该用户拥有的 `/tmp` 私有目录或 `/proc/<daemon_pid>`；同 UID 进程隔离属于操作系统账号或容器级边界。
- **FD >= 3 分配与执行前/后 TOCTOU 复核**：
  - 跨子进程继承的 `shadow_fd` 以及 `pre_exec` 用于 `fchdir` 的 `ws_child_fd` 统一经 `fcntl(fd, F_DUPFD_CLOEXEC, 3)` 分配到 FD `>= 3`，即使 Daemon 在关闭标准输入/输出/错误（FD `0..2`）的环境下运行也不会与 `Stdio::null()`/管道发生冲突。
  - 保留执行前与退出后的 `reverify_before_exec`（从固定 `PinnedAllowedRoot` 逐段 `O_NOFOLLOW` + `st_dev` 复核 `workspace`/`gitdir`/`commondir`、linked worktree 双向指针、`objects/info/alternates`/`http-alternates` 与全部 4 个配置槽位 inode + SHA-256），作为纵深防线检测并 fail-closed 报告顶层篡改。
  - 子进程不在参数或 `current_dir` 中重新解析字符串路径：`pre_exec` 仅调用异步信号安全的 `setpgid(0, 0)`、`fchdir(ws_child_fd)` 并仅为 `shadow_fd` 清除 `FD_CLOEXEC`，向 `git` 仅传入 `--work-tree=.` 与 `--git-dir=/proc/self/fd/<shadow_fd>`。
- **受限环境（`env_clear()`）**：仅注入 `PATH=/usr/bin:/bin`、`LC_ALL=C`、`GIT_CONFIG_NOSYSTEM=1`、`GIT_CONFIG_GLOBAL=/dev/null`、`GIT_ATTR_NOSYSTEM=1`、`GIT_OPTIONAL_LOCKS=0`、`GIT_TERMINAL_PROMPT=0`、`GIT_DISCOVERY_ACROSS_FILESYSTEM=0`、`GIT_LITERAL_PATHSPECS=1`；不注入 `GIT_COMMON_DIR`，彻底清除外部 `GIT_CONFIG_SYSTEM`、`GIT_EXTERNAL_DIFF`、`GIT_PAGER`、`PAGER`、`GIT_SSH*`、`GIT_DIR`、`GIT_WORK_TREE`、`GIT_INDEX_FILE`、`GIT_CONFIG_PARAMETERS` 等变量。
- **固定参数与基线**：所有调用固定传入 `--no-optional-locks`、`--no-pager`、`-c core.fsmonitor=false`、`-c core.hooksPath=/dev/null`、`-c include.path=/dev/null`（V03 证实 Git 2.53.0 拒绝空值 `-c include.path=`）、`-c submodule.recurse=false`、`-c status.submoduleSummary=false`、`-c diff.ignoreSubmodules=dirty`、`-c core.attributesFile=/dev/null`、`-c core.excludesFile=/dev/null`、`-c core.pager=cat`、`-c core.quotePath=false`、`-c color.ui=false`、`-c diff.external=`、`-c diff.noprefix=false`、`-c diff.mnemonicPrefix=false`、显式 FD 锚定 `--git-dir=/proc/self/fd/<shadow_fd>` 与 `--work-tree=.`（相对 `fchdir(ws_child_fd)`）。`git status` 固定使用 `status --porcelain=v2 -z --untracked-files=all --branch --ignore-submodules=dirty`（并用 `--numstat -z` 检测二进制文件）；`git diff` 固定使用 `diff [--cached] -M --no-ext-diff --no-textconv --no-color --ignore-submodules=dirty`，有路径时仅放在 `--` 之后。
- **进程组超时、输出上限与脱敏**：子进程通过 `pre_exec` 调用 `setpgid(0, 0)` 独立成组，stdout/stderr 使用非阻塞 `poll` 读取并执行严格字节上限。请求超时（5 秒）、取消或 diff stdout 超过 `GIT_DIFF_MAX_BYTES + 1`（512 KiB + 1）时立即向整组发送 `SIGKILL`（`kill(-pgid, SIGKILL)`）并 `wait()` 回收，杜绝孤儿孙进程与 OOM；工作槽 permit 在子进程彻底退出并回收后才释放。stderr 仅做有限缓冲并由服务端/Daemon 映射为稳定脱敏错误码，绝不返回原始 stderr、绝对路径或配置原文。

### 5. 协议帧、硬限制表与稳定错误表（保持 `PROTOCOL_VERSION = 1`）

- 新增文本帧 `git_request`（Server→Daemon）与 `git_response`（Daemon→Server），不改变 `PROTOCOL_VERSION = 1` 与 Server `SCHEMA_VERSION = 6`。
- 硬限制表：

| 限制项 | 常量 | 硬上限 | 超限结果 |
|---|---|---|---|
| `git_status` 最大条目数 | `GIT_STATUS_MAX_ENTRIES` | `1000` | 停止收集并返回前 1000 条（`complete: false, truncated: true, truncation_reason: "max_entries"`） |
| `git_diff` 最大输出字节 | `GIT_DIFF_MAX_BYTES` | `512 KiB`（524,288 字节） | 读满 512 KiB + 1 即终止进程组并返回有效 UTF-8 前缀（`complete: false, truncated: true, truncation_reason: "max_bytes", digest: null`）；`size_bytes` 记录捕获字节数 |
| 单次序列化响应上限 | `GIT_RESPONSE_MAX_BYTES` | `DAEMON_WS_MAX_MESSAGE_BYTES`（3 MiB + 4 KiB） | Daemon 发送前校验，超限改回 `413 response_too_large` |
| 单请求超时 | `GIT_REQUEST_TIMEOUT_SECS` | `5 秒` | Server 与 Daemon 限时，迟到响应丢弃。Daemon 阻塞任务在检查点处理超时，已启动 Git 时强杀并回收整个进程组。Daemon 等待任务最多额外留 `250 ms`，到期返回 `timeout`，由 Server 映射为 `504` |
| 单会话 / 全局并发上限 | `GIT_MAX_CONCURRENT_PER_SESSION` / `GIT_MAX_CONCURRENT_GLOBAL` | `4` / `16` | 超限返回 `429 concurrency_limit_exceeded`；Daemon permit 在阻塞任务与子进程完全退出前持续占槽 |
| 配置文件预扫描上限 | `GIT_CONFIG_SCAN_MAX_BYTES` | `256 KiB` | 超限 fail-closed 返回 `403 git_config_forbidden` |

- 新增 Git 专属错误码（复用 ADR-0022 全部公共认证/绑定/路径/并发/超时/平台错误码）：

| 错误码 | HTTP 状态 | 来源 | 含义 |
|---|---|---|---|
| `not_a_git_repository` | `422` | Daemon | 绑定工作区根目录无 `.git`（禁止父目录发现） |
| `git_metadata_outside_root` | `403` | Daemon | `gitdir`/`commondir` 超出允许 metadata root、worktree 双向回指失败、跨挂载或存在 alternates |
| `git_config_forbidden` | `403` | Daemon | 仓库或 worktree 配置含禁止键、超限、非常规文件或语法异常 |
| `invalid_git_metadata` | `422` | Daemon | `.git` worktree 指针或元数据文件损坏/格式非法 |
| `git_unavailable` | `503` | Daemon | 本机 `git` 不可用或无法启动 |
| `git_failed` | `422` | Daemon | `git` 返回非零退出码（stderr 已脱敏，不回传原文） |

## 备选方案

- **把 `FICLONE` 移到单独线程或用流式复制替代**。异步请求层已经可以独立返回超时。再拆一层线程仍需等待内核调用返回，且增加快照和并发槽的交接。流式复制增加读写量，其中单次文件系统调用也可能阻塞。因此保留同步 reflink 和阻塞任务内的资源回收。
- **仅靠 Git CLI 参数而不做配置预扫描**：V03 实机探针证明 `.git/config` 内的 `[include]` 与 `[filter.*]` 仍会在 `git diff`/`git status` 中执行任意外部命令；未采用。
- **使用 `git rev-parse --show-toplevel` 自动发现仓库**：会沿父目录向上发现工作区外的 `.git` 仓库并跟随符号链接，违反绑定边界；未采用。
- **直接依赖 `libgit2` 替代受限 `git` 子进程**：需要引入大型 C 传递依赖且与系统 Git worktree/extensions 行为存在差异，同时父 spec 明确规定受限 Git 进程环境与 argv 契约；未采用。
- **把 `allowed_git_metadata_roots` 并入 `allowed_directories`**：会顺带放开 `FileService` 对 Git 元数据目录的常规文件读取权限，违背最小权限原则；改为独立可选字段，仅授权只读 Git 元数据访问。

## 影响

- 无新增第三方 Rust crate 或 Cargo 依赖（复用工作区既有 `libc`、`sha2`、`serde`、`serde_json`、`tokio`）。
- 保持 `PROTOCOL_VERSION = 1` 与 Server `SCHEMA_VERSION = 6`：旧 Daemon 忽略未知 `git_request` 帧，Server 超时返回 `504 timeout` 且不触碰仓库或启动 Agent；新 Daemon 连接旧 Server（缺 `connection_generation`）时对 `git_request` 按 `generation_mismatch` fail-closed 拒绝。
- 同步更新 `packages/protocol/README.md`、`apps/server/README.md`、`apps/daemon/README.md`；S3-3b 与 S3-4a 直接消费本 ADR 冻结的 REST 路径、信封字段、错误码与完整 diff `digest` 语义。

### 专用工作树的提交审阅例外（#534）

[ADR-0042](0042-development-contract.md) 允许本人核对本次绑定的提交。仅在独立 HTTPS 试用、已独占绑定的专用 Linux 工作树、双方另行协商 `candidate_diff_v1` 时开放。普通会话、Bearer、文件和 Git 路由的权限及两种 scope 均不变。浏览器不能传路径、引用、版本或命令。Server 从本人本次尝试的原始绑定读取基线提交和树，以新请求核对同一配对、连接代次、根会话和当前任务，回复前重查。无法核对就拒绝，不回退。

Daemon 在同一私有快照内限定完整小写对象 ID，关闭对象替换，核实基线与当前 HEAD 的树和祖先关系。允许固定的 `rev-parse --verify`、`merge-base --is-ancestor` 和仅这两个提交之间的 `diff --numstat -z` 与文本差异。禁用重命名检测、外部差异、文本转换及颜色。改名分列删除和新增。再次从现场独立核实同一干净候选及清单。沿用既有受限进程、并发、时限和响应上限。最多 1,000 项，清单与补丁分别限 512 KiB。二进制标明省略，补丁超限或编码不可用时整段不展示。清单不完整、版本变化或失权时不返回部分结果。结果只代表读取时刻，不生成会话引用或授权后续动作。
