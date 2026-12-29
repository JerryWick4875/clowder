# ADR-0041: 显式开启局域网 HTTP 工作台

- 状态：proposed
- 日期：2026-12-29

## 背景

个人设备需要在局域网直接打开工作台，有时无法为每个浏览器预先安装证书。局域网不保证可信。维护者已确认允许用户主动选择明文访问，保留默认 HTTPS。

## 决策

- 对 [ADR-0009](0009-https-websocket.md) 和 [ADR-0010](0010-login-and-pairing.md) 增加有限例外。只有 `serve --http` 才提供 HTTP 和 WS，限回环或 RFC1918 IPv4 原址直连。Server 核对实际对端、监听地址、Host、端口和同源请求，不使用代理头判断身份、来源或协议。
- 另指定 `--https-port` 可在同一地址保留 HTTPS 和 WSS。启动时先验证证书并取得全部监听端口，任一失败就退出。两个入口共用账号、数据库、限流、目录、工作调度和后台任务。HTTP 独有的公开 `GET /api/lan-web` 只告知是否为明文入口和对应 HTTPS 端口（没有时为 null）。
- Web 在明文登录或恢复前要求用户确认风险，使用中持续提示。HTTP 的 `clowder_lan_session` 与 `clowder_lan_csrf` 保持原来的 HttpOnly 分工、SameSite=Strict、有效期和退出语义。HTTPS 保留原名、Secure 和摘要算法。HTTP 登录会话用包含 NUL 分隔符的专属前缀计算存储摘要。Cookie 请求头不能包含该分隔符，避免改名或拼接后跨入口使用。无需数据库迁移。
- [Daemon 配对](0013-pairing-and-environment-identity.md)中的认领、查询、完成及长期身份、[外部令牌](0021-external-token-authentication.md)与 [CLI 设备授权](0025-device-flow-cli.md)只允许加密入口。双入口下 HTTP 浏览器可创建和确认配对邀请，须提示一次性邀请也经明文。仅 HTTP 时无法配对或连接 Daemon。

## 备选方案

- 证书不可用时自动退回 HTTP 会使原有部署意外暴露口令。
- 仅区分 Cookie 名无法约束服务端会话的使用入口。独立数据库又会分割同一工作台。

## 影响

同网人员可能读取或修改口令、会话、配对邀请、文件与工作指令，包括能调度真实设备的操作。部署者须限制路由与防火墙，不做端口转发或公网发布。HTTP 上不提供系统通知、后台推送和安装承诺，用户依靠站内待办。移除明文参数并按原 HTTPS 配置重启即可关闭入口。关闭入口不会撤销尚在有效期内的 HTTP 会话，如怀疑泄露应先退出并处理已经暴露的凭据。
