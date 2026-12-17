# 共享协议

`clowder-protocol` 定义 [Server](../../apps/server/README.md) 和 [Daemon](../../apps/daemon/README.md) 共同使用的 `PROTOCOL_VERSION`。初始值为 1，独立于各程序的包版本。当前只用于本地核对，尚未定义网络握手和兼容策略。见 [ADR-0012](../../docs/adr/0012-rust-workspace.md)。

在仓库根目录运行 `just check packages/protocol` 检查包本身。变更协议后运行 `cargo test --workspace --locked`，由两端的进程测试核对各自报告的版本。
