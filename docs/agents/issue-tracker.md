# Issue 追踪：GitHub

Issues、spec、tickets 都在 GitHub Issues 里，用 `gh` CLI 操作。仓库里不放 spec/ticket 副本。

## 约定

- 建 issue 用 `.github/ISSUE_TEMPLATE/`（多行正文可写入临时文件后用 `--body-file`）；手动关闭前先 `gh issue comment` 记录结论
- **父子关系**：ticket 属于 spec 时用 GitHub 原生子 issue（`gh issue create --parent <spec>` / `gh issue edit <spec> --add-sub-issue <ticket>`）；不支持时 ticket 正文写 `Part of #<spec>`
- **阻塞**：优先用 GitHub 原生 issue dependencies（`gh issue create --blocked-by <n>` / `gh issue edit <n> --add-blocked-by <blocker>`）；不支持时在正文顶部写 `Blocked by: #<n>`
- **关闭与 AC 勾选**：关闭前把正文里已验收的 AC 从 `- [ ]` 改为 `- [x]` 并评论验收证据；Ticket 在合并前完成勾选、评论并摘除 `in-progress`（`Closes #n` 合并时自动关闭）；Spec 待全部子 ticket 关闭并验收后再勾选、评论并关闭；未通过的 AC 保持 `- [ ]` 并说明原因（GitHub 关闭 issue 不会自动勾选）
- **评审记录不复制到 issue**：代码评审意见与讨论留在 PR；issue 只在 AC 验收、范围/AC 变更、阻塞/交接时评论，最终验收评论附 PR 与验证报告链接
- Issue 和 PR 按[执行信息](#执行信息)约定记录各步骤使用的工具和模型
- **可执行队列**：`gh issue list --label ready-for-agent --state open`（轻量模型过滤 `--search "-label:difficulty:high"`）
- **需维护者确认时的暂停切换**：实现中发现稳定决策冲突（契约、状态机、不变量与 AC/ADR/代码现状矛盾）、前序交付使本票实现指引失效、父 spec 未决问题影响本票，或需大票再拆分时，先在 issue 评论说明原因与建议（按「交接与恢复」附当前进度），摘 `in-progress` 改 `ready-for-human`（保留负责人与分支线索），暂停扩展范围等待确认。纯定位线索或路径命名差异用 `just graph-explore` 按 `main` 现状调整并在 PR 概述说明即可，不必暂停
- **契约变更向下游同步**：若本票经确认修改了「实现指引」中的共享契约，实现者按依赖与契约引用检查所有未关闭下游 ticket 的「实现指引」，对受影响的票留评论提醒；未领取票在指引更新前转为 `ready-for-human`（不进入或恢复 `ready-for-agent`），正在执行的票由执行者按暂停切换规则暂停或记录继续依据
- 类型与状态见 `triage-labels.md`；不建 issue 的小改动见 `git-workflow.md`
- **对照产品方向**：新需求先读 `docs/brief.md`；方向明确且符合时按工作流建 spec / ticket 或走小改动；方向尚未明确或占位未填时先探索（如 `grill-with-docs` / `wayfinder`）/ 向维护者澄清，不编造目标；超出当前方向或与「非目标」冲突时先建 issue（`needs-triage`）交维护者决定拒绝、延后或更新 `docs/brief.md`，维护者决定前保留 `needs-triage`、不进入拆分或执行队列，Agent 不自行改方向
- **被拒与延后**：具体拒绝理由留在原 issue（`wontfix` 并评论原因），重复请求引用历史 issue；延后需求不作为拒绝记录，留在 issue / milestone；默认不启用 `.out-of-scope/`，高频重复请求的项目可按需启用
- **spec 与方向**：spec 在「问题描述」中说明服务的产品目标；AC 在 issue 内用 `AC01` 等编号，跨 issue 写 `#123 AC01`；ticket 通过父 spec 追溯，不要求独立 ticket 挂父 spec；`docs/brief.md` 不维护反向链接
- **方向变更影响**：产品方向或关键能力边界实质变化后，检查受影响的未关闭 spec / ticket，由维护者决定继续、调整或延后；结果留在对应 issue，不写回 `docs/brief.md`；普通排期调整不触发
- **PRs as a request surface: no**（外部 PR 不作为需求来源，不做初步分类；`triage` skill 读这一项，要改就写 yes）

## 执行信息

Issue 正文记录创建、初步分类与任务拆分。PR 正文只记录实现、测试、行为验证和评审，不单列合并操作。

- 根据实际执行记录填写 Agent 工具名称，在「模型」一栏合写完整模型标识和思考强度，如 `gpt-6.3-astra high`。
- 同一步骤使用不同工具、模型或思考强度时，按实际组合分行填写。即使只有强度不同，也要分行。在「说明」中注明各自的工作内容或轮次。
- 保留能核实的信息，无法核实的部分写「未知」，不得猜测。例如只知道模型时可写 `gpt-6.3-astra（思考强度未知）`。人工执行时工具写「维护者」。PR 中省略不适用的步骤，个别不适用的字段留空。Issue 中不适用的字段写 N/A。

## 确定当前 ticket

按顺序：

1. 用户 / 任务直接给的 issue 编号
2. 当前分支名里的 `<issue>`（`feat/<issue>-<slug>` / `fix/<issue>-<slug>`）
3. 当前 PR 关联的 closing issue：`gh pr view --json closingIssuesReferences`
4. 带 `in-progress` 标签且领取评论里写着当前分支的 issue：`gh issue list --label in-progress --state open`

都没有：符合"不建 issue 的小改动"就直接走 `<type>/<slug>` 分支 + PR；否则先建 issue 或问用户。

找规格依据（`code-review` 用）：按上方「确定当前 ticket」顺序定位当前 ticket；关联父 spec 时按 `review.md` 仅取相关父 AC 与约束；无 ticket 时再查关联 spec 或 PR 验收标准。

## 领取（多 agent 共用同一 gh 账号）

1. `gh issue view <n>` 重读 issue：仍为 `ready-for-agent`、无近期有效领取评论；核对前序 blocker 已合入 `main`（若 blocker 为「已拆分」关闭，核对对应替代票已合入 `main`），前序验收记录中的实际交付未使本票实现指引失效，且父 spec 无影响本票的未决问题。核对不通过则评论说明并按原因切换状态，不硬做：前序依赖未合入 → `blocked`；信息或 AC 不足 → `needs-info`；实现指引失效或父 spec 未决问题需裁决 → `ready-for-human`。已有旧 ticket 缺少「实现指引」或「执行难度」字段本身不阻塞领取，但仍须完成上述领取前核对并按 AC 与改动性质评估难度；命中 `task-splitting.md` 的 `高难` 条件时，先补齐正文与 `difficulty:high` 标签，再按高难调度权限处理。若 ticket 正文标为 `高难` 或带有 `difficulty:high` 标签，按 `task-splitting.md` 调度权限执行（轻量模型不自行领取）
2. 摘 `ready-for-agent`、加 `in-progress` 和 assignee；评论记录：`agent: <标识/角色> | branch: <分支> | started: <时间>`
3. 写代码前复核领取结果；发现冲突则暂停重叠部分，由先完成有效领取的一方继续，无法判断交维护者

```bash
gh issue edit <n> --remove-label ready-for-agent --add-label in-progress --add-assignee @me
gh issue comment <n> --body "agent: <id/role> | branch: feat/<n>-<slug> | started: <date>"
```

- 不覆盖、不清理、不回滚其他 agent 或人未提交的修改
- 范围外发现：单独开 issue（`needs-triage`），在当前 PR/issue 贴链接，不顺手修
- 领取范围内 AC 实质变化：先确认新范围再继续，已有验证重新判断是否有效

## 交接与恢复

中断或交接前：把有效进度留成合规 WIP commit（如 `chore: WIP <说明>`，仍须通过 `commit-msg.sh`，不留在未追踪本地文件；提 PR 前按 `git-workflow.md` 压缩为 1 个提交），issue 评论按固定字段记录：

```text
branch: <分支>
head: <commit SHA>
done: <已完成 AC>
left: <剩余项>
blockers: <阻塞与踩坑>
check: <最近一次 just check 结果>
```

- 超标报送：动工前发现新增独立写操作或控制链路超过 1 条，或首次全绿后 `git diff --shortstat "$(git merge-base main HEAD)"` 超过约 400 行且出现结构性拆分信号时，在跑 `run-and-prove` 之前按「需维护者确认时的暂停切换」报送「超标原因 + 建议切分点」（再拆分决策与操作见 `task-splitting.md`）
- 超时收回：`in-progress` 长期无提交无更新，维护者可直接收回并重新分配
- 新会话 / 上下文压缩后接手：按顺序读 issue 正文与最新交接评论 → `git status` + `git log main..HEAD` + `git diff` → 相关 ADR；禁止只凭对话摘要假设现状

## Wayfinding operations（`wayfinder` skill 用）

- **Map**：标签 `wayfinder:map` 的 issue，正文含 Destination / Notes / Decisions so far / Not yet specified / Out of scope
- **Child ticket**：map 的 sub-issue（`gh issue create --parent <map>` / `gh issue edit <map> --add-sub-issue <child>`）；不支持时 map 正文 task list 加一行，子 issue 顶部写 `Part of #<map>`
- **标签**：`wayfinder:research` / `wayfinder:prototype` / `wayfinder:grilling` / `wayfinder:task`；只用 `wayfinder:*`，不加 triage 标签
- **Blocking**：同上面的「阻塞」；frontier = map 下 open、无 assignee、无 open blocker 的子 issue
- **领取**：`gh issue edit <n> --add-assignee @me`（开始处理前先领取，作为本会话第一次写操作）
- **Resolve**：`gh issue comment <n> --body "<answer>"` → `gh issue close <n>` → map 的 `## Decisions so far` 加一行结论摘要 + 链接

```bash
gh api --paginate repos/{owner}/{repo}/issues/<map>/sub_issues \
  --jq '.[] | select(.state == "open" and (.assignees | length) == 0 and .issue_dependencies_summary.blocked_by == 0) | "#\(.number) \(.title)"'
```
