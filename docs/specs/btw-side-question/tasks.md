# TASKS: BTW 只读旁问 + mid-turn steer（btw-side-question）

> 对应 SPEC：`docs/specs/btw-side-question/spec.md`（待批准）
> 对应 ADR：`docs/adr/0047-btw-side-question-and-mid-turn-steer.md`（Proposed）
> 验收标准：AC1-AC21（详见 spec.md §4）
> 任务规划原则：垂直切割 · 契约先行 · 原子性 · 有序性
> 分期：**P0 = 任务组 1-6（BTW 只读旁问）**，**P1 = 任务组 7-8（steer）**，P2 不在本次范围

## 依赖关系与优先级总览

| 任务组 | 优先级 | 前置依赖 | 验收映射 | 提交 |
|--------|--------|----------|----------|------|
| 1. 迁移 + 实体 + repo + 设置 | 高 | 无 | AC1-AC3 | feat(store) |
| 2. 只读 fork + 快照 | 高 | 1 | AC4-AC6 | feat(core) |
| 3. 受限执行 + 审计 | 高 | 2 | AC7-AC9 | feat(core) |
| 4. 活体镜像 + Turn Registry | 高 | 1 | AC10-AC11 | feat(core) |
| 5. CLI BTW | 中 | 1,3,4 | AC12-AC13 | feat(adapters) |
| 6. IPC + 前端面板 | 中 | 2,3,4,5 | AC14-AC16 | feat(ipc)/feat(ui) |
| 7. steer 后端 | 中（P1） | 4 | AC17-AC18 | feat(core) |
| 8. steer 前端 + 标注 | 中（P1） | 7 | AC19 | feat(ui) |
| 9. 质量门 + 人工验证 | 高 | 全部 | AC20-AC21 | chore(verify) |

**串行策略**：1→2→3 严格串行（契约与只读边界先立）；4 可与 2/3 并行（快照与 steer 共用 registry）；5 依赖 1/3/4；6 收口 P0；P1 的 7 依赖 4，8 依赖 7；9 最后。

---

## 1. 迁移 + 实体 + repo + 设置读取

> 目标：BTW 的持久化底座（AgentProfile BTW 参数 + 独立 BTW 句柄 + 设置默认值）。
> 范围：migrations + crates/nuomi-core（domain/store/services 设置 helper）。

- [ ] 1.1 新建 `migrations/0054_btw_side_question.sql`：`ALTER TABLE agent_profiles ADD COLUMN btw_args TEXT;` / `ADD COLUMN btw_env TEXT;`；`CREATE TABLE session_btw_cli_handles(session_id TEXT NOT NULL, role_agent_id TEXT NOT NULL, agent_profile_id TEXT NOT NULL, cli_session_id TEXT, updated_at INTEGER NOT NULL, PRIMARY KEY(session_id, role_agent_id));`；`INSERT OR IGNORE INTO app_settings` 写 `btw.enabled=1`/`btw.max_snapshot_tokens=131072`/`btw.max_steps=12`/`btw.timeout_ms=120000`/`btw.deny_tools=[]`
- [ ] 1.2 `domain/entities.rs:966-985` `AgentProfile` 加 `btw_args: Option<String>` / `btw_env: Option<String>`（`#[serde(default)]`）；新增 `SessionBtwCliHandle` 实体
- [ ] 1.3 `store/repos/agent_profiles.rs` 读写新列；新建 `store/repos/session_btw_cli_handles.rs`（`get`/`upsert`/`clear`），并在 `store/repos/mod.rs` 导出
- [ ] 1.4 新增 `BtwSettings`（`services/side_question.rs` 或 `services/btw_settings.rs`）：从 `app_settings` 读 5 个键，缺失/非法回落默认；`deny_tools` 解析失败视为空数组
- [ ] 1.5 单测：默认值回落、`deny_tools` 解析、repo upsert/clear 往返
- [ ] 1.6 `cargo test -p nuomi-core --lib store::` + `cargo clippy --all-targets -- -D warnings`
- [ ] 1.7 提交：`feat(store): BTW 迁移 0054 + AgentProfile btw_args/btw_env + 独立 BTW 句柄表`

---

## 2. 只读 fork + 快照组装

> 目标：旁问的"可读不可写"边界与上下文快照。
> 范围：crates/nuomi-core/src/services/side_question.rs（新）+ tools 注解消费。

- [ ] 2.1 `read_only_fork(&ToolRegistry) -> ToolRegistry`：过滤条件 `annotations.read_only && !destructive && source != Undeclared && !suspend_on_call()`；内置 deny 名单（`create_self_task`/`propose_team_dispatch`/`dispatch_task_now`/`create_background_task`/`resolve_proposal` 等）+ `btw.deny_tools` 叠加
- [ ] 2.2 单测：写工具被排除、`Undeclared` 被排除、Suspend 型被排除、任务派发工具被排除、只读工具保留、`open_world` 只读工具保留
- [ ] 2.3 快照：Conversation = `rebuild_history(events)` + registry 活体 transcript（任务 4 提供；未注册时退化为仅 events）；Steward = `steward_timeline`
- [ ] 2.4 单测：快照不含 `btw`/`steward.btw` 事件；在途用户消息与在途工具轮可见
- [ ] 2.5 裁剪：`prune_view` 到 `min(btw.max_snapshot_tokens, provider 窗口)`；`repair_message_sequence` 保证 tool_use/tool_result 配对；超限二次压缩 + warn
- [ ] 2.6 单测：裁剪后配对完整、无孤立 tool_result
- [ ] 2.7 `cargo test -p nuomi-core --lib services::side_question` + clippy
- [ ] 2.8 提交：`feat(core): BTW 只读工具 fork + 快照组装与裁剪`

