# 统一工具平面 · 实现计划（ADR-0045）

- **日期**: 2026-12-05
- **对应 ADR**: `docs/adr/0045-unified-tool-plane.md`（8 项决策已确认）
- **范围**: P0 详到任务级（可直接开工）；P1–P3 到模块与验收级
- **原则**: 每个任务都能独立编译 + 独立门禁；跨任务依赖显式标注；所有新能力都有开关与回滚

## 进度（2026-12-05）

| 任务 | 状态 | 证据 |
|---|---|---|
| T0.1 契约类型 | ✅ | `tools/{annotations,mod}.rs`，descriptor 与 wire def 双向兼容 |
| T0.2 trait 迁移 + 注册校验 | ✅ | `Tool::call/annotations/descriptor` 默认实现；`ToolRegistry::set_annotations_strict` |
| T0.3 注解清单 | ✅ | steward 表 + agent_task 2 个 + manifest `ToolAnnotationsSpec`；MCP hints 映射；NPP 缺失时返回可见的 `Undeclared` 保守默认 |
| T0.4 StewardToolAdapter | ✅ | 9 工具适配、suspend 映射、错误分类 |
| T0.6 Executor | ✅ | 分组/上限/超时/取消/幂等重试 |
| T0.7 PolicyEngine | ✅ | 注解派生审批、敏感覆盖、授权门、fail-closed |
| T0.8 ResultBudget | ✅ | 截断/落盘/续读、字符计数 |
| T0.9 事件面 | ✅（模块级） | call/result/denied/timeout/error；待接统一 loop |
| T0.10 执行器接入 | ✅ | LoopEngine 增 `with_executor/with_tool_runtime/with_result_budget`；双跑通过后默认开启，`app_settings` 显式 0/false/off 回退 |
| T0.5 steward 合并 | ✅ | LoopEngine：`with_cache_first` + 代际压缩；steward：9 工具经适配器进统一注册表、dispatch 走 `ToolRegistry::call`（suspend 经 `payload` 保真）。双跑 6 例（无工具/工具成功/suspend/工具错误/hook 拒绝/事件比对）零差异；错误与拒绝文案统一（`error_text/denial_error`）；legacy 补发 `tool.call`（带注解）与 `tool.result`；**剩余差异**仅 unified 额外的 `tool.denied/timeout/error`（超集） |
| T0.11 离线契约集 | ✅ | 模块级 55 + loop 25（含双跑 6 例）全绿 |
| T0.12 门禁/文档 | ✅ | clippy 零警告；core/CLI/shell/frontend 门禁绿；principle.md 已补「统一工具平面」；ADR-0045 状态 Accepted + 实现备注 |

## 进度（2026-12-07）：P1–P3

| 任务 | 状态 | 证据 |
|---|---|---|
| T1.1 host 文件工具 | ✅ | `tools/host_fs.rs` 8 工具；绑定目录 canonicalize + 符号链接/穿越拦截；越界读写被策略门拦截，headless 无门时边界为硬限制；8 个用例 |
| T1.2 MCP 注册表 + 管理面 | ✅ | `0053_mcp_servers.sql` + `store/repos/mcp_servers.rs`；6 个 IPC（list/upsert/delete/enable/approve/tools）+ Settings「MCP」页；工具哈希变化回 pending |
| T1.3 MCP 双模 + 注解 | ✅ | `server/discover` 优先、`initialize` 回退；`_meta` 无状态请求；`annotations` 映射（缺 readOnlyHint 走保守默认） |
| T1.4 Exchange 下线 | ✅ | `ToolRegistry` 删除 exchange 字段/3 个读取工具/回执；ADR-0007 标 Superseded |
| T2.1 ToolCatalog + tool_search | ✅ | `tools/catalog.rs` BM25；>30 工具时只发核心集 + tool_search，命中后下一轮加入 |
| T2.2 代际轮换 | ✅ | 工具集变化 → generation+1 + `set_cache_scope`，同时重置 `sent_len`（工具数组属缓存前缀） |
| T2.3 注入检测/出站标记 | ✅ | `tools/safety.rs` untrusted 边界 + 注入/PII 标记；`tools/outbound.rs` 域名白名单接线到 MCP HTTP 与 integration webhook（空列表 = 不额外限制，3 用例） |
| T2.4 bench | ✅ | `nuomi bench tools <suite.json>`：accuracy@1/@k、mean/p95 延迟、缺失期望工具告警；离线无 provider |
| T3.1 ADR-0046 | ✅ | 用户已批准；`docs/adr/0046-sandbox-tool-bridge.md` Accepted + 实现备注 |
| T3.2 code mode | ✅ | `tools/codegen.rs` Python 桩 + 扇出判定；`tools/code_mode.rs` 回环桥 + run_code + RegistryDispatcher（3 用例）；`plugins/code_mode_runner.rs` SandboxCodeRunner（submit/poll/超时取消，2 用例），由 `tools.codegen_enabled` 控制（默认 false） |
| T3.3 Skills | ✅ | `tools/skills.rs` SKILL.md 扫描（深度 4）、frontmatter、元数据常驻、`list_skills`/`load_skill` |

