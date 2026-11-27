# ADR 0036: 插件配置页面（Plugin Config Page）

- **状态**: Proposed
- **日期**: 2026-11-26
- **决策者**: user + core-engineer + bridge-engineer
- **依赖**: ADR-0009（插件 SPI 与侧载 / NPP 协议）、ADR-0010（Editor Plugin Bridge / `plugin_editor_call` IPC）

## 背景

nuomi 插件体系已支持工具、钩子、事件、编辑器扩展、SDK 贡献等扩展点，但插件无法向用户提供自定义配置界面。当插件需要用户设置（如 API endpoint、偏好选项、功能开关等）时，没有标准化的配置入口。

当前状态：
1. **PluginManifest**（`manifest.rs`）没有任何 config 相关字段——插件无法声明自己需要配置页面。
2. **NPP 协议**（`protocol.rs`）没有 config 相关方法——宿主无法从插件获取配置 schema 或读写配置值。
3. **PluginInfoDto**（`commands.rs`）没有 config 标记——前端无法知道哪些插件提供配置页面。
4. **PluginsView**（`PluginsView.tsx`）的 `PluginCard` 只有卸载按钮和编辑器贡献开关——没有"配置"入口。
5. **`plugin_editor_call`** IPC 命令已存在（`commands.rs:8988`），通过 `EditorBridgeRegistry` 转发任意 NPP 方法到插件进程——可作为 config 转发的参考模式，但 editor bridge 绑定编辑器语义，不适合直接复用。

## 决策

### 1. Manifest 新增 `[config]` 段

在 `plugin.toml` 中新增 `[config]` 段，声明插件提供配置页面：

```toml
[config]
# 插件实现 config/schema、config/get、config/set 三个 NPP 方法
# 宿主据此在 PluginCard 上显示"配置"按钮
```

`[config]` 段是一个标志段（flag section）——只需存在即表示插件提供配置能力，不需要额外字段。这与 `[editor]` 段的设计模式一致：manifest 声明能力边界，宿主只调用已声明的方法。

```rust
/// The `[config]` section: declares the plugin provides a configuration page.
/// When present, the host shows a "Configure" button on the plugin card and
/// the plugin must implement `config/schema`, `config/get`, `config/set` NPP methods.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfigSection {
    // v1: presence-only flag. Future versions may add schema hints here.
}
```

### 2. NPP 协议扩展：三个 config 方法

新增三个 NPP v1 add-only 方法（不升协议 major，与 ADR-0010 `editor/*` 扩展模式一致）：

| 方法 | 方向 | 请求参数 | 响应 | 说明 |
|---|---|---|---|---|
| `config/schema` | host→plugin | `{}` | `{ "schema": <JSON Schema> }` | 返回配置表单的 JSON Schema（Draft 07） |
| `config/get` | host→plugin | `{}` | `{ "config": <values> }` | 返回当前配置值（插件自行管理持久化） |
| `config/set` | host→plugin | `{ "config": <values> }` | `{ "ok": true }` | 接收用户提交的配置值并自行保存 |

**设计约束**：
- **宿主不介入持久化**：配置值的存储完全由插件自行管理（文件、数据库、环境变量等），宿主只做 schema 获取 + 表单渲染 + 值转发，不存储任何配置数据。这与 ADR-0010 §4 中"启停状态入 SQLite app_settings"的设计不同——插件配置不是宿主状态，而是插件自身的数据。
- **JSON Schema 作为表单契约**：插件返回的 `config/schema` 是标准 JSON Schema（Draft 07），宿主据此自动渲染表单（字段类型、标签、默认值、枚举选项、必填校验等）。插件不需要提供 UI 代码，宿主负责所有渲染。
- **安全边界**：`[config]` 段是权限边界——宿主绝不调用未声明 `[config]` 的插件的 config 方法。与 `[editor]` 段的权限模型一致（ADR-0010 §2）。

### 3. IPC 层：新增 `plugin_config_call` 命令

复用 `plugin_editor_call` 的转发模式（通过 Context 服务查找插件连接并转发 NPP 方法），但使用独立的 `ConfigBridgeRegistry` 而非 `EditorBridgeRegistry`，保持语义清晰：

```rust
/// Forwards one config RPC to a side-loaded plugin's process over NPP
/// (ADR 0036). Requires a booted kernel and a live plugin with [config] section.
pub async fn impl_plugin_config_call(
    state: &AppState,
    plugin_id: String,
    method: String,       // "config/schema" | "config/get" | "config/set"
    params: serde_json::Value,
) -> Result<serde_json::Value, IpcError> {
    let bridge = state
        .kernel
        .context()
        .service::<nuomi_core::harness::ConfigBridgeRegistry>("config_bridge")
        .await
        .ok_or_else(|| IpcError::new("kernel_not_ready", "kernel is not booted yet"))?;
    bridge
        .call(&plugin_id, &method, params)
        .await
        .map_err(|e| IpcError::new("plugin_not_loaded", e.to_string()))
}
```

