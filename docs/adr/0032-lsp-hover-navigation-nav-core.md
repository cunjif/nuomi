# ADR 0032: Hover 与导航重构（nav-core 路线）

- **状态**: Accepted
- **日期**: 2026-11-17
- **决策者**: user + core-engineer/bridge-engineer/ui-engineer
- **依赖**: ADR-0027（LSP 代码智能提示）、ADR-0028（LSP 自动检测）、ADR-0031（编辑器导航对标 VSCode）
- **输入**: `docs/rust-tauri-lsp-hover-navigation-design.md`（v1.0 草案，787 行）

## 背景

ADR-0027/0028/0031 已交付"最小可用"Rust LSP 内核（自实现 stdio JSON-RPC 客户端 + 多语言懒启动管理器 + 四层配置发现 + Monaco Provider 全量接线 + opener/导航历史/rename 管线）。2026-11-17 按设计文档逐项勘察，确认架构性差距：

1. **文档同步无乱序保护**（设计文档 §3.2 "最关键的坑"）：didChange 全文同步 + Monaco versionId + 200ms 防抖，Rust 侧无 DocStore/文本镜像/applied_seq 等待——Tauri 异步命令并发下 hover 可能拿到过期位置结果。
2. **服务器反向请求被静默丢弃**：`client.rs` read_loop 把带 id+method 的 server→client 请求（registerCapability / workspace/configuration / workDoneProgress/create 等）当响应匹配失败后直接丢弃且不回复——依赖反向请求的服务器会卡死。
3. **无取消机制**（$/cancelRequest）、无崩溃退避重启（仅懒复活且不重发 didOpen）、退出无 shutdown/exit 钩子、stderr 无读取（满缓冲阻塞风险）。
4. **IPC 契约无结构化 DTO**：13 个数据命令返回裸 `serde_json::Value`，前端手写防御解析；hover 未统一 Markdown；`lsp-types = "0.95"` 是死依赖（全仓零引用）。
5. **单 Provider 源**：无 Provider 抽象/多路复用器/降级链；SCIP、tree-sitter、WASM 插件零依赖。
6. **生态能力缺失**：无声明式服务器注册表/安装器/运行时托管/TS7-TS6 栈选择器/notify 文件监听。
7. 平台项缺失：Windows CREATE_NO_WINDOW、macOS PATH 补全、spawn PATHEXT 重试、URI 互转无单一模块。

## 已确认的方向性决策（2026-11-17 用户逐项确认）

| # | 决策 | 结论 |
|---|---|---|
| 1 | IPC 命令族 | **保留 `lsp_*` 渐进演进**，不引入 nav_* 平行命名；现有命令语义升级，新能力以 `lsp_` 前缀新增 |
| 2 | 重构范围 | **全量 R1-R4**（正确性根基 → 契约/复用器 → UI 面板 → 生态） |
| 3 | Python 默认服务器 | 切换 **basedpyright**（detector 候选顺序同步调整） |
| 4 | 语言覆盖 | 扩展 **HTML/CSS/JSON**（vscode-langservers-extracted，走 detector 探测） |

## 决策

### R1 正确性根基（契约语义升级 + 进程可靠性）

