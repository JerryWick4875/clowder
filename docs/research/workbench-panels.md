# 工作台怎样自由划区和接入专业面板

**建议由工作台管理区域、接缝和面板绑定，编辑、比较和终端显示交给专用组件。** 先在[共享 Web 工作台](../adr/0008-web-client.md)验证，随后用同一组操作复测 [Electron](../adr/0002-electron.md)。以下依据[交互原型](../prototypes/web/README.md)、组件文档和参考项目源码，尚未运行候选组件。配色和尺寸等到真实面板能一起使用时再比较。

## 用一次跨 T 形接缝的合并选布局方案

[Blender](https://docs.blender.org/manual/en/5.3/interface/window_system/areas.html) 允许从角落向内拆分、拖到邻区合并。Clowder 的[划区原型](../prototypes/web/src/workspace.js)还给出了只共用一段边时的处理规则。假设左边是通高的对话 A，右上是文件树 B，右下是终端 C。从 A 拖向 B，预览应标出合并后的上半区。松手后上方显示 A，下方左边保留一块对话，右边 C 原地不动。

| 候选 | 如何处理这个例子 |
|---|---|
| [Dockview](https://dockview.dev/docs/core/overview/) | 有标签组、拆组、跨组拖放和布局保存。适合[早期调研](clients.md)中的分栏与标签组合。此例需要把左右分栏改成上下分栏，再重建下方左右两块。仍需自己计算重排和内容归属 |
| [react-resizable-panels 的 Grid](https://github.com/bvaughn/react-resizable-panels#grid) | 用跨行、跨列的单元格能表示前后两种布局。尺寸约束按整行或整列设置。若上下两排的竖缝恰好对齐，却只想移动上段，还要处理两段能否独立调整 |
| 自管矩形 | 直接改动相邻矩形，无需还原拆分顺序。代价是自己维护几何约束、拖动反馈、键盘操作和撤销 |

建议在 TypeScript 中实现纯函数，输入区域列表和操作，输出候选布局，预览和提交共用结果。

1. **拆分与合并。** 用统一精度的整数记录相对边界。向内拖时沿一个轴切开。向外拖时取两区公共边的重叠段，沿这段横跨两区，保留起始区标识和内容。余块沿用原内容并分配新标识。按原型的 `canJoin`，当两区仅角点相接、剩余部分分成两块，或任一区域小于最小尺寸时，都不合并。
2. **调整与撤销。** 参考原型的 `sashes`，把同一直线上覆盖区间有重叠的边连成一组。取两侧面板允许移动范围的交集，支持吸附、双击平分、方向键和菜单。拖动时只预览，松手记一次历史，取消或失焦就还原。接组件前先随机组合拆分、合并、拖动和撤销，检查无空隙、无重叠，保存再加载后接缝仍能独立移动。

选型时，用两款布局库分别试做这个例子。如果只通过公开接口就能完成上述合并、局部调宽和撤销，且能保留焦点与文本选区，可以优先复用库。如果还需在库外维护一份完整几何数据，再把每次修改同步回组件树，建议只维护一份矩形列表，直接定位各面板。

## 换布局、换会话各保留什么

[React 会按组件在树中的位置保存状态](https://react.dev/learn/preserving-and-resetting-state)。建议布局保存版本、区域标识、边界和面板类型，最大化和手机单面板只改变显示。另存[跟随或固定的选择](../prototypes/web/src/studio.js)，文件草稿和终端连接放在面板组件之外。撤销布局只恢复视图，不能撤销编辑或重发命令。

建议区分两种固定。固定面板时，切换会话不改变它绑定的运行环境和目录。固定[文件标签](../prototypes/web/src/editor.js)时，预览下一个文件不能挤掉该标签。临时标签一旦有未保存的编辑，也应保留。若跨接缝合并后出现两块指向同一终端的视图，建议只允许一处控制尺寸，避免两边轮流改变远端行宽。

按原型的 `studio` 和 `context` 场景验证。切到 Linux 会话时，文件树和编辑器跟随，固定的 Windows 终端仍显示原账号和进程。引用选区时核对来源、版本或输出范围与接收会话。按[远程工作环境调研](workspace.md)重新检查访问权限，离线或授权失效时保留目标提示，禁止悄悄改连当前会话。

## 专业面板按场景验证

建议对照同一份文件和会话，分别记录首个面板可操作所需时间、拖动时最长停顿、反复开关后的内存和订阅数。若瓶颈只在首次打开审阅或终端时出现，优先尝试按需加载，再考虑替换组件。

**第一轮先接对话和文件。**

- **流式 Markdown。** [Streamdown](https://streamdown.ai/docs) 可临时补全未闭合语法。[默认配置](https://streamdown.ai/docs/security)允许外部图片，建议禁用远程图片自动加载，限制链接协议。逐段送入中文、半个链接和未闭合代码块，检查向上阅读时位置稳定，复制与回放都以原始消息为准。
- **文件树。** 先试 [Headless Tree 异步加载](https://headless-tree.lukasbach.com/features/async-dataloader/)，展开时按目录批量取子项。也可像 [T3 Code](https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/web/src/components/files/FileBrowserPanel.tsx#L429-L495) 一样订阅 `@pierre/trees` 的展开状态，自行加载和恢复。[OpenCode](https://github.com/anomalyco/opencode/blob/d98c6c183c72d0f9aa66108721b2a27c04936df2/packages/app/src/workspaces/selection/tree-machine.ts#L291-L311) 在接收结果时核对请求编号。用两台设备的同名目录交替展开，故意让旧请求晚到，检查列表和焦点归属。
- **数据表。** 沿用[原型](../prototypes/web/src/viewer.js)的 [Papa Parse](https://www.papaparse.com/docs) 解析 CSV，参考 [Multica](https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/packages/views/editor/table-preview.tsx#L203-L258) 用 TanStack Table 排序，再加上原型中的跨列筛选。先分页，有滚动瓶颈再接 [TanStack Virtual](https://tanstack.com/table/latest/docs/framework/react/guide/virtualization)。虚拟列表仍需限制解析量。用含引号、换行和前导零的文件核对原文，截断时标明排序范围。

**第二轮接真实写入、审阅和终端。**

- **编辑器。** 先试 CodeMirror 6 和 [MergeView](https://codemirror.net/docs/ref/#merge.MergeView) 并排比较草稿与磁盘版本。[Monaco](https://github.com/microsoft/monaco-editor#faq) 不支持移动浏览器，留作桌面备选。[Orca](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/renderer/src/components/editor/model-lifetime/identity/editor-model-uri-core.ts#L34-L63) 在编辑模型的地址中区分文件归属。建议按运行环境、目录和路径共享草稿，分别保存各视图选区。用手机中文输入时模拟外部修改，验证冲突提示和草稿保留。
- **Diff。** [Pierre Diffs](https://diffs.com/) 支持行批注。参考 [T3 Code](https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/web/src/components/diffs/AnnotatableCodeView.tsx#L47-L90) 区分增删侧和行号，再记录文件、比较范围和版本。切换「本轮变更」和「未提交」后批量加入草稿，版本变化时提示复核，避免批注落到同号新行。
- **终端。** 用 [xterm.js 与 FitAddon](https://xtermjs.org/docs/guides/using-addons/) 适应面板尺寸，仅控制端向 Daemon 上报行列数。按[写入回调](https://xtermjs.org/docs/guides/flowcontrol/)确认消费进度。持续输出时拖动分隔线、切后台再重连，核对输出缺口、输入是否重复以及[审批能否及时到达](../adr/0009-https-websocket.md)。
