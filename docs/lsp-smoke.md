# LSP 端到端冒烟验证（ADR-0032 收官验证剧本）

> 157 项单测（duplex/manager/docstore/uri）验证协议与管线；本剧本补**真实
> 语言服务器**维度的验证。两层验证互补：自动冒烟可重复跑，手动剧本覆盖
> 编辑器 UI 全链（Automated 层不触达 Monaco/前端）。

## 自动冒烟（推荐先跑）

```text
cargo test -p nuomi-core --test lsp_smoke -- --ignored --nocapture
```

按 PATH 探测可用服务器动态执行（缺哪个打印 ✗ 跳过，不失败）。已验证矩阵：

| 服务器 | 验证日期 | 结果 |
|---|---|---|
| rust-analyzer | 2026-11-19 | initialize/didOpen/hover 非空/documentSymbol 含 compute/**definition 返回 LocationLink 形态** |
| gopls | 2026-11-19 | 同上全绿，**definition 返回 Location 形态**且语义正确（Println → fmt/print.go） |

双形态（LocationLink vs Location）解析此前仅单测覆盖——本次实机验证确认
`parse_locations` 在两个真实服务器上都正确工作。

## 手动剧本（编辑器全链）

前置：Settings → Language Servers 面板确认目标语言状态为 Running（未装
点"安装"或按 detector 提示装服务器）。

1. **Hover**：打开 fixture 源文件，悬停函数名 → 出现签名/文档卡片
2. **定义跳转**：F12 / Ctrl+Click 调用处 → 跨文件或同文件跳转 + Alt+← 可回
3. **大纲**：编辑器顶部"Outline"按钮 → LSP 符号树（优先）或 regex 兜底
4. **引用**：Alt+F1 → NavPanel 分组面板，流式渐进填充 + 来源徽章（LSP/本地索引）
5. **Call Hierarchy**：Alt+Shift+H（调用方）/ Ctrl+Alt+H（被调用方）
6. **Type Hierarchy**：Ctrl+Alt+S（父类型）/ Ctrl+Alt+T（子类型）
7. **SCIP**（可选）：命令面板触发索引后冷启动期 definition/references 精确

## 排障

- 状态 Failed：看 Settings → LSP → 服务器日志（stderr 环形缓冲）
- 状态 Absent：装服务器（面板"安装"按钮走注册表安装器）或手动配置命令
- hover 空但状态 Running：等索引完成（ra/gopls 首开 1~3s）；仍空则查
  `lsp_smoke` 自动冒烟是否通过——通过则问题在前端消费层
- 重启残留进程：退出应用钩子 stop_all（2s 超时）应清理；残留属缺陷
