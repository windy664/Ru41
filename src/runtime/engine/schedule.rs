//! 调度算术：把「上次跑完的时刻 + 间隔」映射成「这次该在什么时候跑」。
//!
//! 纯函数、不碰时钟也不碰存储——引擎循环、`engine status`、移动端
//! `next_due` 导出共用这一份判定，避免三处各写一套相位逻辑。
//!
//! 语义（刻意选择，改动前先看测试）：
//! - **相位按「上轮结束」推进**，不按「上轮计划时刻」推进。上轮超时/跑久时
//!   不会立刻补跑下一轮（否则长任务会把自己拖成连续背靠背执行）。
//! - **停机期间错过的轮次不补跑**。只记录 `missed`（给 UI 和日志看），
//!   当前这轮直接以「现在」为准。任务本身必须幂等/全量拉取，这是既有约定。
//! - 从未跑过（`last_run = None`）的任务**立刻到期**，但可以叠加一次
//!   确定性抖动（`stagger`），避免 30 个 task 进程重启时同一秒打上游。

use serde::Serialize;

/// 间隔下限：与 `run_periodic` 的 30 秒兜底保持一致，
/// 防止配置写成 0 时把 CPU 打满（有过 obsidian 烧到热保护的先例）。
pub const MIN_INTERVAL_SECS: u64 = 30;

/// 一次调度判定的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Due {
    /// 该跑的时刻（Unix 秒）。
    pub at: i64,
    /// 已经过期多少秒；0 表示还没到期。
    pub overdue_secs: i64,
    /// 停机期间错过的完整轮次（不含「这次要跑的那一轮」）。
    pub missed: u32,
}

impl Due {
    pub fn is_due(&self, now: i64) -> bool {
        now >= self.at
    }

    /// 还要等多少秒（未到期时为正）。
    pub fn wait_secs(&self, now: i64) -> i64 {
        (self.at - now).max(0)
    }
}

/// 单个任务的调度时钟：间隔 + 首次抖动。
#[derive(Debug, Clone, Copy)]
pub struct JobClock {
    interval_secs: u64,
    /// 首次运行（`last_run = None`）时的确定性偏移，0..=interval/10。
    offset_secs: i64,
}

impl JobClock {
    /// `min_interval_secs` 是测试与手动调试用的下限覆盖；生产传
    /// [`MIN_INTERVAL_SECS`]。间隔超出范围时抬到下限。
    pub fn new(interval_secs: u64, min_interval_secs: u64) -> Self {
        Self {
            interval_secs: interval_secs.max(min_interval_secs.max(1)),
            offset_secs: 0,
        }
    }

    /// 按任务名加确定性抖动（0..=interval/10，最多 5 分钟）：
    /// 同一台机器上所有 job 同时重启时，不会在同一秒一起打上游。
    /// 抖动只影响**首次**运行，之后相位由实际结束时刻决定。
    pub fn staggered(mut self, name: &str) -> Self {
        let cap = (self.interval_secs / 10).min(300);
        self.offset_secs = (fnv1a(name) % (cap + 1)) as i64;
        self
    }

    pub fn interval_secs(&self) -> u64 {
        self.interval_secs
    }

    /// 这次该什么时候跑。
    ///
    /// `anchor` 是本次调度循环的起点：没有账本（从未运行过）时，首次到期时刻
    /// 必须是 `anchor + offset`，而不是 `now + offset`——后者每次循环都往后挪，
    /// 带抖动的 job 会永远睡不过去（2026-12-28 生产事故：只跑有账本的 class-remind）。
    pub fn due(&self, last_run: Option<i64>, anchor: i64, now: i64) -> Due {
        let Some(last_run) = last_run else {
            return Due {
                at: anchor + self.offset_secs,
                overdue_secs: 0,
                missed: 0,
            };
        };
        let interval = self.interval_secs as i64;
        let at = last_run + interval;
        if now < at {
            return Due {
                at,
                overdue_secs: 0,
                missed: 0,
            };
        }
        // 已过期的轮次：at 那一轮算「现在就跑」，at 之后每满一个间隔算错过一轮。
        let missed = ((now - at) / interval) as u32;
        Due {
            at,
            overdue_secs: now - at,
            missed,
        }
    }

    /// 本轮跑完后下一轮的到期时刻（按结束时刻推进）。
    pub fn next_after(&self, finished_at: i64) -> i64 {
        finished_at + self.interval_secs as i64
    }
}

