# Rust + Tauri 编辑器的代码 Hover 与导航（LSP）技术方案

> 版本：v1.0（草案）｜日期：2026-11-17
> 适用：Rust + Tauri 桌面客户端；复用开源语言服务器；支持第三方插件；首批覆盖常用前后端语言与 Python

## 摘要

本方案要在 Rust + Tauri 桌面编辑器中实现接近 VS Code 的代码 Hover 与导航体验（跳转定义、查找引用、符号搜索、Peek、导航历史等）。核心思路是**不自研语言智能，而是复用成熟的开源语言服务器，由 Rust 侧统一管理，由 webview 里的编辑器做薄适配**，并在此之上提供一套可被第三方扩展的插件体系。

关键决策一览：

1. **LSP 客户端放在 Rust 侧**，编辑器（Monaco）只注册 Provider 并调用 Tauri 命令，不在前端运行 `vscode-languageclient`。
2. **Provider 层统一多种来源**：LSP 服务器、SCIP 离线索引、tree-sitter 兜底、插件贡献的 Provider，按请求类型做合并或降级。
3. **文档同步使用自带的单调序号 `seq`**，请求必须带上它，以消除 Tauri 命令并发导致的乱序问题。
4. **语言服务器通过声明式注册表安装与启动**（借鉴 Mason 的包格式），并提供托管运行时（Node、JDK 等）。
5. **TypeScript 采用"按项目选栈"**：TS 7 原生 LSP 为默认，含 Vue 等依赖 TS 插件的项目回退 TS 6 栈。
6. **插件体系分三层**：声明式清单（覆盖绝大多数语言支持）→ WASM 组件（沙箱内的过程化逻辑）→ 外部进程（语言服务器等）。
7. **兼容 VS Code 生态只做声明式资产**（主题、片段、语言配置、TextMate 语法），不执行扩展 JS。
8. **自研语言服务器仅作为兜底**，只用于没有可用开源服务器的语言。

## 背景与假设

### 背景

- **产品形态**：Rust + Tauri 的桌面编辑器，编辑界面运行在系统 webview 中，业务逻辑在 Rust 中。
- **功能诉求**：VS Code 式的 Hover，以及 Go to Definition / Declaration / Type Definition / Implementation、Find References、Document Symbol、Workspace Symbol、Call/Type Hierarchy、Peek、导航历史（前进后退）。
- **约束**：尽量复用现有开源 LSP 与相关组件；允许第三方开发插件；首批语言覆盖常用前端、后端语言与 Python。
- **为什么是 LSP**：LSP 把"编辑器 UI"与"语言智能"解耦，一个服务器可服务多个编辑器；各主流语言都有成熟实现，复用成本远低于自研。

### 假设

1. 编辑器采用 Monaco（standalone 形态），CodeMirror 6 作为轻量备选。
2. 目标平台为 Windows、macOS、Linux，对应 webview 为 WebView2、WKWebView、WebKitGTK，三者行为存在差异。
3. 工作区规模从数千到约十万文件。
4. 语言服务器及其运行时（Node、JDK、Python、Go、Rust 工具链）既可使用用户系统环境，也可由应用托管下载。
5. 一期只做 Hover 与导航；补全、诊断、重构、格式化的接口预留，但不在本期验收范围内。
6. 本文基于 2026 年 11 月的生态现状撰写，涉及的版本号、命令行参数以实施时锁定并通过测试夹具验证的版本为准。

## 目标与非目标

### 目标

- 提供 Hover、跳转（定义、声明、类型定义、实现）、引用、文档符号、工作区符号、文档高亮、调用层级与类型层级。
- 一个 Provider 抽象同时承载 LSP 服务器、SCIP 索引、tree-sitter 兜底与插件提供者，精确结果优先，缺失时有明确降级。
- 首批语言：TypeScript/JavaScript（含 JSX/TSX）、HTML、CSS/SCSS/Less、JSON、Vue、Python、Java、Go、Rust，以及 YAML、TOML、Markdown、Dockerfile 等配套语言。
- 第三方可以通过声明式清单和 WASM 组件扩展语言支持，无需修改宿主源码。
- 服务器崩溃、版本过期、请求取消等异常场景下，用户界面保持可用并给出明确状态。

### 性能目标

| 指标 | 目标 |
|---|---|
| Hover / Definition 端到端 p95（服务器已就绪） | 小于 100 ms |
| 客户端自身开销（IPC + 合并 + 渲染，不含服务器耗时） | p95 小于 10 ms |
| References / Workspace Symbol 首批结果 | 流式推送，首批结果延迟取决于服务器，客户端不阻塞 |
| 冷启动到首个精确结果 | 以夹具项目度量并逐语言设基线；期间用兜底结果保证可用 |
| 空闲资源 | 空闲服务器可回收；每个服务器的内存占用在状态栏可见 |

### 非目标

- 一期不实现补全、诊断、重命名、格式化、代码操作（接口与插件钩子预留）。
- 不兼容执行 VS Code 扩展的 JavaScript（不实现完整的 `vscode` API 宿主）。
- 不自研通用的语义分析器；只在无现成服务器的语言上提供基于 tree-sitter 的兜底。
- 不使用微软官方 Marketplace 作为扩展来源。

## 方案

### 1 总体架构

```
┌──────────────── Webview（Monaco / CodeMirror 6）────────────────┐
│ Provider 适配层：hover / definition / references /              │
│ documentSymbol / workspaceSymbol；导航历史栈；面板与状态栏       │
└───────────────┬──────────────────────────▲──────────────────────┘
        invoke（命令）                      │ Channel<T>（流式结果、进度）
┌───────────────▼──────────────────────────┴──────────────────────┐
│ Tauri 命令层  nav_*（类型化 DTO、取消、版本等待）               │
├──────────────────────────────────────────────────────────────────┤
│ nav-core                                                         │
│   DocStore：uri → {seq, Rope}（重启恢复与位置换算的数据源）      │
│   同步调度器（按 seq 重排）· 取消表 · 进度路由                   │
│   多路复用器：按请求类型合并 / 降级                              │
├──────────────────────────────────────────────────────────────────┤
│ Provider：LspProvider │ ScipProvider │ TreeSitterProvider │ Wasm  │
├──────────────────────────────────────────────────────────────────┤
│ 注册表 · 安装器 · 运行时探测 · 栈选择器 · 插件宿主（wasmtime）   │
├──────────────────────────────────────────────────────────────────┤
│ 传输：子进程 stdio ｜ 进程内 tokio::io::duplex                   │
└───────────────┬──────────────────────────────────────────────────┘
                ▼
   第三方语言服务器 / 自研兜底服务器 / .scip 索引
```

分层的目的是：协议、分析、索引、插件各自独立测试与演进；更换传输方式或语言服务器，不影响上层。

### 2 关键设计决策

