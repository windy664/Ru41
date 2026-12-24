//! 环信（Easemob）WebSocket：群文本消息发送 / 撤回。
//!
//! 学习通的群聊底层是环信。发送/撤回**没有 REST**，只能在 WebSocket 长连接里发
//! protobuf 帧（2026-12 实测，见 `docs/chaoxing-mobile-recon.md`）。
//!
//! 协议要点：
//! - 连接 `wss://im-api-vip6-v2.easemob.com/ws/<000-999>/<8hex>/websocket`；
//! - 登录用学习通 WebIM 的登录帧（token 是 `hxToken` 加 `$t$` 前缀）；
//! - **所有帧都以 `["<base64>"]` 文本发送**（裸 base64 会被服务端断开）；
//! - 发群消息前要先发一条 presence（`field9.field3 = {群id, conference.easemob.com}`）；
//! - 发送回执 `field9 = {2: 客户端消息 id, 3: 服务端消息 id, 8: 毫秒时间戳}`；
//! - 撤回要连发两帧：`type=6` 的命令帧 + `REVOKE_FLAG` 消息帧。

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use std::future::Future;
use tokio::net::TcpStream;
use tokio::time::{Duration, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const APP_KEY: &str = "cx-dev#cxstudy";
const DOMAIN: &str = "conference.easemob.com";
const WS_ROOT: &str = "wss://im-api-vip6-v2.easemob.com/ws";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 在同步适配器里跑 WebSocket 异步任务。
///
/// 已经在 tokio runtime 里时不能直接 `block_on`，改到独立线程跑一个新的
/// current-thread runtime；否则直接在本线程建 runtime。
pub fn block_on<F, T>(future: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(future),
                Err(err) => Err(anyhow::Error::new(err)),
            };
            let _ = tx.send(result);
        });
        rx.recv().context("环信 WebSocket 线程中断")?
    } else {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("创建环信 WebSocket runtime 失败")?;
        runtime.block_on(future)
    }
}

/// 发送成功后的服务端消息 id 与毫秒时间戳。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentMessage {
    pub id: String,
    pub timestamp: i64,
}

/// 发一条群文本消息。`encrypt_str` 来自 WebIM 的 `getEncryptStrList`。
pub async fn send_text(
    uid: &str,
    hx_token: &str,
    encrypt_str: &str,
    em_group_id: &str,
    text: &str,
) -> Result<SentMessage> {
    ensure!(!text.trim().is_empty(), "消息内容不能为空");
    let client_id = random_id();
    let mut ws = open_session(uid, hx_token).await?;
    join_group(&mut ws, em_group_id).await?;
    let frame = message_frame(uid, em_group_id, encrypt_str, text, client_id);
    ws.send(Message::Text(wrap(&frame).into()))
        .await
        .context("发送群消息帧失败")?;
    let sent = wait_send_ack(&mut ws, client_id).await?;
    let _ = ws.close(None).await;
    Ok(sent)
}

/// 撤回一条群消息。需要目标消息的**服务端 id** 与它的毫秒时间戳。
pub async fn recall(
    uid: &str,
    hx_token: &str,
    encrypt_str: &str,
    em_group_id: &str,
    target_id: &str,
    target_timestamp: i64,
) -> Result<()> {
    ensure!(!target_id.trim().is_empty(), "消息 id 不能为空");
    let target_num: u64 = target_id.parse().context("消息 id 不是数字")?;
    let mut ws = open_session(uid, hx_token).await?;
    join_group(&mut ws, em_group_id).await?;
    let cmd = recall_cmd_frame(
        uid,
        em_group_id,
        target_num,
        target_id,
        target_timestamp,
        random_id(),
    );
    ws.send(Message::Text(wrap(&cmd).into()))
        .await
        .context("发送撤回命令帧失败")?;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let flag = recall_flag_frame(
        uid,
        em_group_id,
        encrypt_str,
        target_id,
        target_timestamp,
        random_id(),
    );
    ws.send(Message::Text(wrap(&flag).into()))
        .await
        .context("发送撤回标记帧失败")?;
    // 两帧各自有回执；收齐或等到 2 秒，再关闭连接。
    tokio::time::sleep(Duration::from_millis(300)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut acks = 0;
    while acks < 2 && tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(800), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if text.starts_with("a[") {
                    acks += 1;
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                bail!("撤回时环信连接被服务端关闭");
            }
            Ok(Some(Ok(_))) | Err(_) => {}
            Ok(Some(Err(err))) => return Err(err).context("撤回时读取环信帧失败"),
        }
    }
    let _ = ws.close(None).await;
    Ok(())
}

