# ADR 0049: Provider 绑定链路完整性（Role / 管家 / Team 统一解析与失败显式化）

- **状态**: Accepted（2026-12-23 用户确认「按建议执行」：Q1=A / Q2=A / Q3=A / Q4=B / Q5=A / Q6=A）
- **日期**: 2026-12-23
- **决策者**: user + conductor
- **依赖**: ADR-0011（Settings 运行时统一 / 配置即执行）、ADR-0012（Role Agent 与 CLI 会话）、ADR-0019（RoleAgent 记忆绑定）、ADR-0043（缓存优先上下文管理）、ADR-0048（记忆作用域）
- **关联代码**: `services/team_runner.rs`、`services/single_role_materializer.rs`、`services/conversation_service.rs`、`services/reference_pre_check.rs`、`services/capability_router.rs`、`services/role_director.rs`、`orchestrator/input.rs`、`steward/{kernel,settings,llm_loop}.rs`、`providers/{secrets,model_defaults,openai,anthropic,master,pool,catalog}.rs`、`domain/entities.rs`、`src-tauri/src/commands.rs`、`src/features/settings/{RoleBindingPanel,RoleForm,ProviderForm}.tsx`、`src/lib/conversation/roleReady.ts`

## 背景

「Provider 接入到 RoleAgent / 管家 Agent」这条链路能跑通，但存在**静默降级、设置不生效、写回丢数据**三类问题。核心症状是：用户在 Settings 里配好并绑定 Provider 后，运行时可能**悄悄换用另一个供应商**、或把协议标签当模型名发上线、或绑定被无声清空。

### 事实清单（读码结论，2026-12-23 @ `9e4c3fc`）

