//! 双向同步：本地 vault ↔ 学习通 Vault 文件夹。
use super::chaoxing::{sanitize_title, strip_frontmatter, Chaoxing, NOTE_BASE};
use super::{crypto, images};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Default)]
pub struct State {
    pub files: HashMap<String, FileState>,
    pub folders: HashMap<String, String>,
    /// 首次同步时的 vault 绝对路径；换机器/换目录时不执行「本地删除 → 删云端」。
    #[serde(default)]
    pub vault: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct FileState {
    pub cids: Vec<String>,
    pub hash: String,
    pub title: String,
    pub parts: usize,
}

fn state_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/state/ru41-notes/state.json")
}

fn load_state() -> State {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(s: &State) -> Result<()> {
    let p = state_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(p, serde_json::to_string_pretty(s)?)?;
    Ok(())
}

fn sha_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn walk_md(root: &Path) -> Vec<String> {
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
            } else if name.ends_with(".md") {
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

struct RemoteNote {
    rel: String,
    base: String,
    parts: Vec<(usize, String)>,
}

async fn remote_index(
    cx: &mut Chaoxing,
    root_cid: &str,
    depth: u32,
) -> Result<(HashMap<String, String>, Vec<RemoteNote>)> {
    let mut folders = HashMap::new();
    let mut notes = Vec::new();
    folders.insert(String::new(), root_cid.to_string());
    Box::pin(rec_remote(
        cx,
        root_cid,
        "",
        depth,
        &mut folders,
        &mut notes,
    ))
    .await?;
    Ok((folders, notes))
}

fn rec_remote<'a>(
    cx: &'a mut Chaoxing,
    cid: &'a str,
    path: &'a str,
    depth: u32,
    folders: &'a mut HashMap<String, String>,
    notes: &'a mut Vec<RemoteNote>,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        let list = cx.list_notes(cid).await?;
        let mut groups: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
        for n in list {
            let (base, part) = split_part(&n.title);
            groups.entry(base).or_default().push((part, n.cid));
        }
        for (base, mut parts) in groups {
            if base == "_manifest" {
                continue;
            }
            parts.sort_by_key(|(p, _)| *p);
            let rel = if path.is_empty() {
                format!("{base}.md")
            } else {
                format!("{path}/{base}.md")
            };
            notes.push(RemoteNote { rel, base, parts });
        }
        if depth > 0 {
            let subs = cx.list_folders(cid).await?;
            for f in subs {
                let sub_path = if path.is_empty() {
                    f.name.clone()
                } else {
                    format!("{path}/{}", f.name)
                };
                folders.insert(sub_path.clone(), f.cid.clone());
                rec_remote(cx, &f.cid, &sub_path, depth - 1, folders, notes).await?;
            }
        }
        Ok(())
    })
}

