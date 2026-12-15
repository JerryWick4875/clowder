# packages/

共享库，供 `apps/` 下的单元使用。依赖方向：`apps → packages`。模板不预置任何具体 package，按需创建。

```text
packages/
└── <package>/        被两个及以上单元复用的共享库
```

约定：

- 至少两个使用方才抽成 package；`utils` 不算共享理由
- 跨单元契约/协议包不依赖业务包；改它要同时改使用方
- 每个 package 自带清单文件和测试
- 根目录 `just check` 会依次检查每个 package
