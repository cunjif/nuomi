# ADR 0043: 缓存优先的上下文管理（Cache-First Context Manager）

- **状态**: Accepted；P0-A/B/C（2026-12-04）、P1/P2/P3/P4（2026-12-05）均已交付
- **日期**: 2026-12-04
- **决策者**: user + core-engineer / bridge-engineer
- **依据**: `docs/research/agent-context-management-2025-2026.md`（§3.3 缓存纪律、§4.1 dsh surface replace、§4.2/4.3 Claude Code / Codex、§7 nuomi 映射）
- **依赖**: ADR-0002（append-only 事件）、ADR-0007（Exchange FS）、migration 0007（`sessions.cache_scope`）
- **不变更选型**: 本 ADR 不改技术栈，只改 `ChatRequest` 的填充策略与发送视图的构造方式。

## 背景

研究综述的核心结论是「窗口做大不如前缀管好」。对 nuomi 代码逐点核查后发现：**上下文管理的零件齐全，但生产路径的 prompt cache 命中率为 0**，且问题不在压缩算法，而在前缀稳定性。

| # | 事实 | 证据 |
|---|---|---|
| K1 | 缓存开关从未打开：所有生产 `ChatRequest` 都填 `cache_retention: None` / `cache_scope: None`；`sessions::set_cache_scope` 与 `cache_scope()` 只有测试调用，`0007` 的列从未写入值 | `steward/llm_loop.rs:288`、`plugins/loop_engine.rs:388`、`facade.rs:718`、`store/repos/sessions.rs:374` |
| K2 | `prune_view` 每次 LLM 调用前重跑，且会**回改已发送的消息**：`collapse_duplicates` 把旧工具结果改写成占位符；`build_fold_summary` 把每轮重算的摘要放在视图**头部**（历史之前）→ 一旦超 32768 预算，每轮前缀都变 | `providers/context.rs:134,437`、`steward/llm_loop.rs:264` |
| K3 | 动态内容混进稳定层：快照失败提示拼进 system 头部；记忆 digest 按 recall 结果插在历史中间；`ToolRegistry::set_exchange` 会动态改变工具集 | `steward/llm_loop.rs:219`、`plugins/loop_engine.rs:342`、`plugins/tools.rs:114` |
| K4 | `Usage.cache_read_tokens` 已解析但无人持久化/聚合，用量面板只算 `chars/4` → 命中率连基线都没有 | `providers/openai.rs:184`、`anthropic.rs:193`、`services/session_context.rs:253` |
| K5 | `openai.rs` 把 `prompt_cache_key` 发到 `/chat/completions`；该字段属于 OpenAI Responses API，不是 Chat Completions 标准参数，多数兼容实现忽略或拒绝 | `providers/openai.rs:41,114` |

另有一处结构性不对称：steward 的 `llm_loop` 每次调用都裁剪（缓存敌意），而 `LoopEngine` 完全不裁剪（`transcript.clone()` 直发，仅 CLI 交接有 `truncate_history_chars`）→ 前缀天然稳定但会顶满窗口。P0 先统一两者的**缓存能力门控**；`LoopEngine` 的裁剪策略统一留待 P1。

`principle.md` §7 声称的「缓存纪律」只实现了前半句（system/工具集稳定），后半句（打点、谱系）是死代码。

## 决策

### 1. 三条不变量（覆盖一切后续实现）

1. **已发送的消息字节冻结**：任何一轮请求发出后，其 `messages` 前缀不再被改写。去重、角色修复、大结果摘要都只允许作用于**尚未发送**的尾部。
2. **摘要不得进入缓存前缀**：P0 把折叠摘要从「视图头部」移到「冻结段之后」，因此即使摘要每轮重算也不破坏缓存；P1 的代际压缩进一步把摘要固定为新 generation 的起点，并对 lineage 轮换做一次显式缓存重建。
3. **缓存命中率是可测门禁**：`cache_hit_ratio` 必须由 provider 回报的 `Usage` 计算并暴露，P0 起进入回归测试。

