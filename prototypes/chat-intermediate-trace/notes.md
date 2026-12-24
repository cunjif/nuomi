# 对话中间结果摘要胶囊 / 气泡上方 Timeline Chip 设计说明

> 状态：**已实现** · v1 · 2026-12-24  
> 原型：prototypes/chat-intermediate-trace/index.html  
> 关联需求：把工具调用、模型推理等中间结果摘要收进状态胶囊；模型开始输出后，胶囊让位给悬浮在消息气泡上方的摘要 chip，点击 chip 展开为 timeline 样式的中间结果列表。  
> 确认：2026-12-24 · 用户确认「落盘实现」，按本说明与原型进入 src/ 实施（含后续两次原型微调：减弱悬浮、圆角灰显）

## 1. 设计目标与待确认决策

| 问题 | 草案结论 | 需确认点 |
|---|---|---|
| 中间结果范围 | **模型推理（thought / reasoning）**、**工具调用（tool_call）**、**工具结果（tool_result，含失败）** 三类 | 是否纳入审批等待、白板条目等其它中间事件（暂列非目标） |
| 与现有内联 ToolCard 的关系 | 中间结果**不再以独立 ToolCard 出现在消息流**，全部归并进胶囊 / chip 的 timeline | 确认可替换现有 ToolCard 展示 |
| chip 归属 | 每个 assistant 消息气泡上方一个 chip，包含**紧邻它之前**的一组中间结果；历史回放同样显示 | — |
| 展开方式 | **流内手风琴**：chip 保持视觉悬浮（压住气泡上沿），timeline 面板在 chip 与气泡之间撑开布局 | 不做绝对定位浮层，避免长列表被滚动容器裁切或遮挡气泡 |
| 进行中到输出的交接 | 胶囊 200ms 淡出，同一份中间数据立刻以 chip 形态出现在流式气泡上方，不中断、不丢项 | — |
| 空中间结果 | 纯文本直出的回合不显示 chip（胶囊仍按现有逻辑出现与淡出） | — |

失败工具：工具结果标记错误时节点与徽标使用 state-danger，chip 摘要追加「N 项失败」；回合级失败 / 中断 / 停止仍由既有 TurnNotice 承载，chip 保留已产生的中间项。

## 2. 两种形态

### 2.1 进行中：状态胶囊（升级现有 StatusPill）

示意：

    ● ● ●  🧠 推理中：先定位 ChatStatusPill 的可见性状态机…   3s   ⏹   ⌄
          中间结果 · 推理 2.1s · 工具 1 · 结果 0
          ┌─ 展开后：TraceTimeline（同 §3，紧凑版，最大高度 260px 可滚动） ─┐

- 第一行：保留三点动画、当前状态文案、已用时间、停止按钮、展开按钮。
- 第二行（有中间项后出现）：**摘要计数**，如「中间结果 · 推理 2.1s · 工具 2 · 结果 2」；结果数包含失败项。
- 当前状态文案来自**最新一项中间结果的摘要**（取代现有只取工具名的 chat.status.toolCall 文案）：
  - 推理中：「🧠 推理中：{推理摘要前 30 字}」；完成：「🧠 思考完成 · 2.1s」
  - 工具调用中：「🔧 调用 read_file（ChatStatusPill.tsx）…」；完成：「🔧 已调用 read_file（ChatStatusPill.tsx）」
  - 工具结果：「📦 工具结果：{首行摘要}」；失败：「⚠️ 工具失败：{首行摘要}」
  - 无中间信号时的初始 / stillWorking 文案沿用现有 chat.status.pill.initial / stillWorking。
- 展开区域由原来的纯文本历史列表替换为 **TraceTimeline**（见 §3），实时追加，正在运行项带脉冲节点。
- 保留既有行为：300ms 展示延迟、10s 信号超时降级、首 token 淡出、停止 / 错误即时消失（spec 5.8.1）；胶囊展开状态仅在本回合内记忆。

### 2.2 模型开始输出：气泡上方摘要 chip

