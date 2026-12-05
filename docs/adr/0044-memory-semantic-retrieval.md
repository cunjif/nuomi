# ADR 0044: 记忆语义检索（混合检索：FTS5 + 向量，RRF 融合）

- **状态**: Accepted；P0–P3 已实现（2026-12-05）
- **日期**: 2026-12-05
- **决策者**: user + core-engineer
- **依赖**: ADR-0019（Role/Agent 记忆绑定）、ADR-0043（缓存优先的上下文管理，§2 前缀布局 + §3 能力门控范式）、migration 0005（`memory_fts` trigram）、migration 0051（layer + 双时态）
- **不变更选型**: 不引入外部向量库、不引入 sqlite-vec 扩展、不改技术栈；向量就存在现有 SQLite 里。

## 背景

`RetrievalStrategy` 有三个值，实现只有两条路：

| # | 事实 | 证据 |
|---|---|---|
| K1 | `Semantic` 与 `Hybrid` 是**同一个实现**：都走 FTS5 trigram 关键词匹配。UI 下拉框因此提供了两个并不存在的选项 | `domain/entities.rs:1110`、`plugins/memory.rs:156`、`store/repos/memory.rs:80`、`EvolutionSettingsPanel.tsx:211` |
| K2 | 记忆入库没有向量、没有 embedding 通道：`memory_entries` 只有文本列；`LlmProvider` 只有 `complete`/`stream`，没有 `embed` | `providers/client.rs:11`、`migrations/0005_memory_fts.sql` |
| K3 | 关键词通道丢弃 <3 字符的 token（trigram 索引不到），中文两字词（"偏好"、"部署"）直接落到 LIKE 全表扫 | `store/repos/memory.rs:146`、`:129` |
| K4 | 语义鸿沟是真实存在的：记忆"用户偏好 pnpm workspace"对查询"包管理器怎么装依赖"零命中——没有共同 token，FTS 连 rank 都产生不了 | `build_fts_query` 的 token 过滤逻辑 |
| K5 | 规模尚小：单库记忆在数千行量级，线性扫描成本可接受，ANN 索引换不来收益 | 本轮 P4 的容量治理（`memory.rs` retire/purge/dedup）测量 |
| K6 | ADR-0043 的冻结前缀不变量禁止把"按查询变化"的内容写进 system 头部；检索结果只能落易变尾部，且同一查询必须产生同一字节序列 | ADR-0043 §1 不变量 1、§2 视图布局 |

结论：`Hybrid` 现在是一个**承诺了没兑现的名字**。要么把它做成真的，要么把它删掉。本 ADR 选择前者，并顺手把 `Semantic` 的语义补齐。

## 决策

### 1. 通道定义与策略映射

| 通道 | 实现 | 强项 |
|---|---|---|
| `like` | `search()`，单 token 子串 | 兜底，零依赖 |
| `fts` | `memory_fts` MATCH（trigram） | 专有名词、版本号、路径、标识符 |
| `vector` | embedding 余弦（归一化后点积） | 同义改写、跨语言、语义相近表述 |

| 策略 | 通道组合 | 无可用向量时 |
|---|---|---|
| `Keyword` | `like` | — |
| `Semantic` | `vector` | 降级 `fts` → `like` |
| `Hybrid` | `fts` + `vector`，RRF 融合 | 降级 `fts` → `like` |

降级是**按调用**发生的，不是全局开关：某次查询端点超时，只让这次走 FTS，下一次仍然尝试向量。

### 2. 向量存储（migration 0052，只增不改）

```sql
CREATE TABLE memory_embeddings (
    memory_id    TEXT NOT NULL,
    model_id     TEXT NOT NULL,
    dim          INTEGER NOT NULL,
    vec          BLOB NOT NULL,      -- f32 小端、已 L2 归一化
    content_hash TEXT NOT NULL,      -- sha256(content) 前 16 字节 hex
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (memory_id, model_id)
);
CREATE INDEX idx_memory_embeddings_model ON memory_embeddings(model_id);
```

