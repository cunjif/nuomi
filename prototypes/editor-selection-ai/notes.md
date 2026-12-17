# 编辑 Tab 划词悬浮问答与发送（Editor Selection AI）设计说明

> 状态：已实现 · 2026-12-16  
> 原型：`prototypes/editor-selection-ai/index.html`  
> 关联需求：在编辑 Tab 中选中文本后，于选区上方提供悬浮窗口，支持编辑 Tab 内悬浮问答、发送到绑定当前工作目录的 RoleAgent 对话、新建并发送到 RoleAgent 对话、发送给管家 Agent 并跳转。  
> 确认：2026-12-16 · 用户确认原型，按 `notes.md` 开始实施。

## 1. 需求解读

用户原话拆解为四条路径：

1. **编辑 Tab 内悬浮问答 AI 对话窗口**：不离开当前编辑 Tab，围绕选中文本多轮问答。
2. **发送到绑定该工作目录的 RoleAgent 对话并跳转**：自动附带选中文本与来源（文件、行号、代码块），发送后跳到该对话。
3. **新建并发送到 RoleAgent 对话并跳转**：在当前工作目录下创建新的 RoleAgent 会话，发送后跳到新对话。
4. **发送给管家 Agent 并跳转到对话**：发送到管家单例会话，并跳转到管家页面。

已与用户确认的决策：

- 功能 1 使用**设置中独立配置的「编辑问答 Agent」**，不出现在对话列表、普通 RoleAgent 选择器与任何会话历史中。
- 相关问答**单独沉淀为编辑问答记忆**；记忆检索/召回**默认不触发**，只有用户主动提及时才检索（显式开启开关，或明确提到“之前问过/历史问答/回忆一下”等）。
- 功能 2 在多个 RoleAgent 对话绑定当前工作目录时，**在浮层内列出候选会话让用户选择**；只有一个直接发送；零个禁用并提示。
- 功能 2/3/4 的消息统一附带**文件路径 + 行号范围（可得时）+ 代码块中的选中文本**。

## 2. 目标与非目标

### 目标

- 整个编辑 Tab 的文本选区都能唤起同一套四动作悬浮条：Monaco 源码、Markdown 所见即所得、可编辑临时文件、只读预览/临时文件。
- 悬浮条位于选区上方；空间不足时翻转到下方；水平方向夹紧在编辑区/视口内，不遮挡侧边资源管理器。
- 四条动作路径一键可达；需要选择目标时才在浮层内展开候选列表，不弹出整页对话框。
- 问答窗口留在编辑 Tab 内，支持多轮对话、流式回复、停止、上下文折叠、关闭丢弃临时线程。
- 编辑问答 Agent 独立配置、隐藏于所有普通 Agent 列表；问答记忆按工作区隔离且默认不召回。
- 发送后立即跳转并复用现有 ChatView / StewardChat 的 optimistic + streaming 发送链路，不丢失流式事件。

### 非目标

- 不在问答窗口内修改代码、执行工具、写文件或创建任务（P0 只做围绕选区的问答）。
- 不把编辑问答写入 `sessions`、会话事件、对话列表或聊天标签页。
- 不做跨工作区编辑问答记忆迁移；不做问答窗口的多窗口/并排/拖拽停靠（P0 先锚定选区，后续按反馈增强）。
- 不做右键菜单里的“发送到 AI”重复入口（右键菜单仍按既有 `editor-context-menu` 原型实现）。
- 不改变 `listConversations` 现有 DTO 语义；前端读取绑定目录时逐条 `getConversation` 获取真实 `workDirectoryId`。

## 3. 表面矩阵

| 表面 | 选区来源 | 来源信息 | 归属 |
|---|---|---|---|
| Monaco 源码（工作区文件） | `editor.getSelection()` + `getModel().getValueInRange()` | 文件路径、起止行号、语言 | MonacoTab |
| 可编辑临时文件（Monaco） | 同上 | 临时文件路径、起止行号、语言 | EditableTempFileTab |
| Markdown 所见即所得 | 聚焦块 textarea selectionStart/End；否则 `window.getSelection()`（限定容器内） | 文件路径、块序号（如有）、无行号 | wysiwyg-markdown |
| 只读预览 / 只读临时文件 | `window.getSelection()` + `Range.getBoundingClientRect()` | 文件路径、无行号 | MonacoTab 预览容器 / TempFileTab |

