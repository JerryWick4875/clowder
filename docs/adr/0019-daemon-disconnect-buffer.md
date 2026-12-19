# ADR-0019: Daemon 断线保活与本地有界事件缓冲

- 状态：proposed
- 日期：2026-12-19
- 相关：[ADR-0004](0004-sqlite.md)、[ADR-0014](0014-opencode-native-adapter.md)、[ADR-0016](0016-web-direct-chat.md)、[ADR-0017](0017-interaction-approval.md)、[ADR-0018](0018-stop-status.md)、[ADR-0020](0020-server-recovery-reconnect-sync.md)

## 背景

#14 的 Daemon 聊天服务与单次 WSS 连接同寿命。连接断开虽不会主动发送中断，但连接任务退出会释放 `ActiveTurn` 和适配器，已授权执行无法继续，产生的事件也没有本地待回传记录。#38 需要落实 #7 AC08 的 Daemon 侧部分，同时保持 ADR-0014 的单会话互斥、权限不自动批准和安全错误边界，以及 ADR-0016 的非 WAL、严格 schema、无迁移和 `0600` 约束。跨进程补发协议、Server 去重和 Web 待核对提示分别属于 #39、#40，不在本决定内。

## 决策

### 执行与连接生命周期

- `ChatService` 由 `run_connect` 创建一次并跨 WSS 重连复用。submit、interaction、stop 与真正的 `run_turn` 都由服务级任务表托管；瞬态断线只卸载通道，不中止 pending→accepted 收敛或已 claimed 的上游交互操作，也不会释放 `ActiveTurn`、取消 SSE 或终止适配器子进程。目标探测仍随各次连接取消，不改变既有生命周期。
- 同一原生会话继续使用服务层互斥锁；轮次终态、流错误、静默超时、事件超限和本地存储失败都经过统一清理，释放活跃请求、pending interaction、原生轮次与适配器会话 guard。断线本身不是失败或超时，不调用 `/interrupt`，也不自动重试失败任务。
- 每次连接挂载出站通道时取得本地单调代次；关闭回调只在代次仍匹配时卸载。新连接先挂载后，旧连接的迟到回调不能清除新通道。新连接上的停止和交互回复继续使用同一活跃请求及 pending 表。managed 通道卸载后，直调兼容入口不得把旧无界通道重新挂上。
- SIGTERM/SIGINT、环境撤销、被替换、认证失败、协议不兼容和证书错误等致命退出必须显式调用 `ChatService::shutdown`：停止接收新操作，中止并等待服务级控制/轮次任务退出，卸载出站并清空 active/pending 与适配器，确保子进程不越过退出或撤销边界。瞬态断线和重连等待绝不调用 shutdown。
- 生产聊天事件使用容量 256 的有界内存队列；控制帧沿用原通道。socket 写入继续保持 3 秒上限。无通道、receiver 关闭或队列满都只表示本次未实时投递，事件仍保持未确认，不中止上游执行。

### 本地事件缓冲与 schema v2

- `chat.sqlite` 的 `PRAGMA user_version` 升为 2。沿用发布前无迁移规则：v1、v0、未知未来版本和任何非法结构均以原文件只读校验后拒绝，不原地升级、不创建另一份数据库；`-wal`/`-shm`、WAL header、符号链接和非 `0600` 已有文件继续或新增 fail-closed 拒绝，不自动 chmod。
- 保留 `chat_sessions`、`chat_requests`，新增：
  - `chat_outbound_events`：`event_id` 主键，`session_id`、`request_id`、唯一正数 `daemon_seq`、白名单 `event_json`、`acked` 与创建时间；会话/序号索引用于后续读取。
  - `chat_event_sequence`：单行持久 `next_daemon_seq` 高水位。序号分配、高水位推进、淘汰和标记在同一个 `IMMEDIATE` 事务内完成，确认清理最大行后也不复用序号。
  - `chat_session_buffers`：每会话 sticky `truncated` 与 `needs_review` 标记。发生淘汰或当前事件无法装入时同时置位，不因后续成功写入而清除。
- `event_id` 使用稳定 `request_id:daemon_seq`。缓冲只序列化 Daemon 已构造且通过既有大小/交互校验的 `status/delta/text/tool/permission/question/terminal` 事件数据；Server 权威事件、上游 SSE 原始 envelope、metadata、错误响应体、响应头、凭据、原生会话标识和登录配置不进入缓冲。
- 默认全部未清理事件合计最多 2048 条、8 MiB（UTF-8 JSON 字节）；测试可注入更小窗口。需要空间时按 `daemon_seq` 淘汰最旧行并用 sticky upsert 标记被淘汰会话，不错误标记其他会话。单条超过字节窗口时拒绝该条、标记当前会话并结束本轮，不能继续发送一个看似成功的终态。条数与字节上限均为硬上限；高水位必须大于当前最大事件序号。
- 非 Delta/Text 事件也可能因结构开销或序列化结果超过线缆上限。所有编码/线缆失败统一降级为 `terminal(incomplete, stream_error)`，原事件不落盘，并将会话标记为截断/需核对；SQLite 写失败和单条缓冲窗口超限则保持停止路径，不错误套用线缆降级。
- 所有外发聊天事件先持久化再尝试实时入队。socket 或内存队列成功不等于 Server 已确认，不自动设置 `acked`。`acknowledge_buffered_events` 是 #39 的本地接口：只有未来明确的 Server ACK 才能驱动该确认窗口的删除。本票不重放缓冲、不新增协议帧，也不在重连时把旧事件冒充新实时事件。

### 断连授权边界

- 已接受轮次在断连期间只沿原授权执行并继续消费结果。新 `permission`/`form` 仍先登记内存 pending，再持久化白名单等待事件；绝不自动 once/reject/reply/cancel。
- 重连后用户显式决定可以作用于原 pending。既有逐事件 180 秒期限仍适用；等待期间的正常超时按 `incomplete(timeout)` 清理，绝不转化为自动决定。缓冲超限或失败同样完整释放资源，但不伪造批准或拒绝。

## 备选方案

- **断线时取消并靠重连恢复**：会向已授权执行引入中断和重复副作用，违反 AC01，未采用。
- **只在内存保存待回传事件**：进程退出会丢失且背压下无限增长，未采用。
- **以 `MAX(daemon_seq)+1` 分配序号**：ACK 清理最大行后会复用去重键，采用独立高水位表。
- **把 socket 写完当作 ACK 或重连立即重放**：传输结果不明时会重复执行/展示，且当前协议没有逐事件确认；留给 #39 的显式补发和 Server 去重。
- **自动迁移 v1 或静默修复权限/非法表**：违反当前发布前无迁移与 fail-closed 约定，未采用。

## 影响

- ADR-0016 中“WSS 断开随连接取消任务”和 Daemon schema v1 的约束由本决定更新；ADR-0017 的 pending 表从连接期变为服务期，审批安全边界不变。
- Daemon 在断网期间继续消耗本机执行资源，事件磁盘占用受上述硬上限约束；被淘汰内容只能由后续历史核对流程补齐，不能宣称完整。
- #39 需要读取未确认缓冲、携带稳定 `event_id`/`daemon_seq`、完成跨进程补发和 Server 去重后再调用确认清理。#40 负责把截断/待核对状态呈现给 Web，不在本票修改 Server 或协议。
- 测试覆盖真实 SQLite schema/权限/WAL 拒绝、断线继续执行、权限与表单挂起、代次竞态、有界队列、条数/字节截断、脱敏、ACK 后序号不复用和失败路径资源释放。
