-- 0060_work_directory_sort_order: 工作目录自定义顺序（导航面板拖动排序）。
-- Append-only — never edit shipped migrations.
--
-- sort_order 为 NULL 表示尚未自定义排序，读取时回退到 added_at 顺序；
-- 一旦用户在面板中拖动排序，整个工作区的目录会写入 0..n-1 的连续序号。

ALTER TABLE work_directories ADD COLUMN sort_order INTEGER;
