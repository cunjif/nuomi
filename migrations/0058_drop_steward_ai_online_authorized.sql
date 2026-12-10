-- 0058_drop_steward_ai_online_authorized: ADR-0048 D6 收尾。
-- 联网学习授权已收敛到 app_settings（key = evolution.online_authorized）；
-- 本列自 D6 起不再被写入，读取路径（cycle / research / IPC）也已全部改源，
-- 留着只会制造第二个事实源。Append-only 的例外：DROP COLUMN 是只增不改的
-- 反操作，故单独成文件、可审计，且不触碰任何其他列。
ALTER TABLE steward_ai DROP COLUMN online_authorized;
