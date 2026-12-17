# 内置技能（Skills）

模板预装 Matt Pocock skills（[mattpocock/skills](https://github.com/mattpocock/skills)，MIT）在 `.agents/skills/<name>/SKILL.md`，commit 锁定在 `skills-lock.json`。选哪个 skill 问 `ask-matt`，或直接 `ls .agents/skills/`。

本文件只记仓库特有约定（skill 本身不知道的）：

- **仓库规范优先**：spec/tickets 在 GitHub Issues（skill 里若提到去 `docs/`、`specs/`、`.scratch/` 找 spec，以 `issue-tracker.md` 为准）；评审按 `review.md`；分支/提交按 `git-workflow.md`；PR 模板以 `.github/pull_request_template.md` 为准（`pr` skill 仅作写法参考）；Issue/PR/ADR 模板小节用中文，skill 自带的英文模板结构仅作参考
- 上游 `setup-matt-pocock-skills` 未装：仓库已由 `{issue-tracker,triage-labels,domain}.md` + `GLOSSARY.md` 配好；skill 里让你运行它时直接按这些文档走
- `triage`（初步分类）：会读 `issue-tracker.md` 的 `PRs as a request surface`（当前 no）；category（如 `enhancement`）映射到本仓库 `type:spec` / `type:ticket`；状态与标签映射以 `triage-labels.md` 为准（`type:spec` 初步分类后不挂执行状态、等待拆分；子 ticket 无未解 blocker 且 AC 完整 → `ready-for-agent`，AC 不完整 → `needs-info`，有未解 blocker → `blocked`）；默认不启用 `.out-of-scope/`（拒绝理由保存见 `issue-tracker.md`），范围对照 `docs/brief.md`，超出范围时交维护者决定拒绝、延后或更新 brief，不自行改 `docs/brief.md`
- `to-spec` 可能直接给 spec 加 `ready-for-agent`：本仓库 spec 新建时标 `type:spec` + `needs-triage`，初步分类后不挂执行状态标签，拆分前不加 `ready-for-agent`（见 `triage-labels.md`）；生成前读 `docs/brief.md` 核对方向，在「问题描述」中说明服务的产品目标，不自行修改 `docs/brief.md`
- `grill-with-docs` / `wayfinder`：涉及产品范围时以 `docs/brief.md` 为准；方向未明确时可先访谈 / 探索并整理 brief 草案（保留未决问题），首次确定或方向变化交维护者确认，不自行扩大范围
- `to-tickets`：ticket 按依赖建 blocker 关系；仅无未解 blocker 且 AC 完整才加 `ready-for-agent`，AC 不完整标 `needs-info`，有未解 blocker 标 `blocked`；拆分后在父 spec 正文「执行信息」补「初步分类与任务拆分」；不关闭或修改父 spec 范围
- `implement-spec`：不使用上游的整套 spec 单集成分支 / 单 PR 模式；按 `git-workflow.md` 一 ticket 一分支一 PR；用 `implement` 时补全领取、worktree、`just check`、适用时 `run-and-prove`、独立评审子 Agent 评审与 PR
- `code-review`：两轴对应 `review.md` 的两个维度；作为检查方法，不重复派发多批 subagent；输出按 `BLOCKER / SUGGESTION / NITPICK` 记入 PR 评审表逐条处置；同时核对验证报告与 `security.md`
- `handoff`：交接按 `issue-tracker.md` 的 issue 固定字段评论与合规 WIP commit，不把 `/tmp` 交接文档当作唯一记录
- 上游 `misc/`、`in-progress/` 未搬（Claude Code 专用 / 实验性）；`pr` 的示例仅作写作参考，PR 正文一律使用 `.github/pull_request_template.md`
- 客户端不自动发现 `.agents/skills/` 时，直接读相应 `SKILL.md` 按步骤执行
- 仓库自带 skill `run-and-prove`（`.agents/skills/run-and-prove/SKILL.md`，非上游 Matt，不在 `skills-lock.json`）：UI、后端 / CLI、CI 工作流等有可观察行为的改动完成后，按 `verification.md` 做一次性端到端验证并产出 PR 验证报告；不提交临时脚本或数据
- 更新上游：`npx skills@latest update`，或 `npx skills@latest add mattpocock/skills --skill=<name> -a codex -y`，提交 `skills-lock.json`；许可证 `.agents/skills/LICENSE`

## 交互原型

本仓库的 `prototype` 技能按以下约定归档，覆盖上游仅在临时分支保留原型的做法。

1. **探索**。已有界面优先在分支上复用正式组件和模拟数据。全新界面可以先在本地 `.scratch/` 做独立原型。
2. **确认**。需要留给后续开发参考的独立原型，经维护者确认后通过文档 PR 放入 `docs/prototypes/<入口>/`，例如 `web/`。保留可直接打开的 HTML、可编辑的源码、构建脚本、依赖清单与锁文件，在仓库 README 添加入口。生产代码不得依赖原型。
3. **对照**。Spec 或 Ticket 用合入 `main` 后的完整提交 SHA 链接到对应原型，注明场景，把关键交互写成可验证的验收标准。实现 PR 说明与原型的差异，实质性变化交维护者确认。
4. **移除**。同一份原型覆盖的功能全部验收后，通过 PR 删除该原型和对应的 README 入口。部分功能仍在开发时保留整份原型。历史版本通过固定链接查阅，后续迭代从正式界面开始。

修改独立原型时，先按原型 README 在浏览器中体验对应场景，再按需阅读和修改 `src/`。重新构建后用浏览器验证，提交前按原型 README 检查源码与产物一致，并一同提交。不要直接修改生成的 HTML。
