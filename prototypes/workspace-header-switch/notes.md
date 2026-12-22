# 「切换工作区」整合进「工作区」标题行 设计说明

> 状态：**已实现** · v1 · 2026-12-22
> 原型：[prototypes/workspace-header-switch/index.html](./index.html)
> 关联需求：将资源管理器侧栏工具行中的「切换工作区」独立按钮整合进「工作区」标题行（用户截图 + 箭头指向）。
> 确认：2026-12-22 · 用户回复「可以」，按本说明实施

## 1. 背景与目标

当前右侧资源管理器侧栏顶部结构（`src/features/shell/EditorArea.tsx` `EditorToolbar`）：

1. **工具行**：`[切换工作区]` + 扩展贡献的按钮（运行代码 / 构建应用 / 扩展）
2. **工作区行**：`工作区  <当前工作区名>`（静态文本，仅展示）

「切换工作区」按钮与下方「工作区」行语义重复，且独占工具行首位。目标：

- 移除独立「切换工作区」按钮，工具行只保留扩展动作与运行入口。
- 「工作区」标题行本身成为切换入口 —— 整行可点击，打开既有 `WorkspaceListDialog`。

## 2. 已确认的决策

| 问题 | 结论 |
|---|---|
| 入口形态 | 「工作区」标题行整行作为按钮（含 chevron-down 指示），不新增小图标按钮 |
| 打开的内容 | 复用现有 `WorkspaceListDialog`（对话框形态、行内操作不变） |
| 工具行 | 不再渲染独立「切换工作区」按钮 |
| 折叠态图标坞 | `RightPanelDock` 保持现状（仅图标，无文字按钮，不涉及本次整合） |
| 隐藏态侧栏 | 不渲染，保持现状 |

## 3. 形态与位置

- **工具行**：`运行代码` / `构建应用` / `扩展`，样式不变。
- **工作区标题行**：
  - 整行 `<button type="button">`，宽度撑满侧栏，保留上边框分隔线。
  - 从左到右：`工作区`（加粗标签，muted） + 当前工作区名称（`font-mono`，单行省略截断） + 右侧 `chevron-down` 图标（复用现有 `Icon name="chevron-down"`）。
  - 名称保留 `title={displayName}`，悬停可看完整名称；按钮 `aria-label={t("workspace.switchWorkspace")}`（「切换工作区」），`title` 可提示「切换工作区 · 名称」。
- **交互态**：hover 时整行背景 `bg-surface-overlay`、文字转 `text-ink`、chevron 转 `text-ink-accent`；focus-visible 显示 `ring-2 ring-ink-accent`；active 轻微加深。五套主题（paper-light / chalkboard-dark / grid-notebook / eink-paper / high-contrast）均使用设计令牌。
- **旧版对照**：顶部状态条提供「新版 / 旧版」切换；旧版工具行首位为独立「切换工作区」按钮，工作区行为静态文本（无 hover / 无箭头 / 不可聚焦）。

## 4. 交互与键盘规格

| 操作 | 行为 |
|---|---|
| 点击工作区行 | 打开「切换工作区」对话框（`WorkspaceListDialog`），`aria-expanded="true"` |
| `Enter` / `Space`（行聚焦时） | 同点击（原生 button 行为） |
| 对话框内 `↑` / `↓` / `Home` / `End` | 移动高亮行（当前工作区初始高亮） |
| 对话框内 `Enter` | 激活高亮行（当前工作区行为 no-op） |
| 点击其他工作区行 | 切换工作区、关闭对话框、toast「已切换工作区」、标题行名称即时更新 |
| `Esc` / 「取消」 / 点击遮罩 | 关闭对话框、不改状态，焦点返回工作区行按钮（旧版则返回旧按钮） |
| 点击「新增工作区」 | 打开现有 `WorkspaceCreateDialog`（本原型仅 toast 示意） |
| 对话框内 `Tab` | 焦点在对话框控件间循环（现有 Dialog 行为） |

## 5. 状态与边界

- **长名称**：`min-w-0 flex-1 truncate`，省略号截断；chevron 固定不被挤压；`title` 与 `aria-label` 提供完整信息。
- **无名称回退**：沿用现有 `displayName = openWorkspace?.name ?? openWorkspace?.label ?? openWorkspace?.labelFull ?? root`。
- **工作区切换失败 / 脏文件守卫**：沿用 `WorkspaceListDialog` 现有 `requestSwitchToWorkspace` 守卫逻辑，不在本原型重复。
- **对话框关闭后焦点**：返回触发的工作区行按钮（原型已演示）。
- **旧版按钮兼容**：保留 `aria-label={t("workspace.switchWorkspace")}` 在新版行按钮上，现有测试 `getByRole("button", { name: "切换工作区" })` 语义不变。

## 6. 预估实现落点（确认后进入 `src/`）

- `src/features/shell/EditorArea.tsx` → `EditorToolbar`：删除工具行独立按钮；工作区行改为 `<button>`，右侧加 `<Icon name="chevron-down" size={12} />`。
- `src/features/shell/WorkspaceListDialog.tsx`：不改。
- i18n：如需新增提示文案键，同步 `zh-CN.json` / `en.json`（保持键序一致、原子写盘）。
- 测试 `src/features/shell/EditorArea.test.tsx`：现有用例保持通过，补充「工具行无独立按钮 / 行按钮打开对话框 / 键盘 Enter 打开 / 名称 title 保留」断言。

## 6.1 实现落点（2026-12-22）

- `src/features/shell/EditorArea.tsx` → `EditorToolbar`：删除工具行独立「切换工作区」按钮；工作区行改为整行 `<button type="button" aria-label={t("workspace.switchWorkspace")} aria-haspopup="dialog" aria-expanded={switchOpen}>`，名称 `<span className="min-w-0 flex-1 truncate font-mono" title={displayName}>` 保留完整名称 tooltip，右侧加 `<Icon name="chevron-down" size={12} />`；hover 用 `hover:bg-surface-overlay hover:text-ink`，focus 用 `focus-visible:ring-2 focus-visible:ring-ink-accent`。
- `src/features/shell/WorkspaceListDialog.tsx`：未改动（复用）。
- i18n：未新增键（复用 `workspace.switchWorkspace` / `workspace.current`）。
- 测试 `src/features/shell/EditorArea.test.tsx`：新增「工作区标题行本身即切换入口（无独立按钮）」用例，校验唯一入口、dialog 语义与 `aria-expanded` 翻转；既有用例全部保持通过。
- 偏差：无（键盘 Enter/Space 由原生 button 语义提供，未额外写 JS 监听；对话框内 ↑↓/Enter/Esc 沿用 WorkspaceListDialog 现有行为）。

## 7. 不改动项 / 范围外

- `RightPanelDock` 折叠态切换图标、`WorkspaceBottomBar`、工作目录操作（聚焦 / 挂载 / 移除）。
- `WorkspaceListDialog` 的视觉与行内移除 / 新增流程。
- 资源管理器侧栏其他工具按钮的布局与扩展机制。
