# SPEC: BTW 只读旁问 + mid-turn steer（btw-side-question）

> 状态：已批准（2026-12-09）。P0（AC1-AC16）与 P1（AC17-AC19）已落地；P2 不在本次范围。
> 关联 ADR：`docs/adr/0047-btw-side-question-and-mid-turn-steer.md`（Proposed）
> 需求来源：用户请求「在 RoleAgent 对话与管家对话中实现 BTW 机制」；需求权威仍为 `pr.md`。
> 事实基础：
> - 历史重建是白名单 → 旁问事件天然不污染模型历史：`facade.rs:1667` `rebuild_history`（只认 `message`/`tool_result`）、`steward/kernel.rs:296-300` `steward_timeline`（只认 4 类 `steward.*`）。
> - RoleAgent turn 的 user message 与工具轮**在 turn 结束后才 persist**（`facade.rs:1105-1140`），管家侧 `steward.message_received`/`tool_call`/`tool_result` 在 loop 前/中实时落（`kernel.rs:471`、`llm_loop.rs:630+`）→ 旁问快照必须补"在途"部分。
> - LoopEngine 已有双队列与排空点：字段 `loop_engine.rs:122-124`、`push_steering`/`push_follow_up` `:519-533`、自然停止排空 `:829-843`、turn 末排空 `:1090-1098`（满足"tool_result 紧随 tool_use"硬约束）。
> - 只读元数据已存在：`tools/annotations.rs:24-33` `ToolAnnotations{read_only,destructive,idempotent,open_world,source}`，`Undeclared` 默认 `read_only=false,destructive=true`。
> - CLI 角色无法禁工具、且 `external_session_id` 会 `--resume` 主会话（`adapters/cli.rs:234-285`、`:505-560`）。
> - 队列与停止已就绪：`commands.rs:794-970`（`impl_enqueue_message`/`process_queue`）、`commands.rs:6618`（`impl_stop_conversation`）。

## 1. 决策记录摘要 / Decisions（详见 ADR-0047 D1-D12）

| # | 决策 |
|---|---|
| D1 | BTW = **只读旁问**，第五语义（与 queue/stop/steer/fork 并列） |
| D2 | 隔离契约：可读不可写、不写主历史、不进队列/busy、独立 cancel、`max_steps=12` |
| D3 | 快照 = events 历史 + **在途 turn 活体快照（含在途工具轮）** |
| D4 | 工具面 = **read-only fork**（`read_only && !destructive`，排除 `Undeclared`/Suspend/任务派发工具），不挂 AuthorizationGate |
| D5 | 执行 = 受限 LoopEngine，与主 turn 并行 |
| D6 | 群聊由**用户选择成员**；CLI 成员走 D8 |
| D7 | 审计事件 `btw`/`steward.btw` + bus `*.btw_delta`/`*.btw_done` |
| D8 | CLI 角色：**fork 优先**（Claude `--fork-session`、opencode `--fork`；Codex 退化为无 resume 全新会话）；`AgentProfile.btw_args`/`btw_env` 持久化；BTW 句柄独立表；主 turn 显式 id + 回读校验 |
| D9 | steer：`SessionTurnRegistry` + `expectedTurnId`；不支持场景**一律降级排队** |
| D10 | steer 消息落 events，payload 标 `source:"steer"` |
| D11 | 入口：`/btw` slash + 忙碌时按钮 → 面板；`Ctrl+Enter`=steer；Enter 保持 queue |
| D12 | 设置键：`btw.enabled`(true)、`btw.max_snapshot_tokens`(**131072**)、`btw.max_steps`(**12**)、`btw.timeout_ms`(120000)、`btw.deny_tools` |

## 2. 目标 / Goals

