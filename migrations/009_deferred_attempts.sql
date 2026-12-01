-- 延后类失败（配额耗尽、跑太慢没跑完）的**独立**重投预算。
--
-- 与 attempt_count / max_attempts（瞬态预算）是两套，互不消耗：
-- 延后类失败只涨 deferred_attempts，并把 attempt_count 退回去。
--
-- 2026-11-30 晚的教训：一条课堂笔记任务撞 MiniMax 配额耗尽，
-- 3 次瞬态重试全走同一条路（额度没恢复）⇒ 20 分钟预算烧光还全灭。
ALTER TABLE tasks ADD COLUMN deferred_attempts INTEGER NOT NULL DEFAULT 0;
PRAGMA user_version = 9;
