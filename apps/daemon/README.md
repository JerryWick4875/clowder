# Daemon 守护进程

每个运行环境在对应系统账号下运行自己的 Daemon，职责见[整体架构](../../docs/architecture.md)。当前可以核对程序身份与[协议版本](../../packages/protocol/README.md)。尚未发起配对、读取 Agent 配置或启动工具。

在仓库根目录运行以下命令。

```bash
cargo build --locked -p clowder-daemon
cargo run --locked -p clowder-daemon -- --help
cargo run --locked -p clowder-daemon -- --version
just check apps/daemon
```

无参数时显示帮助。帮助和版本查询写入标准输出并返回 0。未知或多余参数写入标准错误并返回 2。