示意：

            ╭────────────────────────────────────────────╮
            │ ✦ 已思考 4.2s · 2 次工具调用 · 1 项失败  ⌄ │  ← chip 悬浮，压住气泡上沿
            ╰────────────────────────────────────────────╯
            ┌────────────────────────────────────────────┐
            │ 问题出在可见性状态机的竞态：                │
            │ ...                                        │
            └────────────────────────────────────────────┘

- chip 位于 assistant 气泡左上方：margin-left 10px、margin-bottom -7px，高度 24px；**全圆角胶囊形（999px）**，灰显弱化——文字/图标用 ink-muted、底色为 70% raised + surface 混合、边框 30% muted、仅保留极轻投影（0 1px 2px，5%），hover / 展开才轻微提亮到正文色，避免与主消息气泡抢注意力。带 trace 的气泡 padding-top 12px，文字不被遮挡。
- 折叠摘要文案（i18n 拼接）：
  - 仅推理：「已思考 4.2s」（进行中为「思考中…」）
  - 仅工具：「已调用 3 次工具」（进行中为「已调用 2 次工具 · 进行中」）
  - 混合：「已思考 4.2s · 3 次工具调用」
  - 有失败：追加「· 1 项失败」（danger 色文字）
  - 有任何项仍在运行：前导圆点脉冲；全部完成：前导 ✦ 图标；失败同时有文字说明，不靠颜色单独表达。
- 点击 chip 在 chip 与气泡之间展开 TraceTimeline 面板（role="region"，标题行「中间过程 · 6 项 · 总用时 5.0s」）；再点 chip、按 Esc 或点击外部收起。
- 流式输出过程中即可点开实时观看；回合完成、历史重载后 chip 与 timeline 形态一致。
- 多个 chip 面板同一时刻最多展开一个（历史消息与当前消息互斥）。

## 3. Timeline 规格

示意：

      ✦   推理      思考 2.1s                            2.1s  ⌄
          先定位 ChatStatusPill 的可见性状态机：检查 streamActive 与 firstTokenRef 的交互…
      │   （点击条目展开完整推理正文）
      ▣   工具调用  read_file · ChatStatusPill.tsx       0.4s  ⌄
          {"path":"src/features/chat/ChatStatusPill.tsx","limit":120}
      │
      ✓   工具结果  读取 120 行 · 6.4 KB                 0.3s  ⌄
          L1: import type { ReactNode } from "react";
      │
      ⚠   工具结果  exec_command · 退出码 1              1.2s  ⌄
          stderr: error TS2322: Type 'number' is not assignable...

| 元素 | 规则 |
|---|---|
| 轨道 | 左侧 1px 虚线竖线贯穿相邻节点；节点为 18px 圆形，底色 surface-overlay，描边随类型 |
| 节点颜色 | 推理 = ink-accent；工具调用 = ink；工具结果 = ok；失败 = danger；运行中节点带脉冲外圈 |
| 类型徽标 | 手绘虚线小标签：推理（accent）、工具调用（ink）、工具结果（ok）、失败条目（danger） |
| 标题行 | 原生 button（aria-expanded）：类型徽标 + 标题 + 右对齐耗时（mono 10.5px）+ chevron；整行可聚焦、可点击 |
| 标题规则 | 推理：「思考 2.1s」；工具调用：「{tool} · {target}」；工具结果：「{首行摘要}」；失败显示错误首行 |
| 摘要预览 | 1–2 行截断（line-clamp 2）：推理为正文摘要；工具调用为压缩后的参数 JSON；工具结果为输出首行；运行中写「正在思考… / 正在执行…」 |
| 耗时 | 完成项显示时长；运行项显示「运行中」+ 脉冲。tool_result 通常 0.1–1s |
| 展开详情 | 点击标题行展开：推理为完整文本（pre-wrap）；工具调用为格式化 JSON；工具结果为完整文本（mono、可滚）。底色 surface-overlay、虚线边框、手绘圆角、max-height 220px |
| 面板 | surface-raised、divider 描边、手绘圆角 10px 4px 12px 6px、手绘偏移阴影 + 柔和投影；最大宽度 540px、最大高度 360px（超出内部滚动）；animate-draw-in 180ms |
| 紧凑版 | 胶囊内展开使用同一组件，间距与字号略收紧，最大高度 260px |
| 动效 | 只动 transform / opacity：面板 draw-in，chip / 胶囊 fade 200ms，chevron 旋转 180deg；prefers-reduced-motion 下停用脉冲与动画 |