async fn open_session(uid: &str, hx_token: &str) -> Result<Ws> {
    let resource = format!("webim_web_{}-{}", uuid_like(), uid);
    let url = format!(
        "{WS_ROOT}/{:03}/{}/websocket",
        rand::random::<u16>() % 1000,
        hex(8)
    );
    let (mut ws, _) = connect_async(&url)
        .await
        .context("连接环信 WebSocket 失败")?;
    let login = login_frame(uid, hx_token, &resource);
    ws.send(Message::Text(wrap(&login).into()))
        .await
        .context("发送环信登录帧失败")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        ensure!(!remaining.is_zero(), "环信登录超时");
        match timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if text.starts_with("a[") {
                    return Ok(ws);
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                bail!("环信登录被服务端拒绝（连接已关闭）");
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(err))) => return Err(err).context("读取环信登录响应失败"),
            Err(_) => bail!("环信登录超时"),
        }
    }
}

async fn join_group(ws: &mut Ws, em_group_id: &str) -> Result<()> {
    let frame = join_frame(em_group_id);
    ws.send(Message::Text(wrap(&frame).into()))
        .await
        .context("发送群 presence 失败")?;
    // presence 回执很快；等一小会儿再发消息，避免服务端还没把连接挂进群。
    let _ = timeout(Duration::from_secs(2), ws.next()).await;
    Ok(())
}

async fn wait_send_ack(ws: &mut Ws, client_id: u64) -> Result<SentMessage> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        ensure!(!remaining.is_zero(), "等待环信发送回执超时");
        match timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Some(sent) = parse_send_ack(&text, client_id) {
                    return Ok(sent);
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                bail!("发送消息时环信连接被服务端关闭");
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(err))) => return Err(err).context("发送消息时读取环信帧失败"),
            Err(_) => bail!("等待环信发送回执超时"),
        }
    }
}

/// 解析发送回执：`field9 = {2: 客户端 id, 3: 服务端 id, 8: 毫秒时间戳}`。
fn parse_send_ack(frame: &str, client_id: u64) -> Option<SentMessage> {
    let bytes = unwrap_ack(frame)?;
    let top = parse_fields(&bytes)?;
    let meta = top
        .iter()
        .find(|(field, _)| *field == 9)
        .and_then(|(_, value)| value.as_bytes())?;
    let fields = parse_fields(meta)?;
    let get = |target: u64| {
        fields.iter().find_map(|(field, value)| {
            (*field == target)
                .then(|| value.as_varint().map(|v| v.to_string()))
                .flatten()
        })
    };
    if get(2).as_deref() != Some(&client_id.to_string()) {
        return None;
    }
    let id = get(3)?;
    let timestamp = fields
        .iter()
        .find_map(|(field, value)| (*field == 8).then(|| value.as_varint()).flatten())?;
    Some(SentMessage {
        id,
        timestamp: timestamp as i64,
    })
}

/// 从 `a["<base64>"]` 里解出 protobuf 字节。
fn unwrap_ack(frame: &str) -> Option<Vec<u8>> {
    let rest = frame.strip_prefix("a")?;
    let list: Vec<String> = serde_json::from_str(rest).ok()?;
    let first = list.first()?;
    base64::engine::general_purpose::STANDARD.decode(first).ok()
}

#[derive(Clone, Copy, Debug)]
enum FieldValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

impl<'a> FieldValue<'a> {
    fn as_varint(self) -> Option<u64> {
        match self {
            Self::Varint(v) => Some(v),
            Self::Bytes(_) => None,
        }
    }

    fn as_bytes(self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(v) => Some(v),
            Self::Varint(_) => None,
        }
    }
}