| # | 决策 | 理由 | 放弃的方案 |
|---|---|---|---|
| D1 | LSP 客户端在 Rust 侧 | 文档状态集中在一处，便于崩溃恢复、多窗口、文件监听与进程管理；避免前端 LSP 库的版本对齐成本 | 前端持有客户端（`monaco-languageclient` 或 `@codemirror/lsp-client`），Rust 仅做字节管道 |
| D2 | 前端直接注册 Monaco Provider | 与 D1 一致，前端只承担 UI 适配，逻辑薄 | 引入 `monaco-vscode-api` 全套服务 |
| D3 | 用自带 `seq` 同步文档 | Tauri 的多个 `invoke` 之间没有顺序保证，需要显式序号保证"先变更后请求" | 依赖调用顺序；使用 Monaco 的 versionId |
| D4 | 位置编码固定使用 UTF-16 | JS 字符串偏移本身是 UTF-16 码元，与 LSP 默认一致，只有 0/1 起始的差别 | 协商 UTF-8 并在前端转换 |
| D5 | Provider 抽象 + 多路复用器 | 精确与近似来源可共存，服务器缺失或超时时可降级 | 每个语言各写一套分支逻辑 |
| D6 | 声明式注册表 + 安装器 | 绝大多数语言接入无需代码；便于第三方扩展 | 在代码中硬编码每个服务器 |
| D7 | 按项目选择 TypeScript 栈 | TS 7 原生 LSP 快且稳定，但缺少 API，Vue 等依赖插件的项目仍需 TS 6 | 全局固定一种栈 |
| D8 | 插件：声明式 + WASM 组件 | 沙箱、语言无关、API 面小；大多数插件零代码 | 兼容 VS Code 扩展宿主；沙箱 JS 作为主机制 |
| D9 | 大结果走 `Channel` 流式 | 与 LSP 的 partial result 对应，面板边收边渲染 | 一次性返回；使用全局事件 |
| D10 | SCIP 作为离线精确源 | LSIF 已被 SCIP 取代；适合大型单仓与 CI 预生成 | 自定义索引格式；依赖 stack-graphs 规则包 |

### 3 Rust 后端（nav-core）

#### 3.1 依赖与模块

| 用途 | Crate | 说明 |
|---|---|---|
| 协议类型 | `lsp-types` | 仅在 Rust 内部使用，IPC 边界使用自定义 DTO |
| LSP 客户端框架 | `async-lsp` | 同时支持服务端与客户端；通知处理器同步执行，避免通知乱序；也可用 `lsp-types` + `tokio-util` codec 自行实现帧编解码 |
| 文本镜像 | `ropey` | 提供字符与 UTF-16 码元索引互转 |
| 异步与取消 | `tokio`、`tokio-util`（`CancellationToken`） | |
| 文件监听与遍历 | `notify`、`ignore` | 监听范围由服务器动态注册的 glob 决定 |
| 类型同步 | `ts-rs` 或 `specta` | 从 Rust DTO 生成 TS 类型，避免两端漂移 |
| 日志 | `tracing` | 同时驱动"LSP 日志面板" |
| 路径 | `url`、`dunce` | URI 与路径互转；避免 Windows 的 `\\?\` 前缀 |

具体 API 以锁定的版本为准。

#### 3.2 文档状态与同步（最关键的坑）

Tauri 的异步命令可能并发执行：前端先后 `invoke('did_change')` 与 `invoke('hover')`，Rust 侧不一定按此顺序处理。如果 hover 先到，会得到过期位置的结果。设计如下：

- 前端为每个文档维护自己的 `seq`，每次变更加 1，同时作为 LSP 的 `version` 下发。不要直接使用 Monaco 的 `versionId`，它的增长规则不属于我们的契约。
- Rust 侧 `DocStore` 为每个文档保留小型重排缓冲：只按 `seq` 连续地应用变更，同时更新 `Rope` 镜像并转发给服务器；缺号则等待。
- 每个请求携带前端已发送的最新 `seq`。Rust 先等待 `applied_seq >= req.seq`，带超时（例如 500 ms），超时返回 `ContentModified`。
- 前端对同一事件循环内的多次变更做合并，减少 IPC 次数。
- 开发模式下加入一致性校验：前端周期性发送文本哈希，与 Rust 镜像比对，发现漂移则全量重发。
- **位置编码**：客户端固定使用 UTF-16。JS 的字符串偏移就是 UTF-16 码元，Monaco 的 `lineNumber`、`column` 减 1 即得到 LSP 的 `line`、`character`。若某服务器强制要求其他编码，由 Rust 用 `ropey` 在边界转换。
- 每个服务器单独记录"已下发的文档版本"，因为多服务器的启动时机不同，需要各自补发 `didOpen`。

#### 3.3 服务器进程管理

- **懒启动**：首次打开某语言文件时启动；`kill_on_drop(true)`；stderr 进入 `tracing` 与日志面板。
- **PATH 陷阱**：macOS 从 Finder 启动的 GUI 应用没有登录 shell 的 PATH，需要在启动时补全环境，或在设置里让用户指定绝对路径。
- **Windows**：使用 `CREATE_NO_WINDOW` 避免弹出控制台窗口；路径规范化用 `dunce::canonicalize`。
- **崩溃恢复**：指数退避重启；重启后依据 `DocStore` 对所有已打开文档重发 `didOpen`，前端无感知；连续失败超过阈值则熄火并在状态栏提示。
- **退出**：应用退出事件中依次发送 `shutdown`、`exit`，等待约 2 秒后强制结束。
- **空闲回收**：按服务器类型配置空闲超时（例如 jdtls 空闲 10 分钟回收），并限制并发服务器数。
- **进程内模式**：用 `tokio::io::duplex` 连接客户端与进程内服务器，省去进程管理；代价是崩溃与内存不隔离，需要 `catch_unwind` 隔离，默认仍使用子进程。
- **随应用分发的二进制**：使用 Tauri sidecar（`bundle.externalBin`，二进制按目标三元组命名），macOS 需要一并签名与公证。

#### 3.4 initialize 与服务器发起的请求

只声明 UI 真正支持的能力（完整清单见附录 A）。服务器会反向发起请求，必须逐个回应，否则很多服务器会卡住：

| 服务器 → 客户端 | 处理 |
|---|---|
| `window/workDoneProgress/create`、`$/progress` | 转为进度事件，驱动状态栏与流式结果 |
| `client/registerCapability` | 记录动态注册，尤其是 `didChangeWatchedFiles` 的 glob |
| `workspace/configuration` | 按 section 返回配置（含 Python 解释器路径、jdtls 设置等） |
| `workspace/applyEdit` | 一期返回 `applied: false` |
| `window/showMessage`、`logMessage` | 进入日志面板与通知 |
| 非标准请求（如 Vue 服务器与 TS 服务器之间的桥接） | 由"服务器间桥接"钩子处理，见 6.3 |

#### 3.5 IPC 命令契约

IPC 边界一律使用自定义 DTO（`camelCase`），并自动生成 TS 类型。

```rust
#[derive(Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PosReq { pub id: u64, pub uri: String, pub seq: u64, pub line: u32, pub character: u32 }

