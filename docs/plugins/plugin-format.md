# nuomi 插件格式参考（plugin.toml v1）

> 适配 API 版本：`api_version = 1`（协议规范见 [plugin-protocol.md](plugin-protocol.md)）
> 决策依据：[ADR 0009](../adr/0009-plugin-sideload-spi.md)

一个 nuomi 插件 = **一个目录**，目录根部必须有一份 `plugin.toml` 清单。插件以独立进程运行，通过 NPP（JSON-RPC over stdio，ndjson 帧）与内核通信，因此可以用任何语言编写（Python / Node / Rust / Go / shell 包装……）。

## 清单结构

```toml
# ── 元信息（id/name/version/api_version/entry 必填）─────────────────────
id = "upper"                        # 必填；kebab-case，^[a-z][a-z0-9-]*$；全局唯一
name = "Uppercase Tools"            # 必填；展示名
version = "0.1.0"                   # 必填；语义化版本（信息性，内核不做依赖解析）
api_version = 1                     # 必填；插件面向的 NPP API 版本，须 <= 内核 NPP_API_VERSION
description = "文本大写工具与调用日志钩子"   # 可选
authors = ["you@example.com"]       # 可选
license = "MIT"                     # 可选

# ── 入口（必填）────────────────────────────────────────────────────────
# argv 数组，相对路径基于插件目录解析。禁止 shell 字符串 —— 内核不做 shell 拼接。
entry = ["python3", "plugin.py"]    # Node 变体: ["node", "plugin.js"]

# ── 权限声明（可选；v1 仅在启动报告与 nuomi plugin list 中展示）──────────
[permissions]
fs.read  = ["./data/**"]            # glob 列表
fs.write = []                       # glob 列表
network  = []                       # 允许访问的主机，如 ["api.example.com"]
shell    = false                    # 插件是否会再派生子进程

# ── 工具贡献（可选，可多个）─────────────────────────────────────────────
# 注册进内核 ToolRegistry，最终工具名为 "<plugin_id>.<name>"（自动加前缀）。
[[tools]]
name = "upper"                      # 插件内唯一；kebab-case
description = "把 text 转为大写"
input = { type = "object", properties = { text = { type = "string" } }, required = ["text"] }
timeout_ms = 10000                  # 可选；单次 tools/call 超时，默认 10000

# ── 钩子贡献（可选，可多个）─────────────────────────────────────────────
# 内核在钩子点以 hook/handle 请求调用插件；超时（5s）视为 allow。
[[hooks]]
point = "post_tool_call"            # pre_tool_call | post_tool_call | session_start | session_end
order = 100                         # 同点多个钩子的执行序（小者先）

# ── 事件订阅（可选，可多个）─────────────────────────────────────────────
# 内核事件总线上匹配 topic 的 Event 以 event 通知转发（fire-and-forget）。
[[events]]
topic = "session.*"                 # 点段通配，匹配内核总线语义（bus.rs topic_matches）

# ── 编辑器扩展贡献（可选；ADR 0010）────────────────────────────────────
# 声明后，桌面壳的扩展中心会出现派生扩展 "plugin.<id>.editor"，与本体内置
# 编辑器扩展同列管理；能力经 NPP 增量方法 editor/hover、editor/symbols 与
# editor/command（映射到 [[tools]]）提供。声明即权限边界：宿主绝不调用未
# 声明的方法。
[editor]
languages = ["markdown", "python"]  # hover/symbols 服务的 Monaco 语言 id；["*"] = 全部
hover = true                        # 插件实现 editor/hover（悬浮文档）
symbols = true                      # 插件实现 editor/symbols（LSP DocumentSymbol 形状）

[[editor.commands]]                 # 聊天输入框 slash 命令 → /<plugin_id>.<name>
name = "ask"                        # kebab-case；同插件内唯一
title = "Ask upper"                 # 直接展示文本（插件无应用 i18n key）
tool = "upper"                      # 必须引用本插件 [[tools]] 已声明的工具名

[[editor.overlays]]                 # 受控 iframe 浮窗（sandbox="allow-scripts"）
id = "stats"                        # 插件内唯一
title = "Stats Panel"
url = "https://plugins.example.com/stats"   # 仅 https 或 http://localhost(:port)
width = 320                         # 可选；默认 320
height = 240                        # 可选；默认 240

# ── 配置页贡献（可选；ADR 0036）────────────────────────────────────────
# 声明后扩展中心的插件卡片出现"配置"按钮。插件须实现 NPP 方法
# config/schema / config/get / config/set；宿主不持久化任何配置值，
# 存储完全由插件自行负责。
[config]

# ── SDK / 运行时贡献（可选，可多个；ADR 0035）──────────────────────────
# 语言运行命令、构建命令与 LSP 服务器/安装源统一注册进 SdkRegistry。
# 三个子段都可省略；同一语言内置优先，侧载条目只补充不覆盖。
[[sdk]]
language = "elixir"                 # 语言 id（Monaco 语言 id 同名，如 "elixir"）
label = "Elixir"                    # 可选；设置页展示名，缺省用 language
file_extensions = [".ex", ".exs"]   # 可选；运行按钮按扩展名匹配语言

[sdk.runtime]                       # 可选：运行单个文件
command = "elixir"
args = ""                           # 可选
enabled = true                      # 可选，默认 true
pre_run_command = "mix compile"     # 可选
working_dir = "."                   # 可选
env_vars = []                       # 可选，[[key, value]] 对

[sdk.build]                         # 可选：构建命令
command = "mix compile"

[sdk.lsp]                           # 可选：LSP 服务器与安装源
server_command = "elixir-ls"
server_args = ["--stdio"]
install_source = "github-release"   # 可选：github-release | npm | pypi | go-install
install_repo = "elixir-lsp/elixir-ls"
asset_glob = "elixir-ls-*.zip"      # 可选：发行资产名 glob

[sdk.lsp.detection]                 # 可选：宿主侧静态探测（不调用 sdk/detect）
candidates = ["elixir-ls", "elixir-ls.sh"]   # 按序探测 PATH
env_bin_dirs = ["ELIXIR_LS_HOME"]   # 可选：额外 bin 目录（单目录或 PATH 风格列表）
```

