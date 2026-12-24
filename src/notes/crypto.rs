//! 与 tools/chaoxing-notes 兼容的加密/编码层。
//! - 正文：AES-256-GCM + 可选 gzip，可输出 base64 (`RU41ENC1:`) 或 GBK 乱码 (`锟斤`)
//! - 名称：HMAC 派生 nonce 的确定性加密 + GBK 乱码 (`锟名`)
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use encoding_rs::GBK;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::OnceLock;

const MAGIC_B64: &str = "RU41ENC1:";
const MAGIC_CJK: &str = "锟斤";
const MAGIC_NAME: &str = "锟名";

type HmacSha256 = Hmac<Sha256>;

pub fn key_path() -> PathBuf {
    if let Ok(p) = std::env::var("CXNOTES_KEY_FILE") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/ru41/chaoxing-notes.key")
}

pub fn load_key() -> Result<[u8; 32]> {
    let raw = std::fs::read_to_string(key_path()).context("读取密钥文件失败")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw.trim())
        .context("密钥不是合法 base64")?;
    if bytes.len() != 32 {
        bail!("密钥长度不对: {}", bytes.len());
    }
    let mut k = [0u8; 32];
    k.copy_from_slice(&bytes);
    Ok(k)
}

/// base64 / GBK 乱码共用的结构：nonce(12) + tag(16) + 密文
fn seal(key: &[u8; 32], plain: &[u8], nonce: Option<[u8; 12]>) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("key: {e}"))?;
    let mut n = [0u8; 12];
    match nonce {
        Some(x) => n = x,
        None => rand::rng().fill_bytes(&mut n),
    }
    let out = cipher
        .encrypt(Nonce::from_slice(&n), plain)
        .map_err(|e| anyhow!("encrypt: {e}"))?;
    let (ct, tag) = out.split_at(out.len() - 16);
    let mut buf = Vec::with_capacity(12 + 16 + ct.len());
    buf.extend_from_slice(&n);
    buf.extend_from_slice(tag);
    buf.extend_from_slice(ct);
    Ok(buf)
}

fn unseal(key: &[u8; 32], buf: &[u8]) -> Result<Vec<u8>> {
    if buf.len() < 28 {
        bail!("密文太短");
    }
    let nonce = Nonce::from_slice(&buf[..12]);
    let tag = &buf[12..28];
    let ct = &buf[28..];
    let mut joined = Vec::with_capacity(ct.len() + 16);
    joined.extend_from_slice(ct);
    joined.extend_from_slice(tag);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("key: {e}"))?;
    cipher
        .decrypt(nonce, joined.as_ref())
        .map_err(|e| anyhow!("decrypt: {e}"))
}

fn gbk_table() -> &'static (Vec<char>, HashMap<char, usize>) {
    static TABLE: OnceLock<(Vec<char>, HashMap<char, usize>)> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut chars = Vec::new();
        let mut map = HashMap::new();
        for lead in 0x81u8..=0xFE {
            for trail in 0x40u8..=0xFE {
                if trail == 0x7F {
                    continue;
                }
                let pair = [lead, trail];
                let (s, _, had_err) = GBK.decode(&pair);
                if had_err {
                    continue;
                }
                let mut it = s.chars();
                if let (Some(c), None) = (it.next(), it.next()) {
                    if c as u32 >= 0x80 && !map.contains_key(&c) {
                        map.insert(c, chars.len());
                        chars.push(c);
                    }
                }
            }
        }
        (chars, map)
    })
}

fn gbk_encode_payload(payload: &[u8], magic: &str) -> String {
    let (chars, _) = gbk_table();
    let n = chars.len();
    let pad = (3 - payload.len() % 3) % 3;
    let mut buf = payload.to_vec();
    buf.extend(std::iter::repeat(0).take(pad));
    let mut out = String::with_capacity(magic.len() + 1 + buf.len() / 3 * 2);
    out.push_str(magic);
    out.push(char::from_digit(pad as u32, 10).unwrap());
    for chunk in buf.chunks(3) {
        let v = (chunk[0] as usize) << 16 | (chunk[1] as usize) << 8 | chunk[2] as usize;
        out.push(chars[v % n]);
        out.push(chars[v / n]);
    }
    out
}

