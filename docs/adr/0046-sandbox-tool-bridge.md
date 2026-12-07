# ADR 0046: 沙箱 ↔ 内核工具桥接协议（Code Mode 通道）

- **状态**: Accepted（用户 2026-12-07 批准）；桥 + run_code + RegistryDispatcher + SandboxCodeRunner 已实现（`tools.codegen_enabled` 控制，默认关闭）
- **日期**: 2026-12-07
- **决策者**: user + core-engineer
- **依赖**: ADR-0022（沙箱）、ADR-0045（统一工具平面）、ADR-0030（审批）
- **关联任务**: ADR-0045 T3.1 → T3.2 code mode

## 背景 / Context

ADR-0045 的 code mode 让模型用一段 Python 表达「扇出 → 聚合 → 检索」，而不是逐条发起工具调用。生成层已经在 `tools/codegen.rs` 完成（函数桩 + 路由判定），但真正执行需要沙箱内的代码回调内核工具：沙箱进程不能直接持有数据库、密钥、授权门，也不应该直接访问宿主机文件系统。

因此需要一个**显式、最小、可审计**的桥：沙箱只发送「工具名 + 参数」，内核在宿主侧完成授权、执行、预算与审计，再把结果回传。本文只定义协议与边界，不改变既有沙箱隔离模型。

## 决策 / Decision

采用**回环 HTTP + JSON Lines 的单次令牌桥**（方案 B），并把 `RunCode` 任务的网络权限限定为 loopback。

### 1. 通道形态

- 内核在每次 code-mode 任务启动前，在 `127.0.0.1` 上绑定一个**临时端口**，只接受该任务的请求。
- 任务提交时通过 `SandboxRunCodeRequest` 新增字段注入：
  ```json
  {
    "bridge": {
      "url": "http://127.0.0.1:<port>/tool",
      "token": "<one-time bearer>",
      "protocol": "nuomi-tool-bridge/1"
    }
  }
  ```
- 令牌只对该任务有效，任务结束即销毁；端口随任务关闭。
- 沙箱网络策略：仅当任务声明 `bridge` 时允许 **loopback**，其余网络保持禁用。平台无法保证 loopback 时，任务在提交前被拒绝（fail-closed），不降级为无隔离执行。

### 2. 请求 / 响应

请求（沙箱 → 内核）：

```json
{
  "id": "call-7",
  "tool": "grep",
  "arguments": { "pattern": "fn main", "path": "src" }
}
```

响应（内核 → 沙箱）：

```json
{
  "id": "call-7",
  "ok": true,
  "content": "...",
  "truncated": false
}
```

失败复用统一 `ToolError`：

```json
{
  "id": "call-7",
  "ok": false,
  "error": {
    "code": "permission_denied",
    "message": "path outside the work directory",
    "retryable": false,
    "hint": "ask the user for access"
  }
}
```

- 每个请求必须携带 `Authorization: Bearer <token>`；缺失/错误 → 401，且不进入策略层。
- `arguments` 必须是 JSON 对象；大小上限 64 KiB。
- 未知工具名返回 `not_found`，**不**自动激活延迟工具。

### 3. 内核侧处理顺序

1. 校验令牌与 `id` 唯一性（重复 id → `invalid_arguments`）。
2. 进入 **同一条** `PolicyEngine`（注解派生审批 → 敏感覆盖 → 授权门）；与普通调用共享审批队列。
3. 进入 `Executor`：连接内串行执行（单连接不并发），复用超时/重试/结果预算。
4. 审计：照常发 `tool.call` / `tool.result`，额外字段 `"mode":"code"`、`"task_id"`、`"bridge_id"`（不记录令牌）。
5. 结果按 `ResultBudget` 截断；大结果落 ArtifactStore，返回 `artifact_id` 供代码内二次读取（通过 `read_artifact` 工具）。

### 4. 配额与超时

| 项 | 值 | 说明 |
|---|---|---|
| 每任务最大工具调用 | 64 | 超出返回 `unavailable`，不静默丢弃 |
| 单次调用超时 | 60s | 与 `ExecutorConfig` 一致 |
| 请求体 | 64 KiB | 超出 `invalid_arguments` |
| 单次响应 | 1 MiB | 超出按结果预算截断并落盘 |
| 桥生命周期 | 任务生命周期 | 任务结束强制关闭端口并清空令牌 |

