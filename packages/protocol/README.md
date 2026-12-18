# 共享协议

`clowder-protocol` 定义 [Server](../../apps/server/README.md) 和 [Daemon](../../apps/daemon/README.md) 共同使用的 `PROTOCOL_VERSION`、配对 HTTPS 路径、运行环境状态值和配对请求/响应结构。当前 `PROTOCOL_VERSION = 1` 是该共享协议的首个网络版本，独立于各程序的包版本。见 [ADR-0012](../../docs/adr/0012-rust-workspace.md) 与 [ADR-0013](../../docs/adr/0013-pairing-and-environment-identity.md)。

协议约定：

- 临时配对邀请代码只出现在 HTTPS JSON 请求体和创建邀请响应中，只用于一次 `claim`；不出现在 URL、查询参数或日志。`claim` 成功后返回给真正被接受请求者的独立随机认领凭证只出现在该次响应中，后续 `status`/`complete` 只使用它。
- 长期 Daemon 凭据只出现在 Daemon 到 Server 的 WSS `Authorization: Bearer` 请求头和一次性完成配对响应中，不出现在 URL 或浏览器 API。
- 配对端点路径：`/api/daemon/pairing/claim`、`/api/daemon/pairing/status`、`/api/daemon/pairing/complete`；Daemon WSS：`/api/daemon/ws`。
- 邀请有效状态值：`pending`、`claimed`、`approved`、`consumed`、`rejected`、`expired`；目录运行环境状态值：`online`、`offline`、`revoked`。
- 目标选择帧中 `expected_system_account` 是 `TargetRequest` 的请求侧字段，由 Server 配对记录填充，Daemon 在探测前核对预期、本地配对与实际有效系统账号三者一致（缺失按失败关闭拒绝）；该字段不在 `TargetResponse` 中定义或回显，响应只包含线上 JSON 字段 `type`（对应 Rust 字段 `message_type`）、`request_id`、`environment_id`、`action`、`ok`、`instances`、`instance_id`、`directory`、`canonical_directory`、`models`、`error`。新增字段保持 `PROTOCOL_VERSION = 1`，兼容窗口见 ADR-0015。`DaemonClaimRequest`、`DaemonClaimResponse`、`DaemonClaimAuthRequest`、`DaemonCompleteResponse` 和 `DaemonReady` 为两端共享的结构；Server 通过 `DaemonReady` 宣告协议版本，Daemon 不一致时停止连接。Daemon WSS 使用文本 `ping` / `{"type":"pong"}` 探活，超时关闭以识别静默断网。

- Daemon WSS 消息和单帧上限均为 3 MiB + 4 KiB。单条 `delta` 或 `text` 的内容上限为 512 KiB（UTF-8），为 JSON 转义预留六倍空间，另留 4 KiB 给标识和结构。超限报告 `incomplete(stream_error)`。
- 直聊帧：`chat_submit`（Server→Daemon，含 `request_id`、`session_id`、`environment_id`、`instance_id`、`directory`、请求侧 `expected_system_account`、`allow_create_session`、模型/variant 与 `text`；`allow_create_session=false` 时缺少本地原生映射必须拒绝续聊）、`chat_ack`（回显请求/环境/会话、`ok` 与白名单 `error`）和 `chat_event`（回显请求/环境/会话与白名单事件 `status`/`delta`/`text`/`tool`/`permission`/`terminal`）。原生会话标识只保存在 Daemon 本地，不进入共享帧。新增帧保持 `PROTOCOL_VERSION = 1`，兼容窗口与安全绑定见 [ADR-0016](../../docs/adr/0016-web-direct-chat.md)。

在仓库根目录运行 `just check packages/protocol` 检查包本身。变更协议后运行 `cargo test --workspace --locked`，由两端的进程测试核对各自报告的版本和实际互通。
