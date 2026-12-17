# Web 工作台

[入口](src/main.tsx)加载 React 和共享主题。[首页](src/App.tsx)使用模拟设备演示选择运行环境和切换主题，刷新后重置。这里的设备选择仅为组件示例，后续找 Bot 聊天无需先选设备。

## 开发

使用 Node.js 24.15 或更高的 24.x 版本与 npm 11。在仓库根目录执行以下命令。首次配置仓库工具见 [AGENTS.md](../../AGENTS.md)。

| 命令 | 用途 |
|---|---|
| `just setup` | 从根锁文件安装工作区依赖与仓库 hooks |
| `npm run dev` | 启动 Vite，默认打开地址为 `http://localhost:5173/` |
| `npm run storybook` | 启动[独立预览](../../packages/ui/README.md)，访问 `http://127.0.0.1:6006/` |
| `just check` | 对各单元运行 Oxlint、TypeScript 和 Vitest。只检查 Web 可用 `just check apps/web` |
| `npm run build` | 检查 Web 类型并生成 `apps/web/dist/` |
| `npm run build:storybook` | 生成独立的 `dist/storybook/` |

## 工作台示例

在 Storybook 打开「工作台 → 会话与文件」，或进入「专注对话」「部署检查」。[示例入口](src/preview/Workbench.stories.tsx)组合共享组件，展示[会话列表与面板操作](src/preview/Workbench.tsx)、[消息和审批](src/preview/Conversation.tsx)、[文件树与原文](src/preview/Files.tsx)。顶部切换方案与密度，应用内的设置按钮调整可见内容。[视觉规范](../../docs/design/visual.md)给出了逐项比较的方法。

这些场景仅在预览中加载。模型和思考强度是虚构选项，发送只在内存中追加文字。切换会话分别保留本页的草稿、选择和审批结果。关闭文件区或切换会话后，文件视图会按示例重新打开。刷新会清空本页操作。

## 继续开发

Web 入口提供浏览器能力和页面数据。控件放在共享包，样式使用 CSS Modules 和语义变量。[入口测试](tests/App.test.tsx)通过可访问名称操作页面。修改共享控件后，也要在真实浏览器核对弹层位置与焦点。交互和视觉检查见[工作台规范](../../docs/design/workbench.md)。
