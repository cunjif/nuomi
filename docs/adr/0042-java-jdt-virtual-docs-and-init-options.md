# ADR 0042: 跨语言第三方库导航——Java jdt:// 虚拟文档 + 语言服务器初始化选项

- **状态**: Accepted（2026-12-03 用户目标：把 JS 的代码导航扩展到其他语言，支持 import 的第三方库）
- **日期**: 2026-12-03
- **决策者**: user + core-engineer/ui-engineer
- **依赖**: ADR-0027（LSP）、ADR-0031（编辑器导航 / 外部库 P0）、ADR-0037（每语言 SDK 插件）、ADR-0040（语言注册表）

## 背景

JS/TS 的第三方库导航天然可用：`node_modules` 位于工作区内，tsserver 返回普通 `file:` 位置，编辑器和访问工作区文件一样打开。其他语言各有形态：

| 语言 | 第三方库位置 | 服务器返回 |
|---|---|---|
| Python | site-packages（工作区外） | `file:` → ADR-0031 外部只读 tab（已可用） |
| Go | GOROOT / module cache（工作区外） | `file:` → 同上 |
| Rust | ~/.cargo/registry（工作区外） | `file:` → 同上 |
| **Java** | JDK / Maven、Gradle jar（**jar 内**） | **`jdt://` 虚拟文档**——当前编辑器无法打开 |

Java 断链有两处根因，均已用真实 jdtls（v1.61）探针复现：

1. **jdtls 默认不下发 `jdt://` 定义**。jdtls 读取
   `initializationOptions.extendedClientCapabilities.classFileContentsSupport`；
   未声明时，对 `java.util.List`、Spring 类型等 jar 内符号的
   `textDocument/definition` 返回 **空数组**（hover 却正常，故看起来像"只能悬停不能跳"）。
   探针：未声明 → `result: []`；声明后 → `jdt://contents/java.base/java.util/List.java?=…`。
2. **`jdt://` 内容只能经服务器取回**。`java/classFileContents`（自定义请求，
   params `{ "uri": "jdt://…" }`）返回源码文本；文件系统上没有对应文件。
3. 附带：`workspace/configuration` 目前统一回 null，Maven/Gradle 工程的
   classpath 解析依赖 `java.configuration.updateBuildConfiguration` 的默认
   `interactive`，无人应答时会话中不会自动导入 → 依赖符号整体不可解析。

## 决策

### 1. 内置语言服务器初始化选项（Rust core）

新增 `lsp::manager::builtin_initialization_options(language)`，作为插件
`initialization-options` 钩子输出的基线（插件递归覆盖）：

- `java`：
  ```json
  {
    "extendedClientCapabilities": { "classFileContentsSupport": true },
    "settings": { "java": {
      "configuration": { "updateBuildConfiguration": "automatic" },
      "import": { "maven": { "enabled": true }, "gradle": { "enabled": true } },
      "maven": { "downloadSources": true },
      "references": { "includeDecompiledSources": true }
    }}
  }
  ```
- 其他语言：`{}`（行为零变化）。

### 2. `java/classFileContents` 读取通道

- `LspClient::request` 直接承载自定义方法；`LspManager::class_file_contents(language, root_uri, uri)`
  确保服务器启动后发送该请求并要求字符串结果。
- 新 IPC `lsp_class_file_contents(language, rootUri, uri) -> String`
  （契约再生成 + client/test-double 消费端同步）。

### 3. 前端把 `jdt://` 当只读库源码打开

- `openLspLocation`：非 `file:` scheme 时，取源编辑器的语言/根，调用
  `lsp_class_file_contents`，经 `requestOpenVirtualFile` 进入既有只读库 tab
  （`readOnly + library`，单预览槽、跳转历史 external 条目、Alt+← 可回）。
- `EditableTempFileTab`：`modelUriForExternalPath` 对 scheme URI 原样保留
  （`jdt://` 不再被 `lspFileUri` 强行改写为 `file://`）；虚拟 tab 不注册为
  external **file** 路径。
- **Monaco URI 归一化回写**：`Uri.parse` 会把 `?=` 编码成 `?%3D`，而
  jdtls 只认自己产出的原始字符串。`external-models` 维护
  `normalized → raw` 别名，opener 用原始 URI 请求内容；虚拟 model 以归一化
  URI 为键（tab / peek 一致）。
- **peek**：`preloadVirtualModels` 在定义返回前经 `java/classFileContents`
  预载 model（LRU 上限 8），Ctrl+Click 多目标 peek 可直接渲染。
- 虚拟文档 **不 didOpen**：`bindFileSync` 跳过非 `file:` model——它们是服务器
  自有的只读快照，didOpen/didChange 只会污染服务器状态。

