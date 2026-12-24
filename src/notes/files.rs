//! 附件（图片/PDF/DOC/任意非 md）同路径云盘存储：加密 + manifest + 引用占位。
use super::chaoxing::Chaoxing;
use super::cldisk::{self, Meta};
use super::crypto;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

type HmacSha256 = Hmac<Sha256>;
const MAGIC: &str = "RU41FILE1";
const MAGIC_OLD: &str = "RU41IMG1";

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Manifest {
    #[serde(default)]
    pub root_id: String,
    #[serde(default)]
    pub folders: HashMap<String, String>,
    #[serde(default)]
    pub files: HashMap<String, Entry>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub size: usize,
    pub sha256: String,
    pub object_id: String,
    pub resid: String,
    pub encrypted_id: String,
    pub folder_id: String,
    pub rel: String,
}

pub fn manifest_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/state/chaoxing-notes/files.json")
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

fn file_id(rel: &str, data: &[u8], key: &[u8; 32]) -> String {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac");
    mac.update(b"file:");
    mac.update(rel.as_bytes());
    mac.update(b"\0");
    mac.update(data);
    mac.finalize()
        .into_bytes()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn encrypt_file(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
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
    buf.extend_from_slice(MAGIC.as_bytes());
    buf.extend_from_slice(&nonce);
    buf.extend_from_slice(tag);
    buf.extend_from_slice(ct);
    Ok(buf)
}

pub fn decrypt_file(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    let (hdr, off) = if data.len() >= 9 && &data[..9] == MAGIC.as_bytes() {
        (MAGIC, 9)
    } else if data.len() >= 8 && &data[..8] == MAGIC_OLD.as_bytes() {
        (MAGIC_OLD, 8)
    } else {
        bail!("不是 ru41 加密附件");
    };
    let _ = hdr;
    if data.len() < off + 28 {
        bail!("加密附件太短");
    }
    let nonce = Nonce::from_slice(&data[off..off + 12]);
    let tag = &data[off + 12..off + 28];
    let ct = &data[off + 28..];
    let mut joined = ct.to_vec();
    joined.extend_from_slice(tag);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("key: {e}"))?;
    cipher
        .decrypt(nonce, joined.as_ref())
        .map_err(|e| anyhow!("附件解密失败: {e}"))
}

