# ADR-0024: Daemon 适配器接缝、进程生命周期与按代次隔离的能力缓存

- 状态：accepted
- 日期：2026-12-20
- 相关：[ADR-0005](0005-agent-adapters.md)、[ADR-0014](0014-opencode-native-adapter.md)、[ADR-0015](0015-target-selection.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0018](0018-stop-status.md)、[ADR-0020](0020-server-recovery-reconnect-sync.md)

## 背景

此前 `apps/daemon` 的 `TargetRegistry` 与 `ChatService` 直接实例化并持有 `OpenCodeAdapter`，同时在聊天服务中硬编码了 OpenCode 专属的实例根目录派生、`adapter_key` 复用策略、`inbox_id` 语义以及平面化的能力缓存。这导致三个问题：

1. 无法在不复制会话状态机或绕过安全边界的前提下接入 Codex App Server、ACP（如 Hermes）或测试用 fake 适配器；
2. 进程池化策略与非 OpenCode 的 stdio 子进程有界清理缺少统一承载，存在子进程泄漏或重连误杀活跃轮次的风险；
3. 实例/会话能力缺少按连接代次（`connection_generation`）隔离与自动清空机制，也缺少 `config_options`、history replay、permission reject message、steer、tool injection 等显式能力位。

#81（S6-1a）在**不改动 `packages/protocol`、`apps/server`、`apps/web` 与本地 SQLite v3 结构**的前提下，于 Daemon 内建立统一的 Adapter seam、工厂注册点、能力矩阵与有界进程生命周期。

## 决策

### 1. 统一 Adapter Seam 与 Factory 注册（`apps/daemon/src/adapter.rs`）

- 新增工具无关契约：`AdapterRegistry`、`AdapterFactory`、`AgentAdapter`、`AdapterTurn`。`TargetRegistry` 与 `ChatService` 只通过 `Arc<AdapterRegistry>` 解析工厂并持有 `Arc<dyn AgentAdapter>` / `Box<dyn AdapterTurn>`，不再直接依赖 `OpenCodeAdapter` 或 `InstanceConfig`。
- OpenCode v2 迁移至该接缝：`OpenCodeAdapter` 实现 `AgentAdapter`，`ActiveTurn` 实现 `AdapterTurn`，新增 `OpenCodeAdapterFactory` 承载工具标识/标签、目录校验、隔离 XDG 根目录与 FNV-1a 模型标签派生以及 `LongLivedShared` 键策略。`AdapterRegistry::with_default_opencode()` 作为默认生产注册表；既有 `OpenCodeAdapter` 公开 API 保持兼容。
- 预留工具无关槽位：`AdapterLaunchOptions`、`SessionCreateRequest`、`SessionAdoptRequest` 与 `TurnRequest` 携带不透明 `McpInjection`（`Debug` 自动脱敏 `opaque_payload`）、逐轮 `model`/`effort` 与 `config_options`（`Vec<ConfigOptionOverride>`），不引入 OpenCode 专属参数，不修改现有 `ChatSubmit` 线缆协议或 `chat.sqlite` v3 schema。

### 2. 进程生命周期下沉与有界 Stdio 清理

- 进程复用策略由各工具的 `AdapterFactory::process_policy()` 声明为 `ProcessLifecyclePolicy`：`LongLivedShared`（按工厂缓存键共享常驻进程）、`PerSession`（每会话独立进程，续聊复用、终态关机回收）或 `PerTurn`（单轮独立进程，该轮结束后立即有界关闭）。
- 严格保持 `TargetRegistry` 与 `ChatService` 的生命周期边界：`TargetRegistry` 归属单次 WSS 连接，断线/重连时仅调用 `TargetRegistry::shutdown()` 清理探测用子进程；`ChatService` 跨重连常驻，绝不因瞬态重连中止活跃轮次或杀掉执行子进程，仅在致命退出/撤销/信号时调用 `ChatService::shutdown()` 依次中止任务并对所有缓存适配器执行异步有界 `shutdown()`。
- 新增 `BoundedStdioProcess` 服务非 OpenCode stdio 子进程（以及与 OpenCode 共享的进程组清理原语）：
  - Unix 启动时通过 `pre_exec` 调用 `setpgid(0, 0)` 建立独立进程组；
  - `stderr` 由固定 4 KiB 缓冲后台线程持续排空并丢弃，绝不进入错误、日志或公共事件；
  - `BoundedStdioProcess` 始终独占 `stdin`，调用方不能取走该句柄，只能通过受控的 `write_stdin` 与 `close_stdin` 使用它。`shutdown()` 在阻塞线程池按严格顺序执行：**先关闭 `stdin`（EOF）等待 `eof_grace` → 向整个进程组发送 `SIGTERM` 等待 `term_grace` → 超时向整个进程组发送 `SIGKILL` 并 `wait` 回收**，因此 EOF 顺序在所有调用路径成立，防止忽略 `SIGTERM` 的进程或孙进程泄漏；
  - 取消或直接 `Drop` 时立即关闭管道、强杀整个进程组并回收，不阻塞 Tokio worker。