## 4. 状态机与边界

| 阶段 | 胶囊 | chip / 气泡 | 说明 |
|---|---|---|---|
| 回合开始，尚无中间项 | 显示「🤔 正在思考…」+ 计时 | 无 | 现有初始态 |
| 出现推理 / 工具调用 | 当前摘要 + 计数行 + 可展开 timeline | 无 | items 增量更新，运行项脉冲 |
| 工具结果返回 | 当前摘要切到「工具结果：…」或「⚠️ 工具失败：…」 | 无 | 失败项 error=true |
| 首个输出 token | 200ms 淡出并卸载 | 流式气泡出现，chip 同步 draw-in 在其上方 | 同一份 items 交接，不丢项 |
| 继续流式输出 | 无 | chip 可按摘要折叠；点开可看完整 timeline | 若仍有运行项则继续脉冲 |
| 回合完成 | 无 | chip 保留；历史重载后同样按分组规则显示 | 最终消息落库后由持久事件重算，结果与实时一致，避免闪现 |
| 用户停止 | 立即隐藏（既有行为） | 已出现的 chip 保留已产生项；未展开则维持折叠；底部 TurnNotice「已停止」 | 未产生输出时无 chip |
| 后台失败 / 中断 | 隐藏 | 已收到的部分回复气泡保留 chip；TurnNotice 承载失败信息 | 工具失败项与回合失败分开表达 |
| 无中间结果 | 正常显示与淡出 | 不显示 chip | 纯文本回合体验不变 |

分组规则（traceModel 纯函数）：

1. 按 seq 顺序遍历事件（实时流为 entries，历史为 listEvents 结果）。
2. 维护中间缓冲：thought / tool_call / tool_result 依次入缓冲；user 消息清空缓冲（不产生 chip）。
3. 遇到 assistant 消息：把当前缓冲作为该气泡的 items 并清空缓冲；缓冲为空则该气泡无 chip。
4. 回合结束时仍留在缓冲的中间项（尚无 assistant 消息落库）归属当前流式气泡；若最终没有回复，则丢弃并将工具失败留给 TurnNotice。
5. 实时与持久路径共用同一 TraceItem 结构与摘要函数；组件只消费 items，不关心来源。

数据依赖（现状差距，实施时需补齐）：

- 当前 ChatEntry 仅 message / tool_call / tool_result；toEntries 忽略 thought 事件。需在 useSessionStream 增加 thought 解析（payload: content / summary / duration_ms）。
- 后端 events 目前未持久化 reasoning / thought 事件，也未见 reasoning 流式增量转发；需在 facade / provider 层把 Anthropic thinking 块、OpenAI 兼容 reasoning_content 采集为 thought 事件并支持 live 推送，或由现有流事件扩展，再按上述分组展示。
- 工具结果失败标记需结构化（payload 增加 ok / is_error 或退出码字段）；若暂缺则历史项无法区分失败，降级为普通工具结果，live 原型按 error=true 演示。

## 5. 键盘与可达性

- chip 为原生 button，带 aria-expanded / aria-controls；Enter / Space 切换；焦点环 2px accent、offset 2px。
- capsule 展开按钮与现有一致，保留 aria-label「展开状态详情 / 收起状态详情」。
- timeline 条目标题行均为原生 button，带 aria-expanded；Tab 顺序自然，额外支持 ↑ / ↓ 在同级条目标题间移动焦点，Home / End 首尾。
- Esc：关闭当前展开的 timeline 面板（chip 或胶囊）并把焦点归还触发的 chip / 展开按钮。
- 点击面板与 chip 之外的区域关闭展开面板；展开面板不夺走焦点。
- 摘要计数与失败数使用文字而非纯颜色；状态变化通过 aria-live="polite" 的胶囊当前文案播报；图标均为 aria-hidden。
- prefers-reduced-motion: reduce 时禁用脉冲、draw-in、chevron 过渡，仅保留即时显隐。

