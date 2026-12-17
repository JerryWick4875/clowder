# Web 工作台的基础组件与样式

**正式模板优先组合 Base UI，简单内容展示用语义化 HTML，样式用 CSS Modules 和 CSS 变量。** 具体分工见[共享组件索引](../../packages/ui/README.md)。 按[共享工作台的决定](../adr/0008-web-client.md)，把可复用的 React 组件放在 `packages/`，先在浏览器验证新建会话、拆分面板和审批。[原型里的「墨岩」](../prototypes/web/README.md)仅供展示，等这些组件组成工作台后再比较视觉方案。

## 新建会话时，哪些操作值得做成组件

用户选择运行环境时，可能看到两台设备上都有同名账号。选项展开时要能分辨设备和账号，收起后也要看得出选中了谁。面板变窄后，如果只剩一串被截断的账号名，用户就没法核对消息要发到哪里。

- **选一个值。** [思考强度](../prototypes/web/src/new-chat.js)这类短列表和需要分行展示设备、账号与离线状态的列表，正式模板统一使用 [Select](https://base-ui.com/react/components/select)。需要输入关键字找工具实例时用 [Combobox](https://base-ui.com/react/components/combobox)，让用户先过滤再选中。
- **执行操作。** 把[「左右拆分」「关闭区域」](../prototypes/web/src/workspace.js)放进支持键盘导航的 [Menu](https://base-ui.com/react/components/menu)。用户在菜单里按方向键时，背后的终端不应收到按键。
- **确认操作。** 需要暂停当前操作、核对目标才能继续时用 [Dialog](https://base-ui.com/react/components/dialog)。用 `initialFocus` 和 `finalFocus` 指定焦点去向。按 [WAI-ARIA 对话框指南](https://www.w3.org/WAI/ARIA/apg/patterns/dialog-modal/)，难以撤销的操作可先聚焦「取消」。关闭时若原按钮随待办消失，焦点应回到下一条待办或列表标题。

## 组件源码和交互行为分别由谁维护

[shadcn/ui](https://ui.shadcn.com/docs) 分发可编辑的组件源码。[命令行工具](https://ui.shadcn.com/docs/cli)可以选择 Base UI 或 Radix 等底层库，按需加入组件和依赖。它能省去组织组件结构和写初版样式的时间。改过的文件要自行比对上游更新，升级底层依赖也要单独验证。建议先参考组合方式，等确定要保留哪些样式后再决定是否引入模板。

| 候选库 | 能直接用什么 | 对工作台的影响 |
|---|---|---|
| [Base UI](https://base-ui.com/react/overview/quick-start) | 上述四类交互都有无预设样式的 React 组件 | 首选。普通选择和输入筛选可用同一套库，需自己组合触发器、浮层和列表，补齐各状态的样式 |
| [Radix Primitives](https://www.radix-ui.com/primitives/docs/overview/introduction) | [Select](https://www.radix-ui.com/primitives/docs/components/select) 支持按字符跳转，[菜单](https://www.radix-ui.com/primitives/docs/components/dropdown-menu)支持键盘导航，[模态框](https://www.radix-ui.com/primitives/docs/components/dialog)限制焦点范围 | 可作为备选。按字符跳转会移动高亮项，需要输入框和过滤结果时还得另选实现 |
| Ant Design | [Select](https://ant.design/components/select/) 默认启用虚拟滚动，可按[组件调整主题](https://ant.design/docs/react/customize-theme/) | 长列表能少做一部分工作。若选项改成多行，需要核对滚动定位和读屏访问，短列表暂时用不上这项优化 |
| Mantine | [Select](https://mantine.dev/core/select/) 开启 `searchable` 即可过滤，[Styles API](https://mantine.dev/styles/styles-api/) 可为内部元素指定类名 | 如果希望保留大部分默认控件，值得优先试。若普遍重写样式，要留意 [`unstyled`](https://mantine.dev/styles/unstyled/) 不会移除已打包的样式 |

## 三个项目在基础库上又做了什么

只核对了以下提交的源码，未运行这些产品。[Multica](https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/packages/ui/components.json#L1-L12)、[T3 Code](https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/web/components.json#L1-L12) 和 [Orca](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/components.json#L1-L12) 都有 shadcn/ui 和 Tailwind 配置，实际组件采用了不同的底层库。

- [Multica 的 Select](https://github.com/multica-ai/multica/blob/c0409c2666eeb36b8f8cad3ff52a5b09aa55f31b/packages/ui/components/ui/select.tsx#L4-L24) 要求调用者给 Base UI 传入 `items`，避免选择后直接显示内部值。Clowder 可让列表与选中摘要共用同一份运行环境信息。
- T3 Code 给 [Base UI 的浮层](https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/web/src/components/ui/select.tsx#L129-L144)传入挂载点。[独立窗口](https://github.com/pingdotgg/t3code/blob/e04631d42e08acccc749d83916873d2124f59829/apps/web/src/components/ThreadPopoutHost.tsx#L154-L170)提供自己的节点，避免下拉列表出现在主窗口。
- Orca 的 [Radix 对话框](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/renderer/src/components/ui/dialog.tsx#L7-L16)在[收到 Esc 时](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/renderer/src/components/ui/dialog.tsx#L243-L250)会检查[按键是否由输入法处理](https://github.com/stablyai/orca/blob/36d65a000d1efe6ca801d90bf6bfc85754c16c67/src/renderer/src/lib/text-input/ime/ime-overlay-escape.ts#L3-L13)。中文选词时取消候选，不应连带关闭对话框。

## 面板和弹出的列表怎样适应宽度

[Vite](https://vite.dev/guide/features.html#css-modules) 直接支持 `.module.css`。第一版要反复调整面板密度和浮层布局，建议把焦点、禁用、选中等状态样式和容器查询集中在组件旁，比较方案时直接改样式表。颜色和间距通过按用途命名的 CSS 变量共享。代价是要自己命名样式类、维护间距规则。[Tailwind](https://tailwindcss.com/docs/responsive-design#container-queries) 也能按容器宽度切换布局，常用组合可以直接写在 JSX 里。采用它时还要核对[类名扫描范围](https://tailwindcss.com/docs/detecting-classes-in-source-files)，确保共享包的样式进入构建产物。

拖窄面板时，用[容器查询](https://www.w3.org/TR/css-contain-3/)让工具栏把次要操作收进菜单。通过 [React Portal](https://react.dev/reference/react-dom/createPortal) 挂到页面根部的列表已脱离面板的 DOM 子树，不能再查询该面板的宽度。建议用 [Base UI 定位组件](https://base-ui.com/react/components/select)提供的 `--anchor-width` 作为列表宽度的参考，允许长名称撑宽列表，再用 `--available-width` 和 `--available-height` 限制范围，超出后换行或滚动。

建议用两个同名账号实测。桌面端拖窄面板并在弹窗里展开列表，检查名称能否辨认、Esc 是否逐层关闭、焦点能否回到原处。手机上用中文输入法搜索，检查软键盘弹出后能否点到最后一项。若这些操作仍需大量改写底层事件处理，再用同一组场景对照备选库。