1. **seq 文档同步**：前端每文档维护单调 `seq`（Map 管理，didOpen 置 1，每次变更加 1；弃用 Monaco versionId）；didChange 发送**增量 contentChanges**（Monaco `e.changes` 逐条转 LSP range 形态，按原顺序）；同一防抖窗口（200ms）内的变更合并为一次 IPC。Rust 侧新增 `lsp/docstore.rs`：`uri → {seq, Rope, open}`，按 seq 连续应用（缺号重排等待），更新 Rope 镜像并转发服务器；所有查询命令带 `seq`，先 `wait_applied(seq, 500ms)` 超时返回 `ContentModified`。dev 模式周期哈希比对防漂移。新增依赖 `ropey`。
2. **反向请求处理**：read_loop 按 `id + method` 分流；处理器表——`window/workDoneProgress/create`（ack + 转通知）、`client/registerCapability`（记录动态注册 glob + ack）、`workspace/configuration`（按 section 返回配置）、`workspace/applyEdit`（applied: false）、`window/showMessage|logMessage`（透传通知通道）、未知请求回 `MethodNotFound`（保证不卡死服务器）。
3. **取消**：查询命令加 `id`（前端生成 u64）+ 新命令 `lsp_cancel(id)`；Rust 侧 CancellationToken 表 + `tokio::select!` + `$/cancelRequest` 下发；前端 `token.onCancellationRequested` + 代次计数忽略迟到响应。
4. **崩溃恢复**：指数退避重启（1s×2 起步，上限 30s，连续 5 次失败熄火 → Failed 状态栏提示）；重启成功后按 DocStore 对 open 文档重发 didOpen（前端无感知）。
5. **生命周期补全**：Tauri 退出事件钩子调 `stop_all`（shutdown→exit→2s 强杀）；stderr 后台读取 → tracing + 环形缓冲；Windows `CREATE_NO_WINDOW`；macOS 启动时 PATH 补全（/etc/paths + paths.d + homebrew 常见前缀）；Windows spawn PATHEXT `.cmd` 重试（npm 全局 shim）。
6. **URI 模块** `lsp/uri.rs`：uri↔path 互转单一入口（percent 编解码、Windows 盘符大小写归一、dunce 去 `\\?\` 前缀、非 file scheme 透传）。
7. **启用 `lsp-types` 0.95**：请求构造/响应解析从 `serde_json::Value` 手拼迁到 typed 协议；IPC 边界仍用自定义 DTO。

### R2 契约与多路复用器

1. **结构化 DTO**（`lsp/dto.rs`，全部 camelCase）：`HoverDto{range, contents: Vec<String> 统一 Markdown}`、`LocationDto{uri, range}`、`DocSymbolDto`（层级）、`WsSymbolDto`；导航结果带 `source`/`precision`（precise | searchBased）。前端删除三形状兼容代码。
2. **Provider trait + mux**（`lsp/provider.rs` + `lsp/mux.rs`）：`LanguageProvider` trait（id/priority/precision/supports + hover/definition/references/...）。合并策略对齐设计文档 §4：hover 并发限时合并去重；definition/typeDefinition/implementation 按优先级取首个非空；references/workspace symbols 并集；documentSymbol 取主源回退兜底。v1 仅 `LspProvider` 实现；前端 regex/index 回退保留为 UI 层降级链（不下沉 Rust），SCIP/tree-sitter 实现随 R4 挂入。
3. **契约演进**：`lsp_hover/lsp_definition/lsp_references/lsp_document_symbols/lsp_workspace_symbols/lsp_type_definition/lsp_implementation` 返回结构化 DTO；新增 `lsp_cancel/lsp_restart/lsp_log_tail`；didSave 前端接线（editor 保存钩子）。契约先行三同步点同批完成。
4. 超时分级维持三档（500/2000/3000ms）+ failed/disabled 快速失败（ADR-0031 已有，不重做）。

### R3 UI 面板

1. **References 面板**：`NavPanel` 升级为消费 LSP references 的分组面板（按文件分组、行内上下文、总数与加载态）；v1 一次性返回（上限 500 条截断），**Channel 流式推迟到 R4** 与 workspace symbols 一并落地（设计文档 D9，避免 R3 扩大契约面）。
2. **Outline LSP 化**：MonacoTab 侧边 outline 接 LSP documentSymbol（优先 regex 回退），300ms 防抖刷新，校验 range ⊇ selectionRange。
3. **状态栏增强**：`LspStatusIndicator` 扩展展示索引进度（$/progress 经现有 `lsp://` 事件通道自然流经）与当前栈标签。
4. **LSP 日志面板**：Settings → LSP 区新增日志查看（环形缓冲经 `lsp_log_tail` 拉取）。
5. **Ctrl+T 增强**：结果截断 200、显式 AbortController 取消旧请求。

### R4 生态