fn parse_fields(bytes: &[u8]) -> Option<Vec<(u64, FieldValue<'_>)>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 7;
        let value = match wire {
            0 => FieldValue::Varint(read_varint(bytes, &mut pos)?),
            2 => {
                let len = usize::try_from(read_varint(bytes, &mut pos)?).ok()?;
                if pos + len > bytes.len() {
                    return None;
                }
                let slice = &bytes[pos..pos + len];
                pos += len;
                FieldValue::Bytes(slice)
            }
            1 => {
                pos += 8;
                continue;
            }
            5 => {
                pos += 4;
                continue;
            }
            _ => return None,
        };
        if pos > bytes.len() {
            return None;
        }
        out.push((field, value));
    }
    Some(out)
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    while *pos < bytes.len() {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

fn login_frame(uid: &str, hx_token: &str, resource: &str) -> Vec<u8> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut meta = Vec::new();
    meta.extend(num(1, 16));
    meta.extend(bytes(2, b"4.27.0.1"));
    meta.extend(num(5, 0));
    meta.extend(num(6, 0));
    meta.extend(bytes(9, resource.as_bytes()));
    meta.extend(bytes(12, resource.as_bytes()));
    meta.extend(bytes(13, resource.as_bytes()));
    meta.extend(bytes(17, b"v5.2"));
    let token = serde_json::json!({ "token": format!("$t${hx_token}") });
    meta.extend(bytes(18, token.to_string().as_bytes()));
    meta.extend(bytes(20, format!("{now}:").as_bytes()));
    meta.extend(bytes(22, &[2]));

    let client = message(&[
        bytes(1, APP_KEY.as_bytes()),
        bytes(2, uid.as_bytes()),
        bytes(3, b"easemob.com"),
        bytes(4, resource.as_bytes()),
    ]);

    let mut out = Vec::new();
    out.extend(num(1, 0));
    out.extend(bytes(2, &client));
    out.extend(num(8, 3));
    out.extend(bytes(9, &meta));
    out.extend(num(10, 0));
    out.extend(num(11, 0));
    out.extend(num(20, frame_timestamp()));
    out
}

fn join_frame(em_group_id: &str) -> Vec<u8> {
    let target = message(&[
        bytes(2, em_group_id.as_bytes()),
        bytes(3, DOMAIN.as_bytes()),
    ]);
    let meta = bytes(3, &target);
    let mut out = Vec::new();
    out.extend(num(1, 0));
    out.extend(num(8, 0));
    out.extend(bytes(9, &meta));
    out.extend(num(11, 0));
    out.extend(num(20, frame_timestamp()));
    out
}

fn message_frame(
    uid: &str,
    em_group_id: &str,
    encrypt_str: &str,
    text: &str,
    client_id: u64,
) -> Vec<u8> {
    let content = message(&[num(1, 0), bytes(2, text.as_bytes())]);
    let from = message(&[bytes(2, uid.as_bytes())]);
    let to = message(&[bytes(2, em_group_id.as_bytes())]);
    let kv = message(&[
        bytes(1, b"encryptStr"),
        num(2, 7),
        bytes(6, encrypt_str.as_bytes()),
    ]);
    let body = message(&[
        num(1, 2),
        bytes(2, &from),
        bytes(3, &to),
        bytes(4, &content),
        bytes(5, &kv),
        num(7, 0),
    ]);
    let inner = message(&[
        num(1, client_id),
        bytes(3, &muc(em_group_id)),
        num(5, 1),
        bytes(6, &body),
        num(7, 0),
    ]);
    let mut out = Vec::new();
    out.extend(num(1, 0));
    out.extend(num(8, 0));
    out.extend(bytes(9, &message(&[bytes(1, &inner)])));
    out.extend(num(11, 0));
    out.extend(num(20, frame_timestamp()));
    out
}

fn recall_cmd_frame(
    uid: &str,
    em_group_id: &str,
    target_num: u64,
    target_id: &str,
    target_timestamp: i64,
    client_id: u64,
) -> Vec<u8> {
    let from = message(&[bytes(2, uid.as_bytes())]);
    let to = message(&[bytes(2, em_group_id.as_bytes())]);
    let body = message(&[
        num(1, 6),
        bytes(2, &from),
        bytes(3, &to),
        bytes(4, &[]),
        num(6, target_num),
    ]);
    let ext = serde_json::json!({
        "msgId": target_id,
        "msgId_from": uid,
        "msgId_time": target_timestamp.to_string(),
    });
    let ext = message(&[
        bytes(1, b"recallMessageExtensionInfo"),
        num(2, 7),
        bytes(6, ext.to_string().as_bytes()),
    ]);
    let inner = message(&[
        num(1, client_id),
        bytes(3, &muc(em_group_id)),
        num(5, 1),
        bytes(6, &body),
        num(7, 0),
        bytes(8, &ext),
    ]);
    let mut out = Vec::new();
    out.extend(num(1, 0));
    out.extend(num(8, 0));
    out.extend(bytes(9, &message(&[bytes(1, &inner)])));
    out.extend(num(11, 0));
    out.extend(num(20, frame_timestamp()));
    out
}

