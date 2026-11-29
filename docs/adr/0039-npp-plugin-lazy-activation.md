# ADR 0039: NPP 插件懒激活与空闲卸载

- **状态**: Accepted（2026-11-29 实施）
- **日期**: 2026-11-28
- **决策者**: user + core-engineer
- **依赖**: ADR-0009（插件 SPI / NPP 生命周期）、ADR-0035/0037/0038（SDK 层）、ADR-0036（config bridge）、ADR-0010（editor bridge）

## 背景

当前所有侧载插件在 boot 时**全量 spawn 并常驻**：facade 的 `scan()` → `SideloadedPlugin::new` → kernel register → boot 时 `init` 启动子进程并完成 NPP 握手，之后进程一直存活。安装的插件越多常驻进程越多，Node/Python 运行时每个约 40–60 MB；而多数插件绝大多数时间处于闲置状态。

用户提出：**插件实现懒加载，当前不使用的插件先挂起或休眠常驻进程**。

## 决策

### 1. 不做 OS 级进程挂起，采用"卸载 + 按需重启"

| | OS 级挂起（SIGSTOP / NtSuspendProcess） | 卸载 + 按需重启（采用） |
|---|---|---|
| 内存 | **不释放**，挂起只停调度 | 完全释放 |
| stdio 风险 | 挂起进程 + 宿主写管道 → 缓冲满阻塞宿主异步线程 | 无 |
| 跨平台 | Windows/Unix 两套 API，信号语义繁琐 | 复用现有 shutdown/init 生命周期 |
| 恢复成本 | 微秒级 resume | spawn + init + 握手约 100–500 ms |

插件"闲置 → 再用"通常间隔分钟级，冷启动成本可接受；挂起的唯一优势（恢复快）不构成理由。插件配置自管存储（ADR-0036），重启后 `config/get` 原样恢复，无状态丢失。

### 2. 注册可见性 ≠ 进程存活

manifest 静态贡献在 `init` 时从 `plugin.toml` 解析注册，**不依赖子进程**：`[[sdk]]` 条目、工具/钩子/事件声明、`[config]` / `[editor]` 能力位。进程只在需要动态交互时启动。

### 3. 激活触发与冷启动

以下任一触发使插件从休眠态转入运行态（spawn + NPP 握手，之后的调用复用同一连接）：

- 工具调用（`tools/call`）
- 配置页操作（`config/schema|get|set`）
- 编辑器扩展调用（`editor/*`）
- 钩子执行（`hook/handle`）与事件分发

### 4. 空闲卸载

每个 lazy 插件记录 `last_activity`（原子时间戳，任何一次 RPC 往返都刷新）。后台巡检任务（60 s 周期）对超过 **空闲阈值（v1 固定 300 s）** 的插件执行 dispose：关闭子进程、保留 registry 里的全部静态贡献、标记休眠；下一次触发重启。

### 5. keep_alive 与热路径豁免

- 声明了 `hooks` 或 `events` 的插件**强制 eager**：事件/钩子分发在热路径上，不允许夹入 spawn 延迟。
- manifest 可显式 `keep_alive = true` 退出懒加载。

### 6. v1 opt-in，默认 eager

仅当 manifest 声明 `[activation] lazy = true` 时启用懒加载；存量插件零迁移。插件页 v1 不展示"休眠/已加载"状态（后续可加 runtime_state 字段）。

### 7. 连接抽象为可重启句柄

NPP 连接从"init 时一次性持有 `Arc<NppConnection>`"改为**可重启句柄**（`PluginHandle`）：内部 `Mutex<Option<Child + 连接>>` + 状态机（Dormant → Spawning → Running → Disposing），`rpc_request` 先 `ensure_started()` 再转发。ConfigRpc / EditorRpc / Tool 调用共用同一句柄，天然串行化并发首触发（防双 spawn）。

## 不做

- 不做 OS 级挂起/恢复（见 §1 权衡）。
- 不在 v1 做空闲阈值的 manifest 配置项（固定 300 s，后续按需开放）。
- 不做跨重启的"热进程池"预热（首触发延迟换取空闲内存，不做反向优化）。
- 不改变 NPP 协议方法集（仅生命周期变化）。
- 不做休眠状态 UI（v1）与插件市场联动。