> 所有表面共用 `EditorSelectionContext` 与同一个 `SelectionActionBar` / `AskQaPanel`。原型主要演示 Monaco 源码与 Markdown 所见即所得两种选区来源。

## 4. 选区悬浮条规格

### 4.1 位置与形态

- 悬浮条在选区**上方**水平居中，与选区间距 8–10px，带指向选区中心的小尖角。
- 上方空间不足（小于悬浮条高度 + 8px）时翻转到选区下方，尖角方向翻转。
- 左右夹紧在编辑区列（`editor-column`）安全边距 8px 内；若选择器展开后变高/变宽，重新计算位置。
- 原型外观：手绘虚线边框 + 偏移阴影，与 `editor-context-menu` 原型一致；五套主题全部使用设计令牌。

### 4.2 四动作按钮

| 顺序 | 按钮文案 | 图标语义 | 启用条件 | 点击行为 |
|---|---|---|---|---|
| 1 | 问答 | 对话气泡 | 始终（未配置问答 Agent 时打开窗口并引导配置） | 打开编辑 Tab 内悬浮问答窗口 |
| 2 | 发送给角色 | 纸飞机 | 当前工作目录存在绑定会话 | 单匹配直接发送跳转；多匹配展开会话选择器；零匹配禁用并提示可改用新建 |
| 3 | 新建角色对话 | 方框加号 | 存在可用 RoleAgent | 单 RoleAgent 直接创建发送；多 RoleAgent 展开 RoleAgent 选择器 |
| 4 | 发送给管家 | 星芒 | 始终（管家未配置时由真实实现给出错误提示） | 跳转管家并自动发送 |

说明：

- 按钮禁用使用 `aria-disabled` + 置灰样式，仍可点击以解释原因（toast + 日志），避免“点了没反应”。
- 选择器展开时替换按钮行，顶部提供「返回」；选择器为 `role=listbox`，候选项为 `role=option`。

### 4.3 显示/隐藏与焦点

- 拖选/键盘选择文本后短暂防抖（约 90ms）再显示，避免拖选过程中闪烁。
- 触发：`selectionchange` / mouseup / keyup（Shift/方向键）；滚动编辑区、选区折叠、点击外部、切换文件或 Tab、执行动作、Esc 时隐藏。
- 在悬浮条上按下鼠标时 `preventDefault`，保持浏览器选区不被清空，确保“选区仍在、动作可点”。
- 打开右键菜单时让位于右键菜单（同一时刻只出现一个）。
- 关闭后不改变编辑器内容；不需要恢复选区高亮（发送动作完成后选区会被清空）。

## 5. 四个动作规格

### 5.1 动作 1：编辑 Tab 内悬浮问答

- 点击「问答」后隐藏选区悬浮条，在编辑 Tab 内打开锚定选区的问答窗口（约 420px 宽，高度 `clamp(340px, 56vh, 520px)`）。
- 窗口包含：
  - 头部：标题「编辑问答」、当前问答 Agent 徽标（Provider 模型 / CLI AgentProfile / 未配置）、设置齿轮、关闭。
  - 选区上下文卡片：文件路径、行号范围（可得时）、可折叠的选中文本预览。
  - 消息区：空状态建议问题、多轮用户/助手气泡、流式光标、回答底部「已沉淀到编辑问答记忆」标记、显式召回时的「已检索编辑问答记忆 · N 条」提示。
  - 输入区：多行输入、Enter 发送 / Shift+Enter 换行；发送中变为「停止」；「引用历史问答：关/开」开关（默认关）。
  - 脚注：不写会话历史；完成后沉淀到本工作区的编辑问答记忆。
- 首次打开默认不召回记忆。仅当：
  - 用户主动把「引用历史问答」切换为开；或
  - 用户在问题中明确提及“之前问过 / 历史问答 / 回忆 / 上次问 / 以前问 / 记得…问”等。
- 未配置问答 Agent 时：空状态显示配置引导按钮，输入框与发送禁用；点击设置齿轮或引导按钮打开配置弹层。
- 关闭窗口：停止/取消进行中的流式回答，丢弃当前浮窗临时线程；已沉淀的记忆保留。

### 5.2 动作 2：发送到绑定当前工作目录的 RoleAgent 对话

