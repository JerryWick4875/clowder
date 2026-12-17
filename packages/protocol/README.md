# 共享协议

`clowder-protocol` 定义 [Server](../../apps/server/README.md) 和 [Daemon](../../apps/daemon/README.md) 共同使用的 `PROTOCOL_VERSION`、配对 HTTPS 路径、运行环境状态值和配对请求/响应结构。当前 `PROTOCOL_VERSION = 1` 是该共享协议的首个网络版本，独立于各程序的包版本。见 [ADR-0012](../../docs/adr/0012-rust-workspace.md) 与 [ADR-0013](../../docs/adr/0013-pairing-and-environment-identity.md)。

协议约定：

- 临时配对邀请代码只出现在 HTTPS JSON 请求体和创建邀请响应中，只用于一次 `claim`；不出现在 URL、查询参数或日志。`claim` 成功后返回给真正被接受请求者的独立随机认领凭证只出现在该次响应中，后续 `status`/`complete` 只使用它。
- 长期 Daemon 凭据只出现在 Daemon 到 Server 的 WSS `Authorization: Bearer` 请求头和一次性完成配对响应中，不出现在 URL 或浏览器 API。
- 配对端点路径：`/api/daemon/pairing/claim`、`/api/daemon/pairing/status`、`/api/daemon/pairing/complete`；Daemon WSS：`/api/daemon/ws`。
- 邀请有效状态值：`pending`、`claimed`、`approved`、`consumed`、`rejected`、`expired`；目录运行环境状态值：`online`、`offline`、`revoked`。
- 目标选择帧中 `expected_system_account` 是 `TargetRequest` 的请求侧字段，由 Server 配对记录填充，Daemon 在探测前核对预期、本地配对与实际有效系统账号三者一致（缺失按失败关闭拒绝）；该字段不在 `TargetResponse` 中定义或回显，响应只包含线上 JSON 字段 `type`（对应 Rust 字段 `message_type`）、`request_id`、`environment_id`、`action`、`ok`、`instances`、`instance_id`、`directory`、`canonical_directory`、`models`、`error`。新增字段保持 `PROTOCOL_VERSION = 1`，兼容窗口见 ADR-0015。`DaemonClaimRequest`、`DaemonClaimResponse`、`DaemonClaimAuthRequest`、`DaemonCompleteResponse` 和 `DaemonReady` 为两端共享的结构；Server 通过 `DaemonReady` 宣告协议版本，Daemon 不一致时停止连接。Daemon WSS 使用文本 `ping` / `{"type":"pong"}` 探活，超时关闭以识别静默断网。

在仓库根目录运行 `just check packages/protocol` 检查包本身。变更协议后运行 `cargo test --workspace --locked`，由两端的进程测试核对各自报告的版本和实际互通。
