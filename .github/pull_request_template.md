## 概述

<!-- 用最小的可视化/文字说明让改动一眼可懂 -->

## 验收标准

| AC | 结果 | 证据 |
|---|---|---|
| AC01 | PASS / FAIL / BLOCKED | |

## 证据

| 命令 | 退出码 | 通过 | 失败 | 跳过 |
|---|---:|---:|---:|---:|
| `just check` | | | | |

## 行为验证报告（UI / 交互 / 后端 / CLI / CI；无外观或可观察行为改动填 N/A）

- 改动摘要:
- 改动类型: UI/交互 / 后端/API / CLI / CI/工作流（可多选）
- 验证结论: PASS / FAIL / BLOCKED
- 关键证据（截图 / 录屏 / 命令输出 / run 链接）:
- 完整验证报告链接（贴 PR 评论后填评论链接；无上传通道时填仓库相对路径并注明待维护者上传；格式见 `docs/templates/verification-report.md`）:

## 执行信息（Agent 工具 / 模型）

| 步骤 | Agent 工具 | 模型 | 说明 |
|---|---|---|---|
| 实现 / 开发 | | | |
| 测试 | | | |
| 行为验证（run-and-prove） | | | |
| 评审 | | | 独立评审子 Agent（reviewer subagent）/ 维护者；轮次 |

Agent 工具只填实际执行该步骤的 AI Agent / CLI 名称（不要列 terminal、bash、gh、浏览器等底层工具）；独立评审子 Agent / 轮次写在「说明」列。模型填实际会话/模型标识；人工执行写「维护者」；不适用写 N/A。需求与任务拆分的归属写在对应 issue 正文的「执行信息」小节；合并不单列。

## 关联 spec / ticket

- Spec: #
- Closes #<issue>（不建 issue 时填 N/A）
- 不建 issue 原因（仅小改动）:

## 评审

- 评审方式: 独立评审子 Agent（reviewer subagent，全新上下文、只读）/ 维护者
- 评审轮次与结论: 第 1 轮 → 第 N 轮（PASS / ready-for-human）
- 规格符合度（Spec compliance）:
- 工程质量（Engineering quality）:
- 独立验证:

| # | 级别 | 问题摘要 | 处理（已修改 / 拒绝 / 暂不修改） | 理由 / 修订后提交 / 后续 issue |
|---|---|---|---|---|
| 1 | | | | |

- 未解决 BLOCKER: 无

## 合并风险

- [ ] One-way door（难回滚）—— 必须由维护者审批并合并
- [ ] Two-way door（可回滚）
- 影响面: <影响面>