/// 同步一轮：先推本地改动，再拉远端干净文件。
pub async fn run(
    cx: &mut Chaoxing,
    vault_cid: &str,
    vault: &Path,
    depth: u32,
) -> Result<serde_json::Value> {
    let key = crypto::load_key()?;
    let mut manifest = images::load_local();
    if manifest.images.is_empty() {
        if let Some(m) = images::load_cloud(cx, vault_cid).await? {
            manifest = m;
            let _ = images::save_local(&manifest);
        }
    }
    let mut manifest_changed = false;
    let mut state = load_state();
    let (_remote_folders, remote_notes) = remote_index(cx, vault_cid, depth).await?;
    let local = walk_md(vault);

    // 本地索引
    let mut local_hash: HashMap<String, String> = HashMap::new();
    for rel in &local {
        let text = std::fs::read_to_string(vault.join(rel))?;
        local_hash.insert(rel.clone(), sha_hex(&strip_frontmatter(&text)));
    }

    // 0) 删除/重命名 tombstone
    let vault_abs = std::fs::canonicalize(vault)
        .unwrap_or_else(|_| vault.to_path_buf())
        .to_string_lossy()
        .to_string();
    let same_vault = state.vault.as_deref() == Some(vault_abs.as_str());
    if state.vault.is_none() {
        state.vault = Some(vault_abs.clone());
    }
    let local_set: HashSet<&String> = local.iter().collect();
    let remote_cids: HashSet<&str> = remote_notes
        .iter()
        .flat_map(|n| n.parts.iter().map(|(_, c)| c.as_str()))
        .collect();
    let mut deleted = 0;
    let mut forgotten = 0;
    if same_vault {
        let mut to_delete = Vec::new();
        let mut remove = Vec::new();
        for (rel, fs) in &state.files {
            if !local_set.contains(rel) {
                to_delete.extend(fs.cids.iter().cloned());
                remove.push(rel.clone());
            }
        }
        if !to_delete.is_empty() {
            cx.delete_notes(&to_delete).await?;
            deleted = remove.len();
            for rel in remove {
                state.files.remove(&rel);
            }
        }
        let mut gone = Vec::new();
        for (rel, fs) in &state.files {
            if !fs.cids.iter().any(|c| remote_cids.contains(c.as_str())) {
                gone.push(rel.clone());
            }
        }
        forgotten = gone.len();
        for rel in gone {
            state.files.remove(&rel);
        }
    }

    let mut pushed = 0;
    let mut pulled = 0;
    let mut conflicts = Vec::new();

    // 1) 推送本地新增/改动
    for rel in &local {
        let hash = local_hash.get(rel).cloned().unwrap_or_default();
        let prev = state.files.get(rel).cloned();
        let dirty = match &prev {
            Some(p) => p.hash != hash,
            None => true,
        };
        if !dirty {
            continue;
        }
        let text = std::fs::read_to_string(vault.join(rel))?;
        let body = strip_frontmatter(&text);
        let (body, img_changed) =
            images::rewrite_images(cx, vault, rel, &body, &mut manifest, &key).await?;
        manifest_changed |= img_changed;
        let parts = crypto::split_for_limit(&body, true, true)?;
        let stem = sanitize_title(
            Path::new(rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("untitled"),
        );
        let dir = Path::new(rel)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let folder_cid = ensure_folder(cx, vault_cid, &dir, &mut state).await?;
        let n = parts.len();
        let base_stem = match &prev {
            Some(p) => crypto::decode_name(&p.title, &key).unwrap_or_else(|_| stem.clone()),
            None => stem.clone(),
        };
        let state_title = crypto::encode_name(&base_stem, &key)?;
        let mut titles = Vec::with_capacity(n);
        let mut payloads = Vec::with_capacity(n);
        for i in 0..n {
            let plain = if n > 1 {
                format!(
                    "{}~{}/{}",
                    base_stem.chars().take(24).collect::<String>(),
                    i + 1,
                    n
                )
            } else {
                base_stem.clone()
            };
            titles.push(crypto::encode_name(&plain, &key)?);
            payloads.push(crypto::encrypt_text(&parts[i], true, true)?);
        }
        let cids = if let Some(p) = &prev {
            if p.parts == n {
                for i in 0..n {
                    cx.update_note(&p.cids[i], &titles[i], &payloads[i]).await?;
                }
                p.cids.clone()
            } else {
                // 分片数变了：删掉旧分片，整篇重新上传
                cx.delete_notes(&p.cids).await?;
                let mut cids = Vec::with_capacity(n);
                for i in 0..n {
                    cids.push(cx.create_note(&folder_cid, &titles[i], &payloads[i]).await?);
                }
                cids
            }
        } else {
            let mut cids = Vec::with_capacity(n);
            for i in 0..n {
                cids.push(cx.create_note(&folder_cid, &titles[i], &payloads[i]).await?);
            }
            cids
        };
        state.files.insert(
            rel.clone(),
            FileState {
                cids,
                hash,
                title: state_title,
                parts: n,
            },
        );
        pushed += 1;
    }

    // 推送可能删除/重建了分片，重新拉一次远端索引，避免用旧 cid 拉回空内容
    let (_rf2, remote_notes) = remote_index(cx, vault_cid, depth).await?;

    if !manifest.images.is_empty() {
        cx.ensure_cldisk().await?;
        cx.cdp.nav(NOTE_BASE, 4000).await?;
    }

    // 2) 拉取远端（跳过本轮推过的和本地脏的）
    let cid_to_rel: HashMap<String, String> = state
        .files
        .iter()
        .flat_map(|(rel, f)| f.cids.iter().map(move |c| (c.clone(), rel.clone())))
        .collect();
    for rn in &remote_notes {
        let rel = cid_to_rel
            .get(&rn.parts[0].1)
            .cloned()
            .unwrap_or_else(|| rn.rel.clone());
        let local_h = local_hash.get(&rel).cloned();
        let state_h = state.files.get(&rel).map(|f| f.hash.clone());
        let local_dirty = match (&local_h, &state_h) {
            (Some(l), Some(s)) => l != s,
            (Some(_), None) => false,
            _ => false,
        };
        // 组装远端文本
        let mut text = String::new();
        for (_, cid) in &rn.parts {
            let raw = cx.note_content(cid).await?;
            text.push_str(&super::chaoxing::decode_note_text(&raw)?);
        }
        if text.is_empty() {
            continue;
        }
        let text = images::restore_images(cx, vault, &text, &manifest, &key).await?;
        let remote_h = sha_hex(&strip_frontmatter(&text));
        if local_dirty && state_h.as_deref() != Some(remote_h.as_str()) {
            let stamp = chrono_stamp();
            let conflict = format!("{rel}.conflict-{stamp}.md");
            std::fs::write(vault.join(&conflict), &text)?;
            conflicts.push(conflict);
            continue;
        }
        // 本地干净或不存在 → 写回
        let path = vault.join(&rel);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &text)?;
        state.files.insert(
            rel.clone(),
            FileState {
                cids: rn.parts.iter().map(|(_, c)| c.clone()).collect(),
                hash: remote_h,
                title: crypto::encode_name(
                    &if rn.parts.len() > 1 {
                        format!(
                            "{}~1/{}",
                            rn.base.chars().take(24).collect::<String>(),
                            rn.parts.len()
                        )
                    } else {
                        rn.base.clone()
                    },
                    &key,
                )?,
                parts: rn.parts.len(),
            },
        );
        pulled += 1;
    }

    save_state(&state)?;
    if manifest_changed {
        images::save_local(&manifest)?;
        images::save_cloud(cx, vault_cid, &manifest).await?;
    }
    Ok(serde_json::json!({
        "outcome": if conflicts.is_empty() { "synced" } else { "pending" },
        "label": if conflicts.is_empty() { "已同步" } else { "有冲突" },
        "pushed": pushed,
        "pulled": pulled,
        "deleted": deleted,
        "forgotten": forgotten,
        "conflicts": conflicts,
    }))
}

async fn ensure_folder(
    cx: &mut Chaoxing,
    root: &str,
    rel_dir: &str,
    state: &mut State,
) -> Result<String> {
    let key = crypto::load_key()?;
    let mut parent = root.to_string();
    let mut path = String::new();
    if rel_dir.is_empty() {
        return Ok(parent);
    }
    for part in rel_dir.split('/') {
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(part);
        if let Some(cid) = state.folders.get(&path) {
            parent = cid.clone();
            continue;
        }
        let encoded = crypto::encode_name(part, &key)?;
        let cid = cx.create_folder(&parent, &encoded).await?;
        state.folders.insert(path.clone(), cid.clone());
        parent = cid;
    }
    Ok(parent)
}

fn chrono_stamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("{now}")
}

fn split_part(title: &str) -> (String, usize) {
    if let Some(idx) = title.rfind('~') {
        let rest = &title[idx + 1..];
        if let Some((p, _n)) = rest.split_once('/') {
            if let Ok(part) = p.parse::<usize>() {
                return (title[..idx].to_string(), part);
            }
        }
    }
    (title.to_string(), 1)
}
