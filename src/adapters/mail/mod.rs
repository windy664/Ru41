//! 学校邮箱（亿邮 eYou）协议适配：IMAP 收信 + SMTP 发信 + MIME/HTML 处理。
//!
//! **不自己实现协议**：IMAP 用 `async-imap`，SMTP 用 `lettre`，
//! MIME 解析用 `mail-parser`，HTML→Markdown 用 `htmd`（turndown 同源实现）。
//! 本模块只做 Ru41 特有的装配：
//!
//! - TLS（`async-imap` 只管协议，传输层要自己包 `tokio-rustls`）；
//! - 连接 / 登录 / FETCH 的超时；
//! - 本校邮件域过滤（`[mail].domains`，默认 `gzus.edu.cn`）；
//! - 正文渲染优先级：HTML → Markdown；没有 HTML 才回落到纯文本。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use async_imap::Session;
use async_imap::types::NameAttribute;
use futures_util::StreamExt;
use mail_parser::MessageParser;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};

use crate::adapters::chaoxing::im::block_on;
use crate::bootstrap::config::Config;

/// IMAP 的 `INBOX` 名字（协议规定大写）。
const INBOX: &str = "INBOX";

/// 邮箱账号。**不含 Debug**：里面带密码，避免被顺手打进日志。
#[derive(Clone)]
pub struct MailAccount {
    pub user: String,
    password: String,
    pub from_name: Option<String>,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    /// 允许出现在消息接口里的域（小写）。
    pub domains: Vec<String>,
    pub scan_limit: usize,
    pub sent_folder: Option<String>,
    pub timeout: Duration,
}

/// 一个邮件地址（显示名可选）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailAddress {
    pub email: String,
    pub name: Option<String>,
}

impl MailAddress {
    /// 显示名；没有就用地址。
    pub fn display(&self) -> &str {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.email)
    }
}

/// 解析后的一封邮件（内部流转，不进 JSON）。
#[derive(Clone, Debug)]
pub struct MailMessage {
    /// `{文件夹}:{uid}`，同一文件夹内稳定。
    pub id: String,
    pub folder: String,
    pub uid: u32,
    /// Unix 毫秒（优先 Date 头，缺失回落 INTERNALDATE）。
    pub timestamp: i64,
    pub from: Vec<MailAddress>,
    pub to: Vec<MailAddress>,
    pub subject: String,
    /// HTML 转过 Markdown，或原始纯文本；没有正文时为空串。
    pub body_markdown: String,
    pub attachments: Vec<String>,
    /// 己方发出的（来自已发送文件夹）。
    pub outgoing: bool,
}

impl MailAccount {
    /// 测试夹具：不连网，字段都是占位值。
    #[cfg(test)]
    pub fn from_parts_for_tests() -> Self {
        Self {
            user: "me@gzus.edu.cn".to_owned(),
            password: String::new(),
            from_name: None,
            imap_host: "localhost".to_owned(),
            imap_port: 993,
            smtp_host: "localhost".to_owned(),
            smtp_port: 465,
            domains: vec!["gzus.edu.cn".to_owned()],
            scan_limit: 10,
            sent_folder: None,
            timeout: Duration::from_secs(1),
        }
    }

