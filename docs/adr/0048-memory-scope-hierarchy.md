# ADR 0048: 多级记忆体系（全局 / 项目 / Session × 管家 / RoleAgent）

- **状态**: Accepted（2026-12-10 用户确认；P0 已交付：migration 0056/0057、`MemoryReader` 作用域收口、decay + 召回刷新、KV 迁出）
- **日期**: 2026-12-10
- **决策者**: user + conductor
- **依赖**: ADR-0019（Role/Agent 记忆绑定）、ADR-0025（B1/B2 资产分层）、ADR-0029（管家任务派发）、ADR-0043（缓存优先上下文管理）、ADR-0044（语义检索）
- **关联代码**: `store/repos/memory.rs`、`plugins/memory.rs`、`plugins/memory_decide.rs`、`plugins/loop_engine.rs`、`orchestrator/group_chat.rs`、`facade.rs`、`steward/{kernel,llm_loop,snapshot,tools}.rs`、`plugins/approval_gate.rs`、`evolution/{research,reflection,preference}.rs`

## 背景

现状记忆是**两级**（全局 + per-Role 私有），且与工作区完全解耦：

| # | 事实 | 证据 |
|---|---|---|
| K1 | `memory_entries` 无 `workspace_id`，跨工作区共享；`sessions/tasks_runs/schedules/proposals` 都有工作区隔离 | `migrations/0001_init.sql`、`0017_sessions_workspace.sql`、`store/repos/memory.rs`（全部查询无 workspace 谓词） |
| K2 | 可见性只有 `role_id` 一个维度：`WHERE role_id = ? OR role_id IS NULL` | `store/repos/memory.rs:47/97/181/384` |
| K3 | 管家无 per-turn 记忆召回，只靠 `read_app_state` 工具读 `user_profile` 快照 | `steward/llm_loop.rs:291`、`steward/snapshot.rs:151` |
| K4 | `layer='working'` 是死层（无任何写入点） | `plugins/memory.rs:209` |
| K5 | `memory_entries` 被当 KV 复用：审批敏感工具策略、联网学习授权 | `plugins/approval_gate.rs:54`、`evolution/research.rs:233`、`steward/events.rs:233` |
| K6 | 记忆 digest 插在 `history_len`（历史末尾），群聊直接拼进 system prompt —— 触及 ADR-0043 冻结前缀不变量 | `plugins/loop_engine.rs:663`、`orchestrator/group_chat.rs:405` |

需求：建立 **全局 / 项目 / Session** 三级作用域 × **管家 / RoleAgent** 两类读者的记忆体系；管家可读全局+项目+Session，RoleAgent 只可读项目+Session。

## 决策

| # | 决策点 | 选择 |
|---|---|---|
| D1 | 存量回填 | **方案 B**：`source_session_id` 非空 → `scope='session'`；否则 `global`。`user_profile=1` 一律 `global` |
| D2 | 全局记忆对 RoleAgent 的可见性 | **不可见**；仅经**管家下发**（含随任务下发）或**用户授权**物化为项目级副本后可见 |
| D3 | 管家与 role 私有记忆 | 管家**对话内不可读** `role_id` 非空行；仅系统路径（cleanse / reflection / research）全量可见 |
| D4 | RoleAgent 写全局 | **需用户同意或管家同意**（管家下发任务时可携带授权）；未授权直接拒绝 |
| D5 | Session 记忆寿命 | **固定 TTL**（不随会话删除/归档联动失效） |
| D6 | `kind='setting'` 的 KV | **本次迁出** `memory_entries`，落 `app_settings` |
| D7 | 可见性收口点 | 单一 `MemoryReader` 解析器；repo 层全查询下推谓词；写入侧同样校验 |
| D8 | 授权实现形态 | **物化副本**（不做 per-row 可见性例外），源行不动，撤销 = 失效副本 |
| D9 | 维度正交 | `scope`（可见性）× `layer`（生命周期层）× `role_id`（角色私有）× `source_session_id`（溯源，不再承担隔离） |
| D10 | 缓存纪律 | 记忆 digest 只落**易变尾部**，禁止进 system / 冻结前缀（ADR-0043 不变量 1/2） |
| D11 | Session TTL 默认值 | **14 天**（业界 warm episodic 层为"天–周"；7 天会先于自然变冷砍掉仍有价值的事件） |
| D12 | recency decay | **纳入 P0**：加 `last_recalled_at` 列 + 衰减打分（召回刷新），TTL 只做存储上界/擦除，不做排序机制 |
| D13 | 双时态失效值 | **纳入 P1**：`valid_to` 写**新事实的 `valid_from`**（T 轴），系统发现时刻另存 `invalidated_at`（T′ 轴）；不删行 |

