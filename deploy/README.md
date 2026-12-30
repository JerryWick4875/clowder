# Linux 部署

## 从本地包安装

目前没有正式版下载。请向打包者取得本地包及配套材料，或[从源码安装](../docs/self-hosting.md#从源码安装)。

本地包适用于与构建环境兼容的 Linux x86_64。准备 Bash、GNU coreutils、findutils、flock 和 Python 3.11+（含 ssl），无需 Git、Rust、Node.js 或联网。核对维护者提供的 `versions.json` 中的运行库和 glibc 要求。只使用可信来源的包和配套的 `deploy/` 目录，另从独立的可信渠道取得整个包的 64 位十六进制 SHA-256，勿从包旁的文件直接取值。安装器将在校验后运行包内三个程序检查兼容性。

以普通用户在 `deploy/` 的上一级目录执行。选择已存在、可信、可写的本地父目录和**尚不存在**的安装路径，不使用符号链接，安装期间不要并发修改相关文件。

```bash
CLOWDER="$HOME/clowder-local"
read -r -p '请输入独立取得的预期 SHA-256 ' expected
```

输入预期摘要并回车，再执行安装。

```bash
deploy/install.sh --prefix "$CLOWDER" --package ./clowder-linux-x86_64.tar.gz --sha256 "$expected"
```

安装器在同一父目录的私有临时目录核对外部摘要和目标架构，只解出允许的文件，再校验内部清单、摘要和程序启动情况。全部通过后一次移入安装路径。重复运行仅复用文件、权限和版本均一致的目录。退出码 0 表示已安装或复用，1 表示校验失败或路径冲突，2 表示用法错误。遇到错误先核对来源、摘要、运行库和目录权限。已有其他版本时另选新路径，不覆盖或升级。

记下 `printf '%s\n' "$CLOWDER"` 输出的安装根绝对路径。将配置、身份、证书及数据保存在安装根外。接下来可按[证书与启动 Server](../docs/self-hosting.md#证书与启动-server)准备可信 HTTPS 并启动服务，后续命令中的 `CLOWDER` 始终指向实际安装根。

## 局域网双入口

默认仍使用 HTTPS。若能接受同网人员读取或篡改密码、会话、邀请和工作指令的风险，请先限制路由和防火墙，不做公网发布、端口转发或反向代理。按[局域网 HTTP 工作台](../docs/self-hosting.md#局域网-http-工作台)初始化账号，选择纯 HTTP（不接设备）或双入口（浏览器 HTTP，Daemon HTTPS/WSS）。HTTP 下请在「会话」查看待办，没有系统通知。

双入口使用与安装版本匹配的 `deploy/` 目录。除安装依赖外，还需 OpenSSL 3 和可读的 `/proc`。从 `deploy/` 的上一级目录，用原普通账号执行。把 IP 换成本机回环或 RFC1918 私有 IPv4，两个端口可省略，默认值如下。

```bash
private="$HOME/clowder-self"
python3 -B deploy/serve-lan.py --prefix "$CLOWDER" --database "$private/clowder.db" \
  --tls-dir "$private/tls" --bind 192.168.1.20 --port 8080 --https-port 8443
```

- 用可信本地存储（ext2/3/4、XFS、Btrfs、ZFS 或 tmpfs），不要在易失存储留唯一副本。使用绝对路径，安装目录本人所有且他人不可写。数据库和 TLS 目录的父目录均在安装根外，限本人访问（0700），数据库为 0600。不要使用链接、目录别名或嵌套挂载。保证各级路径可信，无人并发改动。
- 脚本核对安装清单和摘要。首次在新目录生成仅用于该 IP 的一年期证书，目录 0700，只保留 0600 的 `ca.pem`、`server.pem`、`server.key`。不保留签发私钥和签名请求。重启核对并复用原件，不自动补齐或换证。只通过可信渠道交付公开的 `ca.pem`，独立核对摘要。浏览器和系统无需安装 CA。
- 进程直接切换到前台 Server，不注册服务。参数错误退出 2，准备失败退出 1。此后沿用 [Server 退出码](../apps/server/README.md#命令与退出码)与信号处理。数据库结构或账号异常、端口占用时两个入口都不会启动，已生成的材料保留。请核对安装版本、数据库、地址和端口，保留旁文件，不要重新初始化。端口必须是 1 到 65535 之间的不同整数。
- 证书报错时核对系统时间、权限和完整性。可用 `openssl x509 -in "$private/tls/server.pem" -noout -dates -ext subjectAltName` 查看有效期与 IP。不要跳过验证或退回纯 HTTP。材料缺失时优先从可信备份恢复整套原件。
- 到期前或地址变化时，等工作结束，依次停止 Daemon、Server。保留原件，改用新的 `--tls-dir` 路径启动，再向每个 Daemon 交付并核对新的公开 CA。HTTPS 地址和端口不变时保留身份，用新 CA 重启 `connect`。IP 或 HTTPS 端口改变后，原身份绑定旧地址，需撤销旧环境并用独立的新状态目录重新配对。仅更改端口无需换证。

部署回归可在构建工作区程序后运行 `python3 -B deploy/test-doctor.py -v -k lan_start`，依赖见[离线诊断](#linux-离线诊断)。

## 生成 Linux 离线包

在 Linux x86_64 上，用普通账号从可信的干净检出[完成源码安装](../docs/self-hosting.md#从源码安装)。打包还需要 Python 3.11+ 和 GNU binutils 的 `readelf`。只使用自己刚从当前提交构建的安装目录，打包时不要修改它。脚本会运行其中的 Server 和 Daemon 查询版本。配置、证书、身份和状态始终单独存放。

在同一源码目录执行以下命令。`CLOWDER` 指向上一步的安装根。输出须是安装根外的新路径，父目录已存在且可信，不使用符号链接。

```bash
CLOWDER="$HOME/clowder-$(git rev-parse HEAD)"
out="$HOME/clowder-package-$(git rev-parse HEAD)"
python3 deploy/package.py --prefix "$CLOWDER" --output "$out"
cat "$out/versions.json"
(cd "$out" && sha256sum --strict --check clowder-linux-x86_64.tar.gz.sha256)
```

- `clowder-linux-x86_64.tar.gz` 直接包含 `bin/` 下的三个程序、`web/index.html` 与它引用的 JS、CSS，系统提醒脚本 `web/reminders/worker.js`，主屏安装用的 `web/manifest.webmanifest`、`web/clowder-192.png`、`web/clowder-512.png`，以及安装清单 `manifest.json` 和 `SHA256SUMS`。安装清单及文件内容与源码安装一致。
- `versions.json` 记录目标平台、动态库名、按必需符号计算的最低 glibc 版本、提交号、协议和数据库版本。三个程序的版本取自该提交的 `Cargo.lock`，Server 和 Daemon 另用 `--version` 交叉核对。Web 以提交号标识。目标系统需要兼容构建环境，提供这些库及相应版本的符号。
- `clowder-linux-x86_64.tar.gz.sha256` 记录整个包的 SHA-256。交付时通过独立的可信渠道传递预期摘要，单凭包旁的摘要文件无法确认来源。

脚本核对安装清单、文件范围和摘要，在输出父目录的私有临时目录内写包并逐项读回校验，通过后一次移入目标路径。退出码 0 表示已完成，1 表示检查或打包失败，2 表示用法错误。出错时检查构建环境或重新从同一提交安装。命令只在本地生成文件，不上传或发版。

## systemd 用户服务

源码或离线安装后，用与安装版本匹配的源码目录，按[自用启动说明](../docs/self-hosting.md#systemd-用户服务)分别启用 [Server](clowder-server.service.in) 和 [Daemon](clowder-daemon.service.in)。`render-service.py` 只读取模板并向标准输出写入单元，不注册服务。

回归测试**仅限隔离虚拟机的临时普通账号**，需要运行中的 systemd 用户管理器、可读的本用户服务日志、空闲的回环端口 8443、Python 3.11+ 和 OpenSSL 3。把本次安装根传给 `python3 deploy/test-services.py --isolated-user "$CLOWDER"`。测试校验安装摘要，在临时目录创建独立证书、账号和配对身份，加载随机命名的用户单元并执行 `daemon-reload`、启停和重启，结束时停掉并移除测试单元。不要在日常账号下运行。

## Linux 离线诊断

从与安装版本匹配的源码目录，用原系统账号运行 `deploy/doctor.sh`。需要 Python 3.11 及以上（含 ssl）、支持 openat2 的 Linux 和 /proc。只检查可信的安装目录。使用本地包时，先确认来源并核对独立取得的整包摘要。脚本先逐项比对 `SHA256SUMS`、清单和目录，再运行安装的 Server、Daemon 核对协议和版本。CLI 没有版本入口，只检查可执行权限和摘要。清单能发现混装或损坏，无法证明发布者身份。

## 生成 Server 冷备

先按[停写并分开保存](../docs/self-hosting.md#停写并分开保存)核对两侧同步完成、没有在途任务、进程全部退出且不会自动重启。**只有亲自确认后才能传 `--confirm-stopped`**。脚本不会停止服务，检查文件也无法证明停写。保持安装、源数据和输出父目录可信且无人改动。

在 Server 所在的 Linux 上，用原账号从匹配版本的源码目录执行。除离线诊断的依赖外，需要 OpenSSL 3 和能创建隔离挂载与网络命名空间的 bubblewrap。`CLOWDER` 指向原可信安装根。三个参数均用绝对路径，数据目录与输出父目录须本人所有、他人不可写，使用本地 ext2/3/4、XFS、Btrfs、ZFS 或 tmpfs。不要使用链接、嵌套挂载或目录别名，不要在易失存储上留唯一一份备份。

```bash
copy="$HOME/clowder-cold-server-01"
python3 -B deploy/backup.py --role server --prefix "$CLOWDER" \
  --data "$HOME/clowder-self" --output "$copy" --confirm-stopped
```

`--output` 必须不存在，且在安装根和源目录外。只取数据目录下的 `clowder.db`、`server.pem` 和 `server.key`。数据库与私钥限本人访问（0400 或 0600）。使用独立的服务私钥，不能与签发用 CA 共用。脚本在本机核对单把未加密 PEM 私钥与首张服务证书相配，拒绝标明 CA 或证书签发用途的首张证书。这一步不判断信任链和有效期。签发私钥另行离线保管。

脚本只在本机写入受限临时目录，在隔离环境中只读运行 `doctor.sh`，复查源文件与旁文件后才生成 `$copy/server/`。目录 0700，文件 0600。退出 0 时记录输出的提交号、协议和库版本。退出 2 时核对参数和停写确认，退出 1 时核对原件、空间、挂载工具及版本。保留原件和已有备份，不要删除旁文件或使用失败残留。备份包含私钥，不上传。

恢复时保持旧身份停机，按[先诊断，再用副本恢复](../docs/self-hosting.md#先诊断再用副本恢复)用同一版本在隔离目录恢复。续聊还需另存同一停写时点的 Daemon 状态、实例根和工作区。

## 生成 Daemon 冷备

先按[停写并分开保存](../docs/self-hosting.md#停写并分开保存)结清在途任务与回传，停下两侧服务、工具子进程和所有工作区写入者，确认不会自动重启。无法确认就停止。脚本不会停止进程，`--confirm-stopped` 是操作者的确认。整个过程中，安装、输入、输出父目录和挂载须可信且无人改动。

在 Daemon 所在的 Linux 上，用原系统账号在匹配版本的源码目录运行。需要[离线诊断](#linux-离线诊断)的依赖、可隔离网络与挂载的 bubblewrap 和 GNU coreutils 的 `mv`。沿用上面 Server 冷备的本地文件系统要求。以下示例只选一个实例及一个实际工作区，用在 Web 校验过的规范绝对路径。

```bash
copy="$HOME/clowder-cold-daemon-01"
python3 -B deploy/backup.py --role daemon --prefix "$CLOWDER" \
  --data "$HOME/clowder-self" --instance opencode-work \
  --workspace "$HOME/clowder-self/work" --output "$copy" --confirm-stopped
```

- `--data` 下须有原来的 `daemon-state/`（0700，含唯一的 `identity.json` 和已初始化的 `chat.sqlite`，两文件均为 0600）、`instances.json` 和公开的 `ca.pem`。脚本核对身份文件的名称、类型、权限与大小，原样复制，不解析凭据。操作者须核对这份身份与账号、HTTPS 地址及聊天库的对应关系。
- 先校验整份实例声明，再按唯一的 `id` 取实例 `root`。`--workspace` 须为其 `allowed_directories` 之一或其下的实际工作目录。状态、实例根和工作区整棵复制，须彼此分开，不得包含其他实例根或另列的工作区。除下述 Hermes 运行项外，不能有链接、嵌套挂载或特殊文件。同一文件系统上的目录请使用同一挂载路径，若从不同挂载位置访问，脚本无法排除重叠，会在复制前停止。确认这些目录内都可以备份，含隐藏文件。目录和文件须本人所有，数据目录、实例根、工作区与输出父目录须他人不可写。
- 对明确声明 `tool: "hermes"` 和 `hermes_installs_read_only_link` 的实例，脚本只在实例根的 `hermes-sessions/s-<32 位小写十六进制数>/home/.hermes/` 下跳过两种运行项。其一是目标与适配器根据声明生成的规范路径逐字一致的 `installs` 符号链接，其二是确认已停用的 `gateway.sock` 套接字。仍会复查两项，类型不符、网关活动或状态不明时停止。原生会话和记忆照常复制。安装依赖目录须与备份源及冷备分开，恢复前在原路径准备好依赖，由适配器启动时重建链接。
- `--output` 选安装、数据、实例和授权工作区以外的全新路径。退出 0 表示已在隔离环境只读诊断 Daemon 副本并复查源文件。按双系统恢复示例的布局生成 `daemon/`、`native/` 和 `work/`，目录 0700，文件只保留本人权限。仅在私下查看 `$copy/restore.json`，按其中记录的原路径、账号 UID、实例、程序和版本核对。退出 2 时核对参数与停写确认，退出 1 时检查路径、权限、旁文件、版本、空间与隔离条件。保留原件和旧备份，不删除旁文件。
- 副本含身份、聊天记录、工具私有数据、工作区内容和完整的实例声明。单独离线保管，不上传。不会沿配置引用收集其他实例、其他工作目录或外部密钥环境文件。多个目标须分别执行并保留同一停写时点的整组副本。单独保护并准备外部配置、模型授权和工具程序。

[按同版本恢复](../docs/self-hosting.md#先诊断再用副本恢复)时保持旧身份停机，隔离网络，在新环境中用独立目录复现原路径。相同身份只能上线一份，禁止在备份上启动程序。诊断通过不能保证续聊，仍需原 Server 数据、工具和模型绑定。

## 切换前只读预检

`upgrade.py` 只接受协议和两个库版本一致的安装。当前清单为协议 1、Server 12、Daemon 5。任一库结构不同都会停止预检。需要单独升级数据库时，按[从冷备升级两侧数据库](../docs/self-hosting.md#从冷备升级两侧数据库)执行，不要改动原安装或冷备。

只在隔离环境用合成数据演练。分别在 Server 和每个 Daemon 所在的机器上，按上文安装两个可信的不同提交，保留原安装和配套源码。核对各自的独立摘要。先[停写并分开保存](../docs/self-hosting.md#停写并分开保存)，确认两侧同一停写时点的 `backup.py` 都成功。保留原账号、绝对路径、工具环境和每份冷备的版本记录。不要拿在线目录代替冷备。

在含此预检脚本的可信源码目录运行。沿用原安装根 `CLOWDER`，把 `candidate` 设为候选安装根，`copy` 设为本机备份时的 `--output` 目录。三者用互不重叠的绝对路径，保持无人改动。需要[离线诊断](#linux-离线诊断)的依赖和 bubblewrap。

```bash
role=server  # 在 Daemon 所在账号下改为 daemon
bwrap --unshare-net --ro-bind / / --ro-bind "${copy:?}" "$copy" \
  python3 -B deploy/upgrade.py --role "$role" --current "${CLOWDER:?}" \
  --candidate "${candidate:?}" --backup "$copy"
```

- 两套安装分别检查完整清单和摘要、程序协议、两个库版本，再各自检查同一只读冷备的角色配置、凭据元数据和实际数据库结构。Daemon 还检查恢复记录、实例根与工作区的目录和权限。多个实例或工作区逐份检查。
- 退出 1 时停止，按最后的项目检查挂载、权限、版本或损坏的副本。退出 2 时检查用法。原服务、安装和数据均不由脚本改动。缺备份就重新停写制作，不删除旁文件，不改库版本。
- 退出 0 只代表本机所选角色通过。脚本不读私钥和身份文件正文，不验证工具数据内容，也不能证明备份时间或跨机身份一致。须人工比对备份时的记录、两侧输出的两组提交号和停写时点。任一处缺失、不符或无法确认都不要切换。全部核实后按[更换版本与回退](../docs/self-hosting.md#更换版本与回退)手动演练。

## 准备冷备

[双系统重启与同版本恢复](../docs/self-hosting.md#双系统重启与同版本恢复)给出了停写顺序、分角色复制命令和原会话续聊的验证步骤。续聊失败时，[按请求核对第三轮](../docs/self-hosting.md#按请求核对恢复后的第三轮)，区分提交结果、执行终态和原生映射。

先确认没有在途任务，停止所有写入进程，将对应角色的数据库、状态及配置目录整体复制到独立位置，再以只读方式挂载副本。以下示例假定已分别准备好两个挂载点。**传入 `--offline-snapshot` 或 `check-db --snapshot` 即声明已经停写并独立复制。** 挂载只读无法证明源数据停写，严禁使用在线目录的只读别名。不要在检查期间改动副本或安装目录。

每次选择一个角色，安装根与冷备目录分开。配置和状态参数使用同一冷备挂载内的绝对路径。不要使用符号链接、硬链接或嵌套挂载。

```bash
prefix="$HOME/clowder-build"
server=/mnt/cold-server
deploy/doctor.sh --role server --prefix "$prefix" --offline-snapshot "$server" \
  --cert "$server/server.pem" --key "$server/server.key"

daemon=/mnt/cold-daemon
deploy/doctor.sh --role daemon --prefix "$prefix" --offline-snapshot "$daemon" \
  --ca-cert "$daemon/ca.pem" --instances "$daemon/instances.json" --state-dir "$daemon/state"
```

- Server 检查冷备目录下的 `clowder.db`，私钥限本人读取（0400 或 0600）。
- Daemon 检查 `--state-dir` 下的 `identity.json` 和 `chat.sqlite`，目录 0700、文件 0600。状态目录可以就是冷备目录。只有已经配对且尚未首次连接时，才可加 `--before-first-connect`。身份文件元数据和其他检查都通过、确实缺少聊天库且没有旁文件时，报告“未初始化”，不创建数据库。
- 公开证书检查 PEM 格式。私钥和身份文件只查元数据，不验证凭据内容或证书与私钥是否匹配。实例配置中的工具和工作目录按当前机器上的路径检查权限，显式账号须匹配当前用户。不会读取工具配置正文、启动实例、联网探测或重新配对。
- 只看安装产物时运行 `deploy/doctor.sh --role server --prefix "$prefix"`。未提供冷备时数据库报告“未检查”。

## 结果与复查

退出码 0 表示所选角色通过，含上述明确的首次连接例外。1 表示缺失、不可读、不兼容或无法验证。2 表示参数错误。按输出项目核对路径、账号、权限和版本，修正来源后重建副本。出现 `-journal`、`-wal`、`-shm` 或 WAL 文件头时须重新确认停写和备份一致性，不要手动删除旁文件。

遇到上级目录缺失、类型错误或无法遍历时，按提示核对安装目录或冷备目录的每一级路径和执行权限。程序启动失败或超时时，提示会标明程序和子命令，不回显私有路径或子进程的原始错误。

单独核对数据库可用 `"$prefix/bin/clowder-server" check-db --snapshot "$server/clowder.db"` 或 `"$prefix/bin/clowder-daemon" check-db --snapshot "$daemon/state/chat.sqlite"`。两者都先核对只读挂载，再使用本程序的结构校验，不执行恢复或迁移。

本地回归需 OpenSSL 和可创建隔离挂载命名空间的 bubblewrap。在仓库根运行 `cargo build --workspace --locked`，再运行 `python3 deploy/test-doctor.py -v`。测试使用临时目录，不需要真实凭据或主机挂载变更。