### 3. 不透明 `NativeTurnHandle` 与恢复守卫

- 新增 `NativeTurnHandle`（`Debug` 输出恒为 `<redacted>`），将 `ChatService` 对 `inbox_id` 的实现语义收口为不透明原生轮次句柄：OpenCode 填入 `inbox_id`，Codex/ACP 可填入各自的原生 turn/request 句柄。
- 本地继续复用既有 `chat.sqlite` v3 的 `chat_requests.inbox_id` 列，不引入 schema 迁移；句柄与原生会话 ID 严禁进入任何公共线缆帧或日志。
- `ChatService` 在 `open_turn` 成功后将 `(Arc<dyn AgentAdapter>, NativeTurnHandle)` 一起发布给停止路径，确保 `chat_stop` 通过 `AgentAdapter::interrupt(native_session_id, &turn_handle)` 将精确句柄送达适配器，且仍遵循 ACK 不等于终态的单调规则。
- 历史快照恢复只有在当前代次的实例与会话能力明确支持 `supports_history_replay`，且 `adopt_session` 返回会话能力确认后，才通过 `AgentAdapter::recover_turn(native_session_id, &turn_handle)` 执行。当前代次没有实例能力缓存时，恢复先通过活体 `probe_directory` 探测并只在返回确认能力时写入当前代次。能力未知、未确认或适配器不支持历史回放（`AdapterError::Unsupported`）时一律 fail-closed 进入 `NeedsVerification`，绝不伪造成功或重放错绑定的历史。

### 4. 显式能力矩阵与按代次清空缓存

- 新增 `AdapterCapabilities`，明确声明并默认全闭（`false` / 空）：`interactions`、`supports_interrupt`、`supports_permission_reject_message`、`supports_history_replay`、`supports_steer`（Codex PD02 为 `false`；本阶段不实现外部 steer 协议）、`supports_tool_injection`、`supports_config_options` 与 `config_options`。
- 新增 `CapabilitiesCache`，按 `(connection_generation, instance_id)` 与 `(connection_generation, instance_id, session_id)` 存储能力；会话级能力只能在实例能力已确认后保守收窄（`restrict_with`），不能放宽未启用的布尔位。会话已确认的空 `config_options` 列表保持为空，不继承实例列表。
- 每次连接建立切换新代次（`attach_outbound*`）或当前活跃连接断开（`detach_outbound`）立即清空旧代次全部实例与会话能力；迟到的旧代次断开或并发探测写入均被忽略，未探测、探测失败或无法确认一律清空并 fail-closed。
- 当缓存没有明确声明 `supports_permission_reject_message == true` 时，携带拒绝理由的权限拒绝在写入本地 claim 与调用上游前即 fail-closed 返回 `InteractionOutcome::Unsupported`，不创建 claim，因此不会产生 claim 冲突，调用方可无附言重试。

## 备选方案

- **在 S6-1a 同步修改 `packages/protocol` 与 `apps/server` 传递新能力 DTO 与 `config_options`**：会与 S6-1b 的共享契约 owner 冲突并扩大评审与兼容面；保持本票只改 Daemon，协议与 Server 投影由 S6-1b 独占收口。
- **引入 `async-trait` 或提前开启 `tokio/process` feature**：违反最小依赖原则且 `tokio/process` 归属 S6-1b；使用 `Pin<Box<dyn Future + Send>>`（`AdapterFuture`）与 `std::process` + `setpgid` + `spawn_blocking` 在零新增依赖下达成对象安全与有界清理。
- **沿用平面 `HashMap<instance_id, Capabilities>` 跨重连复用能力缓存**：重连后若工具升级、账号失效或连接代次变更，会残留陈旧能力；改为按 `connection_generation` 隔离并在切换/断连时自动清空。

## 影响

- `apps/daemon/src/{adapter.rs,opencode.rs,targets.rs,chat.rs,connection.rs,lib.rs}` 完成解耦，新增 `apps/daemon/tests/adapter_seam.rs` 覆盖 fake seam、`opaque_handle_reaches_interrupt`、`per_turn_model_effort_config_options_survive_chat_service`、`approval_question_round_trip_through_chat_service`、`stdio_process_shutdown_is_bounded`、进程策略/关机清理、按代次清空能力与恢复 `NeedsVerification`。
- 同步更新 `apps/daemon/README.md` 与 `GLOSSARY.md` 收口 Adapter seam 与 Daemon 术语。
- S6-1b 在本接缝之上补齐公共能力 DTO、受控 `InstanceDef` 启动边界（修订 ADR-0014）、Server 投影与 V04 探针；S6-2 / S6-3 只需在各自私有模块实现 `AdapterFactory` / `AgentAdapter` / `AdapterTurn`。