## 6. i18n 文案键（新增，zh-CN / en 同键）

| 键 | zh-CN 示例 |
|---|---|
| chat.trace.chip.reasoned | 已思考 {{duration}} |
| chat.trace.chip.reasoning | 思考中… |
| chat.trace.chip.tools | 已调用 {{count}} 次工具 |
| chat.trace.chip.toolsRunning | 已调用 {{count}} 次工具 · 进行中 |
| chat.trace.chip.reasonedAndTools | 已思考 {{duration}} · {{count}} 次工具调用 |
| chat.trace.chip.failures | {{count}} 项失败 |
| chat.trace.chip.expand / collapse | 展开中间结果轨迹 / 收起中间结果轨迹 |
| chat.trace.panel.title / meta | 中间过程 / {{count}} 项 · 总用时 {{duration}} |
| chat.trace.kind.reasoning / toolCall / toolResult / failure | 推理 / 工具调用 / 工具结果 / 失败 |
| chat.trace.pill.summary | 中间结果 · 推理 {{duration}} · 工具 {{tools}} · 结果 {{results}} |
| chat.trace.status.reasoningRunning / reasoningDone | 🧠 推理中：{{summary}} / 🧠 思考完成 · {{duration}} |
| chat.trace.status.toolRunning / toolDone | 🔧 调用 {{tool}}… / 🔧 已调用 {{tool}} |
| chat.trace.status.toolResult / toolFailed | 📦 工具结果：{{summary}} / ⚠️ 工具失败：{{summary}} |
| chat.trace.status.running / thinking | 运行中 / 正在思考… |
| chat.trace.item.thinking | 思考 {{duration}} |
| chat.trace.item.running | 运行中 |

## 7. 原型演示指南

打开 prototypes/chat-intermediate-trace/index.html（双击即可，无网络依赖）：

1. 默认是「标准回合」：点击顶部「▶ 播放本轮」。先看状态胶囊出现当前摘要、计数行与计时；点击胶囊的 ⌄ 可在进行中展开 timeline；随时可点停止。
2. 模型开始输出时（胶囊 200ms 淡出后），assistant 流式气泡上方出现摘要 chip：先折叠显示「已思考 … · 2 次工具调用」，点击 chip 在其与气泡之间展开 timeline；再点收起。
3. 点击 timeline 任一条目标题行展开详情（推理全文 / 工具参数 JSON / 工具结果全文），支持键盘 ↑↓ 移动、Enter 展开、Esc 关闭并归还焦点；点击外部收起。
4. 切换场景验证边界：「仅推理」「仅工具（含失败命令）」「长列表（滚动）」「纯文本（无中间结果）」；「速度」可在 1× / 2× / 4× 间切换。
5. 历史消息中的 chip 同样可点击展开，与当前回合的 chip 互斥；点击「↺ 重置」回到初始。
6. 右上角切换五套主题（纸白 / 黑板 / 网格 / 电纸 / 高对比），以及窗口变窄时的滚动表现。

## 8. 实现落点（确认后实施）

- 新增：
  - src/features/chat/traceModel.ts — TraceItem 类型、事件分组纯函数、摘要（chip/pill）与耗时格式化
  - src/features/chat/TraceTimeline.tsx — timeline 组件（面板 / 紧凑版、条目展开、↑↓ Home End、失败节点）
  - src/features/chat/TraceChip.tsx — 悬浮摘要 chip 与展开面板状态、外部点击 / Esc
- 修改：
  - src/features/chat/useSessionStream.ts — ChatEntry 增加 thought；toEntries 解析 thought；实时缓冲同样产出项
  - src/features/chat/StatusPill.tsx、ChatStatusPill.tsx — 接收 items、摘要计数行、展开区改为 TraceTimeline，保留 5.8.1 可见性机制
  - src/features/chat/MessageList.tsx、Bubble.tsx — assistant 气泡渲染 TraceChip；中间项不再渲染为独立 ToolCard；分组逻辑接线
  - src/i18n/locales/zh-CN.json、en.json — 新增 chat.trace.* 键
  - crates/nuomi-core（facade / providers / store / live 事件）— thought 事件采集、持久化、live 推送与工具失败结构化字段
  - principle.md — 实现完成后补写机制原理（分组归属、胶囊→chip 交接、timeline 可访问性）
