# ADR 0047: BTW 只读旁问 + mid-turn steer

- **状态**: Accepted（2026-12-09 用户确认；P0 + P1 + P2 全部落地：多轮追问 / 转为正式消息 / 派为后台任务 / 群聊轮次边界 steer / Codex resume 前缀；CLI steer 按决策保持排队）
- **日期**: 2026-12-09
- **决策者**: user + conductor
- **前置**: ADR-0012（CLI 会话句柄）、ADR-0015（消息队列）、ADR-0029/0030（任务派发）、ADR-0043（缓存谱系）、ADR-0045（统一工具面 + 注解）
- **关联代码**: `plugins/loop_engine.rs`（双队列）、`facade.rs`（turn 装配/持久化）、`steward/{kernel,llm_loop}.rs`、`adapters/cli.rs`、`tools/annotations.rs`

## 背景

用户诉求：在 **RoleAgent 对话**与**管家（Steward）对话**中，长任务进行时能"顺便问一句"（BTW）——不打断主轮次、不污染主对话历史。同时希望忙碌时的插话能真正改变方向（steer），而不是只能排队。

### 业界调研（2026-12 联网）

| 产品 | BTW 语义 | 关键实现 |
|---|---|---|
| Claude Code `/btw` | 旁问：与主轮次并行、**问答永不进历史**、无工具、单轮（重放最近 20 条侧问交换）、复用主对话 prompt cache、按 `f` fork 成带工具 subagent | `maxTurns:1` + `canUseTool` 一律 deny + `skipCacheWrite` |
| Hermes `/btw` | cache-parity fork：继承父会话快照 + 同 system prompt、持久化完全分离、工具全禁、可配更便宜的 auxiliary 模型、agent 忙时也能调 | `busy_policy="dispatch"` |
| opencode `/btw` | 用当前模型 + 会话上下文回答，**不写进对话** | Enter=steer / Ctrl+X Enter=queue |
| Cursor side chat | `/btw` 是**持久** side chat（可追问、可 @ 回主线）——与 Claude Code 同名不同义 | — |
| Codex `turn/steer` | 注入必须带 `expectedTurnId`；模型流式中用 Drain 模式（保留已完成项、丢弃未完成项） | — |
| Pi | steer = 工具批次执行完之后、下次 LLM 调用之前；followUp = 自然停止后；两队列默认 **one-at-a-time** | nuomi LoopEngine 已照抄 |
| Kimi | `steerBuffer` 在 `beforeStep` 边界 flush | — |

**两条硬约束**（决定注入点）：① `tool_result` 必须紧随其 `tool_use`，其间禁止插入常规消息（否则 provider 直接 400/422）；② 已发出的 model request 不可修改，插话只能影响**下一次**请求。

### nuomi 现状

| 语义 | 现状 | 位置 |
|---|---|---|
| Queue | ✅ | `message_queue` + `sessions.agent_busy` + `process_queue`（`commands.rs:794-970`） |
| Stop | ✅ | `impl_stop_conversation` → `session_cancels`（`commands.rs:6618`、`:173`） |
| Steer | ⚠️ 引擎有、**未接线** | `LoopEngine::push_steering/push_follow_up`（`loop_engine.rs:519-533`；排空点 `:829-843`、`:1090-1098`），但 engine 在 `facade::run_turn` 内每 turn 新建（`facade.rs:963+`），无会话级句柄 |
| **BTW** | ❌ | 本 ADR |

关键事实：

1. **历史重建是白名单** → 天然可隔离。`rebuild_history` 只认 `message`/`tool_result`（`facade.rs:1667`）；`steward_timeline` 只认 4 类 `steward.*`（`kernel.rs:296-300`）。新增 `btw` / `steward.btw` 事件自动不入模型历史。
2. **两个 surface 快照完整度不同**：管家 `steward.message_received` 在进 loop 前落事件、`tool_call`/`tool_result` 在 loop 中实时落（`kernel.rs:471`、`llm_loop.rs:630+`）；RoleAgent 对话的 user message 与工具轮**都在 turn 结束后才 persist**（`facade.rs:1105-1140`）→ 中途旁问从 events 读不到"正在处理什么"。
3. **CLI 绑定角色**：`CliAgentClient` 每次 `stream` spawn 子进程、全量 `compose_prompt`、**无禁用工具手段**，传 `external_session_id` 会 `--resume` 主会话（`adapters/cli.rs:234-285`、`:505-560`）。
4. **只读元数据已存在**：`ToolAnnotations { read_only, destructive, idempotent, open_world, source }`（`tools/annotations.rs:24-33`），`Undeclared` 默认 `read_only=false, destructive=true`（保守）。

### CLI 只读 / 按 id 恢复（调研结论）