## 不采用

1. **只加 settings、不加 classFileContentsSupport**：探针实测定义为空，必须两者都有。
2. **解压 jar / 复制源码到临时目录**：jar 普遍不含源码；JDK 有 src.zip 但第三方库没有，
   且需自行处理路径映射，正是 jdtls 的 content provider 已做的事。
3. **为 Python/Go/Rust 另建库索引**：它们的服务器已返回 `file:`，ADR-0031 外部 tab
   已覆盖；再建离线库索引会与 LSP 重复且巨大。
4. **在 `workspace/configuration` 里全量下发 settings**：当前 handler 无语言上下文，
   改造面大；`initializationOptions.settings` 经探针验证已被 jdtls 的 PreferenceManager 采纳
   （`java.vm.getAllInstalls` 看到注入的 runtime）。

## 影响与验证

- **Java**：Ctrl+Click / F12 从 Spring/Lombok/JDK 符号直达源码（只读 tab），
  peek 可预览，Alt+← 可回；前提是依赖 jar 与 source jar 可下载（`downloadSources`）。
- **其他语言**：初始化选项为 `{}`，行为不变；Python/Go/Rust 的第三方库继续走
  既有 `file:` 外部 tab。
- **验证证据**：
  - 真实 jdtls + **本仓库 Rust 客户端**的 ignored 冒烟
    `smoke_java_class_file_contents`：definition 返回
    `jdt://contents/java.base/java.util/List.java?=…`，
    `java/classFileContents` 返回 50,786 字节 `List` 源码；
  - 真实 Monaco 探针：`jdt://` 只读 tab 的 model scheme=jdt、language=java、
    markers=0；
  - 单测：manager 初始化选项/递归合并、URI 助手、虚拟 model 预载、
    `requestOpenVirtualFile`/缓存、opener 的 `jdt://` 分支；
  - 门禁：tsc / eslint / vitest 1203 passed、cargo clippy/fmt。

## 追加：库文件独立 tab、嵌套历史与语法高亮（2026-12-03）

用户反馈：库文件缺少语法高亮；库文件应作为独立 tab 打开，从库文件继续跳转的嵌套链应在同一个 tab 内、用前进后退浏览。

### 决策

1. **独立 tab**：外部库目标不再关闭其它只读 tab。从工作区文件发起的跳转总是新增一个库 tab（目标已开则聚焦）；`FileTabs` 统一渲染工作区文件与临时/库 tab（库 tab 带“库文件”徽标，脏的可编辑临时文件二次确认关闭）。`EditorArea` 在只有临时/库 tab 时也渲染 tab 条。
2. **嵌套同 tab**：跳转发起时若活动 tab 已是 read-only library tab，`openExternalFileAt` 走 `replaceTempFileTab` 原地换名/换内容（保持槽位与顺序）。A→B→C 全在同一 tab，Alt+←/→ 复用 ADR-0031 全局跳转栈逐步回退/前进；`navigateTo` 回放 external 条目时同样命中该策略。`setActiveFile` 现在清空 `activeTempFile`/`tempFileTab`（此前点击工作区 tab 无法从库 tab 切回），库 tab 仍保留在条上。库 tab 头部提供 ←/→ 按钮（历史为空时禁用），与 Alt+←/→、鼠标侧键共用同一跳转栈。
3. **语法高亮**：`TempFileEntry.language` 显式携带源语言（opener 传入），`EditableTempFileTab` 优先使用它；jdt 虚拟文档即使 URI 是 `%3Cjava.util%28List.class`（无源附件）也按 java 分词。`virtualDocName` 把 `.class` 归一为 `X.java`，file: 库文件则由源语言兜底，不再依赖路径扩展名。

### 影响

- 同一工作区可同时保留多个库 tab（例如从多个文件分别跳入不同依赖）；嵌套跳转不产生 tab 泛滥。
- 关闭库 tab 后，历史中的条目仍可通过 Alt+← 重新打开（新 tab）。
- 虚拟文档缓存改为 `{content, name, language}`，历史回放无需再次请求服务器。

### 验证

- `FileTabs.test`：库徽标、工作区/库 tab 切换、关闭；
- `uiStore.tempFileTabs.test`：显式 language、原地 replace（保持槽位/顺序）、切到工作区 tab 后库 tab 保留但失活；
- `workspace-index.test`：工作区发起时新 tab、活动库 tab 时复用、语言透传、虚拟源缓存；
- 真实 Monaco 探针：库 tab model language=java 且 token 为 `keyword.*.java` 等；真实页面探针：tab 条渲染“库文件 List.java / 库文件 mod.py”，点击切换 aria-selected 正确。
