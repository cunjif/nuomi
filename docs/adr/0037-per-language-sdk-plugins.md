# ADR 0037: 每语言独立 SDK 插件（VS Code 语言扩展模式）

- **状态**: Accepted（2026-11-28 用户确认；实现细化见文末「实现细化」节）
- **日期**: 2026-11-28
- **决策者**: user + core-engineer
- **依赖**: ADR-0035（SDK 插件化）、ADR-0036（插件配置页）、ADR-0028（LSP 四层优先级）、ADR-0009（插件 SPI 与侧载）

## 背景

ADR-0035/0036 已落地（503cbbd）：`BuiltinSdkPlugin` + `SdkRegistry` + NPP `[[sdk]]` 段 + `ConfigBridgeRegistry` + 前端 `PluginConfigView`/`JsonSchemaForm`。但"SDK & 运行环境插件化"没有完全成功，残留三个断点：

1. **单一 `sdk-builtin` 插件一锅端**：12 语言条目 + 7 build types + 11 detectors 挤在一个编译进二进制的插件里，粒度是"全家桶"而非"每语言"。
2. **插件页不可见、不可配置**：ADR-0036 v1 明确"不为内置插件提供配置页面"——`sdk-builtin` 不在插件列表中；SDK/LSP 配置 UI 仍留在 Settings 的 `SdkSection`/`LspSection`，与插件页是两套入口，"一切组件皆插件"只在后端 registry 层成立。
3. **前端标签仍硬编码**：`SdkSection.tsx` 的 `LANGUAGE_LABELS`/`BUILD_LABELS` 是固定常量；`useSdkConfigs.ts` 仍保留 `DEFAULT_LANGUAGE_CONFIGS`/`DEFAULT_BUILD_CONFIGS` fallback。

VS Code 的先例支持更细的粒度：语言支持是**每语言一个扩展**（PHP、Python、C/C++ Language Features 各自独立），用户在扩展页统一管理每个语言的支持包——可见、可禁用、可配置。nuomi 作为插件化 Agent Harness，语言 SDK & 运行环境 + LSP 应采用同样的模式。

## 决策

### 1. 每语言一个内置插件（参数化实例，数据驱动）

`BuiltinSdkPlugin` 拆分为参数化的 `BuiltinLanguagePlugin { entry: SdkEntry }`——**一个结构体，N 个实例**（每语言一个，插件 id `sdk.lang.python` / `sdk.lang.rust` / …），不是 9 份代码。现有 `builtin_entries()` 返回的每条 `SdkEntry` 直接实例化为一个插件，各自在 `init` 时向 `SdkRegistry` 贡献自己的 entry + detector。

### 2. 构建环境独立成插件

7 个 build type 独立为 `BuiltinBuildTypesPlugin`（id `sdk.builds`）。理由：项目级构建按 manifest 文件选择（`Cargo.toml`→cargo、`package.json`→node），与语言不是一一对应（node 同时服务 JS/TS），硬塞进语言插件会产生归属争议。

### 3. 内置插件走 in-process `ConfigRpc` 接入配置页（不改前端 IPC）

**关键发现**：`ConfigBridgeRegistry` 的连接槽已是 transport-agnostic 的 `Arc<dyn ConfigRpc>` trait（`config_bridge.rs:27`）。内置语言插件直接实现 `ConfigRpc`，`rpc_request` 在内存内分发给自家实现，注册进同一个 `ConfigBridgeRegistry`（plugin_id = `sdk.lang.<language>`）。由此：

- `pluginConfigCall` IPC、`PluginConfigView`、`JsonSchemaForm` **零改动**——前端不知道也不需要知道对面是 NPP 进程还是内存对象。
- 三个方法的行为约定与 NPP 插件一致：

| 方法 | 内置语言插件的行为 |
|---|---|
| `config/schema` | 返回通用模板 schema（一份 JSON Schema 常量，覆盖 `RuntimeConfig`/`BuildConfig`/`LspContribution` 全部字段；所有语言插件共用同一份引用） |
| `config/get` | 返回该语言四层合并后的 effective config（ADR-0028：user 覆盖 > autodetected > detector 实测 > registry 默认） |
| `config/set` | 将该语言字段写入 user 覆盖层（`app_settings` 现有 `SDK_CONFIGS_KEY`，按语言键 merge，复用 `updateLanguage` 同款语义） |

