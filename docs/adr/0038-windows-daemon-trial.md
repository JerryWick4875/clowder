# ADR-0038: 分步验证 Windows 普通账号下的原生 Daemon

- 状态：proposed（仅下述隔离试用范围已确认）
- 日期：2026-12-28

## 背景

**仅限获准的隔离试用。** 原生构建、离线自检、配对与重连已分步核验。配对和状态保护按下文 v0.7 的授权实施。v0.8 先用受控协议端核验 Linux Server 的目录绑定，再独立验证工具进程与真实直聊。

目标限定为 Windows 11 x64、本地普通账号、前台 Daemon、一个 OpenCode 实例。按 [ADR-0003](0003-server-and-daemons.md) 和 [ADR-0009](0009-https-websocket.md)，Server 仍在 Linux，Daemon 主动通过 HTTPS/WSS 接入。WSL、Windows 上的 ADB 连接点和 Linux 测试都不能证明原生支持。

### 交叉检查

在 Linux x86_64、提交 `1664297bcb64a67567e65876713a2d27614e3212`、rustc 1.100.1、Cargo 1.100.1 上，从仓库根目录用临时 Rust 工具链副本和独立的 `CARGO_TARGET_DIR` 检查。只向临时 `RUSTUP_HOME` 添加官方目标。复查时先确认 `RUSTUP_HOME` 指向临时副本，`CARGO_TARGET_DIR` 指向空目录。

```bash
test -n "$RUSTUP_HOME" && test -n "$CARGO_TARGET_DIR" || exit 1
rustup target add x86_64-pc-windows-msvc
cargo tree --locked -p clowder-daemon --target x86_64-pc-windows-msvc -e normal,build
cargo check --locked -p clowder-protocol --target x86_64-pc-windows-msvc
cargo check --locked -p clowder-daemon --target x86_64-pc-windows-msvc
```

