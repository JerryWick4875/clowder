# 自用启动说明（Linux + 本机 OpenCode v2）

面向单个维护者在本机或可信局域网内自用：一个 Server、一个与当前系统账号一致的 Daemon，以及真实的 OpenCode v2.5.x（验收时为 v2.5.1）。示例只在新建的临时目录里运行，不读取生产数据库或现有 OpenCode 会话；不要把密码、邀请代码、Daemon 凭据或模型密钥写进仓库、URL 或日志。

## 前置

- Linux 普通用户，Git、Bash、GNU coreutils、findutils、diffutils、tar、flock、C 编译工具链、Rust 稳定版、Node.js 24.15+（24.x）、npm 11 与 OpenSSL 3.x。安装、登录、首次配对都不需要模型或 Agent 工具。
- 要接入实例并聊天时，另备当前账号可执行的 `opencode` v2.5.x（`opencode --version` 核对）。OpenCode 使用真实模型 provider（本说明按 Clowder 的 LiteLLM 适配路径，Daemon 进程环境提供 `LITELLM_API_KEY` 与 `LITELLM_BASE_URL`，例如从自己的受限环境文件在启动 shell 中加载；不要写入仓库、实例配置或命令行参数）。
- 浏览器要信任本机 Server 的 HTTPS 证书。下面用 `openssl` 生成一个临时 CA 与 `127.0.0.1` 服务器证书，并把 `ca.pem` 导入你的浏览器/系统信任库；也可以用已经受信的 `mkcert` 证书替换。

## 从源码安装

在干净的 Git 检出中执行。选择已存在、可信且可写的本地父目录，安装目录名可含空格。

```bash
cd /path/to/clowder
CLOWDER="$HOME/clowder-$(git rev-parse HEAD)"
deploy/install.sh --prefix "$CLOWDER"
cat "$CLOWDER/manifest.json"
(cd "$CLOWDER" && sha256sum --strict --check SHA256SUMS)
```

安装器只构建当前 Git 提交，未提交的改动不参与。它在临时目录解包源码，用 `Cargo.lock` 和 `package-lock.json` 构建，Rust release 缓存留在源码树的 `target/install-<提交号>/`。首次安装到空目录或新路径，先校验再整目录发布。重复执行会重新构建，内容完全一致时复用。构建失败、产物有差异、路径为符号链接或同一父目录正在安装时返回非零。保留原目录，排除原因后重试，或另选新路径。可用 `deploy/test-install.sh` 在隔离临时目录做安装冒烟测试。

`bin/` 中是 `clowder-server`、`clowder-daemon` 和 `clowder-cli`，Web 入口是 `web/index.html`。`manifest.json` 记录完整提交号、协议版本（当前 1）、Server 数据库版本（8）和 Daemon 聊天库版本（4）。`SHA256SUMS` 覆盖清单、三个程序和所有 Web 文件，可检查损坏或混装，不能证明发布者身份。不要把配置、数据库、证书、私钥、身份或 CLI profile 放在安装目录内。

**更换版本与回退**。先停写、退出 Server 和 Daemon，保存原程序与匹配的整套私有状态备份。新版本另选目录安装。回退时再次停机，将 `CLOWDER` 指回旧安装并在隔离目录恢复与它匹配的备份，不能同时运行两份相同身份。安装不迁移数据库，未知版本会被程序拒绝，切勿为继续启动而删除旧库。

## 证书与启动 Server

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
"$CLOWDER/bin/clowder-server" init --database ./clowder.db --username admin
"$CLOWDER/bin/clowder-server" serve \
  --database ./clowder.db --bind 127.0.0.1 --port 8443 \
  --cert ./server.pem --key ./server.key --web-dir "$CLOWDER/web"
```

浏览器打开 `https://127.0.0.1:8443`，用刚初始化的账号登录。需要从可信局域网另一台电脑访问时，把 `--bind` 改为本机的局域网 IP，并为证书补充实际访问 IP/主机名的 SAN，同时只放行可信网络；如果 Daemon 也运行在另一台电脑，在该机完成上面的目录准备与 `instances.json`，把 `pair`/`connect` 的 `--server` 改为 `https://服务器IP:8443`，并把 `ca.pem` 复制到该机。

## 首次配对

