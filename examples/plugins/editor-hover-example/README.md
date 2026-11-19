# nuomi 编辑器插件示例："editor-hover-example"

> 演示 ADR-0032 R4-6 的 WASM 编辑器插件协议：把宿主的 hover 查询结果原样
> 透传回来（echo）。零编译依赖——`echo.wat` 由插件宿主经 wasmtime 的 wat
> 特性直接加载，拷贝目录即可生效。

## 安装（零代码接入）

把本目录整体拷贝到桌面壳的编辑器插件目录：

```text
{app_data_dir}/editor-plugins/editor-hover-example/
├── plugin.toml
└── echo.wat
```

重启应用（或下次启动 LSP 服务器）后，`nuomi` 会扫描该目录、校验清单并加载
模块；Settings → Language Servers 区会出现插件行
（id / 版本 / 钩子面徽章），LSP 日志里有一条 `editor plugin loaded` 记录。

## plugin.toml 清单

```toml
[plugin]
id = "editor-hover-example"      # kebab-case，目录内全局唯一
version = "0.1.0"
languages = []                   # 空 = 适用所有语言；或 ["python", "rust"]
entry = "echo.wat"               # 相对本目录；.wasm / .wat（wat 特性直载）
permissions = ["transform-hover"]  # 钩子面白名单（fail-closed：未声明即不调用）

[fuel]
max_fuel = 50_000_000            # 每次调用的燃料预算（约几毫秒量级）
```

已知钩子面（`KNOWN_HOOKS`）：`transform-hover`、`language-server-command`、
`initialization-options`。未声明的钩子宿主**从不调用**；未知钩子面在清单
校验时直接拒绝。

## 钩子协议

每次调用宿主把一帧 JSON 写入线性内存后调用 guest 导出的 `hook(ptr, len)`：

```json
{ "hook": "transform-hover", "payload": { "contents": ["..."], "range": {...} } }
```

guest 须返回 `(out_ptr, out_len)`（wasm 多值返回）指向输出 JSON；宿主按
`serde_json` 解析。回显插件把输入原样写回，因此宿主收到的就是它发出的那一
帧——语义上"无变换"。

三钩子的 payload/response schema：

| 钩子 | payload | response（宿主消费的字段） |
|---|---|---|
| `transform-hover` | `{ "contents": [string], "range": {start,end} }` | `{ "contents": [string] }`（数组按序替换 Markdown 块） |
| `language-server-command` | `{ "command": string, "args": [string] }` | `{ "command": string, "args": [string] }`（spawn 前改写） |
| `initialization-options` | `{}` | 任意 JSON object（注入 `initializationOptions`） |

链式语义：同钩子面有多个插件时按加载顺序串联，后一个插件收到前一个的输出。

## 线性内存约定

- guest 必须导出 `memory`、`alloc(len: i32) -> ptr`、`hook(ptr, len) -> (out_ptr, out_len)`；
- `alloc` 返回的指针须在 memory 页界内（每页 64KiB）；示例用 2 页，
  输入缓冲放在第 2 页起点（65536）；
- 输出可复用输入缓冲（原地回写），也可以分配新区域。

## 真实变换（Rust guest 参考实现）

`rust-guest/` 是**参考实现**：no_std + alloc guest，用 `serde_json`（alloc
feature）解析宿主帧，给每个 hover 内容块追加来源标记后返回——真实 JSON
变换，不是透传。

构建（需 wasm32 target）：

```text
rustup target add wasm32-unknown-unknown
cargo build --target wasm32-unknown-unknown --release
# 产物：rust-guest/target/wasm32-unknown-unknown/release/editor_hover_example_guest.wasm
```

把产物拷到本目录并把 plugin.toml 的 `entry` 指向它即可替换 echo 形态。

**ABI 契约已由宿主条件测试锁定**：`editor_plugin.rs` 的
`rust_guest_reference_compiles_and_transforms` 在具备 wasm32 target 的环境
自动编译本参考实现并走真实宿主链路验证多值返回签名与变换结果（未装
target 的环境毫秒级跳过）。要点：

- `hook` 的多值返回签名必须与宿主 `get_typed_func::<(i32, i32), (i32, i32)>`
  一致（C ABI 的 sret 重写不兼容该签名——以 `wasm-objdump -x` 核对导出）；
- `serde_json` 用 `alloc` feature（no_std 下可用，guest 无需目标平台 std）；
- guest 不应导入任何 host 函数——宿主 Linker 为空，导入即实例化失败
  （这正是纯计算沙箱的安全边界）；
- 每次调用宿主新建 Store：模块内存与全局状态每轮重置，示例的顺序 bump
  分配器（输入与输出同流顺序分配、互不重叠）因此天然安全。

## 与 NPP 插件的关系

本目录是**编辑器插件域**（ADR-0032：语言支持扩展，WASM 沙箱，进程内）；
`examples/plugins/upper/` 是 **NPP 插件域**（ADR-0009：Agent 工具插件，
独立进程 + JSON-RPC over stdio）。两者清单同为 `plugin.toml` 但 schema
不同、加载目录不同、能力面完全隔离。
