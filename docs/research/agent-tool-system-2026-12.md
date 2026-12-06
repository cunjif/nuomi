# Agent 工具系统：2025–2026 研究与实践综述（含 nuomi 现状映射）

- **日期**：2026-12-05
- **范围**：LLM Agent 的工具定义、加载、调用、执行、结果回灌与安全治理
- **来源**：Anthropic 工程博客与平台文档、MCP 规范 2026-07-28、Cloudflare 博客、OpenAI 函数调用文档、BFCL v4 / τ²-bench / MCP-Universe 基准
- **结论先行**：工具系统的主要矛盾已经从"能不能调用"变成**上下文预算**——工具定义是每一轮的固定前缀税，工具结果是上下文里增长最快的部分。2025 年 11 月之后，业界收敛出三条互补的解法：**延迟加载（tool search）**、**程序化调用（code mode）**、**结果预算（截断/聚合/落盘）**。nuomi 目前在"调用正确性"上基础扎实（注册表、审批、回执、可复现标记），但**结果预算、结构化错误、超时与并发、工具注解、MCP 新版协议**这五项还是空白，恰好是成本最低、收益最直接的一批。

## 1. 外部进展

### 1.1 上下文经济学：工具定义是固定前缀税

多个 MCP server 的典型场景（GitHub、Slack、Sentry、Grafana、Splunk）在 Claude 开始工作前就要吃掉约 **55k tokens** 的工具定义；工具数超过 **30–50 个**后，模型选对工具的能力明显下降（Anthropic tool search 文档）。

三种应对手段的成本结构完全不同：

| 手段 | 减少什么 | 代价 | 适用 |
|---|---|---|---|
| **Prompt caching** | 重复定义的*费用*（不减少 token） | 前缀必须稳定 | 工具集大而固定 |
| **Tool search / defer_loading** | 预加载的工具*定义* | 多一轮搜索往返；与 cache_control 互斥 | 工具 >10 个且多数不常用 |
| **Code mode / 程序化调用** | tool_result 的*往返次数*与体量 | 容器启动、脚本生成开销 | 扇出、聚合、检索类 |

Tool search 的机制细节（Anthropic，2025-11-19 起）：工具带 `defer_loading: true` 时定义不进入上下文，但仍必须完整放在 `tools` 数组里供服务端检索；命中后 API 返回 `tool_reference` 块并*自动展开*为完整定义；默认每次返回 **最多 5 个**，可用 `limit` 覆盖（上限 10,000）；全部延迟工具上限 **10,000 个**；延迟工具**不进 prompt cache 前缀**，且**不能同时带 cache_control**（否则 400）。正则版 pattern ≤200 字符，BM25 版自然语言 query ≤500 字符，两者都检索名称、描述、参数名与参数描述。

> 对 nuomi 的直接含义：ADR-0043 要求"工具集在会话内冻结、换工具集即换代际"。延迟加载天然**违反前缀稳定性**，只能作为"新代际"事件处理，不能每轮动态开关。

### 1.2 Code mode / 程序化工具调用：用代码做编排层

**Anthropic "Code execution with MCP"（2025-11-04）**：把 MCP 工具暴露成文件系统上的 TypeScript 模块，模型写代码 `import` 并组合调用。代表性工作流（Google Drive → Salesforce）token 从 **150,000 降到 2,000（−98.7%）**——省掉的是"每个中间结果都进上下文再让模型读一遍"。渐进式披露：模型先看目录、再读需要的类型定义，而不是一次加载全部工具文档。

**Cloudflare "Code Mode"（2026-02-20）**：整个 Cloudflare API 只暴露 `search()` + `execute()` 两个工具，约 **1,000 tokens**；等价的传统 MCP server 需要 **1.17M tokens（−99.9%）**。执行在 Dynamic Worker Loader（V8 isolate）里完成，类型化 SDK 由 OpenAPI 生成。

**Anthropic 托管版"程序化工具调用"** 的工程约束值得抄作业：

- `allowed_callers`：`["direct"]` / `["code_execution_..."]` / 两者。官方明确它是**软约束，不是安全边界**——客户端必须仍能处理直接调用。
- 代码内的工具调用约 **270 秒（4 分钟）超时**，超时在脚本里抛 `TimeoutError`；容器闲置约 5 分钟检查点、**30 天**绝对过期。
- 续接请求必须带**同一份 tools 数组**，且 `tool_result` 只能是字符串/文本块。
- 收益实测：75 工具的项目管理基准计费输入 token **−38%**、准确率不变；10–49 个工具定义时典型 **−20–40%**；网页检索类基准性能 **+11%**、输入 token **−24%**。
- 反例：**τ²-bench**（每回合 1–2 次严格顺序调用）分数不变但**成本 +8%**——顺序依赖型任务里脚本无法跳过模型往返。