### 2. 发送视图布局

```
[冻结前缀] system(字节稳定) + tools(固定顺序) + pinned 规则 + 已发送历史段
      ◀── cache breakpoint（稳定边界）
[易变尾部] 本轮 user / tool_call / tool_result / 动态 note / 折叠摘要
```

- 缓存按**前缀**匹配：只要冻结段不变，其后的任何变化都不影响已缓存前缀。因此把折叠摘要从「视图头部」移到「冻结段之后」即可消除 K2 的每轮失效，无需先实现完整摘要压缩。
- 快照失败提示在 P0 从 system 移到 user 消息尾部；记忆 digest 移出历史中间、附件块与工具集冻结留待 P1（当前 `LoopEngine` 的 digest 仍插在 `history_len`，因该路径不做发送视图裁剪，不影响缓存前缀）。
- 工具集 `BTreeMap` 顺序确定（`plugins/tools.rs:61`），会话内冻结；新增工具在下个代际生效。

### 3. 缓存能力门控（不让上层感知 vendor）

`LlmProvider` 增加带默认实现的 `cache_capability()`，返回 `CacheCapability`：

| 端点 | 能力 | 行为 |
|---|---|---|
| `AnthropicCompatibleClient` | `ExplicitBreakpoints(Short)` | 发 `cache_control`：system + 最后一条消息（滚动断点，官方推荐模式，覆盖完整前缀） |
| `OpenAiCompatibleClient` / SenseNova | `AutomaticPrefix` | **不发任何 wire 参数**，靠稳定前缀触发自动缓存 |
| `CliAgentClient` / 其它 | `None` | 不请求缓存 |
| 一次性分类 / 路由 / handoff 调用 | `None`（刻意） | prompt 每轮都变，写缓存永远读不回，只付 1.25x 写入费 |

- 多轮执行器（`llm_loop` / `LoopEngine`）只问 `provider.cache_capability().retention()`，不判断协议，符合 AGENTS.md §3 边界规则 3；`LoopEngine` 的 turn hook 可能热切换 provider，按**当轮生效的** provider 取能力。
- `ChatRequest.cache_scope` 继续承载 lineage（审计/未来兼容实现使用）；Anthropic 明确忽略它（前缀即 scope，`anthropic.rs:92` 注释成立）。
- **修正 K5**：`openai.rs` 不再向 `/chat/completions` 发送 `prompt_cache_key`（该字段属于 OpenAI Responses API）。若将来有 compat 端点声明支持，按端点能力标志重新引入，不默认发送。
- 「冻结前缀末尾」的第三个显式断点留待 P1 与代际压缩一起引入：滚动断点已覆盖完整前缀，再增加一个对命中率无实质提升，反而增加 `ChatRequest` 字段与全量构造点改动。

### 4. Lineage 与代际压缩（P1 已实现）

- 会话创建时 `sessions.cache_scope = session_id`（lineage root），由 `facade` 读出注入 `LoopConfig.cache_scope`，steward 侧在 `handle_message` 读出注入 `ChatRequest`。
- 触发口径为 Codex `BodyAfterPrefix`：`active = prompt - cache_read`（Anthropic 侧为 `input + cache_write`），用 `TokenMeter` 的 provider 真实用量优先、`chars/4` 回退；有效预算 `(W - max_output) × 75%`（小窗口水位），另有递归守卫（`QuerySource::Compact/SessionMemory` 不再嵌套）、连续失败 3 次熔断、`snip_freed` 扣除。
- 压缩走成本阶梯 `L1 → L3`：L1 只把 `reproducible` 工具结果换成语义占位符（零摘要）；仍超预算才用九段式/handoff 结构化摘要替换**连续中段**，保留头部 `protect_head` 个完整 API 轮与 `tail_ratio` 尾部。
- **零额外 LLM**：摘要由本地渲染（用户原话逐条、文件路径、错误行、待办、下一步、transcript 指针、provenance），PTL 重试是本地按 API turn 丢最老组，不做第二次 provider 往返。`render_llm_prompt` 保留「一次 LLM 精化」接口但默认不调用。
- 四道质量门 `commit_compaction`：真省 token（`new < old×0.9`） / 配对与角色交替（在 `repair_message_sequence` 之后检查） / 不可再生实体召回 ≥ 0.95 / 原子提交（返回经校验的 surface，调用方直接采用并推进 generation）。
- 提交成功后：写 `steward.compaction` 事件（`phase: committed`，含 generation、shadowed 区间、freed_tokens、dropped_groups、l1_only），`sessions.cache_scope` 轮换为 `"{session_id}:g{N}"`，本 run 内后续请求用新 scope；拒绝则写 `phase: rejected` 并计入熔断。