- **存归一化向量**：余弦退化为点积，查询时只归一化 query，省掉每行一次开方。
- **主键含 model_id**：不同模型/维度产生不可比的向量，物理隔离；切换模型不需要清表，旧向量不会被新查询误用。
- **content_hash 判失效**：记忆内容被编辑后旧向量不应继续代表它；读路径比对 hash，不一致视为无向量。不挂 UPDATE 触发器——写路径已经知道自己在写什么，触发器只会让 `memory_fts` 与向量表出现两条不一致的同步链。
- **不引入 sqlite-vec**：它要求分发各平台原生扩展（Windows DLL / macOS dylib 的签名与打包、Tauri bundle 里的相对路径），换来的加速在当前 5k 行量级不可感知。全表扫描 5k × 1024 维 ≈ 5M 次乘加，毫秒级。
- **规模阈值**：活跃行 > 50k 或 recall P95 > 60ms 时再评估 ANN（见"风险与遗留"）。
- **生命周期联动**：软失效（`valid_to`）保留向量，历史仍可回查；`purge_invalidated_before` 硬删行时在**同一事务**内删除对应 `memory_embeddings`，否则 GC 之后向量表会变成孤儿表。

### 3. Embedding 端口（不让上层感知 vendor）

```rust
pub trait EmbeddingProvider: Send + Sync {
    fn model_id(&self) -> &str;
    fn dim(&self) -> Option<usize>;
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ProviderError>;
}
```

- 唯一实现 `OpenAiEmbeddingsClient`：`POST {base_url}/embeddings`，请求 `{"model": ..., "input": [...]}`，响应按 `data[].index` 还原顺序（端点不保证返回顺序）。超时 2s——检索是**前台**路径，不能等。
- **为什么不复用 `LlmProvider`**：`complete` 的语义是对话补全（system/tools/stream/usage/token 账本），embedding 是批量文本→定长向量，载荷、错误语义、计费维度全不同。塞进同一 trait 会让 `CliAgentClient`、fake、以及未来每个 provider 都背一个必须写 `unimplemented!()` 的方法——这正是 ADR-0043 §3 用默认实现避免的模式，这里直接分 trait 更干净。
- `Capability::Embedding` 进入 `Capability::ALL`（4 → 5），`ModelEntry.capabilities` 可标注；但**能力标注不等于授权**（见 §8 隐私）。
- `MemoryPolicy` 只引用 `provider_id` + `model`，不内联 base URL 与密钥：密钥仍走 OS keyring，按 provider_id 解析，符合 AGENTS.md §7.4。

### 4. 配置面（`MemoryPolicy`）

新增字段，全部 `serde(default)`，默认关闭：

| 字段 | 默认 | 含义 |
|---|---|---|
| `embedding_provider_id: Option<String>` | `None` | 取哪个 ProviderConfig 的端点 |
| `embedding_model: Option<String>` | `None` | 模型 ID，任一 OpenAI 兼容 embedding 模型 |
| `embedding_top_k: u32` | `40` | 每个通道的候选数 |
| `hybrid_rrf_k: u32` | `60` | RRF 平滑常数 |
| `min_similarity: f32` | `0.25` | 语义通道的最低余弦 |

- 默认全关 ⇒ 检索路径与今天**字节一致**，用快照测试守住（见"验收" #4）。
- Settings UI：`retrieval` 下拉下新增"embedding 端点 / 模型"两项，仅在 `retrieval != keyword` 时显示，并附一句隐私提示。
- 契约先行：`MemoryPolicy` 是 IPC DTO 的一部分，改 Rust 类型必须在同一提交里 `pnpm contracts:gen` 并更新消费端（AGENTS.md §7.1）。

### 5. 写入路径（索引生命周期）

- `remember` 落库成功后，把 `(memory_id, content)` 投进后台队列（有界 64，满了丢弃并计数），**不阻塞写入、不影响返回值**。
- 批大小 16：同批一次请求，摊薄往返。
- 幂等：`content_hash` 已存在且 `model_id` 相同的活跃行直接跳过——同一句重复写入不重复付费。
- 失败：重试 2 次（200ms / 800ms 退避），最终失败写 `memory.embedding(ok=false)` 事件后放弃。**没有 pending 状态机**：缺向量的行自动只参与 FTS 通道，下次同内容写入会自然重试；用状态机只会换来一张需要 GC 的队列表。
- 模型切换：不自动重建。CLI 提供 `nuomi memory reindex --model <id>` 显式批量补齐（默认不跑，因为会产生真实 API 成本）。
- 维度校验：端点返回维度 ≠ 该 model_id 首次记录的 dim ⇒ 视为配置错误，熔断该 model_id 并写一次 error 事件，**不重试**（重试只会把配置错误变成账单）。

