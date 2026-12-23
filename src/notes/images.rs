//! 加密图片闭环：md 占位 ↔ 云盘密文对象 + 加密 manifest。
use super::chaoxing::Chaoxing;
use super::{chaoxing, crypto};
use anyhow::{Context, Result, anyhow, bail};
use hmac::{Hmac, Mac};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

type HmacSha256 = Hmac<Sha256>;
const MAGIC_IMG: &str = "RU41IMG1";

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Manifest {
    #[serde(default)]
    pub images: HashMap<String, ImageEntry>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ImageEntry {
    pub id: String,
    pub name: String,
    pub size: usize,
    pub sha256: String,
    pub object_id: String,
    pub encrypted_id: String,
    pub resid: String,
}

pub fn manifest_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/state/ru41-notes/images.json")
}

pub fn load_local() -> Manifest {
    std::fs::read_to_string(manifest_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_local(m: &Manifest) -> Result<()> {
    let p = manifest_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(m)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn image_id(data: &[u8], key: &[u8; 32]) -> String {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac");
    mac.update(data);
    mac.finalize()
        .into_bytes()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn encrypt_image(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    use rand::RngCore;
    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("key: {e}"))?;
    let out = cipher
        .encrypt(Nonce::from_slice(&nonce), data)
        .map_err(|e| anyhow!("encrypt: {e}"))?;
    let (ct, tag) = out.split_at(out.len() - 16);
    let mut buf = Vec::with_capacity(28 + ct.len());
    buf.extend_from_slice(MAGIC_IMG.as_bytes());
    buf.extend_from_slice(&nonce);
    buf.extend_from_slice(tag);
    buf.extend_from_slice(ct);
    Ok(buf)
}

pub fn decrypt_image(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    if data.len() < 28 || &data[..8] != MAGIC_IMG.as_bytes() {
        bail!("不是 ru41 加密图片");
    }
    let nonce = Nonce::from_slice(&data[8..20]);
    let tag = &data[20..36];
    let ct = &data[36..];
    let mut joined = ct.to_vec();
    joined.extend_from_slice(tag);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("key: {e}"))?;
    cipher
        .decrypt(nonce, joined.as_ref())
        .map_err(|e| anyhow!("图片解密失败: {e}"))
}

async fn cookie_jar(cx: &mut Chaoxing, prefer_cldisk: bool) -> Result<(String, String)> {
    // returns (cookie header, cldisk p_auth_token)
    let cookies = cx.cdp.cookies().await?;
    let mut map: HashMap<String, String> = HashMap::new();
    let mut cldisk_token = String::new();
    for (name, value, domain) in &cookies {
        if domain.ends_with("chaoxing.com") || domain.ends_with("cldisk.com") {
            let is_cldisk = domain.ends_with("cldisk.com");
            if prefer_cldisk && is_cldisk || !map.contains_key(name) {
                map.insert(name.clone(), value.clone());
            }
            if is_cldisk && name == "p_auth_token" {
                cldisk_token = value.clone();
            }
        }
    }
    Ok((
        map.into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
        cldisk_token,
    ))
}

pub async fn upload(
    cx: &mut Chaoxing,
    data: &[u8],
    name: &str,
    id: &str,
    key: &[u8; 32],
) -> Result<ImageEntry> {
    let enc = encrypt_image(data, key)?;
    let (jar, _) = cookie_jar(cx, false).await?;
    let puid = jar
        .split(';')
        .filter_map(|kv| kv.trim().strip_prefix("_uid="))
        .next()
        .unwrap_or("")
        .to_string();
    if puid.is_empty() {
        bail!("cookies 里没有 _uid");
    }
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0")
        .build()?;
    let tok: serde_json::Value = client
        .get("https://pan-yz.chaoxing.com/api/token/uservalid")
        .header("Cookie", &jar)
        .send()
        .await?
        .json()
        .await?;
    let token = tok["_token"]
        .as_str()
        .ok_or_else(|| anyhow!("云盘 token 获取失败: {tok}"))?;
    let part = reqwest::multipart::Part::bytes(enc)
        .file_name(format!("ru41img-{id}.bin"))
        .mime_str("application/octet-stream")?;
    let form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("puid", puid);
    let resp = client
        .post(format!(
            "https://pan-yz.chaoxing.com/upload?_from=mobilelearn&_token={token}"
        ))
        .header("Cookie", &jar)
        .multipart(form)
        .send()
        .await?;
    let raw = resp.text().await?;
    let v: serde_json::Value = serde_json::from_str(&raw).context("上传响应不是 JSON")?;
    if v["result"].as_bool() != Some(true) {
        bail!(
            "图片上传失败: {}",
            raw.chars().take(200).collect::<String>()
        );
    }
    Ok(ImageEntry {
        id: id.to_string(),
        name: name.to_string(),
        size: data.len(),
        sha256: format!("{:x}", Sha256::digest(data)),
        object_id: v["objectId"].as_str().unwrap_or("").to_string(),
        encrypted_id: v["data"]["encryptedId"].as_str().unwrap_or("").to_string(),
        resid: v["resid"]
            .as_u64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| v["resid"].to_string()),
    })
}

pub async fn download(cx: &mut Chaoxing, e: &ImageEntry, key: &[u8; 32]) -> Result<Vec<u8>> {
    let (jar, token) = cookie_jar(cx, true).await?;
    if token.is_empty() {
        bail!("缺少 cldisk p_auth_token");
    }
    let puid = jar
        .split(';')
        .filter_map(|kv| kv.trim().strip_prefix("_uid="))
        .next()
        .unwrap_or("")
        .to_string();
    let url = format!(
        "https://pan-yz.cldisk.com/download/downloadFileV2?fleid={}&puid={}&currentFolderId=&encryptedId={}&p_auth_token={}",
        e.resid, puid, e.encrypted_id, token
    );
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0")
        .build()?;
    let resp = client
        .get(url)
        .header("Cookie", jar)
        .header("Referer", "https://pan-yz.cldisk.com/pcuserpan/index")
        .send()
        .await?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() || bytes.len() < 8 || &bytes[..8] != MAGIC_IMG.as_bytes() {
        bail!(
            "图片下载失败: {} {}",
            status,
            String::from_utf8_lossy(&bytes[..bytes.len().min(100)])
        );
    }
    decrypt_image(&bytes, key)
}

pub async fn load_cloud(cx: &mut Chaoxing, vault_cid: &str) -> Result<Option<Manifest>> {
    let notes = cx.list_notes(vault_cid).await?;
    for n in notes {
        if n.title == "_manifest" {
            let raw = cx.note_content(&n.cid).await?;
            let json = chaoxing::decode_note_text(&raw)?;
            let m: Manifest = serde_json::from_str(&json).unwrap_or_default();
            return Ok(Some(m));
        }
    }
    Ok(None)
}

pub async fn save_cloud(cx: &mut Chaoxing, vault_cid: &str, m: &Manifest) -> Result<()> {
    let key = crypto::load_key()?;
    let json = serde_json::to_string(m)?;
    let payload = crypto::encrypt_text(&json, true, true)?;
    let title = crypto::encode_name("_manifest", &key)?;
    let notes = cx.list_notes(vault_cid).await?;
    if let Some(n) = notes.into_iter().find(|n| n.title == "_manifest") {
        cx.update_note(&n.cid, &title, &payload).await?;
    } else {
        cx.create_note(vault_cid, &title, &payload).await?;
    }
    Ok(())
}

fn resolve_image(vault: &Path, note_rel: &str, reference: &str) -> Option<PathBuf> {
    let reference = reference.trim().trim_start_matches("./");
    let base = vault
        .join(note_rel)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| vault.to_path_buf());
    let direct = base.join(reference);
    if direct.is_file() {
        return Some(direct);
    }
    let root = vault.join(reference);
    if root.is_file() {
        return Some(root);
    }
    let target = Path::new(reference)
        .file_name()?
        .to_string_lossy()
        .to_string();
    fn find(dir: &Path, target: &str) -> Option<PathBuf> {
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(f) = find(&p, target) {
                    return Some(f);
                }
            } else if e.file_name().to_string_lossy() == target {
                return Some(p);
            }
        }
        None
    }
    find(vault, &target)
}

