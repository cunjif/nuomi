# 已实现 · v1 · 2026-12-19 · 关联需求：工作目录拖动排序动效

> 入口：`index.html`（双击打开，无构建、无网络）。确认前不进入 `src/`。

## 1. 目标与现状

当前 `WorkspaceBottomBar` 的竖向工作目录列表已支持 Pointer Events 拖动排序并落库，但拖动反馈只有"源行 50% 透明 + 目标行 ring 描边"，松手会瞬间跳变。本原型定义一套贴合纸面手绘质感、克制而清晰的「抬起 — 让位 — 落位」动效，并补齐键盘排序与减弱动效降级。

## 2. 动效设计

视觉语言：不旋转、不弹跳过度；只动 `transform` / `opacity` / 颜色；阴影与描边沿用既有纸面手势（`shadow-sketch-*`、wobbly 圆角、accent 赭红/暗色蓝）。

### 状态机

`idle → pending（按下未超过 4px）→ dragging → settle（落位/取消飞行）→ idle`

| 状态 | 行为 |
|---|---|
| pending | pointerdown 记录起点与抓取偏移；移动 < 4px 松手不做任何改动 |
| dragging · 抬起 | 原位行变虚线占位槽（内容 `opacity-0`，虚线 accent 边框 + 6% accent 底）；portal 到 body 的幽灵行跟随指针，`scale(1.02)`、`bg-surface-raised`、`shadow-sketch-md` |
| dragging · 让位 | 不改 DOM 顺序（避免 pointer capture 因节点移动失效）：占位槽 transform 平移到目标槽位，被跨越的兄弟行反向平移一个 stride；列表行统一 180ms 缓动 |
| drop · 移动 | 幽灵行 160ms 飞向占位槽并淡出；列表立即提交最终顺序（视觉位置与拖动中一致，无跳变）；落位行 240ms accent 底色淡出；成功提交 IPC |
| drop · 原地 | 幽灵行 140ms 飞回原位并淡出，不提交 |
| cancel（Esc / pointercancel） | 幽灵行 140ms 飞回原位，兄弟行 180ms 回位，占位槽恢复成正常行，不提交 |

### 参数

| 阶段 | 时长 | 缓动 |
|---|---|---|
| 抬起 | 120ms | ease-out |
| 让位 / 占位槽平移 | 180ms | `cubic-bezier(0.2, 0.8, 0.2, 1)` |
| 落位飞行 | 160ms | `cubic-bezier(0.2, 0.8, 0.2, 1)` |
| 原地/取消回家 | 140ms | `cubic-bezier(0.2, 0.8, 0.2, 1)` |
| 落位提示 | 240ms | ease-out |
| 起拖阈值 | 4px | — |
| 边缘自动滚动 | 边缘 12px / 8px per frame | — |

### 关键实现权衡

1. **拖动期间不重排 DOM**：真实行保持原顺序，仅用 transform 排列成"最终槽位"。既保住 handle 的 pointer capture，又让 drop 时切换成最终数组渲染时视觉零跳变。
2. **占位槽兼任落点指示**：移除了旧的 `ring` 高亮，避免两套落点提示打架。
3. **幽灵行 portal 到 `document.body`**：列表是 `overflow-y: auto` 且未来可能有 transform 祖先，fixed 直接放在列表内会被裁切（与 `Dialog.tsx` 同做法）。
4. **键盘排序**：handle 聚焦后 ↑/↓ 移动一项并提交；同时用 FLIP 过渡与 `aria-live=polite` 播报位置。
5. **落位顺序先本地后服务端**：实现时列表用本地 `pendingOrder` 顶住，等 workspace 查询刷新后释放；IPC 失败则回滚并保留现有 toast。
6. **减弱动效**：`prefers-reduced-motion: reduce`（原型另提供复选框模拟）下所有时长归零，直接呈现占位槽/最终顺序，排序逻辑与键盘操作不变。

## 3. 原型可验证项

- [ ] 拖动 handle 超过 4px：源行变虚线槽、幽灵行抬起跟随、阴影出现
- [ ] 上下跨越其他行：兄弟行/占位槽平滑让位，无闪烁或抖动
- [ ] 松手：幽灵行飞入槽位并淡出，落位行闪一下；顺序保持
- [ ] Esc 或 pointercancel：取消且不提交
- [ ] 原地松手：无提交、幽灵飞回
- [ ] 列表滚到边缘：触发自动滚动并更新落点
- [ ] 键盘 ↑/↓ 排序 + 读屏播报
- [ ] 删除 / 右键菜单 / 添加目录（用于验证滚动）可用
- [ ] paper-light 与 chalkboard-dark 主题下视觉一致
- [ ] 勾选"减弱动效"或系统开启 reduced-motion：无动画但流程正确

## 4. 待确认

- 视觉风格：是否接受"无旋转、轻抬起 + 虚线槽 + 柔和缓动"的克制方案？
- 是否把键盘 ↑/↓ 排序纳入本期实现范围（计划中已列）？
- 是否接受边缘自动滚动与落位 accent 闪现？

确认：2026-12-19 · 用户确认「可以」：接受克制抬起方案、键盘 ↑/↓ 排序、边缘自动滚动与落位 accent 闪现，进入 `src/` 实施。

## 5. 实现落点

- `src/features/shell/useWorkdirDragReorder.ts`（新增）— 拖动状态机：4px 阈值、窗口级 pointer 监听 + pointer capture、列表项 offsetTop 几何计算落点、rAF 幽灵位移、边缘自动滚动、Esc 取消、键盘 ↑/↓ + FLIP、reduced-motion 归零、aria 播报状态。
- `src/features/shell/WorkspaceBottomBar.tsx` — 锚定 listRef / 行 data-workdir-id / handle data-workdir-handle；占位槽虚线样式（`[&>*]:opacity-0` + 虚线 accent 边框）；`createPortal` 幽灵层（`group-[.lifted]` 抬起缩放 / `group-[.flying]` 淡出）；`pendingOrder` 乐观顺序直到 workspace 查询同步；sr-only `role=status` 播报。
- `src/features/shell/useWorkDirectoryOps.ts` — `reorderDirs` 返回 `Promise<boolean>`，失败 toast 并供组件回滚乐观顺序。
- `src/i18n/locales/{zh-CN,en}.json` — 新增 `workspace.reorderMoved`。
- `src/features/shell/WorkspaceBottomBar.test.tsx` — 补充拖动重排（含未挂载目录保位）、4px 阈值、Esc 取消、键盘 ↑/↓、减弱动效下无残留幽灵；共 16 例通过。

### 偏差说明

- 落位强调色使用 `bg-ink-accent/10` + 颜色过渡（240ms 后移除）而非独立 keyframes；视觉目标一致且复用既有 token。
- 取消时幽灵 140ms 回家、兄弟行 180ms 回位，组件在 `max(140,180)` 后清理占位状态，避免提前取消 transform 过渡造成回弹跳变。
- 原型复选框仍保留用于演示；生产实现读取系统 `prefers-reduced-motion`，不暴露手动开关。
