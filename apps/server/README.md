# Server 中心服务

Server 是浏览器和 Daemon 的统一入口，职责见[整体架构](../../docs/architecture.md)。当前可以在部署前核对程序身份和[协议版本](../../packages/protocol/README.md)。尚未启动 HTTP 服务或创建数据库。

在仓库根目录运行以下命令。

```bash
cargo build --locked -p clowder-server
cargo run --locked -p clowder-server -- --help
cargo run --locked -p clowder-server -- --version
just check apps/server
```

无参数时显示帮助。帮助和版本查询写入标准输出并返回 0。未知或多余参数写入标准错误并返回 2。
