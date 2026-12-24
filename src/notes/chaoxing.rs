//! 学习通云笔记（noteyd）读写：列表/详情/编辑器驱动。
use super::cdp::Cdp;
use super::crypto;
use anyhow::{Result, bail};
use serde_json::Value;
use tokio::time::{Duration, sleep};

pub const NOTE_BASE: &str = "https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest";

pub struct Chaoxing {
    pub cdp: Cdp,
}

#[derive(Debug, Clone)]
pub struct Folder {
    pub cid: String,
    pub name: String,
    pub pid: i64,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub struct NoteItem {
    pub cid: String,
    pub title: String,
    pub content: String,
}

impl Chaoxing {
    pub async fn open(cdp_base: &str) -> Result<Self> {
        let mut cdp = Cdp::connect(cdp_base).await?;
        cdp.nav(NOTE_BASE, 6000).await?;
        let title = cdp.eval_str("document.title").await?;
        if title.contains("登录") {
            bail!("学习通会话无效，请在浏览器里登录后再试");
        }
        Ok(Self { cdp })
    }

    async fn api_get(&mut self, path: &str) -> Result<Value> {
        let p = serde_json::to_string(path)?;
        let js = format!(
            "fetch({p},{{credentials:'include',headers:{{'X-Requested-With':'XMLHttpRequest'}}}}).then(async r=>{{const t=await r.text();try{{return JSON.parse(t)}}catch{{return {{__raw:t}}}}}})"
        );
        self.cdp.eval(&js).await
    }

    async fn api_post(&mut self, path: &str, params: &[(&str, String)]) -> Result<Value> {
        let p = serde_json::to_string(path)?;
        let obj: serde_json::Map<String, Value> = params
            .iter()
            .map(|(k, v)| (k.to_string(), Value::String(v.clone())))
            .collect();
        let body = serde_json::to_string(&obj)?;
        let js = format!(
            "fetch({p},{{method:'POST',credentials:'include',headers:{{'X-Requested-With':'XMLHttpRequest','Content-Type':'application/x-www-form-urlencoded; charset=UTF-8'}},body:new URLSearchParams({body})}}).then(async r=>{{const t=await r.text();try{{return JSON.parse(t)}}catch{{return {{__raw:t}}}}}})"
        );
        self.cdp.eval(&js).await
    }

    /// 打开一次云盘（cldisk），让浏览器拿到 cldisk 域 cookie（下载图片要用）。
    pub async fn ensure_cldisk(&mut self) -> Result<()> {
        self.cdp
            .nav("https://i.chaoxing.com/base?ws=1", 5000)
            .await?;
        let pan = self
            .cdp
            .eval_str(
                r"(()=>{const e=[...document.querySelectorAll('[onclick*=setUrl]')].find(x=>/云盘/.test(x.getAttribute('name')||x.innerText));if(!e)return '';const m=(e.getAttribute('onclick')||'').match(/setUrl\('[^']*','([^']+)'/);return m?m[1]:''})()",
            )
            .await?;
        if pan.starts_with("http") {
            self.cdp.nav(&pan, 6000).await?;
        }
        Ok(())
    }

    pub async fn list_folders(&mut self, parent: &str) -> Result<Vec<Folder>> {
        let path = if parent == "root" {
            "/pc/note_notebook/getNotebooksLatest?querySubFolder=0&pageSize=1000".to_string()
        } else {
            format!(
                "/pc/note_notebook/getNotebooksLatest?querySubFolder=1&notebookCid={parent}&pageSize=1000"
            )
        };
        let v = self.api_get(&path).await?;
        let key = crypto::load_key().ok();
        let mut out = Vec::new();
        for b in v["msg"]["list"].as_array().cloned().unwrap_or_default() {
            let raw_name = b["name"].as_str().unwrap_or("").to_string();
            let name = match (&key, crypto::is_encoded_name(&raw_name)) {
                (Some(k), true) => crypto::decode_name(&raw_name, k).unwrap_or(raw_name.clone()),
                _ => raw_name.clone(),
            };
            out.push(Folder {
                cid: b["cid"].as_str().unwrap_or("").to_string(),
                name,
                pid: b["pid"].as_i64().unwrap_or(0),
                count: b["count"].as_i64().unwrap_or(0),
            });
        }
        Ok(out)
    }

    pub async fn find_folder(&mut self, name: &str) -> Result<Option<Folder>> {
        Ok(self
            .list_folders("root")
            .await?
            .into_iter()
            .find(|f| f.name == name))
    }

