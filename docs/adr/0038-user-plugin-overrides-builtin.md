# ADR 0038: 用户插件覆盖预置插件（SDK 层优先级反转）

- **状态**: Accepted（2026-11-28 用户确认"继续"）
- **日期**: 2026-11-28
- **决策者**: user + core-engineer
- **依赖**: ADR-0035（SDK 插件化）、ADR-0037（每语言独立插件）、ADR-0009（插件 SPI 与侧载）

## 背景

ADR-0035 为 SDK 贡献定的是 **"内置优先，侧载补充不覆盖"**：`SdkRegistry::register_entry`/`register_build` 发现同名语言/构建来自侧载插件时显式忽略并记 warn（`sdk/registry.rs:219-256`）；检测器按注册序首个命中（内置先注册，内置胜）；`lsp/manager.rs:636` 注释同样引用这条语义。

用户要求：**用户开发的插件能够覆盖预置插件**——安装一个语言插件应能替换或微调该语言的预置运行时、构建与 LSP 检测策略，而不是被静默忽略。侧载插件在 boot 序列中于内置插件之后 init（facade.rs），"后注册者胜"有天然时序基础。

## 决策

### 1. `SdkRegistry` 覆盖语义：字段级合并，侧载胜

同语言再注册时做**字段级合并覆盖**（延伸 ADR-0035 的"部分子段贡献"语义）：

- sideload 条目提供的字段（`Some(...)` 或非空 label/file_extensions）替换内置对应字段；
- 缺省字段（`None` / 空值）保留内置值——增量微调（只换 LSP server、只改运行命令）不丢其余内置配置；
- 合并后条目的 `source = Sideloaded(plugin_id)`（后续消费端与 UI 以此识别覆盖者）；
- 日志 INFO 记录被覆盖的语言与来源插件。

### 2. 构建类型：同 id 覆盖

`register_build` 同 id 时以侧载条目替换内置（字段为整体对象，规则同 1 的"提供即替换"）。

### 3. 检测策略：同语言后注册者胜

`detectors` 从 `Vec` 改为 `HashMap<language, Arc<dyn LanguageDetector>>`，同语言注册即替换——用户插件的 `[[sdk.lsp.detection]]`（宿主侧 CandidateDetector）或 `sdk/detect`（NPP 委托）覆盖内置 detector。`detect()` 改为查表。

### 4. 配置页与实际生效一致

`BuiltinLanguagePlugin` 的 `config/get` 默认值改为读取 **registry 当前生效条目**（而非构造时自持的 entry）——被覆盖后，内置插件的配置页展示与真实生效配置一致；user KV 覆盖层仍在最上层（ADR-0028 四层优先级不变）。为此插件构造时持有 `Arc<SdkRegistry>`（facade 传入 boot 时创建的同一实例）。

### 5. UI 反映覆盖关系

- 语言行数据源从"仅 `source === "builtin"`"改为 **registry 中所有带 runtime 的条目**；
- 行徽章显示来源：内置 / 插件 `<plugin_id>`（覆盖行显示"被 … 覆盖"语义）；
- 仅内置来源的行保留"配置"按钮（跳 `sdk.lang.<language>` 配置页）；侧载来源的行不显示按钮——其配置入口是该插件卡片上的 `[config]` 配置页。
- 卸载覆盖插件并重启后，registry 回落内置条目，行恢复内置形态。

## 不做

- **不做 tools/hooks 的覆盖**：工具名天然带插件前缀（`<plugin_id>.<tool>`），同名冲突在设计上不存在；`ToolRegistry` 对重名直接拒绝；hooks 是叠加语义（全部执行）；system prompt 已有用户层与 Evolution 版本化。覆盖需求集中在 SDK 语言层。
- **不做显式清空内置字段**：manifest 无法表达 null-means-clear（absent 与 null 不可区分），v1 限制：只能替换或保留，不能"抹掉某字段"。
- **不做"禁用内置插件"**：覆盖 ≠ 禁用；禁用内置语言插件是独立议题（要定义运行入口消失/检测退出的语义）。
- **不改 user KV 四层优先级**：user 层始终最高。
- **不改 NPP 协议**：侧载贡献通路不变，只改 Registry 的合并方向。

## 实现范围

### Rust core（`crates/nuomi-core/src/`）

| 文件 | 改动 |
|---|---|
| `sdk/registry.rs` | `register_entry`/`register_build` 改为字段级合并覆盖（侧载胜）；`detectors` → `HashMap<String, Arc<dyn LanguageDetector>>`，同语言替换；`detect` 改查表；`detector_count` 语义不变（唯一语言数） |
| `plugins/sdk_builtin.rs` | `BuiltinLanguagePlugin` 增加 `registry: Arc<SdkRegistry>` 字段；`merged_config` 从 registry 读当前生效 entry 作为默认层（registry 缺失时回退自持 entry） |
| `facade.rs` | 构造语言插件时传入 `Arc::clone(&sdk_registry)` |
| `lsp/manager.rs` | 仅注释更新（"builtin wins" → "user plugin overrides builtin"）；安装源转换逻辑不变 |

### 前端（`src/`）

| 文件 | 改动 |
|---|---|
| `features/plugins/PluginsView.tsx` | 语言行过滤条件改为 `runtime !== null`（不再限制 builtin）；行徽章显示 `source`（内置 / 插件 id）；配置按钮仅内置来源渲染 |
| i18n | 覆盖徽章词条（"插件 {{id}}"）双语 |

## 测试策略

- `sdk/registry.rs`：字段级合并（部分字段覆盖、缺省保留、label/file_extensions 空值不覆盖）、source 更新、build 同 id 覆盖、detector 同语言后注册者胜、不同语言互不影响。
- `plugins/sdk_builtin.rs`：被覆盖后 config/get 默认层来自 registry 生效条目；未被覆盖时行为不变（回归）。
- `harness/sideload`：`[[sdk]]` 贡献覆盖内置语言（装配级：内置 plugin init → 侧载 plugin init → registry 条目为 sideload 合并结果）。
- 前端：覆盖行的徽章与无配置按钮；内置行行为不变。

## 影响

- **正面**：安装即生效的覆盖语义；增量微调不丢内置配置；配置页与实际生效一致；与 VS Code "语言扩展可覆盖内置语言特性"的模型对齐。
- **负面**：同语言语义从"不可变基线"变为"可被替换"，排查问题时需要看 `source` 才能确定实际生效来源（日志与徽章缓解）。
- **风险**：恶意/低质插件覆盖内置运行命令（如把 python 指向任意命令）——侧载插件本身已声明 shell 权限且安装是显式行为，风险等级与现状一致；合并语义保证只替换提供的字段，减少意外破坏面。

## 关联

- ADR-0035（本条反转其"内置优先，侧载补充"决策）
- ADR-0037（每语言插件；覆盖行 UI 在其语言行分区上扩展）
- ADR-0028（四层优先级——user 层不变，detect/default 来源随覆盖变化）
- ADR-0009（侧载生命周期与 boot 顺序）