1. 长任务进行中可旁问，**不打断主 turn、不污染主历史与缓存前缀**。
2. 旁问**可读不可写**：只读工具可见，写工具/任务派发/审批类工具对模型不可见。
3. 单聊、群聊（选成员）、管家三个 surface 共用一套 sidecar。
4. CLI 绑定角色可旁问且**不污染其 CLI 主会话**（fork 优先 + 句柄分离 + id 校验）。
5. 忙碌时 `Ctrl+Enter` 真正转向（原生 provider），不支持场景降级排队且不丢消息。
6. 不回归：queue / Enter 发送、stop、既有历史与缓存、CLI 主句柄行为全部不变。

## 3. 用户故事 / User Stories

- **US1** 单聊中 RoleAgent 正在跑长任务，用户 `/btw 这个报错是什么意思？` → 面板流式回答，主 turn 继续、历史不变。
- **US2** 旁问需要看代码/状态 → 只读工具可用；模型尝试写文件/建任务 → 无该工具，回答中说明"未执行任何操作"。
- **US3** 群聊中用户选择某个成员回答旁问；选到 CLI 成员时走 fork，不影响主 CLI 会话。
- **US4** 管家对话中旁问：快照已含在途用户消息与工具轮，回答基于当前进展。
- **US5** 忙碌时 `Ctrl+Enter` 插话 → 原生 provider 在下一安全点转向；CLI 角色/群聊 → 提示"已排队"。
- **US6** 关闭面板后仍可在事件流中回看旁问记录（审计事件），但模型历史里没有它。

## 4. 验收标准 / Acceptance Criteria

**P0 阶段一：迁移 + 实体 + repo**
- [ ] AC1 `migrations/0054_btw_side_question.sql`：`agent_profiles` 加 `btw_args`/`btw_env`（可空）；新建 `session_btw_cli_handles`；`app_settings` 插入 `btw.*` 默认值。
- [ ] AC2 `AgentProfile` 扩 `btw_args`/`btw_env`（`entities.rs:966-985`）+ repo 读写；新增 `SessionBtwCliHandle` 实体 + repo（get/upsert/clear）。
- [ ] AC3 设置读取 helper：缺失/非法回落默认（`btw.enabled`/`max_snapshot_tokens`/`max_steps`/`timeout_ms`/`deny_tools`）。

**P0 阶段二：只读 fork + 快照**
- [ ] AC4 `read_only_fork(&ToolRegistry) -> ToolRegistry`：仅 `read_only && !destructive && source != Undeclared && !suspend_on_call()` 且不在 deny 名单（内置 + `btw.deny_tools`）；单测断言写工具/`Undeclared`/Suspend/任务派发工具均被排除。
- [ ] AC5 快照组装：Conversation = `rebuild_history(events)` + registry 活体 transcript（含在途工具轮）；Steward = `steward_timeline`；单测断言快照**不含** `btw`/`steward.btw` 事件。
- [ ] AC6 裁剪：`prune_view` 到 `min(btw.max_snapshot_tokens, provider 窗口)`；`tool_use`/`tool_result` 配对完整（`repair_message_sequence`）；超限二次压缩并记 warn，不静默截断。

**P0 阶段三：受限执行 + 审计**
- [ ] AC7 受限 LoopEngine：只读工具、`max_steps=12`、独立 cancel、`btw.timeout_ms` 兜底、无 steering/follow_up、无 memory 注入、不派生标题。
- [ ] AC8 审计与实时：落 `btw`（aggregate=session）/`steward.btw`（aggregate=steward）事件；bus `session.btw_delta`/`session.btw_done`（管家同名前缀 `steward.*`）；**不写** `message`/`tool_result` 事件、不 drain injections、不写 memory、不碰 queue/busy。
- [ ] AC9 管家侧复用同一 sidecar：`steward_timeline` 快照 + `check_safety_policy` 前置 + steward 事件 kind。