### 1. 作用域模型与不变量

```sql
-- migrations/0056_memory_scopes.sql（只增不改）
ALTER TABLE memory_entries ADD COLUMN scope        TEXT NOT NULL DEFAULT 'global';
ALTER TABLE memory_entries ADD COLUMN workspace_id TEXT;   -- global 时 NULL
ALTER TABLE memory_entries ADD COLUMN session_id   TEXT;   -- 仅 session 时非空
ALTER TABLE memory_entries ADD COLUMN origin_memory_id TEXT; -- 授权物化副本的源行
ALTER TABLE memory_entries ADD COLUMN grant_id         TEXT; -- 产生该副本的授权 id
ALTER TABLE memory_entries ADD COLUMN last_recalled_at INTEGER; -- NULL = 从未召回（decay 起点回落 created_at）
ALTER TABLE memory_entries ADD COLUMN invalidated_at   INTEGER; -- T′ 轴：系统发现失效的时刻（与 valid_to 的 T 轴分离，D13）

CREATE INDEX idx_memory_scope ON memory_entries(scope, workspace_id, session_id, valid_to);
CREATE INDEX idx_memory_origin ON memory_entries(origin_memory_id);
CREATE INDEX idx_memory_recall ON memory_entries(last_recalled_at);
```

不变量（repo 层校验 + 迁移测试断言；若 SQLite 拒绝 `ADD COLUMN` 带 CHECK 则不为此重建大表）：

- `global` ⇒ `workspace_id IS NULL AND session_id IS NULL`
- `project` ⇒ `workspace_id NOT NULL AND session_id IS NULL`
- `session` ⇒ `workspace_id NOT NULL AND session_id NOT NULL`

`layer='working'` 本次**不实现**（K4）：注释与枚举保持现状但明确标注未落地，避免再留"承诺了没兑现"的名字。

### 2. 可见性解析器（单一收口点）

```rust
pub enum MemoryAudience { Steward, Role, System }

pub struct MemoryReader {
    pub audience: MemoryAudience,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub role_id: Option<String>,
}
```

读谓词（`valid_to IS NULL` 恒成立）：

| audience | 谓词 |
|---|---|
| Steward | `scope IN ('global','project','session') AND (workspace_id IS NULL OR workspace_id=:ws) AND (session_id IS NULL OR session_id=:sid) AND (role_id IS NULL OR role_id='role_steward_main') AND kind<>'setting'` |
| Role | `scope IN ('project','session') AND workspace_id=:ws AND (session_id IS NULL OR session_id=:sid) AND (role_id IS NULL OR role_id=:rid) AND kind<>'setting'` |
| System | 无 scope/role 谓词（保留给 `approval_gate` 迁移过渡、`cleanse`、`reflection`、`research`） |

