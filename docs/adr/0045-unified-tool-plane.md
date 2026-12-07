# ADR 0045: 统一工具平面（Unified Tool Plane）

- **状态**: Accepted；P0（契约 + 统一执行器 + steward 切流 + 双跑 + 开关翻转）已交付（2026-12-05），P1–P3 待做
- **日期**: 2026-12-05
- **决策者**: user + core-engineer / bridge-engineer
- **依赖**: ADR-0030（审批/注入）、ADR-0043（前缀冻结 + 代际 + ArtifactStore）、ADR-0044（embedding 通道）、ADR-0022（沙箱）
- **取代**: ADR-0007（Exchange FS）——本 ADR 决策 Q5 下线 exchange 路径，闸门能力并入 PolicyEngine
- **依据**: `docs/research/agent-tool-system-2026-12.md`
- **不变更选型**: 不引入新语言/新存储；沙箱复用现有 CubeSandbox `RunCode`；向量检索复用 ADR-0044 的 `EmbeddingProvider`。

## 背景

调研结论是"工具系统的主要矛盾已从能不能调用变成上下文预算"，但落地前必须先说清 nuomi 自己的结构性问题——**工具不是一个系统，而是四个互不相通的平面**：

| # | 事实 | 证据 |
|---|---|---|
| K1 | 内核 `Tool` trait 只有 `def/execute/suspend_on_call`，**没有执行上下文**（无 db、secrets、session、role、bus、预算），所以 `build_agent_task_tools` 这类工具只能把上下文 `Arc` 进构造函数再 fork 注册表 | `plugins/tools.rs:22`、`facade.rs:837` |
| K2 | boot 注册的是**空注册表**；生产工具只有 NPP 侧载工具 + 带 overlay 会话 fork 出来的 2 个 agent-task 工具 | `facade.rs:318,837-860` |
| K3 | Steward 是**第二套** trait/注册表/loop：9 个内置工具、持久 `steward.tool_call/tool_result` 事件、artifact 落盘、代际压缩——内核 loop 一项都没有 | `steward/tools.rs:77,147`、`steward/llm_loop.rs:178,721`、`steward/events.rs:86` |
| K4 | 授权网关按 `write_file/create_file/delete_file/read_file/search_files` 这些**并不存在的工具名**做策略；原生 provider 的 Role 回合里它实际上是空转的 | `services/authorization.rs:31`、仓库内无对应 `impl Tool` |
| K5 | MCP 客户端完整（stdio + Streamable HTTP + `tools/list`）但**未接线**，只有集成测试实例化 `McpPlugin` | `plugins/mcp.rs:298`、`crates/nuomi-core/tests/mcp_*.rs` |
| K6 | Exchange FS（提交→闸门→执行→回执 + 3 个读取工具）已实现但生产从未创建 `ExchangeJournal` | `plugins/tools.rs:114`、仅测试调用 `set_exchange` |
| K7 | 调用执行是**串行** `for` 循环；错误/拒绝统一拼成字符串；无每工具超时；内核路径无结果上限 | `plugins/loop_engine.rs:479,540` |
| K8 | 团队编排不带工具（pipeline/router `tools: []`），群聊只有一个 handoff；CLI Agent 适配器明确忽略 `request.tools` | `orchestrator/pipeline.rs:54`、`router.rs:138`、`adapters/cli.rs:560` |
| K9 | 观测只有 `tool.call` 一个总线事件（无结果、无 token、无耗时、无拒绝原因）；steward 侧反而更完整 | `plugins/tools.rs:252` |
| K10 | 工具定义全量进 `tools` 数组，无延迟加载；`reproducible` 只标了 4 个 steward 工具 | `plugins/loop_engine.rs:304`、`steward/tools.rs:99` |
| K11 | Skill 只有配置枚举（`SkillFormat::SkillMd`），运行期没有加载器，长指令仍只能塞 system prompt | `domain/entities.rs:1109` |

**问题定性**：这不是"缺功能"，而是**能力被分散在四条路径上、且关键扩展通道（MCP / Exchange / 授权目标工具）处于休眠**。在这种情况下直接上 tool search 或 code mode，只会把碎片复制一遍。

## 已确认决策（Interview，2026-12-05）