#[tauri::command]
async fn nav_hover(hub: State<'_, NavHub>, req: PosReq) -> Result<Option<HoverDto>, NavError> {
    let providers = hub.providers_for(&req.uri, Method::Hover).await?;
    hub.wait_applied(&req.uri, req.seq).await?;           // 保证 didChange 先于本请求
    let token = hub.register_cancel(req.id);              // 供 nav_cancel 使用，结束时注销
    tokio::select! {
        r = hub.mux().hover(&providers, &req) => Ok(r?),  // 并发询问、限时合并
        _ = token.cancelled() => Err(NavError::Cancelled),
    }
}
```

命令清单：

- 文档同步：`nav_did_open`、`nav_did_change`、`nav_did_close`、`nav_did_save`
- 查询：`nav_hover`、`nav_definition`（`kind` 区分 definition / declaration / typeDefinition / implementation）、`nav_references`、`nav_document_symbols`、`nav_workspace_symbols`、`nav_highlights`、`nav_call_hierarchy`、`nav_type_hierarchy`
- 控制：`nav_cancel`、`nav_status`（服务器与 Provider 状态）、`nav_restart`

DTO 约定：每个结果带 `source`（来自哪个 Provider）与 `precision`（`precise` 或 `searchBased`）字段，供界面显示"近似结果"标记。

#### 3.6 取消、流式与部分结果

- 前端快速重复发起 Hover 或符号搜索时，对旧请求调用 `nav_cancel(id)`，Rust 发送 `$/cancelRequest` 并终止对应任务；前端同时用代次计数忽略迟到的响应。
- References 与 Workspace Symbol 请求带 `partialResultToken`，Rust 把 `$/progress` 中的分片经 `Channel<T>` 分批推给前端（每批一两百条）。
- Channel 的定位：命令返回值用于一次性应答，事件用于低频广播，Channel 用于绑定某次命令的流式数据；全局事件不保证顺序，Channel 绑定单次 `invoke` 并按序投递。
- 注意：事件、Channel 消息与命令返回值三者之间没有相互的顺序保证，因此流的结束必须在 Channel 里发显式的 `Done` 消息，不能依赖命令返回来判断。

#### 3.7 文件监听与 URI

`notify` 仅按服务器动态注册的 glob 过滤，转成 `workspace/didChangeWatchedFiles` 发给服务器，并做防抖合并。URI 与路径的互转放在单一模块中，覆盖 Windows 盘符大小写、符号链接、百分号编码、非 `file:` 的虚拟 URI，全应用只使用这一个入口。

### 4 Provider 层

每个能力来源抽象为 Provider，由多路复用器按优先级与请求类型编排。

```rust
#[async_trait]
pub trait LanguageProvider: Send + Sync {
    fn id(&self) -> &str;
    fn priority(&self) -> i32;                    // 数值越大越优先
    fn precision(&self) -> Precision;             // Precise | SearchBased
    fn supports(&self, m: Method, doc: &DocInfo) -> bool;