fn gbk_decode_payload(s: &str, magic: &str) -> Result<Vec<u8>> {
    let flat: String = s
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
        .collect();
    if !flat.starts_with(magic) {
        bail!("不是乱码密文");
    }
    let (chars, map) = gbk_table();
    let n = chars.len();
    let mut it = flat[magic.len()..].chars();
    let pad = it
        .next()
        .and_then(|c| c.to_digit(10))
        .ok_or_else(|| anyhow!("缺少补齐位"))? as usize;
    let body: Vec<char> = it.collect();
    if body.len() % 2 != 0 {
        bail!("乱码长度不是偶数");
    }
    let mut out = Vec::with_capacity(body.len() / 2 * 3);
    for pair in body.chunks(2) {
        let a = *map.get(&pair[0]).ok_or_else(|| anyhow!("未知字符"))?;
        let b = *map.get(&pair[1]).ok_or_else(|| anyhow!("未知字符"))?;
        let v = a + b * n;
        out.push(((v >> 16) & 0xFF) as u8);
        out.push(((v >> 8) & 0xFF) as u8);
        out.push((v & 0xFF) as u8);
    }
    if pad > 0 {
        out.truncate(out.len() - pad);
    }
    Ok(out)
}

pub fn encrypt_text(plain: &str, cjk: bool, gzip: bool) -> Result<String> {
    let key = load_key()?;
    let mut data = plain.as_bytes().to_vec();
    let mut flag = 0u8;
    if gzip {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&data)?;
        data = enc.finish()?;
        flag = 1;
    }
    let mut body = Vec::with_capacity(data.len() + 1);
    body.push(flag);
    body.extend_from_slice(&data);
    let sealed = seal(&key, &body, None)?;
    if cjk {
        Ok(gbk_encode_payload(&sealed, MAGIC_CJK))
    } else {
        Ok(format!("{MAGIC_B64}{}", URL_SAFE_NO_PAD.encode(sealed)))
    }
}

pub fn decrypt_text(blob: &str) -> Result<String> {
    let key = load_key()?;
    let flat: String = blob
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
        .collect();
    let sealed = if flat.starts_with(MAGIC_CJK) {
        gbk_decode_payload(&flat, MAGIC_CJK)?
    } else if let Some(rest) = flat.strip_prefix(MAGIC_B64) {
        URL_SAFE_NO_PAD.decode(rest).context("base64 解码失败")?
    } else {
        bail!("不是 ru41 加密笔记");
    };
    let plain = unseal(&key, &sealed)?;
    if plain.is_empty() {
        return Ok(String::new());
    }
    if plain[0] <= 1 {
        let flag = plain[0];
        let rest = &plain[1..];
        if flag == 1 {
            let mut d = GzDecoder::new(rest);
            let mut out = String::new();
            d.read_to_string(&mut out)?;
            Ok(out)
        } else {
            Ok(String::from_utf8_lossy(rest).into_owned())
        }
    } else {
        Ok(String::from_utf8_lossy(&plain).into_owned())
    }
}

fn name_nonce(key: &[u8; 32], plain: &str) -> [u8; 12] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac");
    mac.update(b"ru41-name:");
    mac.update(plain.as_bytes());
    let out = mac.finalize().into_bytes();
    let mut n = [0u8; 12];
    n.copy_from_slice(&out[..12]);
    n
}

pub fn encode_name(plain: &str, key: &[u8; 32]) -> Result<String> {
    let sealed = seal(key, plain.as_bytes(), Some(name_nonce(key, plain)))?;
    Ok(gbk_encode_payload(&sealed, MAGIC_NAME))
}

pub fn decode_name(s: &str, key: &[u8; 32]) -> Result<String> {
    let sealed = gbk_decode_payload(s, MAGIC_NAME)?;
    let plain = unseal(key, &sealed)?;
    Ok(String::from_utf8_lossy(&plain).into_owned())
}

pub fn is_encoded_name(s: &str) -> bool {
    s.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
        .collect::<String>()
        .starts_with(MAGIC_NAME)
}

pub fn is_encrypted(s: &str) -> bool {
    let flat: String = s
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
        .collect();
    flat.starts_with(MAGIC_CJK) || flat.starts_with(MAGIC_B64)
}

