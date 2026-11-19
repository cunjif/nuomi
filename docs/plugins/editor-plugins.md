# nuomi 编辑器插件（WASM）参考（ADR-0032 R4-6）

> 面向 API：编辑器插件协议 v1（本页即权威 schema 文档；宿主实现见
> `crates/nuomi-core/src/lsp/editor_plugin.rs`）
> 决策依据：[ADR 0032](../adr/0032-lsp-hover-navigation-nav-core.md) R4-6
> 示例：[examples/plugins/editor-hover-example/](../../examples/plugins/editor-hover-example/README.md)

一个 **nuomi 编辑器插件** = 一个目录 + 一份 `plugin.toml` 清单 + 一个 WASM
模块。插件运行在内核的 wasmtime 沙箱里（进程内、燃料计量），对外只暴露一
个 JSON 进/JSON 出的钩子入口——用它扩展 Hover 展示、改写语言服务器启动命
令、注入初始化配置。

> **与 NPP 插件的关系**：NPP 插件（[plugin-format.md](plugin-format.md)，
> ADR-0009）是独立进程的 Agent 工具插件（JSON-RPC over stdio）；编辑器插件
> 是进程内 WASM 的语言支持扩展。两者清单同名 `plugin.toml` 但 schema 不同、
> 加载目录不同、能力面完全隔离，互不混用。

## 快速上手（零代码接入）

1. 拷贝 `examples/plugins/editor-hover-example/` 到
   `{app_data_dir}/editor-plugins/editor-hover-example/`；
2. 重启应用（或下次启动 LSP 服务器）；
3. Settings → Language Servers 出现插件行；LSP 日志出现
   `editor plugin loaded`。

`echo.wat` 是透传示例——宿主以 wat 特性直接加载 WAT 文本，无需任何编译
工具链。

## 清单结构（plugin.toml）

```toml
[plugin]
id = "editor-hover-example"        # 必填；kebab-case，目录内唯一
version = "0.1.0"                  # 必填；信息性（宿主不做依赖解析）
languages = []                     # 可选；空 = 适用所有语言，否则按语言过滤
entry = "echo.wat"                 # 必填；相对本目录；.wasm 或 .wat
permissions = ["transform-hover"]  # 必填语义上的白名单；未知钩子面在清单
                                   # 校验时直接拒绝（fail-closed）

[fuel]
max_fuel = 50_000_000              # 可选；每次调用的燃料预算，默认 50M
```

校验规则：

- `permissions` 只接受已知钩子面（见下表），未知面 → 清单被拒；
- `entry` 只接受 `.wasm` / `.wat`；
- 一个目录只认一份 `plugin.toml`；坏清单/坏模块/缺入口的插件在加载时
  **跳过**（日志 warn），不阻塞其他插件。

## 钩子面与集成时机

| 钩子面 | 宿主调用时机 | payload | response（宿主消费字段） |
|---|---|---|---|
| `transform-hover` | `nav_hover` 组装完每个 HoverDto 之后 | `{ "contents": [string], "range": {start,end} }` | `{ "contents": [string] }`（按序替换 Markdown 块） |
| `language-server-command` | 配置解析完成后、进程 spawn 之前 | `{ "command": string, "args": [string] }` | `{ "command": string, "args": [string] }` |
| `initialization-options` | `initialize` 握手之前 | `{}` | 任意 JSON object（注入 `initializationOptions`；后到键覆盖先到） |
| `resolve-virtual-document` | 打开文档时发现 URI 在磁盘上不存在 | `{ "uri": string }` | `{ "content": string, "languageId": string }`（非空 content 即以虚拟文档打开：镜像进 DocStore 并向服务器 `didOpen`；languageId 缺省回落到调用方的语言） |

前三个钩子按加载顺序**串联**：后一个插件收到前一个插件的输出。
`resolve-virtual-document` 是**查询型单次调用**（不串联）：磁盘上真实存在的
文件**从不**咨询插件（插件只为"磁盘不存在的内容"代言），无插件应答时该
URI 按普通错误处理，服务器进程不被触碰。

## WASM 模块 ABI

模块必须导出：