## 实现范围

### Rust core（`crates/nuomi-core/src/harness/sideload/`）

| 文件 | 改动 |
|---|---|
| `manifest.rs` | 新增 `[activation]` 段：`lazy: bool`（默认 false）+ 顶层 `keep_alive: bool`；校验规则（声明 hooks/events 时 lazy 被忽略并 warn） |
| `mod.rs` | `SideloadedPlugin::init` 拆出 `ensure_started()`：init 只注册静态贡献（sdk/config/editor 能力位）；lazy 插件不 spawn。空闲巡检 task（每 kernel 一个，扫描 lazy 插件句柄）在 boot 尾部启动；shutdown 时中止 |
| `protocol.rs` | 连接持有者改为 `PluginHandle`（见 §7）；`NppConnection` 本身不变 |
| `config_bridge.rs` / `editor_bridge.rs` | 注册的 `Arc<dyn ConfigRpc/EditorRpc>` 由 `PluginHandle` 实现，调用路径不变 |
| tools 注册路径 | Tool 的 NPP 调用同样经 `PluginHandle`；工具枚举如依赖运行时 `tools/list`，v1 以 manifest 声明为准（与现状一致） |

### 文档

- `docs/plugins/plugin-format.md`：`[activation]` / `keep_alive` 字段说明与示例。
- ADR-0009 追加"懒加载生命周期"引用。

## 测试策略

- manifest：`[activation]` 解析、默认值、hooks/events 声明时 lazy 失效、keep_alive 覆盖。
- 生命周期：mock NPP 子进程（scripted duplex）——lazy init 不 spawn（无子进程）；首次 config/schema 触发 spawn 并返回；空闲阈值后 dispose（子进程退出、静态贡献仍在 registry）；再次调用重启；并发首触发只 spawn 一次。
- 回归：eager 插件 boot 行为不变；Tolerant 错误记录不变；安全模式（ADR-0025）下 lazy 插件同样被跳过。
- 装配：boot → 插件页列出休眠插件（贡献可见）→ 点配置触发启动 → 保存生效。

## 影响

- **正面**：闲置插件零进程开销（装 20 个插件只常驻实际使用的）；SDK 静态贡献不依赖进程，插件页与 registry 始终完整。
- **负面**：首次交互多 100–500 ms；生命周期状态机引入并发/超时边界（需测试覆盖）。
- **风险**：in-flight 请求与空闲卸载竞争——卸载前检查活跃计数并拒绝卸载；子进程崩溃后重启失败按 Tolerant 记录 `boot_report`（不阻断宿主）。

## 实现复盘（2026-11-29）

最终实现与上文的三处差异：

1. **空闲巡检为每 lazy 插件一个自巡检 task**（而非每 kernel 一个全局 task）：handle 自持 `last_activity` 与 `closed` 标志，巡检 60s 周期检查自身；dispose 置 `closed` 后 task 下一 tick 自行退出。少一个全局注册表，插件销毁逻辑自包含。
2. **`initialized` 通知移入 `PluginHandle` 的 spawn 路径**（握手成功后立即发送），不再由 `Plugin::start` 发送——这样空闲卸载后的**重启**也能收到该通知；eager 插件的总通知次数不变（每次 spawn 一次）。
3. **lazy 插件的工具以 manifest 声明为权威**（无法在无进程时 `tools/list` 枚举）：`[[tools]]` 的 name/description/inputSchema 直接注册；eager 路径保留"声明 vs 实际提供"的严格校验。

另：`SideloadedPlugin` 的 `process`/`conn` 字段合并为单一 `handle: Mutex<Option<Arc<PluginHandle>>>`，eager/lazy 共用一套生命周期；eager 的 hooks/events 仍直连 `Arc<ChildNpp>`（热路径不进 handle 锁）。

## 关联

- ADR-0009（插件 SPI / NPP / 生命周期）
- ADR-0035 / 0037 / 0038（SDK 静态贡献与覆盖语义——"注册可见性 ≠ 进程存活"的前提）
- ADR-0036（config RPC 契约——配置自管存储使重启无状态丢失）
- ADR-0010（editor bridge——`EditorRpc` 经同一可重启句柄）
