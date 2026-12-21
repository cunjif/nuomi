# 右侧悬浮工具栏（大纲 + 三向一键跳转）设计说明

> 状态：**已实现** · v2 · 2026-12-21（v1 已实现；v2 通透玻璃化已确认并实施）  
> 原型：[prototypes/right-float-toolbar/index.html](./index.html)  
> 关联需求：整合包含「大纲」按钮在内的功能，新建右侧悬浮工具栏，在 **RoleAgent 对话 / 绑定的工作目录 / 绑定的 Terminal** 之间实现一键跳转。  
> 确认：2026-12-17 · 用户确认「可以」，按本说明实施  
> v2 确认：2026-12-21 · 用户选择「通透」档位，按 v2 玻璃化设计进入 src/ 实施

## 1. 已确认的决策

| 问题 | 结论 |
|---|---|
| 显示范围 | 仅三个主区域：**对话**（仅 view="chat"）、**文件编辑**、**终端**；其他页面不渲染工具栏 |
| 整合范围 | 仅「大纲」+ 三个一键跳转入口（对话 / 工作目录 / 终端）；Markdown 的 </> 视图切换与「切换工作区」保持原位不动 |
| 跳转目标 | **跟随当前上下文**解析工作目录（见 §3） |

## 2. 形态与位置

- **竖向悬浮条**，宽约 56px，位于各主内容列的右侧边缘、垂直居中；不覆盖右侧资源管理器侧栏（工具栏挂在编辑列 / 终端列内部）。
- 从上到下：
  1. **对话**（气泡图标）
  2. **工作目录**（文件夹图标）
  3. **终端**（终端图标）
  4. 分隔线 + **大纲**（列表图标，**仅文件编辑区域显示**）
- 当前所在主区域按钮高亮（aria-current），框架/激活态均使用设计令牌（surface / raised / overlay / ink / muted / accent / divider / sel-ink），五套主题可切换：paper-light、chalkboard-dark、grid-notebook、eink-paper、high-contrast。
- 按钮同时显示图标 + 短标签，悬停/聚焦有反馈；图标语义明确，不依赖颜色区分状态（高亮同时有边框与背景）。
- 非编辑区不显示大纲按钮；编辑区始终显示，但当前文件没有符号时置灰（aria-disabled="true"），仍可点击并 toast 原因。

## 3. 目标目录解析（跟随当前上下文）

| 当前所在区域 | 绑定目标目录来源 | 异常处理 |
|---|---|---|
| 对话（RoleAgent 会话） | 当前选中会话的 workDirectory（对应后端 ConversationDetailDto.workDirectory / workDirectoryId） | 未绑定（null）：回退到工作区当前聚焦目录；已绑定但 unavailable：目录 / 终端 / 对话跳转均置灰，点击提示「绑定的工作目录已失效」 |
| 文件编辑 | 工作区当前聚焦目录（WorkspaceEntryDto.directories 中 isActive && mounted && available） | 不可用或无目录时置灰并提示 |
| 终端 | 终端桶 activeDirId 对应目录；缺失回退聚焦目录 | 不可用或无目录时置灰并提示 |

- 未绑定会话的标题下显示「未绑定工作目录 · 跟随聚焦目录 X」，明确告知回退规则。
- 绑定失效会话显示 warn 样式「绑定工作目录 legacy-dir · 不可用」。

## 4. 三向跳转规格

### 4.1 对话

- 按目标目录筛选绑定该目录的 RoleAgent 会话（等价现有 findBoundConversations 语义：按 updatedAt 倒序；排除无就绪 RoleAgent 参与者的会话）。
- **1 个候选**：直接 setView("chat") + selectSession(id) 跳转。
- **多个候选**：在工具栏左侧弹出候选气泡，展示标题、RoleAgent、最近活跃时间，当前会话标记「当前」；支持点击、↑↓ 切换、Enter 确认、Esc 关闭。
- **0 个候选**：气泡空态「当前工作目录暂无绑定的 RoleAgent 对话」+「新建 RoleAgent 对话」按钮；打开现有 NewConversationDialog（增加可选 initialWorkspaceId / initialDirectoryId props 预选工作区与目录），创建后写回绑定目录并跳转。
- 目标目录失效时按钮置灰并提示，不发起查询。

