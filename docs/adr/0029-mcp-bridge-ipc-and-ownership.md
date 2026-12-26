# ADR-0029: Clowder-owned MCP Bridge 可执行、受认证本地 IPC 与 Mode A 生命周期所有权

- 状态：accepted
- 日期：2026-12-24

## 背景

S5 跨设备委派（`#73` / `#107`）需要让父会话中的 Agent 通过本地 MCP stdio 协议调用 Clowder 委派工具，同时严格满足以下约束：

1. 父会话与目标设备之间的身份、环境、系统账号和 WSS `connection_generation` 必须由 Daemon 宿主权威绑定，不能由子进程环境变量、工具参数或共享文件伪造；
2. 本地 IPC 不能退回未认证的明文 loopback TCP，也不应依赖同 UID 进程可读的 `0600` descriptor 文件或公开路径 UDS（易受同 UID 抢连、凭据窃取与中间目录 symlink TOCTOU 攻击）；
3. `apps/daemon` 复用单一发布二进制且不新增 Cargo 依赖；
4. OpenCode 原生适配器（`apps/daemon/src/adapter.rs` / `opencode.rs`）当前不提供父会话隔离（`#107` B2）或受控子进程归属回执与清理权（`#107` B7），因此 `#194` 必须先交付边界清晰、可验证的 Mode A（Daemon 直接拥有子进程）基座，而不虚报 Mode B 已完成。

## 决策

1. **单二进制内部子命令与双 crate 入口（D1）**：
   - 在现有 `clowder-daemon` 二进制中新增内部子命令 `mcp-bridge --ipc-fd 3 --bootstrap-fd 4`（CLI 严格固定校验 `ipc_fd == 3 && bootstrap_fd == 4`，非 `3`/`4` 参数退出码 `2` 且零回显），不新增独立二进制、crate 或 Cargo 依赖。
   - 核心实现统一归于 `apps/daemon/src/mcp_bridge.rs` 并由 `lib.rs` 导出，`cli.rs` / `main.rs` / `connection.rs` 通过库路径引用，不在 `main.rs` 重复声明模块。
   - `#194` 仅暴露 `McpBridgeHost`、`BridgeRequestHandler` 等稳定接缝，`connection.rs` 默认挂载 `FailClosedBridgeHandler`（空工具集）。

2. **仅 Linux `>= 5.3` 匿名 `socketpair` + 一次性 `pipe2` 与严格 fail-closed 策略（D2）**：
   - 本地 IPC 仅使用内核继承的匿名 `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC)`（固定 FD 3）与一次性匿名 `pipe2(O_CLOEXEC)` bootstrap 管道（固定 FD 4），运行期零 `.sock`、零 `.desc.json` 文件，capability 绝不进入 `argv`、`environ`、文件系统或日志。
   - 宿主握手强制顺序校验：`SCM_CREDENTIALS`（`uid/gid/pid`）+ `/proc/<pid>/exe` `(st_dev, st_ino)` + `/proc/<pid>/stat` `(ppid, starttime)` + 解析前词法/深度受限的 `Hello` + 常量时间 SHA-256 capability + 四项上下文绑定全等 + `AtomicU8` CAS 单次兑换。
   - **最低 Linux 内核与 syscall 失败策略**：最低支持 Linux `>= 5.3`（推荐 `>= 5.9`）。`pre_exec` 优先调用 `SYS_close_range(5, u32::MAX, 0)`；返回非 `ENOSYS` 错误（如 seccomp `EPERM`）立即 fail-closed 中止 spawn；仅当返回 `ENOSYS`（5.3–5.8）时走零堆分配、async-signal-safe 的 `/proc/self/fd` `getdents64` + `lseek(0)` rewind 全量关闭循环，任一步失败（含关闭 `dir_fd` 失败）立即 fail-closed，绝不静默回退依赖默认 `O_CLOEXEC`。
   - 子进程在初始化 Tokio runtime 前执行 `/proc/self/fd` 启动审计：验证仅存 `{0, 1, 2, 3, 4, scan_dir_fd}` 且 `3`/`4` 均存在；**无论审计结果成功或失败（含意外 FD、缺必需 FD、目录项解析失败、`getdents64` 失败），均无条件先 `close(scan_dir_fd)` 并执行 `fcntl(scan_dir_fd, F_GETFD) == EBADF` 复核，再返回错误（任一失败退出码 `1`）**，从而严格证明阶段 1 后仅留 `{0, 1, 2, 3, 4}`（`0..=4`）、阶段 2 读完关闭 `bootstrap_fd`（FD 4）后进 Tokio 前严格仅留 `{0, 1, 2, 3}`（`0..=3`）。
   - `pidfd_open` / `pidfd_send_signal` / `poll(pidfd)` 不可用或非 Linux 平台一律运行时 fail-closed，绝不静默回退到裸 `kill(pid, ...)` 或明文 loopback TCP。

