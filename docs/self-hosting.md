# 自用启动说明（Linux + 本机 OpenCode v2）

面向单个维护者在本机或可信局域网内自用：一个 Server、一个与当前系统账号一致的 Daemon，以及真实的 OpenCode v2.5.x（验收时为 v2.5.1）。示例只在新建的临时目录里运行，不读取生产数据库或现有 OpenCode 会话；不要把密码、邀请代码、Daemon 凭据或模型密钥写进仓库、URL 或日志。

## 前置

- Linux 本机，Rust 稳定版、Node.js 24.x、npm 11 与 OpenSSL 3.x；`opencode` v2.5.x 已安装且当前账号可执行（`opencode --version` 核对）。
- OpenCode 使用真实模型 provider（本说明按 Clowder 的 LiteLLM 适配路径，Daemon 进程环境提供 `LITELLM_API_KEY` 与 `LITELLM_BASE_URL`，例如从自己的受限环境文件在启动 shell 中加载；不要写入仓库、实例配置或命令行参数）。
- 浏览器要信任本机 Server 的 HTTPS 证书。下面用 `openssl` 生成一个临时 CA 与 `127.0.0.1` 服务器证书，并把 `ca.pem` 导入你的浏览器/系统信任库；也可以用已经受信的 `mkcert` 证书替换。

## 构建、证书与启动 Server

```bash
cd /path/to/clowder
npm ci
npm run build -w @clowder/web
cargo build --locked -p clowder-server -p clowder-daemon
```

以下 Server 相关命令都在 `$HOME/clowder-self` 下执行。在仓库外的私有目录准备运行状态（示例路径 `$HOME/clowder-self`）：

```bash
install -d -m 700 "$HOME/clowder-self" "$HOME/clowder-self/daemon-state" "$HOME/clowder-self/work" "$HOME/clowder-self/opencode-instance"
cd "$HOME/clowder-self"
printf '示例内容 %s\n' "$(date +%s)" > work/example.txt
```

生成本地 CA 与 `127.0.0.1` 服务器证书，并把 `ca.pem` 导入浏览器信任库：

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 365 \
  -subj '/CN=clowder-local-ca' \
  -addext 'basicConstraints=critical,CA:TRUE' \
  -addext 'keyUsage=critical,keyCertSign,cRLSign' \
  -keyout ca.key -out ca.pem
openssl req -new -newkey rsa:2048 -nodes \
  -subj '/CN=127.0.0.1' -addext 'subjectAltName=IP:127.0.0.1' \
  -keyout server.key -out server.csr
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key \
  -CAcreateserial -days 365 -sha256 -copy_extensions copy -out server.pem
```

初始化并启动 Server（数据库留在 `$HOME/clowder-self`，权限自动为 `0600`；密码只从标准输入或无回显终端读取）：

```bash
CLOWDER=/path/to/clowder
"$CLOWDER/target/debug/clowder-server" init --database ./clowder.db --username admin
"$CLOWDER/target/debug/clowder-server" serve \
  --database ./clowder.db --bind 127.0.0.1 --port 8443 \
  --cert ./server.pem --key ./server.key --web-dir "$CLOWDER/apps/web/dist"
```

浏览器打开 `https://127.0.0.1:8443`，用刚初始化的账号登录。需要从可信局域网另一台电脑访问时，把 `--bind` 改为 `0.0.0.0`，并为证书补充实际访问 IP/主机名的 SAN，同时只放行可信网络；如果 Daemon 也运行在另一台电脑，在该机完成上面的目录准备与 `instances.json`，把 `pair`/`connect` 的 `--server` 改为 `https://服务器IP:8443`，并把 `ca.pem` 复制到该机。

## 配置 Daemon 与真实 OpenCode 实例

实例配置只描述可执行文件、根目录和允许的工作目录；`root` 与 `allowed_directories` 必须是绝对路径，`binary` 指向真实 `opencode`（不要填脚本或模拟端点）：

```bash
cat > "$HOME/clowder-self/instances.json" <<JSON
{
  "instances": [{
    "id": "opencode-work",
    "tool": "opencode",
    "binary": "$(command -v opencode)",
    "root": "$HOME/clowder-self/opencode-instance",
    "allowed_directories": ["$HOME/clowder-self/work"],
    "system_account": "$USER"
  }]
}
JSON
```

在 Web 创建一次性配对邀请代码；在另一终端先定义 `CLOWDER`，提交邀请并完成配对（`pair` 不需要模型密钥）：

```bash
CLOWDER=/path/to/clowder
printf '邀请代码: '; read -r -s INVITE; echo   # 从终端无回显读入一行邀请代码；或按 apps/daemon/README.md 用标准输入管道传入
```

实际配对与接入（`$INVITE` 只在内存中使用；`--ca-cert` 指向签发 `server.pem` 的 `ca.pem`）：

