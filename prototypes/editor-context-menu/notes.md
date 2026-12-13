# 文件编辑区右键菜单（Editor Context Menu）设计说明

> 状态：已实现 · 2026-12-13  
> 确认：2026-12-13 · 用户确认「可以，实现」；按 P0/P1 实施。  
> 原型：prototypes/editor-context-menu/index.html  
> 关联需求：工作区「文件编辑」tab 新增右键窗口，支持复制、拷贝、代码跳转等，参考 VS Code 右键

## 1. 需求解读

- 原话中的「邮件窗口」按同音「右键窗口」理解；「复制、拷贝」按 VS Code 的复制/剪切/粘贴一组文本操作理解。
- 范围：整个「文件编辑」tab，包括源码编辑器、Markdown 所见即所得、打开的标签页、预览/只读临时文件；文件树已有右键菜单，沿用同一视觉与交互。
- 关键决策（已与用户确认）：Monaco 自带的右键菜单**完全替换**为项目自绘菜单，统一五套主题与手绘视觉。

## 2. 目标与非目标

### 目标

- 右键即可完成日常编辑：撤销/重做、剪切/复制/粘贴、全选。
- 右键即可代码导航：转到定义、查看定义、转到类型定义、转到实现、查找引用、重命名符号。
- 右键即可文件操作：保存、格式化、复制路径/相对路径、在文件树中显示。
- 标签页右键：关闭、关闭其他、关闭全部、复制路径、在文件树中显示。
- 所有表面共用同一个菜单组件、同一套键盘规则、同一套 i18n 文案。
- 未保存文件永远不会被静默关闭。

### 非目标

- 不新增任何语言服务能力；代码跳转复用现有 F12 / Alt+F12 / Shift+F12 通路。
- 不实现 VS Code 菜单全集：折叠、命令面板、更改所有匹配项、代码操作、Emmet 等本期不做。
- 不做多级子菜单（例如把「转到定义」家族折叠成二级菜单）。
- 不改 Rust 核心、IPC 契约或存储。

## 3. 表面矩阵

| 表面 | 触发元素 | 菜单内容 | 归属组件 |
|---|---|---|---|
| Monaco 源码 | 编辑器文本区 | 编辑 + 导航 + 文件 | MonacoTab |
| Markdown 所见即所得 | 渲染块/聚焦 textarea | 编辑 + 复制路径 + 切换源码 | wysiwyg-markdown |
| 可编辑临时文件 | Monaco 文本区 | 同 Monaco 源码 | EditableTempFileTab |
| 只读临时/库文件 | 文本区 | 复制选中 + 复制路径 | TempFileTab |
| 预览面板 | 渲染内容 | 复制选中 + 全选 + 复制路径 | MonacoTab 预览容器 |
| 标签页 | tab 条 | 关闭族 + 路径 + 定位 | FileTabs |
| 文件树 | 节点/空白 | 沿用现有文件菜单 | FileTree |

## 4. 菜单规格

### 4.1 源码编辑器（Monaco）