- 测试：traceModel 分组/摘要/历史与实时一致性单测；TraceTimeline / TraceChip 组件测试（aria、键盘、互斥、失败态）；ChatView 交接（首 token 时胶囊淡出、chip 出现、不丢项）；StatusPill 回归保留既有用例并新增摘要计数与 timeline；Rust 侧 thought 事件持久化与 live 测试。

## 9. 非目标

- 不改动运行状态机、审批流、白板、消息队列与 rollback 语义。
- 不把回合级错误 / 中断 / 停止文案并入 timeline（仍由 TurnNotice 承担）。
- 不改变现有聊天工具栏、引用、BTW、来源证据、HTML 预览等交互。
- 不修改已发布 migration；不引入新的 UI 依赖或网络请求。
- 原型仅覆盖单聊气泡；群聊 / 后台 / 定时会话的 chip 一致性在确认后按同一组件评估接入。

---

## 10. 实施记录（2026-12-24）

确认：2026-12-24 · 用户确认「落盘实现」；原型视觉微调「悬浮效果减弱一些」「边框圆润一点，灰显」均按最终版实现。

### 实际落点

- 新增：
  - `src/features/chat/traceModel.ts` — TraceItem 归一化、tool_call/tool_result 按 callId/工具名/顺序配对、未完成调用标记 running、chip/pill 摘要统计、buildChatRows 分组（assistant 气泡归属 + 尾部 orphan/suppressTrailingTrace）
  - `src/features/chat/TraceTimeline.tsx` — 共享 timeline（类型徽标、节点/连线、摘要预览、条目展开详情、↑↓/Home/End、失败态）
  - `src/features/chat/TraceChip.tsx` — 全圆角灰显摘要 chip（`rounded-full`、muted 文字/边框/浅底）与展开面板（`data-testid="trace-panel"`）
- 修改：
  - `src/features/chat/StatusPill.tsx` — 新增可选 `traceItems`：摘要计数行（`chat.trace.pill.summary`）+ 展开区域改为紧凑 TraceTimeline；群聊不传该 prop 时保持原历史条目列表
  - `src/features/chat/ChatStatusPill.tsx` — 采集回合内新到的 thought / tool_call / tool_result，通过 traceModel 计算摘要；当前状态文案改为最新中间项摘要，保留 300ms 延迟、10s 降级、首 token 淡出、停止/错误隐藏
  - `src/features/chat/useSessionStream.ts` — ChatEntry 支持 `thought` + callId/error/durationMs/summary；toEntries 解析 persisted thought 与 tool_result 失败字段；live 支持 `session.thought` / `thought`、tool.call/tool.result 携带工具名、call id 与 ok:false
  - `src/features/chat/MessageList.tsx` — 用 buildChatRows 渲染：中间项归属 assistant 气泡，不再平铺 ToolCard；旧消息/孤儿中间项渲染独立 TraceChip；维护单一 openTraceId（chip 互斥展开、外部点击与 Esc 收起并归还焦点）；窗口化列表按 rows 计数
  - `src/features/chat/Bubble.tsx` — assistant 气泡接收 trace，TraceChip 内联在气泡上方（带 trace 时气泡 pt-3，chip -mb-[7px] 轻压上沿）；无 trace 的消息保持原 DOM 结构（工具栏/角色间距回归稳定）
  - `src/features/chat/ChatView.tsx` — 传入 suppressTrailingTrace（pending 或 Terminal TurnNotice 时由胶囊/TurnNotice 持有尾部中间项）
  - `src/i18n/locales/zh-CN.json / en.json` — 新增 `chat.trace.*` 命名空间（chip/pill/panel/timeline/status）
  - `crates/nuomi-core/src/providers/{types,openai,anthropic,fake}.rs` — `StreamEvent::ReasoningDelta`；`ChatMessage` 增 `reasoning` / `reasoning_duration_ms` / `tool_error`（serde skip 保持旧 payload 形状）；OpenAI 兼容解析 `delta.reasoning_content` / `delta.reasoning`，Anthropic 解析 `thinking_delta.thinking`；FakeLlm 可注入 reasoning 供测试
  - `crates/nuomi-core/src/plugins/loop_engine.rs` — `with_reasoning_callback` 转发实时推理；`stream_once` 累积 reasoning 并测思考时长，挂到对应 assistant ChatMessage；拒绝/截断/`Err`/executor 失败的工具结果标 `tool_error = Some(true)`，成功标 `Some(false)`
  - `crates/nuomi-core/src/facade.rs` — live `session.thought` 事件桥；持久化时在 assistant 的 `tool_call` / `message` 之前写 `thought` 事件（content + duration_ms），`tool_call` payload 增 `call_id`，失败 `tool_result` payload 增 `ok: false`；`session.thought` live 载荷 `{sessionId, content}`
  - `crates/nuomi-core/src/{adapters/cli,orchestrator/group_chat,services/ai_commit_service,services/editor_qa,services/side_question,steward/llm_loop}.rs` — `StreamEvent::ReasoningDelta` 忽略分支（这些链路不展示推理）
  - 测试新增：traceModel.test.ts（9 例）、TraceChip.test.tsx（6 例）、ChatTraceIntegration.test.tsx（2 例：live 胶囊→chip 交接、thought 增量合并）；更新 ChatStatusPill.test.tsx（+1 例胶囊 timeline）与 ChatView.test.tsx 历史分组 chip 用例；Rust 侧 openai/anthropic helper 测试、loop_engine reasoning 回调与消息挂载测试、facade thought/`ok:false` 持久化测试