    pub async fn notebook_count(&mut self, cid: &str) -> Result<i64> {
        let v = self
            .api_get(&format!("/pc/note_notebook/getNotebook?cid={cid}"))
            .await?;
        Ok(v["msg"]["notebook"]["note_count"].as_i64().unwrap_or(0))
    }

    pub async fn list_notes(&mut self, folder_cid: &str) -> Result<Vec<NoteItem>> {
        let path = format!(
            "/pc/note_note/myNotesLatest?notebookCid={folder_cid}&kw=&offsetValue=&top=0&maxW=80&pageSize=1000&showCollection=0&searchType=0&_t=1"
        );
        let v = self.api_get(&path).await?;
        let key = crypto::load_key().ok();
        let mut out = Vec::new();
        for n in v["msg"]["list"].as_array().cloned().unwrap_or_default() {
            let raw = n["title"].as_str().unwrap_or("").to_string();
            let title = match (&key, crypto::is_encoded_name(&raw)) {
                (Some(k), true) => crypto::decode_name(&raw, k).unwrap_or(raw.clone()),
                _ => raw.clone(),
            };
            out.push(NoteItem {
                cid: n["cid"].as_str().unwrap_or("").to_string(),
                title,
                content: n["content"].as_str().unwrap_or("").to_string(),
            });
        }
        Ok(out)
    }