| # | 事实 | 证据 |
|---|---|---|
| K1 | **无密钥端点被物化层整体跳过**，且不存在"免密钥"模式 | `services/team_runner.rs:109-118`（`resolve_api_key` 返回 `None` → `continue`）；`providers/secrets.rs:89-101`（无 `keyring_ref` 且无 env → `None`）。而连通性探测与拉模型列表**允许空 key**（`providers/catalog.rs:74-86`）→ 本地端点（Ollama / vLLM / LM Studio）"测试连接通过、模型能拉下来，但运行时该 provider 根本不存在" |
| K2 | 绑定目标缺失时**静默回落 default provider**，不报错 | `services/single_role_materializer.rs:213-215`（`.or_else(\|\| materialized.default.clone())`） |
| K3 | 模型 id 回落成**协议标签**并被发上线 | `single_role_materializer.rs:115`、`team_runner.rs:257`、`role_director.rs:152`、`steward/kernel.rs:185` 均 `unwrap_or_else(\|\| provider.id().to_string())`；而 `providers/openai.rs:273` / `anthropic.rs:287` 的 `id()` 返回字面量 `"openai_compatible"` / `"anthropic_compatible"`。被跳过的 provider 不会进 `models`（`team_runner.rs:167` 在 `continue` 之后），故 K1/K2 必然走到 K3 |
| K4 | 多绑定 `provider_ids` 在**所有执行路径都不被识别** | `single_role_materializer.rs:199-215`、`orchestrator/input.rs:86-98`（`model_for`）、`orchestrator/input.rs:126-133`（`ProviderResolver::resolve`）、`steward/kernel.rs:155` 全部只读 legacy 单列 `provider_id`；只有 `capability_router.rs:169-178`（`binding_score`）读 `provider_ids` → **路由打分认多绑定，实际执行不认** |
| K5 | 删除 provider 后**不回填** `provider_id` | `services/reference_pre_check.rs:108`（`SET provider_id = NULL`）+ `:123`（仅从 `provider_ids` 剔除）→ 角色"看起来还绑着 p2"，实际 `provider_id = None` |
| K6 | 就绪判定只看 `provider_id` | `services/conversation_service.rs:138`、`services/reference_pre_check.rs:21`、前端 `src/lib/conversation/roleReady.ts:48-50` → K5 产生的角色被判未绑定、从选择器消失，但既有会话仍引用它 → 落到 K2 |
| K7 | `settings.enabled` 在**物化层完全不过滤** | `team_runner.rs:108-170` 无 `enabled` 判断；对比 `providers/pool.rs:176`（warm）与 `capability_router.rs:209`（`pick_provider`）都检查 `enabled_setting()` → **三处语义不一致**：设置里关掉 Provider，Role/管家照样使用 |
| K8 | Role 的 `max_tokens` 在单聊 / 管家 / 编辑器问答 / AI 提交 / 旁问**全部不生效** | `RoleOverlay` 无该字段（`single_role_materializer.rs:21-27`）；`facade.rs:1146-1160` 只注入 system prompt / tool allowlist / temperature；`steward/llm_loop.rs:570` 恒 `max_tokens: None`。而三种编排拓扑都读 `role.max_tokens`（`orchestrator/pipeline.rs:57`、`router.rs:141`、`group_chat.rs:451`）→ 同一角色在群聊受约束、单聊不受 |
| K9 | Role 设了 temperature 就**静默废掉模型级 reasoning 等级** | `providers/model_defaults.rs:52-70`（`has_sampling_override` 为真则不继承 reasoning）；Role temperature 必经 `facade.rs:1152-1157`（turn hook）/ `steward/kernel.rs:212` + `llm_loop.rs:568` → UI 上两个都能填，同时填只有一个生效且无提示 |
| K10 | 能力校验用 **provider 级 union**，不是实际绑定的那个模型 | `domain/entities.rs:588-607`（`capability_union` 取全部模型并集）；绑定时 `src-tauri/src/commands.rs:4827-4855`；管家视觉能力 `steward/kernel.rs:196-215` → 角色要求 `image` 时可绑到"仅一个模型支持 image"的 provider 再 pin 到不支持的模型，校验照样通过 |
| K11 | 模型 pin / `default_model` 缺乏校验 | `entities.rs:504-509`（`resolve_model` 不校验 `default_model ∈ models`）；角色路径 `params.model_id` 完全无校验；管家仅在**写入时**校验（`steward/settings.rs:506-541`），provider 模型列表事后变更 → stale pin 直发上线 |
| K12 | 角色 upsert 按 **name 幂等 + 全量覆盖 params** | `src-tauri/src/commands.rs:4884-4896`（`prev.params = role.params`）；`RoleBindingPanel.tsx` 每次从空对象重建 params（只写 `agent_profile_id` / `model_id` / `memory`）→ 保存一次绑定即丢掉 `description` / `domain_tags` / `preset` 与 legacy `params.capabilities`（后者被 `Role::capability_tags()` 用于路由，`entities.rs:655-680`）；`RoleForm.tsx` 提交 `providerId: null, params: {}` → **同名"新建"会静默解绑已绑定角色** |
| K13 | 管家 `update_binding` 整体重写 `role.params` | `steward/settings.rs:549-568`（Provider / CLI / None 三分支都重写）→ 丢 `memory` 等键；且只校验"provider 存在 + pin 在列表内"，不校验 `enabled` / 是否有 key / 能力覆盖 → 绑定保存成功但运行时 `resolve_steward_binding` 返回 `None`，UI 提示"管家尚未绑定"（`steward/kernel.rs:159-162`）——**错误信息指向错误的原因** |
| K14 | keyring 引用按 **name**，env 兜底按 **id** | `src-tauri/src/commands.rs:3263`（`provider/{name}`）vs `providers/secrets.rs:105`（`NUOMI_PROVIDER_<ID>_API_KEY`）→ 改名同时换 key 会留孤儿密钥；改名 / 同名重建可能互相覆盖密钥 |
| K15 | 诊断事件携带的是协议标签而非 ProviderConfig id | `src-tauri/src/commands.rs:397-403` / `624-626` 传 `provider.id()` → 排查"到底用了哪个 provider"时事件与日志都定位不到 |
| K16 | 死代码与"UI 可填但无效"的设置 | `providers/master.rs`（`MasterSlaveRouter` / `SlaveAsTool` 无任何生产构造点，`fallback_order` 出 repo 无人读）；`entities.rs:267-274` 的 `timeout_secs` / `retry` / `max_concurrency` / `roles` 全仓无消费点，但 `ProviderForm.tsx` 高级面板可填（`priority` 有消费点，仅 `capability_router`） |
| K17 | 每轮全量物化 | 管家每条消息跑一次 `materialize`（`steward/kernel.rs:150-152`）：读全部 provider + 全部 enabled CLI profile + 逐个 keyring 读取；proxy provider 每次新建 `reqwest::Client`（`team_runner.rs:120-127` + `pool.rs:60-72`）→ 连接池不复用 |

### 根因归纳

1. **绑定解析没有单一收口点**：`provider_id` / `provider_ids` / `params.agent_profile_id` / `params.model_id` 四个来源被 5 处代码各自解读（K4/K5/K6/K11）。
2. **失败被当成"降级"而非"错误"**：解析失败 → 换 default（K2）→ 模型也查不到 → 拿协议标签兜底（K3）。整条链上没有任何一步会告诉用户"你的绑定没生效"。
3. **配置写入是全量覆盖语义**（K12/K13），而 UI 只提交自己认识的字段。

## 决策