### 4.2 工作目录（文件编辑区域）

- 切换到文件编辑主区域；若目标目录与当前聚焦目录不同，调用现有 useWorkDirectoryOps(workspaceId).focusDir(dir)（内部走 workspaceFocusDirectory + 查询失效 + 错误 toast）。
- 资源管理器侧栏处于 hidden / collapsed 时恢复展开（保留既有宽度），确保能看到该工作目录文件树。
- 文件编辑区域内已经是目标目录时仍可点击：若侧栏收起则展开并提示，否则仅给出轻柔提示。

### 4.3 终端

- 切换到终端主区域，定位到该目录的终端。
- 实现注意（生产阶段）：先 await hydrateTerminalSessions() 避免新建桶覆盖已持久化会话；随后 setActiveTerminalDir(workspaceId, dir.id)。
- 该目录**已有终端**：激活 activeTerminalByDir 记忆的 tab（失效则回退最后一个）；keep-alive 语义不变。
- 该目录**无终端**：复用 createTerminalInstance({ workspaceId, dirId, existing }) 新建并 addTerminal，自动成为活动终端；随后 TerminalView 懒挂载 PTY。
- 目标目录失效时置灰并提示，不新建终端。

## 5. 大纲整合

- 原实现：MonacoTab 编辑器右上角的悬浮控件组内包含「大纲」按钮（旁边是 Markdown </> 切换），大纲面板为编辑器内右侧 11vw 浮层。
- 新方案：
  - 从 MonacoTab 移除 outline 按钮与 outline 浮层 / 相关 useClickOutside；**保留 Markdown </> 视图切换在原位**。
  - MonacoTab 把当前活动文件的符号列表（现有 LSP documentSymbol 300ms 防抖 + 正则 extractSymbols 兜底，覆盖 Markdown WYSIWYG）与 jumpToLine 能力注册到轻量外部注册表（建议 src/lib/editor-ext/activeOutline.ts，useSyncExternalStore 订阅）；卸载 / 切文件 / WYSIWYG 切换时清理或更新。
  - 工具栏「大纲」按钮在工具栏左侧展开大纲浮层：宽约 246px、max-height 74vh、可滚动；顶部标题 + 当前文件路径；每行 kind 徽标 + 符号名 + 行号，按层级缩进；当前定位行高亮。
  - 点击符号调用 jumpToLine（保持既有 reveal + flash 逻辑）；键盘 ↑↓ 在符号间移动焦点，Enter 触发定位，Esc 关闭并回到大纲按钮；点击外部关闭。
  - 非编辑区不显示大纲按钮；编辑区无符号文件（如 PNG 预览、纯 JSON 等）按钮置灰，点击 toast「当前文件暂无可导航符号」。

## 6. 状态与边界

| 状态 | 表现 |
|---|---|
| 非三个主区域（看板 / 设置 / Git 等） | 不渲染工具栏；原型中显示占位说明 |
| 工作目录已失效 | 三个跳转按钮置灰；点击 toast 原因；不发起聚焦 / 新建终端 |
| 未绑定目录会话 | 回退聚焦目录；标题下提示回退关系 |
| 目标目录无绑定会话 | 对话气泡空态 + 新建入口（预选目录） |
| 目标目录无终端 | 跳转时自动新建终端；手动切目录看到空态 +「新建终端」按钮 |
| 未打开可编辑文件 | 大纲按钮置灰（或按实现可选择隐藏；原型采用置灰提示以保持工具栏形状稳定） |
| 资源管理器收起 | 工作目录跳转自动展开 |
| 流式 / 输入中 | 工具栏跳转不打断其他区域状态：终端 keep-alive、聊天草稿仅原型不保留；生产实现仅切换 activeArea，不销毁后台会话/PTY |

## 7. 键盘与可达性

- 所有工具栏按钮为原生 button，带 aria-label / title / aria-current / aria-pressed / aria-disabled。
- 焦点环使用 2px accent outline，offset 2px；高对比主题同样清晰。
- Esc：优先关闭弹窗 → 候选气泡 → 大纲浮层，并归还焦点到触发按钮。
- ↑↓ 在候选会话气泡或大纲浮层内移动焦点/选择；Enter 确认（原生按钮或全局处理）。
- 点击外部关闭气泡/浮层；弹窗有遮罩且 Esc 可关闭。