- 解析当前工作区与激活工作目录：`ipc.workspaceGetOpen()` → `directories.find(d => d.isActive && d.mounted && d.available)`；无则退化为 workspaceId + `workDirectoryId=null`。
- 候选会话：
  1. `ipc.listConversations("chat", workspaceId)` 获取候选；
  2. `ipc.listRoles()` 得到 ready 且非隐藏角色（排除 `role_steward_main` 与编辑问答角色）；
  3. 逐条 `ipc.getConversation(id)` 读取真实 `workDirectoryId` 与参与者；
  4. 保留绑定到当前工作目录且参与者含 ready RoleAgent 的会话，按最近更新倒序。
- 结果分支：
  - 0 个：按钮置灰（但可点击解释）；toast「当前工作目录暂无绑定的 RoleAgent 对话，可改用『新建角色对话』」。
  - 1 个：直接发送并跳转。
  - 多个：浮层内展开会话选择器，每项展示会话标题、RoleAgent 名称、最近活跃时间、绑定标记；点击/键盘选择后发送并跳转。
- 发送后：写入 `uiStore` 的一次性 `pendingSessionSend`，`setView("chat")` + `selectSession(id)`；ChatView 挂载后消费 pending 并走现有 optimistic + streaming 发送路径。
- 会话繁忙（`session.agent_busy`）：降级为 `ipc.enqueueMessage` 入队并提示；其他错误 toast 并保持可重试。

### 5.3 动作 3：新建 RoleAgent 对话并发送

- 候选 RoleAgent：`ipc.listRoles()` 过滤 `isRoleReady`、排除 `role_steward_main` 与编辑问答角色。
- 0 个：toast 提示先绑定；1 个：直接创建发送；多个：浮层内展开 RoleAgent 选择器（名称 + 绑定方式徽标）。
- 创建参数：`ipc.createConversation({ kind: "chat", title: null, agent: { kind: "role", id }, teamId: null, workspaceId, workDirectoryId })`。
- 创建后与动作 2 共用 pending 发送 + 跳转；invalidate `["conversations"]`、`["sessionEvents", id]`。
- 原型中新会话以「选区追问 · <RoleAgent>」标题加入对话标签页与对话列表（演示新建结果）。

### 5.4 动作 4：发送给管家 Agent 并跳转

- `ipc.stewardEnsureSingletonSession()` 获取管家单例会话 id。
- 写入一次性 `pendingStewardSend`，`setView("steward")`；StewardChat 挂载后消费 pending，调用现有 `stewardSendMessage` 发送链路（不绕过其流式/失败状态处理）。
- 原型中直接展示模拟管家消息流：用户消息 + 选区上下文卡片 + 管家流式回复。

### 5.5 统一发送消息格式（动作 2/3/4）

```text
[文件: src/features/shell/selectionProbe.ts (L13-L20)]
```ts
    if (container === null) return;
    const onSelection = () => {
      ...
    };
```
```

- Markdown / 预览等无行号来源：只写 `[文件: README.md]`，代码块语言取 `markdown` / 对应语言。
- 代码块围栏在实现中需选择比选区内部最长连续反引号更长的围栏，避免选区本身包含三反引号时破坏格式（原型用固定三反引号演示）。

## 6. 编辑问答 Agent 与记忆规则

### 6.1 独立 Agent 配置

- 新迁移 `migrations/0059_editor_selection_ai.sql` seed 一个隐藏 Role（建议 id `role_editor_qa_main`，名称「编辑问答」），复用 Role 现有绑定结构：
  - Provider 模型：`providerId` + `params.model_id`；
  - CLI AgentProfile：`params.agent_profile_id`。
- 前端 `roleReady.ts` 增加 `isEditorQaRole(role)`；所有 RoleAgent 选择器、对话参与者选择器、设置角色列表过滤该隐藏角色。
- 设置入口：Settings → 角色 增加「编辑问答 Agent」配置卡片，复用 `RoleBindingPanel` / `bindingOptions`；问答窗口头部齿轮与未配置空态也打开同一配置。
- 原型设置弹层展示：Provider / CLI 两种绑定方式 + 隐藏角色与记忆规则说明。

### 6.2 问答线程不进入历史

