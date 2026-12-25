# ADR-0030: 委派目标句柄与服务端权威二次校验

- 状态：accepted
- 日期：2026-12-25

## 背景

在 S5 委派链路（父 spec #73、#100、#107）中，父 Daemon 或 HTTP 调用方在创建子委派前只应持有最小化的目标引用，而不能由设备名、`label`、`DelegationTargetSummary` 或模型输出自行拼装并作为权威目标提交。既有实现存在三处缺口：

1. `TargetResponse.capabilities` 在协议层采用宽容反序列化，将格式错误或未知形状的 `capabilities` 静默归一化为 `None`，与旧 Daemon 省略 `capabilities` 字段无法区分，存在误走旧兼容路径的风险。
2. 既有 HTTP `POST /api/delegations` 与 WSS `delegation_call(delegate_task)` 只检查 `supports_delegation`，未将目录探测快照、模型成员集合、验证过的工具名与 8 项能力投影绑定到统一的服务端权威校验与 `generation_gate` 防竞态校验中。
3. 缺少服务端签发的短生命周期、一次性不透明目标句柄（`target_handle`），同时需要避免引入 SQLite schema 升级或迁移负担（Server 保持 schema v8）。

## 决策

1. **进程内存不透明 `target_handle`**：
   - Server 签发 256-bit OS CSPRNG 随机值（base64url 无 padding + `th_` 前缀，固定 46 ASCII 字符），仅在当前 Server 进程的 `Arc<Mutex<DelegationHandleStore>>` 中以 `SHA-256(handle)` 为键保存有界记录（单条序列化 UTF-8 ≤ 4 KiB，总计 ≤ 16 MiB；对 256-bit 随机句柄做 SHA-256 哈希查找，消除逐字节明文前缀时序侧信道；`fingerprint_base` 仅作审计诊断字段，创建幂等始终按 R1 11 字段重算完整指纹），不写 SQLite、不升 schema（保持 v8）、不做迁移。
   - 固定 TTL 120 秒（`now < expires_at`），成功提交后一次性消费（转 `used` tombstone，保留 300 秒；过期转 `expired` tombstone，保留 300 秒）；mutex poison 恢复通过 `clear_poison()` 保证每次异常只执行一次，并借助存活 `RedemptionLease` 区分在途兑换与 panic 孤儿（不复活在途 `redeeming` 句柄，且不丢已提交句柄的 `used` tombstone）；Server 重启后内存清空，旧句柄统一返回 `404 not_found`。
   - 容量与频率硬上限：全局 active ≤ 4096、全局 tombstone ≤ 4096、每账户 active ≤ 64、每父会话 active ≤ 16（tombstone 不计入 per-owner active 配额）；HTTP/WSS 新旧 resolve 与 create 入口共用同一频率账本（每账户 30 次/60s、每父会话 8 次/60s），全局并发探测 ≤ 64。
   - 句柄明文绝不写入日志、错误响应、SQLite、`DelegationSubmit` 或 Web/CLI 投影。

2. **协议三态 `capabilities` 与独立解析帧**：
   - `clowder-protocol` 新增 `TargetResponseWire` / `TargetCapabilitiesWire`（`Absent` / `PresentValid` / `PresentInvalid`），保留字段出现状态与有界错误类别而不保留原始 payload。`PresentInvalid` 无条件映射为 `422 capability_unsupported`，即使同代存在 `list_instances` 工具缓存也绝不回落兼容路径。
   - 新增严格 `deny_unknown_fields` WSS 帧 `delegation_target_resolve` / `delegation_target_resolved` 及 HTTP 端点 `POST /api/delegations/target/resolve`（响应带 `Cache-Control: no-store`）。`resolved_target.capabilities` 固定包含全部 8 个三态能力条目与必填 `tool_source`（`projection` | `catalog_cache`），`blocked` 固定编码为 `state:"blocked", source:"unknown"`。
   - `DelegationCall`（`delegate_task`）与 HTTP `POST /api/delegations` 要求在 `target` 与 `target_handle` 之间严格二选一。旧 `DelegationResult` 与 `DelegationSubmit` 合同保持不变；429 映射分三路：HTTP 均为 `429 + Retry-After`；新 WSS `delegation_target_resolve` 返回 `delegation_target_resolved { ok:false, error:"limit_exceeded", retry_after_secs }`；旧 WSS `delegation_call` 的两条入口均返回严格旧 `delegation_result { ok:false, error:"limit_exceeded" }`（不携带 `retry_after_secs`）。

