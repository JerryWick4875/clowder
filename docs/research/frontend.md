# 前端工作台如何起步

2026-12-17。按 [ADR-0008](../adr/0008-web-client.md) 使用 TypeScript、React 和 Vite，先验证桌面浏览器里的 Web 工作台。[正式模板](../../apps/web/README.md)采用 npm workspaces、Base UI、CSS Modules、Storybook 和 Vitest，见[决策提案](../adr/0011-web-components.md)。会话状态与专业面板仍是选型建议。已可在[工作台示例](../design/visual.md)中比较两种方案。专业面板的最终样式仍待真实数据验证。

## 建议先用哪套工具

| 问题 | 建议 | 何时需要重新考虑 |
|---|---|---|
| 多个包怎么安装 | [npm workspaces](https://docs.npmjs.com/cli/v11/using-npm/workspaces/) 配一个根锁文件，覆盖 `apps/*` 与 `packages/*` | [pnpm](https://pnpm.io/workspaces) 也是仓库脚本支持的选项。若需要用 `workspace:` 强制依赖解析到本地包，再比较迁移和 CI 安装成本 |
| 控件怎样保持一致 | 用 [Base UI 和 CSS Modules](ui-components.md) 统一表单、选择器、菜单、弹窗和主题 | 带上真实输入法和多窗口测试。如果键盘和焦点经常要手工修补，用同样的场景比较备选库 |
| 如何在同一窗口兼顾对话和文件 | [工作台管理区域和绑定](workbench-panels.md)，按需加载编辑器、差异视图和终端 | 先试跨 T 形接缝合并。如果布局库能完整保留内容、焦点和撤销历史，优先复用 |
| 如何对照设计与实现 | 用 [Storybook 的 React + Vite 集成](https://storybook.js.org/docs/get-started/frameworks/react-vite) 展示正式组件的各种状态。交互和视觉检查见[工作台规范](../design/workbench.md) | 单个组件就能演示的异常状态放在组件旁。多端同时操作、真实剪贴板和连接恢复放到浏览器集成测试 |

建议 Web 入口负责挂载、登录和浏览器能力。共享工作台负责会话、区域布局与面板联动，基础组件只接收选项、可用性和交互回调。比如选择器负责把高亮移到下一项，工作台负责判断换设备后哪些模型仍可选。未来 [Electron](../adr/0002-electron.md) 入口单独提供受限的系统能力。共享组件不导入应用、Node.js 或 Electron。

[安装脚本](../../scripts/setup.sh)能在根目录执行 `npm ci`，覆盖到的子包不另放锁文件。[检查脚本](../../scripts/check.sh)按单元查找 `lint`、`typecheck` 和 `test`。建议各单元分别提供这三项，另跑 Web 构建，验证共享包的样式和动态导入。初次建工程时在干净环境验证 Node.js 与锁文件。保留[独立原型](../prototypes/web/README.md)自己的安装和构建入口，产品不引用其源码或产物。

## 会话和面板各自保存什么

参考 [Multica 对状态库访问接口的约束](https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/packages/eslint-config/no-api-in-zustand-store.js#L1-L17)和 [T3 Code 区分首次加载与重新同步的实现](https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/web/src/threadSync.ts#L1-L24)。建议遵循 React [避免重复状态](https://react.dev/learn/choosing-the-state-structure)的原则，同一会话打开两次也只维护一份已确认的内容。

| 数据 | 建议放在哪里 | 示例 |
|---|---|---|
| 临时交互 | 控件内的 React 状态 | 展开的下拉列表、高亮项。取消时丢弃未确认的选择 |
| 同一窗口内跨面板的状态 | 从普通 React 状态开始。多个面板需要独立订阅时，用 [Zustand 的 createStore](https://zustand.docs.pmnd.rs/reference/apis/create-store) 按窗口创建 | 活动区域、固定目标、布局历史。草稿按所属会话或文件另存，关闭面板时不丢失 |
| 来自中心服务的内容 | [TanStack Query](https://tanstack.com/query/latest/docs/framework/react/guides/query-keys) 缓存查询结果，由连接层将已确认的实时变化合入同一份数据 | 按中心服务、登录身份和资源标识区分缓存。远程文件再区分运行环境、目录、路径与版本。退出登录后停止订阅、清除敏感缓存与草稿 |

若使用 [Redux Toolkit](https://redux-toolkit.js.org/introduction/getting-started)，可以把本地操作与事件统一组织为可追踪的动作。当前先把布局运算和会话更新写成纯函数，避免让简单控件也依赖全局动作。若需要跨面板重放用户操作，再比较两种方式。

### 待审批的请求在断线期间被另一端拒绝

按[连接决策](../adr/0009-https-websocket.md)，HTTPS 提供历史与快照，WSS 传递实时事件。下面的序号只用来说明先后关系。

1. 快照已确认到 40，请求仍在待办中。连接断开后保留已知内容并标明正在核对，暂停这个请求的提交。
2. 重连后先核对身份。如果先收到 42，暂存它，从 40 之后补齐。41 确认另一端已拒绝时，同时更新会话和待办，移除可提交入口。重复的 41 不再次应用。
3. 补不齐就[标记相关查询过期](https://tanstack.com/query/latest/docs/framework/react/guides/query-invalidation)并获取新快照。合入前检查身份、资源和版本，旧请求晚到不能把已拒绝的审批改回待处理。若本端提交时断线，先查原请求结果，不能自动重发。
4. 终端输出独立消费。[浏览器 WebSocket 接口](https://developer.mozilla.org/en-US/docs/Web/API/WebSocket)没有内建背压。建议限制积压，慢客户端按协议重新同步，保留处理审批和停止指令的机会。

## 哪些验证值得保留

- [Vitest](https://vitest.dev/guide/) 验证纯函数。重点覆盖重复、跳号、过期快照、切换账号后旧结果晚到，以及连续拆分、合并与撤销。
- [Storybook 交互测试](https://storybook.js.org/docs/writing-tests/interaction-testing)用真实组件和固定数据验证键盘操作、焦点和错误反馈。弹到画布外的列表要在所属文档中查找。
- [Playwright 项目](https://playwright.dev/docs/test-projects)复用场景覆盖不同浏览器。两个客户端处理同一审批时，同时检查用户看到的结果和服务端实际接受的次数。跨应用测试放在 `tests/e2e/`。

## 模板搭建前的本地组件实验

在独立目录用 React 19.3.1、Base UI 1.9.0、TypeScript 7.0.2、Vite 8.4.4 和 CSS Modules 构建，Chromium 158 打开静态产物。对话框中放一个 Select，使用三个同名系统账号和一个离线选项。另用按钮模拟审批状态变化。

| 操作 | 观察 |
|---|---|
| 展开列表后连续按两次 Esc | 先回到选择器，再回到新建会话按钮。离线项标为不可用 |
| 方向键选中长设备名后确认 | 336 CSS 像素宽的面板内，标题下方和审批处都能核对完整目标，正文没有横向溢出。360 CSS 像素宽的视口中，列表也未超出右边界 |
| 模拟断线、重连、另一端拒绝 | 断线与核对期间两个审批按钮均不可用，拒绝结果到达后审批入口消失。本地批准只显示等待执行结果 |

这个实验支持继续试用 Base UI。正式模板使用 TypeScript 6.0.3，以便 Storybook 读取组件类型。构建时出现依赖中 `use client` 指令可能无法保留的警告。只试过浏览器端渲染，未验证真实 Agent、网络重放、多窗口、读屏软件、真机输入法或其他候选库。