### 6. 查询路径与融合

```
query ──┬─→ fts top_k ─────────────┐
        └─→ embed(query) → 向量通道 ├─→ RRF 融合 → 过滤 → 排序 → limit
```

- **RRF**：`score(d) = Σ_c 1 / (k + rank_c(d))`，`k = 60`。单通道最高 ≈ 1/61 = 0.0164，双通道同时命中 ≈ 0.0328——"两路都认为是它"天然排第一。
- **为什么不是加权和**：余弦（0–1，分布随模型变）与 FTS rank（b32 量级，越小越好）量纲不可比，加权和必须调 α 且换模型就要重调。RRF 只依赖**名次**，换模型不用改参数，这是工程上的决定性优势。
- **语义通道设 `min_similarity`**：只在单通道命中时生效，避免低相似噪声独占结果；FTS 通道不受此限（精确 token 命中本身就是强证据）。
- **确定性排序**：`score desc → created_at desc → id asc`。同一查询、同一库，必然同一序列（ADR-0043 K6）。
- **过滤与现状一致**：`valid_to IS NULL`，`role_id = ? OR role_id IS NULL`。
- **layer 只做次级键**：`semantic > episodic > working` 参与 RRF 之后的排序，不参与分数——否则又是量纲混合。
- **注入位置**：检索结果只进易变尾部（ADR-0043 §2）。本 ADR 明确：任何把记忆写进 system 冻结段的改动都属于推翻 ADR-0043 不变量，必须走"代际轮换"（换 generation 时重建前缀），不能每轮重排。

### 7. 降级与熔断矩阵

| 条件 | 行为 |
|---|---|
| 未配置 / `retrieval = keyword` | 现有路径，零改动 |
| 端点不可达 / 超时 / 5xx | 本次只用 FTS；连续 3 次失败熔断 5 分钟（进程内，按 provider_id），熔断期内直接跳过 embedding 调用 |
| 维度不符 / 响应缺 `index` | 停用该 model_id，写 error 事件，转 FTS（不重试） |
| 命中行无向量（历史行 / 写入失败） | 该行只参与 FTS 通道；不参与语义通道，不按"最后一名"惩罚 |
| 查询为空（`keyword = None`） | 不调 embedding，走现有 `list`/`search` |
| 队列满（写入侧） | 丢弃并计数（`memory.embedding(skipped=true)`），不反压前台写入 |

### 8. 成本与隐私边界

- **成本结构**：每写 1 次（批量摊薄）+ 每查 1 次。不引入 LLM rerank、不做每轮重排——延续 ADR-0043 "摘要默认零 LLM"的成本纪律。
- **量级估算**：按典型端点 $0.02 / 1M tokens，中文记忆约 40 字 ≈ 40 tokens；1 万次写入 ≈ $0.008。钱不是约束，**隐私才是**。
- **隐私**：记忆可能含个人信息，开启即外发。因此 (a) 默认关闭；(b) Settings 明示端点与后果；(c) provider 标了 `Embedding` 能力**不等于**授权使用，必须显式选端点才生效；(d) 本地端点（Ollama / llama.cpp 的 OpenAI 兼容层）走同一实现，可完全不出网。

### 9. 可观测与门禁

- 事件：`memory.embedding`（`count` / `dim` / `latency_ms` / `ok` / `model_id` / `skipped`）、`memory.recall`（`channel` / `hits` / `fallback_reason`）。
- 聚合：向量覆盖率 = 有向量的活跃行 / 活跃行，Settings 面板显示一行（低于 100% 时提示可 reindex）。
- 回归门禁：无配置时 recall 的 SQL 与排序逐字节等于现状（快照测试）。

## 落地路线

| 阶段 | 内容 | 门禁 |
|---|---|---|
| **P0** 存储与端口 | migration 0052；`EmbeddingProvider` + `OpenAiEmbeddingsClient`；`Capability::Embedding`；`MemoryPolicy` 五字段 + DTO/bindings | 现有测试全绿；无配置路径零 diff |
| **P1** 写入索引 | 后台队列（批量 / 重试 / 幂等 / 队列满丢弃）；purge 联动删向量 | fake embedding provider 单测：维度、幂等、失败降级、并发写 |
| **P2** 混合检索 | vector 通道 + RRF + 确定性排序 + 降级矩阵 + 事件 | 30 条标注查询集：hybrid hit@5 ≥ fts；中文两字查询不退化 |
| **P3** 运维面 | `nuomi memory reindex`；覆盖率聚合 + Settings 展示；embedding 熔断 | CLI 端到端：reindex 后覆盖率上升，成本计数正确 |

