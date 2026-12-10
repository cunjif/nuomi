-- 0056_memory_scopes: 三级记忆作用域（ADR-0048）。
-- Append-only — never edit shipped migrations.
--
-- scope: global | project | session。不变量（repo 层校验 + 迁移测试断言）：
--   global  => workspace_id IS NULL     AND session_id IS NULL
--   project => workspace_id IS NOT NULL AND session_id IS NULL
--   session => workspace_id IS NOT NULL AND session_id IS NOT NULL
--
-- 回填（ADR-0048 D1 = 方案 B）：有源会话的非画像事实降级为 session 作用域，
-- 无源会话保持 global，user_profile=1 一律 global（用户画像不随老会话消失）。
-- 源会话已不存在时不重标（保持 global），避免破坏不变量。
--
-- last_recalled_at: 召回刷新时间，decay 排序起点（NULL 回落 created_at，D12）。
-- invalidated_at:   T' 轴（系统发现失效的时刻），与 valid_to 的 T 轴分离（D13）。
--                   schema 随 P0 落地，写入路径 P1 接线，P0 期间恒为 NULL。
--
-- KV 迁出（D6）：kind='setting' 的两类标记行搬到 app_settings 后软失效，
-- 从此记忆检索不再可能命中审批策略 / 联网授权开关。

ALTER TABLE memory_entries ADD COLUMN scope TEXT NOT NULL DEFAULT 'global';
ALTER TABLE memory_entries ADD COLUMN workspace_id TEXT;
ALTER TABLE memory_entries ADD COLUMN session_id TEXT;
ALTER TABLE memory_entries ADD COLUMN origin_memory_id TEXT;
ALTER TABLE memory_entries ADD COLUMN grant_id TEXT;
ALTER TABLE memory_entries ADD COLUMN last_recalled_at INTEGER;
ALTER TABLE memory_entries ADD COLUMN invalidated_at INTEGER;

CREATE INDEX idx_memory_scope ON memory_entries(scope, workspace_id, session_id, valid_to);
CREATE INDEX idx_memory_origin ON memory_entries(origin_memory_id);
CREATE INDEX idx_memory_recall ON memory_entries(last_recalled_at);

-- ---- 回填：session 作用域（D1 方案 B） -------------------------------------
UPDATE memory_entries
SET scope = 'session',
    session_id = source_session_id,
    workspace_id = (
        SELECT s.workspace_id FROM sessions s
        WHERE s.id = memory_entries.source_session_id
    )
WHERE source_session_id IS NOT NULL
  AND user_profile = 0
  AND EXISTS (
      SELECT 1 FROM sessions s WHERE s.id = memory_entries.source_session_id
  );

-- ---- KV 迁出（D6）：审批敏感工具策略 --------------------------------------
INSERT OR IGNORE INTO app_settings (key, value, updated_at)
SELECT
    'approval.sensitive_tools',
    substr(content, length('approval_sensitive_tools=') + 1),
    updated_at
FROM memory_entries
WHERE kind = 'setting'
  AND valid_to IS NULL
  AND content LIKE 'approval_sensitive_tools=%'
ORDER BY created_at DESC
LIMIT 1;

-- ---- KV 迁出（D6）：联网学习授权 ------------------------------------------
INSERT OR IGNORE INTO app_settings (key, value, updated_at)
SELECT
    'evolution.online_authorized',
    substr(content, length('evolution_online_authorized=') + 1),
    updated_at
FROM memory_entries
WHERE kind = 'setting'
  AND valid_to IS NULL
  AND content LIKE 'evolution_online_authorized=%'
ORDER BY created_at DESC
LIMIT 1;

-- 标记行软失效（bitemporal，不物理删）：迁出后不再参与任何召回。
UPDATE memory_entries
SET valid_to = updated_at,
    updated_at = updated_at
WHERE kind = 'setting'
  AND valid_to IS NULL
  AND (content LIKE 'approval_sensitive_tools=%'
       OR content LIKE 'evolution_online_authorized=%');