**持久化不发明新存储**：语言插件的配置值就是 ADR-0028 的 user 层，配置页本质是 `SdkSection` 编辑能力的搬家，四层优先级一行不改。第三方 NPP 插件"自管存储"的契约不变。

**权限边界适配**：NPP 侧的边界是"manifest 未声明 `[config]` 的插件绝不被调用"。内置插件无 manifest——它们是自己编译进二进制的可信代码，构造时即视为声明 config 能力；且 `InProcessConfigRpc` 只实现三个 config 方法，攻击面天然受限。`ConfigBridgeRegistry` 的 `ALLOWED_METHODS` 白名单不变。

### 4. 插件列表暴露语言插件（数据源 = SdkRegistry，零新 kernel API）

`impl_plugin_list` 的返回结构新增"语言运行环境"与"构建环境"两个分区，数据**直接从 `SdkRegistry` 派生**：每条 `source: Builtin` 的 `SdkEntry` = 一行语言插件（id/label/enabled 字段齐全），每条 builtin `BuildType` = 一行构建插件。不需要 kernel 暴露新的"内置插件清单"接口。

`PluginInfoDto` 调整：

```rust
pub struct PluginInfoDto {
    // ... existing fields ...
    pub builtin: bool,        // true = 内置（来自 registry 派生），false = 侧载
    pub has_config: bool,     // 语义扩展：builtin 插件恒为 true
    pub enabled: Option<bool>, // 语言/构建插件：RuntimeConfig.enabled / BuildType.enabled；侧载插件 None
}
```

前端 `PluginsView` 新增分区（列表行布局），每行最右侧提供"配置"按钮（复用 ADR-0036 §6 的 `hasConfig` 条件渲染与 `plugin-config` view 跳转）。

### 5. 启停语义 = 现有 `enabled` 字段，无新机制

禁用语言插件 = 该语言 `RuntimeConfig.enabled = false`（现有字段、现有存储），效果与今天 `SdkSection` 的开关一致：detector 不参与、LSP 不装不启、运行/构建入口消失。`requires_runtime` 软依赖（如 basedpyright 需要 node 运行时）在配置页展示提示文案，v1 不强制阻断。

### 6. `SdkSection` 退役，`LspSection` 保留

- `SdkSection` 的编辑能力整体迁至插件配置页后**退役**；`LANGUAGE_LABELS`/`BUILD_LABELS`/`DEFAULT_*` fallback 常量随之删除（registry 是唯一默认值来源）。
- `LspSection` **保留**：LSP 一键安装、安装进度、状态徽标是运维动作而非配置数据，v1 不迁移；后续迭代可并入语言插件配置页。

## 实现范围

### Rust core（`crates/nuomi-core/src/`）

| 文件 | 改动 |
|---|---|
| **重写** `plugins/sdk_builtin.rs` | `BuiltinSdkPlugin` → `BuiltinLanguagePlugin`（参数化，实现 `Plugin` + `ConfigRpc`）+ `BuiltinBuildTypesPlugin`；config schema 模板常量；config/get 四层合并、config/set 写 user 覆盖 |
| `facade.rs` | boot 序列：`SdkRegistry` 填充后按 entries 实例化 N 个 `BuiltinLanguagePlugin` + 1 个 `BuiltinBuildTypesPlugin` 并 `kernel.register`；全部 `InProcessConfigRpc` 注册进 `ConfigBridgeRegistry` |
| `sdk/registry.rs` | 基本不变（entry/build/detector 语义不动）；如需按 plugin_id 查 entry 可加查询方法 |
| `harness/config_bridge.rs` | 不变（`ConfigRpc` 已是 trait；仅文档注释补一句内置插件接入方式） |

### IPC 层（`src-tauri/src/`）