- 管家的 `session` 维度**只含自己的管家会话**；跨会话读取仅走 System。
- 写入侧对称校验：`Role` 写 `global` 返回 `MemoryError::ScopeNotPermitted`（除非携带已确认授权）；`Role` 写 `role_id` 只能写自己。
- `MemoryService` 的 `remember/recall/list/invalidate` 全部改收 `MemoryReader`，`role_id: Option<String>` 参数退役。
- 谓词必须下推到 **全部** 查询：`search`、`search_fts`、`list`、`list_user_profile`、`search_vector`、`embedding_coverage`、`rows_missing_embedding`、`dedup_active`（GROUP BY 键加 scope 三列，否则跨 scope 误合并）、`retire_before`、`purge_invalidated_before`。
- 召回排序：检索分数为主，`scope` 作次级 tie-break（session > project > global），并加**每 scope 配额**（建议 2/3/3），避免某层饿死其他层。
- **recency decay（D12）**：最终排序分 = 检索分 × 衰减因子；衰减因子按 `now - COALESCE(last_recalled_at, created_at)` 计算，半衰期由 `MemoryPolicy.decay_half_life_hours` 控制（默认 138h ≈ 5.8 天，对齐 Generative Agents 的 `0.995^h`）。
- **召回刷新**：只有真正进入上下文的那批命中行（top-k）回写 `last_recalled_at`，且为 best-effort 批量写——recall 不得因写而阻塞（ADR-0044 的"读不阻塞写、写不阻塞网络"纪律）。

### 3. 授权与下发（D2 / D4 / D8）

```sql
-- migrations/0057_memory_grants.sql
CREATE TABLE memory_grants (
    id                  TEXT PRIMARY KEY,
    kind                TEXT NOT NULL CHECK (kind IN ('publish_global','dispatch_to_project')),
    origin_memory_id    TEXT,              -- 源行（publish_global 时为待发布的 project/session 行）
    target_workspace_id TEXT,              -- dispatch_to_project 必填
    content             TEXT NOT NULL,     -- 物化内容快照（源行后续失效也不悬空）
    requested_by        TEXT NOT NULL,     -- role:<id> | steward | user
    decided_by          TEXT,              -- user | steward
    status              TEXT NOT NULL DEFAULT 'pending'
                        CHECK (status IN ('pending','confirmed','denied','revoked')),
    source_session_id   TEXT,
    created_at          INTEGER NOT NULL,
    decided_at          INTEGER
);
CREATE INDEX idx_memory_grants_status ON memory_grants(status);
CREATE INDEX idx_memory_grants_workspace ON memory_grants(target_workspace_id, status);
```

- **授权 = 物化副本**：`confirm` 时插入新 `memory_entries` 行（目标 scope，写 `origin_memory_id` + `grant_id`），源行不动；`revoke` = 失效副本 + `status='revoked'`。可见性解析器里**不出现任何 per-row 例外**。
- **管家下发**：管家工具 `memory_dispatch` 产生 `dispatch_to_project` 授权；随 ADR-0029 `create_background_task` / `dispatch_task_now` 的 payload 携带 `memory_grant_ids`，任务物化时一次性 `confirm`（`decided_by='steward'`）。
- **用户授权**：Settings 记忆面板 + 收件箱（独立查询，**不复用 `proposals`**——那张表语义是组队草案）。
- **RoleAgent 发布全局**：工具 `memory_publish_global` 只产生 `pending` 授权，不写 global 行；用户或管家确认后才物化。
- 管家工具面新增：`memory_recall` / `memory_write(scope)` / `memory_dispatch` / `memory_grant_decide`；RoleAgent 工具面新增 `memory_write(scope=project|session)` / `memory_publish_global`。`tools/adapter_steward.rs:40` 的 annotations 表必须补齐（未登记工具按 fail-closed 处理）。

### 4. 生命周期与保留（D5）

`MemoryPolicy` 增 per-scope TTL（`retention_days` 保留为兼容别名）：

```rust
pub struct MemoryPolicy {
    pub retention_days: u32,          // 兼容：回落等同 project_retention_days
    pub session_retention_days: u32,  // 默认 14（D11）
    pub project_retention_days: u32,  // 默认 90
    pub global_retention_days: u32,   // 默认 0 = 不自动退役
    pub decay_half_life_hours: u32,   // 默认 138（≈5.8 天），D12
    // retrieval / embedding 字段不变
}
```

- `retire_before` → `retire_before_scope(conn, scope, cutoff)`；`remember` 内的即时 retention 按本次写入 scope 触发。
- `purge_invalidated_before` 保持全表 + 30 天宽限。
- 会话软删除/归档**不再**联动失效 session 记忆（固定 TTL 语义）。
- **三种遗忘操作严格分离**（业界共识，混为一谈是常见设计错误）：decay → 只管排序；`valid_to`/`invalidated_at` → 只管真值（supersession）；`delete` → 只管权利（用户显式擦除）。`retire_before` 降级为**纯存储上界**，不承担排序与权利语义。
- global 永不自动退役 ≠ 永远召回：靠 decay 排序 + supersession 失效 + 用户显式擦除三条路径覆盖。