fn fnv1a(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staggered_never_run_uses_fixed_anchor_not_now() {
        let clock = JobClock::new(60, MIN_INTERVAL_SECS).staggered("chaoxing-work");
        let anchor = 1_000;
        let offset = clock.offset_secs;
        assert!(offset > 0, "fixture must have a non-zero stagger");
        let first = clock.due(None, anchor, anchor);
        assert_eq!(first.at, anchor + offset);
        // 睡到到期时刻后必须判定为 due；旧实现会算成 (anchor+offset)+offset。
        let later = clock.due(None, anchor, anchor + offset);
        assert_eq!(later.at, anchor + offset);
        assert!(later.is_due(anchor + offset));
    }

    #[test]
    fn never_run_is_due_immediately() {
        let clock = JobClock::new(600, MIN_INTERVAL_SECS);
        let due = clock.due(None, 1_000, 1_000);
        assert_eq!(due.at, 1_000);
        assert!(due.is_due(1_000));
        assert_eq!(due.overdue_secs, 0);
        assert_eq!(due.missed, 0);
    }

    #[test]
    fn not_yet_due_waits() {
        let clock = JobClock::new(600, MIN_INTERVAL_SECS);
        let due = clock.due(Some(1_000), 0, 1_200);
        assert_eq!(due.at, 1_600);
        assert!(!due.is_due(1_200));
        assert_eq!(due.wait_secs(1_200), 400);
        assert_eq!(due.missed, 0);
    }

    #[test]
    fn exactly_due_runs_without_missed() {
        let clock = JobClock::new(600, MIN_INTERVAL_SECS);
        let due = clock.due(Some(1_000), 0, 1_600);
        assert!(due.is_due(1_600));
        assert_eq!(due.overdue_secs, 0);
        assert_eq!(due.missed, 0);
    }

    #[test]
    fn overnight_downtime_reports_missed_rounds_but_does_not_burst() {
        // 间隔 600s，停机 3 小时：应判「现在就跑，错过 17 轮」，而不是排队补跑 17 次。
        let clock = JobClock::new(600, MIN_INTERVAL_SECS);
        let due = clock.due(Some(1_000), 0, 1_000 + 3 * 3_600);
        assert!(due.is_due(1_000 + 3 * 3_600));
        assert_eq!(due.overdue_secs, 3 * 3_600 - 600);
        assert_eq!(due.missed, 17);
    }

    #[test]
    fn interval_is_floored() {
        let clock = JobClock::new(0, MIN_INTERVAL_SECS);
        assert_eq!(clock.interval_secs(), MIN_INTERVAL_SECS);
        assert_eq!(clock.next_after(1_000), 1_030);
    }

    #[test]
    fn next_round_follows_finished_at_not_scheduled_at() {
        // 上轮晚了 200 秒结束：下一轮从上轮结束算，不会背靠背再跑一次。
        let clock = JobClock::new(600, MIN_INTERVAL_SECS);
        let due = clock.due(Some(1_000), 0, 1_700);
        assert!(due.is_due(1_700));
        assert_eq!(clock.next_after(1_700), 2_300);
    }

    #[test]
    fn stagger_is_deterministic_and_bounded() {
        let a = JobClock::new(1_800, MIN_INTERVAL_SECS).staggered("papers");
        let b = JobClock::new(1_800, MIN_INTERVAL_SECS).staggered("papers");
        let c = JobClock::new(1_800, MIN_INTERVAL_SECS).staggered("rss");
        assert_eq!(a.due(None, 10_000, 10_000), b.due(None, 10_000, 10_000));
        let offset = a.due(None, 10_000, 10_000).at - 10_000;
        assert!((0..=180).contains(&offset), "offset={offset}");
        // 不同名字不保证一定不同（哈希碰撞），但两个名字的偏移应各自有界。
        let offset_c = c.due(None, 10_000, 10_000).at - 10_000;
        assert!((0..=180).contains(&offset_c), "offset_c={offset_c}");
    }

    #[test]
    fn stagger_does_not_delay_after_first_run() {
        let clock = JobClock::new(600, MIN_INTERVAL_SECS).staggered("papers");
        let due = clock.due(Some(5_000), 0, 5_100);
        assert_eq!(due.at, 5_600, "抖动只影响首次运行");
    }
}