| # | 议题 | 决策 | 连带影响 |
|---|---|---|---|
| Q1 | 契约迁移 | **A 全量迁移**：`Tool` 改为 `call(&ctx, args) -> ToolResult`，旧 `execute` 保留默认实现作过渡期，P0 内迁完 NPP/MCP/agent_task 四类实现 | 改动面最大但契约唯一；过渡期必须有 `execute` 默认实现以免外部插件立刻断裂 |
| Q2 | steward 与内核 | **C 反向统一**：以 `steward::llm_loop` 为唯一执行器，内核 `LoopEngine` 退化为参数装配层 | 必须移植 7 项 LoopEngine 独有能力（见 §2 移植清单）；cancel 的 mid-token abort 与 hooks/授权是安全路径，回归必须逐项覆盖 |
| Q3 | host 文件工具 | **A 提供全套并走授权网关**：`read_file/write_file/create_file/delete_file/search_files/list_dir/glob/grep` | 目录白名单对齐 sandbox `authorized_dirs`；`services/authorization.rs` 从死代码变真实拦截点；评测集要加越界读写用例 |
| Q4 | MCP 管理面 | **A 独立 `mcp_servers` 表 + 设置页 CRUD**；描述哈希变更需人工重新批准 | 一条迁移 + 一个设置页 + 若干 IPC；密钥走 OS keyring |
| Q5 | Exchange FS | **A 下线**：删除 journal 接入与 3 个读取工具；`GateOutcome::{Rejected, Intercepted, Fixed{patch}}` 语义并入 PolicyEngine | 单寻址（artifact）；ADR-0007 标记 Superseded；参数改写变成 policy transform |
| Q6 | code mode | **A Python 优先；沙箱↔内核桥接另立 ADR-0046** | 桥接是新攻击面，必须单独设计（schema 校验、配额、超时、白名单工具） |
| Q7 | 评测 | **A 两层分离**：离线契约用例进 CI 硬门禁；在线质量用 `nuomi bench tools` 手动基准 | CI 不需要 provider 密钥；在线指标不阻塞合并 |
| Q8 | 注解默认 | **D 强制显式**：一方工具必须声明全部注解，缺失即注册失败 | MCP 无法强制 → 缺失 hints 时保守默认 + `annotations_source: "mcp-default"` 标记，首次批准时展示 |

## 目标与非目标

**目标**
1. 一套工具契约（描述 + 上下文 + 结果 + 错误），**一个执行器**（Q2=C）。
2. 策略由**注解**驱动（并发、超时、审批、结果预算），不再按工具名硬编码。
3. 结果预算统一（截断/落盘/可复现丢弃），与 ADR-0043 的前缀冻结协作而非冲突。
4. MCP、host 文件工具两条休眠通道点亮；Exchange 下线。
5. 观测与评测可度量：每个工具调用都有结果事件、token、耗时、拒绝原因。

**非目标（本期不做）**
- 不做 LLM rerank / query rewriting（成本与 ADR-0043 纪律冲突）。
- 不默认开启 tool search 与 code mode（阈值触发 + 显式开关）。
- 不重命名现有工具（会同时破坏 prompt cache、评测基线与用户习惯）。
- 不把注解当安全边界：隔离只由 authorization gate 与沙箱执行。
- 不保留 Exchange FS（Q5）。

## 设计原则（不变量）

1. **工具定义是契约，注解是策略输入，不是权限**：真正的边界由 authorization gate 与沙箱执行。
2. **前缀稳定优先**：`tools` 数组与会话内工具集只在"代际"边界变化（ADR-0043 generation）；延迟加载、MCP 列表变化、注解变更一律走代际轮换。
3. **失败必须可解释**：每个 `tool_call_id` 都有结果——成功体或结构化错误。
4. **结果先进预算再进上下文**：任何工具结果写入 transcript 前都要过 ResultBudget。
5. **默认关闭、显式开启**：MCP、code mode、tool search 全部 opt-in，并各有降级路径。
6. **注解缺失不可默认放行**：一方工具缺失即拒绝注册；第三方工具缺失即保守默认 + 可见标记（Q8）。

## 架构

```
                 ┌──────────────── ToolCatalog（发现/延迟加载） ────────────────┐
                 │  descriptors + 注解 + 本地检索（BM25 / ADR-0044 embedding） │
                 └───────────────────────────┬───────────────────────────────┘
                                             │ 选定工具集（代际冻结）
┌────────────┐   ┌───────────────────────────▼───────────────────────────────┐
│ ToolContext│──▶│ 统一执行器（steward loop）：分组并发 · 超时 · 取消 · 重试  │
└────────────┘   └───┬───────────────┬───────────────┬───────────────────────┘
                     │               │               │
            ┌────────▼──────┐ ┌──────▼──────┐ ┌──────▼────────┐
            │ PolicyEngine  │ │ResultBudget │ │ ToolEventSink │
            │ 审批/改写/拒绝 │ │截断/落盘    │ │ call/result/… │
            └───────────────┘ └─────────────┘ └───────────────┘
                     │
        ┌────────────▼──────────────────────────────────────────┐
        │ 工具实现：Builtin · HostFS · MCP · NPP · Sandbox(Code)│
        └───────────────────────────────────────────────────────┘
```