- 新 Rust 服务 `crates/nuomi-core/src/services/editor_qa.rs` 提供 `ask_editor_question`，使用专用隐藏 Role 的绑定；**不创建 `sessions` 行、不追加 `session.*` 持久事件、不写 conversation 记录**。
- 前端问答线程只保存在 `AskQaPanel` 的临时组件状态；关闭窗口即丢弃。
- 流式输出：服务发布 `editor_qa.delta` / `editor_qa.done` 事件（payload 带 `threadId`），壳事件桥按 session 同构方式路由到 `event://session/{threadId}`（仅实时传输，不落库）；前端复用 `useDomainEvents` 订阅。
- 新增 IPC：`ask_editor_question`（必要时 `cancel_editor_question`），同步注册 `lib.rs collect_commands` 并重新生成 `bindings.gen.ts`。

### 6.3 单独沉淀记忆

- 每轮问答成功（含用户主动停止时已回答的部分）后写入 `memory_entries`：
  - `kind = "editor_qa"`（与普通对话记忆区分）；
  - `role_id = role_editor_qa_main`（角色私有，普通 RoleAgent 的 `role_id = ? OR role_id IS NULL` 过滤读不到它）；
  - `scope = "project"` + 当前 `workspace_id`；
  - `tags` 包含文件路径 / 语言 / `editor-qa`；
  - 内容为精简 Q/A 摘要 + 来源定位（文件、行号）。
- 普通 Agent 不会自动召回这些记忆；编辑问答 Agent 也**默认不注入**。

### 6.4 默认不召回 + 主动提及才检索

- 服务构造 prompt 时默认只包含：系统提示 + 当前选中文本上下文 + 当前浮窗线程。
- 仅当请求携带 `explicitRecall=true` 时：
  - 前端来源：用户打开「引用历史问答」开关；或问题文本命中明确回忆意图（如“之前问过 / 历史问答 / 回忆 / 上次问 / 以前问 / 记得…问”）。
  - 服务对当前 `workspace_id` + `role_editor_qa_main` 的 `editor_qa` 记忆执行 `recall_scoped`（top 5），注入到 prompt，并在回答元信息中标记引用条数。
- 原型中可在日志看到：
  - 默认：`memory.recall skipped（默认不召回，用户未主动提及）`；
  - 主动：`memory.recall(kind=editor_qa, workspace=ws-nuomi) → N 条（用户主动提及）`。

## 7. 交互规则汇总

1. 定位：悬浮条优先选区上方并水平居中；上方空间不足翻转下方；左右/上下夹紧安全边距 8px；展开选择器后重算位置。
2. 选区稳定：悬浮条内 mousedown preventDefault；点击动作后清空选区与悬浮条。
3. 键盘导航：
   - 选区浮层可见且焦点不在输入/弹层时，Tab 聚焦首个可用动作；方向键在动作间循环；Enter/Space 触发；Esc 关闭。
   - 选择器打开时，↑/↓ 在候选项间移动并聚焦；Enter 选择；Esc 返回按钮行。
   - 问答窗口：Esc 关闭（在选区条→选择器→问答之间逐层关闭）；Enter 发送；Shift+Enter 换行。
   - 设置弹层：Esc 关闭；Tab 正常在表单控件间移动。
4. 通知：toast 轻提示 + 底部模拟后端日志；不阻塞操作。
5. 主题：全部颜色使用设计令牌，五套主题（paper-light / chalkboard-dark / grid-notebook / eink-paper / high-contrast）可切换，手绘边框与阴影在各主题下保持对比度。
6. 只读表面：允许问答与发送（不改内容），不提供编辑动作。
7. 关闭问答窗口不删除已沉淀记忆；重新打开默认新线程、引用开关默认关。

## 8. 实现方案（原型确认后）

### 8.1 前端文件落点