**P0 阶段四：活体镜像 + Turn Registry**
- [ ] AC10 `LoopEngine` 活体 transcript 镜像（step 边界 clone 追加）+ `steering_handle()`/`follow_up_handle()` 暴露。
- [ ] AC11 `facade` 内 `SessionTurnRegistry`（与 `injections`/`delta_seqs` 同级）：register/deregister/get，含 `turn_id`/`cli_bound`/`live_transcript`。

**P0 阶段五：CLI BTW**
- [ ] AC12 `AgentProfile.btw_args`/`btw_env` 参与 `prepare`（BTW 模式）；fork 优先（Claude `--resume <主id> --fork-session`、opencode `--fork --session <主id>`），Codex 退化为不带 resume 的全新会话 + 快照 prompt；BTW 模式不更新主句柄、不触发绑定变更检测。
- [ ] AC13 BTW 的 cli_session_id 只写 `session_btw_cli_handles`（**永不写 `session_cli_handles`**）；返回后回读校验 session id，校验失败降级为无 resume 全新会话并记 warn。

**P0 阶段六：IPC + 前端**
- [ ] AC14 IPC【契约】`askSideQuestion(sessionId, question, memberRoleId?)` + `SideQuestionDto`；群聊按 `memberRoleId` 物化该成员。
- [ ] AC15 前端：`/btw` slash（`src/lib/commands/`）+ 忙碌时"顺便问"按钮 + 面板（流式、群聊成员选择、关闭即消失）+ i18n 中英。
- [ ] AC16 `pnpm contracts:gen` + `client.ts`/`test-double-commands.ts` wrapper。
- [ ] AC22 气泡锚点：消息工具栏「顺便问」→ 面板带 `contextSeq`；快照截断到该 `message` seq（含），锚点非 message → `btw.context_invalid`；面板顶部展示锚点原文。
- [ ] AC23 管家气泡锚点：`StewardMessageDto` 增 `seq`；管家时间线按 `e.seq <= anchor` 截断；锚点必须是 `steward.message_*` 事件；`/btw` 打开的面板不传锚点。
- [ ] AC24 多轮追问：面板保留线程（每问一答）；后端在组装 prompt 时重放该会话最近 **20** 条 `btw`/`steward.btw` 审计事件（`[BTW] 问题` + 答案），主历史仍不写入；面板自动滚动到底部。
- [ ] AC25 升级动作：面板对已答交换提供「转为正式消息」（对话：忙时入队、闲时直接提交；管家：`stewardSendMessage` + 重读历史）与「派为后台任务」（`createTask`，标题取问题前 60 字，描述含 Q + A），成功后 toast 并刷新看板。
- [ ] AC26 群聊 steer：`services::group_steering` 按 session 注册队列；**仅 `group_chat` 拓扑**注册（pipeline/router 无排空点，直接降级排队），team 分支注册/注销（失败/取消路径也注销），`GroupChatExecutor` 每轮开始前排空并写入 `GroupState.interjections`（讨论上下文显示「用户(插话)」）；steer 命中时落一条 `source:"steer"` 的 user message，未注册则降级排队。
- [ ] AC28 配置暴露：`AgentProfileDto/Input` 增 `resume_prefix_args` / `btw_args` / `btw_env`；CLI Agent 表单可编辑（`btw_env` 以 KEY=VALUE 行编辑、存 JSON），upsert 透传且更新路径不再清空既有值；bindings 重生成。
- [ ] AC27 Codex 续传：迁移 0055 增 `agent_profiles.resume_prefix_args`；token 插在 `{prompt}` 前（无占位符则追加）；Codex 默认 `resume {session_id}`；Claude 行为不变。

**P1 阶段七：steer**
- [ ] AC17 IPC【契约】`steerSession(sessionId, text, expectedTurnId?)` + `SteerResultDto{disposition:"steered"|"queued", reason, turnId}`；降级矩阵：CLI 绑定 / 群聊-team 路径 / 无活动 turn / turn_id 不匹配 → `queued`。
- [ ] AC18 单测断言 steer 消息出现在**工具批次结算之后**（不插在 `tool_use` 与 `tool_result` 之间），且 tool_result 配对完整。
- [ ] AC19 `persist_transcript` 为 steer 消息写 `source:"steer"`；前端 `Ctrl+Enter` + 气泡标注 + 降级提示。

