# Web 工作台

[入口](src/main.tsx)加载 React 和共享主题。[正式入口](src/App.tsx)通过同源 API 完成登录、退出、创建配对邀请、核对候选设备与系统账号后批准/拒绝、展示实时运行环境目录和连接状态；未登录时显示登录表单，错误凭据使用统一提示，会话过期或服务端撤销后自动回到登录页。登录状态保存在 `Secure; HttpOnly; SameSite=Strict` 的 cookie 中，页面刷新后通过 `/api/auth/session` 恢复。

生产环境由 [Server](../server/README.md) 在同一个 HTTPS 地址下提供 `apps/web/dist/` 静态资源和 `/api`、`/api/ws`。先在仓库根目录运行 `npm run build`，再用 `clowder-server serve` 配置可信证书启动服务。正式入口在渲染登录表单或发请求前核对 `location.protocol === 'https:'`：通过明文 HTTP 打开时只显示「请通过可信 HTTPS 打开 Clowder」的提示，不会渲染密码表单、不会发送认证请求，正式 WebSocket 固定使用 `wss://`。

浏览器不信任服务器证书时会在页面加载前显示证书拦截页，登录页本身无法渲染；只有页面已通过可信 HTTPS 打开后，如果 API 或实时连接仍不可达（例如服务未启动或网络中断），页面才显示连接问题提示。系统暂时故障（5xx、连接中断、WebSocket 关闭码 1011）会提示稍后重试并继续重连，不会误报「登录已失效」；只有 401 或关闭码 4401 才表示会话过期或被撤销。

[Storybook 预览](src/preview/Workbench.stories.tsx)与生产入口分离，继续使用虚构示例数据，不连接中心服务，也不会被打进生产入口。

## 开发

使用 Node.js 24.15 或更高的 24.x 版本与 npm 11。在仓库根目录执行以下命令。首次配置仓库工具见 [AGENTS.md](../../AGENTS.md)。

| 命令 | 用途 |
|---|---|
| `just setup` | 从根锁文件安装工作区依赖与仓库 hooks |
| `npm run build` | 检查 Web 类型并生成 `apps/web/dist/`，供 `clowder-server serve --web-dir` 使用 |
| `npm run dev` | 启动 Vite 开发入口，默认 `http://localhost:5173/`；明文入口只显示需要 HTTPS 的提示，完整登录/实时流程请通过同源 HTTPS Server 验证，组件预览用 Storybook |
| `npm run storybook` | 启动[独立预览](../../packages/ui/README.md)，访问 `http://127.0.0.1:6006/` |
| `just check` | 对各单元运行 Oxlint、TypeScript 和 Vitest。只检查 Web 可用 `just check apps/web` |
| `npm run build:storybook` | 生成独立的 `dist/storybook/` |

## 正式入口

- **登录与退出**：账号由本机 `clowder-server init` 初始化。登录成功后调用 `/api/environments` 与 `/api/pairing` 加载真实目录和邀请；退出登录携带 `X-CSRF-Token` 调用 `/api/auth/logout`，撤销失败时保持登录并提示系统暂时故障；会话失效（401 或 WebSocket 4401）时提示「登录已失效，请重新登录」。
- **创建接入邀请**：点击「创建接入邀请」调用 `POST /api/pairing/invitations`（携带 `X-CSRF-Token`）；返回的邀请代码只在本次页面显示并标明仅显示一次，不写入地址栏、本地存储或日志。有效期内交给目标系统账号下的 Daemon（标准输入）。
- **候选确认**：Daemon 认领后，实时目录消息会在列表中显示设备名与系统账号、邀请状态和「批准」「拒绝」按钮；用户核对后才能批准，拒绝/过期/重复使用不会产生环境或调度权限；409/404 给出「邀请已失效、已被处理或已过期」提示并刷新列表。
- **运行环境目录**：每行分别显示设备名、系统账号和稳定环境标识，区分两台设备的同名账号与同机不同账号；状态徽标显示在线、离线或已撤销。在线/离线/重连/撤销随 WSS 的 `directory` 消息实时更新（首次连接和重连时服务端都会立即发送当前快照；晚到的 REST 响应不会覆盖已收到的 WSS 更新），刷新或换一个独立浏览器登录后恢复同一目录，无需重新配对。离线或已撤销目标不可调度，界面提示不能接收新工作。
- **撤销**：非撤销环境提供「撤销」按钮，经现有 `AlertDialog` 二次确认后调用 `POST /api/environments/{id}/revoke`；失败时保留列表并提示服务暂时故障，成功或收到目录推送后显示已撤销并移除撤销按钮。
- **失败状态**：运行环境或邀请加载失败、创建邀请失败、批准/拒绝失败、撤销失败和退出失败分别显示明确提示与重试入口；系统故障不会误报会话失效。复用 `@clowder/ui` 的 Button、Badge、Empty、Input、Switch、AlertDialog 等组件，不引入工具执行入口。

## 工作台示例（仅 Storybook）

在 Storybook 打开「工作台 → 会话与文件」，或进入「专注对话」「部署检查」。[示例入口](src/preview/Workbench.stories.tsx)组合共享组件，展示[会话列表与面板操作](src/preview/Workbench.tsx)、[消息和审批](src/preview/Conversation.tsx)、[文件树与原文](src/preview/Files.tsx)。顶部切换方案与密度，应用内的设置按钮调整可见内容。[视觉规范](../../docs/design/visual.md)给出了逐项比较的方法。

这些场景仅在预览中加载。模型和思考强度是虚构选项，发送只在内存中追加文字。切换会话分别保留本页的草稿、选择和审批结果。关闭文件区或切换会话后，文件视图会按示例重新打开。刷新会清空本页操作。

## 继续开发

Web 入口提供浏览器能力和页面数据。控件放在共享包，样式使用 CSS Modules 和语义变量。[入口测试](tests/App.test.tsx)通过可访问名称操作页面，覆盖明文 HTTPS 入口拦截、未登录、错误凭据、登录成功后的空环境列表与连接状态、退出、会话失效、系统暂时故障（5xx/1011）与连接中断提示，以及配对邀请的创建/一次性代码/失败提示、候选设备确认与批准拒绝、目录区分设备与账号及在线/离线/已撤销、撤销确认与失败提示、实时目录消息和邀请加载重试。修改共享控件后，也要在真实浏览器核对弹层位置与焦点。交互和视觉检查见[工作台规范](../../docs/design/workbench.md)。