    /// 从 `[mail]` 构造；未启用或缺凭证时返回 `None`（不影响进程启动）。
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        let section = &config.mail;
        if !section.is_enabled() {
            return Ok(None);
        }
        let user = std::env::var(section.user_env())
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                section
                    .user
                    .clone()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            });
        let password = std::env::var(section.password_env())
            .ok()
            .filter(|value| !value.is_empty());
        let (Some(user), Some(password)) = (user, password) else {
            eprintln!(
                "[mail] 未配置账号/客户端独立密码（{} / {}），邮件后端不注册",
                section.user_env(),
                section.password_env()
            );
            return Ok(None);
        };
        Ok(Some(Self {
            user,
            password,
            from_name: section
                .from_name
                .clone()
                .filter(|name| !name.trim().is_empty()),
            imap_host: section.imap_host().to_owned(),
            imap_port: section.imap_port(),
            smtp_host: section.smtp_host().to_owned(),
            smtp_port: section.smtp_port(),
            domains: section.allowed_domains(),
            scan_limit: section.scan_limit(),
            sent_folder: section
                .sent_folder
                .clone()
                .map(|folder| folder.trim().to_owned())
                .filter(|folder| !folder.is_empty()),
            timeout: Duration::from_secs(section.timeout_secs()),
        }))
    }

    /// 拉最近 `scan_limit` 封：收件箱 + 已发送。
    pub fn fetch_recent(&self) -> Result<Vec<MailMessage>> {
        let account = self.clone();
        block_on(async move { account.fetch_recent_async().await })
    }

    /// 发一封纯文本邮件（主题由调用方给，已做过头注入清洗）。
    pub fn send(&self, to: &str, subject: &str, body: &str) -> Result<()> {
        let account = self.clone();
        let to = to.to_owned();
        let subject = subject.to_owned();
        let body = body.to_owned();
        block_on(async move { account.send_async(&to, &subject, &body).await })
    }

    async fn fetch_recent_async(self) -> Result<Vec<MailMessage>> {
        let mut session = self.connect().await?;
        let sent = self.detect_sent_folder(&mut session).await?;
        let mut messages = Vec::new();

        let mut inbox = self.fetch_folder(&mut session, INBOX, false).await?;
        messages.append(&mut inbox);

        if let Some(folder) = sent {
            match self.fetch_folder(&mut session, &folder, true).await {
                Ok(mut batch) => messages.append(&mut batch),
                // 已发送文件夹读不到不该让收件箱也失败。
                Err(error) => eprintln!("[mail] 读取已发送文件夹「{folder}」失败: {error:#}"),
            }
        }
        let _ = session.logout().await;
        Ok(messages)
    }

    async fn connect(&self) -> Result<Session<TlsStream<TcpStream>>> {
        let addr = format!("{}:{}", self.imap_host, self.imap_port);
        let tcp = timeout(self.timeout, TcpStream::connect(&addr))
            .await
            .with_context(|| format!("连接 {addr} 超时"))?
            .with_context(|| format!("连接 {addr} 失败"))?;

        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        // 显式指定 provider：仓库里 rustls 同时被 ring / aws-lc-rs 打开时，
        // `ClientConfig::builder()` 会 panic（无法自动选 provider）。
        let config =
            ClientConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .context("初始化 TLS 配置失败")?
                .with_root_certificates(roots)
                .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(config));
        let server_name = ServerName::try_from(self.imap_host.clone())
            .with_context(|| format!("非法 IMAP 主机名: {}", self.imap_host))?;
        let tls = timeout(self.timeout, connector.connect(server_name, tcp))
            .await
            .context("IMAP TLS 握手超时")?
            .context("IMAP TLS 握手失败")?;

        let mut client = async_imap::Client::new(tls);
        client.read_response().await.context("读取 IMAP 问候失败")?;
        let session = timeout(self.timeout, client.login(&self.user, &self.password))
            .await
            .context("IMAP 登录超时")?
            .map_err(|(error, _)| anyhow!("IMAP 登录失败: {error}"))?;
        Ok(session)
    }

    /// 找已发送文件夹：优先 IMAP LIST 的 `\Sent`，其次名字包含 Sent/已发送。
    async fn detect_sent_folder(
        &self,
        session: &mut Session<TlsStream<TcpStream>>,
    ) -> Result<Option<String>> {
        if let Some(folder) = &self.sent_folder {
            return Ok(Some(folder.clone()));
        }
        let mut stream = session
            .list(None, Some("*"))
            .await
            .context("IMAP LIST 失败")?;
        let mut selectable: Vec<String> = Vec::new();
        let mut sent: Option<String> = None;
        while let Some(name) = stream.next().await {
            let Ok(name) = name else { continue };
            let folder = name.name().to_owned();
            let attrs = name.attributes();
            if sent.is_none() && attrs.iter().any(|attr| matches!(attr, NameAttribute::Sent)) {
                sent = Some(folder.clone());
            }
            if !attrs
                .iter()
                .any(|attr| matches!(attr, NameAttribute::NoSelect))
            {
                selectable.push(folder);
            }
        }
        drop(stream);

        let sent = sent.or_else(|| {
            selectable.into_iter().find(|name| {
                let lower = name.to_lowercase();
                lower.contains("sent") || name.contains("已发送")
            })
        });
        Ok(sent)
    }

    async fn fetch_folder(
        &self,
        session: &mut Session<TlsStream<TcpStream>>,
        folder: &str,
        outgoing: bool,
    ) -> Result<Vec<MailMessage>> {
        let mailbox = timeout(self.timeout, session.select(folder))
            .await
            .with_context(|| format!("SELECT {folder} 超时"))?
            .with_context(|| format!("SELECT {folder} 失败"))?;
        if mailbox.exists == 0 {
            return Ok(Vec::new());
        }
        let start = mailbox
            .exists
            .saturating_sub(u32::try_from(self.scan_limit).unwrap_or(u32::MAX))
            .saturating_add(1);
        let range = format!("{start}:*");
        let mut stream = timeout(
            self.timeout,
            session.fetch(&range, "(UID INTERNALDATE BODY.PEEK[])"),
        )
        .await
        .with_context(|| format!("FETCH {folder} 超时"))?
        .with_context(|| format!("FETCH {folder} 失败"))?;

        let drain = async {
            let mut messages = Vec::new();
            while let Some(item) = stream.next().await {
                let fetch = item.with_context(|| format!("读取 {folder} 的 FETCH 响应失败"))?;
                let (Some(uid), Some(body)) = (fetch.uid, fetch.body()) else {
                    continue;
                };
                let internal = fetch.internal_date().map(|date| date.timestamp());
                if let Some(message) = parse_message(body, folder, uid, outgoing, internal) {
                    messages.push(message);
                }
            }
            Ok::<_, anyhow::Error>(messages)
        };
        // 整段读流单独给更长的时间预算（大邮件/慢链路）。
        let result = timeout(self.timeout.saturating_mul(6), drain)
            .await
            .with_context(|| format!("读取 {folder} 邮件超时"))??;
        Ok(result)
    }

    async fn send_async(self, to: &str, subject: &str, body: &str) -> Result<()> {
        use lettre::message::{Mailbox, header::ContentType};
        use lettre::transport::smtp::authentication::Credentials;
        use lettre::transport::smtp::client::{Tls, TlsParameters};
        use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

        let from: lettre::Address = self
            .user
            .parse()
            .with_context(|| format!("发件地址非法: {}", self.user))?;
        let recipient: lettre::Address =
            to.parse().with_context(|| format!("收件地址非法: {to}"))?;
        let email = lettre::Message::builder()
            .from(Mailbox::new(self.from_name.clone(), from))
            .to(Mailbox::new(None, recipient))
            .subject(sanitize_subject(subject))
            .header(ContentType::TEXT_PLAIN)
            .body(body.to_owned())
            .context("构造邮件失败")?;

        let tls = TlsParameters::new(self.smtp_host.clone())
            .with_context(|| format!("初始化 SMTP TLS 参数失败: {}", self.smtp_host))?;
        let mailer = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&self.smtp_host)
            .port(self.smtp_port)
            .tls(Tls::Wrapper(tls))
            .credentials(Credentials::new(self.user.clone(), self.password.clone()))
            .timeout(Some(self.timeout))
            .build();
        timeout(self.timeout.saturating_mul(2), mailer.send(email))
            .await
            .context("发送邮件超时")?
            .context("发送邮件失败")?;
        Ok(())
    }
}

