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
use crate::ports::messaging::{MEDIA_MAX_BYTES, MediaPayload};

/// IMAP 的 `INBOX` 名字（协议规定大写）。
const INBOX: &str = "INBOX";

/// 群发邮件的尾部声明标记；这一段（含后面的落款部门清单）不进正文。
const GROUP_MAIL_MARKER: &str = "该邮件为群发邮件";

/// 内部附件的媒体引用前缀（不暴露上游 HTTP 直链，下载仍走 IMAP）。
const MEDIA_URL_PREFIX: &str = "mail://";

/// 邮箱账号。**不含 Debug**：里面带密码，避免被顺手打进日志。
#[derive(Clone)]
pub struct MailAccount {
    pub user: String,
    /// 密码来源：优先读文件（自动化改完即时生效），其次环境变量。
    password: MailPassword,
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

/// 密码从哪里取。每次连接都重新解析：自动改密写文件后，
/// 正在跑的 serve 不用重启就能用上新密码。
#[derive(Clone, Debug)]
enum MailPassword {
    #[cfg(test)]
    Value(String),
    Env(String),
    File(std::path::PathBuf),
}

impl MailPassword {
    fn resolve(&self) -> Result<String> {
        #[cfg(test)]
        if let Self::Value(value) = self {
            return Ok(value.clone());
        }
        // 自动改密写文件后必须**不重启**就生效：环境变量来源也动态让位给文件。
        let auto = password_file_path();
        if let Ok(value) = std::fs::read_to_string(&auto)
            && !value.trim().is_empty()
        {
            return Ok(value.trim().to_owned());
        }
        let value = match self {
            #[cfg(test)]
            Self::Value(value) => value.clone(),
            Self::Env(name) => {
                std::env::var(name).with_context(|| format!("读取邮箱密码环境变量 {name} 失败"))?
            }
            Self::File(path) => std::fs::read_to_string(path)
                .with_context(|| format!("读取邮箱密码文件 {} 失败", path.display()))?,
        };
        let value = value.trim().to_owned();
        anyhow::ensure!(!value.is_empty(), "邮箱密码为空");
        Ok(value)
    }
}

/// 自动改密写入的密码文件位置（`$RU41_HOME/data/mail/password.txt`）。
pub fn password_file_path() -> std::path::PathBuf {
    Config::resolve_data_dir().join("mail/password.txt")
}

/// 原子写入密码文件（0600）。
pub fn save_password_to_file(password: &str) -> Result<std::path::PathBuf> {
    use std::io::Write;
    let password = password.trim();
    anyhow::ensure!(!password.is_empty(), "拒绝写入空密码");
    let path = password_file_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("创建目录 {} 失败", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("写入 {} 失败", tmp.display()))?;
        file.write_all(password.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("替换 {} 失败", path.display()))?;
    Ok(path)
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

/// 解析后的一个附件（内部流转，不进 JSON）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailAttachment {
    /// 附件文件名（`Content-Disposition: filename`，其次 Content-Type 的 name）。
    pub name: String,
    /// MIME；邮件里缺 Content-Type 时为 `None`。
    pub mime: Option<String>,
    /// 解码后的字节数（不落内存，`decoded_len` 算的）。
    pub size: u64,
    /// 该附件在 `Message::attachments()` 里的序号，下载时按同一序号取。
    pub index: usize,
}

impl MailAttachment {
    /// 附件的不透明媒体引用：`mail://{文件夹}/{uid}/{index}`。
    /// 前端永远看不到它，只经 `MediaRegistry` 的 `m_<hash>` token 取字节。
    pub fn media_url(&self, folder: &str, uid: u32) -> String {
        format!("{MEDIA_URL_PREFIX}{folder}/{uid}/{}", self.index)
    }
}

/// 反解 [`MailAttachment::media_url`]：`(文件夹, uid, 附件序号)`。
pub fn parse_media_url(url: &str) -> Option<(String, u32, usize)> {
    let rest = url.strip_prefix(MEDIA_URL_PREFIX)?;
    let (rest, index) = rest.rsplit_once('/')?;
    let (folder, uid) = rest.rsplit_once('/')?;
    if folder.is_empty() {
        return None;
    }
    Some((folder.to_owned(), uid.parse().ok()?, index.parse().ok()?))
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
    pub attachments: Vec<MailAttachment>,
    /// 发件人公布的 PQC 公钥（`X-Ru41-Pubkey`，base64url JSON）。
    pub pubkey: Option<String>,
    /// 己方发出的（来自已发送文件夹）。
    pub outgoing: bool,
}

impl MailAccount {
    /// 测试夹具：不连网，字段都是占位值。
    #[cfg(test)]
    pub fn from_parts_for_tests() -> Self {
        Self {
            user: "me@gzus.edu.cn".to_owned(),
            password: MailPassword::Value(String::new()),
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
    /// 密码顺序：`data/mail/password.txt`（自动改密写入）→ 环境变量。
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
        let password_file = password_file_path();
        let file_ready = std::fs::read_to_string(&password_file)
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        let env_ready = std::env::var(section.password_env())
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        let password = if file_ready {
            MailPassword::File(password_file)
        } else if env_ready {
            MailPassword::Env(section.password_env().to_owned())
        } else {
            eprintln!(
                "[mail] 未配置账号/密码（{} 或 {}），邮件后端不注册",
                section.password_env(),
                password_file_path().display()
            );
            return Ok(None);
        };
        let Some(user) = user else {
            eprintln!(
                "[mail] 未配置账号（{}），邮件后端不注册",
                section.user_env()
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
    pub fn send(&self, to: &str, subject: &str, body: &str, pubkey: Option<&str>) -> Result<()> {
        let account = self.clone();
        let to = to.to_owned();
        let subject = subject.to_owned();
        let body = body.to_owned();
        let pubkey = pubkey.map(str::to_owned);
        block_on(async move { account.send_async(&to, &subject, &body, pubkey).await })
    }

    /// 当前解析到的密码（环境变量或密码文件）。
    pub fn current_password(&self) -> Result<String> {
        self.password.resolve()
    }

    /// 用给定密码试一次 IMAP 登录（不改配置、不读信）。
    pub fn probe_password(&self, password: &str) -> Result<()> {
        let account = self.clone();
        let password = password.to_owned();
        block_on(async move { account.probe_password_async(&password).await })
    }

    /// 按 UID 取一封邮件，下载其中第 `index` 个附件（媒体代理用，不走缓存）。
    pub fn fetch_attachment(&self, folder: &str, uid: u32, index: usize) -> Result<MediaPayload> {
        let account = self.clone();
        let folder = folder.to_owned();
        block_on(async move { account.fetch_attachment_async(&folder, uid, index).await })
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
        let password = self.password.resolve()?;
        self.connect_with_password(&password).await
    }

    async fn connect_with_password(&self, password: &str) -> Result<Session<TlsStream<TcpStream>>> {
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
        let session = timeout(self.timeout, client.login(&self.user, password))
            .await
            .context("IMAP 登录超时")?
            .map_err(|(error, _)| anyhow!("IMAP 登录失败: {error}"))?;
        Ok(session)
    }

    async fn probe_password_async(&self, password: &str) -> Result<()> {
        let mut session = self.connect_with_password(password).await?;
        let _ = session.logout().await;
        Ok(())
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

    /// 取附件字节：选文件夹 → `UID FETCH` 整封 → 按序号取解码后的部分。
    async fn fetch_attachment_async(
        self,
        folder: &str,
        uid: u32,
        index: usize,
    ) -> Result<MediaPayload> {
        let mut session = self.connect().await?;
        timeout(self.timeout, session.select(folder))
            .await
            .with_context(|| format!("SELECT {folder} 超时"))?
            .with_context(|| format!("SELECT {folder} 失败"))?;
        let mut stream = timeout(
            self.timeout,
            session.uid_fetch(uid.to_string(), "(UID BODY.PEEK[])"),
        )
        .await
        .with_context(|| format!("UID FETCH {folder}:{uid} 超时"))?
        .with_context(|| format!("UID FETCH {folder}:{uid} 失败"))?;

        let drain = async {
            let mut raw: Option<Vec<u8>> = None;
            while let Some(item) = stream.next().await {
                let fetch =
                    item.with_context(|| format!("读取 {folder}:{uid} 的 FETCH 响应失败"))?;
                if let Some(body) = fetch.body() {
                    raw = Some(body.to_vec());
                    break;
                }
            }
            raw.ok_or_else(|| anyhow!("{folder}:{uid} 已不存在（可能被删除或移动）"))
        };
        let raw = timeout(self.timeout.saturating_mul(6), drain)
            .await
            .with_context(|| format!("下载 {folder}:{uid} 附件超时"))??;
        drop(stream);
        let _ = session.logout().await;

        let parsed = MessageParser::new()
            .parse(raw.as_slice())
            .ok_or_else(|| anyhow!("{folder}:{uid} MIME 解析失败"))?;
        let part = parsed
            .attachments()
            .nth(index)
            .ok_or_else(|| anyhow!("{folder}:{uid} 没有第 {index} 个附件"))?;
        if part.decoded_len() > MEDIA_MAX_BYTES {
            return Err(anyhow!(
                "附件超过 {} MB 上限",
                MEDIA_MAX_BYTES / 1024 / 1024
            ));
        }
        let bytes = part.decoded().into_owned();
        Ok(MediaPayload {
            content_type: part_mime(&part).unwrap_or_else(|| "application/octet-stream".to_owned()),
            bytes,
        })
    }

    async fn send_async(
        self,
        to: &str,
        subject: &str,
        body: &str,
        pubkey: Option<String>,
    ) -> Result<()> {
        use lettre::message::{
            Mailbox,
            header::{ContentType, HeaderName, HeaderValue},
        };
        use lettre::transport::smtp::authentication::Credentials;
        use lettre::transport::smtp::client::{Tls, TlsParameters};
        use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

        let from: lettre::Address = self
            .user
            .parse()
            .with_context(|| format!("发件地址非法: {}", self.user))?;
        let recipient: lettre::Address =
            to.parse().with_context(|| format!("收件地址非法: {to}"))?;
        let mut builder = lettre::Message::builder()
            .from(Mailbox::new(self.from_name.clone(), from))
            .to(Mailbox::new(None, recipient))
            .subject(sanitize_subject(subject))
            .header(ContentType::TEXT_PLAIN);
        if let Some(pubkey) = pubkey {
            builder = builder.raw_header(HeaderValue::new(
                HeaderName::new_from_ascii_str("X-Ru41-Pubkey"),
                pubkey,
            ));
        }
        let email = builder.body(body.to_owned()).context("构造邮件失败")?;

        let tls = TlsParameters::new(self.smtp_host.clone())
            .with_context(|| format!("初始化 SMTP TLS 参数失败: {}", self.smtp_host))?;
        let password = self.password.resolve()?;
        let mailer = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&self.smtp_host)
            .port(self.smtp_port)
            .tls(Tls::Wrapper(tls))
            .credentials(Credentials::new(self.user.clone(), password))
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
    let pubkey = parsed
        .headers()
        .value("X-Ru41-Pubkey")
        .and_then(|value| value.as_text())
        .map(str::to_owned);
    let attachments: Vec<MailAttachment> = parsed
        .attachments()
        .enumerate()
        .filter_map(|(index, part)| {
            let name = part.attachment_name()?.trim().to_owned();
            if name.is_empty() {
                return None;
            }
            Some(MailAttachment {
                name,
                mime: part_mime(&part),
                size: u64::try_from(part.decoded_len()).unwrap_or(u64::MAX),
                index,
            })
        })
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
        pubkey,
        outgoing,
    })
}

/// 附件的 `type/subtype`（缺 subtype 时只给 type）。
fn part_mime(part: &mail_parser::MessagePart<'_>) -> Option<String> {
    part.content_type().map(|ctype| match ctype.subtype() {
        Some(subtype) => format!("{}/{}", ctype.ctype(), subtype),
        None => ctype.ctype().to_owned(),
    })
}

/// 正文渲染：HTML 优先转 Markdown，没有 HTML 才用纯文本。
/// 两条路径都去掉群发邮件尾部声明（含后面的落款部门清单）。
fn render_body(message: &mail_parser::Message<'_>) -> String {
    if let Some(html) = message.body_html(0) {
        match html_to_markdown(html.as_ref()) {
            Ok(markdown) => {
                let markdown = strip_group_mail_footer(&tidy_markdown(&markdown));
                if !markdown.is_empty() {
                    return markdown;
                }
            }
            Err(error) => eprintln!("[mail] HTML 转 Markdown 失败，回落纯文本: {error}"),
        }
    }
    let text = message
        .body_text(0)
        .map(|text| tidy_markdown(text.as_ref()))
        .unwrap_or_default();
    strip_group_mail_footer(&text)
}

/// 去掉「该邮件为群发邮件，若有疑问请直接与落款部门联系：」及其后的
/// 部门/邮箱清单——它们是群发模板的落款，不是正文内容。
/// 只处理尾部声明：命中标记后整段截断，并把紧邻的分隔线一起丢掉。
fn strip_group_mail_footer(body: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut found = false;
    for line in body.lines() {
        if found {
            continue;
        }
        if line.contains(GROUP_MAIL_MARKER) {
            found = true;
            // 连同紧邻的空行/分隔线（HTML 的 <hr> → `* * *`）一起丢掉。
            while kept
                .last()
                .is_some_and(|last| last.trim().is_empty() || is_separator_line(last))
            {
                kept.pop();
            }
            continue;
        }
        kept.push(line);
    }
    kept.join("\n").trim().to_owned()
}

/// `----` / `====` / `***` / `* * *`（Markdown 的 hr）这类纯分隔线。
fn is_separator_line(line: &str) -> bool {
    let compact: String = line
        .trim()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    !compact.is_empty()
        && compact
            .chars()
            .all(|ch| matches!(ch, '-' | '—' | '=' | '_' | '*' | '·'))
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
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].name, "通知.pdf");
        assert_eq!(
            message.attachments[0].mime.as_deref(),
            Some("application/pdf")
        );
        assert_eq!(message.attachments[0].size, 5);
        assert_eq!(message.attachments[0].index, 0);
        // Date 头优先于 INTERNALDATE。
        assert_eq!(message.timestamp, 1_798_506_000_000);
    }