## 8. 原型演示指南

打开 prototypes/right-float-toolbar/index.html（双击即可，无需服务器）：

1. **多候选对话**：默认在对话 s1（nuomi-core），点顶部「文件编辑」→ 工具栏「对话」→ 出现 2 个候选气泡（内核重构 / 前端样式排查），↑↓ + Enter 或点击选择跳转。
2. **单候选对话**：左侧选「文档站更新」（绑定 docs-site）→ 切到文件编辑 → 点「对话」直接跳回该会话。
3. **零候选 + 新建对话**：文件编辑右栏「工作目录」切到 web-app → 点「对话」出现空态 →「新建 RoleAgent 对话」→ 创建并跳转（新会话绑定 web-app）。
4. **未绑定回退**：左侧选「临时提问」→ 标题下显示「未绑定工作目录 · 跟随聚焦目录 nuomi-core」，工具栏仍可跳转。
5. **绑定失效禁用**：左侧选「旧目录会话」→ 绑定 legacy-dir 不可用，工具栏三个跳转按钮置灰，点击 toast 提示。
6. **跳终端自动新建**：左侧选「文档站更新」→ 点工具栏「终端」→ 切到终端区并在 docs-site 下自动新建终端（原本 0 个终端）。对比：在终端底部导航点 docs-site 显示空态 + 新建按钮。
7. **跳工作目录展开资源管理器**：资源管理器右上角收起按钮折叠侧栏 → 从对话或终端点「工作目录」→ 切到编辑区、聚焦目标目录并恢复展开资源管理器。
8. **大纲**：文件编辑打开 toolbar.ts → 点工具栏「大纲」→ 左侧出现符号列表（ToolbarTarget / resolveTargetDirectory / jumpToConversation / jumpToWorkDirectory / jumpToTerminal）→ 点击符号定位并高亮对应行。切换到 README.md 可见标题大纲；点右上角 </> 切换源码/所见即所得（保留原位）。聚焦 docs-site 打开 logo.png → 大纲按钮置灰，点击提示「当前文件暂无可导航符号」。
9. **五主题**：顶部状态条右侧切换纸白 / 黑板 / 网格 / 电纸 / 高对比。
10. **范围演示**：左侧导航点「看板」「Git」等 → 主区域显示占位说明，不渲染悬浮工具栏。

## 9. 实现落点（待确认后实施）

- 新增：
  - src/features/shell/right-toolbar/RightFloatToolbar.tsx — 工具栏、候选气泡、空态、大纲浮层
  - src/features/shell/right-toolbar/useToolbarTargets.ts — 目标目录解析与三类跳转动作
  - src/lib/conversation/boundConversations.ts — 从 editor-selection/selectionActions.ts 抽取共享绑定会话查询
  - src/lib/editor-ext/activeOutline.ts — 活动编辑器大纲注册表
- 修改：
  - ConversationView.tsx（chat 对话表面）、EditorArea.tsx（编辑列）、TerminalArea.tsx（终端列）挂载 RightFloatToolbar
  - MonacoTab.tsx：移除原大纲按钮/浮层，发布大纲数据与 jumpToLine 到注册表
  - NewConversationDialog.tsx：新增可选 initialWorkspaceId / initialDirectoryId props
  - selectionActions.ts：改为复用 boundConversations 助手
  - i18n/locales/zh-CN.json、en.json：工具栏、空态、提示、大纲浮层文案
  - principle.md：实现完成后补写机制原理（三向绑定解析、终端水合时序、大纲外部注册表）
- 测试：新增 RightFloatToolbar.test.tsx（显示范围、目标解析、单/多/零候选、新建预选、终端激活/新建/水合、失效禁用、大纲开关与跳转、键盘）；更新 MonacoTab.test.tsx 与相关壳层测试。

## 10. 非目标