## SDK / 运行时与配置页贡献

**`[[sdk]]`（ADR 0035）** — 每个条目描述一种语言的三个维度，子段可只声明其一：

| 子段 | 作用 | 缺省行为 |
|---|---|---|
| `[sdk.runtime]` | 设置页「语言运行配置」的默认命令 | 该语言不出现在运行列表 |
| `[sdk.build]` | 该语言的构建命令 | 不贡献构建动作 |
| `[sdk.lsp]` | LSP 服务器命令 + 参数 + 安装源 | 该语言不进入 LSP 列表 |

- 条目注册进 `SdkRegistry`：用户配置 > 已持久化的自动检测 > 实时探测 > registry 默认（ADR-0028 四层优先级不变，第 3/4 层来源改为 registry）。
- 同一语言**用户插件覆盖内置**（ADR 0038）：字段级合并——侧载条目提供的字段替换内置对应字段，缺省字段（None / 空 label / 空 file_extensions）保留内置值；内置贡献永不冲掉已存在的侧载覆盖。合并后 registry 条目的 `source` 记录覆盖者（插件 id），日志记录 INFO。
- 检测有两条路：声明 `[sdk.lsp.detection]` 时宿主按 `candidates` 探测 PATH、再按 `env_bin_dirs` 探测目录（静态策略，无进程往返）；未声明时宿主以 `sdk/detect` 请求插件探测（参数 `{ "language": "<id>" }`，响应 `{ "command": "...", "args": [...] }`；无可用服务器时返回空对象），5s 超时视为未探测到。
- 安装：编译期 `lsp-registry.toml` 已声明的语言沿用 TOML 的安装定义；TOML 未声明的语言回退到本条目 `[sdk.lsp]` 的 `install_*` 字段。
- `[[sdk]]` 只影响配置与检测，不授予任何执行权限。

**`[activation]`（ADR 0039）— 懒激活与空闲卸载（opt-in）**：

```toml
[activation]
lazy = true          # 首次使用才启动进程；空闲 300s 后卸载
keep_alive = true    # 顶层键，可选：显式退出懒加载（优先于 lazy）
```