### 5. 度量

```
Anthropic:        hit = cache_read / (prompt_tokens + cache_read + cache_write)   [input_tokens 不含 cache 流量]
OpenAI 兼容:      hit = cache_read / prompt_tokens                                  [prompt_tokens 已含 cached 部分]
```

- 用 `cache_write_tokens` 字段是否为 null 判别协议（Anthropic 恒有该字段，OpenAI 兼容侧为 `None`），避免在聚合层按 vendor 字符串判断；
- 每次 LLM 完成把 `Usage` 的 `prompt/completion/cache_read/cache_write` 落 `steward.llm_usage` 事件；
- `context_usage` 聚合最近 500 条，产出 `cache_hit_ratio`（无事件时为 `None`，UI 显示「暂无数据」而非伪造 0%）、`cache_read_tokens`、`cache_write_tokens`、`cache_sampled_calls`；
- `ContextUsageDto` / `StewardContextUsageDto` 增字段，按契约先行规则同批重生成 bindings + 更新前端指示条与 test-double。

### 6. 多 Agent 与记忆分层（P2 已实现）

**Handoff 信封**（`orchestrator/delegation.rs`）：`HandoffEnvelope` 带 objective / constraints / decisions / artifacts / open_questions / provenance / return_format / cache_scope；`render(budget)` 生成受预算约束的子任务前缀。`DistilledResult` 承载 findings / evidence / decisions / open_questions / artifacts，`distill(raw, format)` 优先结构化 JSON、否则按段落转 findings，`clamp` 强制 ≤ `max_tokens`（默认 1500）。父 Agent 只看到结论与指针，完整轨迹留给审计。

**子 Agent 独立 lineage**：`HandoffEnvelope::child_lineage(run, child) = "{run}:g0:{child}"`；`DelegationBroker::start` 在信封未指定 scope 时自动填入 `{run}:g0:{task_id}`，fan-out 兄弟不会共享缓存 bucket。team/dev_team 的子任务另由独立 session 提供天然隔离。

**跨轮工具重放**：`steward_timeline`（`steward/kernel.rs`）把 `steward.tool_call` / `steward.tool_result` 按 seq 重放成 `assistant(tool_calls)` + tool 消息，`steward_history` 改用它；UI 的 `list_session_messages` 保持纯文本。这消除了「上一轮有工具调用 → 跨轮前缀在工具结果处分叉」的缓存断点。同一 API 轮的多个 call 在落盘时与 result 交错，重放时聚合成一个 assistant 批 + 其全部 results。

**记忆分层 + 双时态**（migration 0051）：`memory_entries` 增 `layer`（working / episodic / semantic，默认 episodic）、`valid_from`、`valid_to`；`MemoryEntry` 带 serde default 保持兼容。`remember` 把 user_profile 事实提升为 semantic，其余为 episodic；recall / list / search / user_profile 只返回 `valid_to IS NULL`，并按 semantic > episodic > working 排序；`invalidate(id, at)` 写 `valid_to` 不删行，`MemoryService::invalidate` 暴露软失效。**写路径的 LLM ADD/UPDATE/DELETE 决策留 P3**（研究 §6.4），本批只做「可解释的分层与失效」，不引入额外的写入模型调用。