- 不整合 Markdown </> 视图切换与「切换工作区」入口（按确认结论保留原位）。
- 不在非主区域页面（看板 / Git / 设置等）显示工具栏。
- 不改变终端按目录隔离、keep-alive、会话恢复等既有语义。
- 不改变 RoleAgent 绑定模型（workDirectoryId 仍由 sessions 表与 NewConversationDialog 维护）。
- 不修改已发布的 SQL migrations 或 Rust IPC 契约（现有 DTO 已满足需要，NewConversationDialog 仅前端 props 扩展）。

---

## 11. 实施记录（2026-12-17）

确认：2026-12-17 · 用户确认原型与设计说明（「可以」），按本说明进入 src/ 实施。

### 实际落点

- 新增 src/features/shell/right-toolbar/RightFloatToolbar.tsx（工具栏、候选会话气泡、空态、大纲浮层、Esc/↑↓ 键盘与焦点归还）
- 新增 src/features/shell/right-toolbar/useToolbarTargets.ts（resolveToolbarTarget 纯函数 + 上下文查询 hook）
- 新增 src/lib/conversation/boundConversations.ts（从 selectionActions.ts 抽取共享的绑定会话查询）
- 新增 src/lib/editor-ext/activeOutline.ts（活动编辑器大纲注册表，useSyncExternalStore）
- 修改 src/features/shell/MonacoTab.tsx（移除原大纲按钮/浮层，发布 symbols + jumpToLine，保留 Markdown </> 与虚拟文档徽章）
- 修改 src/features/conversation/ConversationView.tsx、src/features/shell/EditorArea.tsx、src/features/terminal/TerminalArea.tsx（分别挂载 chat / workbench / terminal 表面）
- 修改 src/features/conversation/new/NewConversationDialog.tsx（initialWorkspaceId / initialDirectoryId / onCreated）
- 修改 src/features/editor-selection/selectionActions.ts（findBoundConversations 委托共享助手）
- 修改 src/i18n/locales/zh-CN.json、en.json（rightToolbar 命名空间，33 个键一致）
- 测试：新增 RightFloatToolbar.test.tsx（11 例）、useToolbarTargets.test.ts（6 例）；更新 MonacoTab.test.tsx 大纲用例、NewConversationDialog.test.tsx 预选用例

### 与原型 / 说明的偏差

- 原型在成功跳转时显示演示 toast；生产实现仅在目标不可用、解析中或失败时提示，成功跳转直接呈现目标区域，避免导航噪音。
- 对话区解析绑定会话期间（["conversation", id] 查询 pending）三个跳转按钮置灰并提示「正在解析绑定的工作目录…」，避免提前回退到错误目录。
- 终端跳转不额外 toast 自动新建成功；新建结果直接体现在终端 tab 与视口中，失败时 toast。
- 大纲按钮在文件编辑区始终渲染；无打开文件或无符号时置灰，点击 toast 说明（与原型一致）。
- 生产实现完全使用既有 WorkspaceEntryDto / ConversationDto / TerminalDto 与 IPC；无 Rust 契约、migration 或新增持久化状态。

### 验证记录

- pnpm typecheck 通过
- pnpm lint 通过
- 相关 vitest：RightFloatToolbar + useToolbarTargets + MonacoTab + NewConversationDialog 4 文件 32 例通过；shell / conversation / terminal / editor-selection 相关 56 文件 391 例通过

### 审查修复补强（2026-12-17）

- **终端水合单飞**：uiStore 增加模块级 terminalHydrationPromise；hydrateTerminalSessions 在首次加载进行中时让后续调用方等待同一 Promise，避免在终端区快速点击跳转时提前建桶导致持久化终端被跳过或覆盖；新增「水合未完成时点击跳转终端」回归用例。
- **异步跳转代际取消**：RightFloatToolbar 用 actionSeqRef 统一代际 + chatBusy/terminalBusy；任何新的工具栏动作都会使旧请求失效，await 之后校验代际与工作区；终端按钮双击在首个请求完成前被忽略，不再重复建终端；新增「双击终端只建一个」与「对话查询中切工作目录取消旧结果」两个回归用例。
- **右侧留白**：三个主表面为 56px 工具栏预留 pr-16 右侧空间（对话内容区、编辑列、终端列），不再遮挡消息文本、Monaco 代码/滚动条与终端输出/滚动条。
- **侧栏层级**：工具栏根容器 z-index 调整为 z-[15]（低于 AgentSidebar 的 z-20），打开 Agent 详情侧栏时工具栏被侧栏覆盖而不会反向遮挡侧栏。
- **验证**：pnpm typecheck、pnpm lint 通过；RightFloatToolbar + useToolbarTargets 20 例通过；相关套件 57 文件 402 例通过。