/// 按 19000 字符上限切分；返回每片明文。
pub fn split_for_limit(body: &str, cjk: bool, gzip: bool) -> Result<Vec<String>> {
    fn fits(t: &str, cjk: bool, gzip: bool) -> Result<bool> {
        Ok(encrypt_text(t, cjk, gzip)?.chars().count() <= 19000)
    }
    fn rec(t: &str, cjk: bool, gzip: bool, out: &mut Vec<String>) -> Result<()> {
        if fits(t, cjk, gzip)? {
            out.push(t.to_string());
            return Ok(());
        }
        let mut mid = t.len() / 2;
        while mid > 1 && !t.is_char_boundary(mid) {
            mid -= 1;
        }
        let mut cut = t[..mid].rfind('\n').unwrap_or(0);
        if cut < 1000 {
            cut = t[mid..].find('\n').map(|i| mid + i).unwrap_or(mid);
        }
        if cut == 0 || cut >= t.len() {
            cut = mid;
        }
        rec(&t[..cut], cjk, gzip, out)?;
        rec(&t[cut..], cjk, gzip, out)
    }
    let mut out = Vec::new();
    rec(body, cjk, gzip, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> [u8; 32] {
        [7u8; 32]
    }

    #[test]
    fn roundtrip_plain_and_gzip() {
        let s = "# 标题\n数学 高等数学 极限\n";
        for cjk in [false, true] {
            for gzip in [false, true] {
                let key = test_key();
                let mut data = s.as_bytes().to_vec();
                let mut flag = 0;
                if gzip {
                    let mut e = GzEncoder::new(Vec::new(), Compression::default());
                    e.write_all(&data).unwrap();
                    data = e.finish().unwrap();
                    flag = 1;
                }
                let mut body = vec![flag];
                body.extend_from_slice(&data);
                let sealed = seal(&key, &body, None).unwrap();
                let blob = if cjk {
                    gbk_encode_payload(&sealed, MAGIC_CJK)
                } else {
                    format!("{MAGIC_B64}{}", URL_SAFE_NO_PAD.encode(&sealed))
                };
                let plain = unseal(&key, &sealed).unwrap();
                assert!(plain[0] <= 1);
                let rest = &plain[1..];
                let out = if flag == 1 {
                    let mut d = GzDecoder::new(rest);
                    let mut s = String::new();
                    d.read_to_string(&mut s).unwrap();
                    s
                } else {
                    String::from_utf8_lossy(rest).into_owned()
                };
                assert_eq!(out, s, "cjk={cjk} gzip={gzip} blob={blob}");
                assert!(blob.starts_with(if cjk { MAGIC_CJK } else { MAGIC_B64 }));
            }
        }
    }

    #[test]
    fn name_roundtrip_deterministic() {
        let key = test_key();
        for s in ["Vault", "数学总览", "README"] {
            let a = encode_name(s, &key).unwrap();
            let b = encode_name(s, &key).unwrap();
            assert_eq!(a, b);
            assert!(is_encoded_name(&a));
            assert_eq!(decode_name(&a, &key).unwrap(), s);
        }
    }

    #[test]
    fn split_large_text_cjk_boundary() {
        // 中文正文：中点必须落在字符边界，否则切分 panic（2026-12-24 全量迁移踩过）
        let mut body = String::from("ab");
        let mut x = 987654321u64;
        for _ in 0..30000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            body.push(char::from_u32(0x4e00 + (x % 20000) as u32).unwrap());
        }
        let parts = split_for_limit(&body, true, true).unwrap();
        assert!(parts.len() > 1, "parts={}", parts.len());
        assert_eq!(parts.concat(), body);
    }

    #[test]
    fn split_large_text() {
        // 伪随机字母，gzip 压不下去，确保会分片
        let mut body = String::new();
        let mut x = 123456789u64;
        for _ in 0..60000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            body.push((b'a' + (x % 26) as u8) as char);
        }
        let parts = split_for_limit(&body, true, true).unwrap();
        assert!(parts.len() > 1, "parts={}", parts.len());
        assert_eq!(parts.concat(), body);
        for p in &parts {
            let enc = encrypt_text(p, true, true).unwrap();
            assert!(enc.chars().count() <= 19000);
        }
    }
}