```bash
printf '%s\n' "$INVITE" | "$CLOWDER/target/debug/clowder-daemon" pair \
  --server https://127.0.0.1:8443 --ca-cert "$HOME/clowder-self/ca.pem" \
  --device "$(hostname)" --account "$USER" --state-dir "$HOME/clowder-self/daemon-state"
unset INVITE
```

回到 Web 核对设备与系统账号并批准邀请，等待 `pair` 退出后启动 `connect`。`connect` 进程需要在当前 shell 加载模型环境变量，Daemon 会用隔离的 XDG 根启动真实 `opencode serve`：

```bash
set -a; . "$HOME/.config/litellm/client.env"; set +a
"$CLOWDER/target/debug/clowder-daemon" connect \
  --server https://127.0.0.1:8443 --ca-cert "$HOME/clowder-self/ca.pem" \
  --state-dir "$HOME/clowder-self/daemon-state" \
  --instances "$HOME/clowder-self/instances.json"
```

## 验收与日常使用

- Web 目标选择：选择在线运行环境、实例 `opencode-work`、`$HOME/clowder-self/work`，校验目录后选择真实模型（如 GLM 5.4）。只使用正式入口；没有模拟会话或虚构进度。隔离的 OpenCode 首次启动时插件仍在加载，第一次立即校验可能暂时返回 0 个模型，稍等约 1 秒再点一次「校验目录」即会返回真实模型目录。
- 发送一条要求读取 `example.txt` 的消息，确认页面出现真实 `read` 工具记录与模型回复；再继续提问，确认仍沿用同一 Clowder 会话。关闭当前浏览器后，用另一个独立浏览器登录应能从列表找回同一会话、历史与结果。
- 如需验证真实审批交互：先完成一次目标选择，让真实 `opencode serve` 启动并生成隔离实例目录。停止 `connect`（Ctrl-C），用最近生成的当前模型实例目录创建隔离配置（首次只校验一个模型时只有一个目录；目录名由实例 id 与所选模型决定）：

  ```bash
  INST=$(ls -dt "$HOME/clowder-self/opencode-instance"/chat-opencode-work-* | head -n 1)
  mkdir -p "$INST/config/opencode"
  printf '%s\n' '{"permission":{"bash":"ask"}}' > "$INST/config/opencode/opencode.json"
  ```

  Clowder 不会写入该配置。重新运行上面的 `connect` 命令并再次校验目录，再要求模型运行一个 `bash` 命令：真实 OpenCode 会进入等待授权，在第二个独立浏览器中应看到待办卡片，并明确点击「仅允许这一次」；Clowder 不会自动回复审批。验证后删除该文件并重启 `connect` 即恢复默认审批行为。
- 正常退出时分别终止 `clowder-daemon` 与 `clowder-server`；需要清理时删除 `$HOME/clowder-self`（数据库、证书、Daemon 状态与临时工作目录），并把临时 CA 从浏览器/系统信任库移除。不要把 `clowder.db`、`identity.json`、密钥环境文件或邀请代码提交到仓库。

## 双 Daemon 与第二台物理机验收环境

跨设备场景可以在同一 Server 下同时接入多个 Daemon：

- 本机双 Daemon：为每个 Daemon 使用独立的 `state-dir`、`instances.json`（实例根目录、允许目录）、模型凭据环境和不同 `--device`（如 `workstation` 与 `workstation-b`），分别完成一次配对和 `connect`。`--device` 是 Server 区分运行环境的依据（运行环境 = 设备 + 系统账号）；配对后的 `connect` 不再接受 `--device`，身份随各自 `state-dir`，因此同一个 `identity.json` 不能被两个进程共用。
- 第二台物理机：只部署同版本 `clowder-daemon` 与 `ca.pem`，使用该机自己的 `instances.json`（绝对本地路径、真实 `opencode` 与该机系统账号）和模型凭据环境；不要复制 `ca.key`、`server.key`、数据库、Daemon 身份或 token。Server 证书的 SAN 需要包含第二台机器访问用的局域网地址，Daemon 的 `--server` 使用该地址。
- 环境 smoke：所有 Daemon 启动后，Web「环境与配对」页（标题「运行环境」）应显示全部环境在线；再回到对话页『目标选择』对每个环境执行一次目录校验，确认返回规范目录和真实模型目录。首次启动的 OpenCode 目录为空时稍等约 1 秒重试。
- 清理时可分两层检查：先在各机停止并禁用 Server/Daemon（前台进程用 Ctrl-C 退出；若以用户级服务单元运行，用 `systemctl --user disable --now <单元名>`），再删除本次验收使用的运行目录（数据库、证书、状态目录、实例根和临时工作目录）并移除临时 CA 信任；不要把数据库、`identity.json`、密钥或邀请码提交到仓库。

运行检查与脱敏验收记录见仓库 PR #49 评论；截图和证据只使用临时账号、临时目录与合成示例文件。
