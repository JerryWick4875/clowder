# apps/

可部署单元，一个目录一个产物。当前有 [Web 工作台](web/README.md)。

```text
apps/
└── web/              浏览器入口
```

约定：

- 每个 app 自带 `src/`、`tests/`、`README.md`、自己的清单文件（`package.json` / `pyproject.toml` / `go.mod` / `Cargo.toml`）
- 局部文档可以放 `apps/<name>/docs/`（内部设计、runbook、局部 ADR）；`docs/brief.md` 和跨应用 ADR 放根 `docs/`，术语表在根 `GLOSSARY.md`；引用时用链接，不要复制
- app 可以依赖 `packages/`，不能被 `packages/` 依赖
- 根目录 `just check` 会依次检查每个 app