3. **协议私有化、解析前非递归结构/重复键守卫、闭集枚举与反序列化后强制协议校验（D3）**：
   - 本地 IPC 协议（`BRIDGE_IPC_PROTOCOL_VERSION = 1`）完全私有于 `apps/daemon/src/mcp_bridge.rs`，不修改 `packages/protocol`。
   - 所有入站 IPC 帧与 stdio 行在 `serde_json::from_slice` 前强制通过零递归、固定栈（`MAX_SCANNER_STACK_DEPTH = 24`、`MAX_OPEN_KEY_SPANS = 1_024`）单遍词法扫描器 `validate_json_limits_before_parse`，按原始 JSON 字节数限字符串、校验 UTF-8/转义/代理对/有界数字（`<= 64 B`、指数 `<= 308`）、以解码 UTF-8 归一化（含 `\uXXXX` 如 `\u006f\u006b`）对全部协议字段及所有 JSON 对象一律拒绝重复键（`DuplicateKey`）、按解码键名切换 `InvokeTool.arguments` / `ToolResult.payload`（`32 KiB`/相对深度 `16`）子树限额；stdio 禁用 `read_line`，采用 `65_537 B` 有界增量读。
   - **闭集枚举 wire 类型与扫描/反序列化后强制协议校验**：`ToolResult.payload` 为必需字段（扫描器 `SubtreeRule.allow_null = true` 仅在解析前结构层兼容无序 JSON 键中的字面量 `null` 且仍拒绝数组/标量）；`ToolResult.error_code` 冻结为闭集枚举 `Option<BridgeToolErrorCode>`（空串/纯空白/未知值/错误大小写/非字符串在反序列化阶段确定性拒绝，同步冻结 `HelloAck.error_code`、`Revoked.reason`、`Close.reason` 闭集枚举）；反序列化后必须执行 `validate_ipc_response_invariants`（握手阶段走 `validate_hello_ack_invariants`，运行期拒绝 `HelloAck`）强制校验：**`ok == true` 必须 `payload` 为 JSON object 且 `error_code`/`error_message` 为 `None`**（严格拒绝 `{"ok": true, "payload": null}`、标量/数组或附带错误字段）；**仅当 `ok == false` 才允许 `payload == null`**，且必须同时携带有效非空 `Option<BridgeToolErrorCode>::Some` 与非空非纯空白 `error_message`（`<= 256 B`），任何违规均判定 `ProtocolViolation` 立即 fail-closed 断开退出。

