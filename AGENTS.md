# Clowder

Clowder 是面向个人用户的开源、自托管分布式 Agent 开发环境（ADE），让用户在同一工作台调度不同设备和系统账号下的 Agent 与 Bot，处理开发、运维、个人事务和调研工作。

## 项目边界

- `apps/` 按可部署单元组织，单向依赖 `packages/`；app 之间不互相依赖
- `tests/e2e/` 跨应用端到端测试；`deploy/` 部署清单；`docs/brief.md` 是全仓唯一的产品方向（维护流程见 `docs/agents/issue-tracker.md`）
- spec/tickets 只在 GitHub Issues；Issue/PR 模板在 `.github/`；ADR 模板在 `docs/templates/adr.md`
- 内置 skills 在 `.agents/skills/`（见 `docs/agents/skills.md`）
- 本地代码图用 CodeGraph（`docs/agents/codegraph.md`）；索引 `.codegraph/` 不入库，Agent 查结构/调用链/影响面时优先用 `just graph-explore`
- 术语 `GLOSSARY.md`；需要人工判断的编码规范 `CODING_STANDARDS.md`；agent 约定 `docs/agents/`

## 命令

```bash
./scripts/bootstrap.sh # 缺工具时先跑：装 just/lefthook/gitleaks/gh/codegraph 到 ~/.local/bin
just setup             # 安装依赖 + 安装 git hooks（非 CI 时自动初始化 CodeGraph 索引）
just check [path]      # lint + typecheck + test（改完必须跑）
just doctor            # 环境自检（工具、hooks、登录态、CodeGraph、占位符）
just graph-init        # 建立本地代码图索引（.codegraph/ 不入库）
just graph-explore "<问题或符号>"  # 优先用它查代码结构/调用链/影响面
```

其余命令（`init` / `bootstrap` / `lint` / `typecheck` / `test` / `fmt` / `dev` / `secrets` / `labels` / `graph-*` / `template-test`）见 `justfile`。

## 工作流

- 新需求先对照 `docs/brief.md`；方向未明确时先探索，首次确定或实质变更产品方向须维护者确认，Agent 只提建议、不自行修改
- 小改动符合 `docs/agents/git-workflow.md` 的条件（可不建 issue）时，直接建分支提 PR
- 其他改动先建 GitHub Issue；跨会话的需求先写 spec，再拆分成 ticket；spec 在「问题描述」中说明服务的产品目标
- 新增或改写测试前，先查已有覆盖，按 [测试分层](CODING_STANDARDS.md#测试分层) 选择能证明风险的最轻方式
- 实现：TDD（提 PR 前本地压缩为 1 个提交）→ `just check` →（行为改动）草稿 PR + `run-and-prove` 证据提交 → 双维度评审 → 复审至 PASS → 验收 / 合并

## 完成条件

- 每条 AC 给出 `PASS / FAIL / BLOCKED` 和证据
- 报告实际执行的命令、退出码、通过/失败数量；未运行的检查不得报通过
- 代码写完但测试没跑 = 未完成；禁止为了通过检查而删除测试或放宽断言
- 高风险改动做一次独立验证

细则见 `docs/agents/verification.md`。

## 规则

- **不重复存放**：spec/tickets 只在 GitHub Issues，不复制到 `docs/`
- 提交信息用 Conventional Commits，见 `docs/agents/commit-conventions.md`
- 术语以 `GLOSSARY.md` 为准；spec、ticket、测试名、代码命名都用同一套词
- 改相关区域前先读 `docs/adr/`；和 ADR 冲突要显式指出，不要悄悄覆盖
- 能用工具自动检查的规则交给 linter/hook/CI，不在文档里重复
- **中英文约定**：标识符、分支名、`GLOSSARY.md` 的 Term 用英文；commit 的 type/scope 用英文、摘要与正文用中文；`docs/`、Issue、PR、ADR 的标题和正文用中文（小节按本仓库模板）；代码注释用英文；中文正文用日常说法（如“初步分类”“领取”“任务拆分”“合并”），不要用生硬缩写或管理黑话
- **同 PR 同步**：改了命令、对外行为或目录结构，同一 PR 更新对应 `README.md`；改环境变量时同步 `.env.example`（只放占位值）
- 发现范围外问题：单独开 issue 并贴链接，不顺手修

## 禁止与限制

- 不提交 `.env`、密钥、token；不把凭据写进日志、issue、截图或测试 fixture
- 不用 `--no-verify` 绕过 hook
- 不改 ticket 范围外的无关代码；不确定的设计先问，不瞎猜
- **Agent 默认只提 PR，不自行合并**；`One-way door` 改动必须由维护者审批并合并
- **不要为了通过检查而修改 CI/hook/linter/typecheck 配置或删减检查项**；要改单独开 `chore`/`build` PR
- **不得无故禁用检查**（`noqa`、`@ts-ignore`、`eslint-disable` 等）；确需忽略时只能针对单行或单条规则，并注明原因
- 不 force-push 共享分支、不删他人分支、不发版/打正式 tag、不对真实外部环境做写操作（除非明确授权）
- 不覆盖、不清理、不回滚他人未提交的修改
- 不自行修改 `docs/brief.md` 的产品方向（须维护者确认后再提 PR，细则见 `docs/agents/issue-tracker.md`）

## 按需阅读

- 创建 / 领取 / 交接 issue、查当前 ticket、wayfinder → `docs/agents/issue-tracker.md`；任务拆分与难度分级 → `docs/agents/task-splitting.md`
- 标签与状态变化 → `docs/agents/triage-labels.md`
- 实现与验收、偶发失败 / 跳过测试 → `docs/agents/verification.md`
- 双维度评审、独立验证 → `docs/agents/review.md` + `CODING_STANDARDS.md`
- 权限与安全 → `docs/agents/security.md`
- 内置 skills 的本仓特有约定（优先于上游默认）→ `docs/agents/skills.md`
- 代码图（CodeGraph）用法与 Agent 约定 → `docs/agents/codegraph.md`
- 术语与 ADR → `docs/agents/domain.md`
- 提交类型与格式 → `docs/agents/commit-conventions.md`
- 分支 / PR / 合并 → `docs/agents/git-workflow.md`