    async fn hover(&self, d: &DocInfo, p: Pos, cx: &ReqCtx) -> Result<Option<Hover>>;
    async fn definition(&self, d: &DocInfo, p: Pos, cx: &ReqCtx) -> Result<Vec<LocationLink>>;
    async fn references(&self, d: &DocInfo, p: Pos, cx: &ReqCtx,
                        sink: PartialSink<Location>) -> Result<()>;
    async fn document_symbols(&self, d: &DocInfo, cx: &ReqCtx) -> Result<Vec<DocSymbol>>;
    async fn workspace_symbols(&self, q: &str, cx: &ReqCtx,
                               sink: PartialSink<WsSymbol>) -> Result<()>;
}
```

实现者：

- `LspProvider`：包装一个服务器进程，复用 DocStore、同步与取消。
- `ScipProvider`：读取 `.scip` 索引，纯本地查询。
- `TreeSitterProvider`：用 `locals.scm`、`tags.scm` 做文件内与跨文件近似解析。
- `WasmProvider`：插件贡献的 Provider。

#### 合并策略

| 请求 | 策略 |
|---|---|
| hover | 并发询问所有支持者，限时合并，去重，按优先级拼接；单个超时不影响其他 |
| definition / typeDefinition / implementation | 按优先级取第一个非空结果；精确源为空或超时才采用兜底源；结果标注来源与精度 |
| references / workspace symbols | 并集去重，精确源在前，流式推送 |
| documentSymbol / documentHighlight | 取主源；主源为空才用兜底 |
| diagnostics（后续） | 按服务器分组取并集 |

#### 降级链

导航分为"精确"与"搜索式"两类：LSP 与 SCIP 属于精确，tree-sitter 与文本搜索属于搜索式。精确源超过预算（默认 150 ms）仍无响应时，先返回搜索式结果并标注"近似结果"，避免服务器冷启动期间界面空白；精确结果到达后，后续请求即使用精确结果。

### 5 注册表、安装器、运行时与栈选择器

#### 5.1 服务器注册表

语言到服务器的映射、启动命令、根目录标记、初始化选项、安装来源全部用声明式配置描述，内置一份精选注册表，插件可追加，用户也可添加第三方注册表。包格式借鉴 Mason：包定义为独立的 YAML/TOML 文件，来源用带版本号的 purl 标识（GitHub 发布、npm、PyPI、Go 模块等），发布时编译为带校验和的 `registry.json`，并用 JSON Schema 校验。示例见附录 B。

#### 5.2 安装器

- 按平台选择资产，下载后校验 SHA-256，解压到应用数据目录，生成启动命令。
- 版本固定，不自动升级到未通过夹具验证的版本。
- 安装与升级失败要给出可操作的提示，并可回滚到上一版本。

#### 5.3 运行时探测与托管

| 服务器类别 | 需要的运行时 |
|---|---|
| TS 7 原生、gopls、rust-analyzer | 无（二进制） |
| TS 6 栈、Vue、HTML/CSS/JSON、YAML 等 | Node |
| basedpyright | Node 或 Python（取决于安装方式） |
| jdtls | JDK |

探测器优先使用系统环境，缺失时提供一键下载托管版本（Node、JDK）到应用数据目录；注册表条目声明版本约束。探测结果缓存，探测依据写入日志；状态栏显示当前使用的运行时，用户可切换。

#### 5.4 栈选择器

一个文件对应哪些服务器，由"栈"规则决定，规则读取项目特征（依赖版本、`tsconfig` 的 `plugins`、文件类型、根目录标记）。TypeScript 的规则见 6.2，示例见附录 B。同一文件同时挂多个服务器时（如 `.vue`），每个服务器各自维护文档下发状态。

### 6 首批语言接入

#### 6.1 覆盖范围

| 领域 | 语言 | 默认服务器 | 备选 |
|---|---|---|---|
| 前端 | TS/JS/TSX/JSX | TypeScript 7 原生 LSP | `typescript-language-server`（TS 6 栈） |
| 前端 | HTML、CSS/SCSS/Less、JSON | `vscode-langservers-extracted`（html/css/json） | 无 |
| 前端 | Vue | `@vue/language-server` + TS 6 栈 | TS 7 暂不支持，等 7.1 后复查 |
| 后端 | Python | basedpyright | Pyrefly、ty |
| 后端 | Java | jdtls（Eclipse JDT LS） | 无 |
| 后端 | Go | gopls | 无 |
| 后端 | Rust | rust-analyzer | 无 |
| 配套 | YAML、TOML、Markdown、Dockerfile | yaml-language-server、taplo、marksman、dockerfile 服务器 | 按需 |

第二批（按需评估）：C#、PHP、Kotlin、Svelte、Astro。这几个的服务器现状在本方案编写时未逐一核实，开工前需单独评估。

#### 6.2 TypeScript / JavaScript：两套栈并存

**事实依据。** TypeScript 7 于 2026 年 7 月 8 日 GA，是用 Go 重写的原生版本；编辑器支持建立在 LSP 之上并利用多线程。官方数据称，新语言服务器与 TS 6 相比，失败命令减少 80% 以上，崩溃减少 60% 以上。但 TS 7.0 不带稳定的程序化 API，预计 7.1 提供；依赖 TypeScript 内嵌 API 的工具（Volar、typescript-eslint 等）暂时只能依赖 TS 6，官方也说明 Vue、MDX、Astro、Svelte 等工作流暂时不能使用 TS 7。

**栈选择规则：**

| 条件 | 采用的栈 |
|---|---|
| 项目的 `typescript` 依赖为 7.x，且无 tsserver 插件，无 Vue/Svelte/Astro/Angular | **TS 7 原生**（1 个进程） |
| 项目依赖 TS 5.x/6.x，或 `tsconfig` 的 `compilerOptions.plugins` 非空，或含 Vue/Svelte/Astro/Angular | **TS 6 栈**：`typescript-language-server`，跟随项目自己的 TypeScript，缺失时使用托管的 TS 6 |
| `.vue` 文件 | **Vue 混合栈**（见 6.3） |

**启动方式。** 预览阶段 nvim-lspconfig 使用的是 `tsgo --lsp --stdio`；该服务器原生支持 monorepo，同一个进程会自动找到各包对应的 tsconfig，不需要为每个包起一个实例；项目根以锁文件（`package-lock.json`、`yarn.lock`、`pnpm-lock.yaml`、`bun.lock` 等）加 `.git` 判定。GA 之后二进制随 `typescript` 包发布，启动参数以所锁定版本的 `--help` 为准，并把整条命令放在注册表中，不要写死在代码里。

**注意事项：**

- TS 7 新增了"转到源码定义"，它是非标准请求，作为命令贡献接入，不混入标准 Definition。
- 与 TS 6 并存时，TS 官方提供兼容包 `@typescript/typescript6`（可执行文件为 `tsc6`），安装器可借此在托管目录里放置 TS 6。
- TS 7.1 Beta 已于 2026 年 10 月 20 日发布，可能带来新的 API；复查 Vue 工具链是否支持 TS 7 后再调整栈选择规则。

#### 6.3 Vue：混合模式与服务器间桥接

Vue 服务器的混合模式下，`@vue/language-server` 只管理模板中的 CSS/HTML 部分，必须同时运行一个加载了 `@vue/typescript-plugin` 的 TypeScript 服务器来负责 TS 部分。对多路复用器的要求：

- `.vue` 文件同时向两个服务器发送 `didOpen/didChange`；Hover 并发合并，Definition 按优先级取非空结果；`documentSymbol` 以 Vue 服务器为主源。
- 较新版本的 Vue 服务器需要客户端在两个服务器之间转发 TS 服务器请求（具体协议以所选版本文档为准）。因此多路复用器预留"服务器间桥接"钩子，可由声明式配置或 WASM 插件实现。
- TS 6 栈所需的 Node 与 TypeScript 6 由安装器托管，不依赖用户环境。

#### 6.4 HTML、CSS、JSON

使用 `vscode-langservers-extracted`（依赖 Node）。JSON 的 Hover 与补全依赖 schema，需接入 SchemaStore 并允许项目内映射。HTML 内嵌 CSS/JS 的 Hover 效果以测试矩阵验证，不假设与 VS Code 一致。

#### 6.5 Python

| 服务器 | 状态 | 许可证 |
|---|---|---|
| basedpyright | 评测中被认为是最成熟、贡献者最多的候选 | MIT |
| Pyrefly（Meta） | 1.0.0 于 2026 年 5 月发布；Hover 文档渲染评价最好；发布节奏接近每周 | MIT |
| ty | 2026 年仍为 Beta；启动速度最快；发布节奏接近每周 | MIT |
| Zuban | LSP 较基础 | AGPL-3.0 + 商业许可，不复用 |
| Pylance | 闭源，捆绑 pyright | 闭源，不可复用 |

**决策**：默认 basedpyright，Pyrefly 与 ty 作为可切换选项并入注册表。选择稳定性优先；最终默认值以第 12 节的评测夹具结果为准，而不是只看第三方评测。典型搭配还可以加上 `ruff server` 负责 lint 与格式化，本期不纳入验收。

**接入要点：**

- **解释器发现**：扫描项目内 `.venv`/`venv`、uv、poetry、conda、pyenv，让用户在状态栏选择，通过 `workspace/configuration` 把解释器路径返回给服务器（配置键因服务器而异，需逐个核对）。解释器选错是 Python 导航失败最常见的原因。
- **根目录标记**：`pyproject.toml`、`setup.py`、`setup.cfg`、`requirements.txt`、`.git`。
- **外部文件**：跳到 `site-packages` 或服务器自带的 typeshed 存根时，在只读标签页中打开并标注来源。
- **启动命令**：通常是同一二进制加参数（例如 `basedpyright-langserver --stdio`），以所装版本为准。

#### 6.6 Java（jdtls，接入成本最高）

- **JDK 要求**：不同时期的文档对 jdtls 的最低 JDK 要求不一致（有的写 21，VS Code Java 扩展最新页面写 25）。因此每个 jdtls 版本在注册表里声明最低 JDK，缺失时提示或下载托管 JDK，不写死某个数字。
- **JDK 查找顺序**：沿用 VS Code Java 的约定——专用设置、`JDK_HOME`、`JAVA_HOME`、系统 PATH，再加应用托管 JDK 兜底。
- **数据目录**：jdtls 用 `-data` 指定索引数据目录，多个项目必须各用独立目录；按工作区路径哈希在应用数据目录下建立。
- **Lombok**：需下载 Lombok jar 并作为 Java agent 注册；检测到项目依赖 Lombok 时自动启用。
- **根目录标记**：`pom.xml`、`build.gradle(.kts)`、`settings.gradle`、`mvnw`、`gradlew`、`.git`。
- **体验**：首次导入 Maven/Gradle 项目可能需要数分钟，期间走降级链并在状态栏展示进度；空闲回收；限制 JVM 堆。
- **虚拟文档**：跳到无源码的类时，服务器可能返回 `jdt://` 之类的 URI，需 `resolve-virtual-document` 钩子（见 9.4）。

#### 6.7 Go 与 Rust

- **Go（gopls）**：单个二进制；前置依赖是 Go 工具链在 PATH 中；根标记 `go.work`、`go.mod`；跳转到标准库依赖 `GOROOT` 源码，作为只读外部文件。
- **Rust（rust-analyzer）**：按注册表的 GitHub Release 来源安装；前置依赖是 rustup 工具链与 `rust-src` 组件（缺少则无法跳转到标准库）；常见做法是配独立的 target 目录，避免与用户的 `cargo build` 争抢锁；首次索引期间通过 `$/progress` 向状态栏报告进度；内存占用大，需有空闲回收。

#### 6.8 配套语言

YAML、TOML、Markdown、Dockerfile 使用轻量服务器，以声明式清单接入，不单独投入适配工作；若某个服务器表现不佳，只用 tree-sitter 兜底（大纲与近似跳转）。

#### 6.9 语言特定的 Hover 与导航处理

| 场景 | 处理 |
|---|---|
| 跳到 `.d.ts` 还是源码 | "转到源码定义"作为命令贡献，不混入标准 Definition |
| 跳到 `node_modules`、`site-packages`、`GOROOT`、JDK 源码、Rust 标准库 | 只读标签页，并显示来源路径 |
| Vue SFC | Hover 与跳转并发合并；`documentSymbol` 以 Vue 服务器为主源 |
| 多个同名定义（重载、条件导出） | 全部返回，Peek 列出 |
| Hover Markdown 中的 `command:` 链接 | 默认不执行；仅白名单命令转发到 `workspace/executeCommand` |
| 栈差异 | 状态栏显示当前项目采用的栈（TS 7 / TS 6 / Vue 混合），便于排查 |