| CLI | 只读/禁写 | 按 id 恢复 | 坑 |
|---|---|---|---|
| Claude Code | `-p --permission-mode plan --allowedTools "Read,Glob,Grep" --disallowedTools "Bash,Write,Edit"` | `claude -p --resume <id>`；`--fork-session` | **启动 flag 不随 resume 保留，必须每次重传**；`-p` 建的会话不会被 `--continue` 选中 |
| Codex | `codex exec -s read-only -a never`（**必须显式**，默认可能 workspace-write） | `codex exec resume <UUID>`；无 fork | **0.146+ 传非法 id 静默新建会话**；`--last` 默认排除非交互会话 |
| opencode | 无只读 flag → `--agent plan` + `OPENCODE_PERMISSION='{"edit":"deny","bash":"deny"}'`（headless 不能留 `ask`） | `opencode run --session <id>`；`--fork` | `--continue` 无 liveness 检查（可能注入他人会话）→ **永远用 `--session <id>`**；2.2.5 未知 id 静默新建 |

## 决策

| # | 决策点 | 选择 |
|---|---|---|
| D1 | 语义定位 | BTW = **只读旁问**，与 queue / stop / steer / fork 并列的第五语义 |
| D2 | 隔离契约 | 可读不可写；**不写主历史**；不进 `message_queue`、不碰 `agent_busy`；独立 cancel token；`max_steps=12`（设置键可调）；不 drain injections、不写 memory、不派生标题 |
| D3 | 快照 | events 历史 + **在途 turn 活体快照（含在途工具轮）** → LoopEngine 增加活体 transcript 镜像 |
| D4 | 工具面 | **read-only fork**：只注册 `read_only && !destructive`；`Undeclared` 一律排除（strict）；排除 Suspend 型与 `agent_task_tools`；**不挂 AuthorizationGate**（写工具不在注册表里，模型看不到） |
| D5 | 执行 | 受限 LoopEngine 实例，与主 turn 完全并行；不注册 busy、不参与队列 |
| D6 | 群聊 | **由用户选择 BTW 成员**（participants）；CLI 成员走 D8 |
| D7 | 审计与实时 | 落 `btw`（aggregate=session）/ `steward.btw`（aggregate=steward）事件（可回看，不入模型历史）+ bus `session.btw_delta` / `steward.btw_delta` |
| D8 | CLI 角色 | **fork 优先**：Claude `--resume <主id> --fork-session`、opencode `--fork --session <主id>`；Codex 无 fork → 退化为**不带 resume 的全新会话 + 快照 prompt**。`AgentProfile` 新增 `btw_args`/`btw_env`（内置方言默认 + 可覆盖）；BTW 句柄存**独立表**，永不覆盖主句柄；主 turn 永远显式传主 id 并**回读校验** |
| D9 | steer | `SessionTurnRegistry` + `expectedTurnId` 校验；单聊注入点复用 LoopEngine 既有排空点（工具批次结算后 / 自然停止处）；**群聊/team 走独立 steering hub，只有 `group_chat` 拓扑在 GroupChatExecutor 每轮开始前排空并作为「用户(插话)」进入讨论上下文；pipeline/router 没有轮次边界，注册被跳过、steer 一律降级排队**；CLI 绑定角色、无活动 turn、turn_id 不匹配仍降级排队 |
| D10 | steer 持久化 | steer 消息以 user message 进 transcript → 自动落 events；payload 追加 `source:"steer"` 供 UI 标注 |
| D11 | 入口与 UI | `/btw <问题>` slash（自动发送）+ **消息气泡工具栏「顺便问」**（对话与管家聊天的气泡都提供；以该气泡为上下文锚点，面板顶部展示锚点原文）+ 管家底部"顺便问"按钮 → 浮层/面板（不进主消息流），群聊带成员选择；steer = `Ctrl+Enter`；Enter 保持 queue |
| D12 | 设置键 | `btw.enabled`（默认 true）、`btw.max_snapshot_tokens`（默认 **131072**）、`btw.max_steps`（默认 **12**）、`btw.timeout_ms`（默认 120000）、`btw.deny_tools`（JSON 数组，叠加内置 deny 名单）；键名文档化，不进 Settings UI（避免面板膨胀，ADR-0023/0029 同款先例） |
| D13 | Codex 续传 | `AgentProfile.resume_prefix_args`（迁移 0055）：token 插在 `{prompt}` **之前**（子命令之后），Codex 默认模板 `resume {session_id}`；无 `{prompt}`（stdin 投递）时退化为追加。Claude 仍走追加式 `--resume`。三项（`resume_prefix_args` / `btw_args` / `btw_env`）均可在 Settings → CLI Agents 编辑；`btw_env` 以 `KEY=VALUE` 行编辑、存储为 JSON |

### D3 快照实现（唯一的 LoopEngine 改动）