| 文件 | 改动 |
|---|---|
| `src/features/editor-selection/SelectionLayer.tsx`（新） | 选区捕获/浮层宿主、全局事件与定位 |
| `src/features/editor-selection/SelectionActionBar.tsx`（新） | 四动作悬浮条 + 键盘循环 |
| `src/features/editor-selection/TargetPicker.tsx`（新） | 会话/ RoleAgent 候选选择器 |
| `src/features/editor-selection/AskQaPanel.tsx`（新） | 编辑 Tab 内悬浮问答窗口（多轮、流式、停止、引用开关） |
| `src/features/editor-selection/editorQaSettings.tsx`（新） | 编辑问答 Agent 设置弹层/卡片（复用 RoleBindingPanel） |
| `src/features/editor-selection/selectionMessage.ts`（新） | `formatSelectionMessage`、代码围栏安全处理 |
| `src/features/editor-selection/selectionActions.ts`（新） | 目录解析、会话筛选、创建会话、发送/入队、跳转与 pending 投递 |
| `src/features/shell/EditorArea.tsx` | 编辑器列挂载 `SelectionLayer`（与 `getOverlays()` 同层） |
| `src/features/shell/MonacoTab.tsx`、`temp-workspace/EditableTempFileTab.tsx` | 提供 Monaco 选区采集回调/数据 |
| `src/lib/editor-ext/builtin/wysiwyg-markdown.tsx`、`src/features/shell/TempFileTab.tsx` | DOM 选区采集（限定容器） |
| `src/features/shell/ChatView.tsx`、`src/features/steward/StewardChat.tsx` | 挂载时消费一次性 pending 发送 |
| `src/lib/store/uiStore.ts` | 新增 `pendingSessionSend`、`pendingStewardSend`（非服务端数据，一次性消费） |
| `src/features/settings/RolesSection.tsx`、`RoleBindingPanel.tsx` | 编辑问答 Agent 配置卡片 |
| `src/lib/conversation/roleReady.ts` | `EDITOR_QA_ROLE_ID` 与 `isEditorQaRole` |
| `src/lib/ipc/client.ts`、`test-double-commands.ts` | `askEditorQuestion` / `cancelEditorQuestion` 包装与测试替身 |
| `src/i18n/locales/zh-CN.json`、`en.json` | `editor.selectionAi.*` 中英文同键文案 |

### 8.2 Rust / IPC 文件落点

| 文件 | 改动 |
|---|---|
| `migrations/0059_editor_selection_ai.sql`（新） | seed 隐藏角色 `role_editor_qa_main`（不绑定 provider） |
| `crates/nuomi-core/src/services/editor_qa.rs`（新） | 物化问答 Agent、组装 prompt、默认不召回/显式召回、流式事件、记忆写入 |
| `crates/nuomi-core/src/services/mod.rs`、`facade.rs` | 导出/暴露服务入口 |
| `src-tauri/src/commands.rs`、`tauri_cmds.rs`、`lib.rs` | `ask_editor_question` / `cancel_editor_question` + DTO + specta 注册 |
| `src-tauri/src/events.rs` | 路由 `editor_qa.*` 到同构 session 频道（不落库） |
| `src/lib/ipc/bindings.gen.ts` | `pnpm contracts:gen` 重新生成，禁止手改 |

### 8.3 数据流

- **问答**：AskQaPanel → `ipc.askEditorQuestion` → `services::editor_qa::ask` → 隐藏 Role 物化 provider/CLI → 读取当前选区 + 临时线程 → （仅显式触发）`memory::recall_scoped` → 流式 `editor_qa.delta` 到 `event://session/{threadId}` → 完成写入 `memory_entries(kind=editor_qa)` 并返回最终答案。
- **发送**：SelectionActionBar → `selectionActions` 计算消息与目标 → 写入 pending → 切换 view/session → ChatView/StewardChat 消费 pending → 现有 `ipc.submitTask` / `ipc.enqueueMessage` / `ipc.stewardSendMessage` → 流式事件与消息落库。
- **列表隔离**：编辑问答不调用 `createConversation`，不创建 `sessions`；对话列表只来自 `sessions` + 现有 conversations API。

## 9. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| Monaco 选区跨行/滚动时矩形偏移 | 悬浮条漂移 | 用 `getScrolledVisiblePosition` + 容器坐标；滚动时隐藏或重算；跨行用首行/末行聚合矩形 |
| 选择器展开后超出编辑区 | 候选项被裁切 | 展开后重算位置并夹紧安全边距；必要时向上翻转 |
| pending 发送被重渲染/StrictMode 重复消费 | 重复发送消息 | store 中按一次性 token 消费后立即清空；ChatView/StewardChat 用 ref 防重复 |
| 会话繁忙 | `session.agent_busy` 报错 | 动作 2/3 捕获后降级 `enqueueMessage` 并提示“已加入队列” |
| 列表 DTO 不含 workDirectoryId | 无法筛选绑定会话 | 逐条 `getConversation`；后续如候选多再做后端聚合查询 |
| 隐藏角色出现在普通选单 | 用户困惑，可能误选问答角色 | `isEditorQaRole` 统一过滤；新增选单必须复用过滤 helper |
| 编辑问答记忆污染普通记忆/自动召回 | 违背“默认不召回” | role-private + `kind=editor_qa` + 服务默认不调用 recall；仅显式请求触发 |
| 选区本身含三反引号 | 发送消息格式损坏 | 动态选择比最长反引号串更长的代码围栏 |
| 五套主题下可读性 | 浮层/按钮对比度不足 | 全部使用设计令牌，原型提供五套主题切换检查 |