### 5. KV 迁出（D6）

| 现状 | 目标 |
|---|---|
| `approval_sensitive_tools=<json>`（`memory_entries`, `kind='setting'`, tag `setting`） | `app_settings` key `approval.sensitive_tools`（JSON 数组） |
| `evolution_online_authorized=<bool>`（同上） | `app_settings` key `evolution.online_authorized`（`"true"`/`"false"`） |

- 迁移内搬迁：取最新一条 `valid_to IS NULL` 且 `kind='setting'` 且 content 前缀匹配的行 → `INSERT OR IGNORE INTO app_settings(key,value,updated_at)`；随后把这些行 `valid_to = now`（bitemporal，不物理删）。
- 调用方改造：`approval_gate::{set,read}_sensitive_tools`、`evolution::research::{set_online_authorized,online_authorized}`、`steward/events.rs` 转发函数全部改走 `repos::settings`（同步阻塞连接，去掉 `MemoryService` 依赖）；`commands.rs:3767/3775` 的 `legacy_auth` 读同步改源。
- `steward_ai.online_authorized` 列（0028）降级为历史只读，P3 清理——至此联网授权有 `evolution_settings.online_learning.authorized` / `app_settings` / `steward_ai` 三处来源，本次收敛到 `app_settings`。
- reader 侧保留 `kind<>'setting'` 兜底，防漏迁。

### 6. 存量回填（D1 = 方案 B）

```sql
UPDATE memory_entries
SET scope = 'session',
    session_id = source_session_id,
    workspace_id = (SELECT s.workspace_id FROM sessions s WHERE s.id = memory_entries.source_session_id)
WHERE source_session_id IS NOT NULL
  AND user_profile = 0
  AND EXISTS (SELECT 1 FROM sessions s WHERE s.id = memory_entries.source_session_id);
-- source_session_id 为 NULL → 保持 scope='global'
-- user_profile = 1 → 一律 global（否则用户画像随老会话一起消失）
-- 源会话不存在/查不到 workspace → 回落 global（不破坏不变量；管家可见、RoleAgent 不可见）
```

**后果（必须显式告知）**：历史 turn 级长期记忆在升级后**立即对其他会话不可见**（含已归档/已删除会话的孤儿行），只能等 TTL 失效或经管家 `memory_dispatch` / 用户授权重新物化。缓解措施：

- 提供 `nuomi memory list-orphans`（列出 session-scope 且源会话已删/归档的行）与管家 `memory_promote` 补救路径；
- 迁移测试断言"无一行违反 scope 不变量"。

### 7. 缓存纪律（D10）

- `loop_engine` 的 digest 当前插在 `history_len`（`plugins/loop_engine.rs:663`）——P1 必须核对该位置是否落在已发送段内；若落在，移到易变尾部。
- `group_chat.rs:405` 把 digest 拼进 system prompt —— 必须改为尾部消息（system 属冻结前缀）。
- 管家 `llm_loop` 的 per-turn recall 结果 append 到 `pending`（易变尾部），**不进 system prompt**。
- 同一查询必须产生同一字节序列：沿用现有确定性排序（score → layer → created_at → id），新增 scope tie-break 不得引入非确定性。
- decay 引入时间变量，会破坏"同一查询同一字节序列"（ADR-0044 K6）：**把 `now` 量化到小时桶**再计算衰减因子，保证同一小时内的重复召回字节一致；digest 本身只在易变尾部，不影响冻结前缀。

### 8. IPC 与 UI

