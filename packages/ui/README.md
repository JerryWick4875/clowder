# 共享界面组件

在仓库根目录按[开发说明](../../apps/web/README.md)运行 `npm run storybook`。进入「工作台」查看组合效果，进入「视觉基础」检查[七类视觉规则](../../docs/design/visual.md)。下面每个控件都有独立的预览，可用顶部工具栏比较方案、深浅色与密度。

| Storybook 分类 | 控件 | 示例源码 |
|---|---|---|
| [基础](src/Controls.tsx) | Button、IconButton、Badge、Avatar、Tooltip | [基础示例](src/stories/Essentials.stories.tsx) |
| [输入](src/Inputs.tsx) | Input、Textarea、[Select](src/ChoiceSelect.tsx)、Combobox、Checkbox、Radio、Switch、Slider | [表单示例](src/stories/Inputs.stories.tsx) |
| [导航](src/Navigation.tsx) | Tabs、Breadcrumb、DropdownMenu、ContextMenu | [导航示例](src/stories/Navigation.stories.tsx) |
| [反馈](src/Feedback.tsx) | Dialog、AlertDialog、Toast、Popover、Progress、Skeleton | [状态与确认](src/stories/Feedback.stories.tsx) |
| [数据](src/Data.tsx) | Table、Tree、Accordion、Empty、CodeBlock | [查看数据](src/stories/Data.stories.tsx) |
| [布局](src/Layout.tsx) | Separator、ScrollArea、Resizable | [区域操作](src/stories/Layout.stories.tsx) |

`Select` 与 `ChoiceSelect` 指向同一个控件。保留[运行环境三种场景](src/ChoiceSelect.stories.tsx)用于验证既定宽度和主题。选择器适合短列表，需要文字筛选时用 Combobox。Tree 用可展开的目录按钮展示嵌套列表，Resizable 支持双区域调节。专业文件树与多区域布局仍需单独验证。

## 哪些组件使用 Base UI

按上表的 31 个控件计，22 个直接组合 Base UI，IconButton 通过 Button 和 Tooltip 复用它，共 23 个。Textarea 用 Field.Control 渲染原生多行输入框，保留换行和输入事件。RadioGroup 负责管理一组 Radio 的值，和 Radio 放在同一个示例里。

另外 8 个控件也可以直接预览和使用。Badge、Breadcrumb、Skeleton、Empty、CodeBlock 和 Table 使用 HTML 和 CSS 表达状态、导航或内容。Tree 和 Resizable 仅覆盖上述基础交互。

## 如何复用

- Checkbox、Switch 用 `onCheckedChange` 接收布尔值。RadioGroup 和 Slider 用 `onValueChange` 分别接收字符串和数字。Input 和 Textarea 继续使用 `onChange`。表单提交和键盘示例见[表单测试](tests/Forms.test.tsx)。
- [Web 入口](../../apps/web/src/App.tsx)和 [Storybook](../../.storybook/main.ts) 使用[同一组导出](src/index.ts)。每个入口引入一次 `@clowder/ui/theme.css`，每个文档顶层调用一次 `useDocumentTheme`。浮层与正文共享根节点上的主题、密度和方案。
- 组件接收数据和回调，不依赖应用。示例数据留在预览中。新增组件时在 `src/stories` 增加 `.stories.tsx` 示例。通用预览外壳见[工具栏](../../.storybook/preview.tsx)。
- 运行 `just check packages/ui` 检查组件与预览配置，再按[工作台规范](../../docs/design/workbench.md)核对焦点、滚动和弹层。跨组件用例见[工作台测试](../../apps/web/tests/Workbench.test.tsx)。
