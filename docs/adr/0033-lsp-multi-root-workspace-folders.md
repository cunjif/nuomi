# ADR 0033: LSP 多根 workspace folders 支持

- **状态**: Accepted（实施收官 2026-11-20：A3-1 initialize 多根 ✓ / A3-2 focus 动态增删 ✓ / A3-3 集成验证 ✓——提交 8966f44/efd3d34/53bc431；探针常驻回归，ra 现版本不可靠的已知限制不变）
  - **实现记录**: client.initialize 扩第三参 `workspace_folders: &[(String, String)]`（workspaceFolders 数组，rootUri 兼容行保持）；manager `folders_for_root`（with_db 自读 work_directories：uri_to_path → **dunce canonicalize 归一** → find_by_path 精确反查 → list_by_workspace_with_availability；三级降级 [(root,"root")]）；`notify_did_change_workspace_folders`（client）；folder_state per-language 记忆（last_folders + server changeNotifications capability，initialize result 解析）；`on_workspace_folders_changed(new_root_uri)`（遍历已启动语言重算 diff → notify → 记录新集；不支持/未变化 no-op）；focus 命令尾部广播（workspace_root RwLock 读当前 root）；type_complexity 字段位豁免；folders_for_root 双用例（bare new 降级/with_db 收集）
- **日期**: 2026-11-19
- **决策者**: user + core-engineer/bridge-engineer
- **依赖**: ADR-0021（两级工作区模型）、ADR-0032（LSP 深度集成——单根形态）
- **实测依据**: `lsp_smoke.rs::probe_multi_root_workspace_folders`（2026-11-19 本机 rust-analyzer 1.89.0 实测：双根 workspaceFolders 声明下，首根外文件 didOpen 后 hover 返回 **null**——server 未可靠服务首根外文件）

## 背景

ADR-0021 两级模型下，一个工作区可挂多个工作目录（alpha/beta/gamma…），焦点目录
可切换。但 LSP 集成（ADR-0032）是**单根形态**：`LspClient::initialize` 只传单一
`rootUri`（当前焦点目录），manager per-language 单 client 以该根启动。

**缺口**：工作区的非焦点目录文件（如 beta/）在编辑时，LSP server 的语义能力
（hover/definition/references）没有质量保证——server 可能视其为 root 外文件拒绝
服务或降级。实测证据：rust-analyzer 在 initialize 显式声明双根
`workspaceFolders: [alpha, beta]` 的情况下，beta 文件的 hover 仍返回 null（探针
`probe_multi_root_workspace_folders`）。

**实测补充结论**：即使显式声明 workspaceFolders，ra 对首根外文件的语义服务也不
可靠——这意味着单纯的"initialize 传多根"**不够**，还需要 focus 切换时的动态
增删（didChangeWorkspaceFolders）配合，或将根切换为 server 重启/重新 root。

## 决策

### 方案：workspaceFolders 声明 + 焦点切换动态增删（双管）

1. **initialize 多根声明**：`client.initialize` 扩
   `workspace_folders: Vec<WorkspaceFolder>` 参数——initialize params 同时携带
   `rootUri`（首目录，兼容旧 server）与 `workspaceFolders`（全部 available 目录，
   ADR-0021 语料）；client capabilities 声明
   `workspace.workspaceFolders`（`WorkspaceFoldersClientCapabilities`）。
2. **焦点切换动态增删**：manager 新增 `did_change_workspace_folders(language,
   added, removed)`——焦点目录切换时对已启动 server 发
   `workspace/didChangeWorkspaceFolders`（add 新焦点目录 / remove 旧焦点目录），
   server 端声明 `workspace.workspaceFolders.changeNotifications` 时生效（server
   capabilities 从 initialize result 读取，manager 记录）。
3. **manager root 形态改造**：`ensure_started(language, root_uri)` 的 root_uri
   参数收窄为**首目录**（boot 后焦点目录），后续目录变更全走
   didChangeWorkspaceFolders——client 不随焦点切换重启（单 client 服务多目录）。

### 备选方案（否决理由）

- **per-directory 多 client**（每目录一个 server 实例）：资源开销 ×N、符号/引用
  无法跨目录合并（mux 需多 client 聚合，架构破坏）、ra 对多实例同 cargo project
  会互相锁——否决。
- **server 重启换根**（focus 切换时 shutdown + 新根重启）：索引冷启动代价 ×N、
  UX 断崖（每次切目录等 3~30s 重建索引）——否决。

### 已知限制（实测驱动的预期管理）

- ra 即使多根声明也**不可靠**服务首根外文件（实测 null）——本方案的价值在
  **协议层正确性**（server 声明了什么就发什么）与 **didChangeWorkspaceFolders
  动态性**（ra 后续版本/gopls v0.24 行为可能改善——探针常驻回归验证）；gopls 的
  多根行为实施期探针验证（v0.24 对 workspaceFolders 支持成熟）。
- 每语言单 client 约束不变：多根 = 单 server 多 folder，非多 server。

## 分期

- **A3-1 initialize 多根**（client.initialize 扩参 + manager 收集 available 目录
  + capabilities 声明）
- **A3-2 焦点切换动态增删**（manager.did_change_workspace_folders + focus 事件
  接线 + server capabilities 记录）
- **A3-3 集成验证**（probe 扩展为双服务器矩阵 + 手动剧本条目）

## 影响

- **正面**：多目录工作区的全目录 LSP 服务质量协议化；focus 切换不再依赖隐式
  行为；符合 ADR-0021 两级模型的完整表达。
- **负面**：manager/client 接口面扩大（initialize 签名变、新增动态增删方法）；
  ra 现版本实测不可靠——本方案对 ra 是"协议正确性"而非"即时质量提升"。
- **风险**：gopls 多根行为实施期才验证（探针就位）；didChangeWorkspaceFolders
  的 server 端实现质量参差（capabilities 协商兜底）。