## 验收

| # | 指标 | 阈值 |
|---|---|---|
| 1 | hybrid hit@5（30 条人工标注查询） | ≥ fts + 10pp，或 ≥ 0.8（取先到） |
| 2 | 中文两字查询（"偏好"/"部署"）命中率 | ≥ 0.8（现状近似 0） |
| 3 | recall P95（本地库 5k 行） | ≤ 60ms（embedding 端点 2s 超时不算入 P95，单独计） |
| 4 | 未配置 embedding 时 recall 输出 | 与现状逐条相同（快照） |
| 5 | 端点故障注入 | recall 成功率 100%（全部降级到 FTS），无 panic、无阻塞 |
| 6 | 同内容重复写入 10 次 | embedding 调用 0 次 |
| 7 | 存储增量 | 5k 行 × 1024 维 ≈ 20MB（f32），记入容量说明 |

## 风险与遗留

- **维度/模型漂移**：跨模型向量不可比，靠主键隔离 + 显式 reindex；不做"自动混检"。
- **BLOB 体积**：1024 维 × 4B ≈ 4KB/行；50k 行 ≈ 200MB，接近单库舒适区，正是 ANN 评估阈值。
- **查询语言偏差**：中英混写时不同端点差异大。若 hit@5 不达阈值，默认值回退 `keyword`，ADR 标记 Rejected-by-measurement（可回退）。
- **sqlite-vec / ANN**：留待规模触发，不在本期。
- **与 ADR-0043 的交叉**：若未来 steward 要把记忆注入 system，必须走代际重建，不能每轮重排；这是两个 ADR 之间最容易踩的一脚。
- **重排（rerank）**：LLM rerank 与 query rewriting 会引入每查一次 LLM 调用，与 ADR-0043 成本纪律冲突；留作 P4 之后的可选开关，需单独 ADR。

## 实现备注（2026-12-05）

| 项 | 落地形态 | 与本文的差异 |
|---|---|---|
| 观测事件 | 内核 `EventBus` 发布 `memory.embedding` / `memory.recall` | 记忆服务没有会话归属，事件不写 session 事件日志，只进总线 |
| 索引队列 | 有界 64、批 16、重试 2 次、按 model 分组 | 与 §5 一致；队列满时丢弃并计数 |
| `reindex` | 显式前台批处理，`--limit` 默认 500 | 不复用后台队列，避免长任务与重启丢失 |
| 熔断 | 端点故障按 model 连续 3 次 → 5 分钟；维度不符 → 该 model 停用到进程重启 | 键都取 `model_id`，换模型即换健康状态 |
| 设置面板 | 仅暴露 provider id + model；top_k / rrf_k / min_similarity 用默认值 | 阈值不进 UI，保持 ADR 的"默认关闭"语义 |
| 顺带修复 | 面板此前从不落库（retention/retrieval 也是本地态）；现由显式 Save 调 `set_evolution_settings` | 不修则本 ADR 的配置永远无法生效 |

## 备选方案与否决理由

| 方案 | 否决理由 |
|---|---|
| **sqlite-vec 扩展** | 需要分发各平台原生扩展并写进 Tauri bundle，签名/加载/path 问题多于收益；当前规模线性扫描毫秒级 |
| **外部向量库（Qdrant / Weaviate / Milvus）** | 多一个常驻服务进程，桌面壳不可接受；也破坏"单 SQLite 库即完整状态"的部署形态 |
| **纯语义（丢弃 FTS）** | 专有名词、版本号、路径是 FTS 的强项；无向量的历史行会直接不可检索，失去兜底 |
| **加权和融合（α·cos + (1-α)·norm(rank)）** | 量纲与分布不可比，需调参且换模型重调；RRF 无参数（仅 k），工程更稳 |
| **写入时同步 embed（阻塞 `remember`）** | 把外部网络延迟搬进用户可见的写路径；失败还会让"记一条记忆"变成可能失败的操作 |
| **为缺向量行建 pending 状态机** | 需要额外的表、GC 与重试调度；"缺向量就只走 FTS"已经给出正确的降级语义，状态机只是复杂度 |
