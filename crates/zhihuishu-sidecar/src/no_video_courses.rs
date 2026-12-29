//! 「这门课没有视频资源」的记忆：纯函数，带 14 天时效。
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde_json::{Value, json};

pub const DEFAULT_TTL_DAYS: i64 = 14;

pub type Store = BTreeMap<String, Value>;

/// 读记忆文件；不存在或坏掉都当空。
pub fn load_store(path: &Path) -> Store {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Store>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_store(path: &Path, store: &Store) -> std::io::Result<()> {
    let tmp = format!("{}.tmp", path.display());
    let text = serde_json::to_string_pretty(store).expect("serialize store");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)
}

pub fn mark(store: &mut Store, url: &str, title: &str, now_ts: i64) {
    store.insert(
        url.to_owned(),
        json!({"title": title, "checked_at": now_ts}),
    );
}

fn checked_at_int(entry: &Value) -> Option<i64> {
    let obj = entry.as_object()?;
    let v = obj.get("checked_at")?;
    if v.is_i64() || v.is_u64() {
        v.as_i64()
    } else {
        None
    }
}

pub fn is_excluded(store: &Store, url: &str, now_ts: i64, ttl_days: i64) -> bool {
    let Some(entry) = store.get(url) else {
        return false;
    };
    let Some(checked_at) = checked_at_int(entry) else {
        return false;
    };
    let age_days = (now_ts - checked_at) as f64 / 86400.0;
    age_days < ttl_days as f64
}

pub fn prune(store: &mut Store, now_ts: i64, ttl_days: i64) {
    store.retain(|_, entry| {
        let Some(checked_at) = checked_at_int(entry) else {
            return false;
        };
        let age_days = (now_ts - checked_at) as f64 / 86400.0;
        age_days < ttl_days as f64
    });
}

pub fn excluded_urls(path: &Path, now_ts: i64, ttl_days: i64) -> HashSet<String> {
    let store = load_store(path);
    store
        .keys()
        .filter(|url| is_excluded(&store, url, now_ts, ttl_days))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const PDF_COURSE: &str =
        "https://hike-teaching-center.polymas.com/agent-course-full/aaa/stu/course-home";
    const VIDEO_COURSE: &str =
        "https://hike-teaching-center.polymas.com/agent-course-full/bbb/stu/course-home";

    #[test]
    fn mark_exclude_expire_prune() {
        let mut store = Store::new();
        mark(&mut store, PDF_COURSE, "思想道德与法治", NOW);
        assert!(is_excluded(&store, PDF_COURSE, NOW, DEFAULT_TTL_DAYS));
        assert!(!is_excluded(&store, VIDEO_COURSE, NOW, DEFAULT_TTL_DAYS));
        let later = NOW + (DEFAULT_TTL_DAYS + 1) * 86400;
        assert!(!is_excluded(&store, PDF_COURSE, later, DEFAULT_TTL_DAYS));
        assert!(is_excluded(
            &store,
            PDF_COURSE,
            NOW + DEFAULT_TTL_DAYS * 86400 - 1,
            DEFAULT_TTL_DAYS
        ));
        mark(&mut store, VIDEO_COURSE, "国家安全教育", NOW);
        prune(&mut store, later, DEFAULT_TTL_DAYS);
        assert!(store.is_empty());
    }

    #[test]
    fn store_roundtrip_and_bad_file() {
        let dir = std::env::temp_dir().join(format!("no-video-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("no_video_courses.json");
        let mut store = load_store(&path);
        mark(&mut store, PDF_COURSE, "思想道德与法治", NOW);
        save_store(&path, &store).unwrap();
        assert_eq!(
            excluded_urls(&path, NOW, DEFAULT_TTL_DAYS),
            HashSet::from([PDF_COURSE.to_owned()])
        );
        std::fs::write(&path, "{ 这不是 json").unwrap();
        assert!(load_store(&path).is_empty());
        assert!(excluded_urls(&path, NOW, DEFAULT_TTL_DAYS).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