| 分组 | 菜单项 | 快捷键 | 启用条件 | 执行 |
|---|---|---|---|---|
| 历史 | 撤销 | Ctrl+Z | 模型可撤销 | editor.trigger('', 'undo') |
| 历史 | 重做 | Ctrl+Shift+Z | 模型可重做 | editor.trigger('', 'redo') |
| 剪贴板 | 剪切 | Ctrl+X | 有非空选区且可写 | editor.action.clipboardCutAction |
| 剪贴板 | 复制 | Ctrl+C | 有非空选区 | editor.action.clipboardCopyAction |
| 剪贴板 | 粘贴 | Ctrl+V | 可写且剪贴板可读 | 读剪贴板后 executeEdits |
| 剪贴板 | 全选 | Ctrl+A | 模型存在 | editor.action.selectAll |
| 导航 | 转到定义 | F12 | 动作已注册 | nuomi.gotoDefinition → editor.action.goToDefinition |
| 导航 | 查看定义 | Alt+F12 | 动作已注册 | editor.action.peekDefinition |
| 导航 | 转到类型定义 | — | 动作已注册 | nuomi.goToTypeDefinition |
| 导航 | 转到实现 | Ctrl+F12 | 动作已注册 | nuomi.goToImplementation |
| 导航 | 查找引用 | Shift+F12 | 动作已注册 | nuomi.goToReferences |
| 导航 | 重命名符号 | F2 | 动作已注册 | nuomi.lspRenameSymbol → editor.action.rename |
| 查找 | 查找 | Ctrl+F | — | actions.find |
| 查找 | 替换 | Ctrl+H | — | editor.action.startFindReplaceAction |
| 文件 | 保存 | Ctrl+S | 非只读 | saveRef.current() |
| 文件 | 格式化文档 | Shift+Alt+F | 存在格式化提供者 | editor.action.formatDocument |
| 文件 | 复制路径 | — | 路径可解析 | 写绝对路径到剪贴板 |
| 文件 | 复制相对路径 | — | 路径可解析 | 写相对路径到剪贴板 |
| 文件 | 在文件树中显示 | — | 文件属于工作区 | uiStore 发 reveal 请求 |
| 视图 | 切换源码/所见即所得 | — | 仅 Markdown | MonacoTab 现有 mdSourceMode |

说明：

- 扩展提供的动作（nuomi.*）可能因扩展被停用而不存在；菜单每次打开时用 editor.getAction(id) 探测，缺失则禁用并回退到 Monaco 内置动作。
- 「复制」按 VS Code 习惯：有选区复制选区；无选区时整行复制可作为后续增强，本期先禁用。
- 「格式化文档」在无提供者时禁用，不弹错误。

### 4.2 标签页

| 菜单项 | 启用条件 | 行为 |
|---|---|---|
| 关闭 | 始终 | 有脏标记时弹未保存确认框 |
| 关闭其他 | 始终 | 目标 tab 之外全部关闭；有脏文件时先确认 |
| 关闭全部 | 始终 | 有脏文件时先确认 |
| 复制路径 | 路径可解析 | 写绝对路径 |
| 复制相对路径 | 工作区文件 | 写相对路径；临时文件禁用 |
| 在文件树中显示 | 工作区文件 | 展开父目录、选中并滚动到节点 |

「关闭其他/关闭全部」需要在 uiStore 新增原子动作，不能由组件循环调用 closeFile（避免多次重渲染与脏状态竞态）。

### 4.3 Markdown 所见即所得

- 撤销、重做、剪切、复制、粘贴、全选：仅作用于当前聚焦块（textarea）；未聚焦时只提供复制选中文本与全选。
- 复制路径、切换源码/所见即所得。
- 明确限制：WYSIWYG 是「聚焦块转 textarea」模型，跨块撤销不连续；菜单不承诺跨块编辑。

### 4.4 预览 / 只读临时文件

- 复制选中文本、全选、复制路径、在文件树中显示（工作区文件）。
- 不提供保存、剪切、粘贴；只读语义必须显式。

### 4.5 文件树

- 沿用现有菜单：新建文件/文件夹、重命名、删除、复制、剪切、粘贴、复制路径、在沙箱中运行。
- 只统一视觉（同一 ContextMenu 组件）与键盘规则，不改变现有行为。

### 4.6 通用规则

- 分隔线分组固定，不随禁用项消失而塌陷。
- 禁用项保留在菜单位置，降低学习成本；不隐藏。
- 危险项（关闭脏标签、删除）用 danger 色，并二次确认。
- 所有文案走 i18n：editor.menu.* 与 tab.menu.*。

## 5. 交互规则