**气泡锚点（contextSeq）**：消息气泡工具栏提供「顺便问」，点击后把该气泡的 `events.seq` 作为 `contextSeq` 传入。快照只保留 `seq <= contextSeq` 的 `message` / `tool_result` 事件（含锚点消息本身）——即"该消息 + 它之前的对话"，活体快照不参与（在途内容比锚点新）。锚点必须是 `message` 事件，否则返回 `btw.context_invalid`（tool_result 锚点会重放出悬空结果）。

`LoopEngine` 接受 `Option<Arc<Mutex<Vec<ChatMessage>>>>` 活体镜像，每 step 边界（工具批次结算后）clone 追加；`SessionTurnRegistry`（facade 内，与 `injections`/`delta_seqs` 同级）持有 `session_id → { turn_id, steering, follow_ups, live_transcript, cli_bound, started_at }`，`run_turn` 注册/注销。旁问在 step 边界 clone 读取，不阻塞主 loop。

### D4 只读 fork 的判定

```
allow = annotations.read_only && !annotations.destructive
        && source != Undeclared
        && !tool.suspend_on_call()
        && 名称不在 BTW_DENY（create_self_task / propose_team_dispatch / dispatch_task_now / create_background_task / resolve_proposal …）
```
`open_world` 的只读工具（如 `tools/safety.rs` 声明的）允许，但计入 `ToolContext.budget`。

### D8 CLI BTW 的会话与句柄

- `AgentProfile` 新增 `btw_args`（JSON 数组或空格模板）与 `btw_env`（JSON 对象）；方言默认 = 上表三套；非空时覆盖默认。
- 新表 `session_btw_cli_handles(session_id, role_agent_id, agent_profile_id, cli_session_id, updated_at)`——**永不写 `session_cli_handles`**。
- 主 turn resume 永远显式传主 `cli_session_id`（不用 `--continue`/`--last`）；CLI 返回的 session id 必须**回读校验**（Codex/opencode 对未知 id 会静默新建）。
- BTW 结束后不触发任何主句柄更新、不触发绑定变更检测（`commands.rs:243-300` 的 handle 逻辑仅主路径执行）。

### D9 steer 降级矩阵

| 场景 | 行为 |
|---|---|
| 单聊 + 原生 provider + 活动 turn + turn_id 匹配 | 注入 steering 队列（下一安全点生效） |
| CLI 绑定角色 | 降级为排队 + UI 提示 |
| 群聊 / team 路径（`core_run_team`） | 降级为排队 + UI 提示 |
| 无活动 turn / turn_id 不匹配 | 降级为排队（迟到消息不注入已切换的 turn） |

## 向后兼容

- 迁移 `0054` 只增不改：`agent_profiles` 加 `btw_args`/`btw_env`（可空）+ 新表 `session_btw_cli_handles`；旧库零行为变更。
- 新增事件 kind（`btw`/`steward.btw`/`*.btw_delta`/`*.btw_done`）在两个历史重建白名单之外 → 既有会话历史与缓存前缀不受影响。
- `ChatMessage` 增加 `source` 标记属契约变更 → 契约先行（同一提交 regen bindings + 更新消费端）。
- queue / stop / Enter 发送语义零改动；steer 为新增入口（Ctrl+Enter），不改变既有默认。

## 权衡

- **只读 fork vs 挂授权门**：选 fork。旁问无交互，挂门只会"拒绝"而 fork 让模型**看不到**写工具，且省掉一次授权往返。
- **CLI BTW 用 fork vs 复用主 id**：选 fork/全新会话。复用主 id 上下文最全，但会把旁问写进 CLI 侧主会话、改变其后续历史与缓存。
- **CLI 只读策略放 AgentProfile vs 全局 app_settings**：选 AgentProfile。三方言 flag 差异大，全局一套必然错配。
- **steer 降级为排队 vs 停止并重发**：选排队。停止重发会丢弃在途工具结果（违反"不劈开工具批次"原则）。
- **BTW 持久化 vs ephemeral**：选落审计事件。符合 append-only 可观测铁律，且因白名单机制不污染模型历史。
- **v1 同时做 steer**：代价是 `SessionTurnRegistry` + turn_id 校验 + 降级矩阵；收益是忙碌时插话终于能改方向（此前只能排队）。

## 风险与缓解