1. **声明式注册表**（`lsp/registry.rs` + 内置 `lsp-registry.toml`）：Mason 风格裁剪版 `[[server]]`（id/languages/args/root_markers/requires.runtime/install{source,bin,sha256}）；运行时直接读 toml，不做 registry.json 编译发布链；`defaults.rs` 硬编码退役、default 层改读注册表。
2. **安装器**（`lsp/installer.rs`）：`lsp_install(language)`——source 支持 github-release/npm/pypi；下载→SHA-256 校验→解压 `{appdata}/lsp/{server}/{version}/`→注册启动路径；版本固定不自动升级；失败给可操作提示 + 回滚。
3. **运行时**：Node/JDK/Go 工具链/rustup 探测优先 + 缺失可操作提示；**托管下载仅做 Node**（LTS zip），JDK 托管不做（提示安装，jdtls 场景用户群窄的裁剪）；不采用 Tauri sidecar 内置二进制（包体积与签名链裁剪，全部按需下载或用户 PATH）。
4. **栈选择器**（`lsp/stack.rs`）：TS7（typescript 依赖 7.x 且无 vue/svelte/astro/angular 且 tsconfig.plugins 空）→ 原生 LSP；TS6 → typescript-language-server；`.vue` → vue-ls + TS6 混合栈（服务器间桥接以声明式配置实现，WASM 桥接后置）；HTML/CSS/JSON 服务器接入 defaults + detector；basedpyright 切换在此落地。
5. **SCIP**：`ScipProvider`（scip crate 解析 index protobuf，文件→符号出现内存索引）；命令面板触发 indexer 生成（命令来自注册表声明）；mux 中 LSP ready 前 SCIP 作为精确源（definition/references/implementation），索引哈希与文件不一致时降级。
6. **tree-sitter 兜底**：`TreeSitterProvider`——六语言 grammar（TS/JS、Python、Rust、Go、Java），tags/locals queries 提供文件内大纲与近似跳转；标注包体积增量后实施（预估 +10~20MB，超预期则裁语言）。
7. **WASM 插件宿主**：`plugin-host`（wasmtime + WIT `editor:plugin@1.0.0` 裁剪钩子：language-server-command / initialization-options / transform-hover / resolve-virtual-document）+ `plugin.toml` 清单 + 权限模型（fs/spawn/network 白名单，用户确认制）+ 热路径预算（fuel 中断，几十 ms 超时跳过）。与既有 NPP sideload 并存不混用（NPP=Agent 工具插件域，editor plugin=语言支持插件域）。
8. **notify 文件监听**：按 registerCapability 动态 glob 的 `didChangeWatchedFiles` 转发 + 防抖。
9. **Channel 流式**：references/workspace symbols 大结果经 `tauri::ipc::Channel` 分批推送（显式 Done 消息结束，不依赖命令返回判断）。
10. **Call/Type Hierarchy**：排 R4 末位（调用层级面板 UI 面大），实施前按 R3 后体验评估再决定是否保留。

## 里程碑与退出标准

| 期 | 退出标准 |
|---|---|
| R1 | seq 乱序用例稳定通过；反向请求处理齐全（mock LS 验证）；崩溃重启后文档自动恢复；退出零残留进程 |
| R2 | 结构化 DTO 全量替换裸 Value；hover 合并/降级链生效；contracts:check 零漂移 |
| R3 | References/Outline/日志面板可用；hover/definition p95 < 100ms（服务器就绪时） |
| R4 | 一个第三方示例插件零代码接入新语言服务器；SCIP 冷启动精确跳转可用；TS7/TS6 栈切换用例通过 |

### 实现进展