fn walk_files(root: &Path) -> Vec<String> {
    fn rec(dir: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if p.is_dir() {
                rec(&p, base, out);
            } else if !name.ends_with(".md") {
                if let Ok(rel) = p.strip_prefix(base) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    let mut out = Vec::new();
    rec(root, root, &mut out);
    out.sort();
    out
}

pub async fn ensure_root(meta: &Meta, m: &mut Manifest) -> Result<String> {
    if !m.root_id.is_empty() {
        return Ok(m.root_id.clone());
    }
    let children = cldisk::list(meta, &meta.root_id).await?;
    if let Some(f) = children
        .iter()
        .find(|x| x["type"].as_i64() == Some(2) && x["name"].as_str() == Some("Vault"))
    {
        m.root_id = cldisk::id_str(&f["id"]);
    } else {
        m.root_id =
            cldisk::ensure_folder(meta, &mut m.folders, &meta.root_id, "Vault", "Vault").await?;
    }
    Ok(m.root_id.clone())
}

pub async fn ensure_dir(meta: &Meta, m: &mut Manifest, rel_dir: &str) -> Result<String> {
    let root = ensure_root(meta, m).await?;
    if rel_dir.is_empty() {
        return Ok(root);
    }
    let mut parent = root;
    let mut path = String::new();
    for part in rel_dir.split('/') {
        if part.is_empty() {
            continue;
        }
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(part);
        parent = cldisk::ensure_folder(meta, &mut m.folders, &parent, &path, part).await?;
    }
    Ok(parent)
}

pub async fn upload_rel(
    meta: &Meta,
    m: &mut Manifest,
    vault: &Path,
    rel: &str,
    key: &[u8; 32],
) -> Result<Entry> {
    let data = std::fs::read(vault.join(rel))?;
    if let Some(e) = m.files.get(rel) {
        let sha = format!("{:x}", Sha256::digest(&data));
        if e.sha256 == sha {
            return Ok(e.clone());
        }
    }
    let name = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    let id = file_id(rel, &data, key);
    let enc = encrypt_file(&data, key)?;
    let dir = Path::new(rel)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let folder_id = ensure_dir(meta, m, &dir).await?;
    eprintln!(
        "[upload] {rel} -> folder {folder_id} name {name} {}B",
        enc.len()
    );
    let (v, stored_name) = match cldisk::upload(meta, &folder_id, &name, enc.clone()).await {
        Ok(v) => (v, name.clone()),
        Err(e) => {
            let alt = format!("{name}.bin");
            eprintln!("[upload] 原类型被拒（{e}），改用 {alt} 重试");
            (cldisk::upload(meta, &folder_id, &alt, enc).await?, alt)
        }
    };
    let entry = Entry {
        id,
        name: stored_name,
        size: data.len(),
        sha256: format!("{:x}", Sha256::digest(&data)),
        object_id: v["data"]["objectId"].as_str().unwrap_or("").to_string(),
        resid: v["data"]["resid"]
            .as_u64()
            .map(|n| n.to_string())
            .unwrap_or_default(),
        encrypted_id: v["data"]["encryptedId"].as_str().unwrap_or("").to_string(),
        folder_id,
        rel: rel.to_string(),
    };
    m.files.insert(rel.to_string(), entry.clone());
    Ok(entry)
}

pub async fn download_entry(meta: &Meta, e: &Entry, key: &[u8; 32]) -> Result<Vec<u8>> {
    let raw = cldisk::download(meta, &e.resid, &e.encrypted_id).await?;
    decrypt_file(&raw, key)
}

fn resolve(vault: &Path, note_rel: &str, reference: &str) -> Option<PathBuf> {
    let r = reference.trim();
    if r.starts_with("http") || r.starts_with('#') || r.starts_with('/') {
        return None;
    }
    let base = vault
        .join(note_rel)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| vault.to_path_buf());
    let direct = base.join(r);
    if direct.is_file() {
        return Some(direct);
    }
    let root = vault.join(r);
    if root.is_file() {
        return Some(root);
    }
    let target = Path::new(r).file_name()?.to_string_lossy().to_string();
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

pub fn has_refs(body: &str) -> bool {
    Regex::new(r"!?\[\[[^\]\n]+?\.[A-Za-z0-9]{1,6}(?:\|[^\]]*)?\]\]")
        .map(|r| r.is_match(body))
        .unwrap_or(false)
        || Regex::new(r"!?\[[^\]]*\]\([^)\n]+?\.[A-Za-z0-9]{1,6}\)")
            .map(|r| r.is_match(body))
            .unwrap_or(false)
}

/// 把笔记里的本地附件引用换成 ru41-file 占位（原写法编码进占位）。
pub async fn rewrite_refs(
    meta: &Meta,
    m: &mut Manifest,
    vault: &Path,
    note_rel: &str,
    body: &str,
    key: &[u8; 32],
) -> Result<(String, bool)> {
    let wiki = Regex::new(r"!?\[\[([^\]\n]+?\.[A-Za-z0-9]{1,6})(?:\|[^\]]*)?\]\]")?;
    let md = Regex::new(r"!?\[[^\]]*\]\(([^)\n]+?\.[A-Za-z0-9]{1,6})\)")?;
    let mut changed = false;
    let mut repl: HashMap<String, String> = HashMap::new();
    for re in [&wiki, &md] {
        for cap in re.captures_iter(body) {
            let full = cap[0].to_string();
            if repl.contains_key(&full) {
                continue;
            }
            let reference = cap[1].to_string();
            let Some(p) = resolve(vault, note_rel, &reference) else {
                continue;
            };
            let rel = match p.strip_prefix(vault) {
                Ok(r) => r.to_string_lossy().replace('\\', "/"),
                Err(_) => continue,
            };
            if rel.ends_with(".md") {
                continue;
            }
            let before = m.files.len();
            let e = upload_rel(meta, m, vault, &rel, key).await?;
            if m.files.len() != before {
                changed = true;
            }
            let b64 = URL_SAFE_NO_PAD.encode(full.as_bytes());
            repl.insert(full, format!("![[ru41-file:{}|x:{b64}]]", e.id));
        }
    }
    let mut out = body.to_string();
    for (full, r) in repl {
        out = out.replace(&full, &r);
    }
    Ok((out, changed))
}

pub async fn restore_refs(
    meta: &Meta,
    vault: &Path,
    body: &str,
    m: &Manifest,
    key: &[u8; 32],
) -> Result<String> {
    let re = Regex::new(r"!\[\[ru41-file:([0-9a-f]{16})\|x:([A-Za-z0-9_-]+)\]\]")?;
    let by_id: HashMap<&str, &Entry> = m.files.values().map(|e| (e.id.as_str(), e)).collect();
    let mut written: HashMap<String, ()> = HashMap::new();
    let mut out = body.to_string();
    for cap in re.captures_iter(body) {
        let id = cap[1].to_string();
        let Some(e) = by_id.get(id.as_str()) else {
            continue;
        };
        if written.insert(id.clone(), ()).is_none() {
            let data = download_entry(meta, e, key).await?;
            let path = vault.join(&e.rel);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, data)?;
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(cap[2].as_bytes())
            .unwrap_or_default();
        out = out.replace(&cap[0], &String::from_utf8_lossy(&bytes));
    }
    Ok(out)
}

/// 全量上传所有非 md 文件（未被引用的也要）。
pub async fn upload_all(
    meta: &Meta,
    m: &mut Manifest,
    vault: &Path,
    key: &[u8; 32],
) -> Result<usize> {
    let mut n = 0;
    for rel in walk_files(vault) {
        let before = m.files.len();
        upload_rel(meta, m, vault, &rel, key).await?;
        if m.files.len() != before {
            n += 1;
            // 增量落盘，进程中断后重跑可凭 sha256 去重
            let _ = save_local(m);
        }
    }
    Ok(n)
}

/// 把 manifest 里尚未落地的文件下载回 vault（新设备首次 pull 用）。
pub async fn materialize_missing(
    meta: &Meta,
    m: &Manifest,
    vault: &Path,
    key: &[u8; 32],
) -> Result<usize> {
    let mut n = 0;
    for e in m.files.values() {
        let path = vault.join(&e.rel);
        if path.exists() {
            continue;
        }
        let data = download_entry(meta, e, key).await?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, data)?;
        n += 1;
    }
    Ok(n)
}

pub async fn load_cloud(cx: &mut Chaoxing, vault_cid: &str) -> Result<Option<Manifest>> {
    let notes = cx.list_notes(vault_cid).await?;
    for n in notes {
        if n.title == "_manifest" {
            let raw = cx.note_content(&n.cid).await?;
            let json = super::chaoxing::decode_note_text(&raw)?;
            return Ok(Some(serde_json::from_str(&json).unwrap_or_default()));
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

pub fn _unused() -> Result<()> {
    bail!("")
}