| # | 决策点 | 选择 |
|---|---|---|
| D1 | 绑定解析收口 | 新增 core 单一解析器 `RoleBinding::resolve(role, catalog)`，返回**有序候选 provider id 列表 + 显式失败原因**；所有执行路径只经由它。`provider_ids` 为唯一权威，`provider_id` 降级为兼容列（读时忽略、写时保持同步） |
| D2 | 绑定失败语义 | **硬失败**：候选全部不可用 → `BindingError`（区分 `NotBound` / `TargetMissing` / `Disabled` / `NoCredential` / `NoModel` / `CapabilityMismatch` / `ModelNotFound`），IPC 映射 `role.binding_*` + UI 引导。**禁止回落 `materialized.default`**。仅当角色确实未绑定任何目标（`provider_ids` 空且无 `agent_profile_id`）时保留 default / env 兜底（ADR-0011 语义不变） |
| D3 | 协议标签禁止上线 | 删除四处 `unwrap_or_else(\|\| provider.id().to_string())`（K3），改为 `BindingError::NoModel`；CLI 绑定因忽略 `ChatRequest.model` 可保留占位，但不得用于 HTTP provider |
| D4 | 免密钥端点 | `ProviderSettings` 增 `auth_mode`（`bearer` \| `none`；缺省按协议推断为 `bearer`）；`auth_mode = none` 时 `resolve_api_key` 返回 `Some(String::new())` 使端点可物化。**零 migration**（落 `params.settings`） |
| D5 | `enabled` 语义统一 | 物化层过滤 disabled（对齐 `pool.rs:176` / `capability_router.rs:209`）；被禁用的 provider 归入 D2 的 `BindingError::Disabled`，**不静默换供应商** |
| D6 | Role overlay 补齐 | `RoleOverlay` 增 `max_tokens`（预留 `top_p`），`facade` turn hook 与 `StewardBinding` / `llm_loop` 同步注入，使单聊 / 管家 / 编辑器问答 / AI 提交 / 旁问与三种编排拓扑行为一致 |
| D7 | 采样 vs 推理等级冲突 | **保持现有优先级**（显式 sampling 覆盖优先），但必须**显式化**：发 `provider.param_conflict` 事件 + 设置页双向标注。备选方案见「待确认项」 |
| D8 | 能力校验落到模型 | 新增 `ProviderConfig::model_covers(model_id, required)`；绑定时与运行时都按**解析出的 model** 校验，不再用 provider union（K10） |
| D9 | 模型 pin 校验 | 写入时校验 `params.model_id` / `default_model` ∈ `settings.models`（列表非空时）；运行时 stale pin → `BindingError::ModelNotFound`（K11） |
| D10 | 写回不丢数据 | `impl_upsert_role` 改为**合并 params**（保留未知键），前端不再全量覆盖；同名 upsert 若会清空已有绑定则**拒绝**并返回 `role.name_conflict`（K12）。备选见「待确认项」 |
| D11 | keyring 引用改 id | 改 `provider/{id}`；读时兼容旧 `provider/{name}`（读到旧 ref 时按 name 解析并重写）。`keyring_ref` 已是 TEXT 列，**零 migration**（K14） |
| D12 | 死代码与未消费设置 | 不允许"UI 可填但无效"：`MasterSlaveRouter` / `SlaveAsTool` / `fallback_order` 与 `timeout_secs` / `retry` / `max_concurrency` / `roles` **要么接线要么删除/在 UI 标注未落地**（K16）。备选见「待确认项」 |
| D13 | 可观测性 | `provider.materialized` 事件改携带 `providerConfigId` + `model` + `bindingSource`（`role.provider_ids` / `role.agent_profile` / `default` / `env`）；保留 materialize warnings（K15） |
| D14 | 物化缓存 | P3：按 provider 配置版本缓存客户端；proxy client 按 proxy URL 复用（K17） |

### 1. 绑定解析器（D1 / D2 / D3）

```rust
// crates/nuomi-core/src/services/role_binding.rs（新增，单一收口点）
pub enum BindingSource { RoleProviders, RoleAgentProfile, Default, Env }

pub enum BindingError {
    NotBound,                 // provider_ids 空且无 agent_profile_id
    TargetMissing(String),    // 绑定的 id 在目录里不存在（被删）
    Disabled(String),         // settings.enabled = false
    NoCredential(String),     // 需要 key 但取不到（auth_mode != none）
    NoModel(String),          // 无 default_model / models，且无 pin
    ModelNotFound { provider: String, model: String },
    CapabilityMismatch { provider: String, model: String, missing: Vec<Capability> },
}

pub struct ResolvedBinding {
    pub source: BindingSource,
    /// 实际选中的 provider/agent-profile id（目录 key）
    pub key: String,
    /// 上线 model id（HTTP provider 必填；CLI 可为占位）
    pub model: String,
}

impl ResolvedBinding {
    pub fn resolve(role: &Role, catalog: &MaterializedProviders) -> Result<Self, BindingError>;
}
```

不变量：

- **候选顺序** = `role.provider_ids`（保持书写顺序，`provider_id` 若不在其中则追加到末尾以兼容旧行）→ 逐个尝试，**第一个可用即胜出**；全部不可用则 `BindingError`（携带**每个候选的失败原因**，便于 UI 一次说清）。
- **不做能力打分**（那是 `capability_router` 的职责）；本解析器只做"绑定是否成立"的判定。
- `agent_profile_id` 存在时**优先于** `provider_ids`（保持 K4 现状的优先级语义：CLI 绑定是显式选择）。
- 解析器是**纯函数**（不读 DB）：调用方先 `materialize` 再传入，避免解析器与物化互相递归。
- 五个执行路径全部改为调用它：`single_role_materializer::select_for_role`、`orchestrator::input::{ProviderResolver::resolve, TeamRunInput::model_for}`、`steward::kernel::resolve_steward_binding`、`capability_router::binding_score`（打分继续用自己的排序，但**可用性判定**改走解析器，避免"打分认、执行不认"）。
- `is_role_ready` / `detect_missing_provider` / 前端 `isRoleReady` 同步改为「`provider_ids` 非空 **或** 有 `agent_profile_id`」（K6）。