---

## 0. 基线（开工前必须核对的现状）

| 位置 | 现状 | 计划中的角色 |
|---|---|---|
| `plugins/tools.rs:22` | `trait Tool { def / execute(args) / suspend_on_call }` | P0 改为 `call(&ctx, args) -> ToolResult`，`execute` 保留默认实现 |
| `plugins/tools.rs:64` | `ToolRegistry { tools: BTreeMap, exchange: Option<ExchangeJournal> }` | 注册校验注解；exchange 字段 P1 删除 |
| `plugins/tools.rs:102` | `defs_for(allowlist) -> Vec<ToolDef>` | P2 换成 ToolCatalog 过滤 |
| `plugins/tools.rs:247` | `snapshot_tools()`（fork 注册表用） | P1 起不再需要 fork（上下文走 ToolContext） |
| `plugins/loop_engine.rs:100` | `LoopEngine`（provider/config/delta/turn_hook/steering/follow_ups/cancel/system_prompt_override/tool_allowlist/sources/authorization） | P0 退化为装配层，能力移植进统一 loop |
| `plugins/loop_engine.rs:286` | `run_with_history(ctx, tools, hooks, memory, history, user_task)` | 改为构造 `AgentLoopInput` 调统一 loop |
| `plugins/loop_engine.rs:479` | 串行 `for call in response.tool_calls` | 换成 Executor |
| `plugins/loop_engine.rs:540` | 错误拼字符串 `[tool error] {e}` | 换 `ToolError` 结构化回灌 |
| `steward/tools.rs:53` | `StewardToolContext { db_path, secrets, session_id, workspace_id, bus, task_budget }` | 由 `ToolContext` 构造 |
| `steward/tools.rs:67` | steward 自己的 `ToolOutcome { Result(Value), Suspend(StewardReply) }` | 统一为 `ToolResult`（Suspend 走 `ToolResult::Suspend` 分支） |
| `steward/tools.rs:147` | `StewardToolRegistry`（9 个内置工具） | P0 包成 `StewardToolAdapter` |
| `steward/llm_loop.rs:240/268` | `run / run_with_config(db_path, secrets, bus, provider, model, soul, temperature, input, config)` | 提升为 `agent_loop`，签名扩展为 `AgentLoopInput` |
| `steward/llm_loop.rs:69` | `StewardLoopConfig { llm_timeout_ms, max_tool_rounds, llm_refine }` | 扩为 `AgentLoopConfig`（+ 并发/超时/预算/策略开关） |
| `steward/llm_loop.rs:131` | `StewardLoopInput { session_id, user_message, workspace_id, history, attachments, image_parts, cache_scope }` | 扩为 `AgentLoopInput`（+ hooks/authorization/allowlist/memory/cancel/steering/persona） |
| `steward/llm_loop.rs:178,721` | `offload_if_large`（8k 落 artifact） | 抽成 ResultBudget 的落盘级 |
| `steward/events.rs:86` | `steward.tool_call / steward.tool_result` | 保留兼容，新增统一事件为超集 |
| `services/authorization.rs:31,260` | `WRITE_DELETE_TOOLS / READ_TOOLS` + `authorize(tool_name, args) -> GateOutcome` | P1 才有真实工具可拦；P0 先把注解接进策略 |
| `plugins/approval_gate.rs:20` | 敏感名列表 `approval_sensitive_tools`（存在 memory_entries） | 降级为覆盖项 |
| `plugins/hooks.rs:58` | `HookRegistry::run(point, payload) -> HookDecision` | 统一 loop 在 Executor 前后调用 |
| `plugins/mcp.rs:262,281` | `McpTool { def: ToolDef, client }` + `McpServerSpec::{Stdio,Http}` | P1 映射注解 + 双模协议 |
| `harness/sideload/manifest.rs:43` | `ToolContribution { name, description, input, timeout_ms }` | 加 `annotations` 字段（缺省 = 注册失败，见 T0.3） |
| `providers/types.rs:139` | `ToolDef { name, description, parameters, reproducible }` | P0 增 `annotations`/`output_hint`/`examples`（保持 wire 兼容：新增字段 `serde(default)`，`annotations` 不上 wire） |