1. 定位：菜单左上角对齐指针；超出视口右/下边界时向左/上翻转，再夹到 8px 安全边距。
2. 右键定位光标：点击处在当前选区之外时，先把光标移到点击位置并清空选区；点击处在选区内时保留选区。
3. 右键不得触发浏览器原生菜单：Monaco 关闭 contextmenu 选项并 preventDefault；其他表面同样 preventDefault。
4. 关闭：Esc、点击菜单外、窗口失焦、滚动编辑区（可选）。执行菜单项后立即关闭。
5. 键盘：菜单打开后聚焦第一项；↑/↓ 循环、Home/End 首尾、Enter 执行、Esc 关闭；Tab 不进入菜单内部循环（保持简单）。
6. 焦点回归：关闭后焦点回到触发表面（编辑器/标签页/文档），避免键盘用户丢失位置。
7. 异步动作（粘贴、保存、复制路径）先关闭菜单，再用 toast 报结果；失败保留用户内容。
8. 未保存文件：关闭单个脏标签走现有两步确认；关闭其他/全部弹统一确认框，列出脏文件。
9. 只读文件：不显示保存/剪切/粘贴；复制与导航仍可用。
10. 主题：菜单背景/边框/阴影/快捷键颜色全部取设计令牌，五套主题下对比度达标。

## 6. 实现方案

### 6.1 文件落点

| 文件 | 改动 |
|---|---|
| src/components/ui/ContextMenu.tsx | shortcut 列、打开聚焦首项、↑↓/Home/End、Esc、禁用项跳过 |
| src/lib/clipboard.ts | 读写剪贴板的统一封装（读失败返回 null） |
| src/features/shell/editor-menu/monacoMenu.ts | Monaco 菜单项、动作 fallback、粘贴/复制路径 |
| src/features/shell/editor-menu/tabMenu.ts | 标签页菜单项 |
| src/features/shell/editor-menu/pathUtils.ts | 工作区绝对路径拼接 |
| src/features/shell/MonacoTab.tsx | 关闭原生菜单、DOM contextmenu、渲染菜单、Markdown 切换、预览只读菜单 |
| src/features/shell/FileTabs.tsx | 标签页右键、关闭其他/全部、复制/定位 |
| src/features/shell/DirtyCloseDialog.tsx | 关闭脏标签确认框 |
| src/features/shell/TempFileTab.tsx | 只读临时文件菜单（复制/全选/复制路径） |
| src/lib/editor-ext/builtin/wysiwyg-markdown.tsx | WYSIWYG 菜单、右键不进入编辑态、blur 守卫 |
| src/lib/editor-ext/types.ts | WYSIWYG 可选 onCopyPath / onToggleSource |
| src/lib/store/uiStore.ts | closeFiles / revealRequest / expandTreePaths |
| src/features/shell/FileTree.tsx | 消费 reveal 请求，展开祖先并滚动 |
| src/i18n/locales/zh-CN.json / en.json | editor.menu.*、tab.menu.*、tab.dirtyClose.* |

单文件控制在 200 行以内；构建器按表面拆分，避免 MonacoTab 继续膨胀。

### 6.2 ContextMenu 扩展

- 新增可选字段：shortcut?: string、keepOpen?: boolean（本期可不启用）。
- 键盘导航与 aria：role=menu / menuitem、aria-disabled、tabIndex=-1；打开时聚焦首个可用项。
- 位置计算沿用现有 useLayoutEffect 翻转逻辑；补充 8px 安全边距。
- 现有 FileTree 调用的字段不变，纯增量。

### 6.3 Monaco 接管