### 与原型 / 说明的偏差

- 生产 chip 不保留阴影（比原型「极轻投影」更收），保留全圆角、muted 文字/边框与浅混合底；悬浮感主要通过 -mb-[7px] 轻压气泡上沿实现。
- chip 面板展开态由 MessageList 单一 `openTraceId` 控制（跨历史/当前消息互斥）；关闭后条目详情展开态不跨开合保留（原型同样在重挂载后复位）。
- 推理来源已全链路接通：provider 流出 `ReasoningDelta` → loop engine `with_reasoning_callback` → facade live `session.thought`（前端把连续增量合并成一个 reasoning 项）→ assistant ChatMessage 携带 reasoning 后由 facade 持久化为 `thought` 事件（含 duration_ms）。注意：非流式 `complete` 路径未采集 reasoning（正常对话走 `stream`）；思考时长按首个 ReasoningDelta 到首个 TextDelta/Completed 墙钟测量，可能因网络/模型停顿略有偏差；无时长的 reasoning（如仅 live 未落库）显示「已思考 / 思考」而不显示秒数。
- 工具失败结构化已落地：loop engine 对拒绝/截断/`Err`/executor 失败结果标 `tool_error`，facade 仅失败时写 `ok: false`；成功保持旧 payload 不增字段。历史重载与 live 都能显示失败徽标与「N 项失败」。
- 工具循环中的空 content 中间 assistant 消息不渲染为气泡，`buildChatRows` 跳过它并把前后中间项继续累积到最终回答气泡；`tool_call` payload 增 `call_id` 以便历史重载按 callId 配对工具结果。

### 验证

- 前端：`pnpm typecheck` 通过；`pnpm lint` 通过；新增/相关定向测试 traceModel + TraceChip + ChatStatusPill + StatusPill + ChatTraceIntegration + ChatView 共 6 文件 61 例通过；全量 `pnpm test` 147 文件仅既有 MarkdownView 50ms 性能预算在并行负载下偶发（单文件隔离 7 例全过）。
- Rust：`cargo check -p nuomi-core --all-targets`、`cargo clippy -p nuomi-core --all-targets -- -D warnings`、`cargo fmt --all -- --check` 通过；`providers::openai`（6）、`providers::anthropic`（6）、`plugins::loop_engine::tests`（30）、`facade::tests`（18）、`services::editor_qa`（5）、`services::side_question`（15）、`adapters::cli`（34）、`provider_protocols` 集成测试（11）全部通过；新增 reasoning 回调/挂载、facade thought+ok:false 持久化与 provider 解析测试。

