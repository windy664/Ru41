//! 云盘（cldisk）目录/上传/下载：真·同路径文件夹。
use super::chaoxing::{Chaoxing, NOTE_BASE, encode_component};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::collections::HashMap;

pub fn id_str(v: &Value) -> String {
    v.as_str()
        .map(|x| x.to_string())
        .or_else(|| v.as_u64().map(|x| x.to_string()))
        .unwrap_or_default()
}

#[derive(Clone)]
pub struct Meta {
    pub cookie: String,
    pub chaoxing_cookie: String,
    pub p_token: String,
    pub root_id: String,
    pub root_enc: String,
    pub cx_token: String,
    pub puid: String,
    pub fid: String,
}

pub async fn meta(cx: &mut Chaoxing) -> Result<Meta> {
    cx.ensure_cldisk().await?;
    let root_id = cx.cdp.eval_str("String(getCurrentFolderId())").await?;
    let cx_token = cx
        .cdp
        .eval_str("typeof cx_p_token!=='undefined'?String(cx_p_token):''")
        .await?;
    let root_enc = cx
        .cdp
        .eval_str(
            "(()=>{const r=performance.getEntriesByType('resource').map(e=>e.name).filter(u=>u.includes('listres'));const u=r[r.length-1]||'';const m=u.match(/[?&]enc=([^&]*)/);return m?m[1]:''})()",
        )
        .await?;
    let cookies = cx.cdp.cookies().await?;
    let mut ck: HashMap<String, String> = HashMap::new();
    let mut ch: HashMap<String, String> = HashMap::new();
    let mut p_token = String::new();
    for (name, value, domain) in cookies {
        if domain.ends_with("chaoxing.com") || domain.ends_with("cldisk.com") {
            ch.insert(name.clone(), value.clone());
            if domain.ends_with("cldisk.com") || !ck.contains_key(&name) {
                ck.insert(name.clone(), value.clone());
            }
            if domain.ends_with("cldisk.com") && name == "p_auth_token" {
                p_token = value;
            }
        }
    }
    let puid = ck.get("_uid").cloned().unwrap_or_default();
    let fid = ck.get("fid").cloned().unwrap_or_default();
    if root_id.is_empty() || root_enc.is_empty() || cx_token.is_empty() {
        bail!(
            "拿不到云盘根目录信息（root={root_id} enc_len={} cx_len={})",
            root_enc.len(),
            cx_token.len()
        );
    }
    Ok(Meta {
        cookie: ck
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
        chaoxing_cookie: ch
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
        p_token,
        root_id,
        root_enc,
        cx_token,
        puid,
        fid,
    })
}

pub async fn list(meta: &Meta, parent_id: &str) -> Result<Vec<Value>> {
    let url = format!(
        "https://pan-yz.cldisk.com/opt/listres?puid={}&shareid=0&parentId={}&page=1&size=100&enc={}&filterType=&orderField=default&orderType=desc",
        meta.puid, parent_id, meta.root_enc
    );
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0")
        .build()?;
    let resp = client
        .get(url)
        .header("Cookie", &meta.cookie)
        .header("p-auth-token", &meta.p_token)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Referer", "https://pan-yz.cldisk.com/pcuserpan/index")
        .send()
        .await?;
    let v: Value = resp.json().await.context("listres 不是 JSON")?;
    Ok(v["list"].as_array().cloned().unwrap_or_default())
}

pub async fn ensure_folder(
    meta: &Meta,
    cache: &mut HashMap<String, String>,
    parent_id: &str,
    rel: &str,
    name: &str,
) -> Result<String> {
    if let Some(id) = cache.get(rel) {
        return Ok(id.clone());
    }
    let children = list(meta, parent_id).await?;
    if let Some(f) = children
        .iter()
        .find(|x| x["type"].as_i64() == Some(2) && x["name"].as_str() == Some(name))
    {
        let id = id_str(&f["id"]);
        cache.insert(rel.to_string(), id.clone());
        return Ok(id);
    }
    let body = format!(
        "parentId={}&name={}&selectDlid=onlyme&newfileid=0&cx_p_token={}",
        parent_id,
        encode_component(name),
        meta.cx_token
    );
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0")
        .build()?;
    let resp = client
        .post("https://pan-yz.cldisk.com/opt/newRootfolder")
        .header("Cookie", &meta.cookie)
        .header(
            "Content-Type",
            "application/x-www-form-urlencoded; charset=UTF-8",
        )
        .header("X-Requested-With", "XMLHttpRequest")
        .header(
            "Referer",
            "https://pan-yz.cldisk.com/pcuserpan/createFolder?userFavoriteDir=false",
        )
        .header("Origin", "https://pan-yz.cldisk.com")
        .header("Accept", "application/json, text/javascript, */*; q=0.01")
        .header("p-auth-token", "")
        .body(body.clone())
        .send()
        .await?;
    let v: Value = resp.json().await.context("newRootfolder 不是 JSON")?;
    if v["success"].as_bool() != Some(true) {
        bail!("建云盘文件夹失败: {v}");
    }
    let id = id_str(&v["data"]["id"]);
    cache.insert(rel.to_string(), id.clone());
    Ok(id)
}

pub async fn upload(meta: &Meta, folder_id: &str, name: &str, bytes: Vec<u8>) -> Result<Value> {
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0")
        .build()?;
    let tok: Value = client
        .get("https://pan-yz.chaoxing.com/api/token/uservalid")
        .header("Cookie", &meta.chaoxing_cookie)
        .send()
        .await?
        .json()
        .await?;
    let token = tok["_token"]
        .as_str()
        .ok_or_else(|| anyhow!("云盘 token 失败: {tok}"))?;
    let part = reqwest::multipart::Part::bytes(bytes)
        .file_name(name.to_string())
        .mime_str("application/octet-stream")?;
    let form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("puid", meta.puid.clone())
        .text("fldid", folder_id.to_string())
        .text("folderUpload", "false")
        .text("_token", token.to_string())
        .text("fid", meta.fid.clone());
    let resp = client
        .post(format!(
            "https://pan-yz.cldisk.com/pcuserpanUpload/uploadUserFile?uploadtype=normal&prdid=-1&_token={token}&puid={}&fldid={folder_id}",
            meta.puid
        ))
        .header("Cookie", &meta.cookie)
        .header("Referer", "https://pan-yz.cldisk.com/pcuserpan/upload?bigFile=false")
        .multipart(form)
        .send()
        .await?;
    let raw = resp.text().await?;
    let v: Value = serde_json::from_str(&raw).context("上传响应不是 JSON")?;
    if v["result"].as_bool() != Some(true) {
        bail!("上传失败: {}", raw.chars().take(200).collect::<String>());
    }
    Ok(v)
}

pub async fn download(meta: &Meta, resid: &str, encrypted_id: &str) -> Result<Vec<u8>> {
    let url = format!(
        "https://pan-yz.cldisk.com/download/downloadFileV2?fleid={resid}&puid={}&currentFolderId=&encryptedId={encrypted_id}&p_auth_token={}",
        meta.puid, meta.p_token
    );
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0")
        .build()?;
    let resp = client
        .get(url)
        .header("Cookie", &meta.cookie)
        .header("Referer", "https://pan-yz.cldisk.com/pcuserpan/index")
        .send()
        .await?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        bail!(
            "下载失败: {status} {}",
            String::from_utf8_lossy(&bytes[..bytes.len().min(100)])
        );
    }
    Ok(bytes.to_vec())
}

pub async fn back_to_notes(cx: &mut Chaoxing) -> Result<()> {
    cx.cdp.nav(NOTE_BASE, 4000).await?;
    Ok(())
}
