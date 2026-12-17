-- 0059_editor_selection_ai: 编辑 Tab 划词问答的专用隐藏角色种子。
-- Append-only — never edit shipped migrations.
--
-- 该 Role 仅作为「编辑问答 Agent」的配置载体：
--   绑定 Provider = provider_id / provider_ids + params_json.model_id
--   绑定 CLI     = params_json.agent_profile_id
-- 不出现在普通 RoleAgent 选择器、对话列表、会话历史与默认 Agent 选择链中；
-- builtin = 1 保护：reference_pre_check::delete_role 拒绝删除 builtin Role。
-- created_at/updated_at 用 0 保证迁移确定性。
INSERT OR IGNORE INTO roles (id, name, system_prompt_override, tool_allowlist, params_json, builtin, created_at, updated_at)
VALUES ('role_editor_qa_main', 'Editor QA: Main', NULL, '[]', '{}', 1, 0, 0);