`ConfigBridgeRegistry` 与 `EditorBridgeRegistry` 结构相同（持有 plugin_id → NppConnection 映射），但 qualifier 为 `"config_bridge"`。`SideloadedPlugin::init` 在检测到 manifest `[config]` 段时，将 NPP 连接注册到 `ConfigBridgeRegistry`。

**替代方案考虑**：直接复用 `plugin_editor_call` + `EditorBridgeRegistry`，传入 `config/*` 作为 method。拒绝原因：editor bridge 的语义是编辑器扩展专用，混入 config 会让权限边界模糊（manifest `[editor]` 段未声明的插件不应被 editor bridge 调用），且未来扩展各自独立演进更清晰。

### 4. PluginInfoDto 新增 `config` 标记

```rust
pub struct PluginInfoDto {
    // ... existing fields ...
    /// True when the manifest declares a [config] section (ADR 0036).
    /// Frontend uses this to show the "Configure" button on PluginCard.
    pub has_config: bool,
}
```

`plugin_info_from_manifest` 中从 `manifest.config.is_some()` 映射。

### 5. 前端：独立视图页面 + JSON Schema 表单渲染器

**视图切换**：新增 `View` 类型 `"plugin-config"`，在 `renderView` 中渲染 `<PluginConfigView pluginId={...} />`。

```typescript
// uiStore.ts
export type View = "chat" | "board" | "trace" | "git" | "sandbox" | "approvals"
  | "scheduler" | "settings" | "plugins" | "steward" | "plugin-config";
```

**状态传递**：在 `uiStore` 中新增 `pluginConfigId: string | null`，`PluginCard` 的"配置"按钮点击时设置 `pluginConfigId` 并切换 view 到 `"plugin-config"`。`PluginConfigView` 从 `uiStore` 读取 `pluginConfigId`，通过 IPC 获取 schema 和配置值。

**PluginConfigView 组件**：
- 页面头部：插件名称 + 返回按钮（回到 `"plugins"` view）
- 页面主体：根据 `config/schema` 返回的 JSON Schema 渲染表单
- 表单渲染器：支持 JSON Schema Draft 07 的常用子集——`string`、`number`、`integer`、`boolean`、`enum`（select）、`array`（简单列表）、`object`（嵌套分组）
- 提交按钮：调用 `config/set`，成功后 toast 提示
- 加载/错误状态：schema 或 config 获取失败时显示降级 UI

**JSON Schema 表单渲染器**：新建 `src/features/plugins/JsonSchemaForm.tsx`，递归渲染 JSON Schema 节点为表单控件。不引入第三方表单库（如 react-jsonschema-form），保持依赖最小化。v1 支持的 schema 子集：

| JSON Schema type | 渲染为 |
|---|---|
| `string` + `enum` | `<select>` |
| `string` | `<input type="text">` |
| `string` + `format: "password"` | `<input type="password">` |
| `number` / `integer` | `<input type="number">` |
| `boolean` | checkbox toggle |
| `object` | fieldset + 递归子字段 |
| `array` + `items.type` | 可增删的列表 |

### 6. PluginCard 新增"配置"按钮

在 `PluginCard` 组件中，当 `plugin.hasConfig === true` 时，在卸载按钮旁新增"配置"按钮：

```tsx
{plugin.hasConfig && (
  <button
    type="button"
    onClick={() => {
      useUiStore.getState().setPluginConfigId(plugin.id);
      useUiStore.getState().setView("plugin-config");
    }}
    className="..."
  >
    {t("plugins.configure")}
  </button>
)}
```

### 7. SideloadedPlugin 接入 config NPP 方法

`SideloadedPlugin::init` 中，当 `manifest.config.is_some()` 时：
1. 将 NPP 连接注册到 `ConfigBridgeRegistry`（qualifier `"config_bridge"`）
2. 在 `PluginInfoDto` 中标记 `has_config: true`

`SideloadedPlugin::shutdown` 时从 `ConfigBridgeRegistry` 注销。

### 8. ConfigBridgeRegistry

```rust
/// Type-safe service registry for plugin config RPCs (ADR 0036).
/// Same pattern as EditorBridgeRegistry but for [config] section plugins.
pub struct ConfigBridgeRegistry {
    connections: RwLock<HashMap<String, Arc<NppConnection>>>,
}
```

方法面：`register(plugin_id, conn)`、`unregister(plugin_id)`、`call(plugin_id, method, params) -> Result<Value>`。

## 实现范围

### Rust core（`crates/nuomi-core/src/`）

| 文件 | 改动 |
|---|---|
| `harness/sideload/manifest.rs` | 新增 `ConfigSection` struct + `PluginManifest.config: Option<ConfigSection>` 字段 |
| `harness/sideload/protocol.rs` | NPP 方法面注释更新：新增 `config/schema`、`config/get`、`config/set` |
| `harness/sideload/mod.rs` | `SideloadedPlugin::init` 中检测 `[config]` 段并注册到 `ConfigBridgeRegistry`；`shutdown` 时注销 |
| **新增** `harness/config_bridge.rs` | `ConfigBridgeRegistry` struct（register/unregister/call） |
| `harness/mod.rs` | 导出 `ConfigBridgeRegistry` |