**门禁注意事项（来自历史经验）**
- `cargo test -p nuomi-core` 全量并行会卡死在 `services::authorization::tests` 的 3 个用例 → **按模块过滤跑**（如 `plugins::tools`、`plugins::loop_engine`、`steward::`、`facade::tests`）。
- `cargo test -p nuomi-shell` 可能因 `nuomi-shell.exe` 被占用报 `Access is denied` → 用 `--lib`。
- 改 Rust 类型必须同批 `pnpm contracts:gen` 并更新消费端；`src/i18n/locales/*.json` 用 Edit 工具原子改，不走脚本重定向。

---

## 1. 目标形态（模块清单）

```
crates/nuomi-core/src/
├─ tools/                      ← 新目录（从 plugins/tools.rs 拆出）
│  ├─ mod.rs                   Tool trait、ToolRegistry、ToolDescriptor/ToolContext/ToolResult/ToolError
│  ├─ annotations.rs           ToolAnnotations + AnnotationSource + 校验
│  ├─ executor.rs              并发分组 / 超时 / 取消 / 重试 / 每轮上限
│  ├─ policy.rs                PolicyEngine（审批派生 / 参数改写 / 拒绝 / 出站标记）
│  ├─ budget.rs                ResultBudget（截断 / 落盘 / 续读提示）
│  ├─ events.rs                tool.call/result/denied/timeout/error（总线 + 可选持久化）
│  ├─ catalog.rs               ToolCatalog（P2：延迟加载 + tool_search）
│  ├─ host_fs.rs               P1：read_file/write_file/... 8 个工具
│  └─ adapter_steward.rs       StewardToolAdapter
├─ agent_loop/                 ← 新目录（由 steward/llm_loop.rs 提升）
│  ├─ mod.rs                   run / run_with_config、AgentLoopInput/Config、sent/pending、代际
│  ├─ meter.rs                 TokenMeter 接线（复用 providers/token_meter.rs）
│  └─ compact.rs               代际压缩接线（复用 providers/compact.rs）
├─ plugins/
│  ├─ tools.rs                 保留兼容 re-export（过渡期），P1 删除
│  ├─ loop_engine.rs           退化为装配层（构造 AgentLoopInput）
│  └─ mcp.rs                   P1：注解映射 + 双模协议 + 描述哈希
└─ steward/
   ├─ tools.rs                 9 个工具实现保留；注册表/事件逐步迁出
   └─ llm_loop.rs              变为 agent_loop 的薄封装（保持 kernel 调用点不变）
```

**依赖方向（禁止反向）**：`agent_loop → tools/*`；`tools/policy → services/authorization + plugins/approval_gate + plugins/hooks`；`tools/budget → steward/artifact_store`；`plugins/mcp → tools`。`tools/*` 不得依赖 `plugins/loop_engine`。

---

## 2. P0：契约 + 统一执行器（详）

> 目标：一条契约、一个执行器、策略/预算/事件成型；steaward 与内核行为等价；不引入新功能。
> 顺序：T0.1 → T0.2 → T0.3 → T0.4 → T0.5 → T0.6/T0.7/T0.8/T0.9（可并行）→ T0.10 → T0.11 → T0.12

### T0.1 契约类型落地

**改动**：新增 `crates/nuomi-core/src/tools/{mod.rs,annotations.rs}`；`providers/types.rs` 的 `ToolDef` 增字段。

```rust
// tools/annotations.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnnotationSource { Declared, McpHints, McpDefault }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolAnnotations {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
    #[serde(default)] pub requires_approval: Option<bool>,
    #[serde(default)] pub timeout_ms: Option<u64>,
    #[serde(default)] pub max_output_chars: Option<usize>,
    pub source: AnnotationSource,
}

impl ToolAnnotations {
    /// 显式声明校验：一方工具必须走这个构造，缺失字段即 Err。
    pub fn declared(read_only: bool, destructive: bool, idempotent: bool, open_world: bool) -> Self;
    /// MCP 保守默认（Q8）：read_only=false, destructive=true, idempotent=false, open_world=true
    pub fn mcp_default() -> Self;
    pub fn needs_approval(&self) -> bool {
        self.requires_approval.unwrap_or(self.destructive || self.open_world)
    }
    pub fn parallelizable(&self) -> bool { self.read_only && !self.destructive }
}
```

```rust
// tools/mod.rs
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub output_hint: Option<String>,
    pub examples: Vec<serde_json::Value>,
    pub annotations: ToolAnnotations,
    pub reproducible: bool,
}

pub struct ToolContext {
    pub db_path: Arc<str>,
    pub secrets: Arc<dyn SecretStore>,
    pub session_id: Option<String>,
    pub workspace_id: Option<String>,
    pub role_id: Option<String>,
    pub bus: Option<EventBus>,
    pub budget: Arc<AtomicU32>,
    pub cancel: CancellationToken,
}

#[derive(Debug)]
pub enum ToolResult {
    Ok { content: String, structured: Option<serde_json::Value>, artifacts: Vec<ArtifactRef> },
    Err(ToolError),
    Suspend(SuspendRequest),      // 统一 steward/plugins 两种 suspend
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolErrorCode { InvalidArguments, NotFound, PermissionDenied, Timeout, Unavailable, Internal }

pub struct ToolError { pub code: ToolErrorCode, pub message: String, pub retryable: bool, pub hint: Option<String> }

pub struct ArtifactRef { pub id: String, pub total_chars: usize }
```

