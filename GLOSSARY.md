# Glossary

项目术语。spec、ticket、测试名、代码命名都用这里的词；不要混用同义说法。

| Term | Definition |
|---|---|
| Spec | 带 `type:spec` 标签的 GitHub issue：一个场景/功能的详细规格 |
| Ticket | 带 `type:ticket` 标签的 GitHub issue：一个可独立完成并验收的功能项，含 AC |
| AC | Acceptance criterion：可观察、可验证的验收标准，如 `AC01`（跨 issue 引用写 `#123 AC01`） |
| One-way door | 难回滚的改动（数据迁移、对外契约、权限/安全模型、删除公开能力），需维护者审批合并 |
| ADE | Agent Development Environment，Agent 开发环境 |
| Environment | 运行环境，由一台设备及其上的一个操作系统账号确定 |
| Agent Tool | 用户在运行环境中使用的 Agent 工具，如 Claude Code 或 Codex |
| Session | 会话，承载一次任务的消息、执行过程和结果 |
| SubAgent | 受另一个 Agent 委派、在子会话中完成部分工作的 Agent |
| Bot | 拥有持久身份和跨会话记忆的机器人，用户可为其配置默认运行环境、Agent 工具、模型、提示词、技能和工具 |
| Panel | 面板，工作台中的独立界面区域，如对话、文件预览或终端 |
| Layout | 布局，可保存和复用的面板组合与排列方式 |

维护规则：

- 在需求澄清或写 spec 时，把新术语补进本表
- 已废弃的术语标 `deprecated`，不要直接删
- 和 ADR 冲突时，在 ADR 里说明并更新这里
