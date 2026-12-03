# ADR 0040: 编辑器语言与 LSP 接入跟随 SDK 插件注册表

- **状态**: Accepted（2026-11-30 用户确认「都是插件化支持，请开始修复」）
- **日期**: 2026-11-30
- **决策者**: user + core-engineer/bridge-engineer/ui-engineer
- **依赖**: ADR-0027（LSP）、ADR-0028（LSP 自动检测）、ADR-0035（SDK 插件化）、ADR-0037（每语言独立 SDK 插件）

## 背景

ADR-0037 把语言支持拆成每语言一个 SDK 插件后，后端 SdkRegistry 已成为语言、运行环境、构建类型和 LSP 贡献的事实源；但编辑器 Tab 的接入仍是插件化之前的硬编码：

1. src/lib/lsp-languages.ts 是静态 LSP_LANGUAGES，注释声称由 sdkEntriesToLspLanguages 动态构建，但该函数零调用；
2. lspBridgeExtension.contribute 在激活时按静态列表一次性注册 Monaco provider，插件新增语言不会获得 hover/definition/completion；
3. bindFileSync / maybeOfferLspInstall / notifyDocSaved / rename / codebase-index / 状态徽标都用静态列表做闸门，插件语言不会发 didOpen，服务器不启动，状态点停在 not_started（黑色）；
4. languageForPath 的扩展名表是静态的，插件 SdkEntry.file_extensions 没进入 Monaco 语言映射，.ex / .kt 等文件直接变成 plaintext；
5. 后端 all_statuses 不列 SDK 注册表中的语言；effective_config / resolve_config 只看 user / autodetected / TOML 默认，未回退 SdkRegistry::default_lsp_config()——插件只声明 [sdk.lsp] 而没有 detector 时，服务器永远不会启动。

## 决策

SdkRegistry 是编辑器语言与 LSP 能力的唯一事实源；静态表只保留为冷启动 / headless 回退。

### 1. 前端运行时语言注册表

新增 src/lib/languageRegistry.ts（纯 store）：

- applySdkLanguageEntries(entries) 从 sdkListConfigs() 快照同时更新：
  - language → fileExtensions 动态映射；
  - 有 lsp 贡献的语言集合（与静态 fallback 合并，避免 IPC 未就绪时编辑器失能）；
- isLspLanguage / languageForExtension / getLspLanguages / subscribeLanguageRegistry / version 计数；
- useLanguageRegistryVersion / useLspLanguages（useSyncExternalStore）供 UI 订阅。

src/lib/sdkLanguageSync.ts 的 useSdkLanguageSync(enabled) 在 Shell 内核就绪后查询共享的 ["sdk-entries"]（与 useSdkConfigs 同 key），把快照灌入注册表。

languageForPath 先查插件扩展名映射，未命中再回退静态表。

### 2. Provider 按语言懒接线

lspBridgeExtension.contribute 不再遍历静态列表注册 provider；ensureLspLanguageWired(monaco, language) 在首个该语言编辑器挂载时注册全部 provider（Set 幂等）。bindFileSync 在 didOpen 前调用它，并改用 isLspLanguage。

EditorArea 的 MonacoTab / 外部临时 tab key 加入 languageForPath 与 isLspLanguage 状态：注册表快照落地后语言或 LSP 可用性发生变化时重建编辑器，使 bindFileSync 以正确语言重跑（静态语言 key 不变，不会无谓重建）。

### 3. 状态与默认配置补齐

- LspManager::all_statuses 追加 SDK 注册表中声明了 lsp 的语言（NotStarted）；
- effective_config / resolve_config 在 TOML 默认之前回退 SdkRegistry::default_lsp_config()；
- config_source 对 SDK 默认返回 Default。

## 不做

- 不改变 RuntimeConfig.enabled 的语义：语言插件运行开关是否联动 LSP 仍按 ADR-0037 的后续议题处理（数据模型没有独立 lsp enabled 字段，SdkRegistry::detect 目前不读 enabled）。
- 不扩展 codebase-index 的离线正则索引到插件语言：LSP provider 已动态接入；离线符号需要插件贡献 SymbolProvider，另立议题。
- 不做插件市场 / 在线安装。

## 追加：多工作目录文档 URI（2026-11-30）

Java 排查发现第二个根因：LSP 文档 URI 以前用「当前聚焦 work directory + tab 相对路径」拼装。工作区同时挂载 nuomi / Jimi / 汇总笔记 时，从非聚焦目录打开的 Java 文件会以错误根目录发给 jdtls（jdtls 日志把文档记成根级 /CliApplication.java，导航为空）。

- resolveDocUri：先按活动目录，再按所有 mounted work directory，用 probeSourcePath 找到文件真实存在的根，返回真实 root + 绝对 doc URI；缓存 3s/5s。
- 全部 provider / bindFileSync / didSave / rename 走该上下文；opener 与 Ctrl+T 符号跳转先定位真实目录并 workspaceFocusDirectory，再 requestOpenSymbol；preloadExternalModels 只对「所有目录之外」的目标生效。
- codebase-index 的 references 流、call/type hierarchy 使用真实 doc URI，并按所有根映射返回路径。
- 诊断：impl_lsp_did_open 记录 language/root/uri，失败时 WARN 记录错误。

## 测试策略

- languageRegistry 单测：fallback、扩展名归一（大小写 / 无点 / 空白）、LSP 集合、version/订阅、空快照回退。
- editorLanguage：插件扩展名优先于静态表，未知扩展仍 plaintext。
- lsp-bridge：插件语言首次接线注册全部 11 类 provider 且幂等；无 lsp 贡献的语言不接线。
- LspManager：SDK 默认成为 effective_config 的 Default 层；all_statuses 含 SDK LSP 语言、排除仅运行时的语言。
- 回归：全量 vitest / tsc / eslint / cargo test lsp:: / clippy / fmt。

## 影响

- **正面**：插件新增语言开箱获得 Monaco 语言、LSP provider、didOpen、状态徽标与配置页默认值；静态列表不再是隐形闸门。
- **风险**：注册表快照落地晚于首个编辑器时会有一次重建（key 变化）；插件被禁用时 LSP 仍可能启动，待 enabled 语义补齐。
- **编辑器扩展开关**：LSP bridge 仍可由用户禁用（持久化在 editorext.enabled.*）。禁用时状态栏显示「LSP 关 · 启用」而非 not_started，点击就地启用；MonacoTab / 外部临时 tab 监听 editor-ext version 重新 attachMonacoProviders，启用后无需切换 tab 即重绑 didOpen/provider。