### 7. P3：真实落盘 + 写入决策 + 可选精化（已实现）

**ArtifactStore**（`steward/artifact_store.rs`）：超大工具结果（> 8,000 字符）写入 `<db_dir>/.nuomi/artifacts/<session>/<id>.txt`，上下文中替换为 `[artifact <id>] … read_artifact('<id>', offset, limit)`。落盘在**写入时一次性决定**（符合不变量 1），I/O 失败回退内联正文（不丢结果）。id 只保留 `[A-Za-z0-9_-]`，写入前再校验路径不越出 root。`read_artifact` 是新的只读 steward 工具（标记 reproducible），分片返回 `content/total_chars/has_more/next_offset`。

**记忆写入决策**（`plugins/memory_decide.rs`）：`extract_facts` 本地抽取 1–3 条陈述句（丢弃问句与碎片）；只有**已召回相似候选**时才调用一次 provider 判定 `ADD / UPDATE / DELETE / NOOP`；无候选、无 provider、超时、不可解析、未知 target 全部降级为 `ADD`。`apply` 中 `UPDATE`/`DELETE` 走 `invalidate` 软失效（双时态），绝不硬删。接线点在 `facade` 的自动记忆写入（`tokio::spawn`，不阻塞回复）。

**摘要精化**（`compact::refine_summary`）：默认关闭（`app_settings` 键 `steward.compaction.llm_refine`）。开启且 provider 为原生端点时，用本地摘要作草稿请求一次精化；失败或空回复保留本地摘要；精化结果必须**再过一遍四道质量门**才替换。CLI 端点不参与（`complete` 会起进程）。

### 8. P4：容量治理（已实现）

**Artifact 自动 GC**：`ArtifactStore::gc(max_age_ms)` 按文件 mtime 删除过期 `.txt` 并清理空 session 目录；`facade::boot` 后台跑一次 30 天 GC（不阻塞启动）。`clear_messages` 清空历史后调用 `clear_session`——artifact handle 指向的历史已不可解析，必须一并删除。

**记忆保留改为软失效**：`remember` 的 retention 逻辑从 `DELETE` 改为 `retire_before`（写 `valid_to`），保留双时态历史；超过「retention 窗口 + 30 天宽限」的已失效行才由 `purge_invalidated_before` 硬清理（有界存储）。`enforce_retention` 返回 `(retired, purged)`。

**精确去重整合**：`dedup_active` 对 `(content, role, kind)` 相同的有效行只保留最新（最大 rowid），其余 `invalidate`；`MemoryService::consolidate` 暴露。语义合并仍交给写路径的 LLM 决策，后台只做完全相同的保守去重。

## 落地路线

| 优先级 | 内容 | 本次交付 |
|---|---|---|
| **P0-A** | 能力门控打开缓存、lineage 初始化与注入、K5 修正 | ✅ |
| **P0-B** | `prune_view_frozen(messages, frozen_len, budget)`：冻结段原样、裁剪只作用 tail、摘要置于冻结段之后；`llm_loop` 改维护 `sent`(上次实际发送字节) + `pending`(本轮新增)；快照 note 移出 system | ✅ |
| **P0-C** | usage 事件 + `cache_hit_ratio` + DTO/bindings/前端 | ✅ |
| **P1** | `TokenMeter`（provider usage 优先 / chars/4 回退）+ `should_compact`（BodyAfterPrefix、输出预留、递归守卫、熔断、snip_freed）；`ToolDef.reproducible` 可遗忘白名单；结构化九段式/handoff 摘要 + 迭代 + 本地 PTL；`commit_compaction` 四道质量门；`compact_surface` 成本阶梯（L1 占位符 → L3 摘要 → L4 头尾保留）；代际提交 + lineage 轮换 + `steward.compaction` 事件 | ✅ |
| **P2** | HandoffEnvelope + distill（≤1.5K）、子 Agent 独立 lineage `{run}:g0:{child}`、steward 跨轮重放 tool_call/tool_result、记忆分层（working/episodic/semantic）+ 双时态（migration 0051 + `invalidate`） | ✅ |
| **P3** | 真实 ArtifactStore（落盘 + `read_artifact` JIT）+ 记忆写入 LLM 决策（候选存在才调用、失败降级 ADD）+ 可选摘要精化（开关默认关、精化后重过质量门） | ✅ |
| **P4** | 容量治理：artifact 30 天 GC + 清空历史删 artifacts；记忆 retention 改软失效 + 宽限后 purge；精确内容去重整合 | ✅ |