    #[test]
    fn group_mail_footer_is_stripped_from_plain_body() {
        let raw = concat!(
            "From: postmaster@mail.seig.edu.cn\r\n",
            "To: b@gzus.edu.cn\r\n",
            "Subject: 通知\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "请各班提交材料。\r\n",
            "\r\n",
            "----------------该邮件为群发邮件，若有疑问请直接与落款部门联系：\r\n",
            "教务处：teach@mail.seig.edu.cn\r\n",
            "财务处：finance@mail.seig.edu.cn\r\n",
            "学生处：studentadmin@mail.seig.edu.cn\r\n"
        );
        let message = parse_message(raw.as_bytes(), "INBOX", 3, false, None).unwrap();
        assert_eq!(message.body_markdown, "请各班提交材料。");
        assert!(!message.body_markdown.contains("群发邮件"));
        assert!(!message.body_markdown.contains("finance@mail.seig.edu.cn"));
    }

    #[test]
    fn group_mail_footer_is_stripped_from_html_body() {
        let html = r#"<html><body>
            <p>请各班提交材料。</p>
            <hr>
            <p>该邮件为群发邮件，若有疑问请直接与落款部门联系：<br>
            教务处：teach@mail.seig.edu.cn</p>
        </body></html>"#;
        let message = parse_message(&raw_html_mail(html), "INBOX", 4, false, None).unwrap();
        assert_eq!(message.body_markdown, "请各班提交材料。");
        assert!(!message.body_markdown.contains("落款部门"));
    }

    #[test]
    fn body_without_group_declaration_is_unchanged() {
        assert_eq!(
            strip_group_mail_footer("第一行\n\n第二行\n"),
            "第一行\n\n第二行"
        );
        assert_eq!(strip_group_mail_footer(""), "");
    }

    #[test]
    fn attachment_media_url_roundtrips() {
        let attachment = MailAttachment {
            name: "图.png".to_owned(),
            mime: Some("image/png".to_owned()),
            size: 12,
            index: 2,
        };
        let url = attachment.media_url("已发送", 417);
        assert_eq!(url, "mail://已发送/417/2");
        assert_eq!(parse_media_url(&url), Some(("已发送".to_owned(), 417, 2)));
        // 文件夹名带斜杠也能反解（uid / index 固定在末尾）。
        assert_eq!(
            parse_media_url("mail://INBOX/Sub/9/0"),
            Some(("INBOX/Sub".to_owned(), 9, 0))
        );
        assert_eq!(parse_media_url("https://x/a"), None);
        assert_eq!(parse_media_url("mail://INBOX/abc/0"), None);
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