- 2026-11-17：R1 收官（草案当日经用户"继续"确认转 Accepted 后实施）——seq 增量同步（前端每文档 seq 管理 + monacoChangesToLsp + Rust DocStore/ropey 重排 + wait_applied 500ms→ContentModified）、反向请求处理器表（5 类回复 + MethodNotFound 兜底 + 动态注册记录）、取消（request_cancellable + $/cancelRequest + manager id→token 表 + shell run_cancellable 统一 13 查询命令 + 前端 provider/QuickOpen 接线）、崩溃指数退避（1s→30s 封顶、5 次熄火）+ didOpen replay、退出钩子（RunEvent::Exit→stop_all，stop 2s 超时）、stderr 泵+日志环+lsp_log_tail、平台项（CREATE_NO_WINDOW/macOS PATH 增补/PATHEXT 重试）、URI 归一模块（url crate）、lsp_cancel/lsp_restart/lsp_log_tail 三新命令 + 13 查询命令 +id/seq 契约（bindings/client.ts/test-double 同批）+ didSave 前端接线。
- R1 实施定性（与草案差异）：① $/cancelRequest 由 client 层 request_cancellable 完整支持，但 v1 shell 外层 token 不穿透 client 内层——server 侧计算不中断、晚到响应由 reader 丢弃，client 级 token 穿透推迟到 R4 Channel 流式时一并接线；② 全文 did_change 通知方法保留（docstore 路径全走 did_change_incremental）；③ 参数平铺 + too_many_arguments 模块级豁免，R2 DTO 化时收敛为结构体。
- 门禁证据：lsp 模块 82 passed（53→82：duplex 6 + uri 6 + docstore 15 + manager 2）、clippy 双 crate 零警告、vitest 1106 passed/117 文件（lsp-bridge 25→30）、typecheck/lint 绿、contracts:check 红仅来自未提交预期契约；core lib 全量与 shell 集成 6 个 workspace_v2 失败为环境/预存问题（stash 验证），非本次改动（principle.md R1 小节详记）。
- 2026-11-17：R2 收官——`lsp/dto.rs`（hover 四形态归一 Markdown 块/LocationLink origin 保留/documentSymbol 双 wire 形态归树/workspace symbol，11 用例）、`lsp/provider.rs`（LanguageProvider trait：id/priority/precision/supports 同步谓词 + LspProvider 包装 Arc\<LspClient\>）、`lsp/mux.rs`（hover 并发合并组内去重/first_non_empty_locations 三跳变命令共用/引用与符号并集去重/documentSymbol 主源回退，FakeProvider 8 用例）、manager providers 注册表（start 注册/复活重建/stop 清除）、七导航命令 DTO 化（core serde DTO + shell specta 镜像 10 类型）、五请求结构体收敛 13 命令签名（LspPosReq/LspDocReq/LspRenameReq/LspCodeActionReq/LspWsSymbolReq）、too_many_arguments 模块级豁免清零、前端消费 nav DTO（hover 首个非空/LocationLink origin/DocumentSymbol 树映射器零改动复用）。
- 2026-11-19：**虚拟文档前端消费面（第四钩子面闭环收官）**——MonacoTab fileQuery 错误态挂 virtualQuery（lspOpenVirtual 条件 useQuery：enabled=fileQuery.isError 且 LSP 语言、staleTime Infinity；root 解析复用 workspacesQuery 范式）+ value 三级流扩展（draft ?? fileQuery.data ?? virtualContent ?? ""）+ 只读三件套（options readOnly 复用 product 先例/virtualBadge 徽章/save 守卫 toast）+ outline 守卫放宽（isError && !isVirtualDocument——虚拟内容时大纲照常）+ WYSIWYG 隔离（虚拟 .md 强制源码——wysiwyg 不透传 readOnly）+ bindFileSync 幂等（虚拟内容二次 didOpen seq=1 覆盖无副作用）。**TS 窄化坑**：布尔谓词别名不携带窄化（isVirtual ? data.content 报 possibly undefined）——解构 + 显式 undefined 守卫。门禁：typecheck/lint 绿、vitest 1112/118 全绿、contracts 零漂移；单笔提交 b833cc3。**第四钩子面端到端闭环**：协议层→命令层→前端消费面全链贯通（插件虚拟内容从 DocStore 镜像到服务器 didOpen 到编辑器只读展示）。

## 实现范围

