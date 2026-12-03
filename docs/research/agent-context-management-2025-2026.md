# Agent 上下文管理研究综述（2025–2026）

> **副标题**：从 Context Rot 到可审计压缩——论文算法、工业实现与多 Agent 协作
> **日期**：2026-11-30
> **范围**：2025-01 至 2026-11 的 arXiv / ICLR 2026 / ACL 2026 / NeurIPS 2025 相关工作，以及 dsh、Claude Code、Codex 三个工业 Harness 的上下文子系统。
> **方法**：论文以 arXiv 摘要与正文为准；工业实现优先引用开源代码或官方文档，闭源部分引用带文件/行号的源码拆解并单独标注。
> **证据分级**：`A` = 论文原文 / 官方文档；`B` = 开源代码或可复核的源码拆解；`C` = 厂商工程博客 / 第三方分析 / 二手报道。文中所有数字均注明来源等级，未独立复现。

---

## 目录

- [0. 结论先行](#0-结论先行)
- [1. 统一分析框架](#1-统一分析框架)
- [2. 研究前沿（2025–2026）](#2-研究前沿20252026)
- [3. 单 Agent 上下文管理：算法与实现](#3-单-agent-上下文管理算法与实现)
- [4. 工业 Harness 拆解：dsh / Claude Code / Codex](#4-工业-harness-拆解dsh--claude-code--codex)
- [5. 多 Agent 系统的上下文管理](#5-多-agent-系统的上下文管理)
- [6. 统一参考实现：一个可落地的 Context Manager](#6-统一参考实现一个可落地的-context-manager)
- [7. 映射到 nuomi：现状与建议](#7-映射到-nuomi现状与建议)
- [8. 参考文献与证据分级](#8-参考文献与证据分级)

---

## 0. 结论先行

1. **研究重心已经从“把窗口做大”转向“把上下文管好”。** Chroma 用 18 个前沿模型、194,480 次调用证明：性能随输入长度下降，且与任务难度无关；NoLiMa 在 32K 处让 13 个模型中 11 个跌到短上下文基线的一半以下。窗口大小不等于有效上下文。`A`
2. **工业界已经收敛出一条“成本阶梯”。** 规则裁剪（零 LLM）→ 轻量清理（零 LLM）→ 结构化摘要（一次 LLM）→ 重建工作现场（少量 IO）。Claude Code 把这条链路做成 microcompact / session-memory-compact / full-compact 三层，并用连续失败 3 次熔断兜底。`B`
3. **压缩的最小单位不是“消息”，而是“可安全替换的区间”。** dsh 用 `surfaceOp: replace(startSeq, endSeq)` 在派生视图上打补丁，原始事件日志不删；Claude Code 的切点永不落在 tool_call/tool_result 组内；Codex 以 API turn 为单位做交接摘要。三者共同点是：**可回放、可审计、保持工具配对**。`B`
4. **Prompt Cache 已经成为上下文管理的一等约束。** 稳定前缀、追加式写入、缓存断点、压缩后 lineage 根复用，决定了“省下的 token”会不会被“缓存重建”吃回去。Codex 甚至用 `BodyAfterPrefix` 只计算缓存前缀之后的增量再决定是否压缩。`B`
5. **摘要正在从“自然语言概括”升级为“结构化状态”。** Claude Code 的九段式摘要、Codex 的 handoff summary、Hermes 的 Goal/Completed/Active State 模板、ACE 的 playbook，本质都是把“任务状态”与“对话文本”分离。`A/B`
6. **记忆系统的共识是“写—管—读”分离，而不是“向量库 + top-k”。** Mem0 做抽取/合并/检索，Zep 做双时态知识图谱，A-Mem 做 Zettelkasten 链接演化，HippoRAG 2 做 Personalized PageRank，MemOS 把记忆抽象成可调度资源，LightMem 把巩固推迟到离线。`A`
7. **2026 年的新前沿是“训练出来的遗忘策略”。** MemAgent（ICLR 2026 Oral）用 8K 训练外推到 3.5M、性能损失 <5%；MEM1 用 RL 让每轮重写记忆，准确率 3.5×、内存 3.7×；AgentFold 用 SFT 学会多尺度 folding；ACON 在自然语言空间优化压缩 guideline。`A`
8. **多 Agent 的本质是“用 token 换并行与隔离”。** Anthropic 的多 Agent 研究系统比单 Agent 高 90.2%，但消耗约 15× token；token 用量单独解释 BrowseComp 上 80% 的性能方差。`A`
9. **多 Agent 上下文设计的三条硬规则**：共享目标/计划/产物，不共享完整轨迹；探索隔离，写入单线程；交接必须带 provenance 与未决问题。Cognition 的“clean-context review”与 Anthropic 的“子 Agent 只回传 1–2K token 摘要”是同一原则的两面。`A`
10. **评测仍缺“压缩后任务存活率”这一层。** 现有基准测的是“读长文”，不是“被压缩 N 次后还能不能把事做完”。建议把 compaction survival、cache hit、tokens/turn、handoff fidelity 纳入 Harness 门禁。`本报告建议`

---

## 1. 统一分析框架

### 1.1 形式化：上下文管理是一个带预算的序贯决策问题

设：

- `H_t`：截至第 t 轮的完整历史（事件日志 / transcript），只追加；
- `S_t`：模型实际可见的上下文表面（surface），`S_t ⊆ closure(H_t)`；
- `B`：有效输入预算，`B = W - R_out`，W 为名义窗口，R_out 为输出/摘要预留；
- `o_t`：第 t 轮的新观测（用户消息、工具结果、子 Agent 回报）；
- `π`：上下文策略，选择操作 `op ∈ {keep, prune, compress, offload, retrieve, spawn, merge}`。

目标不是“最小化 token”，而是在预算与成本约束下最大化任务成功率：

```
max_π  E[ U(τ) ]  -  λ · Cost(π)
s.t.   |S_t| ≤ B,   S_t ⊆ closure(H_t),   S_t 保持工具配对与因果顺序
```

其中 `U(τ)` 是整条轨迹的任务效用，`Cost` 包含输入 token、缓存未命中、摘要调用、额外延迟。这个形式化解释了两个常见误区：

- **只压不选**：把 20 万 token 压到 2 万，但把当前步骤需要的文件内容压掉了，U 反而下降；
- **只选不压**：每轮都重新检索，token 少了，但前缀不断变化，缓存命中率归零，Cost 上升。

### 1.2 四个操作 × 三个时间尺度

LangChain 把上下文工程归纳为 Write / Select / Compress / Isolate 四类 `C`。把它与时间尺度交叉，可以得到一张完整的策略地图：

| 时间尺度 | Write（写到窗口外） | Select（拉进窗口） | Compress（窗口内瘦身） | Isolate（拆出去） |
|---|---|---|---|---|
| **单轮 / 工具调用** | 大结果落盘、artifact handle | 按需读取片段、JIT | 工具结果一行摘要、去重 | 代码沙盒、变量隔离 |
| **单会话** | NOTES.md、todo、plan 附件、transcript | 最近文件重注入、技能按需加载 | microcompact、分层摘要、PTL 重试 | 子 Agent 探索、worktree |
| **跨会话** | 长期记忆写入、离线巩固 | 向量/图/关键词检索 | 记忆条目合并、去重、TTL | 多用户私有/共享记忆 |
| **跨 Agent** | 共享黑板、任务列表 | handoff envelope、共享产物 | 通信剪枝、摘要回传 | orchestrator-worker、agent team |

这张表的价值在于：**任何“上下文问题”都可以先定位到格子，再选算法**。例如“长会话变笨”通常落在“单会话 × Compress”；“多 Agent 重复劳动”通常落在“跨 Agent × Select/Write”。

### 1.3 质量—成本帕累托前沿

把每次上下文操作看成在前沿上选点：

- **左上角**：全量上下文，质量上限最高，成本最高，且受 Context Rot 影响；
- **右下角**：固定滑动窗口，成本最低，但早期决策与约束丢失；
- **中间带**：规则裁剪 + 结构化摘要 + 可回查日志，是工业界实际选择的位置。

一个可操作的判据是：**如果一条信息能从权威来源（磁盘、数据库、事件日志）以可接受成本重新取得，就不应该长期占用上下文；如果不能再造，就必须以结构化形式保留，并带 provenance。** 这句话贯穿后文所有算法。

---

## 2. 研究前沿（2025–2026）

### 2.1 长上下文真的可用吗：四个“坏消息”基准

| 工作 | 发表/时间 | 实验规模 | 核心发现 |
|---|---|---|---|
| **Context Rot** `A` | Chroma TR，2025-07 | 18 个模型、多类受控任务、194,480 次调用 | 性能随输入长度下降，即使任务本身不难；打乱句序的 haystack 反而优于连贯原文；LongMemEval 全量 ~113K token vs 聚焦 ~300 token，所有模型聚焦输入更好 |
| **NoLiMa** `A` | arXiv 2502.05167，2025-02 | 13 个 ≥128K 模型 | 去掉字面匹配后，32K 处 11/13 模型低于短基线 50%；GPT-4o 从 99.3% 降到 69.7% |
| **BEAM** `A` | ICLR 2026 | 最长 10M token、100 段对话、2,000 个验证问题 | 即使 1M 窗口，长程记忆任务仍随对话拉长而退化 |
| **MemoryAgentBench** `A` | ICLR 2026，arXiv 2507.05257 | 增量多轮，四类能力 | 准确检索 / 测试时学习 / 长程理解 / 选择性遗忘，所有被测模型随增量交互累积而下降 |

四个基准的共同方法论进步是：**固定任务难度，只改变输入长度或交互轮次**。这排除了“任务变难所以变差”的解释，把“长度”本身隔离成变量。

对 Harness 的直接含义：

1. 名义窗口 `W` 不能直接当预算用，有效预算通常是 `0.6W–0.8W`，还要扣除输出预留；
2. “把整个仓库/整个文档塞进去”在质量上不成立，在成本上也不成立；
3. 长上下文能力必须按“位置 + 长度 + 干扰项”三维评测，而不是单一 NIAH。

### 2.2 压缩与上下文演化

#### （1）LLMLingua 系列：token 级软压缩

LLMLingua `A` 用一个小模型计算 token 的困惑度/信息量，删掉低信息 token；LLMLingua-2 把它变成 token 分类任务，压缩 3–6×，端到端加速 1.6–2.9×。它适合“输入侧压缩”，但不解决 Agent 的**状态保持**问题：删掉的可能正是后面要用的文件路径或错误码。

#### （2）ACE：把上下文当“可演化 playbook”

ACE（Agentic Context Engineering，arXiv 2510.04618，v3 2026-03）`A` 的核心不是摘要，而是**增量式知识积累**。它针对两个失败模式：

- **brevity bias**：摘要追求简短，丢掉领域细节；
- **context collapse**：反复重写，细节逐轮侵蚀。

ACE 把上下文组织成一组带 metadata 的 playbook 条目，由三个角色协作：

- **Generator**：执行任务，产生轨迹；
- **Reflector**：从成功/失败中提炼可复用策略与错误教训；
- **Curator**：把新条目以 delta 形式并入 playbook，去重、合并、淘汰。

报告数字：agents 任务 +10.6%，finance 任务 +8.6%，同时降低适配延迟与 rollout 成本 `A`。

```python
# ACE: 增量 playbook 更新（伪代码）
def ace_step(task, playbook, llm):
    traj = generator(task, playbook, llm)          # 使用当前 playbook 执行
    if traj.success:
        lessons = reflector.success(traj)           # 提炼有效策略
    else:
        lessons = reflector.failure(traj)           # 提炼错误与修正
    deltas = curator.propose(lessons, playbook)     # 生成 ADD/UPDATE/DELETE 增量
    for d in deltas:
        if not duplicate(d, playbook):
            playbook.apply(d, metadata={"source": traj.id, "ts": now()})
    playbook = grow_and_refine(playbook)            # 合并同义条目，保留细节
    return traj, playbook
```

关键设计：**delta 更新而不是全量重写**。全量重写会让 LLM 在每一轮重新“概括”，信息单调递减；delta 更新只动受影响条目，旧细节有稳定载体。

#### （3）AgentFold：主动的多尺度“折叠”

AgentFold（arXiv 2510.24699，2025-10）`A` 把上下文视为“可主动雕塑的认知工作区”，而不是被动填充的日志。每一步模型可以选择一个 folding 操作：

- **granular condensation**：保留关键细粒度细节的浅压缩；
- **deep consolidation**：把整个多步子任务抽象掉，只留结论。

它不是固定“每 N 轮摘要一次”，而是让模型自己决定折哪一段、折多深。用 SFT 训练的 AgentFold-30B-A3B 在 BrowseComp 上 36.2%、BrowseComp-ZH 上 47.3%，超过或匹配 DeepSeek-V3.1-671B-A37B，并超过 o4-mini `A`。

这代表一个方向：**压缩粒度从“全局固定”走向“局部可学习”**。代价是需要训练，且折叠决策本身要占 token。

#### （4）ACON：在自然语言空间优化压缩器

ACON（arXiv 2510.00615，v3 2026-06）`A` 不训练主模型，而是优化“压缩 guideline”：

1. 用当前 guideline 压缩观测与历史；
2. 在任务失败轨迹上做 failure analysis，找出“压掉了什么导致失败”；
3. 用 LLM 修改 guideline（例如“保留所有错误码与文件路径”“工具参数只保留 diff”）；
4. 迭代；最后把小压缩器蒸馏出来。

在 AppWorld、OfficeBench、Multi-objective QA 上，峰值 token 降低 26–54%，任务成功率高于现有压缩基线 `A`。

```python
def acon_optimize(agent, tasks, guideline):
    for task in tasks:
        traj = agent.run(task, compressor=guideline)
        if not traj.success:
            critique = analyze_failure(traj)       # 哪一步缺了什么信息
            guideline = llm.edit(guideline, critique)
    small = distill(guideline)                     # 蒸馏到小模型
    return small
```

#### （5）Cognitive Scaffold：把“流体上下文”结晶成知识图谱

ACL 2026 长文（2026.acl-long.1170）`A` 把长程 DeepResearch 的上下文分成两层：

- **Fluid Working Context**：当前推理用的短期工作区；
- **Persistent Knowledge Graph**：长期保留的事件快照与实体关系。

它用 Rejection Sampling Fine-Tuning（RFT）把“饱和的上下文”结晶成结构化 event snapshot，强制保留数值与实体；推理时用 thought-driven dual-path retrieval 主动取回证据。Xbench-DeepSearch 上 74.7% Avg@3 / 87.0% Pass@3，BrowseComp-ZH 上 48.5% Avg@3 / 65.9% Pass@3 `A`。

这条路线与 ACE 的区别：ACE 演化“策略文本”，Cognitive Scaffold 演化“结构化事件”。两者都反对“无差别摘要”。

#### （6）压缩方法的对比

| 方法 | 压缩对象 | 是否训练 | 是否可回查 | 适用场景 | 主要风险 |
|---|---|---|---|---|---|
| LLMLingua-2 | token | 小模型 | 否 | 输入侧降本 | 删掉关键实体 |
| 规则裁剪 | 工具结果/旧消息 | 否 | 是（原文在日志） | 所有 Harness 的第一层 | 语义断裂 |
| 结构化摘要 | 整段轨迹 | 否/可蒸馏 | 是（transcript） | 长会话交接 | 摘要漂移、丢细节 |
| ACE | playbook 条目 | 否 | 是（delta 历史） | 需要积累策略的任务 | 条目膨胀 |
| AgentFold | 多尺度子轨迹 | SFT | 部分 | 长程 Web/研究 | 训练成本 |
| ACON | 观测+历史 | 压缩器蒸馏 | 是 | 工具型 Agent | guideline 过拟合 |
| Cognitive Scaffold | 事件快照 | RFT | 是（KG） | DeepResearch | 构图成本 |

### 2.3 记忆系统：从“检索”到“写—管—读”

| 系统 | 发表/时间 | 记忆结构 | 写策略 | 读策略 | 关键数字 |
|---|---|---|---|---|---|
| **MemGPT** `A` | arXiv 2310.08560 | 主上下文 + 外部存储，OS 分页隐喻 | LLM 调用函数换入/换出 | 分层检索 + 中断 | 长文档/多会话可持续 |
| **Mem0** `A` | arXiv 2504.19413 | 向量 + 可选图 | 抽取事实 → ADD/UPDATE/DELETE/NOOP | 向量 + 图检索 | LLM-judge +26% vs OpenAI；p95 延迟 -91%；token -90% |
| **Zep / Graphiti** `A` | arXiv 2501.13956 | 双时态知识图谱（事件时间 + 摄入时间） | 实体/关系抽取，旧边失效不删除 | 图遍历 + 时序过滤 | DMR 94.8% vs MemGPT 93.4%；LongMemEval +18.5%；延迟 -90% |
| **A-Mem** `A` | arXiv 2502.12110 | Zettelkasten 笔记网络 | 生成笔记（上下文/关键词/标签）→ 链接 → 演化旧笔记 | 链接扩散检索 | 6 个基座模型上优于 SOTA |
| **HippoRAG 2** `A` | arXiv 2502.14802 | 知识图谱 + 段落节点 | 深度段落整合 | Personalized PageRank + LLM 在线过滤 | 关联记忆任务 +7% |
| **MemOS** `A` | arXiv 2507.03724 | MemCube：参数/激活/明文三类记忆 | 记忆调度、生命周期管理 | 按任务调度 | 把记忆当 OS 资源 |
| **LightMem** `A` | ICLR 2026，arXiv 2510.18866 | 感觉记忆 → 短期 → 长期 | 轻量预压缩、主题分段、睡眠时离线巩固 | token 级检索压缩 | token 最多 -38×，API 调用 -30×，LongMemEval +7.7%（执行时间 -12.4× 据会议综述 `C`） |

#### MemGPT：虚拟上下文分页

```python
# MemGPT 的核心循环（简化）
def memgpt_turn(user_msg, main_ctx, recall, archival):
    main_ctx.append(user_msg)
    while True:
        resp = llm(main_ctx, tools=[send_message, archival_insert,
                                    archival_search, recall_search,
                                    core_memory_append, core_memory_replace])
        if resp.is_send_message:
            return resp.text
        if resp.tool == "archival_search":
            hits = archival.search(resp.query)
            main_ctx.append(tool_result(hits))       # 按需换入
        elif resp.tool == "core_memory_replace":
            main_ctx.edit(resp.old, resp.new)        # 常驻块原地改
        if token_count(main_ctx) > B:
            evict = select_evictable(main_ctx)        # 换出到 recall/archival
            archival.insert(evict)
            main_ctx.remove(evict)
```

关键点：**换入/换出由模型通过函数调用决定**，Harness 只提供分页原语与预算约束。这比固定窗口灵活，但代价是模型可能“忘记换入”。

#### Mem0：抽取—合并—检索

```python
def mem0_add(messages, user_id):
    facts = llm.extract_facts(messages)               # 事实 + 实体 + 时间
    for f in facts:
        similar = vector.search(f, user_id, k=10)
        op = llm.decide(f, similar)                    # ADD/UPDATE/DELETE/NOOP
        if op == "ADD":
            vector.insert(f, metadata={"user": user_id, "ts": now()})
        elif op == "UPDATE":
            vector.update(similar[0].id, merge(similar[0], f))
        elif op == "DELETE":
            vector.delete(similar[0].id)
    # 可选：同步到图，保留关系
```

Mem0 的工程价值在于把“记忆写入”变成一次 LLM 决策，而不是无脑追加。代价是写入路径有 LLM 调用，需要批处理与去重。

#### Zep / Graphiti：双时态边

Zep 的核心是**不删除旧事实，而是让旧边失效**：

```python
def zep_ingest(episode):
    entities = extract_entities(episode)
    for e in entities:
        node = graph.upsert_entity(e, valid_from=episode.t)
    for (s, r, o) in extract_relations(episode):
        old = graph.find_active(s, r, at=episode.t)
        if old and old.object != o:
            graph.invalidate(old, valid_to=episode.t)   # 保留历史
        graph.add_edge(s, r, o, valid_from=episode.t,
                       ingested_at=now(), source=episode.id)
```

这解决了“用户改主意”类问题：既能回答“现在是什么”，也能回答“三个月前是什么”。代价是写路径重（实体消歧、边维护），适合企业级记忆服务而非轻量 Agent。

#### A-Mem：笔记链接与记忆演化

A-Mem 受 Zettelkasten 启发：每条新记忆生成结构化笔记（上下文描述、关键词、标签），然后检索历史笔记找语义近邻，建立链接；新笔记还会触发旧笔记的属性更新。它把“记忆”从孤立向量变成**可演化的图**，适合需要“联想”而非“精确召回”的场景。

#### HippoRAG 2：PageRank 做多跳

HippoRAG 2 用 LLM 做深度段落整合，把段落与实体连成图；检索时以查询实体为种子跑 Personalized PageRank，再做在线过滤。它在关联记忆任务上比最强 embedding 模型高 7%，同时保持事实记忆不退化 `A`。这解决了“图方法在简单事实上反而不如向量”的老问题。

#### MemOS / LightMem：记忆的操作系统化与离线化

MemOS 把记忆分成参数记忆、激活记忆、明文记忆三类，用 MemCube 封装，做统一调度与生命周期管理 `A`。LightMem 则把 Atkinson–Shiffrin 人类记忆模型工程化：

1. **感觉记忆**：轻量压缩 + 主题分段，快速过滤噪声；
2. **短期记忆**：按主题聚合、摘要、索引；
3. **长期记忆**：在线只做“软更新”，把合并/去重推迟到离线“睡眠”阶段。

结果：LongMemEval / LoCoMo 上准确率最高 +7.7% / +29.3%，总 token 最多 -38× / -20.9×，API 调用 -30× / -55.5×；纯在线成本甚至 -106× / -117× `A`。

这与 Claude Code 2026 的 “Dreaming”、Letta 的 sleep-time compute 是同一趋势：**把重计算移出用户等待路径**。Sleep-time compute 报告：达到同等准确率所需测试时计算减少约 5×，准确率最多 +13% / +18%，按多查询摊薄后单查询成本 -2.5× `A`。

### 2.4 训练式上下文管理：让模型学会“忘”

| 工作 | 训练方式 | 记忆形态 | 关键数字 |
|---|---|---|---|
| **MemAgent** `A` | DAPO 多对话 RL | 分段读入，覆盖式更新 memory | 8K 上下文训练（32K 文本）→ 3.5M QA，性能损失 <5%；512K RULER 95%+；ICLR 2026 Oral |
| **MEM1** `A` | 端到端 RL | 每轮重写一个紧凑内部状态 | 16 目标多跳 QA 上 3.5× 准确率、3.7× 内存节省（vs Qwen2.5-14B-Instruct） |
| **AgentFold** `A` | SFT | 多尺度 folding | BrowseComp 36.2%，BrowseComp-ZH 47.3% |
| **ACON** `A` | guideline 优化 + 蒸馏 | 压缩后的观测/历史 | 峰值 token -26–54% |

MemAgent 的覆盖式更新值得单独看：

```python
# MemAgent: 分段读取 + 覆盖式记忆
memory = ""
for chunk in split(document, size=chunk_size):
    prompt = f"Memory:\n{memory}\n\nNew chunk:\n{chunk}\n\n" \
             f"Update the memory. Keep only information useful for the final question."
    memory = llm(prompt)          # 覆盖，而不是追加
answer = llm(f"Question: {q}\nMemory:\n{memory}")
```

它把“上下文增长”变成“固定大小状态的迭代更新”，因此可以线性复杂度处理无限长文档。代价是：如果某条信息在当前 chunk 看不出重要性，可能被过早丢弃；RL 训练正是为了让模型学会“暂时保留”。

### 2.5 推理时递归：把上下文变成环境

MIT CSAIL 的 Recursive Language Models（RLM，arXiv 2512.24601，2025-12）`C` 走了一条更激进的路：不把长文本塞进 prompt，而是把它作为 Python REPL 里的一个变量，让模型写代码去切片、索引、递归调用自己：

```python
def rlm(root_prompt, context_var, llm):
    env = REPL({"context": context_var})
    while True:
        code = llm(root_prompt + env.observation())
        result = env.exec(code)                 # 可切块、可 grep、可递归调用 rlm
        if result.is_final:
            return result.answer
```

报告称可处理 10M+ token，BrowseComp-Plus 上 GPT-5 + RLM 达 91.33%；代价是短任务效率低、递归调用延迟高、代码执行有安全风险 `C`。这条路线与“压缩”互补：压缩减少 token，递归改变“什么必须同时可见”。

### 2.6 模型层：KV Cache 与位置管理

Harness 层的上下文管理只解决“输入什么”，模型层还要解决“算得起吗”。2024–2026 的代表工作：

| 方法 | 机制 | 适用 |
|---|---|---|
| **StreamingLLM** | 保留 attention sinks + 最近窗口，支持无限流式 | 流式对话 |
| **H2O** | 按累计注意力分数保留 heavy hitters | 长上下文解码 |
| **SnapKV** | 用观察窗口的注意力投票选择 KV | 训练-free 压缩 |
| **Quest** | 按 query 选择关键 page，稀疏注意力 | 长上下文推理加速 |
| **DuoAttention** | 区分 retrieval heads 与 streaming heads，分别处理 | 长上下文部署 |
| **PyramidKV** | 按层分配不同 KV 预算 | 层级压缩 |
| **TurboQuant** `C` | 随机旋转 + 标量量化，逼近信息论下界 | KV/向量 5× 压缩（ICLR 2026） |
| **Memo** `C` | 每段生成 summary token，压缩历史 KV | 具身 Agent，KV 8–10×（NeurIPS 2025 Spotlight） |

Harness 设计者不需要自己实现这些，但需要知道：**模型层的压缩会改变“哪些 token 真正可见”的语义**，因此评测必须端到端，而不能只看输入 token 数。

### 2.7 2026 顶会地图（截至 2026-11）

| 会议 | 相关 Track / Workshop | 代表工作 |
|---|---|---|
| **ICLR 2026** | 主会 + MemAgents Workshop | MemAgent（Oral）、MEM1、LightMem、BEAM、MemoryAgentBench、TurboQuant |
| **ACL 2026** | Long Paper | Cognitive Scaffold（2026.acl-long.1170） |
| **NeurIPS 2025** | Spotlight | Memo（summary tokens，KV 8–10×） |
| **ICML 2026** | — | 本次未检索到可核实的上下文管理专文，不单列 |

**写作说明**：本文只对已核实到会议页/论文 Comments 的工作标注 venue；其余标注 arXiv 时间。ICLR 2026 的记忆专题综述（MemAgents Workshop）可作为追踪入口 `C`。

> **关于“顶刊”**：本次检索未发现期刊独有、且未被会议/arXiv 覆盖的上下文管理机制论文；TACL / TOIS / JMLR 的近期工作更多是长上下文评测与 RAG 综述。因此本文以会议与 arXiv 为主，不把预印本冒充已发表期刊论文。

### 2.8 十个值得跟进的开放问题

1. **压缩存活率（compaction survival）**：如何定义任务级的信息保留指标，而不是摘要的 ROUGE/BERTScore？这是当前最大的评测空白。
2. **缓存感知的压缩理论**：压缩收益与缓存重建成本能否联合建模，是否存在“最优压缩阈值”的闭式解？
3. **学习式遗忘**：MemAgent / MEM1 / AgentFold 之后，能否在不训练主模型的前提下，用 RL 或 bandit 学习“压哪一段”？
4. **记忆冲突与时间推理**：双时态图谱之后，多源冲突的置信度传播、事实修订与“当时是什么”的查询如何统一？
5. **多 Agent 上下文一致性**：共享/独立混合的理论边界是什么？RCI 能否工程化为调度器？
6. **上下文 provenance 与可审计性**：dsh 的 `surface replace + shadowed seqs` 能否成为跨 Harness 的通用协议？
7. **长上下文安全**：记忆投毒、检索注入、压缩放大攻击（把恶意指令压进摘要）如何检测与隔离？
8. **多模态预算**：图像/音频/代码 token 与文本 token 如何统一分配？当前几乎都按固定 token 估算。
9. **端到端评测**：从 NIAH 转向“任务成功率 / token / 延迟”的三维帕累托前沿。
10. **个性化与隐私**：Collaborative Memory 的权限模型如何与 prompt cache、压缩、跨用户共享共存？

---

## 3. 单 Agent 上下文管理：算法与实现

### 3.1 预算与触发：四个必须算清楚的量

任何压缩器的第一步都不是“摘要”，而是“什么时候压、压到多少”。工业实现里出现了四种算法：

| 实现 | 有效预算公式 | 触发条件 | 备注 |
|---|---|---|---|
| **Claude Code** `B` | `W - min(max_output, 20_000)` | 有效预算 - 13,000 | 20K 来自 p99.99 摘要输出 17,387 的上取整；另有 20K 警告/错误线、3K 手动硬阻塞线 |
| **Codex** `B` | `0.9 × W` | 累计 token ≥ 阈值 | 配置只能调低不能调高；支持 `Total` / `BodyAfterPrefix` 两种口径 |
| **Hermes** `B` | `(W - max_output) × pct` | 阈值 ≥ 有效窗口时退 85% | 默认 50%；窗口 <512K 抬到 75%；防止“永不触发” |
| **dsh** `B` | 由 `ctx.tokenMeter` 测量 | `pressure` 或 `context-overflow` | 先工具结果剪枝，再决定是否摘要；无安全范围返回 `null` |

```python
def effective_budget(window: int, max_output: int, policy: str) -> int:
    if policy == "claude":
        return window - min(max_output, 20_000)
    if policy == "codex":
        return int(window * 0.9)
    if policy == "hermes":
        eff = window - max_output
        pct = 0.75 if window < 512_000 else 0.50
        threshold = int(eff * pct)
        return threshold if threshold < window else int(window * 0.85)
    raise ValueError(policy)

def should_compact(usage_tokens, window, max_output, policy,
                   consecutive_failures, query_source, snip_freed=0):
    # 递归守卫：压缩子 Agent 自己不再触发压缩，避免套娃死锁
    if query_source in ("compact", "session_memory"):
        return False
    # 熔断器：连续失败 3 次后本会话放弃自动压缩
    if consecutive_failures >= 3:
        return False
    budget = effective_budget(window, max_output, policy)
    buffer = 13_000 if policy == "claude" else 0
    return (usage_tokens - snip_freed) >= (budget - buffer)
```

**工程要点**：

1. **预留输出空间**。压缩本身要调用一次 LLM，输入是旧历史，输出是摘要；如果阈值顶到窗口上限，摘要请求自己就会 PTL（prompt too long）。
2. **递归守卫**。压缩子 Agent 的上下文也可能超限；如果不拦截 `query_source == "compact"`，会无限套娃。
3. **熔断器**。Claude Code 的生产数据显示，2026-03-10 有 1,279 个会话出现 50+ 次连续压缩失败（最高 3,272 次），全球每天浪费约 25 万次 API 调用 `B`。根因是“上下文已不可恢复地超限，但每轮都重试注定失败的压缩”。
4. **扣除已释放 token**。Claude Code 的 `snipTokensFreed` 用于避免“刚剪完又误触发”。

### 3.2 分层压缩管线：从零 LLM 到一次 LLM

工业实现的共同结构是五层，按成本从低到高：

```
L0 规范化/去重/大结果落盘
L1 规则裁剪（旧工具结果、旧消息、图片）
L2 轻量清理（microcompact / 时间触发 / 占位符）
L3 结构化摘要（一次 LLM；可迭代更新）
L4 重建工作现场（重注入最近文件、计划、技能、transcript 指针）
```

#### （1）主流程

```python
def compact(surface, budget, state, cfg):
    # L0：去重 + 大结果落盘（零 LLM）
    surface = dedup_tool_outputs(surface, keep="latest")
    surface, artifacts = offload_large_outputs(
        surface, threshold=cfg.artifact_threshold)   # 返回 handle，正文进文件
    if measure(surface) <= budget:
        return surface, artifacts

    # L1：规则裁剪（零 LLM）
    surface = prune_tool_results(
        surface,
        keep_recent=cfg.keep_recent_tool_results,
        whitelist=cfg.reproducible_tools,
        placeholder="[Old tool result content cleared]")
    if measure(surface) <= budget:
        return surface, artifacts

    # L2：按 API turn 分组，保留头尾，剪掉中间最老组
    surface = prune_middle(
        surface,
        protect_head=cfg.protect_first_n,             # 通常 1-3 个完整 exchange
        tail_budget=int(budget * cfg.tail_ratio),     # 通常 0.2-0.3
        align="tool_pair")                            # 切点不落在 tool_call/result 中间
    if measure(surface) <= budget:
        return surface, artifacts

    # L3：结构化摘要（一次 LLM；可带上一版摘要做增量）
    summary = summarize(
        surface.middle,
        template=cfg.summary_template,
        previous=state.previous_summary,
        max_output=cfg.summary_max_output)
    summary = strip_analysis(summary)                  # 丢弃 <analysis> 草稿
    state.previous_summary = summary

    # L4：重建工作现场
    new_surface = [surface.system, surface.pinned, summary_message(summary)]
    new_surface += rehydrate_files(
        state.recent_files, max_files=5,
        per_file=5_000, total=50_000)
    new_surface += rehydrate_plan_and_skills(
        state, total=25_000, per_skill=5_000)
    new_surface += rehydrate_tool_delta(surface.tools, history=[])
    return new_surface, artifacts
```

#### （2）切点与配对：最容易出错的地方

压缩的边界必须满足三个不变量：

1. **工具配对**：`assistant(tool_call)` 与 `user(tool_result)` 不能被切开；
2. **角色交替**：压缩后仍要满足 provider 的 user/assistant 交替约束；
3. **因果顺序**：摘要只能替换“连续的一段”，不能把后面的观测拼到前面。

```python
def safe_cut_point(messages, target_tokens, tail_min=4):
    # 从尾部向前累计 token，找到第一个“完整 API turn”的边界
    total, cut = 0, len(messages)
    for i in range(len(messages) - 1, -1, -1):
        total += tokens(messages[i])
        if total >= target_tokens and i <= len(messages) - tail_min:
            cut = i
            break
    # 向后/向前对齐到 tool_call 组的边界
    while cut > 0 and breaks_tool_pair(messages, cut):
        cut -= 1
    # 保证最后一条 user / assistant 不被拆散
    cut = align_to_last_user_and_assistant(messages, cut)
    return cut
```

Hermes 的实现还加了两个细节：切点按 token 预算回溯，允许 1.5× 软上限防止切断超大消息；如果切点落在 tool 组内，向后对齐（`_align_boundary_backward`）`B`。

#### （3）摘要模板：九段式 vs handoff

Claude Code 的九段式（源码拆解 `B`）：

1. Primary Request and Intent
2. Key Technical Concepts
3. Files and Code Sections
4. Errors and fixes
5. Problem Solving
6. **All user messages**（逐条列出非工具结果的用户消息）
7. Pending Tasks
8. Current Work
9. Optional Next Step（要求引用最近对话原文，防漂移）

Codex 的 handoff summary（开源模板 `B`）：

```
You are performing a CONTEXT CHECKPOINT COMPACTION.
Create a handoff summary for another LLM that will resume the task.
Include:
- Current progress and key decisions made
- Important context, constraints, or user preferences
- What remains to be done (clear next steps)
- Any critical data, examples, or references needed to continue
Be concise, structured, and focused.
```

两者的差异反映了产品定位：Claude Code 要“无缝续接同一会话”，所以保留用户原话、当前工作、下一步；Codex 要“交接给另一个 LLM”，所以强调决策、约束、剩余步骤。

**摘要质量的三条经验**：

- **先最大化召回，再提精度**（Anthropic）`C`：第一版宁可多留，再迭代删冗余；
- **保留不可再生信息**：用户原话、错误码、文件路径、接口签名、验收标准；
- **摘要也要带指针**：transcript 路径、artifact handle、plan 文件路径，让模型能回查。

#### （4）迭代摘要：不要每次从零重写

Hermes 的做法是 `PREVIOUS SUMMARY + NEW TURNS → UPDATE`，模板包含 Goal / Constraints / Completed Actions / Active State / Resolved Questions，指令要求“已完成项从 In Progress 移入 Completed、继续编号、只删明显过时信息” `B`。

这避免两个问题：摘要越写越短（brevity bias）、每次重写导致细节漂移（context collapse）。ACE 的 delta 更新是同一思想在“策略文本”上的体现。

#### （5）PTL 重试：摘要请求自己也超长怎么办

Claude Code 的 `grouping.ts` 按“API 轮次”分组，PTL 时逐轮丢弃最老的对话组 `B`：

```python
def summarize_with_ptl_retry(messages, cfg):
    groups = group_by_api_turn(messages)       # 每组是一个完整的 call/result 对
    # 图片先剥离，避免 image token 导致 PTL
    groups = strip_images(groups)
    while groups:
        try:
            return call_summary(groups, max_output=cfg.summary_max_output)
        except PromptTooLong:
            if len(groups) <= 1:
                break
            groups.pop(0)                       # 丢掉最老的一组，重试
    # 兜底：用静态摘要保留用户原话 + 恢复指针
    return static_fallback_summary(messages, transcript_path=cfg.transcript_path)
```

这里的关键不是“重试”，而是**重试的单位**：按 API turn 而不是按消息丢，才能保持工具配对与因果完整。

#### （6）压缩后重建：把“可再生的事实”拉回来

Claude Code 的 `POST_COMPACT_*` 常量（源码拆解 `B`）：

| 常量 | 值 | 作用 |
|---|---|---|
| `POST_COMPACT_MAX_FILES_TO_RESTORE` | 5 | 最多恢复最近读过的 5 个文件 |
| `POST_COMPACT_TOKEN_BUDGET` | 50,000 | 重注入总预算 |
| `POST_COMPACT_MAX_TOKENS_PER_FILE` | 5,000 | 单文件截断上限 |
| `POST_COMPACT_SKILLS_TOKEN_BUDGET` | 25,000 | 技能重注入总预算 |
| 单个 skill 截断 | 5,000 | 技能开头通常最关键，截断优于丢弃 |

重建顺序：清空 `readFileState` 前先快照 → 并行生成文件附件与异步 Agent 附件 → 有进行中的 Plan 则重注入 → 用过 Skill 则重注入 → 工具清单被吃掉则用空历史做 diff 宣告全量 `B`。

这体现了一个重要原则：**压缩只压“对话文本”，不压“工作现场”**。文件、计划、技能、工具定义都有权威来源，重新注入即可；真正需要模型记住的是“为什么做、做到哪、下一步”。

### 3.3 缓存感知的上下文布局

#### （1）为什么缓存是硬约束

以 Anthropic Prompt Cache 为例：命中时 input token 按原价 10% 计费，写入约 1.25×（5 分钟）或 2×（1 小时）；前缀任何变化都会导致后续缓存失效 `A`。一个 20 万 token 的会话，缓存命中与不命中的成本差距可以达到 80% 以上。

因此上下文管理必须同时优化两个目标：

```
minimize  input_tokens × price(cache_hit) + summary_cost + rebuild_cost
s.t.      prefix_hash 尽量稳定
```

#### （2）稳定前缀的四条规则

1. **系统 prompt 会话内字节稳定**：不要把时间戳、随机 ID、动态环境信息拼进 system；
2. **工具定义顺序稳定**：工具集会话内固定，新增工具走“延迟加载/增量宣告”；
3. **历史只追加**：不要为了“整理格式”重写旧消息；
4. **缓存断点放在稳定边界**：system 末尾、最后一个工具定义、最后一条消息。

```python
def assemble_request(system, tools, pinned, history, new_user, cache):
    # 顺序即前缀：越稳定越靠前
    blocks = [
        cache.mark(system, ttl="1h"),          # 断点 1
        cache.mark(tools, ttl="1h"),           # 断点 2
        *pinned,                               # 长期记忆/项目规则
        *history,                              # 只追加
        new_user,
    ]
    req = {"messages": blocks}
    if cache.pending_edits:
        # 服务端缓存视图遮罩：本地历史不变，只告诉服务端忽略哪些旧 tool_result
        req["cache_edits"] = cache.pending_edits
    return req
```

> **事实边界**：`cache_edits` 来自 2026-11-22 的 Claude Code 源码拆解 `B`，未见于公开 API 文档；公开可用的等价能力是 Claude Developer Platform 的 **Context Editing**（`clear_tool_uses_20250919` 等），它在请求里声明“输入超过阈值时清理旧工具结果，保留最近 N 个” `A`。两者思想一致：**本地历史保留，模型可见视图裁剪**。

#### （3）压缩后的缓存 lineage

压缩会重写历史，必然导致一次全量缓存重建。Hermes 的解法是 `cache scope = compression-lineage root`：压缩后轮换 session_id，但 `prompt_cache_key` 仍指向旧 lineage 根，后续轮次继续命中同一 bucket `B`。这牺牲一次重建，但不破坏缓存隔离结构。

Claude Code 的 `cache_edits` 更激进：它试图让“清理旧工具结果”不改变前缀 hash。两者取舍不同：

- lineage：承认重建，但保证重建后稳定；
- cache_edits：避免重建，但依赖服务端协议支持。

Harness 设计时，如果 provider 不支持服务端遮罩，应优先做 lineage，而不是每轮改写历史。

### 3.4 工具结果治理：最便宜、收益最高的一层

#### （1）可遗忘白名单

Claude Code 的 microcompact 只清理八类工具的结果 `B`：

`Bash / Read / Grep / Glob / WebFetch / WebSearch / FileEdit / FileWrite`

判据不是“内容有没有用”，而是**丢掉后能不能恢复，或丢掉是否不伤主线**：

- `Read`：文件还在磁盘，可重读；
- `Grep/Glob`：查询条件稳定时可重放；
- `WebFetch/WebSearch`：旧网页/搜索结果多数是阶段性证据；
- `FileEdit/FileWrite`：返回值多是写入确认，真正状态在文件系统；
- 自定义 MCP 工具默认不在白名单：Harness 不知道它是否有副作用、是否幂等、结果里是否含不可重放状态。

#### （2）语义占位符，而不是统一占位符

Hermes 的预裁剪不是把旧结果替换成 `[cleared]`，而是生成一行语义摘要 `B`：

```
[terminal] ran `npm test` -> exit 0, 47 lines output
[read_file] read config.py from line 1 (3,400 chars)
[duplicate of tool_result#17]
```

这比统一占位符多花几 token，但保留了“做过什么、结果如何”的线索，模型更容易判断要不要重做。

#### （3）去重与读缓存

同一文件被读 5 次，只保留最新全文，旧副本换成 back-reference；用内容 hash（如 MD5 前 12 位）识别重复 `B`。更进一步，Harness 可以维护 `readFileState`（路径 → mtime/hash/已读范围），模型重复读同一文件时直接返回“未变化”或增量，而不是全文。

#### （4）大结果落盘

```python
def offload_large_outputs(surface, threshold=8_000):
    artifacts = []
    for m in surface:
        if m.kind == "tool_result" and m.tokens > threshold:
            handle = artifact_store.put(m.content, mime=m.mime)
            m.content = f"[artifact {handle}] {m.summary_line}\n" \
                        f"Use read_artifact('{handle}', offset, limit) to inspect."
            artifacts.append(handle)
    return surface, artifacts
```

这把“上下文预算”转化为“工具调用预算”：模型需要时再读，不需要时不占窗口。代码沙盒/REPL 是同一思想的极端形式——重型对象留在环境里，只回传选定的返回值 `C`。

#### （5）配对修复

任何裁剪之后都要跑一次 `repair_message_sequence`：

```python
def repair_message_sequence(messages):
    messages = merge_adjacent_same_role(messages)      # Pass 0
    messages = drop_orphan_tool_results(messages)      # Pass 1
    messages = drop_orphan_tool_calls(messages)        # Pass 2
    messages = merge_adjacent_same_role(messages)      # Pass 3
    return messages
```

这既是压缩后的必要收尾，也是 provider 适配的通用防线。

### 3.5 结构化笔记与状态外置

#### （1）三类外部状态

| 类型 | 载体 | 生命周期 | 典型实现 |
|---|---|---|---|
| **任务状态** | todo / plan 文件 | 会话内，跨压缩 | Claude Code plan attachment、Codex plan |
| **项目规则** | CLAUDE.md / AGENTS.md / rules | 跨会话，每轮重读 | Claude Code、Codex |
| **会话事实** | NOTES.md / memory store / transcript | 跨会话，可检索 | Anthropic memory tool、dsh event log、Claude Code auto memory |

#### （2）AGENTS.md 的“抗压缩”设计

Codex 的 AGENTS.md 链有三个特点 `C`：

1. 从 `~/.codex/AGENTS.md` 沿 git 根到当前目录逐级拼接，根在前、叶在后，近者覆盖远者；
2. 每个 turn 重新注入，因此能扛过 compaction；
3. 整条链默认封顶 32 KiB（`project_doc_max_bytes`），防止根文件挤掉叶子规则。

这给出一个可复用的设计：**把“每轮都必须遵守的约束”放在会被重新注入的稳定层，把“一次性任务描述”放在对话层。** 对话层会被压缩，稳定层不会。

#### （3）笔记模板

```python
def checkpoint(state, path):
    write_atomic(path, render({
        "goal": state.goal,
        "constraints": state.constraints,          # 不可违背的硬约束
        "done": state.done,                        # 已完成 + 证据
        "in_progress": state.in_progress,
        "open_questions": state.open_questions,
        "artifacts": state.artifacts,              # handle + 说明
        "next_step": state.next_step,              # 引用最近对话原文
        "provenance": state.run_id,                # 可回查
    }))
```

压缩后先读笔记，再读最近文件，最后才读摘要。顺序很重要：**笔记是“我为什么在这里”，摘要是“我怎么走到这里”，文件是“现场是什么”。**

### 3.6 检索与注入：JIT 与渐进式披露

Anthropic 把 JIT 检索描述为：不预先处理所有数据，而是维护轻量标识符（文件路径、查询、链接），运行时用工具动态加载 `C`。Claude Code 的混合模式是：`CLAUDE.md` 预加载，`glob/grep` 做 JIT 导航，绕过陈旧索引与复杂语法树。

渐进式披露的三层：

1. **启动时**：只加载 skill 描述、MCP 工具名、项目规则；
2. **触发时**：加载完整 skill 正文、工具 schema；
3. **需要时**：读取文件片段、artifact、网页。

```python
def build_context(query, repo, budget):
    ctx = [system_prompt(), project_rules()]        # 稳定层
    # 先给“地图”，再给“细节”
    ctx.append(repo.tree(depth=2, exclude=["node_modules", "dist"]))
    for sym in predict_symbols(query)[:8]:          # 轻量标识符
        ctx.append(repo.read_symbol(sym, max_tokens=2_000))
    if remaining(ctx, budget) > 0:
        ctx += repo.grep(query.keywords, max_hits=20)
    return trim_to_budget(ctx, budget)
```

**权衡**：JIT 比预计算检索慢，且依赖“工具设计得好”；如果模型不知道该 grep 什么，会浪费轮次。因此生产系统通常是混合：稳定规则预加载，动态事实按需取。

---

## 4. 工业 Harness 拆解：dsh / Claude Code / Codex

> 三个系统代表三种哲学：dsh 把压缩做成**可替换的能力缝**；Claude Code 把压缩做成**成本阶梯 + 缓存协议**；Codex 把压缩做成**交接摘要 + 服务端状态**。

### 4.1 dsh（DeepSeek Harness）：事件溯源上的可审计替换

#### （1）架构定位

dsh 的会话是 append-only 事件日志，消息历史从日志派生、从不单独存储。compaction 不是主干，而是一个 **capability seam**：

- Service Definition：`dsh-compaction` 暴露 `ctx.compaction`；
- Service Provider：`dsh-compaction-basic` 等后端；
- Consumer：`dsh-command-compact` 提供用户命令。

换后端不影响上层调用方式。这与 dsh 的“一切皆插件”哲学一致 `B`。

#### （2）三条日志事件 + 一次 surface 替换

压缩写三条只记日志的事件：`compaction/start`、`compaction/summary`、`compaction/end`，记录锁、摘要、被选范围与被遮蔽的 seq，**绝不直接进入消息面**。唯一改到消息面的，是一条带 `surfaceOp: { op: 'replace', startSeq, endSeq }` 的 `user/message` `B`。

```python
async def dsh_compact_if_needed(surface, reason, ctx):
    if reason == "pressure":
        # 先做零 LLM 的工具结果剪枝
        surface = ctx.toolResultPruner.prune(surface)
        if ctx.tokenMeter.count(surface) < ctx.policy.pressure_threshold:
            return surface, None
    # 选出可安全压缩的连续区间；保持 tool_call/tool_result 配对
    rng = select_safe_range(surface, keep_pairs=True)
    if rng is None:
        return surface, None          # 没有安全范围：不写日志、不硬压
    summary = await ctx.compaction.summarize(surface[rng], style="lossy")
    await ctx.log.append([
        {"type": "compaction/start", "range": rng},
        {"type": "compaction/summary", "text": summary,
         "shadowedRange": rng, "shadowedSeqs": rng.seqs,
         "shadowedTokenCount": ctx.tokenMeter.count(surface[rng])},
        {"type": "compaction/end", "range": rng},
    ])
    return surface.replace(rng, summary_msg(summary,
                          surface_op={"op": "replace", **rng})), rng
```

#### （3）pressure vs overflow vs manual

| 触发 | 发起者 | 时机 | 力度 |
|---|---|---|---|
| `pressure` | 自动策略 | `agent/pre-step` 瀑布事件、请求推导前 | 保守；可先剪工具结果，甚至只推进 surface 不总结 |
| `context-overflow` | provider 确认溢出后 | 恢复阶段 | 更激进；一次做有效缩减，把会话救回来 |
| `compactNow` | 用户命令 | 空闲会话 | 不受阈值限制；先写 null turn 标记再总结 |

#### （4）边界与恢复

- 区域边界保证 assistant 的 tool_call 与 tool_result 成对，但不要求保持整个轮次；一个过大轮次里较早闭合的步骤也能被压缩 `B`。
- 压缩后记录 `shadowedRange`、`shadowedSeqs`、`shadowedTokenCount`，可以知道“压掉了多少、压了哪些节点”，原文仍可按 seq 从日志回查。
- 恢复动作只在 surface replacement generation 前进后才返回重试；不是“随便重试”能绕过。
- 硬约束（接口签名、验收标准、密钥名）不会被自动保护——策略只按 surface 范围挑选，不理解业务语义；必须靠“把硬约束放在不易被压的位置”来保证 `B`。

**评价**：dsh 的方案最“可审计”——压缩是日志上的一个可回放操作，不是对历史的破坏。代价是 surface 派生的复杂度与后端实现成本。

### 4.2 Claude Code：三层防线 + 缓存协议

> 证据说明：Claude Code 闭源。以下机制来自 2026-11-22 的源码快照拆解 `B`，文件与行号可复核但无法独立验证；公开 API 层的 Context Editing / Memory Tool 单独标注 `A`。

#### （1）三层防线

| 层 | 机制 | 是否调 LLM | 动作 |
|---|---|---|---|
| ① | `microcompact` | 否 | 把老工具结果清空为占位符 |
| ② | `session memory compaction` | 否 | 按规则直接剪掉旧消息 |
| ③ | `full compact` | 是 | 九段式结构化摘要 + 压缩后重建 |

执行顺序：先试 ①/② 便宜路径，不够再走 ③。`autoCompactIfNeeded()` 优先调用 `trySessionMemoryCompaction()`，成功则直接返回 `B`。

#### （2）microcompact：时间驱动 + 白名单

- 触发不是 token 数，而是时间：`gapThresholdMinutes = 60`，距上条 assistant 消息超过 60 分钟才触发；保留最近 `keepRecent = 5` 个工具结果；配置来自 GrowthBook 键 `tengu_slate_heron`，默认关闭、灰度放量 `B`。
- 设计解释：服务端缓存 TTL（可选 1 小时）过期后必然全量重写前缀，不如先清掉老工具结果缩小重写体积。注意：Anthropic 默认缓存 TTL 是 5 分钟，1 小时是可选档，因此这条解释只在启用长 TTL 时成立。
- 白名单八类工具（见 3.4），自定义 MCP 默认不清理。
- 占位符：`[Old tool result content cleared]`；图片/文档按固定 2,000 token 估算。

```python
def microcompact(messages, state, cfg):
    # 收集可压缩 tool_call_id，并跨轮注册，避免重复处理
    for tid in collect_compactable_tool_ids(messages):
        state.register(tid)
    # 只选“足够旧 + 超出最近窗口”的结果
    victims = state.get_oldest_beyond_threshold(
        trigger=cfg.trigger_threshold,
        keep_recent=cfg.keep_recent)
    if not victims:
        return messages, None
    # 本地 messages 不变；为下一次请求生成服务端缓存遮罩
    edits = create_cache_edits_block(victims)
    notify_cache_break_detector(expected_drop=len(victims))
    return messages, edits
```

#### （3）full compact：九段式 + 重建 + PTL

主流程：`PreCompact hooks → 构造摘要请求（九段式 + 用户/自定义指令；图片先剥离防 PTL）→ 生成摘要（PTL 重试）→ 校验 → 压缩后重建 → SessionStart hooks → PostCompact hooks` `B`。

摘要生成的两个工程细节：

- **草稿纸机制**：模型先写 `<analysis>` 再写 `<summary>`；存储时用正则整段剥掉 `<analysis>`，只留结论。“生成时享受推理红利，存储时只留结论”。
- **无缝续接**：摘要消息前缀 `This session is being continued from a previous conversation...`；有 transcript 时附加“完整记录在 transcriptPath”；自动压缩场景追加“Resume directly — do not acknowledge the summary... as if the break never happened.”

```python
def claude_full_compact(messages, context, cfg):
    pre = snapshot_read_files(context)                 # 压缩前快照
    context.readFileState.clear()
    summary = summarize_with_ptl_retry(messages, cfg)  # 九段式 + PTL
    summary = strip_analysis(summary)
    new_ctx = [system, pinned,
               user_message(wrap_continuation(summary, cfg.transcript_path))]
    new_ctx += create_post_compact_file_attachments(
        pre, max_files=5, per_file=5_000, total=50_000)
    if plan := load_active_plan(context):
        new_ctx.append(plan_attachment(plan))
    if skills := used_skills(context):
        new_ctx += skill_attachments(skills, total=25_000, per_skill=5_000)
    new_ctx += tools_delta(context.tools, history=[])  # 宣告全量工具
    run_hooks("SessionStart"); run_hooks("PostCompact")
    return new_ctx
```

#### （4）子 Agent 与跨会话记忆

Claude Code 2026 的并行层有四类隔离 `C`：

| 机制 | 隔离方式 | 通信 | 适用 |
|---|---|---|---|
| **Subagent** | 同一会话内独立上下文 | 结果摘要返回 parent | 高噪声研究、测试、专门 worker |
| **Dynamic workflow** | Script runtime 协调大量 Agent | Script 聚合 | 大规模审计、迁移、交叉验证 |
| **Agent view** | 独立后台 session | 人监督 | 管理多个独立任务 |
| **Agent team** | 独立 Claude Code 实例 | 共享任务列表 + 直接消息 | 需要互相沟通的复杂任务 |

知识层则包括：`CLAUDE.md` / `.claude/rules/`（路径匹配才加载）/ auto memory / skill 描述启动加载、正文触发加载 / MCP 工具名启动加载、schema 延迟加载 `C`。2026 年新增的 “Dreaming” 是在空闲时回顾历史会话、抽取模式、更新共享记忆 `C`，与 LightMem 的睡眠时巩固同构。

**公开 API 层** `A`：Claude Developer Platform 提供 Context Editing（清理旧工具结果/thinking）与 Memory Tool（文件系统式跨会话记忆）。它们把上述内部机制产品化，Harness 可以直接调用，而不必自己实现。

### 4.3 Codex：Memento 交接摘要

#### （1）触发：90% 窗口 + 两种口径

Codex CLI 的开源实现（`openai/codex`，Rust）`B`：

```rust
pub fn auto_compact_token_limit(&self) -> Option<i64> {
    let context_limit = self.context_window
        .map(|w| (w * 9) / 10);              // 默认 90%
    let config_limit = self.auto_compact_token_limit;
    // 配置只能调低，不能超过 90% 上限
    ...
}
```

两种统计口径：

- `Total`：累计 token 总量，简单直接；
- `BodyAfterPrefix`：只算缓存前缀之后的增量（`active_tokens - prefill_input_tokens`），更精确，避免“缓存前缀很大但实际新增很少”时误触发 `B`。

两个触发点：

1. **Pre-turn / pre-sampling**：处理新用户 turn 前，若超阈值则压缩，`InitialContextInjection::DoNotInject`，下一轮重新注入全部上下文；
2. **Mid-turn**：采样完成后、工具循环中触发，`InitialContextInjection::BeforeLastUserMessage`，把初始上下文（工具定义、环境信息）重新注入到最后一条用户消息之前，让模型能继续当前 turn `B`。

#### （2）本地压缩 vs 服务端压缩

| 模式 | 适用 | 机制 |
|---|---|---|
| **本地压缩** | 非 Codex 模型 / 开源 CLI | 把对话历史 + 压缩 prompt 发给模型，取最后一条 assistant 回复作为摘要；用 `SUMMARY_PREFIX` 包装后作为 user 消息注入替换后的历史 |
| **服务端压缩** | OpenAI Codex 模型 | 调 `responses.compact()`，服务端生成摘要并加密（Fernet blob），下次请求解密 + Handoff prompt `C` |

本地压缩的模板与前缀见 3.2。一个容易忽略的细节：`is_summary_message()` 通过 `SUMMARY_PREFIX` 识别摘要消息，并在下一次压缩的“用户消息列表”中排除它，避免摘要被反复摘要 `B`。

```python
def codex_maybe_compact(session, turn, cfg):
    mode = cfg.auto_compact_scope
    if mode == "Total":
        used = session.total_usage_tokens
    else:  # BodyAfterPrefix
        used = session.total_usage_tokens - session.prefill_input_tokens
    if used < cfg.auto_compact_limit:
        return
    if turn.phase == "pre_turn":
        inject = "DoNotInject"
    else:
        inject = "BeforeLastUserMessage"
    history = session.history
    summary = llm(history + COMPACTION_PROMPT).last_assistant_text
    new_history = [summary_message(SUMMARY_PREFIX + summary)]
    if inject == "BeforeLastUserMessage":
        new_history = reinject_initial_context(new_history, turn)
    session.replace_history(new_history)
```

#### （3）AGENTS.md：每轮重读的稳定层

Codex 每个 turn 重新读取 AGENTS.md 链，根在前、叶在后拼接，整条链默认封顶 32 KiB；因此它“扛得过 compaction”，而一次性贴进对话的约定会被摘要掉 `C`。这与 Claude Code 的 CLAUDE.md 是同一设计：**稳定约束放文件，任务描述放对话**。

### 4.4 横向对比：三种哲学，六条共同规律

| 维度 | dsh | Claude Code | Codex |
|---|---|---|---|
| **状态模型** | append-only 事件日志，surface 派生 | JSONL transcript + 内存消息 | rollout/session + 服务端可选状态 |
| **触发** | pressure / overflow / manual | 有效预算 - 13K；三层降级 | 90% 窗口；pre-turn / mid-turn |
| **廉价层** | `toolResultPruner` + `tokenMeter` | microcompact + session-memory prune | 以摘要为主，重建初始上下文 |
| **摘要结构** | 后端自定义（默认 LLM 摘要） | 九段式 + analysis 草稿 | handoff summary + summary prefix |
| **重建** | surface replace，原文可回查 | 5 文件 + plan + skill + transcript 指针 | 摘要 + 初始上下文重注入 |
| **缓存策略** | 事件回放，天然稳定 | `cache_edits` / 缓存断点 | `BodyAfterPrefix` 口径 |
| **容错** | 无安全范围返回 null | PTL 重试 + 连续失败 3 次熔断 | 本地/服务端双路径 |
| **隔离** | Subagent Provider 可替换 | Subagent / workflow / team | AGENTS.md + 子 Agent |
| **可审计性** | 最强（日志即事实） | 强（transcript 可回查） | 中（服务端摘要加密） |

**六条共同规律**：

1. **先规则后模型**：能零 LLM 解决的，绝不调用 LLM；
2. **压缩单位是区间，不是消息**：保持工具配对、角色交替、因果顺序；
3. **摘要必须结构化**：固定段落/模板，而不是“总结一下”；
4. **压缩后必须重建**：文件、计划、技能、工具定义有权威来源，重注入优于让模型记；
5. **缓存是约束不是优化**：前缀稳定、追加式写入、压缩后 lineage；
6. **失败要熔断**：连续失败、无安全范围、PTL 都要有兜底，不能无限重试。

---

## 5. 多 Agent 系统的上下文管理

### 5.1 五种拓扑与它们的上下文成本

| 拓扑 | 上下文流 | 一致性 | Token 成本 | 代表 |
|---|---|---|---|---|
| **共享黑板** | 所有 Agent 读写同一份结构化状态 | 高（同一视图） | 中（每次都读黑板） | MetaGPT SOP、WhiteBoard |
| **消息传递** | Agent 之间点对点发消息 | 中（易丢失/误解） | 高（N² 通信） | AutoGen、CAMEL |
| **Orchestrator–Worker** | Lead 规划，Worker 独立上下文，只回传摘要 | 中高（靠 handoff 保证） | 高（并行放大） | Anthropic Research、Claude Code Subagent |
| **顺序链** | Worker 依次读文本块，传递累积消息 | 高（顺序因果） | 低（每段短上下文） | Chain-of-Agents |
| **图/DAG** | 节点按拓扑编排，边即消息 | 取决于拓扑 | 可剪枝 | MacNet、AgentPrune |

一个反直觉但重要的结论来自 2504.07303：**共享上下文在噪声鲁棒性与内存扩展性上更好，独立上下文在跨主题查询上有额外开销，且随 Agent 数增加出现“平方级退化”** `A`。这意味着：

- 强耦合、需要一致世界观的任务 → 共享黑板/共享上下文；
- 独立探索、可并行的任务 → 隔离上下文；
- 混合任务 → 共享“目标/计划/产物”，隔离“探索轨迹”。

### 5.2 Anthropic orchestrator–worker：用 token 换并行

Anthropic 的多 Agent 研究系统是当前最完整的公开案例 `A`：

- Lead Agent（Claude Opus 4）分析查询、制定策略、创建子 Agent；
- 子 Agent（Claude Sonnet 4）并行搜索不同方向，充当“智能过滤器”；
- 最终由 Lead 综合。

关键数字：

- 比单 Agent Claude Opus 4 高 **90.2%**（内部研究 eval）；
- 多 Agent 消耗约 **15×** 聊天 token，单 Agent 约 4×；
- 在 BrowseComp 上，三个因素解释 **95%** 性能方差，其中 **token 用量单独解释 80%**；
- 子 Agent 的上下文与主 Agent 隔离，只回传 **1,000–2,000 token** 的浓缩摘要。

```python
def orchestrator_worker(query, lead, spawn, budget):
    plan = lead.plan(query)
    # 计划写入外部记忆，防止主上下文被工具输出撑爆后丢失
    lead.memory.write("plan", plan)
    subtasks = lead.decompose(plan, max_workers=5)
    futures = []
    for t in subtasks:
        env = {
            "objective": t.objective,
            "output_format": t.output_format,
            "tool_guidance": t.tools,
            "boundaries": t.boundaries,        # 明确“不要做什么”
            "parent_plan_ref": plan.id,
        }
        futures.append(spawn(agent=t.agent, context=env,
                             budget=budget // len(subtasks)))
    results = [f.result() for f in futures]
    # 子 Agent 只回传摘要 + artifact 引用，不共享完整轨迹
    return lead.synthesize(query, plan, results)
```

Anthropic 的失败教训同样重要：子 Agent 可能重复工作、留下覆盖缺口、误解任务；因此 prompt 必须写清“目标、输出格式、工具使用边界、绝对不要做什么”，并且要用评测集而不是“看起来能跑”来判断。

### 5.3 Chain-of-Agents：顺序链如何减少单点上下文

CoA 把长文本切成块，每个 Worker 只读一块 + 前一个 Worker 的累积消息，最后一个 Manager 综合 `A`：

```python
def chain_of_agents(document, query, workers, manager):
    chunks = split(document, n=len(workers))
    carry = ""
    for i, (chunk, worker) in enumerate(zip(chunks, workers)):
        carry = worker.read(
            chunk=chunk,
            instruction=query,
            previous=carry,
            role="extract" if i < len(chunks)-1 else "answer")
    return manager.synthesize(query, carry)
```

报告在 QA、摘要、代码补全上相对 RAG / Full-Context / 多 Agent 基线最高提升 10% `A`。它的优势是每个 Agent 的上下文短、因果顺序清晰；劣势是串行延迟，且早期块的错误会沿链传播。

### 5.4 共享 vs 独立：RCI 模型给出的设计判据

2504.07303 用泊松过程建模陈述生成、上下文保留与噪声传播，提出 Response Consistency Index（RCI）`A`。结论可以转成三条工程判据：

1. **内存受限时，共享上下文扩展性更好**：统一内存可以跨主题复用；独立上下文随 Agent 数增长出现平方级退化。
2. **噪声环境下，共享上下文更鲁棒**：一个 Agent 的错误可以被其他 Agent 的信息校正；独立上下文更容易让错误在隔离区内发酵。
3. **跨主题依赖强时，独立上下文更慢**：跨 Agent 查询有额外开销；当查询成本高于搜索成本时，共享更优。

这与 Anthropic 的实践并不矛盾：Anthropic 的任务是“广度优先、可并行、子任务独立”，所以隔离上下文收益大；如果是“强一致、频繁互相修正”的任务，共享黑板更合适。

### 5.5 多 Agent 记忆：G-Memory 与 Collaborative Memory

#### （1）G-Memory：三层图

G-Memory 受组织记忆理论启发，把 MAS 记忆分成三层 `A`：

- **Insight Graph**：跨任务的高层洞见（“这类任务应该先做什么”）；
- **Query Graph**：查询与子任务的关联；
- **Interaction Graph**：具体的 Agent 协作轨迹。

新查询到来时做**双向遍历**：向上取可泛化的 insight，向下取细粒度的 interaction trajectory。实验在 5 个基准、3 个骨干、3 个 MAS 框架上，embodied action 成功率最高 +20.89%，知识 QA 准确率最高 +10.12% `A`。

```python
def gmemory_read(query, hierarchy, budget):
    q = hierarchy.query_graph.match(query)
    insights = hierarchy.insight_graph.upward(q, hops=2)
    traces = hierarchy.interaction_graph.downward(q, hops=2)
    return rerank(insights + traces, query)[:budget]

def gmemory_write(trajectory, hierarchy):
    interaction = hierarchy.interaction_graph.add(trajectory)
    query = hierarchy.query_graph.link(trajectory.query, interaction)
    if trajectory.success:
        hierarchy.insight_graph.add(
            extract_insight(trajectory), source=interaction.id)
```

#### （2）Collaborative Memory：私有/共享 + 权限

Collaborative Memory 面向多用户、多 Agent 场景 `A`：

- **私有记忆**：仅创建者可读；
- **共享记忆**：选择性共享的片段；
- 每条片段带不可变 provenance（贡献 Agent、访问的资源、时间戳）；
- 权限编码为“用户—Agent—资源”的二部图，检索时做回溯权限检查。

```python
def collaborative_read(query, agent, user, graph, budget):
    candidates = vector.search(query, k=50) + graph.search(query, k=50)
    allowed = []
    for frag in candidates:
        if graph.check(user=user, agent=agent,
                       resource=frag.resource, at=now()):
            allowed.append(frag)
    return rerank(allowed, query)[:budget]
```

这解决了一个被忽视的问题：多 Agent 共享记忆不是“把所有人的记忆拼在一起”，而是**带权限与来源的受控知识转移**。

### 5.6 通信剪枝与规模化

#### AgentPrune：剪掉冗余消息

AgentPrune 把多 Agent 通信建模成时空消息图，做一次性剪枝 `A`：

- 在 6 个基准上，以 **$5.6** 的成本达到 SOTA 拓扑 **$43.7** 的效果；
- 集成到现有 MAS 框架，token 减少 **28.1%–72.8%**；
- 同时抵御两类 Agent 攻击（恶意消息注入）。

```python
def agentprune(messages_graph, budget):
    # 节点=Agent/消息，边=时间与依赖关系
    scores = score_edges(messages_graph)          # 冗余度/影响度
    keep = select_topk_edges(scores, budget)
    return messages_graph.subgraph(keep)
```

#### MacNet：1000+ Agent 的 DAG

MacNet 用有向无环图组织 Agent，交互推理按拓扑编排；实验支持 **1000+ Agent**，不规则拓扑优于规则拓扑，整体性能随 Agent 数呈 logistic 增长，并出现“协作涌现”早于传统神经网络涌现的现象 `A`。

规模化的真正瓶颈不是“能不能连 1000 个 Agent”，而是**上下文预算与通信成本**：每个 Agent 都要读一份上下文，N 个 Agent 就是 N 份；没有剪枝与摘要，成本线性甚至平方增长。

### 5.7 失败模式：MAST 的分类与上下文根因

MAST 收集了 **1,600+ 条标注轨迹、7 个主流 MAS 框架**，归纳出 **14 种失败模式、3 大类** `A`：

| 大类 | 典型失败模式 | 上下文根因 | 缓解 |
|---|---|---|---|
| **规格问题** | 任务定义不清、角色边界模糊、验收标准缺失 | 共享上下文里没有“硬约束” | handoff 带 objective/constraints/acceptance |
| **Agent 间错位** | 信息隐瞒、忽略他人输入、步调重复、对话重置、推理-行动不匹配 | 独立上下文导致世界观分叉 | 共享计划/产物；单线程写入；显式同步点 |
| **任务验证/终止** | 过早终止、验证缺失、无限循环 | 压缩后丢失“还剩什么” | 结构化摘要保留 pending tasks；外部 verifier |

这张表可以直接变成多 Agent Harness 的检查清单。最值得强调的两条：

- **信息隐瞒（information withholding）**：子 Agent 知道关键信息但没回传，主 Agent 在不知情下做决策；
- **对话重置（conversation reset）**：上下文压缩/重启后，Agent 忘记之前的约定。

两者都不是“模型不够聪明”，而是**上下文协议设计缺失**。

### 5.8 多 Agent 上下文设计规则

综合 Anthropic、Cognition、MAST 与 G-Memory，可以落成六条规则：

1. **共享目标、计划、产物，不共享完整轨迹。** 轨迹是噪声，产物是信号。
2. **探索隔离，写入单线程。** Cognition 的 2026 总结：多 Agent 可以贡献智能，但写入必须单线程；并行 writer 会做出互相冲突的隐式决策 `A`。
3. **Handoff 必须结构化。** 至少包含 objective、constraints、decisions、artifacts、open questions、provenance。
4. **子 Agent 返回值有预算。** Anthropic 的 1–2K token 摘要是硬约束，不是建议。
5. **每个 Agent 有独立预算。** 主 Agent 预算 ≠ 子 Agent 预算；fan-out 时按任务复杂度分配。
6. **压缩发生在交接边界。** 不要在主 Agent 上下文中间随意压缩；在“任务完成、结果回传”处压缩，语义最干净。

```python
def handoff(parent, child_task, budget):
    return {
        "objective": child_task.objective,          # 要做什么
        "constraints": parent.constraints,          # 不能违反什么
        "decisions": parent.decisions,              # 已定的事，避免重新讨论
        "artifacts": child_task.inputs,             # 文件/URL/handle
        "open_questions": child_task.questions,     # 需要子 Agent 回答的
        "return_format": {
            "max_tokens": 1500,
            "must_include": ["findings", "evidence", "open_questions"],
            "artifacts": "handle only",
        },
        "provenance": parent.run_id,
        "budget": budget,
    }

def distill(child_result, max_tokens=1500):
    # 先结构化，再压缩；不要直接摘要原始轨迹
    return {
        "findings": child_result.findings,
        "evidence": child_result.evidence_refs,
        "decisions": child_result.decisions,
        "open_questions": child_result.open_questions,
        "artifacts": child_result.artifact_handles,
    }
```

---

## 6. 统一参考实现：一个可落地的 Context Manager

### 6.1 组件与数据模型

```
┌────────────────────────────────────────────────────────────┐
│                      Context Manager                       │
│  BudgetAllocator → Selector → Compactor → CacheLayout      │
│         ↑              ↑           ↑            ↑          │
│   TokenMeter     Retriever    MemoryStore    Telemetry     │
│         ↑              ↑           ↑                       │
│   EventLog / Transcript / ArtifactStore / SubagentBroker   │
└────────────────────────────────────────────────────────────┘
```

```python
@dataclass
class ContextItem:
    id: str
    role: str                 # system|user|assistant|tool|summary|note
    kind: str                 # text|tool_call|tool_result|artifact_ref
    content: str
    tokens: int
    pinned: bool = False      # 硬约束/用户原话/验收标准
    reproducible: bool = False  # 能否从权威来源重新取得
    provenance: str = ""      # 来源：文件/URL/run_id/message_id
    created_turn: int = 0

@dataclass
class Surface:
    items: list[ContextItem]
    shadowed: list[tuple[int, int]]   # 被替换的区间，供回查
    generation: int                   # 每次 replace +1
```

### 6.2 预算分配：固定预留 + 加权水位

```python
def allocate_budget(window, max_output, demands, weights):
    # demands: {"system":..., "history":..., "retrieval":..., "memory":...}
    reserve = min(max_output, 20_000)
    budget = window - reserve
    fixed = demands["system"] + demands.get("pinned", 0)
    remaining = max(0, budget - fixed)
    # 加权水位：先按权重分，未用完的再回流
    alloc = {k: 0 for k in demands}
    active = {k: w for k, w in weights.items() if demands.get(k, 0) > 0}
    while remaining > 0 and active:
        total_w = sum(active.values())
        progressed = False
        for k in list(active):
            want = min(demands[k], int(remaining * active[k] / total_w))
            if want > alloc[k]:
                delta = min(want - alloc[k], remaining)
                alloc[k] += delta
                remaining -= delta
                progressed = True
            if alloc[k] >= demands[k]:
                active.pop(k)
        if not progressed:
            break
    return alloc
```

### 6.3 压缩提交：质量门 + 原子替换

压缩不是“生成摘要就完事”，必须过四道门：

```python
def commit_compaction(old: Surface, new: Surface, must_keep: list[str]):
    # 1) 必须真的省了 token（避免“压完更大”）
    if new.tokens >= int(old.tokens * 0.9):
        return Reject("not smaller")
    # 2) 工具配对/角色交替不能被破坏
    if not pairs_intact(new) or not roles_alternate(new):
        return Reject("sequence broken")
    # 3) 不可再生信息必须保留（实体/数字/路径/用户原话）
    if entity_recall(old, new, must_keep) < 0.95:
        return Reject("critical info lost")
    # 4) 原子提交：先写新 surface，再推进 generation
    atomic_write(new)
    new.generation = old.generation + 1
    return Accept(new)
```

**为什么需要质量门**：摘要模型会“自信地漏掉”关键数字或路径；如果没有自动检查，压缩后的任务失败会被误归因为“模型能力”。`must_keep` 可以从任务类型推导：代码任务保留文件路径/函数名/错误码；研究任务保留来源 URL/日期/结论。

### 6.4 记忆的写—管—读

```python
def memory_write(episode):
    for fact in extract_facts(episode):
        candidates = memory.search(fact.subject, fact.relation, k=10)
        op = decide(fact, candidates)   # ADD/UPDATE/DELETE/NOOP
        if op == "ADD":
            memory.insert(fact, provenance=episode.id,
                          valid_from=episode.ts, confidence=fact.confidence)
        elif op == "UPDATE":
            memory.invalidate(candidates[0], valid_to=episode.ts)
            memory.insert(merge(candidates[0], fact),
                          provenance=episode.id, valid_from=episode.ts)
        elif op == "DELETE":
            memory.invalidate(candidates[0], valid_to=episode.ts)
    # 离线：合并同义条目、补链、淘汰低价值记忆
    schedule_consolidation(episode)

def memory_read(query, budget):
    seeds = vector_search(query, k=20) + keyword_search(query, k=20)
    subgraph = expand(seeds, hops=2, valid_at=query.time)
    return rerank(subgraph, query, budget)
```

三条工程规则：

1. **写路径要有 LLM 决策**（ADD/UPDATE/DELETE/NOOP），否则记忆会被重复与过期事实污染；
2. **不删除历史，只失效**（双时态），否则无法回答“当时是什么”；
3. **读路径要混合**：向量召回语义近邻，关键词召回精确实体，图扩展多跳，最后 rerank。

### 6.5 子 Agent 信封与结果蒸馏

```python
def run_subagent(task, parent, budget):
    env = handoff(parent, task, budget)
    child = Agent(system=task.system, context=env, tools=task.tools)
    raw = child.run()
    # 结果蒸馏：结构化字段优先，原始轨迹留在 artifact
    result = distill(raw, max_tokens=env["return_format"]["max_tokens"])
    result["artifact"] = artifact_store.put(raw.transcript)
    return result
```

关键：**父 Agent 不应该看到子 Agent 的完整轨迹**。完整轨迹留给审计/回放，父 Agent 只看结论、证据引用、未决问题。这是“上下文隔离”与“可观测性”的折中。

### 6.6 指标与回放

| 指标 | 定义 | 用途 |
|---|---|---|
| **Task success / token** | 成功率 ÷ 消耗 token | 上下文效率的一阶指标 |
| **Peak tokens** | 单次请求最大输入 token | 触发阈值是否合理 |
| **Cache hit ratio** | `cache_read / (cache_read + input)` | 前缀稳定性 |
| **Compaction survival** | 压缩 N 次后，关键事实/决策的召回率 | 摘要质量 |
| **Handoff fidelity** | 子 Agent 结果中，父 Agent 实际采用的信息比例 | 多 Agent 通信质量 |
| **Retrieval precision@k** | 注入的检索片段中真正被引用的比例 | 检索是否过度 |
| **TTFT / p95 latency** | 首 token 时间 / 95 分位 | 用户体验 |

**回放方法**：从 append-only 事件日志重放一条轨迹，在固定 checkpoint 上重跑压缩器，比较不同策略的 `success/token` 与 `compaction survival`。这比在线 A/B 便宜，也比离线摘要指标更接近真实任务。

---

## 7. 映射到 nuomi：现状与建议

> 本节只针对代码事实；不改变现有架构，不建议一次性重写。

### 7.1 现状（已核实）

| 能力 | 现状 | 位置 |
|---|---|---|
| 发送视图裁剪 | `prune_view`：修复角色交替 → 折叠重复工具输出 → 按 token 预算尾切 → 中段折叠为结构化摘要消息 | `crates/nuomi-core/src/providers/context.rs` |
| 角色/工具配对修复 | `repair_message_sequence` | 同上 |
| Token 估算 | `chars/4` 粗估，`PruneStats` 统计折叠数量 | 同上 |
| 缓存字段 | `Usage.cache_read_tokens / cache_write_tokens`、`ChatRequest.cache_retention`、`cache_scope` | `providers/types.rs` |
| 缓存血缘 | OpenAI `prompt_cache_key`、Anthropic `cache_control` 打点 | `providers/{openai,anthropic}.rs` |
| 会话上下文 | `services/session_context.rs`、`steward/context_usage.rs` | 已有 |

这意味着 nuomi 已经具备“L0/L1 + 尾切 + 折叠摘要”的雏形，不是从零开始。差距主要在**分层策略、质量门、重建、缓存协议、多 Agent 信封**。

### 7.2 建议路线

| 优先级 | 能力 | 落点 | 验收 |
|---|---|---|---|
| **P0** | 真实 token 计量 + 触发策略 | `providers/context.rs` 增加 `TokenMeter`（优先 provider usage，回退 chars/4）与 `should_compact` | 单元测试覆盖阈值、递归守卫、熔断 |
| **P0** | 工具元数据与可遗忘白名单 | `ToolDef` 增加 `reproducible: bool` / `artifact_threshold` | 自定义 MCP 默认不可清理 |
| **P0** | 语义占位符 + 去重 back-reference | `prune_view` 的 `collapse_duplicates` 扩展为“语义一行摘要” | 折叠后仍保留命令/退出码/行数 |
| **P1** | 结构化摘要模板 | 新 `CompactTemplate`（九段式/handoff 可配） | 摘要含用户原话、待办、下一步、transcript 指针 |
| **P1** | 迭代摘要 + PTL 重试 | `compact` 模块按 API turn 分组，失败丢最老组 | 摘要请求自身超长时可恢复 |
| **P1** | 压缩后重建 | 重注入最近文件、plan、skill、工具 delta | 压缩后任务成功率不下降 |
| **P1** | 质量门 + 熔断 | `commit_compaction` 四道门；连续失败 3 次停 | 拒绝“压完更大/丢关键实体”的提交 |
| **P2** | microcompact / 缓存遮罩 | 时间触发 + 可重现工具清理；provider 支持时用 Context Editing | 缓存命中率不下降 |
| **P2** | 子 Agent 信封 | `orchestrator/delegation.rs` 增加 `HandoffEnvelope` 与 `distill` | 父 Agent 只收 ≤1.5K token 摘要 |
| **P2** | 记忆分层 | `MemoryStore` 增加 working/episodic/semantic + 双时态 | 跨会话召回可解释、可失效 |

### 7.3 不建议做的事

1. **不要每轮重写历史来“整理格式”**：会破坏 prompt cache 前缀，成本远高于收益；
2. **不要用统一占位符清空所有工具结果**：语义线索丢失，模型会反复重做；
3. **不要在压缩后只给摘要、不给 transcript 指针**：无法回查的摘要等于不可验证的记忆；
4. **不要让子 Agent 回传完整轨迹**：父上下文会被噪声淹没，违背隔离初衷；
5. **不要把“压缩率”当唯一 KPI**：真正要优化的是 `success / token` 与 `compaction survival`。

---

## 8. 参考文献与证据分级

### 8.1 论文与官方文档（A）

| # | 文献 | 链接 | 支撑内容 |
|---|---|---|---|
| A1 | Chroma, *Context Rot: How Increasing Input Tokens Impacts LLM Performance*, 2025-07 | https://research.trychroma.com/context-rot | 18 模型、194,480 次调用、长度退化 |
| A2 | Modarressi et al., *NoLiMa: Long-Context Evaluation Beyond Literal Matching*, arXiv 2502.05167 | https://arxiv.org/abs/2502.05167 | 32K 处 11/13 模型 <50% 基线 |
| A3 | Tavakoli et al., *BEAM: Beyond a Million Tokens*, ICLR 2026 | https://iclr.cc/virtual/2026/poster/10006595 | 10M token、100 对话、2,000 问 |
| A4 | Hu et al., *MemoryAgentBench*, ICLR 2026, arXiv 2507.05257 | https://arxiv.org/abs/2507.05257 | 增量多轮、四类记忆能力 |
| A5 | Mei et al., *A Survey of Context Engineering for LLMs*, arXiv 2507.13334 | https://arxiv.org/abs/2507.13334 | 1,400+ 论文的分类体系 |
| A6 | Zhang et al., *Agentic Context Engineering (ACE)*, arXiv 2510.04618 | https://arxiv.org/abs/2510.04618 | playbook、delta、+10.6%/+8.6% |
| A7 | Ye et al., *AgentFold*, arXiv 2510.24699 | https://arxiv.org/abs/2510.24699 | 多尺度 folding、36.2/47.3 |
| A8 | Kang et al., *ACON*, arXiv 2510.00615 | https://arxiv.org/abs/2510.00615 | guideline 优化、token -26–54% |
| A9 | *Cognitive Scaffold*, ACL 2026 Long | https://aclanthology.org/2026.acl-long.1170 | 流体上下文 + KG + RFT |
| A10 | Packer et al., *MemGPT*, arXiv 2310.08560 | https://arxiv.org/abs/2310.08560 | 虚拟上下文分页 |
| A11 | Chhikara et al., *Mem0*, arXiv 2504.19413 | https://arxiv.org/abs/2504.19413 | +26%、p95 -91%、token -90% |
| A12 | Rasmussen et al., *Zep*, arXiv 2501.13956 | https://arxiv.org/abs/2501.13956 | 双时态 KG、DMR 94.8% |
| A13 | Xu et al., *A-Mem*, arXiv 2502.12110 | https://arxiv.org/abs/2502.12110 | Zettelkasten 链接演化 |
| A14 | Gutiérrez et al., *HippoRAG 2*, arXiv 2502.14802 | https://arxiv.org/abs/2502.14802 | PPR、关联记忆 +7% |
| A15 | Li et al., *MemOS*, arXiv 2507.03724 | https://arxiv.org/abs/2507.03724 | MemCube、记忆 OS |
| A16 | Fang et al., *LightMem*, ICLR 2026, arXiv 2510.18866 | https://arxiv.org/abs/2510.18866 | 38× token、12.4× 运行时间、+7.7% |
| A17 | Yu et al., *MemAgent*, ICLR 2026 Oral, arXiv 2507.02259 | https://arxiv.org/abs/2507.02259 | 8K→3.5M、<5% 损失 |
| A18 | Zhou et al., *MEM1*, arXiv 2506.15841 | https://arxiv.org/abs/2506.15841 | 3.5× 准确率、3.7× 内存 |
| A19 | Zhang et al., *Recursive Language Models*, arXiv 2512.24601 | https://arxiv.org/abs/2512.24601 | 10M+ token、91.33% BrowseComp-Plus |
| A20 | Lin et al., *Sleep-time Compute*, arXiv 2504.13171 | https://arxiv.org/abs/2504.13171 | 5× 测试时计算、+13%/+18% |
| A21 | Zhang et al., *Chain of Agents*, arXiv 2406.02818 | https://arxiv.org/abs/2406.02818 | 顺序链、最高 +10% |
| A22 | Cemri et al., *Why Do Multi-Agent LLM Systems Fail? (MAST)*, arXiv 2503.13657 | https://arxiv.org/abs/2503.13657 | 1,600+ 轨迹、14 模式 |
| A23 | Zhang et al., *AgentPrune*, arXiv 2410.02506 | https://arxiv.org/abs/2410.02506 | $5.6 vs $43.7、-28.1–72.8% |
| A24 | Qian et al., *MacNet*, arXiv 2406.07155 | https://arxiv.org/abs/2406.07155 | 1000+ Agent、logistic  scaling |
| A25 | Zhang et al., *G-Memory*, arXiv 2506.07398 | https://arxiv.org/abs/2506.07398 | 三层图、+20.89%/+10.12% |
| A26 | Rezazadeh et al., *Collaborative Memory*, arXiv 2505.18279 | https://arxiv.org/abs/2505.18279 | 私有/共享、二部图权限 |
| A27 | Helmi, *Shared vs Separate Context*, arXiv 2504.07303 | https://arxiv.org/abs/2504.07303 | RCI、平方级退化 |
| A28 | Anthropic, *How we built our multi-agent research system*, 2025-06 | https://www.anthropic.com/engineering/built-multi-agent-research-system | 90.2%、15×、80% 方差 |
| A29 | Anthropic, *Effective context engineering for AI agents*, 2025-09 | https://www.anthropic.com/research/effective-context-engineering-for-ai-agents | compaction、note-taking、subagent、JIT |
| A30 | Cognition, *Multi-Agents: What's Actually Working*, 2026-04 | https://cognition.ai/blog/multi-agents-working | 单线程写入、clean-context review |
| A31 | Anthropic, *Context Editing / Memory Tool*（官方文档） | https://docs.claude.com | 公开 API 的上下文编辑与记忆工具 |

### 8.2 源码与工程拆解（B/C）

| # | 来源 | 链接 | 等级 | 用途 |
|---|---|---|---|---|
| B1 | Claude Code Compaction 源码解析（2026-11-22 快照） | https://www.yeyulingfeng.com/a/1397442.html | B | 三层防线、常量、PTL、重建 |
| B2 | Claude Code Microcompact / cache_edits 拆解 | https://blog.csdn.net/lz8slct6l/article/details/162604681 | B | 白名单、时间触发、缓存遮罩 |
| B3 | Claude Code 架构（六层模型） | https://agentway.dev/zh/claudecode/architecture | C | 知识层、并行层、auto memory |
| B4 | Codex 本地压缩源码分析（gist） | https://gist.github.com/sam-saffron-jarvis/30403c1bc5682bf9f69fa00933aad815 | B | 90% 阈值、prompt、summary prefix |
| B5 | Codex Memento 策略分析 | https://60ke.github.io/posts/openai-codex-context-compaction | B | Total/BodyAfterPrefix、触发点 |
| B6 | Codex AGENTS.md 实践分析 | https://aitoolsguidebook.com/zh/articles/codex-agent-out-of-context-on-long-repo | C | 32 KiB 链、每轮重读 |
| B7 | dsh compaction 机制整理 | https://dsh-plugin.org/zh/tutorials/dsh-compaction-explained | B | surface replace、pressure/overflow |
| B8 | 本项目 dsh 源码研究 | `docs/research/deepseek-harness.md` | B | 事件溯源、capability seam |
| B9 | LangChain, *Context Engineering for Agents* | https://blog.langchain.com/context-engineering-for-agents/ | C | Write/Select/Compress/Isolate |

### 8.3 证据边界声明

- 本文对 Claude Code 的常量、文件与行号来自第三方源码快照拆解，**无法独立复核**；引用时保留“据源码拆解”限定。
- Codex 的本地压缩来自开源仓库，服务端压缩（`responses.compact` + Fernet）来自第三方分析，后者标记为 C。
- dsh 的机制来自官方文档的第三方整理与本地源码研究，具体阈值/后端行为以实际版本为准。
- 所有论文数字均为作者报告值，未在统一环境下复现；跨论文比较应谨慎。
- ICLR 2026 / ACL 2026 的 venue 标注以会议页或论文 Comments 为准；未核实到的不强行标注。

---

## 附录：一页速查

```
上下文预算：B = W - min(max_output, 20K) - buffer
压缩顺序：去重/落盘 → 工具结果裁剪 → 中段剪枝 → 结构化摘要 → 重建
压缩单位：连续区间 + 完整 API turn + 工具配对
摘要必留：用户原话、硬约束、错误码、文件路径、待办、下一步、transcript 指针
缓存规则：稳定 system → 稳定 tools → 追加历史 → 新消息；压缩后 lineage
记忆规则：写有决策（ADD/UPDATE/DELETE/NOOP）、读有混合（向量+关键词+图）、历史只失效不删除
多 Agent：共享目标/计划/产物；隔离探索；单线程写入；handoff 带 provenance；子 Agent 回传 ≤1.5K token
评测：success/token、peak tokens、cache hit、compaction survival、handoff fidelity
```