### 7 前端（Monaco）

#### 7.1 编辑器选型

| | Monaco | CodeMirror 6 |
|---|---|---|
| VS Code 式体验 | 内置 hover、Peek、查找控件、小地图 | 需自行搭建 Peek 与面板 |
| 体积与可定制 | 较重 | 轻，高度可定制 |
| 现成 LSP 方案 | `monaco-languageclient`（需与 `monaco-vscode-api`、vscode、monaco-editor 严格对齐版本，不匹配时会出现运行时断言错误） | `@codemirror/lsp-client`（通过 Transport 接口收发 JSON 消息，支持 hover、跳转、查找引用等；发布时作者称使用面尚不广，需实测） |

**决策**：以 Monaco 为默认，Rust 持有客户端、前端直接注册 Provider，因此不引入 `monaco-languageclient` 与 `monaco-vscode-api` 的版本矩阵。若后续转向 CodeMirror 6，Provider 适配层按同一套命令契约重写即可，后端不变。

#### 7.2 同步与 Provider 适配

```ts
monaco.languages.registerHoverProvider('typescript', {
  async provideHover(model, pos, token) {
    const id = nextReqId();
    token.onCancellationRequested(() => invoke('nav_cancel', { id }));
    const r = await invoke<HoverDto | null>('nav_hover', {
      req: { id, uri: model.uri.toString(), seq: sync.seqOf(model),
             line: pos.lineNumber - 1, character: pos.column - 1 } });
    return r && { range: toRange(r.range), contents: r.contents.map(value => ({ value })) };
  },
});
```

- 监听 `model.onDidChangeContent`，把 `e.changes` 转成 LSP 的 `contentChanges` 发给 `nav_did_change`。Monaco 的 changes 按从后往前的顺序给出，按原顺序逐条发送即可；多光标编辑与"全部替换"必须有专项测试。
- Provider 按语言 ID 注册，返回结果按 DTO 中的 `source`、`precision` 渲染标记。

#### 7.3 跨文件跳转、Peek 与导航历史

- `registerDefinitionProvider` 返回 `LocationLink`，用 `originSelectionRange` 驱动 Ctrl/Cmd 悬停下划线；macOS 用 Cmd，其余用 Ctrl，沿用 Monaco 的修饰键设置。
- Monaco 独立版默认只在当前模型内跳转。需要两步：注册 `monaco.editor.registerEditorOpener` 实现"打开文件并定位"；在 Provider 返回前，为涉及的未打开文件预先 `createModel`（只读，内容通过 Rust 读文件命令获取），否则 Peek 预览会失败。预建的 model 要有 LRU 淘汰。
- 目标在工作区外（标准库、依赖、生成文件）时，在只读标签页中打开并标注来源。
- 自建**导航历史栈**（uri、选区、滚动位置），支持 Alt+←/→ 前进后退；每次跳转前压栈，光标手动移动超过一定距离也记一条。
- 多个定义时弹出 Peek 或候选列表，不擅自选第一个。

#### 7.4 Hover 渲染与安全

- Rust 把 `MarkedString`、`MarkupContent`、数组统一为 `Vec<String>`（Markdown），前端不再处理 LSP 的联合类型。
- 排版沿用约定：语言代码块（签名）→ 分隔线 → 文档注释；代码块用与编辑区一致的高亮器渲染；类型过长时折叠。
- 用 markdown-it + DOMPurify 之类净化，**禁止服务器内容注入原始 HTML 或脚本**；在 `tauri.conf.json` 中配置严格的 CSP。
- 链接统一拦截：`file://` 走应用内跳转，`http(s)` 走受限的外链打开并做白名单，`command:` 见 6.9。
- 按来源分组展示多个 Provider 的 Hover，避免内容混杂。

#### 7.5 面板与搜索

- **References**：按文件分组、虚拟滚动，行内显示上下文片段；边接收 Channel 分片边渲染，显示总数与"仍在加载"状态。
- **Outline 与面包屑**：使用层级化的 `documentSymbol`；对已打开文件在内容稳定约 300 ms 后刷新；要求 `range` 包含 `selectionRange`。
- **Ctrl+T 符号搜索**：输入防抖；发新请求前取消旧请求；结果数量截断（建议 200 条以内）。
- **状态栏**：显示每个服务器的健康、索引进度、内存、当前栈与解释器 / JDK。
- **日志面板**：LSP 追踪日志环形缓冲，便于排查与上报。

### 8 离线索引与兜底

#### 8.1 SCIP 作为离线精确源

SCIP 是语言无关的代码索引协议（Protobuf），用于跳转定义、查找引用、查找实现，已取代 LSIF。scip-typescript、scip-java 等 indexer 可在本地或 CI 生成索引，使用时无需在线语言服务器。`ScipProvider` 按工作区查找 `.scip` 文件（路径可配置，也可由插件提供 indexer 命令来生成），建立"文件 → 符号出现"索引。适合大型单仓与 CI 预生成的场景：服务器冷启动时 SCIP 已能给出精确跳转。索引可能落后于未保存的编辑，需比对文件哈希，不一致时降级。

#### 8.2 tree-sitter 兜底

每个首批语言配 tree-sitter 语法与 `highlights.scm`、`locals.scm`、`tags.scm`：TypeScript/TSX、JavaScript、HTML、CSS、JSON、Python、Java、Go、Rust、Vue（社区语法，质量需实测）、YAML、TOML、Markdown。负责三件事：

- 语法高亮的基础来源（Monaco 侧也可并用 TextMate 资产）；
- 精确服务器未就绪或超时时的文件内近似跳转与大纲；
- 在已建好的符号索引上做跨文件的搜索式跳转，并标注"近似"。

注意：tree-sitter 只适合做近似兜底，不要指望它替代语义服务器。有项目实测发现已发布的 tree-sitter-stack-graphs 规则包在真实仓库上准确率很低，因此不把 stack-graphs 作为精确来源。

### 9 插件体系

#### 9.1 路线选型

| 路线 | 优点 | 缺点 |
|---|---|---|
| A. 兼容 VS Code 扩展 | 生态最大 | API 面庞大，依赖 Node 运行时，版本追着跑；Theia 的经验是每个版本只完整支持到某个 VS Code API 版本，部分 API 只是空桩 |
| B. WASM 组件插件（Zed 式） | 沙箱、语言无关、API 面小 | 生态从零起步，需要 SDK |
| C. 声明式清单 + LSP/DAP 作为边界 | 零代码即可接入语言支持，复用全部语言服务器 | UI 扩展能力弱 |
| D. 沙箱里跑 JS/TS | 开发者基数大 | 安全与 API 稳定性成本高 |

**决策**：核心采用 **C + B**。A 只做声明式资产兼容：导入 Open VSX 上 `.vsix` 里的主题、片段、`language-configuration.json`、TextMate 语法，不执行扩展 JS，不使用微软官方 Marketplace。D 留到后期，且只用于 UI 贡献，放在 iframe 沙箱里通过 postMessage 通信。

Zed 的做法可作参考：扩展是带清单的 Git 仓库，过程化部分用 Rust 编译为 WebAssembly（`wasm32-wasip2`）；大多数扩展不需要任何代码，只有语言服务器、context server、调试器类才需要代码；提供语言服务器的扩展不得把服务器本体打进扩展，而是下载或在用户环境中检测。本方案的改进点是把"服务器的安装与启动"也做成声明式（5.1），让语言服务器类插件也能做到零代码。API 设计自行定义，不照搬他人宿主代码。

