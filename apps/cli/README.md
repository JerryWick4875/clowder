# Clowder CLI

CLI 通过 HTTPS device flow 绑定本地 profile。启动绑定后，在同一 Server 的 `/device/confirm` 页面登录，输入 CLI 显示的 `user_code`，CLI 轮询成功后把 token 原子写入本地 profile。

```bash
cargo run --locked -p clowder-cli -- device login --server https://clowder.example --profile work --profile-file ~/.config/clowder/profiles.json --ca-cert ./ca.pem
cargo run --locked -p clowder-cli -- query environments --profile work --ca-cert ./ca.pem
cargo run --locked -p clowder-cli -- query instances --profile work --environment ENV_ID
cargo run --locked -p clowder-cli -- query sessions --profile work
cargo run --locked -p clowder-cli -- query target-check --profile work --environment ENV_ID --instance INSTANCE_ID --directory /workspace/project --generation 7
```

profile 默认在 `~/.config/clowder/profiles.json`，也可用 `CLOWDER_PROFILE_FILE` 或 `--profile-file` 指定。文件原子更新、父目录使用 0700、拒绝符号链接并保持 0600。profile 和命令行的 `--ca-cert` 都必须指向可信 CA PEM，query 的 `--ca-cert` 可覆盖 profile 配置。token 只放在 HTTPS Authorization 请求头，不出现在 URL、命令历史、浏览器存储或日志。CLI 只查询服务端已授权的环境、实例、会话和已校验目标，不提供任意目录浏览。

退出码 `0` 表示成功，`2` 参数或本地安全校验失败，`3` 网络或 TLS 错误，`4` profile 或认证错误，`5` device flow 或服务端请求失败。所有命令输出机器可读 JSON。