- `rememberMemory` / `recallMemory` / `listMemory` 增 `scope` / `workspaceId` / `sessionId`；`MemoryEntryDto` 增 `scope`/`workspaceId`/`sessionId`/`originMemoryId`/`grantId`。
- 新增 `listMemoryGrants` / `decideMemoryGrant`。
- `MemorySection` 增 scope 筛选与授权操作；`EvolutionSettingsPanel` 增三项 TTL。
- 契约先行：Rust 类型变更同提交内 `pnpm contracts:gen` + 更新消费端。

## 分期与门禁

| 期 | 内容 |
|---|---|
| **P0** | migration 0056（scope 三列 + origin/grant + `last_recalled_at` + `invalidated_at` + 索引 + 回填 + KV 搬迁）+ 0057（授权表）+ `MemoryScope`/`MemoryReader` + repo 全查询收口 + `MemoryService` 新签名 + System 旁路 + **decay 打分与召回刷新（D12）** + 可见性矩阵表驱动单测 + KV 调用方改源 |
| **P1** | RoleAgent 侧：`loop_engine` / `group_chat` / `facade` 自动写（session）/ `sessions::workspace_id_of` / 记忆工具 / 发布全局授权流 / **双时态失效值修正（D13：`memory_decide::apply` 写新事实 `valid_from` + `invalidated_at`）** |
| **P2** | 管家侧：per-turn recall（易变尾部）/ snapshot 三 scope 聚合 / 管家记忆工具 / 下发随任务授权 |
| **P3** | 治理：per-scope TTL 接线、dedup scope 化、embedding 覆盖与 reindex scope 化、IPC + UI + bindings、孤儿行 CLI、`steward_ai.online_authorized` 清理 |

门禁：`cargo fmt --all`；`cargo clippy --all-targets -- -D warnings`；`cargo test -p nuomi-core --lib <模块过滤>`（**不跑全量并行**——已知 `services::authorization::tests` 3 用例会空转）；`pnpm typecheck && pnpm lint && pnpm test`；改 Rust IPC 类型必须 `pnpm contracts:gen`。

**P0 与 P1 必须同批发布**：P0 单独上线会让现有调用方以 `role_id` 语义读到被重标 scope 的行，中间态会泄漏。

## 风险与回滚

| 风险 | 缓解 |
|---|---|
| 回填后历史长期记忆"消失" | 孤儿行 CLI + 管家 promote；迁移前后各跑一次行数/scope 分布断言 |
| 授权副本与源行漂移 | 副本存 `content` 快照 + `origin_memory_id`；源行失效不牵连副本，撤销只失效副本 |
| 可见性谓词漏一处查询 | P0 表驱动单测覆盖 3 audience × 3 scope × role_id 组合；`kind='setting'` 兜底排除 |
| 缓存命中率回退 | digest 全部移出冻结前缀；沿用 ADR-0043 的 `cache_hit_ratio` 门禁 |
| 迁移不可逆 | 只增不改；scope 回滚靠新增迁移反向重标，不编辑 0056 |

## 已确认项（2026-12-10）

| 项 | 结论 |
|---|---|
| `session_retention_days` | **14 天**（D11） |
| `global_retention_days` | **0 = 永不自动退役**；配 decay 排序 + supersession + 用户显式擦除 |
| 管家 session 维度 | **严格只读自己的管家会话**；跨会话/跨 agent 一律显式授权（`memory_grants`），System audience 读全量必须落审计事件 |
| recency decay + `last_recalled_at` | **P0**（D12） |
| 双时态失效值修正 | **P1**（D13） |

### 遗留注意

- `invalidated_at` 列随 0056 在 P0 落地（D13 的 schema 前置），但**写入路径在 P1 才接线**；P0 期间该列恒为 NULL，`valid_to` 仍按现状写 `now`。
- decay 的小时桶量化是缓存纪律的硬约束，不得为了"更精确"改成实时 `now`。

## 实施进度

### P0（2026-12-10 交付）