- **实现偏差（2026-12-05）**：`output_hint` / `examples` 只存在于 `ToolDescriptor`，**不改 `ToolDef`**（wire 保持字节不变）；`annotations` 不上 wire；`ToolDef::from(&ToolDescriptor)` 负责降级。
- 验收：`cargo check` 通过；`ToolDescriptor -> ToolDef` 序列化字节与现状一致（回归断言）。

### T0.2 Tool trait 迁移 + 过渡期

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn descriptor(&self) -> ToolDescriptor;

    /// 新入口。默认实现委托给 legacy execute（过渡期）。
    async fn call(&self, ctx: &ToolContext, args: &serde_json::Value) -> ToolResult {
        match self.execute(args).await {
            Ok(text) => ToolResult::Ok { content: text, structured: None, artifacts: vec![] },
            Err(e) => ToolResult::Err(ToolError::internal(e.to_string())),
        }
    }

    /// 旧入口（过渡期保留，P1 删除）。需要上下文的工具必须覆写 call。
    async fn execute(&self, args: &serde_json::Value) -> Result<String, HarnessError> {
        Err(HarnessError::PluginFailed { plugin: "tool".into(), phase: "call", message: "tool requires ToolContext; implement call()".into() })
    }

    fn suspend_on_call(&self) -> bool { false }   // 由 ToolResult::Suspend 取代，保留一个迁移期
}
```

**注册校验（Q8）**：`ToolRegistry::register` 增加 `annotations_strict` 开关（`app_settings` 的 `tools.annotations_strict`，P0 默认 **false**），为 true 时 `descriptor().annotations.source == Declared` 且字段齐全才允许注册，否则 `HarnessError::PluginFailed{ phase: "annotations" }`。

- 迁移顺序：先合入 T0.3 的注解清单 → 再把开关默认改 true。
- 验收：开关 on/off 各有用例；NPP/MCP/agent_task 在 off 下行为不变。

### T0.3 注解迁移清单（一次性）

| 工具 | read_only | destructive | idempotent | open_world | timeout_ms | 备注 |
|---|---|---|---|---|---|---|
| `read_app_state` | ✅ | ❌ | ✅ | ❌ | 5000 | 可复现 |
| `list_schedules` / `list_tasks` | ✅ | ❌ | ✅ | ❌ | 5000 | 可复现 |
| `read_artifact` | ✅ | ❌ | ✅ | ❌ | 5000 | 可复现 |
| `propose_config_change` | ❌ | ❌ | ❌ | ❌ | 10000 | suspend |
| `trigger_evolution` | ❌ | ✅ | ❌ | ❌ | 15000 | 触发外部副作用 |
| `create_background_task` | ❌ | ✅ | ❌ | ❌ | 10000 | 写库 |
| `propose_team_dispatch` | ❌ | ❌ | ❌ | ❌ | 10000 | suspend |
| `dispatch_task_now` | ❌ | ✅ | ❌ | ❌ | 20000 | 触发执行 |
| `list_conversations`（ADR-0050） | ✅ | ❌ | ✅ | ❌ | 5000 | 可复现 |
| `open_conversation` / `close_conversation`（ADR-0050） | ❌ | ❌ | ✅ | ❌ | 5000 | UI-only 事件（直接执行） |
| `send_conversation_message`（ADR-0050） | ❌ | ✅ | ❌ | ❌ | 10000 | suspend |
| `create_self_task`（agent_task） | ❌ | ✅ | ❌ | ❌ | 10000 | |
| host 文件工具（P1） | 读 ✅ / 写删 ❌ | 写删 ✅ | ❌ | ❌ | 10000 | 目录策略另算 |
| MCP 工具 | hints 优先 | 缺失 → 保守默认 | | | 60000 | `source=McpHints/McpDefault` |
| NPP 工具 | manifest `annotations` 必填 | | | | manifest `timeout_ms` 已有 | 缺省 → 注册失败（strict on） |

- `harness/sideload/manifest.rs:43` 的 `ToolContribution` 增 `annotations: Option<ToolAnnotations>`（`serde(default)`），strict on 时 `None` → 跳过该工具并记 warning（不整体拒绝插件，避免一个坏工具拖垮插件）。
- 验收：清单落成代码里的常量表 + 单测断言（防止后续新增工具漏标）。

### T0.4 StewardToolAdapter

```rust
pub struct StewardToolAdapter { inner: Arc<dyn StewardTool> }