- 默认 eager（boot 时启动并常驻），存量插件零迁移。
- lazy 插件 boot 时**只注册静态贡献**（`[[sdk]]` 条目、`[[tools]]` 声明、`[config]`/`[editor]` 能力位），不启动进程；工具调用 / 配置页 / editor 调用 / sdk 检测首次触发时 spawn（约 100–500 ms 冷启动）。
- 声明了 `hooks` 或 `events` 的插件**强制 eager**（热路径分发不吃 spawn 延迟），`lazy = true` 被忽略并记 warning；`keep_alive = true` 同样强制 eager。
- 空闲 300 s 无 RPC 往返后卸载子进程（贡献保留，registry 不受影响），下次触发自动重启；插件配置自管存储，重启后 `config/get` 原样恢复。
- lazy 插件初始化时无法枚举 `tools/list`，`[[tools]]` 声明即权威（eager 插件仍做"声明 vs 实际提供"的校验）。

**`[config]`（ADR 0036）** — 存在即声明能力：

- 插件须实现三个 NPP 方法：`config/schema`（返回 `{ "schema": <JSON Schema Draft 07> }`）、`config/get`（返回 `{ "config": <values> }`）、`config/set`（接收 `{ "config": <values> }`）。
- 宿主只做 schema 获取、表单渲染与值转发，**不持久化配置**；存储、加密与迁移由插件自行负责。
- 未声明 `[config]` 的插件永远不会收到 config 方法调用（声明即权限边界）。
- 表单渲染支持 JSON Schema 子集：`string`（含 `format: "password"`）、`number`/`integer`、`boolean`、`enum`、嵌套 `object`、`array`；不支持的节点会显示降级提示而非报错。

## 校验规则

| 规则 | 违反后果 |
|---|---|
| `id` 不匹配 `^[a-z][a-z0-9-]*$` | 该插件进入启动报告 `failed`，boot 继续 |
| `api_version` > 内核 `NPP_API_VERSION` | 握手阶段拒绝，`failed` |
| `entry` 为空或非数组 | `failed` |
| 工具名重复（同插件内）或注册后与既有工具重名（含前缀后） | `failed` |
| `editor.hover`/`editor.symbols` 为 true 但 `editor.languages` 为空 | `failed` |
| `editor.commands[].tool` 未在 `[[tools]]` 中声明 | `failed` |
| `editor.commands[].name` 重复或非 kebab-case | `failed` |
| `editor.overlays[].url` 非 https / 非 loopback http | `failed` |
| `editor.overlays[].id` 重复或为空 | `failed` |
| `[[sdk]].language` 为空 | `failed` |
| `[activation] lazy = true` 但声明了 `hooks`/`events` | 警告并强制 eager（不失败） |
| `sdk.runtime.command` / `sdk.build.command` / `sdk.lsp.server_command` 声明了但为空 | `failed` |
| **未知键** | **警告不报错**（前向兼容：旧内核跑新清单只丢新能力） |
| 同 `id` 插件出现在多个扫描目录 | 先到先得（`NUOMI_PLUGIN_PATH` > 用户配置目录 > 工作区 `.nuomi/plugins`），后者 `skipped(duplicate)` |

## 侧载目录

按顺序扫描，先发现者胜出：

1. `NUOMI_PLUGIN_PATH` — 环境变量，PATH 风格分隔（Windows `;` / Unix `:`），每个元素是一个**插件目录**
2. `<用户配置目录>/nuomi/plugins` — Windows `%APPDATA%\nuomi\plugins`，macOS `~/Library/Application Support/nuomi/plugins`，Linux `~/.config/nuomi/plugins`
3. `<工作区>/.nuomi/plugins` — 项目自带插件

## 权限模型（v1）

v1 权限是**声明 + 展示**：boot 报告与 `nuomi plugin list` 会列出每个插件的权限面，执行治理仍由既有机制承担（PreToolCall 钩子可 deny、ApprovalGate 敏感工具名单、Exchange gate）。进程边界本身即隔离层。强制执行列入 v1.1 roadmap（ADR 0009 §5）。

## 后置项（v1.1+ roadmap）

- `[mcp_servers]` — 声明式接入既有 McpPlugin
- `[commands]` / `[skills]` — 维持 SPEC Non-goal，待 Command/Skills 插件化落地
- 权限强制执行、插件签名校验、WASM 载体（ADR 0009 §1）
