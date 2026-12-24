-- 0061_steward_pending_messages: 管家代发 RoleAgent 会话消息的待确认记录（ADR-0050）。
-- Append-only — never edit shipped migrations.
--
-- 管家 send_conversation_message 工具写入 pending 行；用户确认 IPC 在同一事务内
-- 原子消费（pending -> sent）并写入 message_queue，防止篡改、陈旧气泡重放与重复发送。
CREATE TABLE IF NOT EXISTS steward_pending_messages (
    id                     TEXT PRIMARY KEY,
    steward_session_id     TEXT NOT NULL,
    target_session_id      TEXT NOT NULL,
    target_title           TEXT NOT NULL,
    target_workspace_label TEXT,
    text                   TEXT NOT NULL,
    status                 TEXT NOT NULL DEFAULT 'pending'
                           CHECK (status IN ('pending', 'sent', 'cancelled')),
    created_at             INTEGER NOT NULL,
    resolved_at            INTEGER
);
CREATE INDEX idx_steward_pending_messages_status ON steward_pending_messages (status);
CREATE INDEX idx_steward_pending_messages_target ON steward_pending_messages (target_session_id);