| 项 | 落地 |
|---|---|
| migration 0056 | `scope` / `workspace_id` / `session_id` / `origin_memory_id` / `grant_id` / `last_recalled_at` / `invalidated_at` + 3 个索引 + D1 回填 + D6 KV 搬迁（软失效，不删行） |
| migration 0057 | `memory_grants` 状态机表（pending → confirmed/denied → revoked） |
| 领域 | `MemoryScope`（默认 `Global`，fail-closed）、`MemoryAudience`（默认 `System`）/ `MemoryReader`、`MemoryPolicy` 三项 per-scope TTL + `decay_half_life_hours` |
| repo | `MemoryFilter`/`RoleFilter` + 单一谓词构造 `push_filter`；`search_scoped`/`search_fts_scoped`/`list_scoped`/`search_vector_scoped`/`embedding_coverage_scoped`；`insert` 前校验 scope 不变量；`dedup_active` 的 GROUP BY 增加 scope 三键；新增 `retire_before_scope` / `touch_recalled` / `get_visible` |
| service | `remember_scoped` / `recall_scoped` / `list_scoped` / `invalidate_scoped` + `MemoryError::ScopeNotPermitted` / `MissingContext`；Role 写 global 硬拒 |
| 衰减 | 排序分 = 位置相关度 × `0.5^(age/half_life)`，`now` 量化到小时桶；top-k 回写 `last_recalled_at`（best-effort，失败不影响召回） |
| KV 迁出 | `approval.sensitive_tools` / `evolution.online_authorized` 落 `app_settings`；`approval_gate`、`evolution::research`、`steward::events`、桌面壳 `commands` 全部改源 |
| 兼容 | 旧 `remember`/`recall`/`list` 保留并委托 `MemoryFilter::legacy(..)`，P1 再切调用方（P0 行为与 pre-0048 完全一致，不单独上线） |

**验证**：`cargo clippy -p nuomi-core -p nuomi-shell --all-targets` 零警告；`cargo test -p nuomi-core --lib plugins::` 94 通过、`store::` 302 通过、`evolution::` 78 通过（新增：5 维可见性矩阵、迁移不变量、KV 搬迁、decay 与召回刷新）；`pnpm typecheck && pnpm lint && pnpm test` 1232 通过；`pnpm contracts:gen` 已重生成 `bindings.gen.ts`。

### P1（2026-12-10 交付）

| 项 | 落地 |
|---|---|
| 读取接线 | `LoopConfig.workspace_id` 新增；`loop_engine` 在有 workspace+session+role 时走 `recall_scoped`，否则保持 pre-0048 规则；`group_chat` 的 system 召回与发言写入同样切换 |
| 写入接线 | `facade` turn 末自动记忆改为 **session scope**（`remember_scoped` + `apply_scoped`），无绑定身份时回落 legacy；群聊发言同样落 session |
| 身份解析 | `sessions::workspace_id_of(conn, session_id)`；facade 每 turn 解析一次并同时喂给 LoopConfig 与工具上下文（`ToolContext.workspace_id` 不再恒为 None） |
| 工具面 | `tools/memory.rs`：`memory_write`（session|project，默认 session，global 参数直接拒绝）+ `memory_publish_global`（只落 pending 授权）；boot 时注册，注解声明为非只读，因此 BTW 只读面自动排除 |
| 授权流 | `services/memory_grants.rs` + `store/repos/memory_grants.rs`：`request_publish_global` / `request_dispatch` / `confirm`（物化副本）/ `deny` / `revoke`（失效副本）/ `list_pending` |
| D13 双时态 | `repos::memory::invalidate_bitemporal`：`valid_to` = 新事实 `valid_from`（T 轴），`invalidated_at` = 系统发现时刻（T′ 轴）；`memory_decide::apply_scoped` 的 UPDATE 走该路径 |

**验证**：clippy 双 crate 零警告；`plugins::` 95、`orchestrator::` 33、`tools::` 88、`store::` 304、`facade::` 17 全通过（新增：双时态 UPDATE、工具作用域拒绝、授权物化/撤销、群聊与 facade 的 scoped 路径）。

### 授权闭环（2026-12-10，P3 提前）

`memory_publish_global` 产生的 pending 授权原本只有服务端出口，模型会说"待批准"而用户看不到也批不了。已补齐：