### 2. 失败显式化（D2 / D5）

| 场景 | 现状 | 目标 |
|---|---|---|
| 绑定 provider 无 key | 静默换 default（K1+K2） | `role.binding_no_credential`，UI 一键跳该 provider 的密钥输入 |
| 绑定 provider 被禁用 | 照常使用（K7） | `role.binding_disabled` |
| 绑定 provider 被删 | 回落 default（K5+K2） | `role.binding_target_missing`；删除时**回填** `provider_id = provider_ids.first()`（K5 修复） |
| 绑定 provider 无模型 | 发 `model="openai_compatible"`（K3） | `role.binding_no_model` |
| 角色未绑定任何目标 | 回落 default / env | **保持**（ADR-0011 兜底语义不变） |

`delete_and_nullify_provider_refs` 增加回填：剔除被删 id 后若 `provider_ids` 仍非空，则 `UPDATE roles SET provider_id = <first>`（同一事务内）。

### 3. 免密钥端点（D4）

```rust
// domain/entities.rs ProviderSettings 增字段（落 params.settings，零 migration）
#[serde(default)]
pub auth_mode: AuthMode,   // Bearer（默认）| None
```

- `auth_mode = None` → `resolve_api_key` 返回 `Some(String::new())`，`materialize` 不再跳过；`list_model_ids` / `test_provider_connection` 本就允许空 key（`catalog.rs:74-86`），行为一致。
- UI：`ProviderForm` 增「无需密钥（本地端点）」开关；`auth_mode = None` 时隐藏密钥输入。
- 兼容：既有行缺字段 → `Bearer`，行为不变。

### 4. Role overlay 补齐（D6）

```rust
pub struct RoleOverlay {
    pub system_prompt: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i64>,   // 新增
    pub tool_allowlist: Vec<String>,
    pub role_id: Option<String>,
    pub memory_config: Option<RoleMemoryConfig>,
}
```

- `facade.rs` 的 `TurnOverride` 同时注入 `temperature` + `max_tokens`（现仅 temperature）。
- `StewardBinding` 增 `max_tokens`，`steward/llm_loop.rs:570` 由 `None` 改为 `binding.max_tokens`。
- `editor_qa` / `ai_commit_service` / `side_question` 的 `ChatRequest` 同步带上（现仅 temperature）。

### 5. 能力与模型校验（D8 / D9）

- `ProviderConfig::model_covers(model_id, required)`：取该 model 的 `capabilities`（legacy 字符串模型按现有归一化补 `reasoning`），**不再取全模型并集**。
- 校验点：① 写入时（`impl_upsert_role` / `steward::update_binding`）——pin 的模型必须存在且覆盖 `required_capabilities`；② 运行时（解析器）——pin 失效（模型被从列表移除）→ `ModelNotFound`，能力不再覆盖 → `CapabilityMismatch`。
- `resolve_model()` 增校验：`default_model` 不在 `models` 里时视为未配置（返回 `None` → `NoModel`），而不是把不存在的 id 发上线。
- 管家视觉能力判定改用**绑定模型**的能力（`steward/kernel.rs:196-215`）。

### 6. 写回安全（D10 / D11）

- `impl_upsert_role`：`prev.params` 与入参 params **合并**（入参键覆盖、同名键以外保留），不再整体替换。
- 前端 `RoleBindingPanel` / `RoleForm` 提交前**读回原 params** 并只改动绑定相关键；`RoleForm` 的"新建"若命中同名且会清空绑定 → 后端返回 `role.name_conflict`，UI 提示"已存在同名角色，请改用编辑"。
- `steward::update_binding` 改为只写 `model_id` / `agent_profile_id` 两个键（其余 params 键保留）；并在写入时补 `enabled` / 凭据 / 能力校验，避免"保存成功但运行时未绑定"（K13）。
- keyring：`impl_upsert_provider` 改写 `provider/{id}`；读到旧 `provider/{name}` ref 时按 name 解析成功即重写为 id（best-effort），失败不阻断（K14）。

## 分期与门禁

| 期 | 内容 |
|---|---|
| **P0（正确性止血）** | D1 解析器 + D2 硬失败 + D3 禁协议标签上线 + D4 免密钥 + D5 enabled 统一 + D13 事件带真实 id + K5 删除回填 + K6 就绪判定 |
| **P1（一致性）** | D6 overlay 补齐 + D8 模型级能力 + D9 pin 校验 + D11 keyring 改 id |
| **P2（写回安全）** | D10 params 合并 + `role.name_conflict` + 管家 update_binding 收窄 + 前端提交改造 |
| **P3（清理 / 性能）** | D12 死代码与未消费设置处置 + D14 物化缓存 |