---

## 3. 受限执行 + 审计 + 实时事件

> 目标：旁问真正跑起来，且对主会话零副作用。
> 范围：services/side_question.rs + steward 侧入口。

- [ ] 3.1 受限 LoopEngine 装配：只读 fork 工具、`max_steps=12`（设置可调）、独立 `CancellationToken`、`btw.timeout_ms` 兜底、**不**挂 memory/hooks 副作用、不派生标题、不 drain injections
- [ ] 3.2 system prompt = 主 turn 一致（Role overlay / 管家 soul+base）+ side 指令（"这是用户的顺便提问：只回答，不修改任何状态"）
- [ ] 3.3 `cache_scope` 复用会话 lineage（`sessions::cache_scope`）以吃 prompt cache
- [ ] 3.4 审计：append `kind="btw"`（aggregate=session）/ `kind="steward.btw"`（aggregate=steward）；bus `session.btw_delta`/`session.btw_done`（管家 `steward.btw_*`）
- [ ] 3.5 单测：旁问不写 `message`/`tool_result` 事件；不碰 `message_queue`/`agent_busy`/`injections`；工具调用只落到只读集合；超 `max_steps` 收敛为文本答复
- [ ] 3.6 管家入口：`steward` 侧复用同一 sidecar（`steward_timeline` 快照 + `check_safety_policy` 前置 + steward 事件 kind）
- [ ] 3.7 `cargo test -p nuomi-core --lib services::side_question` + `--lib steward::` + clippy
- [ ] 3.8 提交：`feat(core): BTW 受限执行 + 审计事件 + 实时 delta`

---

## 4. 活体 transcript 镜像 + SessionTurnRegistry

> 目标：快照能看到在途工具轮；为 P1 steer 暴露句柄。
> 范围：plugins/loop_engine.rs + facade.rs。

- [ ] 4.1 `LoopEngine` 接受 `Option<Arc<Mutex<Vec<ChatMessage>>>>` 活体镜像：每 step 边界（工具批次结算后）clone 追加，不在每 token 写
- [ ] 4.2 暴露 `steering_handle()`/`follow_up_handle()`（`Arc<Mutex<VecDeque<String>>>` 克隆），不改既有排空逻辑（`:829-843`、`:1090-1098` 保持原样）
- [ ] 4.3 `facade` 新增 `SessionTurnRegistry`（与 `injections`/`delta_seqs` 同级）：`register(session_id, TurnHandle{turn_id, steering, follow_ups, live_transcript, cli_bound, started_at})` / `deregister` / `get`
- [ ] 4.4 `run_turn` 注册/注销（错误路径也要注销）；`turn_id` 用 `domain::new_id()`
- [ ] 4.5 单测：镜像内容与 `LoopRunResult.transcript` 一致；注册/注销无泄漏；并发 turn 互不串扰
- [ ] 4.6 `cargo test -p nuomi-core --lib plugins::loop_engine` + `--lib facade::` + clippy
- [ ] 4.7 提交：`feat(core): LoopEngine 活体 transcript 镜像 + SessionTurnRegistry`

---

## 5. CLI 角色 BTW（fork 优先 + 句柄分离 + id 校验）

> 目标：CLI 绑定角色可旁问，且不污染其 CLI 主会话。
> 范围：adapters/cli.rs + services/side_question.rs + store/repos/session_btw_cli_handles.rs。

- [ ] 5.1 `CliAgentClient` 新增 BTW 模式：`prepare` 合并 `btw_args`（模板替换 `{session_id}`）与 `btw_env`；方言默认（Claude `-p --permission-mode plan --allowedTools "Read,Glob,Grep" --disallowedTools "Bash,Write,Edit"`；Codex `exec -s read-only -a never`；opencode `--agent plan` + `OPENCODE_PERMISSION='{"edit":"deny","bash":"deny"}'`）；`btw_args` 非空时覆盖默认
- [ ] 5.2 fork 优先：Claude `--resume <主id> --fork-session`、opencode `--fork --session <主id>`；Codex 无 fork → **不传 resume** + 快照 prompt
- [ ] 5.3 BTW 模式**不更新 `session_cli_handles`**、不触发绑定变更检测（`commands.rs:243-300` 逻辑仅主路径执行）；BTW 的 cli_session_id 只写 `session_btw_cli_handles`
- [ ] 5.4 返回后回读校验 session id（非空且与请求语义一致）；校验失败 → 降级为无 resume 全新会话 + `tracing::warn`
- [ ] 5.5 单测：三方言默认参数、`btw_args` 覆盖、主句柄未被写、BTW 句柄写入、校验失败降级
- [ ] 5.6 `cargo test -p nuomi-core --lib adapters::cli` + `--lib services::side_question` + clippy
- [ ] 5.7 提交：`feat(adapters): CLI 角色 BTW（fork 优先 + 只读参数 + 句柄分离 + id 校验）`