**横切**
- [ ] AC20 双端质量门全绿（nuomi-core 测试**按模块过滤跑** + clippy + `contracts:gen/check` + `typecheck`/`lint`/`test --no-file-parallelism`）。
- [ ] AC21 不回归：queue/Enter、stop、既有会话历史与缓存前缀、CLI 主句柄行为不变。

## 5. 数据契约 / Contracts

```ts
askSideQuestion(sessionId: string, question: string, memberRoleId?: string | null)
  -> Result<SideQuestionDto, IpcError>

interface SideQuestionDto {
  id: string; sessionId: string; question: string; answer: string;
  memberRoleId: string | null; providerId: string; model: string;
  inFlight: boolean; cliFork: boolean;
  usage: { promptTokens: number; completionTokens: number;
           cacheReadTokens: number; cacheWriteTokens: number } | null;
  createdAt: number;
}

steerSession(sessionId: string, text: string, expectedTurnId?: string | null)
  -> Result<SteerResultDto, IpcError>

interface SteerResultDto {
  disposition: "steered" | "queued";
  reason: string | null;   // 降级原因（cli_role / group_chat / no_active_turn / turn_id_mismatch）
  turnId: string | null;
}
```

事件：
- 持久：`kind="btw"`（aggregate_type=session）/ `kind="steward.btw"`（aggregate_type=steward），payload `{question, answer, member_role_id, provider_id, model, in_flight, cli_fork, snapshot_messages, usage}`
- 实时：`session.btw_delta{sessionId,btwId,text,seq}`、`session.btw_done{sessionId,btwId,answer}`（管家 `steward.btw_*`）
- steer：沿用 LoopEngine 既有 `message.injected{kind:"steering"}`；持久 `message` payload 追加 `source:"steer"`

## 6. 影响范围 / Impact

| 层 | 文件 | 改动 |
|---|---|---|
| migration | `0054_btw_side_question.sql` | agent_profiles 扩列 + session_btw_cli_handles + app_settings 默认 |
| domain/store | `domain/entities.rs`、`store/repos/{agent_profiles,session_btw_cli_handles}.rs` | 扩字段 + 新 repo |
| core 新增 | `services/side_question.rs` | 快照 + 只读 fork + 受限执行 + 审计 + bus |
| core 改 | `plugins/loop_engine.rs` | 活体 transcript 镜像 + queue handle 暴露 |
| core 改 | `facade.rs` | SessionTurnRegistry + side_question 入口 + `source` 落库 |
| core 改 | `adapters/cli.rs` | BTW 模式（btw_args/btw_env、fork、不更新主句柄） |
| core 改 | `steward/{kernel,llm_loop}.rs` | 管家侧旁问入口 + 事件 kind |
| IPC | `src-tauri/src/{commands,tauri_cmds,lib}.rs` | 2 命令 + DTO + 注册 + 事件桥 |
| bindings | `src/lib/ipc/{bindings.gen.ts,client.ts,test-double-commands.ts}` | regen + wrapper |
| 前端 | `src/lib/commands/`、`src/features/{chat,conversation,steward}/` | `/btw` + 面板 + 成员选择 + Ctrl+Enter + 标注 |
| i18n | `src/i18n/locales/{zh-CN,en}.json` | 文案（原子写入，先内存校验） |

## 7. 非目标 / Non-goals

- 群聊/team 路径的 steer；旁问多轮追问；"转为正式消息"；BTW→后台任务 fork；Codex 显式 resume 模板（补 ADR-0012 留空）——全部 P2。
- 旁问的写能力与审批流（明确排除）。