### 1. 统一契约（Q1=A、Q8=D）

```rust
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub output_hint: Option<String>,
    pub examples: Vec<serde_json::Value>,
    pub annotations: ToolAnnotations,   // 必填，缺失即注册失败（一方工具）
    pub reproducible: bool,
}

pub struct ToolAnnotations {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
    pub requires_approval: Option<bool>,
    pub timeout_ms: Option<u64>,
    pub max_output_chars: Option<usize>,
    pub source: AnnotationSource,       // Declared | McpHints | McpDefault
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

pub enum ToolResult {
    Ok { content: String, structured: Option<serde_json::Value>, artifacts: Vec<ArtifactRef> },
    Err(ToolError),
}

pub struct ToolError {
    pub code: ToolErrorCode,   // InvalidArguments | NotFound | PermissionDenied | Timeout | Unavailable | Internal
    pub message: String,
    pub retryable: bool,
    pub hint: Option<String>,
}
```

- `Tool` trait 改为 `async fn call(&self, ctx: &ToolContext, args: &Value) -> ToolResult`；旧 `execute(&self, args)` 保留**默认实现**（内部构造最小 `ToolContext` 或报错"需要上下文"），保证外部插件在过渡期仍可加载。
- **注解强制（Q8）**：`register` 校验 `annotations` 是否显式提供（用 `Option<ToolAnnotations>` 在注册入口区分"未提供"与"全 false"），一方工具未提供 → `HarnessError`；NPP 插件需在 manifest 增加注解字段。
- **MCP 回退**：MCP 工具优先用 `readOnlyHint/destructiveHint/idempotentHint/openWorldHint`（`source = McpHints`）；缺失项按保守默认（`read_only=false, destructive=true, idempotent=false, open_world=true`）并标 `McpDefault`，在 server 批准页展示。
- **Steward 适配**：`StewardToolAdapter` 把 9 个工具包成 `Tool`，`StewardToolContext` 由 `ToolContext` 构造；迁移后删除 steward 侧重复的 `tool_def`/`reproducible` 列表。

### 2. 统一执行器（Q2=C）

以 `steward::llm_loop` 为唯一执行器；`LoopEngine` 退化为参数装配层（构造 provider/config/hooks/授权/allowlist/记忆注入后调用统一 loop）。**移植清单**（LoopEngine 独有、必须进统一 loop）：

| 能力 | 现状 | 移植要点 |
|---|---|---|
| hooks（Pre/PostToolCall） | `loop_engine.rs:487` | 统一 loop 在 Executor 前后调用 `HookRegistry`，拒绝原因进 `tool.denied` |
| steering / follow-ups | `LoopEngine.steering/follow_ups` | 作为 pending 区的"下一轮注入"，**不得写入 sent 前缀**（ADR-0043 不变量 2） |
| cancel（含 mid-token abort） | `LoopEngine.cancel` | 下传到 `ToolContext.cancel`；provider 流被 drop 时 CLI agent `kill_on_drop` 语义必须保留 |
| authorization gate | `loop_engine.rs:509` | 保留为 PolicyEngine 的执行点（Q3=A 后真正有工具可拦） |
| sources 证据收集 | `source_collector` | 结果事件附带 sources，回合结束汇总 |
| tool allowlist | `LoopEngine.tool_allowlist` | 变成 ToolCatalog 的过滤条件 |
| 记忆注入 | `loop_engine.rs:316` | 保持"只进易变尾部"（ADR-0043 K6） |

执行语义（新增）：

- **并发分组**：`read_only && !destructive` 进并行组（默认上限 4），其余按出现顺序串行；同名写工具强制串行。
- **超时**：默认 60s，`annotations.timeout_ms` 覆盖；超时回灌 `Timeout` 并保留 `tool_call_id`。
- **重试**：仅 `idempotent && retryable` 自动重试 1 次。
- **每轮上限**：接受 32、并发 4–8，超限排队并在事件标 `queued`。

### 3. PolicyEngine（吸收 Exchange 闸门，Q5=A）