#[async_trait]
impl Tool for StewardToolAdapter {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: self.inner.name().into(),
            description: self.inner.description().into(),
            parameters: self.inner.parameters_schema(),
            output_hint: None,
            examples: vec![],
            annotations: steward_annotations(self.inner.name()),  // T0.3 的常量表
            reproducible: REPRODUCIBLE_STEWARD_TOOLS.contains(&self.inner.name()),
        }
    }
    async fn call(&self, ctx: &ToolContext, args: &Value) -> ToolResult {
        let sctx = StewardToolContext {
            db_path: ctx.db_path.clone(),
            secrets: ctx.secrets.clone(),
            session_id: ctx.session_id.clone().unwrap_or_default(),
            workspace_id: ctx.workspace_id.clone().unwrap_or_default(),
            bus: ctx.bus.clone(),
            task_budget: ctx.budget.clone(),
        };
        match self.inner.execute(&sctx, args).await {
            Ok(ToolOutcome::Result(v)) => ToolResult::Ok { content: v.to_string(), structured: Some(v), artifacts: vec![] },
            Ok(ToolOutcome::Suspend(reply)) => ToolResult::Suspend(reply.into_suspend_request()),
            Err(e) => ToolResult::Err(ToolError::from_steward_error(e)),
        }
    }
}
```

- `StewardToolRegistry::with_builtin_tools()` 改为产出 `Vec<Arc<dyn Tool>>`（适配后），并新增 `ToolRegistry::register_steward_builtins()`。
- 验收：9 个工具的 `descriptor` 与迁移前 `tool_def()` 逐字段等价（除新增注解）；`steward.tool_call/tool_result` 事件不变。

### T0.5 统一执行器（Q2=C 的核心，**最高风险**）

**做法**：把 `steward/llm_loop.rs` 提升为 `crates/nuomi-core/src/agent_loop/`，`steward::llm_loop` 变成薄封装（`kernel.rs:514` 调用点不改）。

`AgentLoopInput`（在 `StewardLoopInput` 上扩展）：

```rust
pub struct AgentLoopInput {
    // 既有
    pub session_id: String,
    pub user_message: String,
    pub workspace_id: String,
    pub history: Vec<ChatMessage>,
    pub attachments: Vec<String>,
    pub image_parts: Vec<ChatImagePart>,
    pub cache_scope: Option<String>,
    // 新增（来自 LoopEngine）
    pub persona: Option<String>,               // steward: soul + STEWARD_BASE_PROMPT
    pub system_prompt_override: Option<String>,
    pub tool_allowlist: Vec<String>,
    pub hooks: Option<Arc<HookRegistry>>,
    pub authorization: Option<Arc<AuthorizationGate>>,
    pub memory: Option<MemoryService>,
    pub memory_tag: Option<String>,
    pub role_id: Option<String>,
    pub steering: Arc<Mutex<VecDeque<String>>>,
    pub follow_ups: Arc<Mutex<VecDeque<String>>>,
    pub cancel: Option<CancellationToken>,
    pub sources: Arc<Mutex<Vec<SourceEntry>>>,
    pub external_session_id: Option<String>,   // CLI agent resume（ADR-0012 D8）
    pub on_delta: Option<DeltaCallback>,
    pub turn_hook: Option<TurnHook>,
    pub safety_gate: bool,                     // steward 的 check_safety_policy 开关
}
```

`AgentLoopConfig`（在 `StewardLoopConfig` 上扩展）：`max_parallel_tool_calls: usize = 4`、`max_tool_calls_per_turn: u32 = 32`、`default_tool_timeout_ms: u64 = 60_000`、`result_budget_chars: usize = 8_000`、`annotations_strict: bool`、`policy_enabled: bool`、`events_persist: bool`。

**移植清单（逐项验收，禁止"先切后补"）**

| # | 能力 | 移植方式 | 验收用例 |
|---|---|---|---|
| 1 | hooks | Executor 前后调用 `HookRegistry::run`，Deny → `ToolResult::Err(PermissionDenied)` + `tool.denied{source:"hook"}` | hook 拒绝时不执行工具、无副作用、事件含原因 |
| 2 | steering / follow-ups | 每轮 assistant 前 drain，插入 **pending** 区（不进 sent） | 注入消息不改变已发送前缀；`cache_hit_ratio` 不掉 |
| 3 | cancel | `tokio::select!` 竞速 provider 流 + 工具 `ToolContext.cancel` | CLI agent 仍 `kill_on_drop`；工具内可中断；返回 `truncated/ cancelled` 语义与现状一致 |
| 4 | authorization | PolicyEngine 执行点调用 `AuthorizationGate::authorize` | P0 无 host 工具时 Allow；P1 有工具后越界读写挂起 |
| 5 | sources | 结果事件附带，loop 结束 drain 到返回值 | 与 `LoopRunResult.sources` 等价 |
| 6 | tool allowlist | ToolCatalog 过滤条件 | 白名单外工具不可见、调用被拒 |
| 7 | 记忆注入 | 保留 `loop_engine.rs:316` 语义，注入进 **易变尾部** | 注入不改前缀（ADR-0043 K6） |
| 8 | SafetyGate | steward 的 `check_safety_policy` 由 `safety_gate` 控制 | steward 仍拒绕过/泄密请求；CLI/Role 默认 off（保持现状） |

**双跑对比（T0.10 的前置）**：加 `agent_loop::run_with_config` 的 shadow 模式——同一 `(history, user_task, tools)` 分别跑旧 `LoopEngine` 与新 `agent_loop`（fake provider 固定脚本），比对：transcript 序列、tool_result 内容、事件序列、终止原因。差异清单清零才允许切流。

### T0.6 Executor

```rust
pub struct ExecutorConfig {
    pub max_parallel: usize,          // 4
    pub max_per_turn: u32,            // 32
    pub default_timeout_ms: u64,      // 60_000
    pub retry_idempotent_once: bool,  // true
}