#### 9.2 三层插件模型

1. **声明式（无代码）**：语言定义、语法与 queries、语言服务器（安装 + 启动 + 配置）、主题、片段、快捷键。
2. **WASM 组件（沙箱代码）**：处理声明式表达不了的逻辑，例如按工作区计算启动命令、动态生成初始化选项、改写 Hover/跳转结果、解析虚拟文档、服务器间桥接、提供自己的 `LanguageProvider`。
3. **外部进程**：语言服务器、indexer 等本地二进制，由宿主按清单启动，受权限约束。

区分：**Tauri 自身的插件**是编译期、可信的 Rust crate，用于宿主自己的功能扩展，不适合作为第三方运行时插件的机制。

#### 9.3 清单示例（`plugin.toml`）

```toml
[plugin]
id = "acme.mylang"
version = "0.3.0"
api = "1"                              # 宿主插件 API 主版本
license = "MIT"

[[language]]
id = "mylang"
extensions = ["my"]
grammar = "grammars/mylang.wasm"       # tree-sitter
queries = "queries/"                   # highlights.scm / locals.scm / tags.scm
editor_config = "language-configuration.json"

[[language_server]]
id = "mylang-ls"
languages = ["mylang"]
root_markers = ["mylang.toml", ".git"]
args = ["--stdio"]
initialization_options = { checkOnSave = true }
settings_schema = "schema/settings.json"

[language_server.install]
source = "pkg:github/acme/mylang-ls@1.4.2"
bin = "mylang-ls"
sha256 = { linux_x64 = "<hex-sha256>", darwin_arm64 = "<hex-sha256>", win_x64 = "<hex-sha256>" }

[component]                            # 可选：需要代码时才有
wasm = "plugin.wasm"

[permissions]
spawn = ["mylang-ls"]
fs = ["workspace:read"]
network = ["github.com"]               # 仅安装阶段
```

#### 9.4 WASM 接口（WIT）

Component Model 用 WIT 这种与语言无关的接口描述语言定义接口；宿主侧用 wasmtime 的 `bindgen!` 读取同一份 WIT 生成带类型的包装，并通过 WASI Preview 2 的 linker 提供系统能力。插件作者可用 Rust、Go、JS 等任何支持组件模型的语言实现。

```wit
package editor:plugin@1.0.0;

interface host {
  log: func(level: u8, msg: string);
  find-binary: func(name: string) -> option<string>;           // 在 PATH 与托管目录中查找
  read-file: func(path: string) -> result<list<u8>, string>;   // 受 fs 权限约束
}

interface hooks {
  record command { program: string, args: list<string>, env: list<tuple<string, string>> }

  language-server-command: func(server-id: string, root: string) -> result<command, string>;
  initialization-options: func(server-id: string, root: string) -> option<string>;   // JSON
  transform-hover: func(uri: string, markdown: list<string>) -> list<string>;
  resolve-virtual-document: func(uri: string) -> option<string>;                     // 如 jdt://
}

world plugin {
  import host;
  export hooks;
}
```

执行约束：

- **热路径预算**：`transform-hover` 这类钩子在请求路径上，限制在几十毫秒内，超时直接跳过并记日志。使用 wasmtime 的 epoch interruption 或 fuel 做硬中断，并限制每个实例的内存。
- **宿主函数全部走权限检查**：路径是否在授权范围内、命令是否在 `spawn` 白名单里。
- **版本化**：`package` 带版本号，宿主同时支持当前与上一个主版本一段时间；新版 API 编译的插件无法在旧版宿主上运行，宿主维护"宿主版本 ↔ API 版本"的兼容表，安装时校验。

#### 9.5 权限与安全

Wasm 模块默认待在内存安全的沙箱里，除非宿主提供相应能力，否则无法使用操作系统接口。权限模型为"清单声明 → 用户确认 → 宿主按授权构造 WASI 上下文"：

- 文件：只预开放授权目录；网络：默认关闭，按域名授权；进程：只能启动清单声明且已安装的二进制。
- 每个插件有独立数据目录，卸载时一并清理。
- 安装时展示权限列表；升级时权限扩大需要重新确认。
- 下载的二进制必须过校验和；注册表条目可加签名，并提供"禁用 / 吊销"开关。
- 插件日志、崩溃与耗时单独统计；异常插件自动停用并提示。
- Webview 侧：只暴露受限的 `nav_*` 与少量宿主命令；Tauri 的 capabilities/permissions 限制 webview 能调用的命令，不授予通用 shell 权限；服务器启动命令只来自 Rust 侧受信任的配置与已校验的插件清单，不接受前端传入的可执行路径。

#### 9.6 发布、版本与注册表

- 自建 Mason 风格注册表：插件清单编译为带校验和的 `registry.json`，支持用户添加第三方注册表。
- 语义化版本；插件声明所需的宿主 API 版本；宿主给出兼容性检查结果。
- 服务器本体不打进插件，由安装器按清单下载。

#### 9.7 开发者体验

- `plugin-sdk` crate（封装 `wit-bindgen`）与模板仓库，目标 `wasm32-wasip2`。
- "安装开发版插件"命令：从本地目录加载并覆盖已安装版本，支持前台日志模式。
- `plugin validate`：用 JSON Schema 校验清单，并检查权限与声明是否匹配。
- 一致性测试：沿用标记式夹具，让插件作者对自己的服务器配置跑 Hover/跳转回归。
- 文档：每个钩子配最小示例，并说明时延预算。

### 10 自研服务器（仅兜底场景）

只有在某个语言没有可用的开源服务器时才自研，且遵循以下原则：

- **分层**：`analysis`（纯库，无协议）与 `lsp`（协议外壳）分离；Hover 与 Definition 共用同一个"位置 → 节点 → 符号"入口。
- **解析**：tree-sitter 增量解析；其列是字节偏移，转换集中在协议边界。
- **增量计算**：查询式缓存，导出签名未变则不让依赖文件失效；规模不大时用"文件哈希 + 依赖图 + 脏标记"即可，不必引入重型框架。
- **索引**：`ignore` 遍历、`rayon` 并行；标识符倒排索引做 References 候选，再对候选文件做绑定验证；持久化用 SQLite 或 `redb`，以"路径 + 内容哈希"为键；工作区符号模糊匹配可用 `nucleo`。
- **并发**：请求全程支持取消，过期返回 `ContentModified`；重活放到 `spawn_blocking`。
- **部署**：可作为独立二进制，也可通过进程内 `duplex` 嵌入。

### 11 性能与可观测性

- 在"前端发起 → Rust 收到 → 服务器响应 → 前端渲染"四个点用 `tracing` 打时间戳，持续定位瓶颈。
- 小 payload 的 IPC 开销通常可忽略，不过早优化；真正的成本在大结果的序列化，因此分批走 Channel。
- 后台索引与服务器预热不阻塞已打开文件的请求；打开的文件优先分析。
- 每个服务器的内存、CPU、请求延迟分布在状态栏与日志面板可见；空闲回收与并发上限可配置。
- Monaco 预建的只读 model 采用 LRU 淘汰。

### 12 测试与质量保障