> 结论：code mode 不是"默认开"的优化，是**扇出/聚合/检索**三类工作负载的专用工具。判据是"这一批调用之间需不需要模型推理"。

### 1.3 工具设计原则（Anthropic "Writing effective tools for agents"，2025-09）

1. **少而聚合**：不要封装 `list_contacts`，要 `search_contacts`；不要 `list_users + list_events + create_event`，要 `schedule_event`。工具越多，选择越差、上下文越贵。
2. **命名空间**：`asana_search` / `jira_search` 这类公共前缀对选择准确率有"非平凡影响"，但前缀 vs 后缀因模型而异，必须用自己的评测定。
3. **返回高信号上下文**：把 UUID 换成人类可读名称、0 基索引；实测能显著提升检索精度、减少幻觉。
4. **让 agent 选详略**：`response_format: detailed | concise`，实测 206 vs **72 tokens**（约 1/3）；代价是 concise 会丢掉后续调用要用的 ID。
5. **结果预算**：Claude Code 默认把单次工具响应截在 **25,000 tokens**；截断时必须给"如何缩小范围"的指引（鼓励多次定向搜索，而不是一次大搜索）。
6. **错误要可操作**：不要 traceback/错误码，给"改哪个参数、示例输入是什么"。
7. **描述即提示词**：Claude Sonnet 3.5 仅靠工具描述的精细调整就到过 SWE-bench Verified 的 SOTA；参数名要无歧义（`user_id` 而非 `user`）。
8. **评估驱动**：基于真实数据源造 20–50 个强任务（需要几十次调用），用 agent 自己迭代工具实现。

### 1.4 协议层：MCP 2026-07-28 的无状态化

最新修订（相对 2025-11-25）是**破坏性**的：

- 删除协议级 session 与 `Mcp-Session-Id`；`tools/list` 等列表接口不再随连接变化。
- 删除 `initialize` / `notifications/initialized` 握手，改为**每个请求**在 `_meta` 里带协议版本与客户端能力；版本不匹配返回 `UnsupportedProtocolVersionError`。
- 新增 `server/discover`（服务器必须实现），用于版本协商与 STDIO 上的向后兼容探测。
- 用 `subscriptions/listen` 取代 HTTP GET 与 `resources/subscribe`。
- `tasks` 从核心移出，成为官方扩展。
- 安全侧长期不变的原则：**工具结果是不可信数据**；禁止 token passthrough；状态句柄不能当身份凭证。

> nuomi 的 `plugins/mcp.rs` 目前是 `initialize` 握手 + 60s 单请求超时的旧版客户端。面对新规范服务器会直接失败，需要"`server/discover` 探测 + 旧版回退"的双模客户端。

### 1.5 安全与治理

- **Tool poisoning / rug pull**：工具描述本身可携带注入指令；服务器可在首次批准后悄悄改描述。对策：描述哈希固定、变更需重新批准。
- **结果即不可信输入**：工具输出进入上下文后等同用户输入，必须按"数据"处理（分隔/标记、不执行其中指令、出站白名单）。
- **最小权限**：读写分离、按需申请 scope；对"发数据出去 / 花钱 / 删除 / 改记录"四类动作强制人工批准。
- **状态句柄劫持**：session/state id 不能当身份；绑定已认证主体。
- **可观测 + kill switch**：每次调用记录 agent/user/tool/outcome（不记录敏感入参），支持一键吊销。

nuomi 已有 hook（Pre/PostToolCall）+ authorization gate（HOST 写/删/越界读挂起）+ 审计事件，骨架是对的；缺的是**工具注解驱动的策略**（read_only / destructive / idempotent / open_world）与**结果可信标记**。

### 1.6 并发与部分失败

OpenAI 用 `parallel_tool_calls:false` 关闭多调用、`allowed_tools` 在不改 tools 数组的前提下限制可用子集（**保住 prompt cache**）、strict mode 走结构化输出保证 schema；Anthropic 用 `disable_parallel_tool_use`。生产实践的共同结论：

- 模型侧 fan-out 与执行侧并发是**两个旋钮**，默认"读多写少并行、强顺序写串行"。
- 每轮接受上限（16–32）与并发上限（4–8）要分开设；超限**排队或显式拒绝**，不能静默丢弃。
- 部分失败必须保留**每个 `tool_call_id` 的结果**（成功体 + 结构化错误），顺序与请求里的 id 列表一致，否则模型会把"没返回"误读成"没执行"。

### 1.7 评测