### 5. 安全与审计

- 令牌、密钥、数据库路径**永不**进入沙箱；沙箱只看到工具名、参数、结果文本。
- 授权与审批在宿主侧完成；沙箱内代码无法绕过 `authorization gate`。
- 每个桥请求都是 append-only 审计事件的一部分；事件中不含令牌。
- 注入防护：open-world 结果经 `tools::safety` 边界包装后再回传（ADR-0045 T2.3）。
- 任务取消：`CancellationToken` 取消时关闭监听端口，未完成请求统一返回 `cancelled`（`unavailable` + `retryable=false`）。

## 被否决的方案

| 方案 | 否决理由 |
|---|---|
| 沙箱直接挂载宿主工作目录 | 破坏 ADR-0022 隔离；授权门形同虚设 |
| 沙箱内嵌密钥/数据库句柄 | 密钥外泄面不可接受 |
| 预先把全部工具结果塞进代码 | 失去按需调用与预算控制，等价于一次性大上下文 |
| stdio 复用现有任务流 | CubeSandbox 当前只提供一次性 `run_code`，无双向流；改造面大于回环 HTTP |
| 无令牌的本地端口 | 同机任意进程可调用内核工具，违反最小权限 |

## 实现前置 / Prerequisites

1. `SandboxRunCodeRequest` 增 `bridge` 字段（向后兼容：缺省 = 普通任务）。
2. 沙箱执行器支持「仅 loopback」网络策略；不支持则拒绝 code mode。
3. `sandbox_tasks` 增 `bridge_id`（可空）用于审计关联，迁移只增不改。
4. 桥服务随任务生命周期起停，纳入 `SandboxService` 监督。

## 未决问题 / Open Questions

1. Windows 防火墙首次绑定回环端口是否需要用户确认？若需要，是否改为任务前显式提示？
2. macOS App Sandbox 下回环监听是否需要额外 entitlement？
3. 桥请求是否应复用审批 UI 的挂起流程（长时间等待用户）还是快速失败并让代码捕获 `permission_denied`？建议：与普通工具一致（挂起等待），但给代码层一个总超时。


## 实现备注（2026-12-07）

| 项 | 落地 | 说明 |
|---|---|---|
| 协议 | tools/code_mode.rs：回环 TCP + JSON Lines（非 HTTP，见下） | 单任务单令牌；64 次调用上限；64 KiB 请求上限；401 等价错误 = permission_denied |
| 内核侧 | RegistryDispatcher：policy → registry.call → ResultBudget → safety | 与普通工具同一链路；Suspend 转 permission_denied（代码层无法挂起） |
| 工具 | run_code：生成 Python 桩 + 启动桥 + CodeRunner + 超时/取消/关桥 | 注解 destructive → 每次需审批 |
| 测试 | 3 例：令牌校验/错误形状、桥调用端到端、审批注解 | 使用 FakeRunner 模拟沙箱侧客户端 |
| 运行器 | plugins/code_mode_runner.rs：提交 RunCode → step_task 轮询 → 超时取消 → 返回 stdout/stderr | 2 用例（FakeSandboxExecutor）；任务声明 network_enabled=true，执行器需保证只能到达 loopback（平台能力项，见 §1） |

**与本文差异**：协议实现为回环 TCP 上的 JSON Lines，而不是 HTTP。原因：一次任务一个连接、请求/响应天然一问一答，省掉 HTTP 头解析与依赖；语义（令牌、id、错误形状）与本文一致。若后续需要多语言客户端，HTTP 仅是外层封装。

## 影响 / Consequences

- **正向**：code mode 获得与普通工具完全一致的安全与审计语义；扇出任务 token 成本可降 50% 以上。
- **成本**：每次 code-mode 任务多一个本地监听器与一次握手；沙箱网络策略需要平台适配。
- **回滚**：关闭 `tools.codegen_enabled` 即回到普通工具调用；桥代码可独立下线。