### 第二轮审查修复（2026-12-17）

- **全部终端创建入口水合**：新增 createAndAddTerminal（先 await hydrateTerminalSessions，再基于水合后的终端桶读取 existing/activeDirId，再 create + add）。FileTree 运行、RunEntryButtons、TerminalArea 空态新建、TerminalTabs [+] 统一改用它；persistTerminalSessions 在水合 Promise 未完成时延迟到水合结束再写入，避免覆盖持久化 blob。新增 createTerminal.test.ts 与 uiStore.terminalSessions persist-defer 用例。
- **工具栏异步动作随卸载/关闭失效**：RightFloatToolbar 增加卸载清理与 Esc/外部点击取消（均推进 actionSeqRef 并清 busy）；await 之后除代际/工作区外还校验 isSurfaceActive（chat 表面要求 activeArea=chat 且 view=chat，其余表面要求 activeArea 匹配当前表面），防止用户离开后异步结果抢占导航；新增卸载取消回归用例。
- **划词浮层 clamp 对齐内容区**：EditorSelectionHost 与 AskQaPanel 的横向 clamp 改为读取 editorColumn 的计算 padding（paddingLeft/paddingRight），约束在内容盒内，不再落入右侧 64px 留白或覆盖工具栏。
- **验证**：pnpm typecheck、pnpm lint 通过；right-toolbar 2 文件 21 例 + createTerminal 1 例 + editor-selection 等通过；相关套件 58 文件 405 例通过。

### 第三轮审查修复（2026-12-17）

- **目标上下文变化取消在途请求**：RightFloatToolbar 计算 targetContextKey（surface / workspaceId / dirId / invalidReason / selectedSessionId）并用 ref 跟踪；context 变化时 effect 调用 invalidateAsyncActions 并关闭候选气泡。两个异步跳转在 await 后额外校验 contextStillCurrent（context key ref + 实时 selectedSessionId + terminal 表面的实时 activeDirId），旧目录/旧会话的迟到结果不再弹气泡或跳转。新增「查询中切换选中会话取消旧结果」回归用例。
- **文件树 / Run 入口不再无条件切换终端区**：FileTree 与 RunEntryButtons 增加 mountedRef（StrictMode 安全：setup 置 true、cleanup 置 false），createAndAddTerminal 完成后仅在仍挂载、activeWorkspaceId 仍匹配、activeArea 仍为 workbench 或 terminal 时才 setActiveArea("terminal")。RunEntryButtons 新增等待期间切换工作区不切区域的回归用例。
- **验证**：pnpm typecheck、pnpm lint 通过；right-toolbar 2 文件 22 例 + RunEntryButtons / FileTree / terminal 等定向 8 文件 57 例通过；相关套件 58 文件 407 例通过。

---

## 12. 玻璃化设计（v2 草案 · 2026-12-21）

> 状态：**已实现**（确认：2026-12-21 · 用户选择「通透」档位，按本设计进入 src/ 实施）。  
> 关联需求：右侧悬浮栏使用透明背景 + 玻璃效果；悬浮栏已覆盖内容（不占用内容页面积），本次只调整材质。

### 12.1 已确认的决策

| 问题 | 结论 |
|---|---|
| 玻璃效果范围 | **竖向悬浮栏 + 向左展开的候选会话 / 大纲浮层**统一玻璃材质 |
| eink-paper / high-contrast 主题 | 与其余主题共用同一「通透」玻璃参数（初版曾自动降级为高不透明；2026-12-21 用户反馈改为自定通透度，不再降级） |
| 实施门禁 | 原型确认前不修改任何 `src/` 文件 |

### 12.2 视觉参数（原型三档可在顶部状态条实时切换）