- 选项增加 contextmenu: false，阻止原生菜单。
- 通过 editor.onContextMenu 打开自绘菜单；若关闭 contextmenu 后该事件不再触发，则回退为在编辑器容器上监听 DOM contextmenu。两条路径都 preventDefault。
- 坐标：使用 browserEvent.clientX/clientY；用 editor.getTargetAtClientPoint 计算行列，按第 2 条交互规则处理选区。
- 动作调用优先 editor.getAction(id)?.run()，其次 editor.trigger；不存在则禁用。
- 粘贴：navigator.clipboard.readText() 后 editor.executeEdits('context-menu', [{ range, text }])，保留一次撤销栈；API 不可用或拒绝时禁用「粘贴」并提示用 Ctrl+V。
- 复制/剪切：优先 Monaco 内置剪贴板动作，确保与浏览器剪贴板一致。
- 复制路径：绝对路径复用 MonacoTab 现有 statusPath 计算；相对路径用 effectivePath（跨工作区引用取源路径）。

### 6.4 标签页与 Store

- uiStore 增加 closeOtherFiles(path, workspaceId) 与 closeAllFiles(workspaceId)，返回被跳过的脏文件列表，由组件决定弹确认还是 toast。
- 增加 revealPath: { workspaceId, path } | null 与 requestReveal(path, workspaceId)；FileTree 监听后展开祖先目录、设置 selectedPaths 并 scrollIntoView。
- 标签页右键复用现有 requestClose 的脏确认逻辑；不要复制一套关闭规则。

### 6.5 WYSIWYG 与预览

- WYSIWYG 在容器上监听 contextmenu；用 document.activeElement 判断是否有聚焦 textarea。
- 编辑命令用 execCommand（contenteditable/textarea 可用）；粘贴读剪贴板后 insertText；失败 toast。
- 预览容器在 MonacoTab 包一层 onContextMenu，只提供只读菜单，避免改每个 preview 插件组件。

### 6.6 i18n

- 新增 editor.menu 分组：undo/redo/cut/copy/paste/selectAll/gotoDefinition/peekDefinition/gotoTypeDefinition/gotoImplementation/findReferences/renameSymbol/find/replace/save/format/copyPath/copyRelativePath/revealInTree/toggleSource。
- 新增 tab.menu 分组：close/closeOthers/closeAll/copyPath/copyRelativePath/revealInTree。
- 新增未保存确认框文案：tab.dirtyCloseTitle/body/confirm/cancel。
- 中英文同键，禁止组件硬编码。

### 6.7 测试

- ContextMenu：键盘上下/回车/Esc、禁用项跳过、快捷键渲染、越界翻转。
- MonacoTab：右键不再出现原生菜单、菜单项调用对应动作、只读时保存/粘贴禁用、扩展停用时导航项禁用。
- FileTabs：右键菜单、关闭其他/全部、脏文件确认、复制路径调用。
- WYSIWYG：聚焦块内复制/粘贴/撤销、未聚焦时只读项。
- FileTree：reveal 请求展开目录并选中节点。

## 7. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| WebView 剪贴板读取被拒绝 | 右键粘贴不可用 | 打开菜单时探测 API；失败禁用并提示 Ctrl+V；若三平台验收仍不可用，再评估 tauri-plugin-clipboard-manager |
| contextmenu:false 后 onContextMenu 不触发 | 菜单打不开 | DOM contextmenu 监听兜底；P0 手测三平台 |
| 替换原生菜单丢失内置项（折叠、命令面板、更改所有匹配项） | 功能回退 | P0 覆盖高频项；命令面板/折叠按反馈追加；必要时保留一个「更多操作」入口 |
| 扩展停用导致导航动作缺失 | 点击无效 | 每次打开菜单探测 getAction；缺失禁用，不静默失败 |
| 关闭其他/全部与脏状态竞态 | 未保存内容丢失 | store 原子动作 + 先收集脏文件再确认；确认前不关闭任何 tab |
| WYSIWYG 跨块撤销不连续 | 用户预期落差 | 菜单项只对聚焦块启用；notes 明确限制；后续再做整体撤销栈 |
| MonacoTab 体积继续膨胀 | 可维护性 | 菜单构建器拆到 editor-menu/，单文件 <200 行 |

## 8. 验收标准