在 Web 选择「环境与配对」→「创建接入邀请」。在目标系统账号下打开另一个 Bash 终端，填写刚才的安装目录。关闭命令跟踪，避免邀请进入日志。

```bash
CLOWDER="$HOME/clowder-<替换为完整提交号>"
set +x
printf '邀请代码: '; read -r -s INVITE; echo   # 从终端无回显读入一行邀请代码；或按 apps/daemon/README.md 用标准输入管道传入
```

实际配对与接入（`$INVITE` 只在内存中使用；`--ca-cert` 指向签发 `server.pem` 的 `ca.pem`）：

```bash
printf '%s\n' "$INVITE" | "$CLOWDER/bin/clowder-daemon" pair \
  --server https://127.0.0.1:8443 --ca-cert "$HOME/clowder-self/ca.pem" \
  --device "$(hostname)" --account "$USER" --state-dir "$HOME/clowder-self/daemon-state"
unset INVITE
```

回到 Web 核对设备与系统账号，确认一致后点击「批准」。等待 `pair` 成功退出，此时运行环境已登记，但在启动 `connect` 前仍显示离线。保留私有的 `daemon-state/identity.json`，后续启动无需重新配对。

## 配置 Daemon 与真实 OpenCode 实例

实例配置只描述可执行文件、根目录和允许的工作目录；`root` 与 `allowed_directories` 必须是绝对路径，`binary` 指向真实 `opencode`（不要填脚本或模拟端点）。离线诊断会拒绝路径中的符号链接，所以下面先解析 npm 等安装方式创建的链接。核对结果确实是预期版本的可执行文件。

```bash
cat > "$HOME/clowder-self/instances.json" <<JSON
{
  "instances": [{
    "id": "opencode-work",
    "tool": "opencode",
    "binary": "$(realpath -e -- "$(command -v opencode)")",
    "root": "$HOME/clowder-self/opencode-instance",
    "allowed_directories": ["$HOME/clowder-self/work"],
    "system_account": "$USER"
  }]
}
JSON
```

配对后启动 `connect`。`connect` 进程需要在当前 shell 加载模型环境变量，Daemon 会用隔离的 XDG 根启动真实 `opencode serve`：

```bash
set -a; . "$HOME/.config/litellm/client.env"; set +a
"$CLOWDER/bin/clowder-daemon" connect \
  --server https://127.0.0.1:8443 --ca-cert "$HOME/clowder-self/ca.pem" \
  --state-dir "$HOME/clowder-self/daemon-state" \
  --instances "$HOME/clowder-self/instances.json"
```

## systemd 用户服务

如需关掉终端后继续运行，可用 systemd 用户管理器分别托管两个角色。每台机器都在原系统账号下操作，先完成相应的初始化或配对。等任务结束，停止这个角色的前台进程，确认没有其他进程使用同一数据库或身份。不要运行两份相同身份的 Daemon。

从匹配安装版本的源码目录，用 Python 3.11+ 生成所需的单元。下面每次安装一个角色。脚本只输出文本，示例先验证再创建新文件。已有同名单元（含其他搜索路径中的单元）时先停止操作，用 `systemctl --user cat clowder-server.service` 或对应 Daemon 名称检查来源。

```bash
(
  set -eu
  umask 077
  role=server  # 在运行环境所在账号下改为 daemon
  CLOWDER="$HOME/clowder-$(git rev-parse HEAD)"
  data="$HOME/clowder-self"
  unit="clowder-$role.service"
  dest="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  test "$(systemctl --user show "$unit" -p LoadState --value)" = not-found
  test ! -e "$dest/$unit" && test ! -L "$dest/$unit" || exit 1
  tmp=$(mktemp -d)
  trap 'rm -rf -- "$tmp"' EXIT
  python3 deploy/render-service.py "$role" --prefix "$CLOWDER" --data-dir "$data" > "$tmp/$unit"
  systemd-analyze --user verify "$tmp/$unit"
  mkdir -p "$dest"
  (set -C; cat "$tmp/$unit" > "$dest/$unit")
  systemctl --user daemon-reload
  systemctl --user enable --now "$unit"
)
```

