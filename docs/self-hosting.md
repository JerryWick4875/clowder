# Linux 快速开始

用普通账号在同一台 Linux x86_64 机器上打开两个 Bash 终端。终端一运行 Server，浏览器通过 `https://127.0.0.1:8443` 登录。终端二运行 Daemon，接入这个系统账号下的工具。只试登录可以在第 3 步结束。

## 1. 选择一种安装方式

在终端一安装，成功后留在这个终端。当前只支持本地交付，没有正式版下载。安装器不会注册服务或自动更新。

- **有本地包**　按[本地包安装说明](../deploy/README.md#从本地包安装)核对运行库、可信来源和独立取得的整包 SHA-256，离线安装。看到「已安装」或「复用现有」后返回这里。校验失败就停下，重新核对交付材料或换新路径。
- **没有包**　按[从源码安装](#从源码安装)构建。确认清单和文件校验均通过再继续。

两种方式都用 `CLOWDER` 指向实际安装根。记下 `printf '%s\n' "$CLOWDER"` 输出的绝对路径，终端二还要用。证书、数据库、身份和配置均放在安装根外。不要将密码、私钥、邀请代码或工具凭据放进仓库、网址、命令行参数或日志。

默认使用 HTTPS。想通过内网 IP 直接访问，免去浏览器安装证书的步骤，可选择[局域网 HTTP 工作台](#局域网-http-工作台)。

## 证书与启动 Server

**2. 准备可信 HTTPS。** 以下示例使用新的私有目录。若 `$HOME/clowder-self` 已存在，请先停下，避免覆盖原有证书或状态。

```bash
umask 077
mkdir -m 700 "$HOME/clowder-self" && cd "$HOME/clowder-self" &&
mkdir daemon-state work opencode-instance &&
printf '示例内容 %s\n' "$(date +%s)" > work/example.txt
```

上一步报错就停下，确认目录新建成功后再继续。已有适用于 `127.0.0.1` 的受信证书时，在此准备 `server.pem`、`server.key` 和签发它的 `ca.pem`，跳过生成命令。也可以用 OpenSSL 3 生成仅供本次体验的证书。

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

运行 `openssl verify -CAfile ca.pem -verify_ip 127.0.0.1 server.pem`，应显示 `server.pem: OK`。失败时检查签发链、有效期和证书中的 IP。若使用临时 CA，请在测试浏览器的证书设置里手动导入并信任自己生成的 `ca.pem`，私钥留在本机。Clowder 不会自动添加信任。

**3. 创建内置账号并登录。** 在终端一运行以下命令，按提示无回显输入两次密码（至少 8 个字符）。

```bash
"$CLOWDER/bin/clowder-server" init --database ./clowder.db --username admin
```

看到「已初始化本机账号 admin」后启动服务，保持终端一运行。提示已有账号时沿用原账号，其他错误先核对[密码要求和数据库路径](../apps/server/README.md#本机首次初始化)，不要删库。

```bash
"$CLOWDER/bin/clowder-server" serve \
  --database ./clowder.db --bind 127.0.0.1 --port 8443 \
  --cert ./server.pem --key ./server.key --web-dir "$CLOWDER/web"
```

在本机浏览器打开 `https://127.0.0.1:8443`，应直接看到登录页。打不开先检查终端一的端口、证书和 Web 目录报错。证书告警请返回第 2 步，不要跳过验证。使用 `admin` 和刚设置的密码登录，看到对话页即可。登录失败时核对账号和服务使用的数据库，遇到限流按提示稍后再试。

## 首次配对

**4. 邀请、认领和批准。** 在 Web 新会话里点「配对设备」，也可从顶栏「环境与配对」进入（窄屏先点「管理」）。核对服务地址，点「创建接入邀请」。邀请代码只显示一次，创建失败按页面提示重试。用目标系统账号在终端二运行下面的命令，输入第 1 步记下的安装根。

```bash
set +x
read -r -p '安装根绝对路径 ' CLOWDER
```

接着运行 `pair`。等出现邀请代码提示后粘贴代码并回车，输入不会回显。

```bash
{ read -rs -p '邀请代码 ' invite && printf '%s\n' "$invite"; } | \
  "$CLOWDER/bin/clowder-daemon" pair \
    --server https://127.0.0.1:8443 --ca-cert "$HOME/clowder-self/ca.pem" \
    --device "$(hostname)" --account "$(id -un)" --state-dir "$HOME/clowder-self/daemon-state"
```

终端二提示已登记候选设备后，在 Web 核对设备名与系统账号。相符才点「批准」，不符就拒绝。邀请过期或已用请重新创建。连接失败先核对服务地址和 `ca.pem`。等终端二显示「已配对运行环境」，此时目录显示「离线」是正常的。保留 `daemon-state/identity.json`，重启时直接连接。

## 配置 Daemon 与真实 OpenCode 实例

**5. 让运行环境上线。** 工具和模型服务需自备。在终端二用 `opencode --version` 确认已安装 OpenCode v2.5.x（本例用 2.5.1）。准备可访问的 LiteLLM 服务。在自己创建、仅本人可读的 `$HOME/.config/litellm/client.env` 中，按提供方说明分别写入 `LITELLM_API_KEY` 和 `LITELLM_BASE_URL`，每行一个 `名称=值`。

在终端二声明实例。工具、实例根和允许的工作目录都用绝对路径。下面用 `realpath` 解析安装时创建的链接，请核对它指向预期的 `opencode`。

```bash
cat > "$HOME/clowder-self/instances.json" <<JSON
{
  "instances": [{
    "id": "opencode-work",
    "tool": "opencode",
    "binary": "$(realpath -e -- "$(command -v opencode)")",
    "root": "$HOME/clowder-self/opencode-instance",
    "allowed_directories": ["$HOME/clowder-self/work"],
    "system_account": "$(id -un)"
  }]
}
JSON
```

在终端二用同一账号做[本地只读检查](../apps/daemon/README.md#连接前核对实例)。若检查失败，按提示修正后重试。通过仅说明本地声明和路径符合要求，模型要在连接后到 Web 校验。

```bash
"$CLOWDER/bin/clowder-daemon" check-instances --explain < "$HOME/clowder-self/instances.json"
```

记下以下命令输出的工作目录绝对路径。若工具找不到或配置文件加载失败，修正后再运行 `connect`。

```bash
realpath -e "$HOME/clowder-self/work"
set -a; . "$HOME/.config/litellm/client.env"; set +a
```

```bash
"$CLOWDER/bin/clowder-daemon" connect \
  --server https://127.0.0.1:8443 --ca-cert "$HOME/clowder-self/ca.pem" \
  --state-dir "$HOME/clowder-self/daemon-state" \
  --instances "$HOME/clowder-self/instances.json"
```

保持两个终端运行，Web 中原环境应变成「在线」。仍离线时查看终端二提示，核对配对时的地址、CA、状态目录权限和实例路径，详见 [Daemon 接入说明](../apps/daemon/README.md#配对与接入)。

## 发送第一条消息

**6. 校验目标。** 点「返回对话」，选择刚上线的运行环境和实例 `opencode-work`，粘贴第 5 步输出的绝对路径（不要直接填 `$HOME`），点「校验目录」。看不到实例或校验失败，检查实例配置、工具执行权限和允许目录。核对返回的目录，选择一个支持工具调用的模型，按提示选择思考强度。

首次校验目录成功但模型列表为空时，页面约 2 秒后自动复查一次。仍为空就检查该实例的模型提供方配置和登录状态，再点「重试读取模型」，无需重填目录。离线、校验失败、切换目标或关闭页面都会停止复查。复查不会自动选模型或发送消息。

**7. 发送并核对回复。** 用终端一准备的示例文件试聊。输入“请只读取当前目录的 example.txt，原样回复文件内容”，点「发送」。需要审批时先核对动作和路径。重连后若会话列表出现「待核对审批」，该项暂不计入可处理的待办。点开只会核对当前操作，确认可用后仍须自己决定。核对未通过可返回列表重试。

看到读取记录、回复与示例文件内容相符且本轮成功，才算完成。失败时按会话提示检查工具和模型服务。结果不明时先[核对原会话](../apps/web/README.md#正式入口)，不要重复发送。体验结束后等任务完成，先在终端二、再在终端一按 Ctrl-C，移除临时 CA 信任。

## 局域网 HTTP 工作台

**同网人员可能读取或篡改密码、登录会话、一次性邀请、文件和指令，甚至操作接入的设备。** 只在能承担风险的网络开启，限制路由和防火墙，只放行需要的设备。不要转发端口、使用代理或向公网发布。地址检查无法阻止端口转发。没有把握时沿用[可信 HTTPS](#证书与启动-server)。

完成第 1 步安装后，在配套 `deploy/` 的上一级目录运行。把示例 IP 换成 Server 本机实际的私有 IPv4。只允许 `10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16` 或回环 `127.0.0.0/8` 原址直连。手机上的回环地址指向手机自己。

```bash
umask 077
private="$HOME/clowder-self"
ip=192.168.1.20
```

首次使用时，新建私有目录并按提示输入两次密码。若已初始化，请把 `private` 指向原目录，跳过这一步。不要同时运行两个 Server 打开同一个库。

```bash
mkdir -m 700 "$private" &&
  "$CLOWDER/bin/clowder-server" init --database "$private/clowder.db" --username admin
```

### 只用浏览器，不接入设备

不需要证书。请确保当前终端没有设置 `CLOWDER_TLS_CERT` 和 `CLOWDER_TLS_KEY`。此模式不能配对或接入 Daemon。

```bash
"$CLOWDER/bin/clowder-server" serve --http --bind "$ip" --port 8080 \
  --database "$private/clowder.db" --web-dir "$CLOWDER/web"
```

### 用浏览器调度设备

改用下面的前台命令，同时启动 HTTP 工作台和 Daemon 所需的 HTTPS。需要 OpenSSL 3 和[配套部署工具](../deploy/README.md#局域网双入口)。首次启动请留出尚不存在的 `tls` 子目录，重启使用原命令。

```bash
python3 -B deploy/serve-lan.py --prefix "$CLOWDER" --database "$private/clowder.db" \
  --tls-dir "$private/tls" --bind "$ip"
```

两种模式都用浏览器直接打开 `http://192.168.1.20:8080/`，无需域名或给浏览器安装证书。每次打开或刷新先确认风险，再登录或恢复会话。留意页面上的明文提示。HTTP 使用同源 WS，与 HTTPS 独立登录和退出。点「会话」查看站内待办、处理提问和审批。HTTP 不提供系统提醒、后台推送、主屏安装、令牌管理或 CLI 设备授权。

双入口模式还需在目标设备接入 Daemon。

1. 从 Server 本机**只复制公开证书** `$private/tls/ca.pem`，通过可信渠道交给目标账号，在其私有目录中另用新文件名保存，例如 `$HOME/clowder-self/lan-ca.pem`。保留原有证书以便回退，换证时也不要覆盖旧文件。在 Server 运行 `sha256sum "$private/tls/ca.pem"`，在目标设备运行 `sha256sum "$HOME/clowder-self/lan-ca.pem"`，通过独立的可信渠道核对完整摘要和 HTTPS 地址。不要信任 HTTP 页面提供的证书或摘要，不要传输 `server.key`、账号数据库或 Daemon 身份。无需更改系统信任。
2. 在目标设备安装同版程序。按第 2 步的目录示例准备目标账号的 `daemon-state`、`work` 和 `opencode-instance`，若私有目录已存在，只新建缺少的子目录。无需手工签证书。在「环境与配对」核对地址，再创建邀请。邀请也经明文传输，只批准与预期设备和系统账号一致的申请。
3. 继续[首次配对](#首次配对)和[配置 Daemon](#配置-daemon-与真实-opencode-实例)。把 `pair` 和 `connect` 两处的参数都换成 `--server https://192.168.1.20:8443 --ca-cert "$HOME/clowder-self/lan-ca.pem"`，按实际地址和文件位置填写。Daemon 仍验证 TLS，通过 HTTPS 和 WSS 接入。已在原地址配对的设备保留原状态，直接运行 `connect`。

打不开时先检查实际 IP、端口、防火墙和代理设置。设备离线时检查是否用了双入口、HTTPS 地址和匹配的 CA。[证书轮换与启动排错](../deploy/README.md#局域网双入口)说明了端口冲突、地址变化和证书过期时如何处理。

关闭明文入口前先在各浏览器退出 HTTP 会话，等任务完成，依次停下 Daemon 和 Server。按[可信 HTTPS 方式](#证书与启动-server)重启。仅停服务不会撤销现有会话，如怀疑泄露，还要处理受影响的凭据。

## 从源码安装

准备 Git、Bash、GNU coreutils、findutils、diffutils、tar、flock、C 编译工具链、Rust 稳定版、Node.js 24.15+（24.x）、npm 11 及构建所需的依赖。在可信、干净的 Git 仓库根目录执行。选择已存在、可信且可写的本地父目录，安装目录名可含空格。

```bash
CLOWDER="$HOME/clowder-$(git rev-parse HEAD)"
deploy/install.sh --prefix "$CLOWDER"
cat "$CLOWDER/manifest.json"
(cd "$CLOWDER" && sha256sum --strict --check SHA256SUMS)
```

安装器只构建当前 Git 提交，未提交的改动不参与。它在临时目录解包源码，用 `Cargo.lock` 和 `package-lock.json` 构建，Rust release 缓存留在源码树的 `target/install-<提交号>/`。首次安装到空目录或新路径，先校验再整目录发布。重复执行会重新构建，内容完全一致时复用。构建失败、产物有差异、路径为符号链接或同一父目录正在安装时返回非零。保留原目录，排除原因后重试，或另选新路径。可用 `deploy/test-install.sh` 在隔离临时目录做安装冒烟测试。

`bin/` 中是 `clowder-server`、`clowder-daemon` 和 `clowder-cli`，Web 入口是 `web/index.html`。`manifest.json` 记录完整提交号、协议版本（当前 1）、Server 数据库版本（12）和 Daemon 聊天库版本（5）。`SHA256SUMS` 覆盖清单、三个程序和所有 Web 文件，可检查损坏或混装，不能证明发布者身份。不要把配置、数据库、证书、私钥、身份或 CLI profile 放在安装目录内。

[继续准备 HTTPS](#证书与启动-server)或[制作本地离线包](../deploy/README.md#生成-linux-离线包)。

## 更换版本与回退

仅在隔离环境用一次性副本试用。保留原安装、原数据和两侧冷备。全程禁止两个相同身份同时上线。以下步骤只适用于同结构构建。跨结构预检会拒绝切换。单独升级数据库见[从冷备升级两侧数据库](#从冷备升级两侧数据库)。

1. **确定回退点。** 在原会话告诉工具一个随机标记，确认本轮成功。记下原环境、会话和历史。将候选版本另装到新目录，保留原安装根。按[停写并分开保存](#停写并分开保存)做两侧冷备，逐份做[切换前只读预检](../deploy/README.md#切换前只读预检)。必须核实两侧安装对应、协议及两端库结构一致，且冷备完整配套。失败就停下，保留原件。
2. **试用。** 确认原服务、工具进程和自动拉起都已停用。按[先诊断，再用副本恢复](#先诊断再用副本恢复)在隔离环境复制出全新的可写目录，复现原路径。两个终端分别把 `CLOWDER` 指向候选安装根，沿用原参数，先启动 Server 的 `serve`，再启动 Daemon 的 `connect`。不要执行 `init` 或 `pair`。重新登录，核对只有原来的设备，原会话历史一致。可在原会话发一条仅用于试用的消息并等到成功。
3. **回退。** 结清任务后先停 Daemon 再停 Server，确认旧身份不会自动上线。切换后的消息和文件变化**不在回退点内**。需要保留时将试用结果另存，不混入原冷备。在另一套全新隔离目录，从同一停写点的原冷备重新诊断并复制。两端都把 `CLOWDER` 指回原安装，按上述顺序启动。重新登录，核对原历史仍在、试用消息不在，等原模型就绪后在原会话追问标记，不在问题中给出答案。回答正确且本轮成功才算续聊通过。不要用原程序打开试用后的库。

## 从冷备升级两侧数据库

这是一次独立的 Linux 离线操作。先用原程序[停写并分开保存](#停写并分开保存)，按原版本诊断两侧同批冷备，确认无在途任务。保留原安装、所有原数据和冷备。试用只用隔离的合成副本。不要把活动目录或其只读别名当作冷备。常规启动、诊断和切换预检均不执行升级。

在 Server 一侧，用原账号设置 `copy` 为已核对的 v8、v9、v10 或 v11 冷备根，`candidate` 为另行安装并核对过的 v12 版本。把 `work` 放在两者和原数据目录之外，路径均用无链接的绝对路径。使用本人独占的本地存储，为副本和回滚日志留足空间。保持这些目录和挂载无人改动。逐步执行，任何一步失败即停止。

```bash
work="$HOME/clowder-v12-trial"
mkdir -m 700 -- "$work"
bwrap --unshare-net --ro-bind / / --bind "$work" "$work" \
  "${candidate:?}/bin/clowder-server" migrate-db \
  --snapshot "${copy:?}/server/clowder.db" --output "$work/server"
bwrap --unshare-net --ro-bind / / \
  "$candidate/bin/clowder-server" check-db --snapshot "$work/server/clowder.db"
```

`migrate-db` 只读取冷备中的数据库。带旁文件、WAL、其他版本、结构或完整性异常都会停止。它在私有暂存目录内以单个事务补齐缺少的表、改版本并校验，完成后才整体发布到尚不存在的输出目录。退出 0 且只读复查通过后，核对原冷备内容、权限和目录项未变。新目录为 0700，库为 0600。v8 升级时同时增加空的会话整理表，原有根会话默认无标题、未置顶、未归档，修订为 0。v9 升级时保留原有整理信息与修订号。这两个版本升级后均没有已设置的提醒。v10 和 v11 升级时保留提醒和修订。v11 还保留原有 Bot 记忆选择，较早版本没有记忆选择。旧会话仍用原配置。

v12 在同一库中增加空的开发任务表，不会从旧记录生成任务或授权。试验库（−548）不能升级。恢复 v12 冷备时直接用匹配版本检查，勿再次升级。启动时未结算的开发操作保留在原请求下，标为待核对，不自动重试。

在 Daemon 一侧，已有 v5 的直接核对并恢复同批冷备，跳过以下迁移命令。仅 v4 需要升级。使用同一停写点的 v4 冷备，分别把 `copy` 和 `candidate` 设置为该机冷备根与新版安装根。以下命令只生成 v5 聊天库。原生会话绑定和待回传记录必须同时保留。

```bash
work="$HOME/clowder-daemon-v5-trial"
mkdir -m 700 -- "$work"
bwrap --unshare-net --ro-bind / / --bind "$work" "$work" \
  "${candidate:?}/bin/clowder-daemon" migrate-db \
  --snapshot "${copy:?}/daemon/daemon-state/chat.sqlite" --output "$work/daemon-state"
bwrap --unshare-net --ro-bind / / \
  "$candidate/bin/clowder-daemon" check-db --snapshot "$work/daemon-state/chat.sqlite"
```

验证成功后，向新目录另行复制同批的 `identity.json` 并保留原权限。恢复实例目录时保留 `hermes-memories/`，不得混用不同停写点的数据。使用与原库结构一致的备份工具。包含 [#494](https://github.com/JerryWick4875/clowder/issues/494) 修复的版本会核对并跳过指定 Hermes 会话目录中与声明完全相符的 `installs` 链接和已停用的 `gateway.sock`。按[备份说明](../deploy/README.md)在原路径另备安装依赖。其他链接、特殊文件或嵌套挂载仍会阻止备份。任何一侧无法生成完整冷备时停止升级，保留原目录和原安装。

- **失败或中断**　退出 2 时修正参数，退出 1 时核对版本、空间、权限、挂载和冷备。若进程异常中断，可能留下 `.clowder-migrate-*` 暂存目录或已完整发布但未确认的输出。隔离这次的整个 `work`，不启动、不接续，不删除日志文件。复核原冷备后另选全新目录重试。
- **隔离恢复**　将同批的 Server 证书和私钥以原权限另行复制到新库旁。在新版本配套源码下，用 v12 安装只读诊断该目录，配套使用 Daemon v5 聊天库和同批备份。协议仍为 1。按[先诊断，再用副本恢复](#先诊断再用副本恢复)另复制到新的可写目录，沿用原身份与地址。检查账号、配对和历史，不重新初始化或配对。只有一份身份可以上线。
- **回退**　先停两侧写入，另存需要保留的新增数据。用原安装和原版本配套源码，从原停写时点的两侧冷备恢复到新目录。后续变化不在回退点内。另行核对切换后的在途操作和外部结果，避免重复执行。不要向原库写回、修改版本号或用 v8、v9、v10 或 v11 程序打开 v12 库。

## systemd 用户服务

如需关掉终端后继续运行，可用 systemd 用户管理器分别托管两个角色。每台机器都在原系统账号下操作，先完成相应的初始化或配对。等任务结束，停止这个角色的前台进程，确认没有其他进程使用同一数据库或身份。不要运行两份相同身份的 Daemon。

从匹配安装版本的源码目录，用 Python 3.11+ 生成所需的单元。下面每次安装一个角色。脚本只输出文本，示例先验证再创建新文件。已有同名单元（含其他搜索路径中的单元）时先停止操作，用 `systemctl --user cat clowder-server.service` 或对应 Daemon 名称检查来源。

```bash
(
  set -eu
  umask 077
  role=server  # 在运行环境所在账号下改为 daemon
  : "${CLOWDER:?请先设置实际安装根}"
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

- [完成首次对话](#发送第一条消息)后，再继续提问，确认仍沿用同一 Clowder 会话。关闭当前浏览器后，用另一个独立浏览器登录应能从列表找回同一会话、历史与结果。
- 如需验证真实审批交互：先完成一次目标选择，让真实 `opencode serve` 启动并生成隔离实例目录。停止 `connect`（Ctrl-C），用最近生成的当前模型实例目录创建隔离配置（首次只校验一个模型时只有一个目录；目录名由实例 id 与所选模型决定）：

  ```bash
  INST=$(ls -dt "$HOME/clowder-self/opencode-instance"/chat-opencode-work-* | head -n 1)
  test -d "$INST" && mkdir -p "$INST/config/opencode" &&
  (set -C; printf '%s\n' '{"permission":{"bash":"ask"}}' > "$INST/config/opencode/opencode.json")
  ```

  重新运行上面的 `connect` 命令并再次校验目录，再请模型用 `bash` 执行 `pwd`。出现审批时，在第二个独立浏览器中查看待办卡片，核对命令和路径后再决定是否「仅允许这一次」。遇到「待核对审批」按[首次对话](#发送第一条消息)处理。验证后只删除本次新建的配置文件并重启 `connect`。
- 正常退出时分别终止 `clowder-daemon` 与 `clowder-server`；需要清理时删除 `$HOME/clowder-self`（数据库、证书、Daemon 状态与临时工作目录），并把临时 CA 从浏览器/系统信任库移除。不要把 `clowder.db`、`identity.json`、密钥环境文件或邀请代码提交到仓库。

## 多个运行环境与两套独立系统

同一个 Server 可以接入多个 Daemon。同机双 Daemon 可验证多个运行环境的调度。验证独立重启与恢复时需要两套独立系统。

- 本机双 Daemon：为每个 Daemon 使用独立的 `state-dir`、`instances.json`（实例根目录、允许目录）、模型凭据环境和不同的设备显示名 `--device`（如 `workstation` 与 `workstation-b`），分别完成一次配对和 `connect`。设备名和系统账号用于人工核对，每次成功配对得到独立的运行环境标识。配对后的 `connect` 不再接受 `--device`，身份随各自 `state-dir`，因此同一个 `identity.json` 不能被两个进程共用。
- 第二套系统：Server 的 `--bind` 和证书 SAN 使用可信局域网地址，只向可信网络开放。浏览器和 Daemon 用该地址访问。在第二套系统安装同一版产物，复制公开的 `ca.pem`，只启动 Daemon，使用该机自己的 `instances.json`（绝对本地路径、真实 `opencode` 与该机系统账号）和模型凭据环境；不要复制 `ca.key`、`server.key`、数据库、Daemon 身份或 token。把 `pair` 和 `connect` 的 `--server` 都改为实际的 HTTPS 地址。
- 检查上线情况：所有 Daemon 启动后，Web「环境与配对」页（标题「运行环境」）应显示全部环境在线；再回到对话页『目标选择』对每个环境执行一次目录校验，确认返回规范目录和真实模型目录。模型列表为空时按[首次对话](#发送第一条消息)中的提示复查。
- 清理时可分两层检查：先在各机停止并禁用 Server/Daemon（前台进程用 Ctrl-C 退出；若以用户级服务单元运行，用 `systemctl --user disable --now <单元名>`），再删除本次验收使用的运行目录（数据库、证书、状态目录、实例根和临时工作目录）并移除临时 CA 信任；不要把数据库、`identity.json`、密钥或邀请码提交到仓库。

运行检查与脱敏验收记录见仓库 PR #49 评论；截图和证据只使用临时账号、临时目录与合成示例文件。

## 双系统重启与同版本恢复

**能读到历史，只说明 Server 保存了这部分记录。** 续聊还依赖原运行环境身份、Daemon 中的会话映射、工具原生数据和原目标绑定。演练只用获准的独立测试账号与合成数据。所有备份留在各自系统的私有存储，不上传，不在两侧交换身份。不要在生产环境做演练。

准备两套能独立启动的 Linux 系统，可以用两台物理机，也可以在同一宿主机上运行两台虚拟机。每套系统使用自己的系统账号、网络配置、身份和数据目录。虚拟机各用独立磁盘，只重启测试来宾，保持宿主机运行。

### 建立对照并逐台重启

1. 在系统 A 运行 Server，在 B 运行 Daemon。记录实际拓扑，私下保存各自的系统账号和 UID、安装根、数据根、HTTPS 源地址、OpenCode 版本及原目标。两侧按上文安装同一套产物，分别核对完整提交号、协议与两个库版本，检查 `SHA256SUMS` 并比对两侧清单。保留可信的原安装包、摘要清单和对应源码。只看协议号无法判断是否同版。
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

在同版源码根目录，A 按[生成 Server 冷备](../deploy/README.md#生成-server-冷备)操作，B 按[生成 Daemon 冷备](../deploy/README.md#生成-daemon-冷备)显式选择实例和工作区，分别完成复制与只读诊断。成功后记下版本并保留各自的 `copy` 变量，跳到下方的保管说明。B 的原路径清单在 `$copy/restore.json` 内，只在本机私下核对。多个实例或工作区须在同一停写时点分别另存，恢复时只用一份对应的状态目录和身份。

不具备隔离挂载条件时，也可用下面的命令手动复制，再单独准备只读挂载进行诊断。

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

- A 的 `clowder.db` 保存账号、配对记录、Bot、已同步会话和历史。v12 还保留开发任务、会话整理信息、Bot 每日提醒、记忆选择及对应的修订信息。证书与私钥只留在 A。签发用的 CA 私钥另行离线保管，恢复服务不需要它。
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
