# Server 中心服务

Server 是浏览器和 Daemon 的统一入口，职责见[整体架构](../../docs/architecture.md)。当前实现了本机首次账号初始化、SQLite 持久账号、HTTPS 同源静态资源与 REST/WSS API。协议版本见[共享协议](../../packages/protocol/README.md)，整体决策见 [ADR-0004](../../docs/adr/0004-sqlite.md)、[ADR-0009](../../docs/adr/0009-https-websocket.md)、[ADR-0010](../../docs/adr/0010-login-and-pairing.md)。

## 本机首次初始化

`init` 只在本机写入 SQLite 数据库，不监听网络，也没有远程初始化接口。密码从标准输入读取：在终端里无回显输入两次，通过管道时读取第一行；密码不能作为命令行参数，也不会写入日志。数据库已有账号时不会覆盖，默认账号名为 `admin`，数据库文件权限在 Unix 上设为仅当前用户可读写（`0600`）。

```bash
# 在仓库根目录构建 Web 静态资源（serve 需要 apps/web/dist/index.html）
npm run build

# 交互式初始化：按提示无回显输入两次密码
cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin

# 或通过标准输入提供测试密码（不要把真实密码写进脚本或 shell 历史）
printf '%s\n' "$TEST_PASSWORD" | cargo run --locked -p clowder-server -- init --database ./clowder.db --username admin
```

账号名为 1 到 64 个 Unicode 字符，不能包含空白或控制字符；密码至少 8 个 Unicode 字符，最多 1024 字节，保存为 Argon2id 哈希（包含随机盐）。重复初始化返回非零并提示不会覆盖已有账号。

SQLite schema 版本记录在 `PRAGMA user_version`（当前为 `1`），只在首次初始化时于事务内写入；已有数据库只要版本为当前版本就直接使用，不重写 header。`serve` 和 `init` 都会拒绝未知或高于当前版本的数据库并保留原 header 与已有数据；`serve` 遇到未初始化数据库（包括 0 字节或没有账号的数据库）会拒绝启动且不修改文件。

## 配置可信 HTTPS 并启动

浏览器和局域网客户端需要信任服务器证书。请通过自己的 CA、内部 PKI 或 mkcert 等方式签发包含实际访问主机名与局域网 IP 的证书；自签未受信任证书会让浏览器报证书错误，Server 不会回退到明文 HTTP。

```bash
cargo run --locked -p clowder-server -- serve \
  --database ./clowder.db \
  --bind 127.0.0.1 \
  --port 8443 \
  --cert ./cert.pem \
  --key ./key.pem \
  --web-dir apps/web/dist
```

默认监听 `127.0.0.1`，只允许本机访问。要从局域网访问，显式传入 `--bind 0.0.0.0`（或设置 `CLOWDER_BIND=0.0.0.0`），并确保防火墙只放行可信网络；证书需要覆盖你访问时使用的主机名或 IP。`serve` 只接受显式配置的 PEM 证书链和未加密私钥，证书或私钥缺失、不可读、格式错误都会在监听前以可操作错误退出，不会以明文传递凭据。