- 填写实际安装根和私有工作目录的绝对路径，允许空格。不要使用控制字符、双引号、反斜杠、末尾空格或 `..`。单元绑定生成时的 UID。程序在安装根的 `bin/`，其余路径沿用上面的目录布局。
- Server 读取 `clowder.db`、`server.pem`、`server.key` 和安装根的 `web/`。Daemon 使用 `ca.pem`、`daemon-state/` 和 `instances.json`，仅验证连接时可将实例配置设为 `{"instances":[]}`。使用模型时，用户管理器通常不会加载终端中的环境变量。可在 Daemon 单元的 `[Service]` 下添加 `EnvironmentFile=%h/.config/litellm/client.env`，文件限本人读取，逐行写 `名称=值`，不要用 shell 命令。不要把密码、邀请、凭据或密钥写进单元、参数或日志。
- 默认只用回环地址。在局域网中，验证前按证书和配对时的地址修改生成文件中的 `--bind`、`--port` 或 `--server`。修改后重验，再执行 `daemon-reload` 并单独重启对应服务。
- `enable` 让服务随该账号的用户管理器启动。无人登录时开机启动和注销后常驻要求系统已允许该账号的用户管理器持续运行（例如已启用 linger），且启动时配置、证书和状态目录已经挂载可读。可用 `loginctl show-user "$USER" -p Linger` 查询。未满足时通常要先登录，最后一个会话退出后服务可能停止。模板不修改主机策略。

### 检查和停用

```bash
unit=clowder-daemon.service  # 或 clowder-server.service
systemctl --user status "$unit"
journalctl --user-unit "$unit" -n 30 --no-pager
systemctl --user restart "$unit"
```

重启后打开受信的 HTTPS 入口，检查原有环境恢复在线且没有新增设备。服务独立启停，Server 暂停时 Daemon 会等待重连。正常停止给进程 30 秒清理。Server 配置错误（退出 2）和 Daemon 明确报错（退出 1 或 2，包括身份被撤销）直接停止。其他异常失败间隔 10 秒重试，每 60 秒最多启动 3 次，手动启动也计入。若显示 `failed`，按日志中的参数名检查账号、目录、文件权限和证书。修复后运行 `systemctl --user reset-failed "$unit"` 和 `systemctl --user start "$unit"`，不要重新初始化或配对。

临时停止可执行 `systemctl --user stop "$unit"`，取消自动启动并立即停用可执行 `systemctl --user disable --now "$unit"`。停用保留配置和状态。退回前台运行前确认服务已停止。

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

## 双系统重启与同版本恢复

**能读到历史，只说明 Server 保存了这部分记录。** 续聊还依赖原运行环境身份、Daemon 中的会话映射、工具原生数据和原目标绑定。演练只用获准的独立测试账号与合成数据。所有备份留在各自系统的私有存储，不上传，不在两侧交换身份。不要在生产环境做演练。

准备两套能独立启动的 Linux 系统，可以用两台物理机，也可以在同一宿主机上运行两台虚拟机。每套系统使用自己的系统账号、网络配置、身份和数据目录。虚拟机各用独立磁盘，只重启测试来宾，保持宿主机运行。

### 建立对照并逐台重启

1. 把系统 A 登记为 Server，B 登记为 Daemon。记录实际拓扑，私下保存各自的系统账号和 UID、安装根、数据根、HTTPS 源地址、OpenCode 版本及原目标。两侧按上文安装同一套产物，分别核对完整提交号、协议与两个库版本，检查 `SHA256SUMS` 并比对两侧清单。保留可信的原安装包、摘要清单和对应源码。只看协议号无法判断是否同版。
2. 用独立测试网络和受信证书按上文登录、配对并启用各自的用户服务。创建启用的 Bot，绑定 B 上已校验的实例、规范目录、模型和思考强度。用该 Bot 新建一个会话，告诉它一个随机测试标记，让它只回复“记住了”。等到任务成功，重新登录，记下原运行环境、Bot 和会话标识以及历史条数，确认没有其他会话。
3. 确认无在途任务、不会中断他人工作，记下两侧的系统启动标识（`/proc/sys/kernel/random/boot_id`）和服务主进程 PID。先在 B 重启 Daemon，再在 A 重启 Server。核对相应服务的 PID 变化，两侧启动标识均不变。接着依次对 B、A 做一次已获授权的正常系统重启，每次只有重启侧的启动标识应改变。进程重启不能代替系统重启。
4. 每次操作都要确认另一侧服务持续运行且 PID 不变，重启侧的服务由原系统账号运行。若要求无人登录自启，核对上文的 linger 和挂载条件，区分开机启动与登录后启动。用原内置账号重新登录，确认原环境已在线、标识不变且数量未增加、Bot 配置和原会话历史仍在，再进行下一次操作。
5. 设备上线后，工具可能还在加载模型。先用原实例和目录重新校验目标，等原模型可用后再回到原会话询问第一轮标记，不在追问中给出答案。核对回答、原会话标识和成功终态。记录更新后的历史作为恢复对照。不要重新配对或另建会话。