    pub async fn note_content(&mut self, cid: &str) -> Result<String> {
        let v = self
            .api_get(&format!(
                "/pc/note_note/getNoteDetail?cid={cid}&needCoopResource=0"
            ))
            .await?;
        Ok(v["msg"]["note"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    pub async fn create_folder(&mut self, parent: &str, name: &str) -> Result<String> {
        let cid = uuid();
        let v = self
            .api_post(
                "/pc/note_notebook/createNotebookLatest",
                &[
                    ("name", encode_component(name)),
                    ("notebookPCid", parent.to_string()),
                    ("cid", cid.clone()),
                    ("sort", "1".into()),
                    ("_t", now_ms().to_string()),
                ],
            )
            .await?;
        if v["result"].as_i64() != Some(1) {
            bail!("建文件夹失败: {v}");
        }
        // 服务端可能换 cid，重新查
        sleep(Duration::from_millis(800)).await;
        if let Some(f) = self
            .list_folders(parent)
            .await?
            .into_iter()
            .find(|f| f.name == name)
        {
            return Ok(f.cid);
        }
        Ok(cid)
    }

    pub async fn delete_notes(&mut self, cids: &[String]) -> Result<()> {
        if cids.is_empty() {
            return Ok(());
        }
        let v = self
            .api_post(
                "/pc/note_note/deleteNoteInBulk",
                &[("noteCids", cids.join(",")), ("_t", now_ms().to_string())],
            )
            .await?;
        let ok = v["result"].as_i64() == Some(1)
            || v["msg"].as_str().unwrap_or("").contains("不存在或已删除");
        if !ok {
            bail!("删除笔记失败: {v}");
        }
        Ok(())
    }

    pub async fn delete_folder(&mut self, cid: &str) -> Result<()> {
        let v = self
            .api_post(
                "/pc/note_notebook/deleteNotebookInBulk",
                &[
                    ("notebookCids", cid.to_string()),
                    ("_t", now_ms().to_string()),
                ],
            )
            .await?;
        if v["result"].as_i64() != Some(1) {
            bail!("删文件夹失败: {v}");
        }
        Ok(())
    }

    pub async fn update_note(&mut self, cid: &str, title: &str, body: &str) -> Result<()> {
        let url = format!("https://noteyd.chaoxing.com/pc/{cid}?isEdit=1&type=1");
        let mut ready = false;
        for _ in 0..3 {
            self.cdp.nav(&url, 5000).await?;
            for _ in 0..20 {
                let has = self
                    .cdp
                    .eval("!!document.querySelector('.ProseMirror')")
                    .await?;
                if has.as_bool() == Some(true) {
                    ready = true;
                    break;
                }
                sleep(Duration::from_millis(500)).await;
            }
            if ready {
                break;
            }
        }
        if !ready {
            bail!("编辑页没有加载");
        }
        let t = serde_json::to_string(title)?;
        self.cdp
            .eval(&format!(
                "(()=>{{const t=document.querySelector('textarea.noteTitle');if(t){{t.focus();t.value={t};t.dispatchEvent(new Event('input',{{bubbles:true}}));t.dispatchEvent(new Event('change',{{bubbles:true}}));}}}})()"
            ))
            .await?;
        self.cdp
            .eval("document.querySelector('.ProseMirror').focus()")
            .await?;
        self.cdp.eval("document.execCommand('selectAll')").await?;
        let chars: Vec<char> = body.chars().collect();
        for chunk in chars.chunks(3000) {
            let s: String = chunk.iter().collect();
            self.cdp.insert_text(&s).await?;
            sleep(Duration::from_millis(120)).await;
        }
        sleep(Duration::from_millis(2500)).await;
        self.cdp
            .click_js("document.querySelector('#y-finish')")
            .await?;
        sleep(Duration::from_millis(6000)).await;
        Ok(())
    }

    pub async fn create_note(&mut self, folder: &str, title: &str, body: &str) -> Result<String> {
        let key = super::crypto::load_key().ok();
        let wanted = key
            .as_ref()
            .and_then(|k| super::crypto::decode_name(title, k).ok())
            .unwrap_or_else(|| title.to_string());
        let existing = self.list_notes(folder).await?;
        // 上次中断可能已创建成功但没拿到 cid：同名（名称确定性加密）直接认领
        if let Some(n) = existing.iter().find(|n| n.title == wanted) {
            return Ok(n.cid.clone());
        }
        let before: std::collections::HashSet<String> =
            existing.iter().map(|n| n.cid.clone()).collect();
        let url = format!(
            "https://noteyd.chaoxing.com/pc/note_notebook/jumpToAddNote?notebookCid={folder}&showRichTextEidtor=1"
        );
        let mut ready = false;
        for _ in 0..3 {
            self.cdp.nav(&url, 5000).await?;
            for _ in 0..20 {
                let has = self
                    .cdp
                    .eval("!!document.querySelector('textarea.noteTitle')")
                    .await?;
                if has.as_bool() == Some(true) {
                    ready = true;
                    break;
                }
                sleep(Duration::from_millis(500)).await;
            }
            if ready {
                break;
            }
        }
        if !ready {
            bail!("编辑器没有标题输入框（页面未加载）");
        }
        sleep(Duration::from_millis(600)).await;
        let t = serde_json::to_string(title)?;
        let ok = self
            .cdp
            .eval(&format!(
                "(()=>{{const t=document.querySelector('textarea.noteTitle');if(!t)return false;t.focus();t.value={t};t.dispatchEvent(new Event('input',{{bubbles:true}}));t.dispatchEvent(new Event('change',{{bubbles:true}}));return true;}})()"
            ))
            .await?;
        if ok.as_bool() != Some(true) {
            bail!("编辑器没有标题输入框");
        }
        self.cdp.eval("document.querySelector('.ProseMirror')&&document.querySelector('.ProseMirror').focus()").await?;
        // 必须按字符切，按字节切会把多字节汉字的边界劈开
        let chars: Vec<char> = body.chars().collect();
        for chunk in chars.chunks(3000) {
            let s: String = chunk.iter().collect();
            self.cdp.insert_text(&s).await?;
            sleep(Duration::from_millis(120)).await;
        }
        sleep(Duration::from_millis(700)).await;
        self.cdp
            .click_js("document.querySelector('#y-finish')")
            .await?;
        // 编辑器的「完成」可能回到笔记本列表，也可能停在编辑页：以服务端新增的笔记为准
        for _ in 0..40 {
            sleep(Duration::from_millis(500)).await;
            if let Ok(notes) = self.list_notes(folder).await {
                if let Some(n) = notes.iter().find(|n| !before.contains(&n.cid)) {
                    return Ok(n.cid.clone());
                }
            }
        }
        let body = self
            .cdp
            .eval_str("document.body.innerText")
            .await
            .unwrap_or_default();
        bail!(
            "创建笔记超时 url={} body={}",
            self.cdp.url().await.unwrap_or_default(),
            body.chars().take(120).collect::<String>()
        );
    }
}

pub fn encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

pub fn uuid() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

pub fn strip_frontmatter(s: &str) -> String {
    if s.starts_with("---") {
        if let Some(i) = s[3..].find("\n---") {
            let start = 3 + i;
            if let Some(j) = s[start + 4..].find('\n') {
                return s[start + 4 + j + 1..].to_string();
            }
            return s[start + 4..].to_string();
        }
    }
    s.to_string()
}

pub fn sanitize_title(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let t = t.trim();
    if t.is_empty() {
        "untitled".into()
    } else {
        t.chars().take(80).collect()
    }
}

pub fn decode_note_text(raw: &str) -> Result<String> {
    if crypto::is_encrypted(raw) {
        crypto::decrypt_text(raw)
    } else {
        Ok(html_unescape(raw))
    }
}

fn html_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}