策略输入 = 注解 + 会话状态 + 用户配置；输出 = 执行计划 + 可能的参数改写/拒绝。

- **拒绝**：`tool.denied` 事件带 `source`（hook / policy / authorization / user）与可操作原因。
- **改写参数**（原 `GateOutcome::Fixed{patch}`）：policy transform，仅允许白名单字段（如路径规范化），改写记录进事件。
- **审批**：`ApprovalGate`（敏感名列表）与 `AuthorizationGate`（文件授权）保留为执行点；"是否敏感"由 `destructive || open_world || requires_approval` 派生，持久化名列表降级为**覆盖项**（把只读工具临时提级）。
- **出站**：`open_world` 结果过注入检测与 PII 标记；出站域名/收件人白名单。
- **失败关闭**：策略层异常一律按拒绝处理。

### 4. ResultBudget

三级阶梯（与 ADR-0043 成本阶梯同构）：

1. **截断**：超 `max_output_chars`（默认 8k，与 artifact 阈值对齐）截断并附"用 `read_artifact(id, offset, limit)` 续读"指引。
2. **落盘**：`reproducible` 或超阈值结果写 `ArtifactStore`，上下文只留 handle（steward 已有实现，统一 loop 复用）。
3. **摘要**：仅在压缩代际发生（ADR-0043 P1 `compact_surface`），单轮内不做 LLM 摘要。

### 5. 事件面

| 事件 | 字段 |
|---|---|
| `tool.call` | tool、arguments、annotations、queued |
| `tool.result` | tool、tool_call_id、ok、code、latency_ms、output_chars、truncated、artifact_ids |
| `tool.denied` | tool、reason、source |
| `tool.timeout` / `tool.error` | tool、tool_call_id、code、retryable |

steward 既有 `steward.tool_call/tool_result` 与历史重放保持兼容（新事件是超集）；`integrations/telemetry.rs` 已订阅 `tool.call`，字段扩展向后兼容。

### 6. ToolCatalog 与延迟加载（P2，阈值触发）

- 工具集 >30 才启用：`defer_loading` + `tool_search`；检索用本地 BM25，可选叠加 ADR-0044 embedding。
- **与前缀冻结**：被检索到的工具展开进 `tools` 属"工具集变化"→ 触发新 generation；同一代际内搜索结果累积（与 Anthropic"历史 tool_reference 持续展开"一致）。
- 默认返回 5 个，`limit` 可调；被延迟工具不进缓存前缀。

### 7. Code mode（P3，Q6=A）

- Python 优先；工具函数表由 `ToolCatalog` 导出；执行走 `SandboxTaskType::RunCode`（runtime + source + `authorized_dirs` + artifacts）。
- 路由：仅"扇出 / 批量聚合 / 检索"三类；顺序推理型走普通路径（τ²-bench 成本 +8%）。
- **桥接协议另立 ADR-0046**：沙箱内经受控通道回调内核工具（白名单工具、schema 校验、每桥超时与配额、结果预算），不直连 MCP。

### 8. MCP（P1，Q4=A）

- 新表 `mcp_servers`：name、transport（stdio `command/args/env` 或 HTTP `url/headers`）、enabled、tools_hash、approval_state、created_at/updated_at；敏感值走 keyring。
- 设置页 CRUD + 工具列表查看；`tools_hash` 变化 → `pending_approval`，未批准前该 server 工具不进工具集（防 rug pull）。
- 协议双模：`server/discover` 探测 → 新规范无状态（每请求 `_meta`）或旧 `initialize`；`subscriptions/listen` / 轮询处理列表变化。
- 注解映射见 §1；`open_world` 默认进审批；禁止 token passthrough。

### 9. Host 文件工具（P1，Q3=A）

- 实现 `read_file/write_file/create_file/delete_file/search_files/list_dir/glob/grep`，注解：读类 `read_only=true, destructive=false`；写删类 `read_only=false, destructive=true, idempotent=false`；全部 `open_world=false`、`timeout_ms` 显式。
- 目录语义与 sandbox `authorized_dirs` 对齐：绑定工作目录内读自由；写/删与**越界读**挂起（现有 D7 保守策略）。
- 授权网关成为真实拦截点；评测集必须覆盖越界读写、符号链接逃逸、路径穿越。

### 10. Skills（P3）

长指令/流程知识迁到 skill 目录（`SKILL.md` + 脚本），元数据常驻、正文命中才加载；与 ToolCatalog 共享"按需披露"。现有 `SkillFormat` 配置保留。

## 落地路线