| 风险 | 缓解 |
|---|---|
| 旁问与主 turn 并发调用同一 provider 触发限流 | 走既有 provider pool 并发上限；旁问失败仅影响旁问，不影响主 turn |
| 活体 transcript 镜像引入锁竞争 | 仅在 step 边界 clone（O(n) 拷贝，非每 token）；旁问侧只读 |
| CLI fork 语义随版本漂移（flag 变更/静默新建） | `btw_args` 可覆盖 + 返回后回读校验 session id；校验失败记 warn 并降级为"无 resume 全新会话" |
| 旁问被模型当作"执行指令" | system prompt 追加 side 指令（只回答、不改状态）；写工具不可见；`max_steps` 兜底 |
| steer 消息与 tool_use/tool_result 相邻性被破坏 | 复用 LoopEngine 既有排空点（工具批次结算后 / 自然停止处），不改注入时机 |
| 群聊成员选择引入额外物化成本 | 仅旁问时物化一次；失败如实报错，不重试 |
| 128K 快照超出模型窗口 | 快照按 `btw.max_snapshot_tokens` 裁剪（`prune_view`）；provider 暴露窗口时取 `min(设置值, 窗口)`；裁剪仍超限则按预算二次压缩并记 warn，绝不静默截断 tool_result 配对 |
| 契约变更漏 regen | 硬规则：同提交 `pnpm contracts:gen` + `pnpm contracts:check` |

## 影响范围

### 迁移
- `migrations/0054_btw_side_question.sql` — `agent_profiles` 加 `btw_args`/`btw_env`；新建 `session_btw_cli_handles`；`app_settings` 插入 `btw.*` 默认值

### core（crates/nuomi-core）
- `services/side_question.rs`（新）：快照 + 只读 fork + 受限 LoopEngine + 审计事件 + bus delta
- `plugins/loop_engine.rs`：活体 transcript 镜像 + `steering_handle()`/`follow_up_handle()` 暴露
- `facade.rs`：`SessionTurnRegistry`（注册/注销/查询）；`side_question` 入口；`persist_transcript` 写 `source`
- `adapters/cli.rs`：`btw_args`/`btw_env` 参与 `prepare`；BTW 模式不传 `external_session_id`、不更新主句柄
- `steward/`：管家侧旁问复用 `steward_timeline` 快照 + 同一只读 fork；`check_safety_policy` 前置
- `domain/entities.rs` + `store/repos/`：`AgentProfile` 扩字段、`session_btw_cli_handles` repo

### src-tauri
- 新 IPC【契约】：`askSideQuestion(sessionId, question, memberRoleId?)`、`steerSession(sessionId, text, expectedTurnId?)`
- 事件桥：`*.btw_delta`/`*.btw_done` 路由到 `event://session/{id}`

### 前端
- `/btw` slash 命令（`src/lib/commands/`）+ 忙碌时"顺便问"按钮 + 面板（流式、群聊成员选择）
- `Ctrl+Enter` = steer（降级时提示"已排队"）；Enter 保持 queue
- steer 消息气泡标注；i18n zh-CN/en

### 不涉及
- team/群聊的 steer、BTW 多轮追问、BTW→后台任务 fork、Codex 显式 resume 模板（补 ADR-0012 留空）——列入 P2

## 实施计划

- **P0（BTW 只读旁问）**：迁移 0054 → 实体/repo → `side_question.rs` + 只读 fork + 活体快照 → LoopEngine 镜像 → 两个 surface + 群聊成员选择 IPC【契约】→ CLI BTW（`btw_args`/`btw_env` + 独立句柄 + id 校验）→ 前端 `/btw` 面板 + i18n → 门禁
- **P1（steer）**：`SessionTurnRegistry` + `steering_handle` → `steerSession` IPC + 降级矩阵 → 前端 Ctrl+Enter + `source:"steer"` 标注 → 门禁
- **P2**：面板多轮追问（重放最近 20 条）✅、"转为正式消息"✅、BTW→后台任务（落 backlog 卡）✅、群聊/CLI 的 steer 扩展（待取舍）、Codex resume 模板（待取舍）

## 验证门禁

- `cargo test -p nuomi-core`（**按模块过滤跑**，全量并行会卡在 `services::authorization::tests` 已知问题）：只读 fork 不含写工具/不含 `Undeclared`/不含 Suspend 与任务派发工具；旁问不写 `message` 事件；快照含在途工具轮且不含 `btw` 事件；steer 注入点位于工具批次结算之后；turn_id 不匹配降级；CLI BTW 不覆盖主句柄 + session id 校验
- `cargo clippy --all-targets -- -D warnings` 零警告
- `pnpm contracts:gen` 无未提交 diff + `pnpm contracts:check`
- `pnpm typecheck && pnpm lint && pnpm test -- --no-file-parallelism`
- 人工验证（`pnpm tauri dev`）：
  1. 单聊长任务中 `/btw` → 面板流式回答，主对话历史与缓存前缀不变，主 turn 不中断
  2. 旁问尝试写操作 → 无写工具可见，回答中说明未执行任何操作
  3. 群聊 `/btw` 选成员 → 由该成员回答；选 CLI 成员 → fork/全新会话，主句柄不变
  4. 忙碌时 `Ctrl+Enter` → 原生 provider 下一安全点转向；CLI 角色 / 群聊 → 提示已排队