---

## 6. IPC + 前端 BTW 面板

> 目标：用户在三个 surface 都能发起旁问并看到流式回答。
> 范围：src-tauri + src/lib/ipc + src/features + i18n。

- [ ] 6.1 `src-tauri/src/commands.rs`：`SideQuestionDto` + `impl_ask_side_question`（按 session 类型分派：管家 / 单聊 / 群聊按 `memberRoleId` 物化）；错误码 `btw.disabled`/`btw.unavailable`/`btw.member_not_found`
- [ ] 6.2 `tauri_cmds.rs` 薄壳 + `lib.rs` `collect_commands!` 注册 + 事件桥（`*.btw_delta`/`*.btw_done` 走 `event://session/{id}`）
- [ ] 6.3 `pnpm contracts:gen` + `pnpm contracts:check`；`src/lib/ipc/client.ts` + `test-double-commands.ts` wrapper
- [ ] 6.4 前端 `/btw` slash 命令（`src/lib/commands/`）+ 忙碌时"顺便问"按钮（`Composer`/`StewardComposer`）
- [ ] 6.5 新 `BtwPanel`（浮层/面板，不进主消息流）：问题输入 + 流式回答 + 群聊成员选择 + 关闭即消失；`useSessionStream` 加 `*.btw_delta`/`*.btw_done` 分支
- [ ] 6.6 i18n `btw.*` 中英双语（**先内存构建 + `json.loads` 校验后一次性原子写盘**）
- [ ] 6.7 `pnpm typecheck && pnpm lint && pnpm test -- --no-file-parallelism`
- [ ] 6.8 提交：`feat(ipc): askSideQuestion 命令 + BTW 面板与 /btw 入口`

---

## 7. steer 后端（P1）

> 目标：忙碌时插话真正转向；不支持场景降级排队。
> 范围：facade.rs + src-tauri。

- [ ] 7.1 `impl_steer_session`：查 registry → 校验 `expectedTurnId` → 原生 provider 单聊则 `push_steering`；否则降级 `enqueue_message` 并返回 `disposition:"queued"` + reason（`cli_role`/`group_chat`/`no_active_turn`/`turn_id_mismatch`）
- [ ] 7.2 `SteerResultDto` + tauri_cmds 薄壳 + 注册 + bindings regen
- [ ] 7.3 单测：steer 消息出现在工具批次结算之后（不插在 tool_use/tool_result 之间）；tool_result 配对完整；四种降级路径
- [ ] 7.4 `cargo test -p nuomi-core --lib plugins::loop_engine` + `--lib facade::` + clippy
- [ ] 7.5 提交：`feat(core): steerSession 中途转向 + 降级排队矩阵`

---

## 8. steer 前端 + 标注（P1）

- [ ] 8.1 `Composer`/`StewardComposer`：`Ctrl+Enter` = steer（忙碌时），Enter 保持 queue；降级时 toast "当前场景不支持中途转向，已排队"
- [ ] 8.2 `persist_transcript` 为 steer 消息写 `source:"steer"`；气泡标注 + i18n
- [ ] 8.3 `pnpm typecheck && pnpm lint && pnpm test -- --no-file-parallelism`
- [ ] 8.4 提交：`feat(ui): Ctrl+Enter 转向 + steer 气泡标注`

---

## 9. 质量门 + 人工验证

- [ ] 9.1 `cargo test -p nuomi-core`（**按模块过滤**，勿跑全量并行——已知 `services::authorization::tests` 并行空转）+ `cargo clippy --all-targets -- -D warnings`
- [ ] 9.2 `pnpm contracts:gen` 无未提交 diff + `pnpm contracts:check`；`pnpm typecheck && pnpm lint && pnpm test -- --no-file-parallelism`
- [ ] 9.3 人工验证（`pnpm tauri dev`）：
  - 单聊长任务中 `/btw` → 面板流式回答，主历史与缓存前缀不变，主 turn 不中断
  - 旁问尝试写操作 → 无写工具可见，回答说明"未执行任何操作"
  - 群聊 `/btw` 选成员 → 该成员回答；选 CLI 成员 → fork/全新会话，主句柄不变
  - 管家对话 `/btw` → 快照含在途用户消息与工具轮
  - 忙碌时 `Ctrl+Enter` → 原生 provider 下一安全点转向；CLI 角色/群聊 → 提示已排队
- [ ] 9.4 `principle.md` 补写 BTW sidecar 与 steer 的实现原理（设计思想、关键权衡、数据流/调用链）——AGENTS.md §7.8
- [ ] 9.5 提交：`chore(verify): BTW + steer 双端质量门与人工验证`
