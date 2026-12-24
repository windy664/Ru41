//! `ru41 notes ...` 子命令实现。
use super::chaoxing::{Chaoxing, decode_note_text, sanitize_title, strip_frontmatter};
use super::{cldisk, crypto, files, sync};
use crate::ingress::cli::NotesCommand as Cmd;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub async fn run(cdp: &str, cmd: &Cmd) -> Result<Value> {
    let mut cx = Chaoxing::open(cdp).await?;
    let out = match cmd {
        Cmd::Folders { parent } => {
            let list = cx.list_folders(parent).await?;
            let arr: Vec<_> = list
                .iter()
                .map(|f| json!({"name": f.name, "cid": f.cid, "pid": f.pid, "count": f.count}))
                .collect();
            Value::Array(arr)
        }
        Cmd::Status => match cx.find_folder("Vault").await? {
            Some(v) => {
                let count = cx.notebook_count(&v.cid).await?;
                json!({"ok": true, "folder": "Vault", "cid": v.cid, "notes": count})
            }
            None => json!({"ok": true, "folder": null}),
        },
        Cmd::Bootstrap {
            folder,
            vault,
            depth,
        } => sync::bootstrap(&mut cx, folder, vault, *depth).await?,
        Cmd::Run {
            folder,
            vault,
            depth,
            images_only,
            full,
        } => sync::run(&mut cx, folder, vault, *depth, *images_only, *full).await?,
        Cmd::Pull { folder, out, depth } => {
            let key = crypto::load_key()?;
            let mut manifest = super::files::load_local();
            if manifest.files.is_empty() {
                if let Some(m) = super::files::load_cloud(&mut cx, folder).await? {
                    manifest = m;
                    let _ = super::files::save_local(&manifest);
                }
            }
            let meta = if manifest.files.is_empty() {
                None
            } else {
                let m = super::cldisk::meta(&mut cx).await?;
                super::cldisk::back_to_notes(&mut cx).await?;
                Some(m)
            };
            let (pulled, folders) =
                pull_folder(&mut cx, folder, out, *depth, &manifest, &key, meta.as_ref()).await?;
            json!({"ok": true, "pulled": pulled, "folders": folders})
        }
        Cmd::Push {
            folder,
            file,
            title,
        } => {
            let text = std::fs::read_to_string(file)?;
            let body = strip_frontmatter(&text);
            let base = title.clone().unwrap_or_else(|| {
                sanitize_title(
                    Path::new(file)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("untitled"),
                )
            });
            let parts = crypto::split_for_limit(&body, true, true)?;
            let n = parts.len();
            let mut cids = Vec::new();
            for (i, part) in parts.iter().enumerate() {
                let t = if n > 1 {
                    format!(
                        "{}~{}/{}",
                        base.chars().take(24).collect::<String>(),
                        i + 1,
                        n
                    )
                } else {
                    base.clone()
                };
                let payload = crypto::encrypt_text(part, true, true)?;
                cids.push(cx.create_note(folder, &t, &payload).await?);
            }
            json!({"ok": true, "parts": n, "cids": cids})
        }
        Cmd::Mkfolder { parent, name } => {
            let cid = cx.create_folder(parent, name).await?;
            json!({"ok": true, "cid": cid})
        }
        Cmd::Rmfolder { cid } => {
            cx.delete_folder(cid).await?;
            json!({"ok": true})
        }
    };
    cx.cdp.close().await;
    Ok(out)
}

async fn pull_folder(
    cx: &mut Chaoxing,
    folder: &str,
    out: &Path,
    depth: u32,
    manifest: &super::files::Manifest,
    key: &[u8; 32],
    meta: Option<&super::cldisk::Meta>,
) -> Result<(usize, usize)> {
    std::fs::create_dir_all(out)?;
    let notes = cx.list_notes(folder).await?;
    let mut groups: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    for n in &notes {
        let (base, part) = split_part(&n.title);
        groups.entry(base).or_default().push((part, n.cid.clone()));
    }
    let mut pulled = 0;
    for (base, mut arr) in groups {
        if base == "_manifest" {
            continue;
        }
        arr.sort_by_key(|(p, _)| *p);
        let mut text = String::new();
        for (_, cid) in &arr {
            let raw = cx.note_content(cid).await?;
            text.push_str(&decode_note_text(&raw)?);
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
        let text = if let Some(m) = meta {
            super::files::restore_refs(m, out, &text, manifest, key).await?
        } else {
            text
        };
        std::fs::write(out.join(format!("{}.md", sanitize_title(&base))), text)?;
        pulled += 1;
    }
    let mut subdirs = 0;
    if depth > 0 {
        for f in cx.list_folders(folder).await? {
            let sub = out.join(sanitize_title(&f.name));
            let (p, s) = Box::pin(pull_folder(
                cx,
                &f.cid,
                &sub,
                depth - 1,
                manifest,
                key,
                meta,
            ))
            .await?;
            pulled += p;
            subdirs += 1 + s;
        }
    }
    Ok((pulled, subdirs))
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
