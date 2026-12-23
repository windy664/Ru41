//! 学习通云端日程冒烟：读取未来 7 天，打印 JSON。
//!
//! 运行：`cargo run --example calendar_cloud_smoke`
//! 需要 `[sources.chaoxing]` 凭证或已有 cookie 缓存；未配置时直接退出。

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ru41 = ru41::api::Ru41::open()?;
    let Some(cloud) = ru41.calendar_cloud()? else {
        eprintln!("学习通云端日程未配置（缺少凭证/Cookie）");
        return Ok(());
    };
    let now = ru41.now();
    let events = cloud.list_range(now, now + 7 * 86400)?;
    println!("{}", serde_json::to_string_pretty(&events)?);
    Ok(())
}
