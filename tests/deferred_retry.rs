//! 延后类失败（供应方配额耗尽、跑太慢没跑完）的判据。
//!
//! 2026-11-30 晚的教训：一条课堂笔记任务撞 MiniMax「Token Plan usage limit
//! reached」，Pi 自己重试 1 次后切到备用模型，备用模型多跑 4 轮、总耗时超过
//! 300 秒 ⇒ 被判超时 ⇒ 按**瞬态**重试 ⇒ 3 次走的都是同一条路（额度没恢复），
//! 20 分钟预算烧光还全灭。
//!
//! 修法：配额/超时归「延后」类，走**独立**预算（`deferred_attempts`）与更长间隔，
//! **不消耗**瞬态预算（`attempt_count` / `max_attempts`）。

use ru41::adapters::database::sqlite::SqliteTaskStore;
use ru41::domain::TaskStatus;
use ru41::ports::storage::{MAX_DEFERRED_ATTEMPTS, TaskStore};

/// 延后类失败**不消耗**瞬态预算：认领时涨的 attempt_count 被退回去。
///
/// 对照：把 store 里的 `attempt_count=attempt_count-CASE WHEN ?8 THEN 1 ELSE 0 END`
/// 改回去（不退回）⇒ 本条变红。
#[test]
fn deferred_failure_does_not_burn_the_transient_budget() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteTaskStore::open(&dir.path().join("state.db")).unwrap();
    let id = store.enqueue("event", "hello").unwrap().task.id;
    let claim = store.claim("worker", 100, 30).unwrap().unwrap();
    assert_eq!(claim.task.attempt_count, 1);
    // deferred=true：配额耗尽这类「等更久再来」的失败。
    store
        .fail(&claim, "quota exhausted", 101, 600, false, false, true)
        .unwrap();
    let task = store.get(id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::RetryScheduled);
    assert_eq!(
        task.attempt_count, 0,
        "延后类不该烧瞬态预算（attempt_count 应退回 0）"
    );
}

/// 瞬态失败照旧烧预算（对照组：两条路径不能串味）。
#[test]
fn transient_failure_still_burns_the_transient_budget() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteTaskStore::open(&dir.path().join("state.db")).unwrap();
    let id = store.enqueue("event", "hello").unwrap().task.id;
    let claim = store.claim("worker", 100, 30).unwrap().unwrap();
    store
        .fail(&claim, "offline", 101, 10, false, true, false)
        .unwrap();
    let task = store.get(id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::RetryScheduled);
    assert_eq!(task.attempt_count, 1, "瞬态失败照旧烧预算");
}

/// 延后类有自己的上限：耗尽后终态，不无限重投。
///
/// 对照：把 `deferred_attempts<?N` 的判定去掉 ⇒ 本条变红（会一直重排）。
#[test]
fn deferred_budget_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteTaskStore::open(&dir.path().join("state.db")).unwrap();
    let id = store.enqueue("event", "hello").unwrap().task.id;
    for i in 0..MAX_DEFERRED_ATTEMPTS {
        let now = 100 + i * 1000;
        let claim = store.claim("worker", now, 30).unwrap().unwrap();
        store
            .fail(&claim, "quota exhausted", now + 1, 0, false, false, true)
            .unwrap();
        let task = store.get(id).unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::RetryScheduled, "第 {i} 次延后");
        assert_eq!(task.attempt_count, 0, "延后类全程不烧瞬态预算");
    }
    // 第 7 次：延后预算耗尽 ⇒ 终态。
    let now = 100 + MAX_DEFERRED_ATTEMPTS * 1000;
    let claim = store.claim("worker", now, 30).unwrap().unwrap();
    store
        .fail(&claim, "quota exhausted", now + 1, 0, false, false, true)
        .unwrap();
    assert_eq!(
        store.get(id).unwrap().unwrap().status,
        TaskStatus::Failed,
        "延后预算耗尽后必须终态，不能无限重投"
    );
}

/// 延后类重投**不受**瞬态预算限制：这是「不烧预算」的真正意义。
///
/// 场景：任务先把瞬态预算烧满（3 次失败），后来撞上配额耗尽。
/// 修法之前：配额重投会被 `attempt_count<max_attempts` 挡住，任务直接判死。
/// 修法之后：配额走自己的预算，还能继续重投。
///
/// 对照：把 claim_for 的认领条件改回只认 `attempt_count<max_attempts` ⇒ 本条变红。
#[test]
fn deferred_retries_survive_an_exhausted_transient_budget() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteTaskStore::open(&dir.path().join("state.db")).unwrap();
    let id = store.enqueue("event", "hello").unwrap().task.id;
    // 先烧满瞬态预算：3 次瞬态失败 ⇒ task failed，attempt_count=3。
    for i in 0..3 {
        let now = 100 + i * 1000;
        let claim = store.claim("worker", now, 30).unwrap().unwrap();
        store
            .fail(&claim, "offline", now + 1, 0, false, true, false)
            .unwrap();
    }
    assert_eq!(store.get(id).unwrap().unwrap().status, TaskStatus::Failed);
    // 手动重试：给 3 次瞬态机会。
    store.retry(id).unwrap();
    // 现在撞上配额耗尽：延后类不消耗瞬态预算，重投不受 max_attempts 限制。
    let now = 5000;
    let claim = store.claim("worker", now, 30).unwrap().unwrap();
    store
        .fail(&claim, "quota exhausted", now + 1, 0, false, false, true)
        .unwrap();
    let task = store.get(id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::RetryScheduled);
    // 还能被再次认领（延后预算还在）。
    let claim = store.claim("worker", 6000, 30).unwrap().unwrap();
    assert_eq!(claim.task.id, id);
}