**P0 必须整批发布**：D2 单独上线会让既有"靠静默回落才能跑"的会话直接报错；D1/D3/D5 必须同批，否则解析器会读到未过滤的目录。

门禁：

- `cargo fmt --all`；`cargo clippy --all-targets -- -D warnings`
- `cargo test -p nuomi-core --lib <模块过滤>`（**不跑全量并行**——已知 `services::authorization::tests` 3 用例空转）
- `pnpm typecheck && pnpm lint && pnpm test`
- 改 Rust IPC 类型必须同提交 `pnpm contracts:gen` + 更新消费端（AGENTS.md §7.1）
- 迁移只增不改；本 ADR 预期**零 migration**（`auth_mode` 落 `params.settings`，`keyring_ref` 已是 TEXT）

## 风险与回滚

| 风险 | 缓解 |
|---|---|
| D2 硬失败让既有会话立即报错（行为变更） | P0 前先跑一次全库扫描，列出所有"绑定不可解析"的角色并在 UI 提示；`role.binding_*` 错误文案必须给出**具体原因 + 跳转入口**，不得只说"未绑定" |
| D1 解析器漏改某个执行路径 | 五个路径逐一改造 + 表驱动单测（`source × 候选数 × 失败原因`）；`ProviderResolver::resolve` 与 `model_for` 必须同批改，否则"换 provider 但用旧 model"的错配仍在 |
| D4 免密钥误开在需要 key 的端点 | `auth_mode` 缺省 `Bearer`（行为不变）；仅显式开启才免密钥，且 UI 明确标注 |
| D5 过滤 disabled 后用户"关了却还在用"的既成事实被打破 | 设置页在开关旁标注"关闭后绑定该 Provider 的角色将不可用"；`role.binding_disabled` 错误给出开启入口 |
| D10 合并 params 掩盖前端漏传字段 | 合并只保留**未知键**；前端新增字段时必须同步后端白名单，避免"以为传了其实没传" |
| D11 keyring 改 id 期间读不到密钥 | 读时双 ref 兼容（先 id 后 name），失败不阻断写库；改名不再产生新 ref |
| D8 模型级能力比 union 更严 → 既有绑定可能失效 | 写入时校验只对**新提交**生效；运行时校验给出 `CapabilityMismatch` 并列出缺失能力，不静默降级 |

回滚：P0/P1/P2 均为应用层改动、无 schema 变更，可按期 `git revert`；`auth_mode` 遗留字段在回滚后被忽略（读侧 `serde(default)`），`keyring_ref` 旧 ref 在回滚后仍可读（resolve_api_key 只按 ref 取，不校验格式）。

## 待确认项（需用户拍板后才动工）

| # | 问题 | 选项 |
|---|---|---|
| Q1 | D2 硬失败的力度 | **A（建议）**：绑定不可解析即硬失败 + 明确错误；**B**：先只发事件 + UI 警告、保留回落一个版本，下个版本再硬失败 |
| Q2 | D7 采样 vs 推理等级冲突 | **A（建议）**：保持"显式 sampling 优先"，但加事件 + UI 双向标注；**B**：改为"模型 reasoning 优先，忽略 Role temperature"；**C**：Role temperature 与模型 reasoning 同时存在时**报错拒绝保存** |
| Q3 | D10 同名 upsert 语义 | **A（建议）**：合并 params + 会清空绑定时拒绝（`role.name_conflict`）；**B**：合并 params 但允许覆盖绑定（保留现有"幂等"手感） |
| Q4 | D12 死代码与未消费设置 | **A**：接线（`fallback_order` 故障转移 + `timeout_secs`/`retry`/`max_concurrency` 生效）；**B**：删除 `master.rs` 与四个字段并在 UI 移除；**C**：保留代码但 UI 标注"暂未生效"并从表单移除 |
| Q5 | D4 免密钥是否纳入 P0 | **A（建议）**：纳入 P0（本地端点是最常见的"配了不生效"来源）；**B**：放 P1 |
| Q6 | 是否需要为 K5（删除回填）单独发一个补丁 | **A**：并入 P0；**B**：先单独修（改动小、风险低） |

## 已确认项（2026-12-23，用户「按建议执行」）

| # | 结论 |
|---|---|
| Q1 | **A**：绑定不可解析即硬失败 + 明确错误码（`role.binding_*`） |
| Q2 | **A**：保持显式 sampling 优先，加 `provider.param_conflict` 事件 + 设置页双向标注 |
| Q3 | **A**：合并 params；同名 upsert 会清空绑定时拒绝（`role.name_conflict`） |
| Q4 | **B**：删除 `providers/master.rs` 与四个未消费设置字段，并从 UI 移除 |
| Q5 | **A**：免密钥端点纳入 P0 |
| Q6 | **A**：删除回填（K5）并入 P0 |