### 停写并分开保存

暂停 Web、CLI 和其他提交入口。等全部任务、委派、排队补充、审批与待回传结果结清，确认两端已同步，重新登录能看到最新终态。发现待核对、离线或状态不明，先查清结果，不要重发。依次停 B 的 Daemon 和 A 的 Server，确认两侧及其工具子进程、工作区写入者都已退出，备份期间禁止自动拉起。只读挂载无法证明原数据已经停写。

下面沿用上文单实例路径。在各自的 Bash 终端设置 `role=daemon`（B）或 `role=server`（A），确认是本次测试单元后执行。使用前台进程时改用 Ctrl-C 并确认进程退出。

```bash
(
  set -eu
  case "$role" in server|daemon) ;; *) exit 1 ;; esac
  unit="clowder-$role.service"
  systemctl --user stop "$unit"
  test "$(systemctl --user show "$unit" -p ActiveState --value)" = inactive
  test "$(systemctl --user show "$unit" -p MainPID --value)" = 0
)
```

两侧都停稳后，分别复制到各自全新的受限目录。示例假设私有目录可信，角色状态与配置无链接或嵌套挂载，且没有其他自定义状态路径。复制失败、发现旁文件或任一步骤无法确认时停止，保留原件和整组文件排查，不删除旁文件、不使用残缺副本。

```bash
(
  set -eu
  umask 077
  data="$HOME/clowder-self"
  case "$role" in
    server) db="$data/clowder.db" ;;
    daemon) db="$data/daemon-state/chat.sqlite" ;;
    *) exit 1 ;;
  esac
  test -f "$db" && test ! -L "$db" || exit 1
  for suffix in -journal -wal -shm; do
    test ! -e "$db$suffix" && test ! -L "$db$suffix" || exit 1
  done
  copy=$(mktemp -d "$HOME/clowder-cold.XXXXXXXX")
  mkdir "$copy/$role"
  if test "$role" = server; then
    cp -a --reflink=never "$db" "$data/server.pem" "$data/server.key" "$copy/server/"
  else
    cp -a --reflink=never "$data/daemon-state" "$data/ca.pem" "$data/instances.json" "$copy/daemon/"
    cp -a --reflink=never -T "$data/opencode-instance" "$copy/native"
    cp -a --reflink=never -T "$data/work" "$copy/work"
  fi
  printf '%s\n' "$copy"
)
```

- A 的 `clowder.db` 保存账号、配对记录、Bot、已同步会话和历史。证书与私钥只留在 A。签发用的 CA 私钥另行离线保管，恢复服务不需要它。
- B 的 `daemon-state/` 整体保存，包含 `identity.json` 和 `chat.sqlite`。前者用于原身份接入，后者包含原生会话映射与待回传数据。另存每个实例的整个 `root`（含各模型的原生数据与配置）和实际工作目录。不能靠重新配对找回映射。
- 另行保护各自单元配置、覆盖项、工具版本和必要的私有配置。按原受限方式提供测试模型授权，不把密钥写入单元、实例 JSON 或命令行。将同一停写时点的各份备份关联起来，限制为本人访问。目录按 `0700`，Clowder 数据库与身份文件按 `0600`，私钥按 `0600` 或 `0400` 核对。

### 先诊断，再用副本恢复

保持原服务停止，隔离原设备与恢复网络。每次演练都用全新的私有文件系统视图和可写目录，保留原账号、UID、HTTPS 地址（含端口）、证书信任、实例标识、可执行文件、工作目录规范路径和模型绑定。可在隔离系统中复现相同绝对路径。不要让两个相同身份同时上线，不要直接在备份上启动程序。

