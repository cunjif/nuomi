-- ADR-0047 P2: Codex 会话续传。
-- Codex 的正确形态是 `codex exec resume <id> <prompt>`（子命令顺序敏感），
-- 而既有 resume_args 是追加在 args 之后。新增 resume_prefix_args：
-- 非空时其 token 插在 `{prompt}` 占位符**之前**（即子命令之后）。
-- Append-only: never edit shipped migrations.

ALTER TABLE agent_profiles ADD COLUMN resume_prefix_args TEXT;