- **夹具项目**：前端——React + TS（Vite）、Vue 3 + TS、Next.js、pnpm monorepo；后端——Node（Express）、Python（FastAPI 与 Django 各一）、Spring Boot（Maven）、Go（gin 或标准库）、Rust（axum）。项目版本固定，夹具中只保留最小子集与"期望位置"标记。
- **每个项目统一用例**：符号 Hover（局部变量、导入符号、库函数、带文档注释的函数）；Definition（同文件、跨文件、跳外部依赖、跳标准库）；References 与 Workspace Symbol（规模、延迟、首批返回时间）；Document Symbol（层级正确，`range` 包含 `selectionRange`）；异常场景（服务器崩溃重启、过期请求取消、编辑中语法不完整）；栈选择（TS 5/6/7 切换、含 `compilerOptions.plugins`、Vue 项目）。
- **Rust 侧**：用 `duplex` 在内存里拉起服务器与客户端，跑完整 LSP 场景，覆盖乱序命令、取消、崩溃重启后的文档恢复。
- **前端适配层**：用 `@tauri-apps/api/mocks` 的 `mockIPC` 模拟后端，单测位置换算、changes 转换、取消逻辑。
- **端到端**：Tauri 官方 WebDriver 方案在 macOS 上有限制，端到端只保留少量冒烟用例；三平台各跑一次冒烟。
- **编码与边界**：含中文、emoji、CRLF/LF 混用、BOM、超长行、多光标编辑。
- **指标**：Hover/Definition p95 延迟、冷启动到首个精确结果的时间、内存占用，以及与"参考结果"（对应服务器的 CLI 或 VS Code 的结果）的一致率。Python 默认服务器的最终选择用这组夹具评测后再定。

### 13 仓库结构

```
crates/
  app/                 # Tauri 宿主
  nav-core/            # DocStore、seq 同步、取消、多路复用器
  provider-api/        # LanguageProvider trait、DTO
  provider-lsp/        # LSP 客户端，包装 async-lsp
  provider-scip/
  provider-treesitter/
  plugin-host/         # wasmtime、WIT 绑定、权限、钩子调度
  plugin-sdk/          # 供插件作者使用
  registry-client/     # purl 解析、下载、校验、安装、运行时探测
wit/                   # editor:plugin 接口
registry/              # 内置注册表（YAML/TOML → registry.json）
fixtures/              # 各语言夹具项目与期望位置标记
```

## 里程碑

分两条轨道并行推进。每个阶段给出退出标准，达标才进入下一阶段。

### 语言覆盖轨

| 阶段 | 内容 | 退出标准 |
|---|---|---|
| P0 技术验证 | 以 TS 7 原生服务器打通端到端：Tauri IPC、`seq` 同步、Monaco Hover/Definition；测量 IPC 与时序 | 乱序用例稳定通过；Hover/Definition 延迟达到目标 |
| P1 核心与 Web 栈 | `nav-core`、Provider 层、注册表与安装器；TS 7、HTML、CSS、JSON；tree-sitter 兜底；导航历史 | Web 夹具项目的统一用例全部通过；崩溃恢复可用 |
| P2 Python | basedpyright、解释器发现、只读外部文件 | FastAPI/Django 夹具通过；解释器切换可用 |
| P3 Go 与 Rust | gopls、rust-analyzer；托管运行时与探测器 | Go/Rust 夹具通过；缺失工具链时有明确提示 |
| P4 TS 6 栈与 Vue | 栈选择器、`typescript-language-server`、Vue 混合栈与服务器间桥接 | Vue 夹具通过；TS 版本切换用例通过 |
| P5 Java | jdtls、JDK 探测与托管、数据目录、Lombok、虚拟文档钩子 | Spring Boot 夹具通过；首次导入期间降级链可用 |
| P6 配套与评估 | YAML、TOML、Markdown、Dockerfile；评估 C#、PHP、Kotlin、Svelte、Astro | 配套语言冒烟通过；第二批评估结论形成 |

### 平台与插件轨

| 阶段 | 内容 | 退出标准 |
|---|---|---|
| PL1 声明式插件 | 清单 schema、语言与服务器声明、主题与片段、注册表客户端 | 以一个第三方示例插件完成"零代码接入新语言服务器" |
| PL2 WASM 宿主 | wasmtime 集成、WIT、权限与沙箱、开发者模式、SDK 与模板 | 示例插件通过钩子改写 Hover；超时与越权被正确拦截 |
| PL3 资产与离线索引 | Open VSX 声明式资产导入；`ScipProvider` | 导入主题与片段可用；SCIP 索引可提供精确跳转并标注 |
| PL4 生态 | 第三方注册表、签名与吊销、可选的 UI 贡献（iframe 沙箱） | 吊销流程演练通过 |

## 风险与应对

| 风险 | 影响 | 应对 |
|---|---|---|
| 命令乱序导致结果错位 | Hover/跳转落在错误位置 | `seq` + 重排缓冲 + 请求前等待；专项测试；开发模式哈希校验 |
| 前端与 Rust 文本漂移 | 持续性错位 | 周期性哈希比对，漂移时全量重发 |
| TS 7 暂无 API，Vue 等生态要求 TS 6 | 需要维护两套栈 | 栈选择器并存；7.1 发布后复查并移除桥接 |
| Python 服务器迭代快 | 版本升级引入回归 | 固定版本，夹具回归通过才升级；保留 basedpyright 作为稳定备选 |
| 运行时缺失（Node、JDK、解释器、工具链） | 服务器启动失败 | 探测器先行，给出可操作提示或一键下载托管版本 |
| macOS 从 Finder 启动缺少 PATH | 找不到服务器 | 启动时补全环境，或允许指定绝对路径 |
| jdtls 启动慢、占内存多 | 体验差 | 降级链先给近似结果、空闲回收、限制堆 |
| 服务器怪癖与非标准扩展 | 行为不一致 | 适配钩子 + 兼容性测试矩阵；按服务器关闭有缺陷的能力 |
| 多服务器结果重复或冲突 | 界面混乱 | 去重、来源标注、按语言可配置优先级 |
| 供应链（下载的二进制、第三方插件） | 安全事故 | 版本固定、校验和、签名、权限确认、吊销开关 |
| 插件 API 稳定性 | 生态碎片化 | WIT 版本化、兼容表、弃用周期；先小而稳地开放钩子 |
| WASM 钩子拖慢热路径 | Hover 变慢 | 超时与中断、内存限制、失败即跳过 |
| 安装包体积（内嵌 wasmtime） | 分发成本 | 先评估实际增量；必要时把插件宿主做成按需下载的组件 |
| 三平台 webview 差异 | 行为不一致 | CI 三平台冒烟；避免依赖单一内核的特性 |
| Markdown 注入与链接风险 | 安全 | 净化 + 严格 CSP + 链接白名单 + `command:` 白名单 |
| 许可证 | 合规 | 逐项核对服务器、注册表、WIT 与 SDK 的许可证；排除 AGPL 与闭源组件 |
| 用户对"兼容 VS Code 扩展"的期望 | 预期落差 | 文档明确范围：只导入声明式资产，不执行扩展 JS |
| 夹具项目维护成本 | 测试腐化 | 项目版本固定，只保存最小子集与期望位置标记 |

## 待确认事项

