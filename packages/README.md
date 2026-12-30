# packages/

共享库，供 `apps/` 下的单元使用。依赖方向：`apps → packages`。[协议版本](protocol/README.md)供 Server 和 Daemon 使用。[基础组件](ui/README.md)供 Web 入口和独立组件预览使用。

```text
packages/
├── github/           CLI 和 Server 共用的单仓票据解析与候选判断
├── protocol/         Rust 共享协议
└── ui/               React 控件与主题
```

约定：

- 至少两个使用方才抽成 package；`utils` 不算共享理由
- 跨单元契约/协议包不依赖业务包；改它要同时改使用方
- 每个 package 自带清单文件和测试
- 根目录 `just check` 会依次检查每个 package