## 实施进度（2026-12-23 全量交付 P0–P3）

### P0（正确性止血）

| 项 | 落地 |
|---|---|
| D1 解析器 | 新增 `services/role_binding.rs`：`BindingCatalog` trait + `resolve` / `resolve_agent_profile` / `candidate_provider_ids`；`MaterializedProviders` 与 `ProviderResolver` 实现 catalog；单聊 / 管家 / 三种编排拓扑 / capability_router 共用同一解析逻辑 |
| D2 硬失败 | `BindingError`（`NotBound` / `TargetMissing` / `Disabled` / `NoCredential` / `Unavailable` / `NoModel` / `ModelNotFound` / `CapabilityMismatch` / `CandidatesFailed`）→ `CoreError::Binding` / `OrchestratorError::Binding` / `StewardError::Binding`；IPC 映射 `role.binding_*`（含 details）；单聊在首个 LLM 调用前失败、团队在物化后预校验全部成员；管家绑定失效改为精确回复（不再说"尚未绑定"）；`NotBound` 保留 default/env 兜底 |
| D3 禁协议标签上线 | 删除 4 处 `provider.id()` 兜底（`single_role_materializer` / `team_runner` / `role_director` / `steward/kernel`）；无模型 ⇒ `NoModel` / `NoBinding` |
| D4 免密钥端点 | `ProviderSettings.auth_mode`（`bearer` \| `none`，缺省 bearer，零 migration）+ `resolve_api_key` 在 `none` 时返回空 key；DTO `authMode` + `ProviderForm` 选择器（Ollama 新建默认 no-key） |
| D5 enabled 统一 | 物化层记录 `skipped: HashMap<String, ProviderSkipReason>`（Disabled / NoCredential / BadProxy），disabled provider 不再物化；解析器据此区分"被禁用 / 缺密钥 / 被删除" |
| D13 事件 | `provider.materialized` 携带真实 `providerConfigId` + `model` + `bindingSource`（`role.providers` / `role.agent_profile` / `default`）；`SingleRoleContext::Materialized` 增 `provider_key` / `binding_source` |
| K5 删除回填 | `delete_and_nullify_provider_refs` 在 `provider_ids` 仍非空时回填 `provider_id = provider_ids.first()` |
| K6 就绪判定 | `is_role_ready` / `detect_missing_provider` / 前端 `isRoleReady` 均认 `provider_ids` |
| 额外 | 单聊 EnvFallback 仅当 DB 无任何 provider 配置（`skipped` 亦为空）；配置存在但全部被跳过时走解析器报精确原因 |

### P1（一致性）

| 项 | 落地 |
|---|---|
| D6 overlay 补齐 | `RoleOverlay.max_tokens` → `facade` TurnOverride（temp/max_tokens 同时注入）+ `StewardBinding.max_tokens` → `StewardLoopInput.max_tokens` → steward `ChatRequest.max_tokens`；`editor_qa` / `ai_commit_service` / `side_question` 同步携带 |
| D8 模型级能力 | `ProviderConfig::model_capabilities` / `model_covers`；`MaterializedProviders.model_entries` + `ProviderResolver.with_model_entries`；解析器按**解析出的模型**校验 `required_capabilities` → `CapabilityMismatch`；`steward` 视觉判定改用解析器 |
| D9 pin 校验 | `resolve_model` 对不在 `models` 里的 `default_model` 返回 `None`（→ `NoModel` / `role.binding_no_model`）；解析器对不在声明列表的 pin 报 `ModelNotFound`；`impl_upsert_role` 写入前按解析模型校验 pin/能力（`role.binding_model_not_found` / `role.capability_mismatch`） |
| D11 keyring 改 id | `provider/{id}` 写入；旧 `provider/{name}` 引用读取成功即迁移（写 id、删旧、失败保留旧 ref 不阻断） |

### P2（写回安全）

| 项 | 落地 |
|---|---|
| D10 params 合并 | `merge_role_params`（未知键保留、null = 删除标记）；`RoleBindingPanel` 提交显式 `null` 标记；同名 upsert 会清空已绑定角色时拒绝 `role.name_conflict` |
| K13 管家绑定收窄 | `update_binding` 只改 `model_id` / `agent_profile_id` 两个键（其余 params 保留）；Provider 模式拒绝禁用 provider（`steward.binding_unusable`） |
| D7 冲突可见化（Q2=A） | 保持"显式 temperature 优先"；新增 `role_binding::sampling_suppresses_model_reasoning`；单聊 / 团队 / 管家在冲突时发 `provider.param_conflict` 事件；`RoleBindingPanel` 温度字段加提示 + i18n |

### P3（清理 / 性能）

