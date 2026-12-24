# ADR 0050: 管家 Agent 控制 RoleAgent 会话（列表 / 标签开关 / 代发指令）

- **状态**: Accepted（2026-12-24 用户确认「开始」后实施）
- **日期**: 2026-12-24
- **前置**: ADR-0029（管家工具 Suspend + 聊天内确认）、ADR-0045（统一工具面）、ADR-0043（缓存前缀）、ADR-0002（事件通道）

## 背景

管家（Steward）原有 12 个内置工具只能通过 `read_app_state` 看到当前 workspace 最近 50 条会话的 id/title/kind，没有打开/关闭会话标签或向其他 RoleAgent 会话发送指令的能力。用户要求补齐三类能力，并确认语义：

1. **打开/关闭 = 仅 UI 标签页**：打开 = 桌面 UI 切到该会话标签（可跨工作区）；关闭 = 从标签栏移除。不停止运行、不删除、不改任何会话数据。
2. **仅高风险确认**：`open_conversation` / `close_conversation` 直接执行；`send_conversation_message` 先经管家聊天内确认气泡（Suspend），确认后才发送。
3. **列表跨全部已注册 workspace**，带工作区、绑定 RoleAgent、busy、排队消息数、更新时间；排除归档/删除/管家自身/未注册工作区会话。

## 决策

| # | 决策点 | 选择 |
|---|---|---|
| 1 | 新增工具 | 4 个：`list_conversations`（只读、reproducible）、`open_conversation`、`close_conversation`、`send_conversation_message`（suspend_on_call）；内置工具 12 → 16 |
| 2 | 打开/关闭机制 | 工具向核心 `EventBus` 发布 `conversation.open_requested` / `conversation.close_requested`（已在 `is_domain_topic` 白名单，走 `event://domain`）；前端 `StewardConversationBridge`（挂在 `StewardRuntime`，应用级常驻）订阅并调用 `uiStore.openConversation(sessionId, workspaceId, workspaceLabel)` / `closeChatTab(sessionId)`。无新 IPC。`ctx.bus == None` 时工具返回 `StewardError::UiUnavailable`（不假装成功） |
| 3 | `workspaceLabel` 语义 | `conversation.open_requested` payload 携带工作区显示名（`workspaces.name` 去空回退 `root_path`），桥把它作为 `openConversation` 第三参（用于未保存编辑守卫弹窗/标签提示），禁止传会话标题 |
| 4 | 待确认消息落库 | 新迁移 `0061_steward_pending_messages.sql`：`send_conversation_message` 先写 `pending` 行并返回 `pending_id`；确认 IPC 只接收 `pendingId, confirmed`，文本与目标只从 DB 读取（防篡改/防陈旧气泡重放） |
| 5 | 单次原子消费 | `steward_pending_messages::claim_and_enqueue` 在单个 SQLite 事务内校验 `status='pending'` → 置 `sent` → 写 `message_queue`；重复/并发确认返回 `steward.conversation_message_not_pending`，不会重复入队 |
| 6 | 确认执行位置 | 新 IPC `steward_confirm_conversation_message`（shell 层）执行：`!confirmed` 幂等标记 cancelled 返回 null；确认时用共享校验 `steward::targets::load_target_conversation` 重新校验目标（失效则 cancel + `steward.conversation_target_invalid`），claim 入队后经 `wake_queue_drainer(app_handle, session_id)`（`try_set_busy` + spawn `process_queue`）唤醒既有 drainer |
| 7 | 目标校验共享 | 新 core 模块 `crates/nuomi-core/src/steward/targets.rs`：存在（显式匹配 `StoreError::NotFound` → `StewardError::NotFound`）、未删、未归档、非 `steward_sessions`、所属 workspace 必须已注册（拒绝 `__migrated__`/未注册）。tools 与 shell 共用，避免漂移 |
| 8 | 跨工作区执行修正 | 现状 `session_cwd` 无工作目录绑定时回退 `state.current_workspace()`、team 路径 `ws_id = focused_workspace_id` 会跑错工作区。改为优先目标会话自身 `workspace_id_of` + `workspaces::find_by_id(root_path)`（工作目录绑定仍第一优先），未注册/迁移会话回退现状 |
| 9 | 列表范围 | `sessions::list_all(limit)`（已排除 archived/deleted/steward）再过滤到已注册 workspace；limit 默认 50 max 100；参与者名用 `name_agent_ref`，缺失回退原始 ref id |
| 10 | 事件外发防护 | `src-tauri/src/notifier.rs::whitelist_matches` 显式排除 `conversation.open_requested` / `conversation.close_requested`（即使配置白名单也排除），避免 UI-only 指令泄漏到 webhook |
| 11 | i18n | 新气泡文案/按钮/toast 全部走 `zh-CN.json` + `en.json`；错误码按 `errors.<code 点换下划线>`：`steward_conversation_target_invalid`、`steward_conversation_message_not_pending` |
| 12 | 来源标注取舍（v1） | 代发指令在目标会话呈现为普通用户消息，不加管家来源角标；入队后回合失败按既有 `session.queue_error` 在目标会话呈现；确认 toast 文案为「已加入队列」而非保证成功执行 |
| 13 | 缓存与提示词 | `STEWARD_BASE_PROMPT` 增加一条会话控制说明（工具定义增加 4 个）；按 ADR-0043 属冻结前缀的一次性失效，可接受 |
| 14 | 其他 | 无新 `StewardEventKind`（27 种断言不变，工具调用已有 `steward.tool_call/tool_result` 审计）；不做 stop/delete/archive/mid-turn steer/自动打开标签；pending 行 v1 不做 GC（行极小、未响应留存） |