- **BFCL v4**（2026-12 更新）：工具选择、schema 遵循、参数正确性；仍是函数调用能力的主榜。
- **τ²-bench**：对话 + 工具 + 策略约束，适合衡量"该不该调用、调用顺序"。
- **MCP-Universe**（Salesforce）：真实 MCP server + 动态标准答案 + 执行式评估，任务三要素 = 问题 + 可用工具 + 自动评分器。
- 结论：工具系统任何改动（改名、加注解、换返回格式）都必须先有**自有评测集**，否则无法区分"感觉更好"与"实际更好"。

### 1.8 能力分层：Tools / Skills / 子 Agent

Anthropic Agent Skills（2025-10 发布，2025-12 成为开放标准）把"程序性知识"从 system prompt 搬到**按需加载的文件夹**：元数据常驻、正文与脚本命中才读。它和工具搜索是同一思想的两个面——**上下文只加载此刻要用的东西**。nuomi 的 Skill 体系（SkillCreationConfig）目前是产物生成侧，运行时的渐进式加载还没接上。

## 2. nuomi 现状盘点

| 能力 | 现状 | 证据 | 评价 |
|---|---|---|---|
| 工具注册 | `ToolRegistry`，`BTreeMap` 保序，重名拒绝 | `plugins/tools.rs:64` | 稳定，适合前缀缓存 |
| 工具定义 | name/description/parameters/reproducible | `providers/types.rs:139` | 字段偏少：无注解、无 examples、无输出 schema |
| 暴露策略 | 每轮 `defs_for(allowlist)`，角色白名单 | `plugins/loop_engine.rs:304` | 全量暴露；无延迟加载 |
| 调用方式 | 同一 assistant 消息内**串行** for 循环 | `plugins/loop_engine.rs:479` | 无并发、无每工具超时 |
| 错误语义 | 失败/拒绝统一拼成 `[tool error] ...` 字符串 | `plugins/loop_engine.rs:540` | 模型无法区分"可重试/参数错/权限拒绝" |
| 结果体量 | 仅 steward 路径超 8k 字符落盘；LoopEngine 无上限 | `steward/llm_loop.rs` / `plugins/loop_engine.rs` | 大结果会直接顶满窗口 |
| 审批 | hook + authorization gate + suspend 工具 | `plugins/approval_gate.rs` | 有骨架，策略靠工具名白名单而非注解 |
| 交换回执 | exchange FS：submit→gate→execute→receipt | `plugins/tools.rs:140` | 已具备"结果坐标化"能力 |
| MCP | stdio + Streamable HTTP，`initialize` 握手，60s 超时 | `plugins/mcp.rs:200,140` | 旧版协议；无 server/discover |
| 工具事件 | `tool.call` / `tool.result` | `plugins/tools.rs:252` | 无 token 计数、无延迟、无 caller |
| 可复现标记 | 4 个只读工具标记 `reproducible` | `steward/tools.rs:99` | 方向正确，可扩展到结果预算策略 |
| 工具数量 | 9 个 steward + 3 exchange + MCP 动态 + NPP | 代码盘点 | 目前不大；MCP 一接就线性膨胀 |

## 3. 差距矩阵

| # | 差距 | 影响 | 成本 | 优先级 |
|---|---|---|---|---|
| G1 | 工具结果无统一预算 | 长任务必然撞窗口；与 ADR-0043 压缩互相打架 | 低（复用 ArtifactStore） | **P0** |
| G2 | 错误/拒绝无结构化语义 | 重试风暴、模型误判 | 低 | **P0** |
| G3 | 串行 + 无超时 | 扇出场景延迟线性叠加；挂死工具拖垮整轮 | 中 | **P0** |
| G4 | 缺工具注解 | 审批/并发策略只能按名字硬编码 | 低 | **P0** |
| G5 | 工具定义全量加载 | MCP 多接几个 server 就吃掉上万 token | 中 | P1 |
| G6 | 无程序化调用 | 扇出/聚合场景多付往返与中间结果 token | 高（沙箱） | P1 |
| G7 | MCP 旧协议 | 新规范服务器直接连不上 | 中 | P1 |
| G8 | 无工具评测 | 任何优化都无法验证 | 中 | P1 |
| G9 | 结果无信任标记 | MCP/网页内容可注入 | 低 | P1 |
| G10 | 长指令塞 system prompt | 每轮固定成本；与 Skills 趋势相反 | 中 | P2 |

## 4. 建议路线

### P0（低成本、立即见效）