1. **Python 默认服务器**：当前选择 basedpyright 以求稳；若更看重启动速度与 Hover 文档质量，可先评测 Pyrefly 与 ty 再定。
2. **里程碑顺序**：Java 因接入成本最高被放在后面；若主要用户是 Java 后端，可提前。
3. **目标项目规模**：大型 monorepo 是否为首要场景，会影响 TS 栈取舍与索引策略。
4. **编辑器最终选型**：Monaco 为默认；若更看重体积与定制，改用 CodeMirror 6，则需要自建 Peek 与面板。
5. **许可证与合规**：确认产品的分发许可证，并逐项核对第三方服务器、注册表数据与 SDK 的许可证条款。
6. **目标平台**：是否需要支持 Linux 的 WebKitGTK，以及是否需要远程开发 / 容器开发场景（影响 URI 与路径处理）。

## 附录

### 附录 A：客户端能力声明（initialize）

| 分类 | 能力 |
|---|---|
| general | `positionEncodings: ["utf-16"]` |
| textDocument | `synchronization`（增量）；`hover.contentFormat: ["markdown", "plaintext"]`；`definition / declaration / typeDefinition / implementation` 的 `linkSupport: true`；`references`；`documentSymbol.hierarchicalDocumentSymbolSupport: true`；`documentHighlight`；`callHierarchy`；`typeHierarchy` |
| workspace | `workspaceFolders`；`configuration`；`didChangeWatchedFiles.dynamicRegistration`；`symbol`（含 `resolveSupport` 视情况） |
| window | `workDoneProgress: true`；`showMessage` |

只声明界面真正支持的能力；新增 UI 能力后再追加声明。

### 附录 B：注册表与栈选择示例（示意）

示意中的命令与参数以所锁定版本为准；版本号示例取自本文撰写时的公开信息，实施时固定为通过夹具验证的版本。

```toml
[[language_server]]
id = "ts-native"
languages = ["typescript", "typescriptreact", "javascript", "javascriptreact"]
args = ["--lsp", "--stdio"]            # 预览期为 tsgo --lsp --stdio；GA 后以所装版本 --help 为准
root_markers = ["package-lock.json", "yarn.lock", "pnpm-lock.yaml", "bun.lock", "bun.lockb", ".git"]
[language_server.install]
source = "pkg:npm/typescript@7.0.2"
bin = "tsc"

[[language_server]]
id = "ts6"
languages = ["typescript", "typescriptreact", "javascript", "javascriptreact"]
args = ["--stdio"]
requires = { runtime = "node" }
[language_server.install]
source = "pkg:npm/typescript-language-server"      # 版本固定在注册表中
bin = "typescript-language-server"

[[language_server]]
id = "vue-ls"
languages = ["vue"]
requires = { runtime = "node" }
[language_server.install]
source = "pkg:npm/@vue/language-server"            # 混合模式；需配合 ts6 与 @vue/typescript-plugin
bin = "vue-language-server"

[[language_server]]
id = "basedpyright"
languages = ["python"]
args = ["--stdio"]
root_markers = ["pyproject.toml", "setup.py", "setup.cfg", "requirements.txt", ".git"]
[language_server.install]
source = "pkg:pypi/basedpyright@1.39.8"
bin = "basedpyright-langserver"

[[language_server]]
id = "jdtls"
languages = ["java"]
root_markers = ["pom.xml", "build.gradle", "build.gradle.kts", "settings.gradle", "mvnw", "gradlew", ".git"]
requires = { runtime = "jdk", min = "按 jdtls 版本在注册表声明" }
data_dir = "per-workspace"             # 对应 -data，按工作区路径哈希

[[language_server]]
id = "gopls"
languages = ["go"]
root_markers = ["go.work", "go.mod", ".git"]
requires = { toolchain = "go" }

[[language_server]]
id = "rust-analyzer"
languages = ["rust"]
root_markers = ["Cargo.toml", "rust-project.json", ".git"]
requires = { toolchain = "rustup", components = ["rust-src"] }

[[language_server]]
id = "vscode-web"
languages = ["html", "css", "scss", "less", "json", "jsonc"]
requires = { runtime = "node" }
[language_server.install]
source = "pkg:npm/vscode-langservers-extracted"
bins = ["vscode-html-language-server", "vscode-css-language-server", "vscode-json-language-server"]

[[stack]]
id = "web-ts-native"
match = { files_any = ["tsconfig.json", "package.json"], typescript_major = 7 }
unless = { globs_any = ["**/*.vue", "**/*.svelte", "**/*.astro", "angular.json"], tsconfig_plugins = true }
servers = ["ts-native", "vscode-web"]

[[stack]]
id = "web-ts6"
match = { files_any = ["tsconfig.json", "package.json"] }
servers = ["ts6", "vscode-web"]        # 当 typescript 主版本 < 7，或存在 tsserver 插件时命中

[[stack]]
id = "web-vue"
match = { globs_any = ["**/*.vue"] }
servers = ["vue-ls", "ts6", "vscode-web"]
bridge = { from = "vue-ls", to = "ts6" }   # 服务器间桥接，由内置或插件钩子实现
```

栈规则按声明顺序与特异度匹配；命中多条时，更具体的规则（含 Vue）优先。

### 附录 C：参考资料

下列资料用于核实方案中涉及的生态现状，实施时请对照最新版本的官方文档。

- TypeScript 7.0 发布公告：https://devblogs.microsoft.com/typescript/announcing-typescript-7-0/
- nvim-lspconfig 的 tsgo 配置（启动参数与 monorepo 说明）：https://git.sudomsg.com/mirror/nvim-lspconfig/tree/lsp/tsgo.lua?h=v2.5.0
- Vue Language Tools（混合模式）：https://github.com/vuejs/language-tools
- Python 类型检查器与语言服务器对比：https://pydevtools.com/handbook/explanation/how-do-mypy-pyright-and-ty-compare/ ，https://pydevtools.com/handbook/explanation/what-is-a-python-language-server/
- Positron 的 Python 类型检查器评测：https://positron.posit.co/blog/posts/2026-03-31-python-type-checkers
- Pyrefly 发布记录：https://github.com/meta/pyrefly/releases
- jdtls 与 JDK 要求：https://github.com/redhat-developer/vscode-java/wiki/JDK-Requirements ，https://github.com/mfussenegger/nvim-jdtls ，https://marketplace.visualstudio.com/items?itemName=redhat.java
- async-lsp：https://github.com/oxalica/async-lsp
- Tauri Channel 与事件（社区文档，实施时对照 Tauri 官方文档）：https://stuffbucket.github.io/skills/catalog/tauri-events-channels-streaming/ ，https://rust-prototyper.pages.dev/architecture/ipc/
- monaco-languageclient：https://github.com/TypeFox/monaco-languageclient ，版本对齐问题示例：https://github.com/TypeFox/monaco-languageclient/issues/546
- monaco-vscode-api：https://github.com/CodinGame/monaco-vscode-api
- CodeMirror LSP 客户端公告：https://discuss.codemirror.net/t/codemirror-lsp-client/9309
- Zed 扩展开发文档：https://zed.dev/docs/extensions/developing-extensions ，Zed 扩展 API：https://docs.rs/crate/zed_extension_api/latest
- Theia 与 VS Code 扩展：https://theia-ide.org/docs/user_install_vscode_extensions/
- Mason 注册表：https://github.com/mason-org/mason-registry
- SCIP：https://sourcegraph.com/blog/announcing-scip ，https://github.com/scip-code/scip
- wasmtime Component Model 入门：https://rust-lang-nursery.github.io/rust-cookbook/wasm/component.html
- stack-graphs 实测数据点：https://github.com/daneuchar/Grafy