**P0-A 与 P0-B 必须同批**：只开缓存而不停止前缀重写，命中率会在超预算瞬间跌回 0。

## 验收

1. `FakeLlm` 属性测试：连续两次请求的前缀字节完全一致，已发送消息的 `content` 不变。
2. 缓存打点测试：Anthropic `build_body` 在 `Short` 下产生 `cache_control`、`Long` 下带 `ttl: 1h`，`None` 下保持旧字节形状；OpenAI `build_body` 默认不含 `prompt_cache_key`。
3. usage 事件落库且 `get_context_usage` 能算出非零 `cache_hit_ratio`。
4. 门禁：`cargo fmt --all`、`cargo clippy --all-targets -- -D warnings`、按模块过滤的 `cargo test -p nuomi-core --lib`（遵守已知全量并行卡死问题）、`pnpm typecheck && pnpm lint`、相关 `pnpm test`。

## 风险与遗留

- 代际切换必然有一次全量缓存重建：接受一次、换后续稳定，不算缺陷。
- Anthropic 默认 5 分钟 TTL 与桌面交互节奏需实测，`Long`(1h, 2× 写入费) 不默认启用。
- ~~steward 的 `steward_history` 只重放 user/assistant 文本~~ → P2 已由 `steward_timeline` 补齐工具轮重放。
- P3 已把三项遗留落实：真实 artifact 落盘（`read_artifact` JIT）、记忆写入的 LLM 决策（候选存在才调用，失败一律降级 ADD）、可选的摘要精化（默认关闭，精化后再过四道门）。
- 剩余可选增强（不阻塞）：记忆的**向量检索**需要新增 embedding 模型配置（domain + IPC + Settings UI）、`LlmProvider::embed` 能力与向量存储，属于独立功能，需单独 ADR 与用户确认（会引入外部 embedding API 成本）；写决策的离线批量语义合并同理。
- 记忆写决策引入了一次 LLM 调用（仅当召回相似候选时）；若成本敏感，可在 `MemoryService` 调用点前置判断或改为后台批处理。
- `HandoffEnvelope.cache_scope` 已随信封传递；真正把它注入 `ChatRequest` 的仍是 executor / session 层——team/dev_team 走独立 session，天然隔离。
- 不以「压缩率」为 KPI；看 `cache_hit_ratio`、`success/token`、`compaction survival`。
- 不删 `events` 表原文（可审计/回放）。

## 备选方案与否决理由

| 备选 | 否决理由 |
|---|---|
| 先把窗口调大 / 引入更大 context 模型 | 研究 §0 已证伪：Context Rot 与窗口大小无关，且更贵 |
| 每轮用 LLM 生成摘要再拼接 | 每轮改写前缀，缓存恒失效；成本转嫁到 summary 调用 |
| 全局共享一个 `prompt_cache_key` | 并行会话/子 Agent 互踩 bucket；且 K5 协议不匹配 |
| 只开 `cache_retention` 不改 `prune_view` | 超预算瞬间命中率归零，收益被吃掉 |
