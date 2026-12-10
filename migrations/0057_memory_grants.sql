-- 0057_memory_grants: 记忆作用域授权（ADR-0048 D2/D4/D8）。
-- Append-only — never edit shipped migrations.
--
-- 授权不产生"每行可见性例外"，而是物化一条副本行（memory_entries.origin_memory_id
-- + grant_id），源行不动；撤销 = 失效副本 + status='revoked'。
--
-- kind:
--   dispatch_to_project — 管家把全局事实下发到某个项目（target_workspace_id 必填）
--   publish_global      — RoleAgent 请求把一条事实发布为全局，须用户或管家同意
--
-- 状态机：pending -> confirmed | denied；confirmed -> revoked（30 秒软撤回语义）。

CREATE TABLE memory_grants (
    id                  TEXT PRIMARY KEY,
    kind                TEXT NOT NULL
                        CHECK (kind IN ('dispatch_to_project', 'publish_global')),
    origin_memory_id    TEXT,
    target_workspace_id TEXT,
    target_session_id   TEXT,
    content             TEXT NOT NULL,
    requested_by        TEXT NOT NULL,
    decided_by          TEXT CHECK (decided_by IN ('user', 'steward')),
    status              TEXT NOT NULL DEFAULT 'pending'
                        CHECK (status IN ('pending', 'confirmed', 'denied', 'revoked')),
    source_session_id   TEXT,
    created_at          INTEGER NOT NULL,
    decided_at          INTEGER
);

CREATE INDEX idx_memory_grants_status ON memory_grants (status);
CREATE INDEX idx_memory_grants_workspace ON memory_grants (target_workspace_id, status);
CREATE INDEX idx_memory_grants_origin ON memory_grants (origin_memory_id);