pub struct ExecutionPlan { pub groups: Vec<Vec<ToolCall>> }   // 每组内并行，组间串行

impl Executor {
    pub fn plan(&self, calls: &[ToolCall], ann: &dyn Fn(&str) -> ToolAnnotations) -> ExecutionPlan;
    pub async fn run(&self, plan: ExecutionPlan, ctx: &ToolContext, registry: &ToolRegistry,
                     policy: &PolicyEngine, budget: &ResultBudget, sink: &ToolEventSink)
        -> Vec<(String /*call_id*/, ToolResult)>;
}
```

- `plan` 规则：`parallelizable()` 的进并行组；同名非并行工具各自独立成组（强制串行）；组内顺序保持请求顺序，超 `max_per_turn` 的排队并标 `queued`。
- 超时用 `tokio::time::timeout`；超时结果 `ToolError{code: Timeout, retryable: true}`，**保留 call_id**。
- 结果顺序按请求中 call_id 顺序回灌（模型侧契约）。
- 验收：并发/串行分组、超时、取消、重试、排队、上限共 8 个用例。

### T0.7 PolicyEngine（吸收 Exchange 闸门）

```rust
pub struct PolicyEngine {
    approval: Option<Arc<ApprovalGate>>,
    authorization: Option<Arc<AuthorizationGate>>,
    sensitive_override: Vec<String>,   // 现有 approval_sensitive_tools，降级为覆盖项
}

pub enum PolicyDecision {
    Allow,
    Transform { args: serde_json::Value, note: String },   // 原 GateOutcome::Fixed{patch}
    Deny { reason: String, source: DenySource },           // 原 Rejected / Intercepted
}
```

- 判定顺序：注解派生 → 覆盖项提级 → `AuthorizationGate`（文件类）→ `ApprovalGate`（敏感类）→ hook。
- `Transform` 只允许白名单字段（路径规范化、大小限制），改写记入 `tool.call` 事件（`transformed: true`）。
- 失败关闭：任一策略组件报错 → `Deny{source: "policy"}`。
- 验收：注解派生、覆盖项提级、拒绝、参数改写、策略异常 fail-closed 共 6 个用例。

### T0.8 ResultBudget

```rust
pub struct ResultBudget { pub max_chars: usize /* 8_000 */, pub store: ArtifactStore, pub session_id: String }

impl ResultBudget {
    pub async fn admit(&self, call_id: &str, tool: &str, ann: &ToolAnnotations, raw: String)
        -> (String /*进上下文的文本*/, Option<ArtifactRef>, bool /*truncated*/);
}
```

- 阶梯：`ann.max_output_chars` 或默认 8k → 落盘 + handle + 续读提示（沿用 steward 的提示文案）；`reproducible` 结果在**压缩代际**里可丢弃（ADR-0043 P1 已有）。
- 复用 `steward/artifact_store.rs`（put/read/gc/clear_session 已齐）。
- 验收：截断、落盘、续读、GC 联动、清会话 5 个用例。

### T0.9 事件面

```rust
pub struct ToolEventSink { bus: Option<EventBus>, persist: Option<(Arc<str>, String /*session*/)> }