## 10. 验收标准

- [ ] 编辑 Tab 各文本表面选中文本后，选区上方出现悬浮条；靠顶部/边缘时自动翻转/夹紧，不溢出编辑区。
- [ ] 悬浮条四动作齐全；Tab/方向键/Enter/Esc 可完整操作，关闭后回到编辑器。
- [ ] 动作 1 打开编辑 Tab 内问答浮窗：上下文正确、多轮可用、流式可停止、关闭丢弃临时线程。
- [ ] 默认不召回编辑问答记忆；关闭状态下普通提问日志为 skipped；主动开启开关或问题明确提及后才检索并显示引用条数。
- [ ] 编辑问答 Agent 可在设置中独立配置（Provider 或 CLI）；未配置时给出明确引导且发送禁用。
- [ ] 动作 2：0 匹配禁用并说明；单匹配直接发送跳转；多匹配浮层内选择后发送跳转。
- [ ] 动作 3：单/多 RoleAgent 选择后创建绑定当前工作目录的新会话、发送并跳转。
- [ ] 动作 4：跳转管家并自动发送，用户消息包含选区上下文。
- [ ] 动作 2/3/4 消息包含文件路径、行号范围与代码块；无行号表面优雅降级。
- [ ] 对话列表与聊天历史中不存在编辑问答记录；相关问答记忆在 mock 日志中可见写入。
- [ ] 五套主题下可读性与手绘视觉一致；无网络请求、无真实密钥/用户路径。
- [ ] 实施完成后 `pnpm typecheck`、`pnpm lint`、`pnpm test -- --no-file-parallelism`、`cargo clippy -p nuomi-core --all-targets -- -D warnings`、`cargo test -p nuomi-core --lib services::editor_qa`、`pnpm contracts:check` 全绿。

## 11. 分期建议

- **P0**：Monaco / 可编辑临时文件选区捕获 + 悬浮条 + 四动作；动作 2/3/4 跳转与 pending 发送；编辑问答窗口 + 独立问答 Agent 配置 + 记忆写入/默认不召回/显式召回；i18n。
- **P1**：Markdown WYSIWYG 与只读预览表面接入；五套主题打磨；问答窗口记忆开关与历史问答展示增强；失败重试体验。
- **P2**：问答窗口拖拽/停靠/多窗口；历史问答记忆管理面板；会话列表大数据量的后端聚合查询。

## 12. 原型使用说明

1. 直接双击 `prototypes/editor-selection-ai/index.html`（无构建、无网络请求）。
2. 页面加载后会自动选中示例代码（L13–L20），选区上方出现四动作悬浮条。
3. 也可在代码区 / 切换 README.md 后手动拖选文本，或点顶部「选中示例文本」。
4. 点击「问答」体验悬浮问答窗口：
   - 默认「引用历史问答：关」，日志显示 `memory.recall skipped`；
   - 打开开关，或直接问“之前问过：悬浮条滚动后偏移怎么修？”，查看引用提示与召回日志；
   - 完成一轮后看到「已沉淀到编辑问答记忆」标记与日志；关闭窗口后临时线程丢弃。
5. 点击「发送给角色」：
   - 顶部「已绑定会话」选择「多个（2）」→ 浮层内列出两个会话供选择；
   - 选择「单个（1）」→ 直接发送并跳转；
   - 选择「无匹配（0）」→ 按钮置灰，点击提示改用新建。
6. 点击「新建角色对话」：在多个 RoleAgent 时浮层选择；单个时直接创建并跳转。
7. 点击「发送给管家」：跳转模拟管家页并展示选区消息与流式回复。
8. 顶部「问答 Agent」切到「未配置」可查看未配置空态；「编辑问答设置」/ 齿轮可配置 Provider 或 CLI 并保存。
9. 顶部「主题」切换五套主题；底部日志可收起/展开；「重置演示」重新加载原型。
10. 键盘：选区浮层可见时按 Tab 聚焦按钮，方向键移动，Enter 触发，Esc 逐层关闭；问答输入框 Enter 发送、Shift+Enter 换行。
11. 原型中的剪贴板、文件系统、模型调用、会话与记忆均为内置 mock，不会访问真实后端或修改文件。

