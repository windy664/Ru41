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
use ru41::app::mail_chat::MailChatService;
use ru41::bootstrap::config::Config;
use ru41::ports::messaging::{HISTORY_DEFAULT_LIMIT, MessagingBackend};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config: Config = toml::from_str("")?;
    let Some(account) = MailAccount::from_config(&config)? else {
        return Err("缺少 RU41_MAIL_USER / RU41_MAIL_PASSWORD".into());
    };

    if std::env::args().any(|arg| arg == "--conversations") {
        return conversations(&config);
    }

    let messages = account.fetch_recent()?;
    println!(
        "账号 {} | IMAP {}:{} | 共 {} 封（收件箱 + 已发送）",
        account.user,
        account.imap_host,
        account.imap_port,
        messages.len()
    );

    let mut latest = messages;
    latest.sort_by_key(|message| std::cmp::Reverse(message.timestamp));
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
            .map(|address| format!("{} <{}>", address.display(), address.email))
            .unwrap_or_default();
        let to = message
            .to
            .first()
            .map(|address| format!("{} <{}>", address.display(), address.email))
            .unwrap_or_default();
        println!("{from} → {to}：{}", message.subject);
        let preview: String = message.body_markdown.chars().take(200).collect();
        if !preview.trim().is_empty() {
            println!("{preview}");
        }
        if !message.attachments.is_empty() {
            let names: Vec<&str> = message
                .attachments
                .iter()
                .map(|attachment| attachment.name.as_str())
                .collect();
            println!("附件：{}", names.join("、"));
        }
    }
    Ok(())
}

/// 走统一消息接口（和前端同一路径）：会话列表 + 最近会话的历史。
fn conversations(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    let Some(service) = MailChatService::from_config(config)? else {
        return Err("邮件后端未注册".into());
    };
    let list = service.list_conversations()?;
    println!("会话 {} 个（本校域）", list.len());
    for conversation in list.iter().take(10) {
        println!("- {} <{}>", conversation.name, conversation.id);
    }
    if let Some(newest) = list.first() {
        let page = service.history(&newest.id, 90, HISTORY_DEFAULT_LIMIT, None)?;
        println!(
            "\n与 {} 的最近 {} 条（还有更旧：{}）",
            newest.name,
            page.messages.len(),
            page.has_more
        );
        for message in page.messages.iter().rev().take(3) {
            let preview: String = message.text.chars().take(160).collect();
            println!(
                "\n[{}] {}：{}",
                format_time(message.timestamp),
                message.sender_name.as_deref().unwrap_or(&message.sender_id),
                preview.replace('\n', " ")
            );
        }
    }
    let people = service.search_people("")?;
    println!("\n可找人 {} 个", people.len());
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