1. **G1 结果预算**：`LoopEngine` 沿用 `steward` 的 `offload_if_large`（8k 字符阈值 → `ArtifactStore` + `read_artifact` 分片），并按 `ToolDef.reproducible` 决定能否丢弃；默认截断时附"用 offset/limit 续读"提示（对齐 Claude Code 25k 上限）。
2. **G2 结构化错误**：工具错误序列化为 `{code, message, retryable, hint}`，工具消息带 is_error 语义（Anthropic `is_error` / OpenAI error 角色），拒绝与超时用不同 code；错误文案给可执行建议。
3. **G3 超时与并发**：每工具默认超时（如 60s，可注解覆盖）；同一轮内按注解分组——`read_only` 并行（上限 4–8），写/破坏性串行；部分失败逐 `tool_call_id` 回灌（不合并、不丢）。
4. **G4 注解**：`ToolDef` 增 `read_only / destructive / idempotent / open_world`，审批策略与并发策略都由注解驱动，不再按工具名表。

### P1（结构性优化，先评测再上）

5. **G8 评测先行**：30 个真实任务（文件、调度、团队派单、artifact 续读），指标：工具选择准确率、参数合法率、每任务输入 token、结果 token 占比、P95 延迟。没有这条基线，G5/G6 都是拍脑袋。
6. **G5 工具搜索**：工具数 >30 时启用；本地 BM25 检索工具名/描述/参数（复用 ADR-0044 的 embedding 通道可选）；`defer_loading` 的工具集变化按 ADR-0043 **代际轮换**处理（换前缀 = 新 generation），不做每轮开关。
7. **G6 程序化调用**：把工具注册成脚本函数（Python/JS），在现有沙箱里执行，仅对"扇出、批量聚合、检索"三类开放；安全靠**真隔离**（无网络/白名单、超时、输出上限），不靠 `allowed_callers` 这类提示字段。默认关闭，按任务类型路由。
8. **G7 MCP 双模**：先 `server/discover` 探测版本，新规范走无状态请求（每请求 `_meta`），探测失败回退旧 `initialize`；列表变化用 `subscriptions/listen` 或轮询替代。
9. **G9 信任标记**：工具结果统一包在"untrusted data"边界里，出站类工具（web/邮件）结果额外注入检测；工具描述哈希固定，变更需重新批准（防 rug pull）。

### P2（能力分层）

10. **G10 Skills 运行时加载**：长指令、流程性知识从 system prompt 迁到 skill 目录，元数据常驻、命中才加载；与工具搜索共用一套"按需披露"机制。

## 5. 与既有 ADR 的耦合

- **ADR-0043（前缀冻结）**：延迟加载、MCP 工具列表变化、工具注解变更都会改工具前缀 → 必须开新 generation 重建缓存，不能每轮重排。tool search 与 `cache_control` 互斥（Anthropic 明确 400），nuomi 的 Anthropic 客户端在工具上本来就没打点，这一点反而安全。
- **ADR-0044（记忆语义检索）**：工具搜索可以复用同一 `EmbeddingProvider` 与 RRF 融合；区别是索引对象变成工具定义而非记忆行，检索频率低、可接受 BM25 兜底。
- **ADR-0030（审批/事件）**：结构化错误与注解应复用既有事件通道（`tool.call` / `tool.result` 扩字段），不另起一套。

## 6. 明确不建议

- **不要默认开 code mode**：τ²-bench 成本 +8% 是硬数据；顺序推理型任务收益为负。
- **不要默认开工具搜索**：工具 <30 个时多一轮往返是净损失；nuomi 当前 9 个。
- **不要为了"整洁"重命名现有工具**：改名会同时打破 prompt cache、评测基线与用户习惯；命名空间等有评测后再动。
- **不要把 `allowed_callers` / 工具注解当安全边界**：注解只影响策略选择，隔离必须由执行环境保证。
- **不要让工具结果无上限进入上下文**：这是 2026 年最常见的单点成本事故。

## 7. 参考

- Anthropic, *Code execution with MCP* (2025-11-04) — https://www.anthropic.com/engineering/code-execution-with-mcp
- Anthropic, *Writing effective tools for agents* — https://www.anthropic.com/research/writing-tools-for-agents
- Anthropic Docs, *Tool search tool* — https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool
- Anthropic Docs, *Programmatic tool calling* — https://platform.claude.com/docs/en/agents-and-tools/tool-use/programmatic-tool-calling
- Anthropic Docs, *Manage tool context* — https://platform.claude.com/docs/en/agents-and-tools/tool-use/manage-tool-context
- MCP, *Key Changes 2026-07-28* — https://modelcontextprotocol.io/specification/2026-07-28/changelog
- Cloudflare, *Code Mode: give agents an entire API in 1,000 tokens* (2026-02-20) — https://blog.cloudflare.com/code-mode-mcp/
- OpenAI, *Function calling* — https://platform.openai.com/docs/guides/function-calling
- Anthropic, *Introducing Agent Skills* — https://www.anthropic.com/news/skills
- BFCL v4 — https://gorilla.cs.berkeley.edu/leaderboard.html ；MCP-Universe — https://github.com/SalesforceAIResearch/MCP-Universe