`serve` 在同一个 HTTPS 地址下提供 `apps/web/dist` 静态资源和 `/api`，静态文件请求会校验路径并限制在构建目录内。启动时会在绑定端口前 canonicalize 现有 Web 根目录、SQLite 数据库和 HTTPS 私钥：如果数据库、其相邻 `-wal`/`-shm`/`-journal` 文件或私钥落在静态根目录内（包括符号链接或路径别名），`serve` 会以可操作错误拒绝启动，避免私有数据被静态路由公开。可切换的配置项如下（命令行参数优先于环境变量）：

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--database <路径>` | `CLOWDER_DATABASE` | `clowder.db` | 已初始化的 SQLite 数据库；未初始化时拒绝启动并提示先运行 `init` |
| `--bind <IP>` | `CLOWDER_BIND` | `127.0.0.1` | 监听地址；局域网访问需显式设为 `0.0.0.0` |
| `--port <端口>` | `CLOWDER_PORT` | `8443` | 监听端口；`0` 由系统分配端口并打印实际地址 |
| `--cert <路径>` | `CLOWDER_TLS_CERT` | 无（必填） | PEM 证书链 |
| `--key <路径>` | `CLOWDER_TLS_KEY` | 无（必填） | PEM 私钥 |
| `--web-dir <路径>` | `CLOWDER_WEB_DIR` | `apps/web/dist` | Web 构建目录，必须包含 `index.html` |
| `--session-ttl-secs <秒>` | `CLOWDER_SESSION_TTL_SECS` | `43200`（12 小时） | 登录会话有效期的秒数，必须大于 0 |

## 命令与退出码

```bash
cargo run --locked -p clowder-server -- --help
cargo run --locked -p clowder-server -- --version
cargo run --locked -p clowder-server -- init --help
cargo run --locked -p clowder-server -- serve --help
```

- 无参数、`--help`、`--version` 与子命令 `--help` 写入标准输出并返回 `0`。
- 参数无效、缺少必填配置（如证书/私钥）、数据库尚未初始化或 Web 构建缺失返回 `2`，错误写入标准错误且不回显敏感输入。
- 运行时错误（如端口占用）返回 `1`。
- `--version` 继续输出 `clowder-server <版本> (protocol <协议版本>)`。

## 登录、会话与 API

- `POST /api/auth/login`：公开入口，但要求同源 `Origin`（以及存在时的 `Sec-Fetch-Site: same-origin`），请求体限制为 8 KiB。未知账号与错误密码返回相同的 `401 {"error":"invalid_credentials"}`；同一来源超过 5 次失败尝试/60 秒返回 `429 {"error":"too_many_attempts"}` 和 `Retry-After`，限流表有上限并会清理过期记录。登录响应返回账号名和 `csrf_token`。
- 登录成功后设置会话 cookie：`clowder_session` 使用 `Secure; HttpOnly; SameSite=Strict; Path=/` 和有限的 `Max-Age`；数据库只保存令牌的 SHA-256 哈希。`clowder_csrf` 保存给同源前端使用的 CSRF 令牌（不含 `HttpOnly`，不会用于认证）。
- `GET /api/auth/session`：需要登录，返回当前账号和 `csrf_token`；页面刷新后靠它恢复登录状态。
- `POST /api/auth/logout`：需要登录、同源 `Origin` 和匹配会话的 `X-CSRF-Token`。服务端删除登录会话、清除 cookie，并立即关闭该登录会话的所有已打开 WebSocket；其他登录会话不受影响。撤销结果写入 SQLite，重启服务后旧会话仍被拒绝。
- `GET /api/environments`：需要登录，返回数据库中的真实运行环境列表，当前为空数组 `{"environments":[]}`，供后续运行环境接入复用。
- `GET /api/ws`：WSS 握手要求登录、同源 `Origin`（以及存在时的 `Sec-Fetch-Site: same-origin`）。连接建立后发送 `{"type":"ready"}`，支持 `ping`/`pong`。退出登录、会话过期或服务端轮询发现会话无效时，服务端以关闭码 `4401`（`session_revoked`）关闭同会话连接；如果轮询/握手遇到存储故障，REST 返回 `500 {"error":"internal_error"}`，已建立的 WebSocket 以 `1011`（`internal_error`）关闭以便客户端重连，不会误用 `4401`。鉴权读取数据库失败返回 5xx，只有真正无会话或会话无效才返回 401；`POST /api/auth/logout` 撤销写入失败返回 500，不清除 cookie，也不广播撤销或关闭连接。
- 除 `POST /api/auth/login` 外的所有 `/api` 路径（包括未知路径）默认拒绝：未登录返回 `401 {"error":"unauthenticated"}`，已登录但路径不存在返回 `404 {"error":"not_found"}`。没有远程初始化入口。

响应带有 CSP、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer` 和 HSTS 等安全头。日志只记录事件类别、账号/会话数字编号和监听地址，不记录密码、cookie、令牌或请求体。

## 检查与测试

```bash
just check apps/server
cargo test --locked -p clowder-server
```

集成测试会启动真实的 `clowder-server` 子进程，使用临时 SQLite、临时 CA/证书、临时 Web 目录和测试账号，覆盖首次初始化与 Unicode 计数规则、密码不落盘明文、schema 版本保护、静态根目录与数据库/私钥重叠及符号链接别名、默认回环与 `0.0.0.0`、证书错误、未登录拒绝、统一登录错误、限流、存储故障 5xx/1011 与退出撤销失败、会话过期、退出撤销打开的 WebSocket、重启持久化、日志脱敏和静态文件路径穿越/符号链接逃逸。