| 文件 | 改动 |
|---|---|
| `commands.rs` | `PluginInfoDto` 新增 `builtin`/`enabled` 字段；`impl_plugin_list` 合并 registry 派生的语言/构建分区 |
| `lsp_commands.rs` | 不变（`sdk_list_configs`/`sdk_list_builds` 继续服务 settings/其他消费端） |

### 前端（`src/`）

| 文件 | 改动 |
|---|---|
| `features/plugins/PluginsView.tsx` | 新增"语言运行环境"/"构建环境"分区（列表行 + 最右侧"配置"按钮）；`PluginInfoDto` 新字段消费 |
| `features/plugins/PluginConfigView.tsx` | 不改（机制通用）；可选：builtin 插件显示"内置"徽标 |
| **删除** `features/settings/SdkSection.tsx` | 编辑能力迁出后退役；Settings 页移除挂载点 |
| `features/shell/run/useSdkConfigs.ts` | 删除 `DEFAULT_LANGUAGE_CONFIGS`/`DEFAULT_BUILD_CONFIGS` fallback（registry 即唯一默认值源）；语言配置编辑逻辑收敛给 config 页复用 |
| `features/settings/LspSection.tsx` | 保留不动 |
| i18n | 新增分区标题/配置页词条（双语） |

### Kernel 启动序列

```
Kernel::new
  → 原有内置插件注册（Tools/Hooks/SystemPrompt/Memory/Sandbox）
  → SdkRegistry 填充（entries + builds + detectors，数据源不变）
  → N × BuiltinLanguagePlugin::new(entry) + BuiltinBuildTypesPlugin 注册   ← 新增
  → 各插件 init：贡献 registry（幂等）+ 注册 InProcessConfigRpc           ← 新增
  → 侧载插件（不变）
```

## 不做

- **不把语言插件做成 NPP 进程插件**：语言 SDK 配置是声明式数据（命令/参数/检测规则/安装源），无进程逻辑；进程外化是 9 个常驻进程的纯开销。
- **不改 ADR-0028 四层优先级**：config 页读写 user 层，检测与默认层来源不动。
- **不改 NPP 协议**：`config/*` 三个方法不变；`[[sdk]]` 段语义不变（第三方语言插件继续走 manifest 静态贡献）。
- **不做第三方语言插件与内置语言的冲突覆盖策略变更**：沿用 ADR-0035 的"内置优先，侧载补充"。
- **v1 不做 `requires_runtime` 强制依赖检查**：仅提示。
- **不迁移 `LspSection` 的安装按钮**：运维动作，后续迭代。
- **不做插件市场 / 在线安装**。

## 测试策略

- `plugins/sdk_builtin.rs` 单测：参数化实例注册后 registry 的 entry/build/detector 总数与拆分前一致（回归基线）；每个实例 id 规范（`sdk.lang.*`）。
- InProcessConfigRpc 测试：`config/schema` 返回模板且字段覆盖完整；`config/get` 四层合并正确（造 user 覆盖 + autodetect 持久化后验证合并序）；`config/set` 只写本语言段、不触碰其他语言键。
- `ConfigBridgeRegistry` 测试：in-process 注册的插件与 NPP 插件共存时 `call` 分发正确。
- `commands.rs` 测试：`impl_plugin_list` 的 builtin + sideloaded 合并段、`builtin`/`enabled`/`has_config` 字段映射。
- 前端测试：`PluginsView` 分区渲染 + 配置按钮跳转携带 `sdk.lang.*` id；`PluginConfigView` 对 builtin id 的三段式流程（schema/get/set）复用既有用例扩展。
- 回归：detector 各语言检测行为不变；LSP `effective_config` 不变；`useSdkConfigs` 删 fallback 后以 registry 为源的渲染不变。

## 影响

- **正面**：
  - 插件页成为语言支持的统一管理入口（VS Code 模式）：每语言可见、可禁用、可配置
  - 内置与第三方语言插件同构同 UI——第三方 `[[sdk]]` 插件免费获得同一配置页机制
  - 前端硬编码标签/fallback 全部清除，registry 成为唯一事实源
  - `pluginConfigCall`/`PluginConfigView`/`JsonSchemaForm` 零改动复用
