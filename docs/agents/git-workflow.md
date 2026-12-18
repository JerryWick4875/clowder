# Git 工作流

单人 + 多 agent 的 PR 规则。

## 粒度

- **一个 ticket = 一个分支 = 一个 PR**；一个 PR 只做一件事
- ticket 指带 `type:ticket` 标签的 GitHub issue（见 `issue-tracker.md`）
- `refactor` 与 `feat` 分开；前置重构单独一个 PR；约 400 行 diff 作为拆分预警信号（拆分标准见 `task-splitting.md`），仍遵循一 ticket 一分支一 PR

### 不建 issue 的小改动

单次会话可完成、需求明确、不新增产品行为、不涉及契约/权限/数据等高风险变更（文档勘误、小 chore、明显单点 bug）可不建 issue：

- 分支用 `<type>/<slug>`，在「概述」中说明改动为何符合免建 Issue 的条件。纯文档改动写清文档范围即可。仍须 CI 通过和双维度评审
- 纯文档更新（含 `docs/brief.md`）走 `docs/<slug>` 分支和 PR，免 `run-and-prove`。首次确定或实质变更产品方向须先经维护者确认并在 PR 正文写明。纯方向文档按 `review.md` 的对应检查项评审，合并按「合并权限」执行

涉及新功能、契约变更、需要拆分的，先建 issue。

## 分支

- 从 `main` 拉：`<type>/<issue>-<slug>`（如 `feat/`、`fix/`、`docs/`、`refactor/`、`chore/`、`ci/`）
- 合并前同步 `main` 并重新跑 `just check`；不 force-push 共享分支

## commit

- 本地开发可以用多个临时提交（TDD 红绿、重构、修复），每个提交仍须通过 `commit-msg.sh`；**提 PR 前必须在本地压缩成 1 个提交**（如 `git reset --soft main && git commit -m "<type>(<scope>): <中文摘要>"`），PR 分支只保留这 1 个提交，不保留中间过程
- pre-push 必须通过；禁止 `--no-verify`

## PR

- **标题就是最终 squash commit 标题**（type/scope 英文，摘要中文）：`<type>(<scope>): <中文摘要>`
- 正文按 `.github/pull_request_template.md` 用中文填写。保留适用的小节和表格行，省略不适用的内容。关联 ticket 或直接修复 bug 时写 `Closes #<issue>`
- 纯文档 PR 通常只需「概述」「验证」「执行信息」。在「验证」中合并验收结果、检查证据和独立评审结论。有关联 Issue、评审发现或合并风险时保留对应小节。精简正文不改变检查、评审和审批要求
- **PR 分支只有 1 个提交**：提 PR 前本地 squash；评审后的修改用 `git commit --amend` 合入同一提交，再用 `git push --force-with-lease` 更新自己的 PR 分支（不 force-push 共享分支或主干），不新增修复提交
- 需要 PR CI、验证证据上传或承载评审记录时，先开 **草稿 PR（Draft PR）**（正文可先草稿）；完成验证证据提交、独立评审 PASS、CI 通过后再转为正式（Ready）
- **Squash merge**：主干上 1 PR = 1 commit；标题用 PR 标题（须符合 `commit-msg.sh`），正文用 PR 正文显式传入（`gh pr view <n> --json body --jq .body > /tmp/pr-body.md && gh pr merge <n> --squash --subject "<PR 标题>" --body-file /tmp/pr-body.md`）；未传 `--body-file` 时 GitHub 会把 PR 内 commit 标题拼成正文，不会自动采用 PR 正文
- 说明：PR 页面的 Commits 标签只显示分支上的这 1 个提交；合并后主干的 squash 提交沿用 PR 标题与 PR 正文
- **合并前**：独立评审 PASS（无未解决 BLOCKER，每条发现已处置）、CI 通过。涉及外观或可观察行为变化时，行为验证报告已提交且结论满足门禁。有关联 ticket 时，已验收的 AC 已勾选 `- [x]`，验收评论已附 PR 和适用的验证报告链接，`in-progress` 已摘除，`Closes #<issue>` 合并时自动关闭 ticket
- **合并后**：核对 ticket 已关闭；全部子 ticket 关闭并验收后，再勾选 spec 的已验收 AC、发布验收评论并单独关闭 spec（不要用 `Closes` 让 spec 随 PR 自动关闭）
- 不直接推 `main`（仅新建仓库的首次初始化提交例外）：走 PR，CI 通过 + 双维度评审通过（`review.md`：复审到 PASS，每条问题处置已记录）才能合

## 合并权限

- Agent 默认只提 PR；自动合并须按 `security.md` 获得维护者明确授权
- `One-way door`（数据迁移、对外契约变更、权限/安全模型、删除公开能力）始终由维护者审批并合并
- `docs/brief.md` 的产品方向实质变更须维护者确认并审批合并
- 单人项目允许维护者自行合并，但仍须 CI 通过 + 双维度评审（可由独立 agent 做）；实现者不能把自己的检查算独立批准
- 无法获得所需评审时保持等待，不因超时视为通过

## 回滚

- 用 `git revert` 走 PR，不改写共享历史

## 并行（多 agent）

- 一个 ticket 一个 git worktree、一个 agent 独占一个分支；领取规则见 `issue-tracker.md`
- **共享文件串行**：容易冲突的共享文件（如根配置 `justfile`、`AGENTS.md`、`GLOSSARY.md`、`docs/brief.md`、CI workflow，以及锁文件、共享协议、迁移序号）用 `blocked by` 串行，不并行改
- 合并冲突由后合方同步 `main` 并重跑 `just check`，禁止无脑用 `ours`/`theirs` 覆盖
- 共享契约变更指定唯一负责人

## 合并后的清理

- 合并后移除自己的 worktree（`git worktree remove`）并删除本地分支；删除远端分支按 `security.md` 需明确授权
- 临时脚本、调试数据、实验输出只放 `.scratch/`（已 gitignore），不提交
- 生成物、覆盖率报告、大体积二进制/媒体默认不入库；超过 ~1MB 的需先经人确认，改用外部存储或 Git LFS
