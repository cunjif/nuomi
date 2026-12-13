# prototypes/ — 交互原型规约

> 本目录只存放设计验证用的可交互原型，不进入构建、测试与发布产物。
> Design-validation prototypes only. Nothing in this directory ships.

## 1. 何时必须做原型

以下改动在动 `src/` 之前必须先在本目录产出原型，并经用户确认：

- 新增或重构核心交互：编辑器、右键菜单、面板布局、导航、快捷键、拖拽。
- 改变信息层级或操作路径（例如把某个功能从按钮改为菜单/浮层）。
- 涉及多表面一致性的设计（同一交互在编辑器、标签页、文件树中的行为）。

纯文案、纯样式微调、缺陷修复不需要原型，但仍需遵守既有设计令牌。

## 2. 目录与命名

```text
prototypes/
├─ README.md                 # 本规约
├─ _archive/                 # 被取代的原型（只移不删）
└─ <slug>/
   ├─ index.html             # 唯一入口，双击即可打开
   ├─ notes.md               # 设计说明（必需）
   └─ assets/                # 可选：截图、示意图、字体等
```

- `<slug>` 使用 kebab-case 英文，例如 `editor-context-menu`、`terminal-nav`。
- 一个需求一个目录；同一需求的迭代在目录内更新，用 git 保留历史，不建 `v1/v2` 平行文件。
- `index.html` 必须能直接双击打开，不依赖本地服务器。

## 3. 技术约束

- 单文件优先：HTML + 原生 CSS + 原生 JS；不引入构建步骤、npm 包或 CDN。
- 禁止网络请求。需要字体时可用仓库内相对路径，例如
  `../../node_modules/@fontsource/patrick-hand/files/patrick-hand-latin-400-normal.woff2`。
- 必须复用 `src/styles/global.css` 的设计令牌：复制真实 CSS 变量值，不用 `@import`；
  至少支持 paper-light 与 chalkboard-dark，推荐五套主题都可切换。
- 数据全部内置 mock；禁止写入真实密钥、token、用户目录、个人信息。
- 必须是可交互原型：hover / click / right-click / 键盘都要能演示，禁止只放静态截图。
- 桌面优先按 1440×900 设计；窗口变窄时允许滚动，但关键操作不得被裁切。
- 键盘可达：Esc 关闭、↑↓ 移动、Enter 确认，焦点环可见；禁止纯鼠标操作。
- 页面顶部固定状态条：`草案/已确认/已实现 · vN · 日期 · 关联需求`。

## 4. 确认门禁

1. 原型 + `notes.md` 一起提交用户确认；**未确认不得进入 `src/` 实施**。
2. 确认后在 `notes.md` 记录：`确认：YYYY-MM-DD · 结论/改动点`。
3. 实施范围以 `notes.md` 为准；超出范围的需求回到原型重新确认。
4. 实施完成后把状态改为「已实现」，并在 `notes.md` 补「实现落点」与偏差说明。

## 5. 与生产代码的边界

- `src/**` 不得 import `prototypes/**`。
- `vite` / `tsconfig` / `eslint` 不包含本目录；原型不是测试对象。
- 原型中的组件与样式不得直接复制进生产代码；生产实现必须使用设计令牌与现有组件。

## 6. 归档

- 被新方案取代的原型移动到 `_archive/<slug>-<YYYY-MM-DD>/`，不删除，便于追溯设计演进。
- 已实现且仍在使用的原型保留原位置，状态标为「已实现」，作为回归对照。
