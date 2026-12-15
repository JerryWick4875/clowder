# 提交规范

使用 [Conventional Commits](https://www.conventionalcommits.org/)。`type` / `scope` 用英文，摘要和正文用中文：

```text
<type>(<scope>): <中文摘要>
```

## 格式

- `scope` 可选，小写英文（模块/包名）
- 摘要不超过 100 字符（含前缀），末尾不加句号
- `!` 或正文里的 `BREAKING CHANGE:` 表示破坏性变更
- `type`：`feat` 新功能 / `fix` 修 bug / `refactor` 保持行为的重构 / `perf` 性能 / `docs` 文档 / `test` 测试 / `build` 构建依赖 / `ci` CI / `chore` 杂项 / `style` 格式 / `revert` 回滚

## 内容

- 摘要写清“做了什么”，动词开头：`支持…`、`修复…`、`移除…`；不写“调整一些东西”这类空话
- 需要解释为什么、取舍、影响面时写正文（空一行后），不复述代码
- 破坏性变更用 `!`，正文写 `BREAKING CHANGE: <原因与迁移方式>`
- PR 分支只保留 1 个提交：本地 TDD / 修复 / 交接可以用临时提交（都须通过 `commit-msg.sh`，`fixup!` / `squash!` / `amend!` 有专门例外；进度/交接写成合规的 `chore: WIP <摘要>`），但**提 PR 前必须在本地压缩成 1 个提交**；评审修复用 `commit --amend` 合入同一提交并 `push --force-with-lease`，不新增过程提交；PR 标题即最终 squash commit 标题，PR 正文作为 squash commit 正文在合并时显式传入（见 `git-workflow.md`）
- 示例：

```text
feat(auth): 支持 token 自动刷新
fix: 修复空用户列表报错
refactor!: 移除旧版 v1 API
```

触发与例外规则（`Merge ...`、`Revert "..."`、`fixup!`、`squash!`、`amend!`、`Initial commit`）以 `scripts/commit-msg.sh` 为准（lefthook + CI 校验）。手动检查：`./scripts/commit-msg.sh <message-file>`。