| 项 | 落地 |
|---|---|
| IPC | `listMemoryGrants(workspaceId?)` + `decideMemoryGrant(grantId, approve)`；确认走 `confirm(..., "user")`、拒绝走 `deny(..., "user")`，都写 `decided_by` |
| DTO | `MemoryGrantDto`（camelCase）+ `MemoryGrant` → DTO 映射 |
| UI | 设置 → 记忆面板顶部渲染待处理请求：内容 + 请求方 + kind + 批准/拒绝；成功后同时失效 `memoryGrants` 与 `memory` 两个查询 |
| i18n | 中英双语（`grantsTitle` / `grantApprove` / `grantDeny` / `grantDecided` / `grantFailed`） |

验证：`pnpm typecheck` / `pnpm lint` 通过；vitest 1232 通过（`MarkdownView` 的 50ms 预算断言复跑通过，属已知抖动）；`cargo clippy -p nuomi-shell` 零警告；`contracts:gen` 已重生成。

### P2（2026-12-10 交付）

| 项 | 落地 |
|---|---|
| 管家逐轮召回 | `steward/llm_loop.rs` 新增 `steward_memory_digest`：reader = `MemoryReader::steward(workspace, session, role_steward_main)`，digest 以 `- [scope] content` 形式 **append 到 `pending` 易变尾部**，绝不进 system（ADR-0043 §1） |
| 管家工具 | `memory_recall`（只读、可重放，进 `REPRODUCIBLE_STEWARD_TOOLS`）、`memory_dispatch`（写 project 并自行 confirm，decided_by="steward"）、`memory_grant_decide`（管家批准/拒绝 RoleAgent 的 publish_global）；内置工具 9 → 12，注解表同步（grant_decide 标 destructive） |
| 授权读取修正 | `steward/cycle.rs` 原先读 `steward_ai.online_authorized` 死列，与 `evolution::research` 的 app_settings 源分叉；已统一走 `research::online_authorized` |

验证：`steward::` 256 通过（新增：digest 只覆盖自己 scopes、工具表 12 项顺序）；clippy 零警告。

### P3（2026-12-10 部分交付）

| 项 | 落地 |
|---|---|
| DTO | `MemoryEntryDto` 增 `scope` / `workspaceId` / `sessionId`，bindings 重生成 |
| UI | 记忆列表显示 scope 徽标 |
| TTL 设置 | `EvolutionSettingsDto` 的 4 个新字段进设置面板：session / project / global TTL + 近因半衰期；中英 i18n 同步 |
| 授权闭环 | （见上节）IPC + 面板批准/拒绝 |
| 手工写入作用域 | `rememberMemory` 增 `scope`（global\|project）：project 写聚焦工作区（无工作区报 `memory.no_workspace`），session 明确拒绝（设置面板没有会话上下文，静默写 global 才是更坏的失败）；面板加作用域下拉 + 可见性提示 |

验证：`pnpm typecheck` / `pnpm lint` 通过；vitest 1232 全绿；i18n JSON 校验通过。

### 遗留项收尾（2026-12-10，全部完成）

| 遗留 | 落地 |
|---|---|
| snapshot 三 scope 聚合 | `snapshot::read` 增 `session_id: Option<&str>`；记忆段改用 `list_scoped` + steward reader（global + 本项目 project + 本会话 session，排除其他 agent 私有行与 `kind='setting'`），不再只读 user_profile。3 个调用点同步（工具 / 逐轮快照检查 / 意图提示传 `None`） |
| 下发随任务携带授权 | `create_background_task` 增 `memory_grant_ids` 参数：建卡后逐个 `confirm(..., "steward")`，结果回传 `confirmed_memory_ids`——任务与它依赖的记忆不再跨轮次落地 |
| 孤儿行 CLI | `nuomi memory list-orphans [--limit n]` + `repos::memory::list_orphan_session_rows`（session 作用域且会话已删/归档/缺失），只读，打印时给出 TTL 提示 |
| 面板 scope 筛选 | `listMemory` IPC 增 `scope: Option<String>`（非法值报 `memory.invalid_scope`），service 新增 `list_filtered`；面板加「全部/全局/项目/会话」下拉，queryKey 带 scope |
| `steward_ai.online_authorized` 列 | migration 0058 `DROP COLUMN`；`StewardAi` 去掉字段、repo SQL 与全部构造点/测试同步；新增迁移测试断言列消失且其余列值保留 |

