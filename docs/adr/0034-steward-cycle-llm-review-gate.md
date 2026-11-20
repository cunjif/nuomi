# ADR 0034: steward cycle 的 LLM Review Gate 接链（C1）

- **状态**: Accepted（实施收官 2026-11-20：C1-1 评审步骤接入 ✓ / C1-2 Gate 呈现增强 ✓ / C1-3 skip 路径用例 ✓——提交 53fc260；三决策点按推荐落地：provider 经 materialize default、Reject 保守附加、失败 Defer 不阻断）
  - **实现记录**: cycle.rs 新 `run_llm_review`（Verify advance 后、run_gate 前调——**失败 warn 降级不阻断**）：materialize（`team_runner::materialize` 复用，**default provider None → 全体 skip**）→ LlmReviewGate::new(provider, 16, 8) → pending_review artifacts × ReviewProposal（content=artifact.content 全文、diff_text=diff_preview）→ verdict/reason 写回 artifact content 的 `llm_review` 字段（直接 SQL UPDATE content_json——steward repo 无 content 更新接口，spawn_blocking 内直写）+ `steward.llm_review_completed` 事件（6 参签名含 now_ms）；user_profile 走 PreferenceService::snapshot_flattened（spawn_blocking 输出**必须 unwrap_or_default**——spawn_blocking().await 是 Result<Vec,JoinError> 非 Vec）；run_gate 的 awaiting_user_approval JSON 加 `llm_review` 段（list_artifacts_by_status 聚合 review 汇总数组）
- **日期**: 2026-11-20
- **决策者**: user + core-engineer
- **依赖**: P2-M（LlmReviewGate 组件交付）、ADR-0023（steward 审批式提案/IdleProposalConfig）、SPEC harness-kernel-v1 L87（GEPA 严格复现范围外——本 ADR 是 LLM-as-judge 的第一段落地）

## 背景

P2-M 交付的 `LlmReviewGate`（两段评审 + Defer 安全默认 + 首行标记协议 + 拒绝原因内存环）组件就位但**生产构造点为零**——"自动反思→评审→写回"链是 SPEC 路线图项。**接链缺口已勘察定位**：

- **evolution 侧已消费**：`evaluator.rs` Track 3 已消费 ReviewGate（ReviewProposal 三要素构造 + verdict 三分支映射 Track3Result）——组件不是死的。
- **steward 侧缺口**：steward cycle 的 Verify 阶段产出 Verification artifact（`pending_review` 状态）后**直接进 Gate 阶段**（`run_gate` 记录 "awaiting_user_approval"），由用户经 K-Steward-7（`steward_resolve_gate`）审批——**Verify→Gate 之间无机器预审**，用户面对未经 LLM 评审的原始 artifact。

**C1 定位**：在 Verify→Gate 之间插入 LlmReviewGate 评审（机器预审），评审意见**附加到 Gate 输入**增强用户审批决策质量——**不替代 K-Steward-7 用户裁决权**（保守方向，与 SPEC 路线图的"Pareto 严格复现"保持距离）。

## 待定夺的决策点

### 决策点 1：评审 provider 来源

steward cycle 的 LLM 调用走 dev team 角色（designer），而 `LlmReviewGate` 构造需要显式 provider 实例（P2-M 无 Default——设计决定）。三个选项：

- **A. steward cycle 内构造**：`run_gate` 前从 secrets 构造 provider（与 run_phase_timed 的 secrets 参数同源）——评审独立于 dev team 的 designer role 调用（评审不与开发角色混用同一 LLM 会话）。
- **B. dev team designer role 评审**：Verify 阶段把评审任务派给 dev team（与 design/develop 同管道）——评审成为 Test 阶段的一部分。缺点：开发者评审自己产出（既当运动员又当裁判）。
- **C. 配置注入**：评审 provider 从 app_settings/agent_profiles 读取（用户可配置评审用哪个 agent profile）——最灵活但配置面扩大。

**推荐 A**（评审独立性最好，构造路径与 phase secrets 同源）。

### 决策点 2：Reject 语义

- **A. 保守（推荐）**：Reject 只在 artifact 记录 LLM 评审意见（verdict/reason 写入 artifact content 或独立评审记录），Gate 呈现时用户可见"LLM 评审拒绝 + 原因"——**用户裁决权不变**。Defer/Approve 同理附加意见。
- **B. 激进**：Reject 自动将 artifact 状态改为 rejected 并跳过 Gate（cycle 直接 fail 或回 Develop 重做）——机器裁决改变流程，与"增强用户决策"定位冲突，且 K-Steward-7 尚未完整实现（ArtifactMerger placeholder），流程改动风险大。

**推荐 A**（Gate 阶段本来就等用户——LLM 意见是给用户的输入）。

### 决策点 3：评审对象与失败策略

- 评审对象：Verify 阶段产出的全部 `pending_review` artifact（每个 artifact 一次评审调用——cycle 内 artifact 数量有限）。
- 失败策略：评审调用失败（provider 错误/超时）→ 该 artifact 标记 Defer（照常进 Gate）——**评审失败不阻断 cycle**（与 P2-M "失败降级"原则一致）。

## 分期

- **C1-1 评审步骤接入**：cycle.rs 新增 `run_llm_review`（Verify→Gate 之间）——取 pending_review artifacts → 构造 ReviewProposal → LlmReviewGate.review → verdict+reason 写入 artifact（新增 artifact 或更新 content 的 review 字段）+ 事件发布（`steward.llm_review_completed`）。
- **C1-2 Gate 呈现增强**：`run_gate` 的 awaiting_user_approval JSON 加 llm_review 段（verdict/reason 汇总）——K-Steward-7 的 `steward_resolve_gate` 响应体自然携带。
- **C1-3 测试与文档**：评审调用失败→Defer 降级用例/Approve 与 Reject 两种 verdict 的 artifact 记录用例/editor-plugins 无关（steward 域）；principle 沉淀。

## 影响

- **正面**：用户 Gate 审批获得 LLM 预审意见（决策质量增强）；LlmReviewGate 从"组件交付"变"生产接线"；SPEC 路线图 LLM-as-judge 第一段落地。
- **负面**：cycle 增加 LLM 调用成本（每 artifact 一次 judge 调用）；评审 provider 构造引入 secrets 依赖路径。
- **风险**：评审 provider 的可用性（Fake provider 测试覆盖，生产 provider 与 dev team 同 secrets 体系）。

## 不做

- 不替代 K-Steward-7 用户裁决权（Gate 权威不变）。
- 不做 Pareto 前沿/多候选排序（GEPA 严格复现仍是路线图项）。
- 不改 evolution 侧既有 Track 3 消费（evaluator 已接线）。