### IPC 层（`src-tauri/src/`）

| 文件 | 改动 |
|---|---|
| `commands.rs` | `PluginInfoDto` 新增 `has_config: bool`；`plugin_info_from_manifest` 映射 `manifest.config.is_some()`；新增 `impl_plugin_config_call` |
| `tauri_cmds.rs` | 新增 `plugin_config_call` 壳命令 |
| `lib.rs` | 注册 `plugin_config_call` |

### 前端（`src/`）

| 文件 | 改动 |
|---|---|
| `lib/store/uiStore.ts` | `View` 类型新增 `"plugin-config"`；新增 `pluginConfigId` 状态 + setter |
| `lib/ipc/bindings.gen.ts` | 重新生成（`PluginInfoDto.hasConfig` + `pluginConfigCall`） |
| `lib/ipc/client.ts` | 新增 `pluginConfigCall` wrapper |
| `lib/ipc/test-double-commands.ts` | 新增 `pluginConfigCall` stub |
| `features/plugins/PluginsView.tsx` | `PluginCard` 新增"配置"按钮（`plugin.hasConfig` 条件渲染） |
| **新增** `features/plugins/PluginConfigView.tsx` | 配置页面组件（schema 获取 + 表单渲染 + 提交） |
| **新增** `features/plugins/JsonSchemaForm.tsx` | JSON Schema → 表单递归渲染器 |
| `features/shell/Shell.tsx` | `renderView` 新增 `"plugin-config"` case |

### Kernel 启动序列

`ConfigBridgeRegistry` 在 `Kernel::new` 时创建并注册到 Context（与 `EditorBridgeRegistry` 同时机），侧载插件 `init` 时按需注册连接。

## 不做

- 不引入第三方 JSON Schema 表单库（如 `@rjsf/core`）——v1 手写渲染器覆盖常用子集，保持依赖最小化
- 不由宿主持久化插件配置——插件自行管理存储（文件/DB/env），宿主只做 schema 获取 + 表单渲染 + 值转发
- 不支持插件提供自定义 React 组件作为配置 UI——v1 仅支持 JSON Schema 驱动的宿主渲染表单；自定义 UI 是未来 overlay 机制的扩展方向
- 不在本 ADR 中设计配置值的加密或敏感信息保护——插件自行负责其配置数据的安全
- 不改变 NPP 协议版本——`config/*` 是 add-only 新方法，不破坏 v1 兼容
- 不为内置插件（BuiltinSdkPlugin 等）提供配置页面——v1 仅限侧载 NPP 插件

## 测试策略

- `harness/sideload/manifest.rs` 测试：`[config]` 段解析、存在/缺失语义
- `harness/config_bridge.rs` 测试：register/unregister/call 语义、plugin_not_found 错误
- `harness/sideload/mod.rs` 测试：`[config]` 段存在时注册到 ConfigBridgeRegistry、shutdown 注销
- IPC `plugin_config_call` 测试：kernel_not_ready / plugin_not_loaded / 正常转发
- 前端 `JsonSchemaForm` 测试：各 schema type 渲染、提交值组装、校验
- 前端 `PluginConfigView` 测试：schema 获取 + config 获取 + 提交流程、错误降级
- 前端 `PluginCard` 测试：`hasConfig` 条件渲染"配置"按钮

## 影响

- **正面**：
  - 插件有了标准化的配置入口，不再需要各自发明配置 UI 方案
  - JSON Schema 作为契约，宿主自动渲染表单，插件开发者只需提供 schema + get/set 实现
  - 与现有 NPP 扩展模式（`editor/*`、`sdk/*`）一致，架构统一
  - 前端独立视图页面，配置体验完整（不是弹窗或嵌入卡片）

- **负面**：
  - 新增 `ConfigBridgeRegistry` 和 `config_bridge.rs`，增加少量核心代码
  - JSON Schema 表单渲染器需要手写，覆盖常用子集需要测试保障
  - 配置页面作为独立 view，用户离开 PluginsView 后需要"返回"操作

- **风险**：
  - 插件 `config/get` 或 `config/set` RPC 延迟或超时——设置合理超时（与 `hook/handle` 5s 同量级）并在前端显示加载状态
  - JSON Schema 复杂度超出 v1 渲染器支持范围——前端对不支持的 schema 节点显示"不支持的字段类型"降级提示
  - 插件配置值体积过大——v1 不限制，但 JSON Schema 表单天然适合小规模配置；大体积数据应通过插件自身的工具/命令操作

## 关联

- ADR-0009（插件 SPI 与侧载 / NPP 协议 / manifest 格式）
- ADR-0010（Editor Plugin Bridge / `plugin_editor_call` IPC / `EditorBridgeRegistry`）
- ADR-0001（Rust 插件内核 / Context 服务注册）