fn recall_flag_frame(
    uid: &str,
    em_group_id: &str,
    encrypt_str: &str,
    target_id: &str,
    target_timestamp: i64,
    client_id: u64,
) -> Vec<u8> {
    let from = message(&[bytes(2, uid.as_bytes())]);
    let to = message(&[bytes(2, em_group_id.as_bytes())]);
    let content = message(&[num(1, 6), bytes(10, b"REVOKE_FLAG")]);
    let mut body = Vec::new();
    body.extend(num(1, 2));
    body.extend(bytes(2, &from));
    body.extend(bytes(3, &to));
    body.extend(bytes(4, &content));
    for (name, value) in [
        ("msgId", target_id.to_owned()),
        ("msgId_from", uid.to_owned()),
        ("msgId_time", target_timestamp.to_string()),
        ("encryptStr", encrypt_str.to_owned()),
    ] {
        let kv = message(&[
            bytes(1, name.as_bytes()),
            num(2, 7),
            bytes(6, value.as_bytes()),
        ]);
        body.extend(bytes(5, &kv));
    }
    let inner = message(&[
        num(1, client_id),
        bytes(3, &muc(em_group_id)),
        num(5, 1),
        bytes(6, &body),
        num(7, 0),
    ]);
    let mut out = Vec::new();
    out.extend(num(1, 0));
    out.extend(num(8, 0));
    out.extend(bytes(9, &message(&[bytes(1, &inner)])));
    out.extend(num(11, 0));
    out.extend(num(20, frame_timestamp()));
    out
}

fn muc(em_group_id: &str) -> Vec<u8> {
    message(&[
        bytes(1, APP_KEY.as_bytes()),
        bytes(2, em_group_id.as_bytes()),
        bytes(3, DOMAIN.as_bytes()),
    ])
}

fn wrap(frame: &[u8]) -> String {
    format!(
        "[\"{}\"]",
        base64::engine::general_purpose::STANDARD.encode(frame)
    )
}

/// 帧序号：毫秒时间戳左移 22 位（低位固定 4096），与 WebIM 一致。
fn frame_timestamp() -> u64 {
    ((chrono::Utc::now().timestamp_millis() as u64) << 22) | 4096
}

fn random_id() -> u64 {
    rand::random::<u64>() % 1_000_000_000_000
}

fn hex(len: usize) -> String {
    (0..len)
        .map(|_| char::from_digit(rand::random::<u32>() % 16, 16).unwrap_or('0'))
        .collect()
}

fn uuid_like() -> String {
    format!("{}-{}-{}-{}-{}", hex(8), hex(4), hex(4), hex(4), hex(12))
}

fn message(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.iter().flatten().copied().collect()
}

fn num(field: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    put_varint(&mut out, field << 3);
    put_varint(&mut out, value);
    out
}

fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    put_varint(&mut out, (field << 3) | 2);
    put_varint(&mut out, value.len() as u64);
    out.extend_from_slice(value);
    out
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_send_ack() {
        // 实测回执：client=636558846568, server=1634453512551144628, ts=1798115663462
        let frame = "a[\"CABAAEocCgIIABDo1PSuwxIYtLmAzPXZr9cWQOa8rsCqNA==\"]";
        let sent = parse_send_ack(frame, 636558846568).expect("ack");
        assert_eq!(sent.id, "1634453512551144628");
        assert_eq!(sent.timestamp, 1798115663462);
    }

    #[test]
    fn ignores_ack_for_other_client_id() {
        let frame = "a[\"CABAAEocCgIIABDo1PSuwxIYtLmAzPXZr9cWQOa8rsCqNA==\"]";
        assert!(parse_send_ack(frame, 1).is_none());
    }

    #[test]
    fn wraps_frame_as_json_string_array() {
        let wrapped = wrap(&[1, 2, 3]);
        assert!(wrapped.starts_with("[\"") && wrapped.ends_with("\"]"));
        let list: Vec<String> = serde_json::from_str(&wrapped).unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&list[0])
                .unwrap(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn login_frame_contains_token_and_resource() {
        let frame = login_frame("423706177", "TOKEN", "webim_web_x-423706177");
        let text = String::from_utf8_lossy(&frame);
        assert!(text.contains("$t$TOKEN"));
        assert!(text.contains("webim_web_x-423706177"));
    }
}