- **负面**：
  - 插件页信息密度增加（+12 语言行 +7 构建行），分区布局需克制
  - boot 序列多 N 次插件 init（内存内注册，开销可忽略）
- **风险**：
  - `config/set` 多语言写同一 `SDK_CONFIGS_KEY` 的 read-modify-write——用户操作天然串行（单用户桌面），且按语言键 merge，v1 可接受；后续如需可改为按语言分键
  - `SdkSection` 退役改变现有用户习惯——Settings 可留一版跳转提示过渡

## 关联

- ADR-0035（SDK & 运行环境插件化——本 ADR 修订其"单一 BuiltinSdkPlugin"粒度）
- ADR-0036（插件配置页——本 ADR 解除其"内置插件无配置页"限制）
- ADR-0028（LSP 四层优先级——持久化语义不变）
- ADR-0009（插件 SPI / NPP / 内置插件生命周期）

## 实现细化（实施时确定，2026-11-28）

实施过程中有三处与上文有出入的最终落法：

1. **插件列表不扩 `PluginInfoDto`**（§4 的替代）：`SdkEntryDto` 已带 `source`/`runtime` 字段，前端直接从 `sdk_list_configs`/`sdk_list_builds` 派生语言/构建分区（enabled 从 useSdkConfigs 合并结果取），`plugin_list`（纯磁盘扫描）与 bindings 零改动。配置页标题用 `sdk-entries` 缓存把 `sdk.lang.*` 解析成 label。
2. **config 页 v1 只覆盖 runtime/build 字段**（§3 的收窄；**2026-11-29 修订**）：v1 曾把 LSP 留在 Settings 的 LspSection，表单直写 KV 会与 LspManager 内存态不同步。后续按用户要求完成原提案的"LSP 合并进语言插件"：**Settings 的 LSP tab 退役**，每语言配置页内嵌 LSP 服务器面板（服务器命令/参数编辑、启停、安装/重装/探测、索引、日志尾），全部经既有 `lsp_*` IPC 走 LspManager（内存 + 持久化单一事实源，不再有直写 KV 的问题）；LSP-only 语言（html/css/json）也获得配置页（空表单 + LSP 面板），`configurable() = runtime.is_some() || lsp.is_some()`。原先只留在 Settings 的全局片段：编辑器 LSP 插件只读列表移入 Plugins 页，安装/状态/日志随每语言面板。
3. **`DEFAULT_LANGUAGE_CONFIGS`/`DEFAULT_BUILD_CONFIGS` 保留**（§6 的修正）：test-double/headless 下 `sdk_list_configs` 返回空列表，`parseSdkConfigs` 需要兜底（ADR-0035 首次接入时验证过的教训）；退役的只有 SdkSection 的 UI 常量（`LANGUAGE_LABELS`/`BUILD_LABELS`）与整个组件。

另：NPP 插件懒激活与空闲卸载为独立后续（ADR 编号顺延），不阻塞本批。

4. **定稿：每语言一个插件，构建类型随语言插件（2026-11-28 用户澄清）**：中途曾尝试合并为单一 `sdk.environments` 插件，用户澄清"是每种语言一个单独的插件"——**每语言一个插件（`sdk.lang.<language>`）是最终形态**，而"语言运行环境和构建环境集成到单个插件"的正确含义是：一门语言的运行环境与**它拥有的项目构建类型**并入同一个语言插件（及其配置页），而不是所有语言合成一个插件。7 个构建类型按工具链归属到语言插件：node→javascript、cargo→rust、go→go、maven/gradle→java、make→c、cmake→cpp（每个 build type 恰好一个 owner）；registry 仍以 build id 暴露，贡献者与配置者变为语言插件。配置页 schema = 该语言 runtime 字段 + `builds` 分组（仅含其拥有的构建类型，不泄漏其他语言的）。§2「构建独立成插件」由此废弃；§1 的每语言粒度不变。

5. **编辑器接入联动（2026-11-30）**：语言/LSP 的编辑器侧接入改为运行时 SdkRegistry 驱动（动态扩展名映射、provider 懒接线、状态与默认配置回退），详见 ADR-0040。