## 数据流

```
send_conversation_message(session_id, text)
  → 校验目标（targets::load_target_conversation）
  → INSERT steward_pending_messages(status='pending') → Suspend(ConversationMessagePending{pending_id,...})
  → 前端 ConversationMessagePendingBubble（StewardChat / StewardDialog 复用）
  → 用户确认 → steward_confirm_conversation_message(pendingId, true)
  → 复核目标 → claim_and_enqueue 单事务(pending→sent + message_queue insert)
  → wake_queue_drainer → process_queue → run_conversation_turn（按目标会话自身 workspace 解析 cwd/ws_id）
```

```
open_conversation / close_conversation
  → 校验目标 → bus.publish(conversation.open_requested|close_requested, camelCase payload)
  → event://domain → StewardConversationBridge → uiStore.openConversation / closeChatTab（仅前端易失态）
```

## 交叉审核修订摘要

| 发现 | 修订 |
|---|---|
| 确认 IPC 原先接收 target/text，可被篡改/重放/重复点击重复入队 | 落库 pending 行 + `pending_id` + 事务内单次消费 |
| 跨工作区发送按焦点工作区执行 | `run_conversation_turn`/`session_cwd`/team `ws_id` 改为按目标会话自身 workspace 解析 |
| `openConversation` 第三参误传会话标题 | 事件改传 `workspaceLabel`（工作区显示名） |
| `conversation.*` 会被 notifier 外发 | `whitelist_matches` 显式排除两个 UI-only topic + 测试 |
| 校验重复且 `StoreError::NotFound` 不会自动转换 | 抽出 core `steward::targets` 共享模块并显式匹配 |
| 前端 i18n 违规 / StewardDialog 死路 / StewardChat 过长 | 新文案走 locale 键；抽出 `ConversationMessagePendingBubble` 并复用于两处；补 `StewardChat` 分发分支 |
| `wake_queue_drainer` 带未使用 `state` 参数 | 签名改为 `(app_handle, session_id)` |
| 测试边界不实（`commands_integration` 无 `AppHandle`） | 只测 AppHandle-free 的入队/校验/claim 路径；Tauri 唤醒链路手动桌面验收 |

## 测试与验证边界

- 核心单测：`steward::targets`、`store::repos::steward_pending_messages`、`steward::tools`（16 工具顺序/数量、suspend 集合、列表详情/排除/limit、open/close 事件 payload 与 bus=None 报错、send 落 pending 与空文本拒绝）、`tools::adapter_steward`（16 适配、注解审批语义、suspend 映射）。
- 前端：`ConversationMessagePendingBubble`（确认/取消/错误 toast）、`StewardConversationBridge`（open/close/畸形 payload 忽略）、`StewardChat` 渲染与确认、StewardDialog 复用。
- Shell：notifier 排除测试；`commands_integration` 覆盖无 AppHandle 路径；唤醒/真实回合验收在桌面端手动进行。
- 按项目约定：`cargo test -p nuomi-core` 必须按模块过滤运行（authorization 用例并行空转），不跑全量并行套件。

## 风险与回滚边界

- 重复确认：事务条件更新保证单次入队；前端 `pending` 时禁用按钮 + 本地 resolution。
- 失效目标：确认时重新校验并标记 cancelled；列表层已过滤未注册工作区会话。
- 跨工作区打开遇未保存编辑：`openConversation` park `PendingWorkspaceAction`（`workspaceLabel` 正确）；桥为 fire-and-forget。
- 桥挂载晚于 kernel-ready：管家触发事件必在就绪后（用户已能对话），更早的领域事件本就不存在重放语义。
- 回滚：移除 4 个工具与注册表条目、删 `steward/targets.rs`、回退 `StewardReply`/DTO/绑定与确认 IPC、删除迁移 0061（新表，无既有数据依赖）；`run_conversation_turn` 工作区解析修正可独立保留（正确性修复）。