| 项 | 落地 |
|---|---|
| D12（Q4=B） | 删除 `providers/master.rs` 与 `NoMatchingCapability` / `AllFallbacksFailed` 错误变体；移除未消费字段 `timeout_secs` / `retry` / `max_concurrency` / `roles`（实体 + DTO + 表单高级面板 + i18n）；`fallback_order` 字段与 repo 读写一并移除（DB 列按"迁移只增不改"保留闲置） |
| D14 | proxy client 按 proxy URL 缓存复用；**物化结果缓存延后**：secret 可能在 keyring 外部变更而 DB 指纹不变，缓存存在"新 key 不被发现"的陈旧风险，本批只做无陈旧风险的客户端复用，物化缓存另行评估 |

### 验证

- `cargo fmt --all`；`cargo clippy --workspace --all-targets -- -D warnings` 零警告；`cargo check --workspace --all-targets` 通过
- `nuomi-core` 模块过滤单测：`services::role_binding` 11、`single_role_materializer` 6、`team_runner` 7、`reference_pre_check` 4、`capability_router` 7、`conversation_service` 9、`role_director` 3、`team_former` 11、`side_question` 15、`editor_qa` 5、`ai_commit_service` 13、`session_context` 8、`orchestrator::` 36、`tools::` 88、`store::repos::providers` 6、`plugins::loop_engine` 29、`steward::` 256 全通过（未跑全量并行 lib——已知 `services::authorization::tests` 挂起）
- 集成：`orchestrator_pipeline` 2 / `orchestrator_group_chat` 7 / `cli_agent_adapter` 4 / `team_runner` 11 / `team_former` 12 / `provider_protocols` 4；shell：`settings_integration_e2e` 15 / `commands_integration` 24（含新增 D9/D10 用例）/ `team_runs` 12 全通过
- 前端：`pnpm typecheck` / `pnpm lint` 通过；`pnpm test` 143 文件 1308 用例全绿；`pnpm contracts:gen` 已重生成 bindings（`provider.materialized` 等 IPC 契约未变，仅 DTO 增 `authMode`、删 4 字段）

### 审核修订（2026-12-23 代码审核后）

| 发现 | 修订 |
|---|---|
| QuickBinding 重新绑定不生效 | `RoleQuickBinding` 改发显式 `null` 清理标记（`agent_profile_id` / `model_id`），与 `RoleBindingPanel` 的合并语义对齐 |
| 团队/旁问/优化路径丢 `role.binding_*` 错误码 | `ipc_error.rs` 拆 `CoreError::Orchestrator(Binding)`；`commands.rs` 的 `map_orchestrator_error` / `map_form_error` 与 `SideQuestionError::Binding` / `OptimizeError::Binding` 均映射 `with_details(err.code(), …)` |
| 写入时能力校验仍是 union | `validate_role_provider_capabilities` 改为按解析模型校验（无 pin → `resolve_model`）；`validate_role_model_pin` 按候选 provider 顺序逐个匹配（与运行时解析器一致） |
| legacy 模型能力回归 | `ProviderConfig::model_capabilities` 与物化 `model_entries` 快照并入 provider 级 `capabilities`（pre-model-entries 行的 union 语义保留） |
| stale `default_model` 被静默换模型 | `resolve_model()` 返回 `None`（按 D9）；写入与管家绑定均报 `role.binding_no_model` / `BindingUnusable` |
| 管家写入校验只做一半 | `update_binding` 补凭据校验（`keyring_ref` / env / `auth_mode = none`）、stale 默认模型拒绝、按角色 `required_capabilities` 校验模型能力；`infer_binding_mode` / `binding_from_role` 认 `provider_ids` |
| ProviderForm 认证方式粘滞 | 新建 Provider 切换类型时按预设重置 `authMode`（仅 ollama = none） |
| keyring 旧引用留孤儿密钥 | 提交新 key 写 `provider/{id}` 时若旧 ref 不同则删除旧 secret |
| 损坏的 `provider_ids` JSON 被清空 | 解析失败时保留 `provider_ids` 原值，仅清理指向被删 provider 的 legacy `provider_id` |
| 免密钥端点仍发空认证头 | openai / anthropic / embedding 仅在 key 非空时附加认证头 |
| 杂项 | 删除 `role_binding.rs` 无意义的 `is_cli_agent()` 调用与未构造的 `BindingSource::Env`；`single_role_materializer` 诊断 key 不再回落到协议标签；补充 entities / steward / commands 回归用例 |

### 二次审核修订（2026-12-23 代码审核 #2）