| 档位 | 底色（悬浮栏 / 浮层） | 模糊 | 边框 / 高光 / 投影 |
|---|---|---|---|
| 轻磨砂（推荐） | `--raised` 62% / 74% | `blur(14px) saturate(1.35)` | 边框 `--ink` 45%；内高光 `#fff` 26%；投影 `0 10px 28px -12px` `--ink` 40% |
| 通透（选定，已按反馈再调清） | `--raised` 12% / 26% | `blur(4px) saturate(1.15)` | 边框 32%；内高光 22%；投影 `0 8px 24px -12px` 32% |
| 实底（对照） | `--raised` 100% / 100% | `none` | 原实底描边 + 手绘阴影 |

- 按钮 hover 底色改为 `color-mix(in srgb, var(--overlay) 72%, transparent)`，避免玻璃上出现实心色块。
- 浮层底色不透明度比竖条略高（74% vs 62%），保证候选会话/大纲长列表文字可读。
- 原型将竖条本体拆为 `.float-toolbar`（定位根）> `.float-toolbar-bar`（玻璃容器），浮层与竖条本体平级，避免嵌套 `backdrop-filter` 导致浮层模糊失效；生产端根容器与工具条/浮层本来就是兄弟节点，无此问题。

### 12.3 主题适用规则

五套主题（paper-light / chalkboard-dark / grid-notebook / eink-paper / high-contrast）共用同一「通透」玻璃参数，无主题特殊覆盖；电纸 / 高对比不再自动降级为实底（2026-12-21 用户反馈调整，此条取代 12.1 表格中的初版降级结论）。

### 12.4 令牌映射（生产实施参考）

- 原型 `--raised` ↔ 生产 `rgb(var(--nuomi-surface-raised-rgb) / <alpha>)`
- 原型 `--ink` ↔ 生产 `--nuomi-ink-rgb` / `rgb(var(--nuomi-surface-raised-rgb) / ...)` 与半透明边框 `border-ink-muted/..` 或 `border-ink/..`
- 生产可在 `src/styles/global.css` 增加组件类（使用现有 RGB 令牌 + `backdrop-filter`），并为 `[data-theme="eink-paper"]`、`[data-theme="high-contrast"]` 写降级覆盖；不新增 hex 颜色令牌，避免触发 `themeContrast.test.ts` 的 hex↔rgb 守卫。
- 需修改：`RightFloatToolbar.tsx` 的工具条容器、候选气泡弹层、大纲浮层三处 class；其余交互/布局/层级（z-[15]）不变。

### 12.5 原型验证与确认

- 验证：浏览器打开原型，5 套主题 × 3 档玻璃强度切换正常；悬浮栏与浮层计算样式分别为 62%/74% 透明底 + `blur(14px) saturate(1.35)`，高对比主题降级为 96% 底 + `no blur`；浮层不在玻璃容器内嵌套；键盘 ↑↓/Enter/Esc 与原有交互未受影响。
- 确认记录：2026-12-21 · 用户选择「通透」档位；首次实施 45%/58% + blur(20px) 后用户反馈「背景不是透明的，看不到编辑页的内容」，调清为 18%/34% + blur(6px)；二次反馈要求电纸/高对比也使用自定通透度、所有主题继续调低毛玻璃，最终定稿：悬浮栏 12% / 浮层 26% 底色 + blur(4px) saturate(1.15)，删除全部主题降级覆盖。

### 12.6 实现落点与验证（2026-12-21）

- 修改 src/styles/global.css：新增 .glass-panel（浮层：26% 底色、ink 32% 边框、内高光 22% + 柔和投影、blur(4px) saturate(1.15)）与 .glass-panel-bar（工具条竖条：12% 底色）；五套主题共用同一参数，不再包含任何 [data-theme] 降级覆盖。
- 修改 src/features/shell/right-toolbar/RightFloatToolbar.tsx：工具条容器加 glass-panel glass-panel-bar，候选会话气泡与大纲浮层加 glass-panel，移除原 bg-surface-raised / border-ink-muted/60 / shadow-lg|shadow-md；按钮 hover 改用 hover:bg-surface-overlay/70（原型为 72%，取 Tailwind 常用档 70%，视觉一致）。
- 未新增颜色令牌，无 hex↔rgb 守卫变更；令牌与降级规则均与原型一致。
- 验证：pnpm typecheck、pnpm lint 通过；vitest run right-toolbar + EditorArea + ConversationView + terminal + styles 共 10 文件 309 例通过。

