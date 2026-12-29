//! 邮箱连通性探针：**只收不发**。
//!
//! ```bash
//! RU41_MAIL_USER=xxx@smail.gzus.edu.cn \
//! RU41_MAIL_PASSWORD='客户端独立密码' \
//! cargo run --features mail --example mail_probe
//! ```
//!
//! 打印最近邮件的时间、收发人、主题、正文前 200 字与附件名，
//! 用来验证 IMAP/TLS/HTML→Markdown 这条链路。

use ru41::adapters::mail::MailAccount;
use ru41::bootstrap::config::Config;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config: Config = toml::from_str("")?;
    let Some(account) = MailAccount::from_config(&config)? else {
        return Err("缺少 RU41_MAIL_USER / RU41_MAIL_PASSWORD".into());
    };

    let messages = account.fetch_recent()?;
    println!(
        "账号 {} | IMAP {}:{} | 共 {} 封（收件箱 + 已发送）",
        account.user,
        account.imap_host,
        account.imap_port,
        messages.len()
    );

    let mut latest = messages;
    latest.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    for message in latest.iter().take(10) {
        println!("\n---");
        println!(
            "[{}] {} {}",
            message.folder,
            format_time(message.timestamp),
            if message.outgoing { "发出" } else { "收到" }
        );
        let from = message
            .from
            .first()
            .map(|address| address.display().to_owned())
            .unwrap_or_default();
        let to = message
            .to
            .first()
            .map(|address| address.display().to_owned())
            .unwrap_or_default();
        println!("{from} → {to}：{}", message.subject);
        let preview: String = message.body_markdown.chars().take(200).collect();
        if !preview.trim().is_empty() {
            println!("{preview}");
        }
        if !message.attachments.is_empty() {
            println!("附件：{}", message.attachments.join("、"));
        }
    }
    Ok(())
}

fn format_time(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|time| {
            time.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).expect("+08:00"))
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| millis.to_string())
}