验证：clippy 三 crate 零警告；`store::` 304 + 迁移 30、`steward::` 256、`tools::` 88、`plugins::` 95、`nuomi-cli` 全通过；`pnpm typecheck`/`lint` 通过，vitest 1232 全绿。

## 复核修正（2026-12-10，提交后审计）

对 `4572b75` 做逐条代码核对，发现 6 处偏差并修复：

| # | 问题 | 修正 |
|---|---|---|
| A | `group_chat` 把记忆 digest 拼进 **system prompt**（缓存前缀） | 改拼到 user 消息尾部（易变尾部）；`loop_engine` 经核对确认 digest 位于 `history_len`（历史之后、本轮 user 之前）即未发送尾部，补注释记录结论与"残余成本来自瞬态而非位置" |
| B | `facade` 自动记忆在缺 workspace/role 时回落 legacy → 写 global（谁都不见） | 回退分支改为不写，只记 debug 日志 |
| C | 面板 scope 筛选不限工作区：选「项目」列出所有工作区 | project/session 过滤绑定聚焦工作区；无聚焦工作区报 `memory.no_workspace` |
| D | `apply_scoped` 的 UPDATE 分支只按 id 失效，不校验可见性 | 新增 `invalidate_bitemporal_scoped`（先 `get_visible` 再关窗），与 DELETE 分支对称 |
| E | `enforce_retention` 仍全 scope 退役（会把 global 一起退役） | 改为按 `retention_days_for` 逐 scope 执行，TTL=0 直接跳过；签名去掉外部天数 |
| F | `deleteMemory` 无 scope 校验 | 明确为「用户擦除」系统面并在代码注释记账（面板展示全 scope，人要求删除不应被要求证明 scope） |

新增测试：`retention_is_per_scope_and_never_retires_global`、`invisible_rows_cannot_be_closed_bitemporally`。验证：clippy 三 crate 零警告；`plugins::` 97、`orchestrator::` 33、`steward::` 256、`tools::` 88、`store::` 305、`facade::` 17 全通过；前端 typecheck/lint 通过、vitest 1232 绿。
### 复核修正第二轮（2026-12-10）

第一轮只修了 `facade` 的写回退；同一失败模式在另外三处仍可达（`GroupChatInput.workspace_id` 注释明写 `None` = legacy/CLI path，`team_runner` 签名也是 `Option`）：

| 位置 | 问题 | 修正 |
|---|---|---|
| `orchestrator/group_chat.rs` 发言写入 | 无 workspace 时回落 `remember` → 写 global（与 B 同类的静默黑洞） | 改为不写 + debug 日志 |
| `orchestrator/group_chat.rs` system 召回 | 无 workspace 时回落 legacy `recall`（`MemoryFilter::legacy` 无 scope 谓词）→ **RoleAgent 读到 global**，违反 D2 | 改为不读 + debug 日志 |
| `plugins/loop_engine.rs` 召回 | workspace/session/role 任一缺失即回落 legacy `recall`（facade 无 overlay role 时 `role_id=None`，必然命中）→ 同上违反 D2 | 改为不读 + debug 日志 |
| `plugins/memory.rs` | 非 scoped `invalidate_bitemporal` 已无生产调用方，仍是 `pub`（与 E 同类的陷阱 API） | 删除；repo 层函数保留，仅由 scoped 包装调用 |

测试：两个依赖 legacy 召回的 loop_engine 用例改为 scoped 身份播种；新增 `unbound_loop_recalls_nothing`（全局行不得进入无绑定 loop 的请求）。验证：clippy 三 crate 零警告；`plugins::` 98、`orchestrator::` 33、`facade::` 17、`steward::` 256 全通过。

**读回退为什么必须删而不是保留**：legacy 过滤器同时缺 scope 谓词与 `kind<>'setting'` 兜底，它不是"更宽的兼容读"，而是"绕过可见性模型"。保留它等于给每个未绑定路径留一条 D2 旁路。
