# ADR 0035: SDK & 运行环境插件化（Cordis 理念对齐）

- **状态**: Proposed
- **日期**: 2026-11-25
- **决策者**: user + core-engineer
- **依赖**: ADR-0001（Rust 插件内核）、ADR-0009（插件 SPI 与侧载）、ADR-0028（LSP 自动检测）

## 背景

nuomi 以 Cordis 为核心构建（ADR-0001），核心理念是"一切组件皆插件"。当前插件内核已支持 6 类扩展点（工具、钩子、事件、编辑器扩展、权限声明、overlay），内置 9 个 Plugin trait 实现 + NPP 第三方侧载 + WASM 编辑器插件，体系成熟。

但 SDK & 运行环境配置完全游离于插件体系之外：

1. **前端硬编码**：`src/features/shell/run/sdkConfigs.ts` 以 TypeScript 常量写死 9 种语言运行命令 + 7 种构建类型；`SdkSection.tsx` 的 `LANGUAGE_LABELS`/`BUILD_LABELS` 也是固定常量。新增语言需改前端代码并重新编译。
2. **后端硬编码**：`crates/nuomi-core/src/lsp/detector.rs` 的 `detect_config` 是 match 分发，11 种语言的检测逻辑各自硬编码在 `detect_*` 函数中；`lsp-registry.toml` 编译时 `include_str!` 嵌入。
3. **SDK ↔ LSP 零联动**：SDK 配置（9 语言）与 LSP 配置（11 语言）各自独立维护语言列表，不完全重叠，新增语言需两处同步。
4. **第三方无法贡献**：社区无法在不重编 nuomi 的情况下为新语言提供 SDK 运行配置 + LSP 检测策略 + LSP 安装源。

这违背了 Cordis "一切组件皆插件" 的核心理念。SDK & 运行环境应作为插件贡献类型接入插件内核，而非硬编码在核心中。

## 决策

### 1. 新增 `[[sdk]]` manifest 贡献段

在 `plugin.toml` 中新增 `[[sdk]]` 段，声明语言运行环境与 LSP 配置：

```toml
[[sdk]]
language = "python"
label = "Python"
file_extensions = [".py"]

[sdk.runtime]
command = "python"
args = ""
enabled = true

[sdk.build]
command = "pip"
args = "install"

[sdk.lsp]
server_command = "basedpyright-langserver"
args = ["--stdio"]
install_source = "github-release"
install_repo = "detachhead/basedpyright"
asset_glob = "basedpyright-{version}-{platform}.zip"
```

一个 `[[sdk]]` 条目可同时贡献：
- **运行配置**（`[sdk.runtime]`）：运行命令、参数、工作目录、环境变量
- **构建配置**（`[sdk.build]`）：构建命令、参数
- **LSP 配置**（`[sdk.lsp]`）：LSP 服务器命令、参数、安装源声明
- **LSP 检测策略**（`[sdk.lsp.detection]`）：候选命令优先级、SDK inference 规则

第三方插件可只贡献部分子段（如仅 `[sdk.runtime]` 不贡献 LSP），内核按已有段组装完整配置。

### 2. 新增 `SdkRegistry` Context 服务

类似 `ToolRegistry`/`HookRegistry`，`SdkRegistry` 作为类型化服务注册到 Context：

```rust
pub struct SdkRegistry {
    entries: RwLock<HashMap<String, SdkEntry>>,
}

pub struct SdkEntry {
    language: String,
    label: String,
    file_extensions: Vec<String>,
    runtime: Option<RuntimeConfig>,
    build: Option<BuildConfig>,
    lsp: Option<LspContribution>,
    source: SdkSource, // Builtin | Sideloaded(plugin_id)
}
```

插件在 `init(ctx)` 时通过 `ctx.register_service::<SdkRegistry>("", Arc::new(...))` 注册，或通过新增的 `ctx.sdk_registry()` 便捷方法向 registry 贡献条目。

### 3. 内置语言变为内置插件

现有 9 种语言 + 7 种构建类型的默认配置从 `sdkConfigs.ts` 前端常量迁移为内置 `BuiltinSdkPlugin`（编译进二进制的 `Plugin` trait 实现），在 `init` 时向 `SdkRegistry` 贡献所有内置条目。

这与 ADR-0001 的设计一致——LoopEngine、SystemPrompt、Memory、MCP、Hook 都是内置 Plugin trait 实现，SDK 配置应同样如此。

**迁移路径**：
- `sdkConfigs.ts` 的 `DEFAULT_LANGUAGE_CONFIGS`/`DEFAULT_BUILD_CONFIGS` → `BuiltinSdkPlugin::init` 中的 Rust 结构体
- `detector.rs` 的 `detect_*` 函数 → `BuiltinSdkPlugin` 贡献的 `LanguageDetector` 策略
- `lsp-registry.toml` → `BuiltinSdkPlugin` 贡献的 LSP 默认配置（保留 TOML 作为数据源，但解析时机从编译时改为运行时插件 init）