- [ ] Monaco 右键只出现自绘菜单，位置正确、越界翻转。
- [ ] 复制/剪切/粘贴/全选在菜单与快捷键下行为一致；粘贴只产生一次撤销。
- [ ] F12 / Alt+F12 / 类型定义 / 实现 / 引用 / 重命名与现有快捷键结果一致。
- [ ] 只读文件不出现保存/剪切/粘贴；扩展停用时导航项禁用。
- [ ] 标签页关闭其他/全部不会静默丢弃未保存文件。
- [ ] WYSIWYG 聚焦块内编辑菜单可用；未聚焦时不误启用。
- [ ] 键盘 ↑↓/Enter/Esc 可用，关闭后焦点回到触发表面。
- [ ] 五套主题下菜单对比度与手绘视觉一致；中英文文案齐全。
- [ ] pnpm typecheck / lint / test 全绿；无 any、无 ts-ignore。

## 9. 分期建议

- P0：ContextMenu 扩展 + Monaco 菜单（编辑/导航/保存/路径）+ i18n + 测试。
- P1：标签页菜单（关闭族/路径/定位）+ 脏文件确认框 + WYSIWYG 菜单 + 预览容器只读菜单。
- P2：格式化、命令面板、折叠、更改所有匹配项、子菜单分组，以及「整行复制」等增强。

## 10. 原型使用说明

1. 直接双击 prototypes/editor-context-menu/index.html。
2. 右键代码区、标签页、Markdown 渲染区、右侧文件树，查看各自菜单。
3. 顶部按钮可一键打开四个场景的菜单；右上角切换五套主题。
4. 先选中一段代码再右键，「剪切/复制」才启用。
5. 「转到定义」「查看定义」「查找引用」「在文件树中显示」在原型内有可见反馈；保存/格式化/重命名等以 toast 演示。
6. 原型中的剪贴板与文件系统均为 mock，不会修改真实文件。

## 11. 已确认事项

1. 关闭脏标签使用 VS Code 式确认框（DirtyCloseDialog）。
2. 右键粘贴依赖 WebView 剪贴板读取；不可用时禁用「粘贴」并提示 Ctrl+V。
3. P0/P1 全量实施；「在文件树中显示」「格式化文档」纳入首版。
4. Monaco 原生右键菜单完全替换为项目自绘菜单。

## 12. 实现落点与偏差（2026-12-13）

已落地：

- ContextMenu：shortcut、打开聚焦首项、↑↓/Home/End、Esc、禁用项跳过、越界翻转。
- Monaco 源码编辑器：关闭原生菜单，DOM contextmenu 接管；编辑/导航/保存/格式化/路径/定位全部接入；Markdown 源码可切回所见即所得。
- 标签页：关闭/关闭其他/关闭全部、脏文件确认框、复制路径、在文件树中显示；工作区文件与临时 tab 都覆盖。
- Markdown 所见即所得：撤销/剪切/复制/粘贴/全选/复制路径/切换源码；右键不进入编辑态，菜单打开期间不 commit 聚焦块。
- 只读临时文件（外部文件查看器）：复制/全选/复制路径。
- 可编辑临时文件（外部文件沙箱）：复用 Monaco 菜单，保存走现有 SaveTargetDialog。
- 文件树：沿用既有菜单与视觉；新增 reveal 请求消费（展开祖先 + 选中滚动）。
- i18n：zh-CN / en 的 editor.menu.*、tab.menu.*、tab.dirtyClose.*。

偏差 / 未纳入首版：

- Monaco 原生菜单中的折叠、命令面板、更改所有匹配项等低频项未迁移，按后续反馈增量补。
- WYSIWYG 跨块撤销仍不连续（沿既有 Typora 模型），菜单只对聚焦块启用历史动作。

验证：pnpm typecheck / pnpm lint 零错误；vitest 全量 134 文件，除既有 MarkdownView 50ms 性能用例在全量并发下偶发超时（单跑 7/7 通过）外全绿。

