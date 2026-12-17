# Clowder

[产品方向](docs/brief.md) · [整体架构](docs/architecture.md) · [技术调研](docs/research/README.md) · [Web 交互原型](docs/prototypes/web/README.md)

## Web 前端

[启动与构建](apps/web/README.md) · [共享组件](packages/ui/README.md) · [交互规范](docs/design/workbench.md) · [视觉规范与方案对比](docs/design/visual.md) · [前端工程调研](docs/research/frontend.md)

使用 Node.js 24.15 或更高的 24.x 版本与 npm 11。在仓库根目录运行 `just setup`，然后用 `npm run dev` 启动 Web，或用 `npm run storybook` 单独体验组件。在 Storybook 的「工作台」比较两套方案，在「视觉基础」查看颜色、密度和控件状态。所有场景均使用示例数据，尚未接入中心服务。
