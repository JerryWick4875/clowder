# 标签与状态

类型与状态分开。类型标签：`type:spec`（规格说明）、`type:ticket`（可独立完成并验收的功能项，含 AC）、`type:bug`（缺陷）；定义见 `GLOSSARY.md`。

## 状态（互斥，同一时刻只保留一个）

| 标签 | 含义 |
|---|---|
| `needs-triage` | 待初步分类 |
| `needs-info` | 信息不足 |
| `ready-for-agent` | AC 完整、依赖解除，可交给 agent |
| `in-progress` | 已被领取，正在执行 |
| `ready-for-human` | 需要人处理或确认 |
| `blocked` | 被其他 issue 阻塞 |

终止：`wontfix`。

| 事件 | 处理 |
|---|---|
| 初步分类完成 | 摘 `needs-triage` 进入对应状态；ticket / 可直接执行的 bug 若 AC 完整且无未解依赖 → `ready-for-agent`；AC 不完整 → `needs-info`；有未解依赖 → `blocked`；spec 摘 `needs-triage` 后不挂执行状态标签，先拆分为 ticket |
| 领取 | 摘 `ready-for-agent`，加 `in-progress`，记录负责人和分支 |
| 发现阻塞 | 摘当前状态，加 `blocked`，写明阻塞原因与解除条件 |
| 需人确认 / 待再拆分 | 评论原因与建议（处于 `in-progress` 时附交接进度并保留负责人与分支），摘当前状态改 `ready-for-human`；确认后按顺序恢复：信息不足 → `needs-info`；仍有未解依赖 → `blocked`；仅在 AC 完整且无阻塞时，原执行者继续 → `in-progress`，未领取或改派他人 → 清空原负责人（若有）并改 `ready-for-agent` |
| 阻塞解除 | 由解除方检查：依赖清空、AC 仍完整 → 摘 `blocked` 改 `ready-for-agent` |
| 放弃领取 | 留交接信息，清空负责人，回到 `ready-for-agent`（或 `needs-info`） |
| Ticket 完成 | 合并前勾选已验收 AC、评论证据并摘除 `in-progress`；PR 合并且 AC 满足后由 `Closes #n` 关闭 |
| Spec 完成 | 全部子 ticket 关闭且 spec 自身 AC 全部 PASS 后关闭；关闭前把正文里已验收的 AC 勾成 `- [x]`、评论验收证据；有 `FAIL` / `BLOCKED` 不关闭 |
| 重复 issue | 评论 `Duplicate of #<n>` 后关闭，指向主 issue |

- `type:spec` 新建时带 `type:spec` + `needs-triage`；初步分类后摘 `needs-triage`，不挂执行状态标签（等待拆分）；拆分出的 ticket 无未解 blocker 且 AC 完整才加 `ready-for-agent`，AC 不完整标 `needs-info`，有未解 blocker 标 `blocked`；全部子 ticket 关闭且 spec 自身 AC 全部 PASS 后 spec 关闭
- `type:bug` 初步分类后可直接补齐 AC 作为执行任务，或关联独立 ticket；避免两条 issue 同时进入执行队列
- `wayfinder:map` 和 `wayfinder:research|prototype|grilling|task` 是 `wayfinder` 专用标签，不属于 triage 状态，不参与互斥
- `difficulty:high` 是非状态辅助标签（不参与状态互斥）：`高难` ticket / bug 必须添加，常规不添加；调度权限见 `task-splitting.md`
- 超出 `docs/brief.md` 当前范围的需求保留 `needs-triage`，交维护者决定拒绝、延后或更新 `docs/brief.md`；决定前不进入拆分或执行队列
- `./scripts/setup-github.sh` 创建这些标签（需 `gh` 已登录；失败会非零退出）
- GitHub issue 正文里的 AC 复选框是静态 Markdown，`Closes #n` 只会关闭 issue，不会自动勾选；关闭 ticket / spec 前按上方规则把已验收的 AC 改为 `- [x]`，未通过的 AC 保持 `- [ ]` 并说明原因