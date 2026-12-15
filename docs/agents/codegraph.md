# 代码图（CodeGraph）

本模板内置 [CodeGraph](https://github.com/colbymchenry/codegraph)（MIT）：本地代码知识图谱，让 Agent 用一次查询拿到相关源码、调用链和改动影响，而不是逐文件 grep/read。

## 安装与运行

- `./scripts/bootstrap.sh` 安装固定版本 `v1.6.7`（`codegraph-linux-x64` / `linux-arm64` / `darwin-x64` / `darwin-arm64`，下载 `SHA256SUMS` 并校验），放到 `~/.codegraph`，并在 `~/.local/bin/codegraph` 建软链。
- `just setup` 在非 CI 环境且检测到 `codegraph` 时会自动执行一次 `codegraph init`，建立 `.codegraph/` 本地索引。
- `.codegraph/` 和 `.codegraph-*/` 是本地派生数据，已在 `.gitignore` 中忽略，不提交。

## 命令

```bash
just graph-init                 # 建立/重建当前项目的代码图（首次或换机器）
just graph-sync                 # 增量同步（没有 MCP 自动同步时使用）
just graph-status               # 查看索引状态、版本与待同步文件
just graph-explore "<问题或符号>"  # 查询相关源码、调用链和影响面
just graph impact <symbol>      # 任意 codegraph 子命令可经 just graph 透传
```

等价的 CLI 是 `codegraph explore "<query>"`；`just graph ...` 只是模板封装，会从仓库根目录执行并默认设置 `CODEGRAPH_TELEMETRY=0`。

## Agent 使用约定

- 回答代码结构、调用链、依赖关系或改动影响的问题时，先检查 `.codegraph/` / `just graph-status`；索引存在时优先 `just graph-explore`，不要先用大范围 grep/read 重做发现。
- 查询里带上文件名或符号名可直接拿到该符号/文件带行号的源码；返回的源码视为已读，除非输出带有待同步提示。
- `.codegraph/` 不存在时先 `just graph-init`；不想或无法建索引时再回退到普通 grep/read。索引只覆盖代码文件，文档和配置仍按普通方式读取。
- 编辑后如果没有启用 MCP 自动同步，运行 `just graph-sync` 再验证；需要忽略某些目录时用根目录 `codegraph.json` 的 `exclude` / `deprioritize`（不要把它们写进 `.gitignore` 来绕过）。

## 接入 MCP（可选，一次性本机配置）

`codegraph install` 可以检测并配置本机 Agent 客户端（包括 Hermes Agent、Codex CLI、Claude Code、Gemini CLI 等）的 MCP 服务；它只改本机客户端配置，**不要提交本机生成的 Agent 配置**。Agent 客户端没接 MCP 时，`just graph-explore` / `codegraph explore` 的 CLI 方式仍可用。

- 遥测：模板封装默认关闭 CLI 遥测；直接运行 `codegraph` 时可在本机执行一次 `codegraph telemetry off`，或给 MCP 参数加 `--no-telemetry`。CodeGraph 的索引、查询和源码都在本地，不需要账号或 API key。
- 版本升级：更新 `scripts/bootstrap.sh` 的固定版本后重新运行；升级后旧的 `.codegraph/` 索引用 `just graph-init` 重建。