### 4. `detector.rs` 改为可注册策略

将 `detect_config` 的 match 分发改为遍历已注册的 `LanguageDetector` 策略：

```rust
pub trait LanguageDetector: Send + Sync {
    fn language(&self) -> &str;
    fn detect(&self) -> Option<LspServerConfig>;
}
```

`SdkRegistry` 持有 `Vec<Arc<dyn LanguageDetector>>`，`detect_config(language)` 改为从 registry 查找对应语言的 detector 并调用。内置 detector 由 `BuiltinSdkPlugin` 注册，第三方 detector 由 NPP 插件通过 `[[sdk.lsp.detection]]` 声明。

### 5. SDK ↔ LSP 联动自然达成

同一 `[[sdk]]` 条目同时贡献运行配置 + LSP 配置 + 检测策略，语言列表不再两处维护。`SdkRegistry` 作为唯一事实源，前端通过 IPC 从 registry 动态获取已注册的完整 SDK 配置列表（含运行、构建、LSP 三维度）。

### 6. NPP 协议扩展

第三方 SDK 插件通过 NPP 进程外接入。新增 NPP 方法：

| 方法 | 方向 | 说明 |
|---|---|---|
| `sdk/list` | host→plugin | 查询插件贡献的 SDK 条目列表（**v1.1**：动态条目需要先定 schema；v1 以 manifest `[[sdk]]` 静态贡献为准） |
| `sdk/detect` | host→plugin | 请求插件执行 LSP 检测（对应 `LanguageDetector::detect`） |

`plugin.toml` 的 `[[sdk]]` 段在 manifest 解析时被提取，`SideloadedPlugin::init` 中将 SDK 贡献注册到 `SdkRegistry`。检测策略通过 `sdk/detect` RPC 调用委托给插件进程。

### 7. 前端改造

| 现状 | 改造为 |
|---|---|
| `sdkConfigs.ts` 硬编码 `DEFAULT_LANGUAGE_CONFIGS` | 删除常量，改为从 IPC `sdk_list_configs` 动态获取 |
| `SdkSection.tsx` 固定 `LANGUAGE_LABELS`/`BUILD_LABELS` | 从 IPC 返回的 `SdkEntry[]` 动态渲染 |
| `useSdkConfigs` 从 `app_settings` KV 读写 | 仍从 `app_settings` 读用户覆盖层，但默认值从 `SdkRegistry` 获取 |
| LSP `LspSection.tsx` 独立语言列表 | 从同一 `SdkEntry[]` 获取，SDK 与 LSP 共享语言列表 |

### 8. 配置解析优先级（四层不变，来源变化）

ADR-0028 的四层 `effective_config` 优先级保持不变，但每层的来源改为从 `SdkRegistry` 获取：

```
effective_config(language):
  1. user_configs.get(language)        → 用户手动配置（app_settings KV，最高优先级）
  2. autodetected_configs.get(language) → 已持久化的自动检测结果
  3. registry.detect(language)          → SdkRegistry 中已注册的 LanguageDetector 实时探测
  4. registry.default_config(language)  → SdkRegistry 中已注册的默认配置（最低优先级）
```

第 3、4 层从硬编码改为从 registry 动态获取，用户配置（第 1 层）和自动检测持久化（第 2 层）的存储机制不变。

## 实现范围

### Rust core（`crates/nuomi-core/src/`）

| 文件 | 改动 |
|---|---|
| `harness/context.rs` | 新增 `sdk_registry()` 便捷方法（可选，也可直接用 `register_service`） |
| `harness/sideload/manifest.rs` | 新增 `[[sdk]]` 段解析：`SdkContribution`、`RuntimeContribution`、`BuildContribution`、`LspContribution` |
| `harness/sideload/mod.rs` | `SideloadedPlugin::init` 中注册 SDK 贡献到 `SdkRegistry` |
| `harness/sideload/protocol.rs` | 新增 `sdk/list`、`sdk/detect` NPP 方法 |
| **新增** `sdk/registry.rs` | `SdkRegistry`、`SdkEntry`、`LanguageDetector` trait |
| **新增** `sdk/mod.rs` | 模块入口 |
| **新增** `plugins/sdk_builtin.rs` | `BuiltinSdkPlugin`：init 时向 registry 贡献 9 语言 + 7 构建类型 + 11 LSP 检测策略 |
| `lsp/detector.rs` | `detect_config` 改为从 `SdkRegistry` 查找 detector；保留各 `detect_*` 函数作为 `LanguageDetector` 实现 |
| `lsp/manager.rs` | `effective_config` 第 3、4 层改为从 `SdkRegistry` 获取 |
| `lsp/registry.rs` | 支持运行时追加 registry 条目（保留编译时 TOML 作为 `BuiltinSdkPlugin` 的数据源） |