- `memory`（线性内存）；
- `alloc(len: i32) -> ptr`（给宿主分配输入缓冲；指针须落在已声明的页内，
  每页 64KiB）；
- `hook(ptr: i32, len: i32) -> (out_ptr: i32, out_len: i32)`（wasm 多值返回；
  宿主按 `serde_json` 解析输出帧）。

宿主流程：写输入 JSON 到 `alloc` 区 → `hook(ptr, len)` → 从
`(out_ptr, out_len)` 读输出 JSON。输出可原地复用输入缓冲。

**禁止导入任何 host 函数**：宿主 Linker 为空，guest 声明导入即实例化失败。
这是纯计算沙箱的安全边界——插件没有文件、网络、子进程能力面。

## 能力声明（capabilities，ADR-0032 R4-7 锚点兑现）

钩子面白名单之外，插件还可以声明**宿主能力**——未声明的能力宿主不注入
对应函数，guest 导入即实例化失败（fail-closed）。

```toml
[capabilities.fs_read]
# glob 匹配规范化后的【绝对路径】（canonicalize 解析 symlink——防目录逃逸）；
# 路径由 guest 以相对插件目录的形式传入，宿主 join 后规范化。
# 示例：插件目录下 data 子树的任意文件。
fs_read = ["**/data/**"]
```

| 能力 | 宿主函数 | 约束 |
|---|---|---|
| `capabilities.fs_read` | `nuomi.fs_read(pathPtr, pathLen) -> (outPtr, outLen)` | 相对插件目录解析 + ParentDir/RootDir 拒绝 + canonicalize 后 glob 门控 + 1MB 尺寸上限；失败返回 `(-1, 0)` |
| `capabilities.network` | `nuomi.http_get(urlPtr, urlLen) -> (outPtr, outLen)` | URL 只接受 http/https + host 精确匹配声明列表（`url` crate 解析）+ 响应体 1MB 上限；失败返回 `(-1, 0)`；仅 GET（无 POST 等） |
| spawn | **不做**——进程派生不向 WASM 插件开放 | — |

fs_read 的读文件语义：只允许读**插件目录内**的声明文件（数据/词典/映射
表随插件分发），工作区文件不经此通道（工作区内容由虚拟文档钩子
`resolve-virtual-document` 负责——按需生成的内容而非静态资产）。

http_get 的异步语义：宿主函数经 wasmtime 的 func_wrap_async 注册（引擎
开启 async support，全部 wasm 入口走 call_async）——guest 调用 http_get
时 wasm 执行暂停、宿主 await 网络 IO 后恢复，fuel 计量继续生效。

## 热路径预算

每次 `hook` 调用在一个全新 `Store` 中执行，`max_fuel` 燃料封顶（约几毫秒
量级）。燃料耗尽、trap、缺导出、协议解析失败一律降级为"该插件本次无答
案"（日志 warn/debug），**永不冒泡进查询路径**——插件故障不伤导航主链。

## 编写真实变换（Rust guest）

WAT 适合演示协议；真实变换建议 Rust 编译 `wasm32-unknown-unknown`：

- `#[no_mangle] pub extern "C" fn hook(...)` 的多值返回签名须与宿主
  `get_typed_func::<(i32, i32), (i32, i32)>` 对齐（注意 C ABI 的 sret 重写
  不兼容 wasm 多值返回——以 `wasm-objdump -x` 核对导出签名）；
- JSON 解析用 `serde_json`（wasm32-unknown-unknown 上 std 可用）；
- 构建产物（.wasm）放入插件目录并把 `entry` 指向它。

## 可见性与排障

- Settings → Language Servers：已加载插件行（id / 版本 / 钩子面徽章），
  数据来自 `lsp_plugins_list`；
- LSP 日志（`lsp_log_tail`）：加载成功/失败、钩子降级原因均有记录；
- 插件未生效时按序排查：目录是否在 `{app_data_dir}/editor-plugins/` 下 →
  清单是否通过校验（日志有 skip 原因）→ `entry` 是否存在 → 钩子面是否
  在 `permissions` 内 → 语言是否匹配 `languages`。