| 阶段 | 内容 | 门禁 |
|---|---|---|
| **P0** 契约 + 统一执行器 | `ToolDescriptor/ToolContext/ToolResult/ToolError`；trait 迁移（Q1）；注解强制（Q8）；`StewardToolAdapter`；**把 LoopEngine 7 项能力移植进统一 loop（Q2=C）**；Executor 并发/超时/取消/重试；PolicyEngine（含原 exchange 闸门语义）；ResultBudget；事件面 | 离线契约用例全绿（Q7）；steward 9 工具行为不变；cancel/hook/授权三条安全路径回归逐项覆盖；CLI `nuomi run` 与 Role 回合端到端不回归 |
| **P1** 通道点亮 | host 文件工具 + 授权网关生效（Q3）；`mcp_servers` 表 + 设置页 + 哈希批准 + 双模协议（Q4）；Exchange 下线清理（Q5） | 越界读写用例全部拦截；新旧 MCP 服务器各一例端到端；描述篡改触发重新批准；删除 exchange 后无残留引用 |
| **P2** 规模化 | ToolCatalog 延迟加载（>30 工具）+ 代际轮换；注入检测与出站白名单；`nuomi bench tools` 手动基准 | 定义 token 下降 ≥60%；代际轮换后 `cache_hit_ratio` 回升；注入用例全部拦截 |
| **P3** 编排层 | code mode（Python + ADR-0046 桥接）；Skills 渐进加载 | 扇出类任务 token −50%；顺序类成本不上升；沙箱越权用例全部拒绝 |

## 验收

| # | 指标 | 阈值 |
|---|---|---|
| 1 | 每个 `tool_call_id` 都有结果事件 | 100%（含拒绝/超时） |
| 2 | 结构化错误可区分 | 6 类 code 各有用例；模型不再把拒绝当失败重试 |
| 3 | 单工具结果进入上下文的体量 | ≤8k 字符（超限落盘 + 续读提示） |
| 4 | 只读扇出延迟 | 4 并发 P95 不高于串行 1.2×，总耗时显著下降 |
| 5 | 超时 | 挂死工具在 `timeout_ms` 内返回结构化超时，loop 不被拖死 |
| 6 | 统一执行器等价性 | LoopEngine 7 项能力在统一 loop 下行为一致（逐项用例） |
| 7 | cancel | CLI agent mid-token abort 仍能 `kill_on_drop`；工具内取消生效 |
| 8 | 注解强制 | 一方工具缺注解注册失败；MCP 缺 hints 走保守默认且可见 |
| 9 | MCP | 新旧协议各一例通过；描述篡改触发重新批准 |
| 10 | 授权 | 越界读/写/删、路径穿越、符号链接逃逸全部触发气泡；策略异常 fail-closed |
| 11 | 工具定义 token | >30 工具场景下降 ≥60%（P2） |
| 12 | 缓存 | 代际轮换后 `cache_hit_ratio` 回升到轮换前水平 |

## 风险与回滚

- **统一执行器是最大风险（Q2=C）**：steward loop 原本只服务桌面管家回合，现在要承载 CLI、Role、团队路径。缓解：P0 内先做"双跑对比"（同一输入分别走新旧执行器，比对 transcript/事件/工具结果），差异清单清零后再切流；cancel 与授权两条安全路径不允许"先切后补"。
- **契约迁移波及四类实现（Q1=A）**：保留 `execute` 默认实现作过渡，外部插件不会立刻断裂；但"需要上下文的工具"在过渡期必须显式迁移，否则拿到的是最小上下文。
- **注解强制（Q8=D）会让现有工具全部注册失败**：必须先补齐注解清单（一次性迁移 PR），再打开强制校验（用配置开关分两步）。
- **host 文件工具扩大攻击面（Q3=A）**：越界读按 D7 保守挂起；路径规范化与符号链接解析必须在工具内完成，不能依赖网关。
- **MCP 第三方注解不可信**：保守默认 + 可见标记 + 首次批准展示；描述哈希防 rug pull。
- **code mode 桥接是新攻击面**：单独 ADR-0046；沙箱内不直连 MCP、不读宿主密钥。
- **回滚**：P0 的 Executor/预算/事件可按工具或会话关闭；注解强制、host 工具、MCP、延迟加载、code mode 均为开关式 opt-in。

## 备选方案与否决理由

