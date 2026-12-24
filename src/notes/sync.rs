//! 双向同步：本地 vault ↔ 学习通 Vault 文件夹。
use super::chaoxing::{Chaoxing, Folder, NOTE_BASE, sanitize_title, strip_frontmatter};
use super::{cldisk, crypto, files};
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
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
    #[serde(default)]
    pub images_migrated: bool,
    #[serde(default)]
    pub full: bool,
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

fn frontmatter_prefix(s: &str) -> String {
    if !s.starts_with("---") {
        return String::new();
    }
    if let Some(i) = s[3..].find("\n---") {
        let end = 3 + i + 4;
        if let Some(j) = s[end..].find('\n') {
            return s[..end + j + 1].to_string();
        }
        return s[..end].to_string();
    }
    String::new()
}

fn sha_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn path_header(rel: &str) -> String {
    format!(
        "<!--ru41-path:{}-->\n",
        URL_SAFE_NO_PAD.encode(rel.as_bytes())
    )
}

fn parse_path_header(text: &str) -> Option<(String, &str)> {
    let rest = text.strip_prefix("<!--ru41-path:")?;
    let (b64, after) = rest.split_once("-->\n")?;
    let bytes = URL_SAFE_NO_PAD.decode(b64).ok()?;
    let rel = String::from_utf8(bytes).ok()?;
    Some((rel, after))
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
    folder_path: String,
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
            notes.push(RemoteNote {
                rel,
                base,
                parts,
                folder_path: path.to_string(),
            });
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
    images_only: bool,
    full: bool,
) -> Result<serde_json::Value> {
    let key = crypto::load_key()?;
    let mut manifest = files::load_local();
    if manifest.files.is_empty() {
        if let Some(m) = files::load_cloud(cx, vault_cid).await? {
            manifest = m;
            let _ = files::save_local(&manifest);
        }
    }
    let mut manifest_changed = false;
    let mut state = load_state();
    let (_remote_folders, remote_notes) = remote_index(cx, vault_cid, depth).await?;
    let local = walk_md(vault);
    let need_meta = full
        || !manifest.files.is_empty()
        || local.iter().any(|rel| {
            std::fs::read_to_string(vault.join(rel))
                .map(|t| files::has_refs(&strip_frontmatter(&t)))
                .unwrap_or(false)
        });
    let meta = if need_meta {
        let m = cldisk::meta(cx).await?;
        cldisk::back_to_notes(cx).await?;
        Some(m)
    } else {
        None
    };
    if full {
        if let Some(m) = meta.as_ref() {
            let n = files::upload_all(m, &mut manifest, vault, &key).await?;
            if n > 0 {
                manifest_changed = true;
            }
        }
    }

    // 本地索引
    let mut local_hash: HashMap<String, String> = HashMap::new();
    let mut local_full_hash: HashMap<String, String> = HashMap::new();
    for rel in &local {
        let text = std::fs::read_to_string(vault.join(rel))?;
        local_hash.insert(rel.clone(), sha_hex(&strip_frontmatter(&text)));
        local_full_hash.insert(rel.clone(), sha_hex(&text));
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
        let text = std::fs::read_to_string(vault.join(rel))?;
        let body = strip_frontmatter(&text);
        let had_refs = files::has_refs(&body);
        if images_only && !had_refs {
            continue;
        }
        let prev_full = prev.as_ref().map(|p| p.full).unwrap_or(false);
        // 新笔记一律写完整正文（frontmatter + 路径头），已有笔记沿用原格式
        let write_full = full || prev_full || prev.is_none();
        let local_full_hash = sha_hex(&text);
        let cmp_hash = if write_full {
            local_full_hash.clone()
        } else {
            hash.clone()
        };
        let force_images =
            images_only && had_refs && !prev.as_ref().map(|p| p.images_migrated).unwrap_or(false);
        let dirty = full
            || force_images
            || match &prev {
                Some(p) => p.hash != cmp_hash,
                None => true,
            };
        if !dirty {
            continue;
        }
        let (body, img_changed) = if let Some(m) = meta.as_ref() {
            files::rewrite_refs(m, &mut manifest, vault, rel, &body, &key).await?
        } else {
            (body, false)
        };
        let img_migrated = prev.as_ref().map(|p| p.images_migrated).unwrap_or(false) || had_refs;
        manifest_changed |= img_changed;
        let full_body = format!("{}{}", frontmatter_prefix(&text), body);
        let payload_text = if write_full {
            format!("{}{}", path_header(rel), full_body)
        } else {
            body.clone()
        };
        let parts = crypto::split_for_limit(&payload_text, true, true)?;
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
                    cids.push(
                        cx.create_note(&folder_cid, &titles[i], &payloads[i])
                            .await?,
                    );
                }
                cids
            }
        } else {
            let mut cids = Vec::with_capacity(n);
            for i in 0..n {
                cids.push(
                    cx.create_note(&folder_cid, &titles[i], &payloads[i])
                        .await?,
                );
            }
            cids
        };
        state.files.insert(
            rel.clone(),
            FileState {
                cids,
                hash: if write_full { local_full_hash } else { hash },
                title: state_title,
                parts: n,
                images_migrated: img_migrated,
                full: write_full,
            },
        );
        // 每篇落盘：中断后重跑能续上，不会重复上传
        save_state(&state)?;
        pushed += 1;
    }

    // 推送可能删除/重建了分片，重新拉一次远端索引，避免用旧 cid 拉回空内容
    let (_rf2, remote_notes) = remote_index(cx, vault_cid, depth).await?;

    // 2) 拉取远端（跳过本轮推过的和本地脏的）
    let cid_to_rel: HashMap<String, String> = state
        .files
        .iter()
        .flat_map(|(rel, f)| f.cids.iter().map(move |c| (c.clone(), rel.clone())))
        .collect();
    for rn in &remote_notes {
        let mut rel = cid_to_rel
            .get(&rn.parts[0].1)
            .cloned()
            .unwrap_or_else(|| rn.rel.clone());
        // 组装远端文本
        let mut text = String::new();
        for (_, cid) in &rn.parts {
            let raw = cx.note_content(cid).await?;
            text.push_str(&super::chaoxing::decode_note_text(&raw)?);
        }
        if text.is_empty() {
            continue;
        }
        let is_full = match parse_path_header(&text) {
            Some((path, rest)) => {
                rel = path;
                text = rest.to_string();
                true
            }
            None => false,
        };
        let local_h = if is_full {
            local_full_hash.get(&rel).cloned()
        } else {
            local_hash.get(&rel).cloned()
        };
        let state_h = state.files.get(&rel).map(|f| f.hash.clone());
        let local_dirty = match (&local_h, &state_h) {
            (Some(l), Some(s)) => l != s,
            (Some(_), None) => false,
            _ => false,
        };
        let text = if let Some(m) = meta.as_ref() {
            files::restore_refs(m, vault, &text, &manifest, &key).await?
        } else {
            text
        };
        let remote_h = if is_full {
            sha_hex(&text)
        } else {
            sha_hex(&strip_frontmatter(&text))
        };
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
        let content = text.clone();
        std::fs::write(&path, &content)?;
        let img_migrated = state
            .files
            .get(&rel)
            .map(|f| f.images_migrated)
            .unwrap_or(false);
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
                images_migrated: img_migrated,
                full: is_full,
            },
        );
        pulled += 1;
    }

    save_state(&state)?;
    if let Some(m) = meta.as_ref() {
        let n = files::materialize_missing(m, &manifest, vault, &key).await?;
        if n > 0 {
            manifest_changed = true;
        }
    }
    if manifest_changed {
        files::save_local(&manifest)?;
    }
    // 云端 manifest 是换设备还原附件的唯一索引：每轮都对齐（本地 manifest 可能来自上一轮）
    if meta.is_some() && !manifest.files.is_empty() {
        if let Err(e) = files::save_cloud(cx, vault_cid, &manifest).await {
            eprintln!("[manifest] 云端清单写入失败: {e:#}");
            manifest_changed = true;
        }
    }
    let _ = manifest_changed;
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