impl ToolEventSink {
    pub fn call(&self, tool: &str, args: &Value, ann: &ToolAnnotations, queued: bool);
    pub fn result(&self, tool: &str, call_id: &str, ok: bool, code: Option<ToolErrorCode>,
                  latency_ms: u64, output_chars: usize, truncated: bool, artifacts: &[ArtifactRef]);
    pub fn denied(&self, tool: &str, reason: &str, source: DenySource);
    pub fn timeout(&self, tool: &str, call_id: &str, ms: u64);
}
```

- steward 侧：继续发 `steward.tool_call/tool_result`（历史重放依赖），同时发统一事件（`tool.*`）——超集，不破坏 `steward_timeline`。
- `integrations/telemetry.rs` 已订阅 `tool.call`：只增字段。
- 验收：每个 call_id 必有 result 事件（含拒绝/超时）；持久化与总线一致。

### T0.10 LoopEngine 退化为装配层 + 切流

- `LoopEngine::run_with_history` 改为：构造 `AgentLoopInput` → 调 `agent_loop::run_with_config` → 把 `AgentLoopResult` 映射回 `LoopRunResult`（保持调用方 `facade.rs:875` 不变）。
- 切流开关：`app_settings` 的 `tools.unified_loop`（默认 **false**），双跑对比通过后改 true；保留一个版本后删除旧实现。
- 验收：`nuomi run`、Role 回合、团队回合三条路径端到端不回归；`cache_hit_ratio` 与压缩代际行为不变。

### T0.11 离线契约测试集（CI 硬门禁，Q7）

新增 `crates/nuomi-core/tests/tool_plane_contract.rs` + `plugins/tools` 内单测，fake provider + 脚本化响应：

| 类别 | 用例 |
|---|---|
| 契约 | descriptor→ToolDef 字节兼容；注解强制 on/off；MCP 保守默认；NPP manifest 缺注解跳过 |
| 执行 | 并行分组、串行强制、超时、取消、幂等重试、排队、每轮上限、call_id 顺序 |
| 策略 | 注解派生审批、覆盖项提级、参数改写、拒绝来源、fail-closed、hook 拒绝无副作用 |
| 预算 | 8k 截断、落盘 + 续读、reproducible 丢弃、GC、清会话 |
| 事件 | 每 call_id 有结果、拒绝/超时事件字段、持久化一致 |
| 等价 | steward 9 工具适配前后等价；LoopEngine 7 项能力等价；双跑对比零差异 |

### T0.12 门禁与文档

- `cargo fmt --all`；`cargo clippy --all-targets -- -D warnings`；按模块过滤跑 core 测试 + `cargo test -p nuomi-cli` + `cargo test -p nuomi-shell --lib`。
- 改 Rust 类型 → `pnpm contracts:gen` + `pnpm typecheck` + `pnpm lint` + `pnpm vitest run src/features/settings src/lib/ipc`。
- `principle.md` 追加「统一工具平面」章节（设计思想、移植清单、量化权衡、数据流）。
- ADR-0045 状态更新为 Accepted，附实现差异表。

---

## 3. P1：通道点亮（模块级）

### T1.1 host 文件工具（Q3=A）
- `tools/host_fs.rs`：`read_file / write_file / create_file / delete_file / search_files / list_dir / glob / grep`，统一走 `ToolContext`，路径规范化 + 符号链接解析在工具内完成（不依赖网关）。
- 目录语义对齐 `sandbox/types.rs` 的 `authorized_dirs`；`read_only` 类在绑定目录内自由，越界读挂起；写删一律挂起。
- 验收：越界读/写/删、路径穿越、符号链接逃逸、大文件截断、并发写串行 共 10 用例。

### T1.2 MCP 接线 + 管理面（Q4=A）
- 迁移 `0053_mcp_servers.sql`：`id/name/transport(json)/enabled/tools_hash/approval_state/created_at/updated_at`；`store/repos/mcp_servers.rs` CRUD；密钥/敏感 header 走 keyring 引用。
- IPC：`list_mcp_servers / upsert_mcp_server / delete_mcp_server / approve_mcp_server / list_mcp_tools` + `pnpm contracts:gen`。
- 设置页：新增「MCP」tab（列表、启停、工具列表、描述变更待批准）。
- `McpPlugin` 由 `facade` boot 按表注册；工具描述哈希变化 → `pending_approval`（未批准不进工具集）。

### T1.3 MCP 双模协议
- `McpClient`：先 `server/discover`；支持 → 无状态模式（每请求 `_meta` 带协议版本/能力/`clientInfo`）；不支持 → 旧 `initialize`；列表变化用 `subscriptions/listen`，不支持则轮询（间隔可配）。
- 注解映射：`readOnlyHint/destructiveHint/idempotentHint/openWorldHint` → `ToolAnnotations{source: McpHints}`；缺失 → `mcp_default()`。
- 验收：新旧服务器各一例端到端；握手失败降级；列表变化生效。

### T1.4 Exchange 下线（Q5=A）
- 删除 `ToolRegistry.exchange` 字段、`execute_via_exchange/execute_gated`、3 个 exchange 读取工具、`set_exchange` 及 facade fork 里的 journal 传递。
- `GateOutcome` 语义已在 T0.7 由 PolicyEngine 承载；ADR-0007 标 Superseded；`cargo clippy` 无死代码告警。

---

## 4. P2：规模化（模块级）

- **T2.1 ToolCatalog + 延迟加载**：`tools/catalog.rs`；`defer_loading` 标记 + `tool_search` 工具；本地 BM25（名称/描述/参数名/参数描述），可选叠加 ADR-0044 embedding；默认返回 5，`limit` 可调。
- **T2.2 代际轮换**：工具集变化 → `set_cache_scope("{sid}:gN")`，同一代际内搜索结果累积；被延迟工具不进缓存前缀。
- **T2.3 注入检测与出站白名单**：`open_world` 结果包"untrusted"边界 + 注入模式检测 + PII 标记；出站域名/收件人白名单。
- **T2.4 `nuomi bench tools`**：30 任务手动基准（CLI 新子命令），输出选择准确率/参数合法率/输入 token/结果 token 占比/P95。
- 验收：>30 工具场景定义 token −60%；代际轮换后命中率回升；注入用例全拦截。

---

## 5. P3：编排层（模块级）

- **T3.1 ADR-0046**：沙箱 ↔ 内核工具桥接协议（通道形态、schema 校验、配额/超时、错误回传、审计）。
- **T3.2 code mode**：`tools/codegen.rs` 导出 Python 函数表；执行走 `SandboxTaskType::RunCode`；路由仅限扇出/聚合/检索；结果只回传最终输出。
- **T3.3 Skills 加载器**：`SKILL.md` 目录扫描 + 元数据常驻 + 命中加载；与 ToolCatalog 共用按需披露。
- 验收：扇出任务 token −50%；顺序任务成本不上升；沙箱越权用例全拒绝。

---

## 6. 顺序与依赖

```
T0.1 ─┬─▶ T0.2 ─┬─▶ T0.3 ─▶ T0.4 ─▶ T0.5 ─┬─▶ T0.6 ─┐
      │         │                          ├─▶ T0.7 ─┼─▶ T0.10 ─▶ T0.11 ─▶ T0.12
      └─────────┘                          ├─▶ T0.8 ─┤
                                           └─▶ T0.9 ─┘