/// 把 md 里的图片引用替换成 ru41-img:<id>，并上传缺失的图片。
pub async fn rewrite_images(
    cx: &mut Chaoxing,
    vault: &Path,
    note_rel: &str,
    body: &str,
    manifest: &mut Manifest,
    key: &[u8; 32],
) -> Result<(String, bool)> {
    let wiki = Regex::new(r"!\[\[([^\]\n]+?\.(?:png|jpe?g|gif|webp|svg))(?:\|[^\]]*)?\]\]")?;
    let md = Regex::new(r"!\[[^\]]*\]\(([^)\n]+?\.(?:png|jpe?g|gif|webp|svg))\)")?;
    let mut changed = false;
    let mut id_by_ref: HashMap<String, String> = HashMap::new();
    for re in [&wiki, &md] {
        for cap in re.captures_iter(body) {
            let reference = cap[1].to_string();
            if id_by_ref.contains_key(&reference) {
                continue;
            }
            if let Some(p) = resolve_image(vault, note_rel, &reference) {
                let data = std::fs::read(&p)?;
                let id = image_id(&data, key);
                if !manifest.images.contains_key(&id) {
                    let name = p
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    let entry = upload(cx, &data, &name, &id, key).await?;
                    manifest.images.insert(id.clone(), entry);
                    changed = true;
                }
                id_by_ref.insert(reference, id);
            }
        }
    }
    let mut out = wiki
        .replace_all(body, |c: &regex::Captures| match id_by_ref.get(&c[1]) {
            Some(id) => format!("![[ru41-img:{id}]]"),
            None => c[0].to_string(),
        })
        .to_string();
    out = md
        .replace_all(&out, |c: &regex::Captures| match id_by_ref.get(&c[1]) {
            Some(id) => format!("![[ru41-img:{id}]]"),
            None => c[0].to_string(),
        })
        .to_string();
    Ok((out, changed))
}

/// 把 ru41-img:<id> 还原成本地图片（下载 + 解密）与普通 wikilink。
pub async fn restore_images(
    cx: &mut Chaoxing,
    vault: &Path,
    body: &str,
    manifest: &Manifest,
    key: &[u8; 32],
) -> Result<String> {
    let re = Regex::new(r"!\[\[ru41-img:([0-9a-f]{16})\]\]")?;
    let mut out = body.to_string();
    for cap in re.captures_iter(body) {
        let id = cap[1].to_string();
        let Some(entry) = manifest.images.get(&id) else {
            continue;
        };
        let data = download(cx, entry, key).await?;
        let attach = vault.join("attachments");
        std::fs::create_dir_all(&attach)?;
        let name = entry.name.clone();
        std::fs::write(attach.join(&name), data)?;
        out = out.replace(&format!("![[ru41-img:{id}]]"), &format!("![[{name}]]"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_roundtrip_and_id() {
        let key = [9u8; 32];
        let data = b"fake png bytes \x89PNG\r\n";
        let enc = encrypt_image(data, &key).unwrap();
        assert_eq!(&enc[..8], MAGIC_IMG.as_bytes());
        assert_eq!(decrypt_image(&enc, &key).unwrap(), data);
        let a = image_id(data, &key);
        let b = image_id(data, &key);
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
    }
}