/// 从云端现有笔记重建 path↔cid state，不上传、不改云端。
pub async fn bootstrap(
    cx: &mut Chaoxing,
    vault_cid: &str,
    vault: &Path,
    depth: u32,
) -> Result<serde_json::Value> {
    let key = crypto::load_key()?;
    let mut state = load_state();
    let (folders, remote_notes) = remote_index(cx, vault_cid, depth).await?;
    for (path, cid) in folders {
        state.folders.insert(path, cid);
    }

    // 本地 hash（正文 / 完整正文各一份）
    let mut local: HashMap<String, String> = HashMap::new();
    let mut local_full: HashMap<String, String> = HashMap::new();
    for rel in walk_md(vault) {
        let text = std::fs::read_to_string(vault.join(&rel))?;
        local.insert(rel.clone(), sha_hex(&strip_frontmatter(&text)));
        local_full.insert(rel, sha_hex(&text));
    }

    // 远端 hash（解密每篇）
    let mut remote_hash: HashMap<String, String> = HashMap::new();
    let mut by_folder_hash: HashMap<(String, String), Vec<String>> = HashMap::new();
    // 带路径头的「全量」笔记：路径就是身份（hash 会因占位符与本地不同）
    let mut by_path: HashMap<String, usize> = HashMap::new();
    for (idx, rn) in remote_notes.iter().enumerate() {
        let mut text = String::new();
        for (_, cid) in &rn.parts {
            let raw = cx.note_content(cid).await?;
            text.push_str(&super::chaoxing::decode_note_text(&raw)?);
        }
        if let Some((path, rest)) = parse_path_header(&text) {
            by_path.entry(path).or_insert(idx);
            let h = sha_hex(rest);
            remote_hash.insert(rn.rel.clone(), h.clone());
            by_folder_hash
                .entry((rn.folder_path.clone(), h))
                .or_default()
                .push(rn.rel.clone());
            continue;
        }
        let h = sha_hex(&strip_frontmatter(&text));
        remote_hash.insert(rn.rel.clone(), h.clone());
        by_folder_hash
            .entry((rn.folder_path.clone(), h))
            .or_default()
            .push(rn.rel.clone());
    }

    let mut matched = 0;
    let mut mismatched = Vec::new();
    let mut ambiguous = Vec::new();
    let mut missing = Vec::new();
    for (rel, h) in &local {
        let folder = Path::new(rel)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        // 路径头优先：全量笔记的路径是权威身份
        if let Some(rn) = by_path.get(rel).map(|i| &remote_notes[*i]) {
            state.files.insert(
                rel.clone(),
                FileState {
                    cids: rn.parts.iter().map(|(_, c)| c.clone()).collect(),
                    hash: local_full.get(rel).cloned().unwrap_or_else(|| h.clone()),
                    title: crypto::encode_name(&rn.base, &key)?,
                    parts: rn.parts.len(),
                    images_migrated: false,
                    full: true,
                },
            );
            matched += 1;
            continue;
        }
        let exact = remote_notes.iter().find(|rn| &rn.rel == rel);
        let candidate = if let Some(rn) = exact {
            if remote_hash.get(&rn.rel) == Some(h) {
                Some(rn)
            } else {
                mismatched.push(rel.clone());
                None
            }
        } else if let Some(list) = by_folder_hash.get(&(folder, h.clone())) {
            if list.len() == 1 {
                remote_notes.iter().find(|rn| rn.rel == list[0])
            } else {
                ambiguous.push(rel.clone());
                None
            }
        } else {
            None
        };
        match candidate {
            Some(rn) => {
                state.files.insert(
                    rel.clone(),
                    FileState {
                        cids: rn.parts.iter().map(|(_, c)| c.clone()).collect(),
                        hash: h.clone(),
                        title: crypto::encode_name(&rn.base, &key)?,
                        parts: rn.parts.len(),
                        images_migrated: false,
                        full: false,
                    },
                );
                matched += 1;
            }
            None => {
                if !mismatched.contains(rel) && !ambiguous.contains(rel) {
                    missing.push(rel.clone());
                }
            }
        }
    }

    let vault_abs = std::fs::canonicalize(vault)
        .unwrap_or_else(|_| vault.to_path_buf())
        .to_string_lossy()
        .to_string();
    state.vault = Some(vault_abs);
    save_state(&state)?;

    Ok(serde_json::json!({
        "ok": mismatched.is_empty() && ambiguous.is_empty(),
        "matched": matched,
        "missing": missing.len(),
        "mismatched": mismatched.len(),
        "ambiguous": ambiguous.len(),
        "remote_notes": remote_notes.len(),
        "missing_sample": missing.iter().take(5).collect::<Vec<_>>(),
        "mismatched_sample": mismatched.iter().take(5).collect::<Vec<_>>(),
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
        // 云端可能已有同名目录（上次中断/别处创建）：先认领，避免「文件夹名重复」
        let same_name = |f: &Folder| {
            f.name == part || crypto::decode_name(&f.name, &key).ok().as_deref() == Some(part)
        };
        let mut adopted = None;
        for f in cx.list_folders(&parent).await? {
            if same_name(&f) {
                adopted = Some(f.cid);
                break;
            }
        }
        let cid = match adopted {
            Some(cid) => cid,
            None => match cx.create_folder(&parent, &encoded).await {
                Ok(cid) => cid,
                Err(e) => {
                    // 并发/缓存导致列表里没看到，但云端已存在：再查一次
                    let mut found = None;
                    for f in cx.list_folders(&parent).await? {
                        if same_name(&f) {
                            found = Some(f.cid);
                            break;
                        }
                    }
                    match found {
                        Some(cid) => cid,
                        None => return Err(e),
                    }
                }
            },
        };
        state.folders.insert(path.clone(), cid.clone());
        // 增量落盘：中断后重跑能续上，不会重复建目录
        let _ = save_state(state);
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
