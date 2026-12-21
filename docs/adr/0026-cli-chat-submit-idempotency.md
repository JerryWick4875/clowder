# ADR-0026 CLI chat submit 幂等与事件游标

## 状态

已接受

## 日期

2026-12-20

## 关联 ADR

- [ADR-0016](0016-web-direct-chat.md)
- [ADR-0020](0020-server-recovery-reconnect-sync.md)
- [ADR-0021](0021-external-token-authentication.md)
- [ADR-0025](0025-device-flow-cli.md)

## 背景

CLI 需要提交单轮消息和续聊。网络断开时客户端无法判断请求是否已经被 Daemon 接收，自动重发可能执行两轮危险操作。现有 Server chat request 状态机和事件序列已经是权威状态来源。

## 决策

- CLI 通过 `POST /api/sessions` 提交一轮消息，并在 `Idempotency-Key` header 发送 owner-scoped client key。
- Server 在 schema v6 初始化时创建 `chat_idempotency` 及其索引，`serve` 只严格校验结构，不执行运行期 DDL。旧 v6 数据库缺少该表时原样拒绝启动。
- Server 在 SQLite 保存 `(account_id, client_key, fingerprint, request_id)` 映射。相同 owner 和 key 且 fingerprint 相同的提交返回原 request。fingerprint 改变返回 `409 idempotency_conflict`。并发命中映射也只返回原 request，绝不再次下发。
- `request_id` 仍是 Daemon 协议和 chat 状态机的唯一请求标识，client key 不直接充当 request id。带 key 复用已有 request id 时复用已有请求且不自动重发，若该请求已绑定其他 key 则返回 `request_conflict`。
- 映射随 chat request 通过外键级联保留和清理，不设置独立 TTL 或后台清理任务。Server 作用域是 owner/account。profile 只属于 CLI 本地命名空间，不改变 Server 的 owner 作用域。不同 profile 使用同一手写 key 时应自行加入 profile 前缀。
- 断线、超时、重启、代次变化和 `needs_verification` 只返回不确定或权威状态。CLI 不自动批准、重发、切换账号或升级 scope。调用者使用 `query request-state` 和 `query session-events --after-seq` 恢复。
- `/api/requests/{id}` 是只读权威 request-state 入口，复用现有 Store、owner 隔离和 `read_targets` scope，并在同一读取事务中查询 request 与 session。

## 备选方案

- 运行时惰性建表会让未授权请求改变数据库结构，也违反 schema v6 的启动校验规则，因此不采用。
- 以 `owner + profile + key` 作为 Server 主键会把 CLI 本地实现细节写入公共协议。Server 保持 owner 作用域，由 CLI 文档提示 profile 间手工 key 的命名空间责任。
- 断线后自动重发无法证明 Daemon 是否已经执行，继续沿用只读查询和事件游标恢复。

## 兼容性与影响

没有 `Idempotency-Key` 的浏览器请求继续使用原 request_id 幂等行为。新增表属于 schema v6 的完整结构，fresh init 一次创建，旧库缺表时拒绝启动，不修改旧数据库内容。CLI 的参数错误统一在本地返回退出码 2，服务端非 JSON 响应返回退出码 5。

## 验证

自动化测试覆盖 Bearer `write_sessions`、重复和冲突 key、并发单胜、多账号隔离、非法头、只读 request-state、scope allow/deny 及事件游标。隔离真实流程的命令和去敏证据随 Ticket #85 验收报告保存。