| 发现 | 修订 |
|---|---|
| 能力路由按 union，执行按模型 → 路由成功/运行失败 | `capability_router` 的 `binding_score` 按绑定会解析出的模型判定（`binding_covers`，pin > `resolve_model`）；临时角色创建看「任一模型覆盖」（`provider_has_covering_model`）并由 `temp_role_params` pin 该模型；free-form 仍用 union 作排序代理 |
| 管家视觉判定仍是 provider union | `steward/kernel.rs` 改用 `model_capabilities(&binding.model)`，无能力元数据按非视觉降级 |
| Provider 保存不校验 `default_model ∈ models`；删模型不清默认 | `impl_upsert_provider` 在任何 secret/DB 写入前校验 → `provider.default_model_not_found`（含 i18n）；`ProviderForm` 删模型 / 取消勾选 / 清目录时同步清 `defaultModel` |
| 运行时 vs 写入侧 free-form 能力语义不一致 | 统一为「free-form（无模型列表）无能力元数据 → 不做能力校验」：运行时已跳过，写入侧 `validate_role_provider_capabilities` / `validate_role_model_pin` / 管家 `update_binding` 同步豁免；未 pin 且 provider 无可解析模型在写入侧即报 `role.binding_no_model`（与运行时一致） |
| 团队路径 `provider.param_conflict` 不落库 | 改用 `debug_event_publisher::emit_param_conflict`（persist + publish） |
| legacy provider 级 tags 并入所有模型削弱 D8 | 仅对 `is_legacy_model_id`（仍是字符串形式的模型项）合并 provider 级 tags；显式模型条目严格按自身能力（`model_capabilities` 与 `model_entries` 快照两处） |
| 管家绑定校验顺序变化 | 角色加载恢复原位；能力校验延迟到角色加载后（通过 `capability_target` 传递） |
| 未绑定角色 + 全跳过仍静默走 env | `SingleRoleContext::EnvFallback { warnings }` 携带跳过原因，commands 两端上报 `provider.materialize_warning` 事件 |
| `CandidatesFailed` 只取首个失败 | `details()` 顶层保留首个失败字段并新增 `candidates` 数组（code/message/details） |
| 损坏 `provider_ids` 残留被删 id 报 TargetMissing | 解析失败时先按字符串 scrub 被删 id 再试解析；仍失败才保留原值并 warn |
| 顺带修复 | 临时角色名用 id 尾部 8 位做后缀（原首部 8 位在同一毫秒内碰撞导致 `roles.name` UNIQUE 失败）；新增路由模型级测试与 Provider 保存校验测试 |

### 交叉审核修订（2026-12-23 独立 reviewer 复审后）

| 发现 | 修订 |
|---|---|
| legacy `provider_id=NULL` + `provider_ids` 非空角色在面板编辑即被解绑 | `RoleBindingPanel` 的 `inferBindingMode`/初值改 `providerIds[0] ?? providerId`，主选择未变时保留额外候选；`RolesSection` 徽标同步；补组件测试 |
| 能力路由与运行时口径不一致 | `binding_score` 按 `role.required ∪ request` 判定、按候选顺序取首个可用候选（不再 max 优先级）；CLI 绑定给中性分；路由/临时角色/执行三处一致 |
| 写入校验比解析器严（多绑定全候选必须可用） | 合并为 `validate_role_binding`，镜像 `resolve()`：逐候选尝试、首个成功即通过；已删候选 → `role.binding_target_missing`；全失败聚合原因 |
| 管家绑定接受「无模型列表且未 pin」的 provider | `effective_model.is_none()` 无条件拒绝（`BindingUnusable`）；补测试 |
| 管家凭据/CLI 校验是语法级 | env 空串视为缺失；CLI 必须 `enabled`；commands 侧 `impl_steward_update_binding` 实际读取 keyring 凭据验证可读性 |
| 旁问会话 / editor_qa / selector / selected 丢 `role.binding_*` | `SideQuestionError::Binding`（`ask_for_session` 已映射）、`EditorQaError::Binding`（含 IPC 映射）、selector/selected `map_err` 保留 `err.code()/details()` |
| `team_former` 协议标签上线（D3 第 5 处） | 无 `default_model` → `OrchestratorError::Binding(NoModel(default_key))` |
| 删除回填可能选到已失效 id → 外键失败 | 回填候选必须在 `provider_configs` 存在，否则 `NULL`；补三组删除/损坏 JSON 测试 |
| `default_model: ""` 绕过 D9 | `resolve_model` 对空白默认值视为未设置；`resolve_provider` 过滤空模型；补断言 |
| D7 默认绑定冲突缺失 | 新增 `sampling_suppresses_default_reasoning`；单聊 `NotBound` 与团队预检按默认绑定计算并上报 |
| embedding 忽略 `enabled` | `plugins/memory::resolve_embedding` 检查 `settings.enabled` |
| 旁问事件 `provider_id` 是协议标签 | `SideQuestionRequest.provider_key` 携带 catalog key 写事件 |
| CLI profile 物化失败被报 `TargetMissing` | `ProviderSkipReason::Unavailable(detail)` 记录真实原因 |
| 角色写入边界 | 创建分支过滤 `null` 标记；`agent_profile_id` 空串不算绑定/可作清理标记；写入时校验 profile 存在且 enabled；`team_runs` 夹具改用非保留键 `note` |
| keyring 迁移删除旧 secret 时机 | 改为 DB 写入成功后再删除旧 secret；补迁移回归测试 |
| probe/has_key 对 `auth_mode=none` | probe 跳过读取过期 `keyring_ref`；`has_key` 对免密钥 provider 返回 false |


