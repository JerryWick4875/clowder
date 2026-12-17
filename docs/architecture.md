# Clowder 整体架构

Clowder 让桌面、浏览器和手机共用一个自托管入口。用户选择 Bot 或工具实例后，工作在对应设备的系统账号下执行。关掉桌面应用或锁定手机都不会取消会话。

工作台用 TypeScript 和 React 开发，使用 Vite 构建。桌面端采用 Electron，手机可直接通过浏览器访问或安装为 PWA。Server、Daemon 和 CLI 使用 Rust。

## 连接与部署

下图用三台设备举例。带箭头的线表示连接由哪一端发起，建立连接后双方都可收发消息。

```mermaid
flowchart TB
    clients["桌面端 · 浏览器 · 手机"] --> server["Server · 自托管中心服务"]
    server --- db[("中心 SQLite")]
    daily["工作机 · 日常账号的 Daemon"] --> server
    linux["Linux · 执行账号的 Daemon"] --> server
    windows["Windows · 助理账号的 Daemon"] --> server
    daily --- a["本地 SQLite · 本机工具"]
    linux --- b["本地 SQLite · Codex · agy 实例 A 和 B"]
    windows --- c["本地 SQLite · 桌面工具 · ADB"]
```

每个运行环境由设备和系统账号共同确定，分别运行 Daemon。同一运行环境可以配置多个工具实例。例如，Linux 上两个 agy 账号可以分别选择。若需要系统级隔离，应分别使用受限的运行环境。仅分开配置目录无法限制进程读取其他目录。

用户使用内置账号密码或自选的 OIDC 身份服务登录 Server。首次接入运行环境时，用户通过一次性邀请配对 Daemon，核对设备和系统账号。以后换手机只需登录 Server。撤销某个运行环境的身份时，其他环境仍可使用。

Client 和 Daemon 主动向 Server 发起 HTTPS 请求并建立 WebSocket 安全连接。历史查询和文件传输使用 HTTPS，实时输出、终端交互、调度和审批走 WebSocket。重连时补发缺失事件，无法补齐时重新获取快照。

## 职责与数据

| 组件 | 负责什么 | 用户换设备后 |
|---|---|---|
| Client | 展示会话、工作台和待办，接收用户输入 | 新客户端从 Server 恢复可见内容，无需逐台连接设备 |
| Server | 管理全局设备和 Bot 目录、会话关联、消息、委派与审批决定 | 任一客户端都能找到同一条待办，查看最新同步进度 |
| Daemon | 启动和管理工具进程，访问对应账号的文件、终端与开发服务，记录实际执行结果 | 原进程留在原运行环境，客户端可以重新查看或继续会话 |

Server 和各 Daemon 分别持有本地 SQLite 数据库。工作文件和工具凭据保留在运行环境内。中心可以读取同步给它的会话内容，部署时应将中心主机纳入信任范围。

## 从手机发消息到电脑接手

1. 用户在手机找到运维 Bot。Server 根据 Bot 配置定位运行环境，将请求发给对应的 Daemon。Bot 管理的路由器可以是另一台设备。
2. Daemon 启动或继续工具会话，把进度和需要用户处理的请求回传给 Server。手机离开后，电脑可以打开同一会话。
3. 如果需要批准修改，Server 保存用户的决定，Daemon 核对当前请求并回报实际结果。用户同意与操作成功是两件事。
4. 如果 Server 暂时失联，已获准的本地工作可以继续。需要新批准的步骤等待或按工具规则超时。重连后先核对进度，不能确认结果的操作保留待核对状态。

## 从命令行委派到另一台设备

例如，工作机上的 agy 要请 Linux 服务器上的 Codex 检查一份修改。

1. agy 通过 Clowder 的 MCP 工具查询可用实例，选择目标。用户也可以用 CLI 发起同样的请求，外部服务则可调用 HTTP API。
2. Server 使用同一套调度逻辑核对来源、目标和权限，记录这次委派，将请求发给 Linux 上对应系统账号的 Daemon。
3. Daemon 通过适配器启动独立的 Codex 会话。用户可以从工作台打开该会话，根据工具能力补充指令或回答提问。
4. 结果回传到 Server。父会话仍在等待时可以直接收到结果。外部 CLI 已退出时，用户仍可在工作台查看子会话。

适配器负责在运行环境中操作 Agent 工具。MCP、CLI 和 HTTP API 负责让调用方向 Clowder 发起调度。对于只支持终端交互的工具，适配器能可靠地投递任务时才开放委派入口。能否自动回报完成、能否主动委派给其他工具，分别按实际能力判断。

## Bot 换设备后能否沿用记忆

运维 Bot 选用 Hermes 的原生记忆时，用户从手机换到电脑，背后仍是原来运行环境中的 Hermes。Clowder 不会把对话发给外部记忆服务。若把 Bot 改到另一台机器运行，新的 Hermes 可能读不到原来的记忆。

需要跨运行环境沿用资料的 Bot 可以启用外部记忆。Server 根据 Bot 身份和授权范围，通过 Memory Provider 访问配置的服务。用户也可以同时启用两种记忆，或全部关闭。适配器核对工具能否按所选模式运行，客户端显示实际生效情况。

## 已确认的技术决策

- [ADR-0001 · Rust 用于 Server、Daemon 和 CLI](adr/0001-rust.md)
- [ADR-0002 · Electron 桌面客户端](adr/0002-electron.md)
- [ADR-0003 · 自托管中心服务与主动接入的 Daemon](adr/0003-server-and-daemons.md)
- [ADR-0004 · 独立的本地 SQLite 数据库](adr/0004-sqlite.md)
- [ADR-0005 · 原生、ACP 和终端适配器](adr/0005-agent-adapters.md)
- [ADR-0006 · MCP、CLI 和 HTTP API 共用调度逻辑](adr/0006-delegation-interfaces.md)
- [ADR-0007 · 每个 Bot 独立选择跨会话记忆模式](adr/0007-bot-memory.md)
- [ADR-0008 · TypeScript、React、Vite 与移动端 PWA](adr/0008-web-client.md)
- [ADR-0009 · HTTPS 和 WebSocket 通信](adr/0009-https-websocket.md)
- [ADR-0010 · 内置账号登录、运行环境配对与可选 OIDC](adr/0010-login-and-pairing.md)
- [ADR-0011 · Web 入口与组件预览共用 React 组件（提案）](adr/0011-web-components.md)

[产品方向](brief.md)说明使用场景和范围。[技术调研](research/README.md)保留候选方案、源码依据和实验边界。