| 方案 | 结论 |
|---|---|
| 保持双注册表，只在两边各补功能 | 否决（用户 Q2 选 C：统一执行器） |
| 适配器共享契约、保留两个 loop | 否决（同上）；契约统一仍保留（`Tool` 单一 trait） |
| 内核 loop 保持独立、steward 改用内核 Executor | 否决（与 Q2=C 相反） |
| 先上 tool search / code mode | 否决：工具数当前 <15（内核为 0），收益为负 |
| 统一用 MCP 承载所有内置工具 | 否决：内置工具需要 db/secrets/session 与审批气泡，MCP 往返更慢且丢上下文 |
| 结果统一走 Exchange FS | 否决（Q5=A 下线）：artifact 更轻且已验证，闸门语义并入 PolicyEngine |
| 注解即权限（跳过 authorization gate） | 否决：注解是声明，边界由网关与沙箱保证 |
| 注解缺失按保守默认静默放行 | 否决（Q8=D）：强制显式，缺失即失败；第三方走可见的保守默认 |


## 实现备注（2026-12-05）

| 项 | 落地形态 | 与本文差异 |
|---|---|---|
| 契约 | `tools/{mod,annotations,adapter_steward,executor,policy,budget,events}.rs`；`Tool` 增 `call/annotations/descriptor`，`execute` 保留默认实现 | `ToolDef` 未改字段（`output_hint/examples` 只在 `ToolDescriptor`），wire 字节不变 |
| 执行器 | LoopEngine 增 `with_executor/with_cache_first/with_tool_runtime/with_result_budget/with_context_budget`；`run_tool_batch` 走 Executor | steward 仍逐调用串行（未用 Executor 并发分组），dispatch 已统一 |
| 切流 | steward 9 工具经 `StewardToolAdapter` 进统一注册表；`SuspendRequest.payload` 回放原始 `StewardReply` | `steward.tool_call/result` 持久事件保留 |
| 双跑 | 6 例零差异：无工具/工具成功/suspend/工具错误/hook 拒绝/事件比对 | unified 额外发 `tool.denied/timeout/error`（观测超集） |
| 开关 | `tools.unified_executor` / `tools.cache_first` 默认 **true**，`app_settings` 显式 `0/false/off` 回退 | 设置页 UI 未做（P1） |
| 结果预算 | 开启时 8k 字符截断 + artifact 续读 | 仅 unified 路径生效，legacy 路径不变 |
| 未做 | host 文件工具、MCP 接线、ToolCatalog 延迟加载、code mode、Skills | P1–P3 |


## 实现备注（2026-12-07，P1–P3）

| 阶段 | 落地形态 | 与本文差异 |
|---|---|---|
| P1 通道 | tools/host_fs.rs（8 工具，绑定目录 canonicalize + 符号链接拦截）、0053_mcp_servers.sql + store/repos/mcp_servers.rs + 6 IPC + Settings「MCP」页、MCP server/discover 优先/initialize 回退、Exchange 下线（ADR-0007 Superseded） | host 工具在无交互授权门（headless）时以绑定目录为硬边界；有门时信任门决定 |
| P2 规模化 | tools/catalog.rs BM25 + tool_search（>30 工具触发）、工具集变化即 generation+1、tools/safety.rs untrusted 边界 + 注入/PII 标记、tools/outbound.rs 域名白名单（MCP HTTP + integration webhook）、nuomi bench tools | 白名单空列表 = 不额外限制；注入检测为标记而非丢弃 |
| P3 编排 | tools/skills.rs（SKILL.md 扫描/元数据/按需加载）、tools/codegen.rs（Python 桩 + 只读扇出判定）、tools/code_mode.rs（回环桥 + run_code + RegistryDispatcher）、plugins/code_mode_runner.rs（SandboxCodeRunner）、ADR-0046 Accepted | code mode 由 tools.codegen_enabled 控制（默认 false）；执行器需保证 loopback-only；Skills 仅扫用户配置目录 nuomi/skills |

## 后续待决

1. **ADR-0046**：沙箱 ↔ 内核工具桥接协议（Q6 遗留）——通道形态、schema 校验、配额与超时、错误回传、审计事件。
2. **MCP hints 缺失的具体回退矩阵**：是否对 `open_world` 一律 true，还是按 server 类型推断。
3. **`nuomi bench tools` 任务清单**：30 个任务的来源与维护方式（Q7 只定了分层）。
4. **注解迁移清单**：9 个 steward 工具 + 2 个 agent-task 工具 + host 工具 + NPP manifest 字段的具体取值。
5. **NPP manifest 注解字段**：新增字段的向后兼容（缺省时是否等同"注册失败"）。