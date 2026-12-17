# Web 工作台交互原型

这份原型用来验证工作台的布局、操作流程和信息组织。开发和验收时，重点对照用户能做什么、操作后界面如何反馈，以及切换会话或设备时哪些状态会保留。

「墨岩」仅用于展示原型。等前端工作台用实际组件搭建成型后，再对比视觉方案，确定正式产品的视觉方向。原型中的配色、字体、尺寸、圆角和动效均不约束正式实现。

## 体验与源码导航

下载 [index.html](index.html)，用桌面浏览器打开即可离线体验。点击顶部「体验清单」进入场景，用右上角的太阳或月亮切换深浅色。也可以在浏览器地址末尾加上表中的参数，例如 `index.html?demo=studio`。要改交互，先在浏览器里操作一遍，再到 [src/](src/) 下找对应文件。

| 场景 | 地址参数 | 可以尝试的操作 | 主要源码 |
|---|---|---|---|
| 新建会话 | `?demo=new` | 切换设备、账号和实例，检查模型与思考强度。也可以试试方向键、回车和 Esc | `new-chat.js`、`settings.js` |
| 自定义工作空间 | `?tour=1` | 选择「自定义工作空间」，左右或上下拆分、切换内容、合并区域 | `workspace.js`、`layout.js` |
| 命令与文件差异 | `?demo=changes` | 展开工具调用，查看输出和文件差异 | `chat.js`、`tools.js` |
| 文件预览 | `?demo=csv` | 排序、筛选、查看原文，切换到 Markdown | `viewer.js` |
| 跨设备 | `?demo=studio` | 切换会话，观察文件树和编辑器跟随会话切换，固定的 Windows 终端留在原设备 | `studio.js`、`terminal.js` |
| 编辑冲突 | `?demo=editor` | 编辑后点「模拟外部修改」，比较两个版本再决定保留哪一份 | `editor.js` |
| 引用上下文 | `?demo=context` | 选中代码和终端输出，分别添加到对话，核对来源和目标后一起发送 | `context.js`、`messages.js` |
| 审阅变更 | `?demo=review` | 对比「本轮变更」和「未提交」，在不同文件中逐行批注，再一起加入草稿 | `review.js` |

设备、账号、Agent 回复、审批和终端输出均为模拟数据。编辑与保存只改变页面里的示例，主动选择的本地文件仅在浏览器中预览。刷新会重置会话、编辑内容和联动体验，普通工作空间布局与主题可保存在本机。

## 修改与提交

在本目录用 Node.js 和 npm 执行以下命令。本次验证使用 Node.js 24 和 npm 11。

```sh
npm ci          # 首次修改或锁文件变化后安装依赖
npm run build   # 修改源码后重新生成 index.html
npm run check   # 只读比对，产物缺失或不同步时退出码为 1
```

- 只修改源码，勿手改生成的 `index.html`。页面外壳在 `src/page.html`，场景入口在 `main.js` 和 `scenarios.js`，示例数据见 `data.js`。
- 主题和设置见 `theme.js`、`settings.js`。基础样式在 `base.css`，布局在 `workspace.css`，联动体验共用 `studio.css`。
- 修改原型的展示样式时，颜色与尺寸见 [tokens.css](src/tokens.css)，墨岩样式见 [graphite.css](src/graphite.css)，下拉菜单见 [select.css](src/select.css)。原型使用原生 `select`，弹出列表的外观可能因浏览器和系统而异。
- [build.mjs](build.mjs) 按顺序拼接脚本和样式。脚本共享页面作用域，新增文件时在构建列表中登记，保持入口 `main.js` 最后执行。
- 构建后刷新浏览器验证修改过的场景。提交前运行 `npm run check`，将源码、生成的 HTML 和有变化的依赖清单、锁文件一并提交。仓库根目录的 `just check` 不扫描此文档目录。

本页记录已确认的交互思路。实际交付范围和验收标准见对应的 GitHub Issue。原型的保留和移除规则见[仓库技能约定](../../agents/skills.md#交互原型)。