目标安装、依赖树和协议包检查各退出 0。Daemon 退出 101。`ring 0.17.14` 和 `libsqlite3-sys 0.41.0` 的构建脚本均提示 GNU 编译器不适用，`cc-rs` 找不到 `lib.exe`。检查停在依赖，尚未检查完整 Daemon、链接或运行。[Rust 的 MSVC 目标说明](https://doc.rust-lang.org/rustc/platform-support/windows-msvc.html)未承诺支持从非 Windows 主机交叉构建。

再分别取两个原函数，排除上述 C 工具链的影响。以下是临时检查，只编译元数据或在 Linux 上执行纯路径判断。

```bash
for t in x86_64-unknown-linux-gnu x86_64-pc-windows-msvc; do
  cargo check --locked -p libc --target "$t"
  lib=$(find "$CARGO_TARGET_DIR/$t/debug" -name 'liblibc-*.rmeta' -print -quit)
  sed -n '/^fn child_exited(/,/^}/p' apps/daemon/src/adapter.rs |
    rustc --crate-type lib --edition 2024 --emit metadata --target "$t" \
      --extern libc="$lib" --out-dir "$CARGO_TARGET_DIR/$t" -
done

{ sed -n '/^pub(crate) fn valid_canonical_directory(/,/^}/p' apps/server/src/server.rs
  cat <<'RS'
#[test] fn linux() { assert!(valid_canonical_directory("/sandbox")); }
#[test] fn drive() { assert!(!valid_canonical_directory(r"C:\sandbox")); }
#[test] fn verbatim() { assert!(!valid_canonical_directory(r"\\?\C:\sandbox")); }
RS
} | rustc --test --edition 2024 -o "$CARGO_TARGET_DIR/paths" -
"$CARGO_TARGET_DIR/paths"
```

- `libc 0.2.191` 两个目标均退出 0。`child_exited` 在 Linux 退出 0，在 Windows 目标退出 1，6 个 `E0425` 分别对应 `siginfo_t`、`waitid`、`P_PID`、`WEXITED`、`WNOWAIT`、`WNOHANG`。
- 路径检查编译与运行各退出 0，3 项通过。Linux Server 接受 `/sandbox`，拒绝普通盘符和扩展长度形式。这会影响目标检查和直聊提交，不能仅修改 Daemon。

## 决策

### 平台能力表

下表记录 [1664297](https://github.com/JerryWick4875/clowder/tree/1664297bcb64a67567e65876713a2d27614e3212) 的初次评估。后续已分离 Unix 运行时，两个 Windows 目标通过交叉检查，当前限制见 [Daemon 的 Windows 交叉构建说明](../../apps/daemon/README.md#windows-交叉构建的范围)。原生运行结果见各阶段验收。

表中“拒绝”是建议保留的边界，其余未验证项也默认拒绝。`FAIL` 指已复现的问题，`BLOCKED` 指缺少验证条件。下表注明源码所处的限制，运行结果只以上述检查为准。

| 能力 | 初次评估 | 证据和缺口 |
|---|---|---|
| 目标依赖与构建 | 协议包 PASS，Daemon 交叉检查 FAIL，原生构建 BLOCKED | [依赖](../../apps/daemon/Cargo.toml)含 rustls 的 ring 和 rusqlite 的 bundled SQLite。上面的两个构建脚本都需要目标 C 工具链。 |
| 进程归属与清理 | 核心函数编译 FAIL，运行 BLOCKED | [adapter.rs](../../apps/daemon/src/adapter.rs) 无条件编译 `child_exited`，`configure_isolated_process_group` 在非 Unix 返回 false。[connection.rs](../../apps/daemon/src/connection.rs) 的非 Unix 退出信号只等待 Ctrl+C。 |
| 账号与自检 | BLOCKED | [targets.rs](https://github.com/JerryWick4875/clowder/blob/1664297bcb64a67567e65876713a2d27614e3212/apps/daemon/src/targets.rs) 的 `current_system_account` 在非 Unix 返回错误，`checked_instances` 会先拒绝。[readable](../../packages/offline/src/lib.rs) 在非 Linux 恒为 false。另有一项不足，`executable_present` 的非 Unix 分支仅确认普通文件，无法证明能启动。 |
| 配对与本地状态 | BLOCKED | [pairing.rs](../../apps/daemon/src/pairing.rs) 认领时采用传入的账号名。[state.rs](../../apps/daemon/src/state.rs) 默认查 XDG/HOME，先写临时 JSON 再用硬链接防覆盖发布，属主和权限位检查限 Unix。[chat.rs](../../apps/daemon/src/chat.rs) 的 `chat.sqlite` 权限位同样仅在 Unix 检查，连接前就会打开。 |
| 工作目录与跨端绑定 | Linux 校验 Windows 样例 FAIL，真机 BLOCKED | `normalized_absolute_path` 不接收 [Windows 路径前缀](https://doc.rust-lang.org/std/path/enum.Prefix.html)。`validate_allowed_directory` 规范化后按根目录匹配，[Windows 规范化结果](https://doc.rust-lang.org/std/fs/fn.canonicalize.html)可能带扩展前缀。[Server](../../apps/server/src/server.rs) 用宿主的 `Path::is_absolute` 检查返回值，目标探测可能报 `target_mismatch`。 |
| 一个 OpenCode 实例 | BLOCKED | [opencode.rs](../../apps/daemon/src/opencode.rs) 的 `launch` 使用 HOME/XDG 隔离，`random_token` 直接读 `/dev/urandom`，非 Unix 快照权限设置为空操作。需核实 Windows 安装包、随机源、配置隔离和实际模型。 |
| 远程文件、Git、冷备、MCP bridge | 拒绝 | [文件](../../apps/daemon/src/files.rs)和 [Git](../../apps/daemon/src/git.rs) 保留非 Linux 的 `unsupported_platform` 分支，冷备 [open](../../packages/offline/src/lib.rs) 拒绝，[bridge](../../apps/daemon/src/mcp_bridge.rs) 有非 Linux 限制。均未在 Windows 运行。 |
| 测试环境 | BLOCKED | [CI](../../.github/workflows/ci.yml) 使用 Ubuntu。[自检测试](../../apps/daemon/tests/cli.rs) 限 Linux，[配对测试](../../apps/daemon/tests/pairing_cli.rs) 直接依赖 Unix 权限和 shell，[真实工具测试](../../apps/daemon/tests/opencode_real.rs) 默认忽略。本次没有获准的独立 Windows 环境。 |

### 已确认的离线核验范围

[#453 v0.6](https://github.com/JerryWick4875/clowder/issues/453) 限于获准的 Windows 11 26H2 x64（构建 26300.10251）、专用普通本机账号与本地合成目录。允许准备必要的官方原生构建工具，不重启、不改动既有账号和服务，验收后清理临时账号与目录。

[#499](https://github.com/JerryWick4875/clowder/issues/499) 仅核验一个 OpenCode 实例。由操作者另行指定合成目录，实例配置不能扩大范围。以进程 TokenUser 与本机账号记录的 SID 相符为准，拒绝提权、模拟和无法确认的身份。按固定本地 NTFS 卷逐段打开并保留句柄，拒绝重解析、越界与替换。用实际打开权限检查目录与程序，用不可执行的映像节检查原生程序格式。结果仅说明本次检查，不授权以后按路径启动，不证明依赖、模型或在线能力可用。

### 已确认的直聊目录契约

[#453 v0.8](https://github.com/JerryWick4875/clowder/issues/453) 允许在隔离试用中先验证 Linux Server。沿用 [ADR-0015](0015-target-selection.md) 的连接代次和 [ADR-0016](0016-web-direct-chat.md) 的会话绑定，协议版本仍为 1。

- 配对凭据认证通过后，Server 只在当前环境的当前 WSS 连接上识别 `windows_direct_chat` 能力。未声明时沿用 Linux 校验。只有一个 OpenCode 实例可用于本次 Windows 直聊，其他能力声明不扩权。
- 目录遵循离线核验的本地盘符写法。请求、回显和规范目录逐字节相等，Server 不做大小写折叠、路径转换或本机解析。Daemon 须独立核对卷、目录句柄和实际执行账号。Server 只对成功的 Windows 目标检查返回 `target.windows_direct_chat: true`。旧 Web 仍拒绝盘符目录。
- 每条连接只保留最近一次目标探测的确认结果，按请求标识防止迟到响应恢复旧结果。首发、续聊与不确定重试都核对当前代次、实例及确认目录。换代后须重新声明、列出实例并校验目录。该绑定不落库，断开即清除。Bot、委派、文件、Git 不获得 Windows 目录能力。回退时停用该声明，保留历史只读。

### 已确认的配对与重连范围

[#453 v0.7](https://github.com/JerryWick4875/clowder/issues/453) 限定在原测试机的专用本机普通账号与合成目录内，连接隔离 Linux Server。沿用 [ADR-0013](0013-pairing-and-environment-identity.md) 的 HTTPS 邀请、Web 核对与 WSS 身份验证。只用显式 CA，不改系统信任。以下第 1、2 项适用于本阶段。单个 OpenCode 直聊另在配对验收后按 #457 实施。

- Windows x64 的 `pair` 和 `connect` 须显式给出本地状态目录，不接受账号覆盖。复用离线核验的本机账号和固定 NTFS 路径检查，持有逐段打开的目录句柄，拒绝可能被其他普通账号替换的路径。目录由测试者预建，只接受本人所有、仅本人和系统或管理员有权访问的状态目录和身份文件。不修改原有权限。
- 认领前确认当前用户 DPAPI 可用，检查目标不存在，独占创建同目录临时文件。用本机账号 SID 绑定 DPAPI，临时文件只写密文，以不替换目标的重命名发布 `identity.dpapi`。签发后未能确认保存时提示在 Web 撤销再重新配对。重连时重新核验账号、路径、文件和服务器绑定。
- 前台连接仅报告在线状态，不宣告工具能力、不启动工具、不打开聊天库。Ctrl+C 结束进程，身份保留。退出试用时在 Web 撤销身份并清理合成目录，旧版 Windows Daemon 不读写此文件。此阶段不修改 Unix 存储、Server 或协议。

### 已确认的单实例试用范围

[#453 v0.8](https://github.com/JerryWick4875/clowder/issues/453) 将跨端目录绑定、前台进程管理与真实直聊分开验收。[#520](https://github.com/JerryWick4875/clowder/issues/520) 只实现进程管理。Windows x64 的 `connect` 同时指定 `--inspect-root` 与 `--opencode-instance` 才在首次通过中心身份验证后启动一个本机实例。默认连接与离线检查仍不发布能力或处理聊天请求。该进程属于此次前台运行，短暂断线不换进程。没有另起探测进程。

- 复用单实例离线声明和 NTFS 逐段检查，固定独立的工作目录、实例根目录与程序，核对官方 `@opencode/cli-windows-x64` 2.5.1 的文件摘要。每次在实例根目录下独占创建新的私有目录，隔离用户目录、配置、数据、缓存和临时文件。只允许受控环境中的一对 LiteLLM 设置，地址仅限显式端口的 IPv4 回环。
- 使用下文第 4 项的 Job 创建进程。通过系统 TCP 表核对本次进程的回环监听与已建立连接，再在同一连接上认证并核对 `/api/info` 的进程号、版本、服务地址与临时路径。不会向其他监听者发送密码。启动失败、进程异常、退出和撤销均清理本次 Job。

### 已确认的前台文字直聊范围

[#457](https://github.com/JerryWick4875/clowder/issues/457) 沿用 v0.8 的受控实例和目录契约。未配置模型时保持 #520 的本机启动行为。启动后只在已提供受控 LiteLLM 回环设置、有可用模型且聊天库可用时切换到新的已认证 WSS 连接，单独声明 `windows_direct_chat`。沿用 [ADR-0024](0024-daemon-adapter-seam-and-process-lifecycle.md) 的适配器接口，探测和执行均使用前台进程持有的同一实例。每次连接重新核验身份，清空上一代能力。

- 对模型目录、会话、事件流和消息请求，均在核对 Job、监听端口和 TCP 连接归属后通过该连接认证，无代理、重定向或自动重发。只采用该工作目录实时列出的已启用 LiteLLM 模型和匹配的变体。冷启动只在成功响应尚无可用模型时有界等待。
- 沿用 [ADR-0014](0014-opencode-native-adapter.md) 的原生会话与轮次隔离。探测、首发、续聊复核本机账号、卷与文件标识及唯一目录。创建会话时通过 OpenCode 2.5.1 原生权限规则拒绝全部工具动作，创建后和每次发送前核对会话标识、目录、模型、变体和规则。只接受本次进程创建的原生会话。先接通 SSE，再发送一次文字消息，按会话和收件箱标识确认本轮。未确认的上游历史不作为成功证据。
- 沿用 [ADR-0016](0016-web-direct-chat.md)、[ADR-0019](0019-daemon-disconnect-buffer.md) 和 [ADR-0020](0020-server-recovery-reconnect-sync.md) 的 SQLite 请求去重、事件缓冲、断线同步和确认清理。在状态目录的私有 `chat` 子目录内独占使用现有结构的 `chat.sqlite`。核对 NTFS 所有者、继承权限与路径，拒绝重解析、硬链接及已有旁文件。聊天数据依靠 NTFS 权限保护，只有配对身份另用 DPAPI 加密。重新启动后仅同步已保存的结果，不重建旧上下文。浏览器可从 Server 找回历史。

### 保护措施

1. **先核实执行账号。** 通过进程访问令牌的 [TokenUser](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-token_user) 取得用户 SID，限定本机普通账号。用系统解析的账号名供 Web 核对，本地绑定 SID，不能凭 `--account`、环境变量或实例配置确定身份。配对、重连和启动工具前复核，按 [ADR-0015](0015-target-selection.md) 校验 Server 预期账号、配对账号与实际执行账号。拒绝提权、身份不明或不一致的操作。
2. **先保护状态，再认领邀请。** 在本机私有 NTFS 目录核对所有者、祖先目录是否可被替换以及有效 [DACL](https://learn.microsoft.com/en-us/windows/win32/secauthz/dacls-and-aces)，拒绝其他普通账号可读、可写或可替换的目录、文件和旁文件。新文件从创建起就受限，不修改既有权限。建议用[当前用户范围的 DPAPI](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata) 保护身份内容，禁用机器范围，临时文件也只写密文，保留原子发布且不覆盖。聊天库、日志文件和工具配置也须限制访问。若 Server 已签发而本机保存失败，停止接入，提示用户撤销该身份后重新配对。此方案不能隔离同账号恶意进程，首轮只用专用测试账号。
3. **只允许预先指定的本地合成目录。** 核对盘符、卷与文件标识，逐段拒绝[重解析点](https://learn.microsoft.com/en-us/windows/win32/fileio/reparse-points)（含目录联接）、网络共享、设备路径、相对路径和越界访问。固定目录句柄，工具启动前核对仍指向同一目录，无法排除检查后替换就拒绝。目录选择不能限制工具随后能访问的全部资源。Linux Server 按上述 v0.8 契约核对目录。禁止伪造 Unix 路径或放宽所有平台的校验。
4. **只管理自己启动的进程。** 建议创建子进程时以 [PROC_THREAD_ATTRIBUTE_JOB_LIST](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute) 加入专有的 [Job Object](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)，禁止脱离与继承 Job 句柄，设置 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，异常退出时由最后一个句柄关闭触发清理。无法加入 Job 或不能确保子孙进程受控时拒绝启动。按 [ADR-0024](0024-daemon-adapter-seam-and-process-lifecycle.md) 分开探测进程和执行进程，短暂断线仅清探测进程并清空旧代次能力。退出、撤销或致命错误时先有界停止，再终止所属 Job 并核实无残留。超时或仍有残留报失败，禁止按进程名或裸 PID 清扫。
5. **逐项确认工具能力。** 以 [ADR-0014](0014-opencode-native-adapter.md) 的 OpenCode 2.5.1 为首个待核实版本。仅启动已核对的原生可执行文件，使用绝对路径、明确参数和最少环境，禁止 shell 包装和接管已有服务。用系统安全随机源生成临时认证信息，仅监听本机回环地址。核实配置和缓存都落在独立目录，并实测原生接口、模型与会话归属。仅发布本代次已验证能力，失败时报告安全的错误类别，不回显原始输出、邀请或凭据。

沿用 [ADR-0022](0022-safe-workspace-file-access.md)、[ADR-0023](0023-safe-readonly-git-access.md) 和 [ADR-0029](0029-mcp-bridge-ipc-and-ownership.md) 的限制。首轮同时关闭其他适配器、委派、工具注入和未验证的交互能力。不涵盖 Windows Server、服务安装、签名发布、ADB 控制或既有桌面配置变更。

## 备选方案

- 直接从 Linux 交叉构建发布。即便链接成功，也测不到普通账号权限、工具发现和异常退出后的子进程。
- 用共享明文状态目录、复用已有 OpenCode 服务或依赖进程名清理。无法保证账号隔离和进程归属，可能影响用户原有程序。

## 影响

[#498](https://github.com/JerryWick4875/clowder/issues/498) 已隔离构建依赖。[#455](https://github.com/JerryWick4875/clowder/issues/455) 已完成原生前台自检。[#456](https://github.com/JerryWick4875/clowder/issues/456) 已验证配对和重连。跨端目录绑定按 #519 验证。

三步仅限上述授权环境。每步留存提交、系统构建号、工具版本、命令、退出码和脱敏结果，前一步未通过就不进入下一步。

1. **原生构建和离线自检。** 使用预装 MSVC x64 C++ 工具和 Windows SDK 的环境，以普通账号运行 `cargo build --locked -p clowder-daemon --target x86_64-pc-windows-msvc`。单独验证前台版本、平台、有效及缺失实例、账号不符、不可用目录和拒绝项。自检不配对、不联网、不启动工具、不改服务，退出无残留。与 Linux 自检对照。
2. **配对和重连。** 独立验证另一个普通账号、宽权限、目录替换、并发写入、解密失败都不能取得或覆盖身份。依 [ADR-0013](0013-pairing-and-environment-identity.md) 用显式 CA 和主机名验证 HTTPS/WSS，从标准输入读取一次性邀请，Web 人工核对批准，重启后核对同一运行环境标识。验证错误证书、拒绝、过期、重放和撤销均不得接单，撤销后不能重连。此步不开放工具。
3. **单实例直聊。** 先确认跨平台目录契约，通过含中文和空格的本地目录、目录联接、越界和替换测试。独立验证启动失败、短暂断线、Ctrl+C、窗口关闭、撤销、异常退出与子孙进程清理，以无关测试进程存活为对照。再用获准的模型在 Web 明确选择实例，核对真实回复、续聊和关闭首个浏览器后的第二端历史。复查未开放文件或 Git，身份与工具配置无泄漏，退出无残留。