3. **目录维度当前指针、权威摘要与锁序原子性**：
   - 目录快照按 `(environment_id, connection_generation, instance_id, requested_directory)` 维护唯一 current pointer（`canonical_directory` 存为值而非键）与单调递增 `revision`（单项 ≤ 256 models、≤ 32 variants/model、≤ 64 KiB，总预算 ≤ 8 MiB）。任何成功、malformed、超限、失败或取消探测（取消由同步 `Drop` guard 触发）都会在 `generation_gate` 内推进 `revision` 并在失败类路径清除旧值。
   - `catalog_digest` 为 32 字节 SHA-256（原始 ASCII 前缀 `clowder-catalog-v1` 无长度前缀 + u32 LE 长度前缀字段 + u64 LE generation + 单字节标志与 8 能力条目 + UTF-8 排序去重成员）。
   - `list_instances` 仅维护 `(environment_id, generation, instance_id)` 级工具缓存，绝不授予 `supports_delegation`；目录 canonical/models/supports_delegation/projection 只来自同目录 `check_directory` 快照，WSS `list_targets` 在无同代有效目录快照时 fail-closed 返回 `supports_delegation: false`，任何换代、实例重注册/移除、缓存驱逐或失败/取消响应均使绑定失效；WSS `delegation_target_resolve` 严格模式解析失败沿用 `delegation_call` 的零回帧丢弃策略。
   - 句柄兑换严格固定锁序：handle mutex 置 `redeeming` → 释放 mutex → 无锁网络 probe（已发出的 probe 由同步 `Drop` guard 兜底失效，离线/吊销/并发许可等 probe 前早退由 Presence/代次/gate 兜底）→ 取 `generation_gate` 复核当前指针/`revision`/`canonical`/`digest`/成员/工具/8 能力/代次/环境/外层 epoch → 同一 gate 内同步 SQLite `IMMEDIATE` create/idempotency CAS → 释放 gate → handle mutex 提交 `used` 或恢复。handle mutex 绝不跨网络、gate 或 SQLite；SQLite 提交前取消/失败/panic 恢复 `active`（过期转 tombstone），提交后必转 `used` 不可回退重放。`takeover`/`revoke` 先在 `generation_gate` 内提交 DB CAS，再更新句柄外层 epoch 失效索引（仅在 DB CAS 成功提交后更新）。
   - R4 幂等预查保持先于在线检查与 probe；句柄幂等命中或指纹冲突均不消费未消费句柄。旧 HTTP/WSS `target` 入口与新句柄入口共用同一权威解析器与频率账本；目标 Daemon preflight 继续保留为最后一道防线。

## 备选方案

- **SQLite 持久化 `target_handle` 表**：可跨 Server 重启保留短生命周期句柄，但会迫使 schema 升至 v9、引入表/迁移/启动清理与磁盘清理复杂度，违背 #195 保持 schema v8 与零迁移的约束，因此未采用。
- **无状态 HMAC 签名自包含令牌**：虽无需服务端内存表，但无法可靠实现一次性消费防重放、`redeeming` 并发互斥与 takeover/revoke 即时吊销，且体积易膨胀，因此未采用。

## 影响

- Server 保持 SQLite schema v8，无数据库迁移或回滚负担；如需回滚，只需停止新 resolve 或回退代码，进程内现存句柄随进程重启自动失效。
- 旧 HTTP/WSS `target` 调用方仍保持向后兼容，但必须通过真实模型目录与能力校验（不再放行空模型或未知工具），且共用账户/父会话频率账本。
- 父 Daemon 侧对新 WSS `delegation_target_resolve` 帧的实际消费留待 #107 接入；本票仅完成协议、Server 实现与协议级集成验证。
