# Glossary

项目术语。spec、ticket、测试名、代码命名都用这里的词；不要混用同义说法。

| Term | Definition |
|---|---|
| Spec | 带 `type:spec` 标签的 GitHub issue：一个场景/功能的详细规格 |
| Ticket | 带 `type:ticket` 标签的 GitHub issue：一个可独立完成并验收的功能项，含 AC |
| AC | Acceptance criterion：可观察、可验证的验收标准，如 `AC01`（跨 issue 引用写 `#123 AC01`） |
| One-way door | 难回滚的改动（数据迁移、对外契约、权限/安全模型、删除公开能力），需维护者审批合并 |
| <Term> | <一句话定义> |

维护规则：

- 在需求澄清或写 spec 时，把新术语补进本表
- 已废弃的术语标 `deprecated`，不要直接删
- 和 ADR 冲突时，在 ADR 里说明并更新这里