/// 主题不允许 CR/LF（头注入），并限制长度。
fn sanitize_subject(subject: &str) -> String {
    let subject: String = subject
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect();
    let trimmed = subject.trim();
    if trimmed.is_empty() {
        "（无主题）".to_owned()
    } else {
        trimmed.chars().take(120).collect()
    }
}

fn parse_message(
    raw: &[u8],
    folder: &str,
    uid: u32,
    outgoing: bool,
    internal_date: Option<i64>,
) -> Option<MailMessage> {
    let parsed = MessageParser::new().parse(raw)?;
    let subject = parsed.subject().unwrap_or_default().trim().to_owned();
    let timestamp = parsed
        .date()
        .map(|date| date.to_timestamp())
        .or(internal_date)
        .unwrap_or_default();
    let body_markdown = render_body(&parsed);
    let attachments: Vec<String> = parsed
        .attachments()
        .filter_map(|part| part.attachment_name().map(str::to_owned))
        .collect();
    Some(MailMessage {
        id: format!("{folder}:{uid}"),
        folder: folder.to_owned(),
        uid,
        timestamp: timestamp.saturating_mul(1000),
        from: collect_addresses(parsed.from()),
        to: collect_addresses(parsed.to()),
        subject,
        body_markdown,
        attachments,
        outgoing,
    })
}