T0.10 ─▶ T1.1 ─┐
T0.12 ─▶ T1.2 ─┼─▶ T1.3 ─▶ T1.4 ─▶ T2.1 ─▶ T2.2 ─▶ T2.3 ─▶ T2.4 ─▶ T3.1 ─▶ T3.2 ─▶ T3.3
```

**硬依赖**：T0.5 之前不得开始 T0.6–T0.9（执行器要跑在统一 loop 里）；T0.10 双跑对比未过不得切流；T1.x 需要 T0.12 的门禁基线；T2/T3 需要 T2.4 的 bench 数据。

---

## 7. 开关与回滚清单

| 开关（`app_settings`） | 默认 | 作用 |
|---|---|---|
| `tools.annotations_strict` | true | 注解强制校验；缺失即注册失败，第三方走可见的 `Undeclared` 保守默认 |
| `tools.unified_executor` | true | 统一执行器切流（显式 0/false/off 回退） |
| `tools.host_fs_enabled` | true | host 文件工具注册 |
| `tools.tool_search_enabled` | false | 延迟加载 + tool_search |
| `tools.codegen_enabled` | false | code mode（回环桥 + 沙箱 run_code） |
| `tools.outbound_hosts` | （空） | 出站域名白名单，逗号分隔；空 = 不额外限制 |
| `tools.policy_enabled` | true | PolicyEngine（false = 全部 Allow，等价现状） |
| `tools.result_budget_chars` | 8000 | 结果预算阈值（0 = 关闭） |
| `tools.events_persist` | false | 统一事件是否落库 |
| `tools.max_parallel_tool_calls` | 4 | 并发上限 |
| `tools.tool_search_enabled` | false | 延迟加载（P2） |
| `tools.codegen_enabled` | false | code mode（P3） |

回滚 = 关对应开关；P1 的 host 工具与 MCP 通过禁用条目回滚；Exchange 下线不可回滚（已由 PolicyEngine 覆盖语义）。

---

## 8. 完成定义（DoD）

- P0：契约与统一执行器落地，三条主干路径（CLI run / Role 回合 / steward）行为等价；离线契约用例进 CI；clippy 零警告；`principle.md` 与 ADR-0045 更新。
- P1：host 文件工具 + 授权网关真实生效；MCP 表 + 设置页 + 双模协议；Exchange 清理完毕。
- P2：延迟加载 + 代际轮换 + 注入检测 + bench 脚本。
- P3：ADR-0046 桥接 + code mode + Skills 加载器。
- 每个阶段结束都要有：门禁输出摘要、`principle.md` 机制章节、ADR 差异表、开关默认值说明。