- **core**：`crates/nuomi-core/src/lsp/` 新增 docstore.rs / provider.rs / mux.rs / uri.rs / dto.rs / registry.rs / installer.rs / stack.rs / plugin-host；client.rs 反向请求/取消/退避改造；manager.rs 生命周期接线
- **shell**：`lsp_commands.rs`/`tauri_cmds.rs` DTO 化 + 新命令 + 退出钩子 + bindings 再生成 + client/test-double 对齐（每期同批）
- **前端**：`lsp-bridge.tsx` seq 管理/增量同步/DTO 消费/取消接线；`workspace-index.ts`/`NavPanel` References 面板；`MonacoTab.tsx` outline；`LspSection.tsx` 日志；`QuickOpen.tsx` 截断
- **依赖新增**：ropey、lsp-types（启用）、notify、tree-sitter + grammar、scip、wasmtime、scip-typescript（indexer 侧）
- **测试**：duplex 内存 mock LS 跑乱序/取消/崩溃重启/反向请求场景；前端 seq/changes 转换/代次单测；最小夹具（nuomi 自身仓库 + 一个 TS 夹具项目，不做设计文档全套 9 夹具）

## 不做

- 不执行 VS Code 扩展 JS（.vsix 声明式资产导入也不做——nuomi 有自有 design token 主题体系，导入价值低）
- 不做 LSIF（SCIP 覆盖）
- 不做 CodeMirror 6 备选（Monaco 已定）
- 不做 sidecar 二进制内置分发、JDK 托管下载
- 不自研语言服务器（tree-sitter 兜底覆盖无服务器语言场景）

## 测试策略

- Rust：`tokio::io::duplex` 内存拉起 mock LS（复用 transport.rs 既有 encode_frame 测试设施）跑完整场景：乱序命令、取消、崩溃重启后文档恢复、反向请求逐类验证
- 前端：test-double 模式单测 seq 管理、changes→contentChanges 转换（多光标/全替换专项）、取消代次、DTO 消费
- 编码边界用例：中文、emoji、CRLF/LF、BOM、超长行（DocStore 增量应用重点覆盖）
- 每期收尾门禁：typecheck/lint/clippy/vitest/cargo test/contracts:check（契约期）

## 影响

- **正面**：消除乱序错位与反向请求卡死两类正确性隐患；hover/导航精度与降级链对标 VSCode；第三方语言零代码接入成为可能；SCIP 解决大仓冷启动期体验
- **负面**：R1 改变 didChange 语义（全文→增量+seq），前端同步层重写；R2 DTO 化是破坏性契约变更（旧 Value 消费端同批迁移）；R4 引入 wasmtime/tree-sitter/scip 三个重依赖（包体积 +安装包增量需实测）
- **风险**：seq 同步的边界（多光标/全替换/撤销）需专项测试；SCIP 索引新鲜度依赖哈希比对；WASM 钩子超时预算需 fuel 调参；TS7 启动参数随版本漂移（已在注册表声明，不写死代码）- 2026-11-19：**Type Hierarchy 同构复制（R4-12，Call 范式红利兑现）**——client prepare/supertypes/subtypes 三方法（token 沿用）+ dto `type TypeHierarchyItemDto = CallHierarchyItemDto` 类型别名（LSP TypeHierarchyItem wire-identical，parse 薄封装零重复）+ provider trait 3 方法四实现（LSP 真实/SCIP/tree-sitter/FakeProvider 空让位）+ manager nav 三方法（复用 hierarchy_provider_for，supertypes/subtypes 用 prepare 命中的 provider 查询）+ shell 三命令三段式 + 前端 showHierarchyAsync 泛化（family: call/type 参数化 prepare/direction 分支 + 归一包装：type 扁平列表 map 包装 {item}，call wrapped 直取 c.item）+ Ctrl+Alt+S/Ctrl+Alt+T 快捷键 + NavPanelKind 扩 supertypes/subtypes。**前端类型坑**：三元联合推断（LspCallHierarchyItemDto[] | {item}[]）让 entry.item 报 TS2339——显式数组类型标注收窄 + client.ts export type 列表补 LspCallHierarchyItemDto re-export。门禁：lsp 154、clippy 双 crate 零警告、vitest 1111+1 flaky（MarkdownView 单跑通过）、contracts 零漂移；三笔提交 9b7ac1d/1826160/7701093。**ADR-0032 候选进度**：resolve-virtual-document（协议+命令层 ✓，前端消费面登记）/ Rust guest ✓ / Call Hierarchy ✓ / Type Hierarchy ✓ / host 导入扩展（未做，敏感大项）。
