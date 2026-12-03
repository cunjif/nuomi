# ADR 0041: 编辑器诊断单一事实源——LSP 负责，Monaco 内置校验关闭

- **状态**: Accepted（2026-12-02 用户目标：安装语言插件后不再出现红色波浪线/语法错误）
- **日期**: 2026-12-02
- **决策者**: user + ui-engineer/bridge-engineer
- **依赖**: ADR-0027（LSP）、ADR-0037（每语言独立 SDK 插件）、ADR-0040（编辑器语言与 LSP 跟随 SDK 注册表）

## 背景

Monaco 0.56 的 `editor.main` 自带 TypeScript/JavaScript、JSON、CSS、HTML 语言服务。它们是**无项目上下文**的：看不到 tsconfig、node_modules、JSON schema store 和工作区文件。因此在本编辑器中打开真实项目源码时会产生大量红色波浪线（severity 8），且**安装语言插件不会消除**：

- TS/TSX：`Cannot find module 'react'`、`Cannot use JSX unless the '--jsx' flag is provided`、`Type 'string' is not assignable to type 'number'`（worker 里的 lib 与路径解析与实际工程不一致）；
- JSON/JSONC：`Comments are not permitted in JSON`、`Trailing comma`（tsconfig.json、.vscode/*.json 正常写法被标红）；
- CSS：`Unknown property` 等对现代语法的误报。

与此同时，本项目的语言诊断权威是每语言 SDK 插件声明的 LSP 服务器（ADR-0027/0037/0040）：`lsp://textDocument/publishDiagnostics` → Monaco `setModelMarkers(model, "lsp", …)`。两套诊断并行时，内置服务的红色误报盖过/混杂于服务器的真实诊断；安装服务器后内置误报仍在，用户看到的就是“装了插件还是满屏红波浪线”。

浏览器实测（Monaco 0.56，真实 worker）：

| 语言 | 内置诊断示例 | 关闭后 |
|---|---|---|
| typescript | 6 条（4 条 error：Cannot find module / JSX flag / 类型不匹配） | 0 |
| javascript | Cannot find module | 0 |
| json | Trailing comma ×2、Comments are not permitted | 0 |
| css | property value expected（error）、Unknown property（warning） | 0 |
| html | 该样例无 | 0 |

## 决策

**编辑器诊断单一事实源 = 语言插件提供的 LSP 服务器。Monaco 内置语言服务只保留分词、补全、悬停等能力，关闭全部校验。**

- 新增 `src/features/shell/monacoDiagnostics.ts`：`disableMonacoBuiltinDiagnostics(monaco)`
  - `monaco.typescript.{typescript,javascript}Defaults.setDiagnosticsOptions({ noSemanticValidation: true, noSyntaxValidation: true, noSuggestionDiagnostics: true })`；
  - `monaco.json.jsonDefaults.setDiagnosticsOptions({ validate: false })`（JSONC 视为合法输入，诊断交给 JSON 语言服务器）；
  - `monaco.css.{css,scss,less}Defaults.setOptions({ validate: false })`；
  - `monaco.html.{html,handlebar,razor}Defaults.setModeConfiguration({ ...modeConfiguration, diagnostics: false })`——保留补全/悬停/文档符号等 provider，仅去掉 diagnostics。
- `monacoSetup.ts`（两条编辑器入口 MonacoTab / EditableTempFileTab 共用）在 `loader.config` 前调用该函数。
- LSP 诊断生命周期补齐：
  - `bindFileSync` 在 didOpen 前清空该模型的 `lsp` markers——重开/重绑/服务器重装后不会残留上一轮的红线；
  - 新增 `clearLspMarkers(monaco, model)`；LSP bridge 扩展被用户关闭时，MonacoTab 清空当前模型的 LSP markers（不再运行的服务不应留下无法消除的波浪线）。

## 为什么不采用其他方案

1. **给内置 TS 服务补 tsconfig/extraLib**：Monaco worker 无法读取工作区文件系统与 node_modules，补不出真实工程解析；且与 LSP（tsserver/pyright/jdtls…）重复。
2. **只关语义、保留语法校验**：截图中的主要误报是语义类（Cannot find module / JSX flag / 类型），保留语法仍会对 JSONC、现代 CSS 误报，不满足“安装插件后不再显示红线”。
3. **按“语言插件是否安装服务器”动态开关**：`isLspLanguage` 只说明插件声明了 LSP 贡献，不代表服务器二进制已安装；把内置校验当作未安装时的兜底恰好会制造这批误报。统一关闭语义更简单，也与 VSCode“语言服务器是诊断权威”的模型一致。
4. **前端过滤 LSP 诊断**：不解决内置误报；本次不动服务器给出的真实诊断。

## 影响

- **正面**：打开任意语言文件不再有内置服务的红波浪线；安装插件后看到的全部诊断都来自该语言的服务器（与 VSCode 对齐）；状态栏语言/LSP 徽标与实际能力一致。
- **取舍**：某语言未安装服务器时没有诊断（只有语法高亮与补全），这是有意的——宁可不标，不误标。
- **不做**：不改变 `setModelMarkers` 的 owner（仍为 `"lsp"`）；不新增 Problems 面板；不改变 LSP 服务器端诊断内容与严重级映射。

## 测试策略

- `monacoDiagnostics.test.ts`：四组断言，确认 TS/JS/JSON/CSS/SCSS/LESS/HTML 校验关闭、HTML 其余 provider 保留；
- `lsp-bridge.test.ts`：`clearLspMarkers` 只清 `"lsp"` owner；
- 真实浏览器（Vite + Monaco 0.56 worker）探针：修复前 TS/JS/JSON/CSS 均有内置 error，修复后 0 条，且人为写入 `"lsp"` marker 仍可显示；
- 门禁：`pnpm typecheck && pnpm lint && pnpm test`。
