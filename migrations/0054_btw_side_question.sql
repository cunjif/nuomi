-- ADR-0047: BTW 只读旁问（side question）持久化底座。
-- (1) agent_profiles.btw_args / btw_env：BTW 专用 argv / 环境变量（禁写只读参数，
--     方言默认在 adapters::cli 内置，非空时覆盖）。
-- (2) session_btw_cli_handles：BTW 自己的 CLI 会话句柄，与主句柄
--     session_cli_handles 完全隔离，永不互相覆盖。
-- (3) app_settings：btw.* 默认值（键名文档化，不进 Settings UI）。
-- Append-only: never edit shipped migrations.

ALTER TABLE agent_profiles ADD COLUMN btw_args TEXT;
ALTER TABLE agent_profiles ADD COLUMN btw_env TEXT;

CREATE TABLE IF NOT EXISTS session_btw_cli_handles (
    session_id       TEXT NOT NULL,
    role_agent_id    TEXT NOT NULL,
    agent_profile_id TEXT NOT NULL,
    cli_session_id   TEXT,
    updated_at       INTEGER NOT NULL,
    PRIMARY KEY (session_id, role_agent_id)
);

INSERT OR IGNORE INTO app_settings (key, value, updated_at) VALUES
    ('btw.enabled', '1', 0),
    ('btw.max_snapshot_tokens', '131072', 0),
    ('btw.max_steps', '12', 0),
    ('btw.timeout_ms', '120000', 0),
    ('btw.deny_tools', '[]', 0);