4. **Mode A 生命周期、非阻塞 `Drop`/reaper 与确认退出防误杀清扫（D1/D4/D5）**：
   - `#194` 仅交付 **Mode A（Daemon 直接拥有子进程）**；Mode B（OpenCode `McpInjection` 外部启动）与 `#107` B2/B7 归属 adapter owner 另票处理。
   - 每个 `McpBridgeHost` 持有常驻 OS 线程 `bridge-spawner-reaper`，统一承担 `fork/exec`（保持 `PR_SET_PDEATHSIG(SIGTERM)` 线程语义，配合 `getppid()` 竞态检查与 `setpgid(0, 0)`）与异步收尸。
   - `Drop` 严格 O(1) 非阻塞（关 FD → `SIGKILL(-pgid/pid)` → 至多 1 次 `waitpid(WNOHANG)`，不在 `Drop` 中同步重试 `EINTR`），未确认退出即移交携带稳定固定 `Arc<PinnedRuntimeDir>` 句柄的 `ReapTicket` 至 reaper，永不阻塞 Tokio worker。
   - **账本与清扫不变量**：运行期目录全程经 `PinnedRuntimeDir` 操作；活跃实例同时对 `inst_dirfd` 与固定 `instance.lock` FD 持 `flock(LOCK_EX)`，`owner.json` 与 `b*.pid.json` 原子创建并绑定 `(st_dev, st_ino)`；清扫校验双锁、inode、`boot_id`、`starttime`、`exe` inode、6 段 `cmdline` 与 `live_ppid` 非活 Daemon；仅在 `waitpid == pid` / `poll(pidfd, POLLIN)` 确认目标进程已退出后才允许 `safe_unlinkat` 删除 `b*.pid.json`，未确认退出（如 `D`-state 超时残留）时记入 `residual_pids` 并保留 `b*.pid.json`、`owner.json`、`instance.lock` 与目录供下次启动清扫。
   - **#204 残量交接补充（保留上述 `Drop` 有界契约）**：残量交接在共享账本争用时使用固定容量原子回退槽表。单次记录最多八轮探测与复核，另有固定上限的收尾和确认。第八轮重复回收中，低槽复核读到零或高槽清除 CAS 发现槽已空时，收尾可在同键复核后对该槽尝试一次接纳 CAS。两次收尾同键复核都从高槽读到低槽，因此能沿低槽胜出的副本转移找到持续保留的键。并发排空可能先取走依赖链上的同键副本，此时该副本由排空交付，收尾仍按当时的槽表执行有界接纳或退让。单次记录最多执行 `38C + 48` 次单字原子操作（`C` 为槽数）。峰值采样至多尝试 `C` 次强 CAS，保证峰值至少达到样本值与槽数的较小者。竞争更新可使样本超出槽数的部分未被记录。记录过程不等待其他写者或排空者。只有经验证的不同键满载才计入饱和事件。持续竞争耗尽固定尝试预算，或无法安全复用记录标识时，显式记录相应退让事件并保守保留 `ReaperHandoffFailed` 残量。记录标识的安全复用以 64 位序号未回绕为前提。回退表不覆盖已有不同键，不引入运行期堆分配、阻塞锁或 I/O。

## 备选方案

1. **独立 `clowder-mcp-bridge` 二进制或新 crate**：增加打包、分发、版本漂移与 `/proc/<pid>/exe` 校验复杂度，未选。
2. **Loopback TCP 或文件系统 UDS + `0600` descriptor 文件 + 环境变量传参**：存在同 UID 抢连/窃取凭据、环境变量泄漏与路径 TOCTOU 风险，未选。
3. **在 `#194` 同时修改 `adapter.rs`/`opencode.rs` 强推 Mode B**：越出本票边界且无法独立解决 `#107` B2/B7，易导致虚假安全承诺，未选。
4. **`Drop` 中同步阻塞 `waitpid(..., 0)` 或 `close_range` 失败回退 `O_CLOEXEC`**：前者阻塞 Tokio worker 且遇 `D`-state 死等，后者无法证明关闭继承的非 `CLOEXEC` FD，均未选。

## 影响

- **正面收益**：为 `#107` 提供安全、最小权限、可证明 FD 隔离且零新增依赖的 Clowder-owned MCP bridge 与 Mode A IPC 基座。
- **诚实安全边界（必须同步记录于 `apps/daemon/README.md`）**：
  1. **同 UID 隔离前提**：依赖 Linux 默认 Yama `kernel.yama.ptrace_scope >= 1`；不防御 `ptrace_scope == 0`、`CAP_SYS_PTRACE`、祖先进程或同 UID 篡改 `clowder-daemon` 可执行文件本身。`/proc/<pid>/exe` inode 校验为路径/二进制身份校验而非代码签名。
  2. **同 UID 账本篡改限制**：崩溃恢复账本文件归属同 UID 且无跨 UID MAC，不声称防恶意同 UID 删除/损坏账本或直接 `kill(2)`；双锁 + inode + 6 段 `cmdline` + `live_ppid` 仅阻断锁替换与伪造账本诱导误杀活跃 Daemon/bridge。
  3. **秘密内存驻留**：`write_volatile` + `compiler_fence(SeqCst)` 仅尽力缩短已知明文缓冲驻留时间，不承诺清除 allocator/JSON 解析产生的所有堆副本。
  4. **`D`-state 与跨平台边界**：不承诺对内核不可中断睡眠（`D`-state）进程绝对即时回收（超时记入 `residual_pids` 并保留账本）；非 Linux 与 Linux `< 5.3` 运行时 fail-closed；Mode B / OpenCode 注入仍需随 `#107` B2/B7 另票完成。