### IPC 层（`src-tauri/src/`）

| 文件 | 改动 |
|---|---|
| `commands.rs` | 新增 `sdk_list_configs` IPC 命令（从 `SdkRegistry` 返回 `SdkEntry[]`） |
| `lsp_commands.rs` | `lsp_get_configs` 改为从 `SdkRegistry` 获取默认值层 |

### 前端（`src/`）

| 文件 | 改动 |
|---|---|
| `features/shell/run/sdkConfigs.ts` | 删除 `DEFAULT_LANGUAGE_CONFIGS`/`DEFAULT_BUILD_CONFIGS`，改为从 IPC 获取 |
| `features/shell/run/useSdkConfigs.ts` | 默认值从 IPC `sdk_list_configs` 获取，用户覆盖仍从 `app_settings` |
| `features/settings/SdkSection.tsx` | 语言/构建列表从 IPC 动态渲染 |
| `features/settings/LspSection.tsx` | 语言列表从同一 `SdkEntry[]` 获取 |

### Kernel 启动序列

`NuomiKernel::boot` 注册顺序更新（ADR-0009 §6 基础上追加）：

```
Kernel::new
  → 注册内置插件：ToolsPlugin → HooksPlugin → SystemPromptPlugin → MemoryPlugin
  → 注册 SdkBuiltinPlugin（新增）
  → 注册侧载插件
  → kernel.boot()
```

`SdkBuiltinPlugin` 在 `init` 时向 `SdkRegistry` 贡献所有内置条目，侧载插件在 `init` 时追加第三方条目。

## 不做

- 不改变 `app_settings` KV 存储机制（用户配置层不变）
- 不改变 ADR-0028 四层优先级（只改来源，不改层级）
- 不改变 NPP 协议版本（`[[sdk]]` 是 manifest 扩展，NPP 方法 `sdk/detect` 是 add-only 新方法，不破坏 v1 兼容）
- v1 不实现 `sdk/list`（动态条目）：manifest `[[sdk]]` 已覆盖静态贡献，动态列表需要先定义稳定 schema 与去重语义，列入 v1.1
- 不在本 ADR 中设计 SDK 插件市场（Plugin-market 是独立议题）
- 不在本 ADR 中设计 SDK 插件权限强制执行（v1 声明 + 展示，与 ADR-0009 §5 一致）

## 测试策略

- `sdk/registry.rs` 单元测试：注册/查询/覆盖语义、`LanguageDetector` 策略遍历
- `plugins/sdk_builtin.rs` 测试：内置插件 init 后 registry 包含 9 语言 + 7 构建类型 + 11 LSP 检测策略
- `lsp/detector.rs` 测试：改为从 registry 获取 detector 后，各语言检测行为不变（回归保护）
- `harness/sideload/manifest.rs` 测试：`[[sdk]]` 段解析、部分子段、未知键前向兼容
- 集成测试：`SdkBuiltinPlugin` + 侧载 SDK 插件共存时 registry 合并语义
- 前端测试：`SdkSection` 从 IPC 动态渲染、`useSdkConfigs` 默认值从 IPC 获取

## 影响

- **正面**：
  - SDK & 运行环境符合 Cordis "一切组件皆插件" 理念
  - 第三方可为新语言贡献 SDK 配置 + LSP 检测 + LSP 安装源（零编译接入）
  - SDK ↔ LSP 语言列表统一为 `SdkRegistry` 单一事实源，消除两处维护
  - 新增内置语言只需在 `BuiltinSdkPlugin` 加条目，不需改前端代码
  - `detector.rs` 从硬编码 match 变为可扩展策略遍历，架构更灵活

- **负面**：
  - `BuiltinSdkPlugin` 引入新的内置插件，boot 序列多一步 init
  - 前端从静态常量改为 IPC 动态获取，首次加载多一次 IPC 往返
  - `detector.rs` 改造涉及 11 语言检测逻辑迁移，回归风险需测试覆盖

- **风险**：
  - 侧载 SDK 插件贡献的语言与内置语言冲突时需明确覆盖语义（建议：内置优先，侧载补充不覆盖；用户配置层始终最高优先级）
  - NPP `sdk/detect` RPC 延迟（进程往返毫秒级，与现有 `hook/handle` 5s 超时同量级）

## 关联

- ADR-0001（Plugin trait / ServiceMap / Cordis 理念）
- ADR-0009（插件 SPI 与侧载 / NPP 协议 / manifest 格式）
- ADR-0028（LSP 自动检测四层优先级 / detector.rs / app_settings 持久化）
- ADR-0027（LSP 代码智能提示 / lsp-registry.toml）