/// 正文渲染：HTML 优先转 Markdown，没有 HTML 才用纯文本。
fn render_body(message: &mail_parser::Message<'_>) -> String {
    if let Some(html) = message.body_html(0) {
        match html_to_markdown(html.as_ref()) {
            Ok(markdown) => {
                let markdown = tidy_markdown(&markdown);
                if !markdown.is_empty() {
                    return markdown;
                }
            }
            Err(error) => eprintln!("[mail] HTML 转 Markdown 失败，回落纯文本: {error}"),
        }
    }
    message
        .body_text(0)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// HTML → Markdown，跳过 `head`/`style`/`script`：营销邮件（Springer、HSBC）
/// 会把整段 CSS 放在 `<style>` 里，不跳过就会原样灌进正文。
fn html_to_markdown(html: &str) -> std::io::Result<String> {
    htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "head", "title", "link", "meta"])
        .build()
        .convert(html)
}

/// 收敛空行、去掉行尾空白。
fn tidy_markdown(markdown: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in markdown.lines() {
        let line = line.trim_end();
        if line.is_empty() && lines.last().is_some_and(|last| last.is_empty()) {
            continue;
        }
        lines.push(line);
    }
    lines.join("\n").trim().to_owned()
}

fn collect_addresses(list: Option<mail_parser::AddressList<'_>>) -> Vec<MailAddress> {
    let Some(list) = list else {
        return Vec::new();
    };
    list.mailboxes()
        .filter_map(|mailbox| {
            let email = mailbox.address()?.trim().to_owned();
            if email.is_empty() {
                return None;
            }
            Some(MailAddress {
                email,
                name: mailbox
                    .name()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_html_mail(html: &str) -> Vec<u8> {
        format!(
            concat!(
                "From: 教务处 <jwc@gzus.edu.cn>\r\n",
                "To: 学生 <20230001@gzus.edu.cn>\r\n",
                "Subject: =?UTF-8?B?6YCJ6K++6YCa55+l?=\r\n",
                "Date: Tue, 29 Dec 2026 09:00:00 +0800\r\n",
                "MIME-Version: 1.0\r\n",
                "Content-Type: text/html; charset=utf-8\r\n",
                "Content-Transfer-Encoding: 8bit\r\n",
                "\r\n",
                "{}"
            ),
            html
        )
        .into_bytes()
    }

    #[test]
    fn html_body_becomes_markdown_with_tables_and_links() {
        let html = r#"<html><body>
            <h2>选课通知</h2>
            <p>请在 <a href="https://jwxt.gzus.edu.cn/">教务系统</a> 完成选课。</p>
            <table><thead><tr><th>课程</th><th>时间</th></tr></thead>
            <tbody><tr><td>数据结构</td><td>周一 1-2 节</td></tr></tbody></table>
        </body></html>"#;
        let message = parse_message(&raw_html_mail(html), "INBOX", 7, false, None).unwrap();
        assert_eq!(message.id, "INBOX:7");
        assert_eq!(message.subject, "选课通知");
        assert_eq!(message.from[0].email, "jwc@gzus.edu.cn");
        assert_eq!(message.from[0].display(), "教务处");
        assert!(message.body_markdown.contains("## 选课通知"));
        assert!(
            message
                .body_markdown
                .contains("[教务系统](https://jwxt.gzus.edu.cn/)")
        );
        // htmd 会给表格单元格补空格（对齐），所以只断言列名与内容都在。
        assert!(message.body_markdown.contains("| 课程"));
        assert!(message.body_markdown.contains("| 时间"));
        assert!(message.body_markdown.contains("| 数据结构"));
        assert!(message.body_markdown.contains("周一 1-2 节"));
    }

    #[test]
    fn plain_text_mail_and_attachments_are_kept() {
        let raw = concat!(
            "From: a@gzus.edu.cn\r\n",
            "To: b@gzus.edu.cn\r\n",
            "Subject: 附件测试\r\n",
            "Date: Tue, 29 Dec 2026 09:00:00 +0800\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n",
            "\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "正文在这里\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf; name=\"通知.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"通知.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "aGVsbG8=\r\n",
            "--b1--\r\n"
        );
        let message =
            parse_message(raw.as_bytes(), "INBOX", 9, false, Some(1_800_000_000)).unwrap();
        assert_eq!(message.body_markdown, "正文在这里");
        assert_eq!(message.attachments, vec!["通知.pdf".to_owned()]);
        // Date 头优先于 INTERNALDATE。
        assert_eq!(message.timestamp, 1_798_506_000_000);
    }

    #[test]
    fn missing_date_falls_back_to_internal_date() {
        let raw = concat!(
            "From: a@gzus.edu.cn\r\n",
            "Subject: 无日期\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "x\r\n"
        );
        let message =
            parse_message(raw.as_bytes(), "INBOX", 1, false, Some(1_700_000_000)).unwrap();
        assert_eq!(message.timestamp, 1_700_000_000_000);
    }

    #[test]
    fn style_and_script_are_not_leaked_into_markdown() {
        let html = r#"<html><head><style>body{margin:0}</style><title>x</title></head>
            <body><script>var a=1;</script><p>正文只有这一句</p></body></html>"#;
        let message = parse_message(&raw_html_mail(html), "INBOX", 11, false, None).unwrap();
        assert_eq!(message.body_markdown, "正文只有这一句");
        assert!(!message.body_markdown.contains("margin"));
        assert!(!message.body_markdown.contains("var a"));
    }

    #[test]
    fn tidy_markdown_collapses_blank_runs() {
        assert_eq!(tidy_markdown("a\n\n\n\nb   \n\n"), "a\n\nb");
    }

    #[test]
    fn subject_is_sanitized_against_header_injection() {
        assert_eq!(sanitize_subject("你好\r\nBcc: evil@x"), "你好  Bcc: evil@x");
        assert_eq!(sanitize_subject("   "), "（无主题）");
        assert_eq!(sanitize_subject(&"字".repeat(200)).chars().count(), 120);
    }

    #[test]
    fn accounts_without_credentials_are_not_registered() {
        let config: crate::bootstrap::config::Config = toml::from_str("").unwrap();
        // 环境里没有 RU41_MAIL_USER / RU41_MAIL_PASSWORD 时应返回 None。
        if std::env::var("RU41_MAIL_USER").is_err() && std::env::var("RU41_MAIL_PASSWORD").is_err()
        {
            assert!(MailAccount::from_config(&config).unwrap().is_none());
        }
    }
}