在对应源码目录中，设置 `CLOWDER` 为原版本的可信安装根，`copy` 为本机上一步输出的绝对路径。将源码提交号、安装清单和摘要逐项与备份时的记录核对。在 B 可趁原服务停机、实例根和工作目录尚在原路径时检查备份，诊断只核对这些路径的元数据。以下命令用 bubblewrap 在独立挂载和网络命名空间内只读检查副本。没有此工具时按[部署说明](../deploy/README.md#准备冷备)使用独立只读挂载。

```bash
(
  set -eu
  test -n "$copy"
  cold="$copy/$role"
  case "$role" in
    server) set -- --cert "$cold/server.pem" --key "$cold/server.key" ;;
    daemon) set -- --ca-cert "$cold/ca.pem" --instances "$cold/instances.json" \
      --state-dir "$cold/daemon-state" ;;
    *) exit 1 ;;
  esac
  bwrap --unshare-net --ro-bind / / --ro-bind "$cold" "$cold" \
    deploy/doctor.sh --role "$role" --prefix "$CLOWDER" --offline-snapshot "$cold" "$@"
)
```

核对诊断前后目录项、权限和非凭据文件的内容摘要不变。私钥、身份文件只查元数据。两个角色都须退出 0 且明确报告数据库结构通过。不要用 `--before-first-connect` 跳过已使用的聊天库。退出 1 时按提示核对缺失、不可读、版本、结构或未检查项，退出 2 时修正参数。遇到版本不兼容换回匹配版本。不要改库版本号、运行 `init` 或执行迁移。

只在隔离恢复环境内复制。示例中的 `$HOME/clowder-self` 必须尚不存在。再次设置本机的 `copy` 与 `role`。

```bash
(
  set -eu
  umask 077
  case "$role" in server|daemon) ;; *) exit 1 ;; esac
  test -n "$copy"
  dest="$HOME/clowder-self"
  mkdir -m 700 "$dest"
  cp -a --reflink=never "$copy/$role/." "$dest/"
  if test "$role" = daemon; then
    cp -a --reflink=never -T "$copy/native" "$dest/opencode-instance"
    cp -a --reflink=never -T "$copy/work" "$dest/work"
  fi
)
```

核对属主、权限和服务参数后，按下表逐项验证。打开新的浏览器会话，用原内置账号登录，避免把页面缓存当成恢复结果。

| 场景 | 操作 | 预期结果 |
|---|---|---|
| 只有中心端 | 先只启动 A，查看原环境、Bot 和会话 | 环境离线，已同步历史可读，无法调用原运行环境续聊 |
| 完整恢复 | 再启动 B，等待原环境在线，按上文校验原目标并等原模型可用。在原会话追问首轮标记 | 旧历史保持，回答正确，新轮次成功，仍只有原会话。仅收到提交确认或显示在线都不够 |
| 明确失败（仅供隔离对照） | 停掉上一组，从同一批只读冷备新建两侧副本。若有专用测试模型代理，放行模型目录查询，校验原目标后让代理只对本轮 `POST /chat/completions`（相对于模型 API 根地址）返回 HTTP 400 和 JSON `{"error":{"message":"test","type":"invalid_request_error","code":"invalid_request"}}`，不转发。仍在原会话追问一次 | 中心已受理，随后出现失败终态。旧历史不变，成功次数仍是 2，原生映射不变。没有专用代理时记录此项未验证，不改共享服务 |
| 缺少映射（仅供隔离对照） | 停掉上组副本，另用同一批冷备新建两侧副本。只在 B 的新副本中保留原身份、配置、工作区和工具数据，刻意不放入 `chat.sqlite`。在独立只读副本上验证诊断能拦下缺库。仅在这个故障演练中启动两侧并尝试原会话续聊 | 即使原身份在线，原历史仍可读，续聊也应提示缺少原生上下文映射。若请求已发出，检查 `409 session_mapping_missing`，会话详情 `continuation_available=false`，会话数不增加 |

### 按请求核对恢复后的第三轮

每组只发一次。用已登录的浏览器在本机查看网络请求，只记录相对时间、状态、错误类别和计数。标识只在本机比对，不导出请求、响应、会话内容或网络日志。保留首次失败记录，后续演练另记。

1. **系统和工具**　在提交前后确认两侧服务在运行，原环境在线，比较 `GET /api/environments` 中的 `connection_generation`。记下原模型何时出现在目录校验结果中。若能查看专用代理的脱敏统计，另记本轮对话请求次数、是否转发、上游状态码及响应是否完整。模型目录可用时，对话仍可能失败。没有这些统计就记未知。
2. **提交**　记下 `POST /api/sessions` 的状态码和错误类别。用本次 `request_id` 查 `GET /api/requests/{id}`，核对原会话、`request.state`、连接代次及 `needs_verification`。`202` 和 `accepted` 只表示受理。结果不明时只读核对，不重发、不另建会话。
3. **执行**　重新读取 `GET /api/sessions/{id}`。缺映射的 `409` 对照应没有新增执行事件。对已受理请求，按同一 `request_id` 找 `kind=terminal` 的事件，记录 `event.status` 和 `event.error`。若 `has_more` 为真，用 `/api/sessions/{id}/events?before_seq=<next_cursor>` 逐页补齐历史。核对旧事件未变、仍只有原会话。正常时每轮只有一个 `succeeded` 终态，成功次数从 1 增至 2、再增至 3，本轮新回复命中旧标记。上面的拒绝对照在 OpenCode 2.5.1 上得到 `failed / invalid_request`。仅凭成功次数无法推断失败原因。已受理却缺终态、有待核对或结果矛盾时，保留现场，不判成功。

**原生映射**　完整恢复、明确失败、缺少映射三组各自结束后，按上文停写，确认两端进程已退出。在 B 用原账号按「停写并分开保存」的 `role=daemon` 步骤，另存本组结果到全新的冷备目录。保留原冷备不动，两份冷备分别只读挂载，不能把运行目录或其只读别名当作冷备。检查期间不要修改副本或更换挂载。

将 `copy` 和 `result_copy` 分别设为原冷备和结果冷备的只读挂载根目录绝对路径（各自包含 `daemon/`），`CLOWDER` 仍指向同版可信安装根。以下命令只适用于本例的单会话。两份聊天库都通过 `clowder-daemon check-db --snapshot` 后才计算。发现旁文件或校验失败时停止，保留现场，勿删除旁文件。

```sh
python3 -I - "${CLOWDER:?}" "${copy:?}" "${result_copy:?}" <<'PY'
import sqlite3
import subprocess
import sys
from pathlib import Path

install, original, result = map(Path, sys.argv[1:])
if not all(p.is_absolute() for p in (install, original, result)):
    raise SystemExit("请使用绝对路径")

def snapshot(root):
    path = root / "daemon/daemon-state/chat.sqlite"
    command = [install / "bin/clowder-daemon", "check-db", "--snapshot", path]
    if subprocess.run(command, stdout=subprocess.PIPE).returncode:
        raise SystemExit("冷备未通过校验，停止计数")
    return path

cold = snapshot(original)
after = snapshot(result)
if cold.samefile(after):
    raise SystemExit("请分别提供原冷备和本组结果冷备")
db = sqlite3.connect(after.as_uri() + "?mode=ro&immutable=1", uri=True)
db.execute("ATTACH DATABASE ? AS cold", (cold.as_uri() + "?mode=ro&immutable=1",))
print(*db.execute("""
    SELECT (SELECT count(*) FROM main.chat_sessions),
           (SELECT count(*) FROM main.chat_sessions JOIN cold.chat_sessions
            USING (clowder_session_id, native_session_id)),
           (SELECT count(DISTINCT inbox_id) FROM main.chat_requests),
           (SELECT count(*) FROM main.chat_outbound_events WHERE acked=0)
""").fetchone())
PY
```

四个数字依次是映射数、与冷备相同的映射数、已保存的不同工具轮次句柄数、待回传事件数。完整恢复和上述明确拒绝均应得到 `1 1 3 0`，工具接收第三轮并不保证执行成功。缺映射对照应为 `0 0 0 0`，没有新对话请求到达模型。

缺少原生数据或目录、模型绑定变化也可能阻止续聊。保留现场，核对原始备份和目标配置。重新演练前停掉本轮两侧，确认无副本在线，再从同一批完整冷备开始。最后停用并清理本轮临时服务、隔离目录与测试信任，只记录脱敏步骤、计数和结果，不公开备份、标识、私有路径或凭据。