## 13. 已确认事项（来自需求澄清）

1. 功能 1 使用设置中独立的编辑问答 Agent，不进入对话列表与历史；相关问答单独沉淀记忆；默认不召回，仅用户主动提及时检索。
2. 功能 2 多个 RoleAgent 对话绑定同一工作目录时，在浮层内选择。
3. 功能 2/3/4 的消息附带文件路径与行号（可得时）及代码块。

## 14. 原型确认与实现落点（2026-12-16）

- 确认：2026-12-16 · 用户确认原型交互与视觉，按本说明实施。

### 已落地

- 选区宿主：`src/features/editor-selection/EditorSelectionHost.tsx` 挂在 `EditorArea` 编辑器列；Monaco 通过 `useMonacoSelectionReporter`（MonacoTab / EditableTempFileTab），DOM 表面通过 `data-editor-selection-surface`（WYSIWYG 文本框与渲染区、预览容器、只读临时文件）。悬浮操作条支持四动作、多候选选择器、键盘 Tab/方向键/Esc、滚动隐藏与边界翻转/夹紧。
- 问答面板：`AskQaPanel.tsx` 实现编辑 Tab 内悬浮问答、上下文折叠、多轮线程、流式增量（`editor_qa.delta`）、停止/关闭取消、默认关闭的「引用历史问答」开关；未配置时引导到 `RoleBindingPanel`。
- 四动作编排：`selectionActions.ts` 解析激活工作目录与绑定会话（逐条 `getConversation` 校验 `workDirectoryId`，按最近更新排序），单匹配直接发送、多匹配浮层选择、零匹配提示；新建走 `createConversation(workDirectoryId)`；管家走 pending 通道。`uiStore` 新增一次性 `pendingSessionSend` / `pendingStewardSend`，`ChatView` / `StewardChat` 消费后复用既有发送/流式链路。
- 独立问答后端：`crates/nuomi-core/src/services/editor_qa.rs` + `migrations/0059_editor_selection_ai.sql`（seed 隐藏 Role `role_editor_qa_main`）；`ask_editor_question` / `cancel_editor_question` IPC 已注册并重新生成 bindings；`editor_qa.*` 事件经壳桥按 session 频道同构转发（不落库）。问答不写 sessions/events/对话列表；成功后写入 role-private + workspace 级 `kind="editor_qa"` 记忆；仅 `explicitRecall` 时读取历史记忆，默认零召回。
- 隐藏角色过滤：`roleReady.ts` 增加 `EDITOR_QA_ROLE_ID` / `isEditorQaRole` / `isSelectableRoleAgent`；新建会话、Agent 选择器、ConversationView、ScheduleForm、`/agent` 命令、角色设置列表与后端默认 Agent / 提交 Agent / 团队组建 / 能力路由目录均过滤隐藏角色。
- 设置与文案：Settings → 角色新增「编辑问答 Agent」卡片（隐藏角色 + 配置入口）；中英文 `editor.selectionAi.*` 与 `settings.roles.editorQa.*` 已补齐。
- 测试：`selectionMessage.test.ts`、`selectionActions.test.ts`、`AskQaPanel.test.tsx`、`EditorSelectionHost.test.tsx`；Rust `services::editor_qa` 5 项测试（隐藏角色、prompt 上下文与显式召回隔离、记忆角色私有/需显式加载、迁移 seed）。

### 偏差说明

- 问答面板关闭或用户点击「停止」时，前端调用 `cancel_editor_question` 取消进行中的请求；被取消的未完成回答不写入编辑问答记忆（仅成功完成的问答沉淀）。原型中“停止后已回答部分也沉淀”的演示以真实实现为准。
- 原型中的设置弹层在实现中复用 `RoleBindingPanel`（在问答面板内以模态打开，同时 Settings → 角色也有独立卡片入口）。
- 真实发送动作通过 `uiStore` pending 通道交由 ChatView/StewardChat 消费，而不是在点击瞬间直接调用 submit；这样跳转与流式事件不会丢失。
- 代码围栏按选区内部最长连续反引号动态加长，避免选区含三反引号时破坏消息格式。
