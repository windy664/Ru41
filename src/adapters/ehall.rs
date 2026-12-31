//! ehall 事务中心客户端：复用 Ru41 的 CAS TGT / cookie，只读页签与卡片。
//!
//! 登录链路与 jwxt 同源：CAS TGT → 换 ehall 的 ST（service=`/shiro-cas`）
//! → 种下 ehall 的 Authorization/customsid；之后走只读 JSON API。
//! 不把 Cookie/JWT 交给前端；launch 只返回一次性 ST 的启动 URL。

use crate::{
    adapters::{
        bpm_directory::{
            ALL_USERS_PATH, BpmOrgNode, BpmUser, BpmUserPage, DEPARTMENT_USERS_PATH, ORG_TREE_PATH,
            parse_org_nodes, parse_user_page,
        },
        cas_login::{CasClient, CasConfig, Session, host_of, truncate},
    },
    bootstrap::config::Config,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;

pub const EHALL_BASE: &str = "https://ehall.gzus.edu.cn";
pub const EHALL_SERVICE: &str = "https://ehall.gzus.edu.cn/shiro-cas";
const MY_PAGE_PATH: &str = "/api/global/templateType/myPage";
const AFFAIRS_PATH: &str = "/api/affair/uis/affairs?pageNum=1&pageSize=100";

#[derive(Clone, Debug)]
pub struct EhallConfig {
    pub base: String,
    pub service: String,
    pub cas: CasConfig,
    pub jwxt_cas: CasConfig,
    pub jwxt_session_path: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct JwxtLogin {
    username: Option<String>,
    password: Option<String>,
    cas_base: Option<String>,
    cas_modulus: Option<String>,
    cas_exponent: Option<String>,
    session_path: Option<String>,
}

impl EhallConfig {
    pub fn from_config(config: &Config) -> Result<Self> {
        let jwxt: JwxtLogin = config
            .sources
            .get("jwxt")
            .context("读取 [sources.jwxt] 失败（affairs 复用其 CAS 凭证/会话）")?;
        let username = std::env::var("RU41_JWXT_USERNAME")
            .ok()
            .or(jwxt.username)
            .filter(|value| !value.trim().is_empty());
        let password = std::env::var("RU41_JWXT_PASSWORD")
            .ok()
            .or(jwxt.password)
            .filter(|value| !value.trim().is_empty());
        let cas_base = std::env::var("RU41_CAS_BASE")
            .ok()
            .or(jwxt.cas_base)
            .unwrap_or_else(|| cas_captcha::GZUS_CAS_BASE.to_owned());
        let cas_modulus = jwxt
            .cas_modulus
            .unwrap_or_else(|| cas_captcha::GZUS_CAS_MODULUS.to_owned());
        let cas_exponent = jwxt
            .cas_exponent
            .unwrap_or_else(|| cas_captcha::GZUS_CAS_EXPONENT.to_owned());
        let jwxt_session_path = jwxt
            .session_path
            .map(PathBuf::from)
            .unwrap_or_else(|| Config::resolve_data_dir().join("jwxt/session.json"));
        let session_path = Config::resolve_data_dir().join("ehall/session.json");
        let service =
            std::env::var("RU41_EHALL_SERVICE").unwrap_or_else(|_| EHALL_SERVICE.to_owned());
        let base = std::env::var("RU41_EHALL_BASE").unwrap_or_else(|_| EHALL_BASE.to_owned());
        let mut extra_hosts = vec![host_of(&base)];
        extra_hosts.retain(|host| !host.is_empty());
        let ehall_service = service.clone();
        let cas = CasConfig {
            cas_base,
            modulus: cas_modulus,
            exponent: cas_exponent,
            username,
            password,
            service,
            session_path,
            extra_hosts,
        };
        let mut jwxt_cas = cas.clone();
        jwxt_cas.service = "https://jwxt.gzus.edu.cn/sso/lyiotlogin".to_owned();
        jwxt_cas.session_path = jwxt_session_path.clone();
        jwxt_cas.extra_hosts.push("jwxt.gzus.edu.cn".to_owned());
        Ok(Self {
            base,
            service: ehall_service,
            jwxt_session_path,
            cas,
            jwxt_cas,
        })
    }
}

pub struct EhallClient {
    cas: CasClient,
    jwxt: CasClient,
    base: String,
    jwxt_session_path: PathBuf,
}

impl EhallClient {
    pub fn new(config: EhallConfig) -> Self {
        let base = config.base.trim_end_matches('/').to_owned();
        let jwxt_session_path = config.jwxt_session_path.clone();
        Self {
            cas: CasClient::new(config.cas),
            jwxt: CasClient::new(config.jwxt_cas),
            base,
            jwxt_session_path,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// 确保 ehall 会话可用：复用 ehall TGT → 复用 jwxt TGT → 自动登录。
    pub async fn ensure(&self) -> Result<()> {
        if self.probe().await.is_ok() {
            return Ok(());
        }
        self.refresh_session().await
    }

    /// BPM 页面有自己的 `BPM_SID`：首次访问 `/bpm/...` 时 ehall 会走
    /// `/auth?service=...` 用现有 Authorization 会话种下它（并 302 回原地址）；
    /// 所以这里只需要保证 ehall 主会话有效，不要提前要求 BPM_SID 已存在。
    pub async fn ensure_bpm(&self) -> Result<()> {
        self.ensure().await
    }

    async fn refresh_session(&self) -> Result<()> {
        let mut had_tgt = false;
        if let Some(tgt) = self.cas.load_session().cas_tgt {
            had_tgt = true;
            if self.establish(&tgt).await.is_ok() && self.probe().await.is_ok() {
                return Ok(());
            }
        }
        // 复用 jwxt 的 TGT（同一套 CAS，只换 service）。
        if let Some(session) = read_session(&self.jwxt_session_path)
            && let Some(tgt) = session.cas_tgt
        {
            had_tgt = true;
            self.cas.persist_tgt(&tgt)?;
            if self.establish(&tgt).await.is_ok() && self.probe().await.is_ok() {
                return Ok(());
            }
        }
        if had_tgt {
            let _ = self.cas.clear_tgt();
        }
        let tgt = self
            .cas
            .auto_login(3)
            .await
            .context("ehall 登录失败：需要有效 TGT 或 [sources.jwxt]/RU41_JWXT_* 账密")?;
        self.establish(&tgt).await?;
        self.probe().await?;
        Ok(())
    }

    async fn refresh_bpm_session(&self) -> Result<()> {
        let mut had_tgt = false;
        if let Some(tgt) = self.cas.load_session().cas_tgt {
            had_tgt = true;
            if self.establish(&tgt).await.is_ok() {
                return Ok(());
            }
        }
        if let Some(tgt) = read_session(&self.jwxt_session_path).and_then(|s| s.cas_tgt) {
            had_tgt = true;
            let _ = self.cas.persist_tgt(&tgt);
            if self.establish(&tgt).await.is_ok() {
                return Ok(());
            }
        }
        if had_tgt {
            let _ = self.cas.clear_tgt();
        }
        let tgt = self
            .cas
            .auto_login(3)
            .await
            .context("ehall 登录失败：需要有效 TGT 或 [sources.jwxt]/RU41_JWXT_* 账密")?;
        self.establish(&tgt).await?;
        Ok(())
    }

    fn absolute_url(&self, url_or_path: &str) -> String {
        if url_or_path.starts_with("http://") || url_or_path.starts_with("https://") {
            url_or_path.to_owned()
        } else if url_or_path.starts_with('/') {
            format!("{}{}", self.base, url_or_path)
        } else {
            format!("{}/{}", self.base, url_or_path)
        }
    }

    fn looks_like_login(final_url: &str, body: &str) -> bool {
        final_url.contains("/lyuapServer/login")
            || body.contains("lyuapServer/login")
            || body.contains("id=\"fm1\"")
            || body.contains("id='fm1'")
    }

    /// 带会话 GET 文本；BPM_SID 缺失或上游落回 CAS 登录页时自动重登一次。
    pub async fn get_authed_text(&self, url_or_path: &str) -> Result<String> {
        self.ensure_bpm().await?;
        let url = self.absolute_url(url_or_path);
        let (final_url, body) = self.cas.get_text(&url).await?;
        if !Self::looks_like_login(&final_url, &body) && !body.contains("lyuapServer/login") {
            return Ok(body);
        }
        self.refresh_bpm_session().await?;
        let (final_url, body) = self.cas.get_text(&url).await?;
        anyhow::ensure!(
            !Self::looks_like_login(&final_url, &body),
            "ehall 会话已失效（落点 {}）",
            truncate(&final_url, 100)
        );
        Ok(body)
    }

    pub async fn get_path_json(&self, path: &str) -> Result<Value> {
        let body = self.get_authed_text(path).await?;
        serde_json::from_str(&body).context("ehall 响应不是合法 JSON")
    }

    /// 取 BPM 表单 HTML（`/bpm/r?wf_num=...&wf_processid=...`）。
    pub async fn bpm_form_html(&self, card_url: &str) -> Result<String> {
        let body = self.get_authed_text(card_url).await?;
        anyhow::ensure!(
            body.contains("linkeyform"),
            "ehall 表单页面缺少 linkeyform（可能已关闭/无权限或页面异常）"
        );
        Ok(body)
    }

    /// 人员选择器（传阅/选人弹窗）左侧的组织架构树。
    ///
    /// `parent = None` 取根节点；传父节点会按 `id` 展开它的直接子部门。
    /// 节点 `state=closed` 表示还有下一级，需要再用该节点请求一次。
    pub async fn bpm_org_nodes(&self, parent: Option<&BpmOrgNode>) -> Result<Vec<BpmOrgNode>> {
        let mut path = ORG_TREE_PATH.to_owned();
        if let Some(parent) = parent {
            path.push_str("&id=");
            path.push_str(&encode_uri_component(&parent.id));
            if !parent.org_class.is_empty() {
                path.push_str("&OrgClass=");
                path.push_str(&encode_uri_component(&parent.org_class));
            }
            if !parent.dtype.is_empty() {
                path.push_str("&dtype=");
                path.push_str(&encode_uri_component(&parent.dtype));
            }
        }
        let body = self.get_authed_text(&path).await?;
        parse_org_nodes(&body)
    }

    /// 人员选择器的「所有用户列表」（与传阅弹窗右侧完全同一个数据源）。
    ///
    /// `search` 交给服务端 `searchStr`，**只匹配 Userid 前缀，不匹配中文名**。
    pub async fn bpm_users(
        &self,
        page: u32,
        rows: u32,
        search: Option<&str>,
    ) -> Result<BpmUserPage> {
        let mut path = format!(
            "{ALL_USERS_PATH}&page={}&rows={}&sort=SortNumber&order=asc",
            page.max(1),
            rows.clamp(1, 5000)
        );
        if let Some(search) = search.filter(|value| !value.trim().is_empty()) {
            path.push_str("&searchStr=");
            path.push_str(&encode_uri_component(search.trim()));
        }
        let body = self.get_authed_text(&path).await?;
        parse_user_page(&body)
    }

    /// 部门下的人员列表（人员选择器点开某个部门/班级）。
    pub async fn bpm_department_users(
        &self,
        org_class: &str,
        folder_id: &str,
        page: u32,
        rows: u32,
        search: Option<&str>,
    ) -> Result<BpmUserPage> {
        let mut path = format!(
            "{DEPARTMENT_USERS_PATH}&OrgClass={}&Folderid={}&page={}&rows={}&sort=SortNumber&order=asc",
            encode_uri_component(org_class),
            encode_uri_component(folder_id),
            page.max(1),
            rows.clamp(1, 5000)
        );
        if let Some(search) = search.filter(|value| !value.trim().is_empty()) {
            path.push_str("&searchStr=");
            path.push_str(&encode_uri_component(search.trim()));
        }
        let body = self.get_authed_text(&path).await?;
        parse_user_page(&body)
    }

    /// 全量拉取所有用户（分页串行，避免单次响应过大）。
    ///
    /// 27k 人约 28 页（默认每页 1000）。返回 `(total, users)`，以服务端
    /// `total` 为准；若中途页为空则提前结束（上游异常时不无限循环）。
    pub async fn bpm_all_users(&self, rows_per_page: u32) -> Result<(usize, Vec<BpmUser>)> {
        let rows = rows_per_page.clamp(1, 5000);
        let mut page = 1u32;
        let mut users = Vec::new();
        let total = loop {
            let chunk = self.bpm_users(page, rows, None).await?;
            let total = chunk.total;
            if chunk.rows.is_empty() {
                break total;
            }
            users.extend(chunk.rows);
            if users.len() >= total || page >= 1000 {
                break total;
            }
            page += 1;
        };
        Ok((total, users))
    }

    /// 取 BPM 审批/规则页（`/bpm/rule?wf_num=...&wf_docunid=...`）。
    /// 用于读取审批意见里平台回填的邮箱重置密码。
    pub async fn bpm_rule_html(&self, wf_num: &str, doc_unid: &str) -> Result<String> {
        let path = format!("/bpm/rule?wf_num={wf_num}&wf_docunid={doc_unid}");
        self.get_authed_text(&path).await
    }

    /// 通用 BPM POST（草稿保存、退回等非 `EndUserTask` 动作）。
    ///
    /// `path_and_query` 例如 `rule?wf_num=R_S003_B031`（暂存）；
    /// 正常提交仍走 [`Self::bpm_submit`]。
    pub async fn bpm_post_form(
        &self,
        path_and_query: &str,
        fields: &[(String, String)],
    ) -> Result<String> {
        self.post_bpm_form(path_and_query, fields).await
    }

    /// 我发起的流程（「申请中」）：`data.list[].orunid` 即 BPM 的 `wf_docunid`。
    pub async fn my_apply_tasks(&self, page_size: usize) -> Result<Value> {
        let path = format!(
            "/api/bpm/processes/tasks/apply?pageNum=1&pageSize={}",
            page_size.clamp(1, 100)
        );
        self.get_json(&path).await
    }

    /// 提交 BPM 表单。返回上游 JSON 文本。
    pub async fn bpm_submit(&self, pairs: &[(String, String)]) -> Result<String> {
        self.ensure_bpm().await?;
        let url = format!("{}/bpm/r?wf_num=R_S003_B035", self.base);
        let (final_url, body) = self.cas.post_form(&url, pairs).await?;
        if !Self::looks_like_login(&final_url, &body) {
            return Ok(body);
        }
        self.refresh_bpm_session().await?;
        let (final_url, body) = self.cas.post_form(&url, pairs).await?;
        anyhow::ensure!(
            !Self::looks_like_login(&final_url, &body),
            "ehall 会话已失效（落点 {}）",
            truncate(&final_url, 100)
        );
        Ok(body)
    }

    /// GET `/xglckz/{path}` 并解析 JSON（学工动态表单接口）。
    pub async fn xglckz_json(&self, path_and_query: &str) -> Result<Value> {
        let path = format!("/xglckz/{}", path_and_query.trim_start_matches('/'));
        let body = self.get_authed_text(&path).await?;
        serde_json::from_str(&body).context("学工流程接口响应不是合法 JSON")
    }

    async fn establish(&self, tgt: &str) -> Result<()> {
        self.cas
            .establish(tgt, Some("/lyuapServer/login"))
            .await
            .context("ehall 验票失败")?;
        Ok(())
    }

    async fn probe(&self) -> Result<()> {
        let body = self.get_text(MY_PAGE_PATH).await?;
        let value: Value = serde_json::from_str(&body).context("ehall myPage 不是 JSON")?;
        if value.get("login").is_some_and(|value| value == true) {
            bail!("ehall 会话未登录");
        }
        Ok(())
    }

    async fn get_text(&self, path: &str) -> Result<String> {
        let url = format!("{}{}", self.base, path);
        let (final_url, body) = self.cas.get_text(&url).await?;
        if final_url.contains("/lyuapServer/login") || body.contains("lyuapServer/login") {
            bail!("ehall 会话已失效");
        }
        Ok(body)
    }

    pub async fn get_json(&self, path: &str) -> Result<Value> {
        self.ensure().await?;
        let body = self.get_text(path).await?;
        serde_json::from_str(&body).context("ehall 响应不是合法 JSON")
    }

    pub async fn my_page(&self) -> Result<Value> {
        self.get_json(MY_PAGE_PATH).await
    }

    pub async fn affairs(&self) -> Result<Value> {
        self.get_json(AFFAIRS_PATH).await
    }

    async fn ensure_jwxt(&self) -> Result<String> {
        // TGT 时效是分钟级，共享文件里的 TGT 常常已经过期；launch 是用户
        // 点击动作，直接重新登录拿新 TGT，保证 ST 能被目标系统受理。
        let tgt = self
            .jwxt
            .auto_login(3)
            .await
            .context("jwxt 登录失败：需要 [sources.jwxt]/RU41_JWXT_* 账密")?;
        // 不在这里 establish：该校 TGT 换过一次 ST 后就不能再换，
        // 直接把这个新 TGT 交给 launch 换唯一一次目标 ST。
        Ok(tgt)
    }

    /// 为一次打开换取一次性 ST；返回可先加载的启动 URL。
    ///
    /// ehall 表单 / ehall 自身走 `/shiro-cas`；jwxt、第二课堂等已知 SSO
    /// 入口用目标 URL 作为 CAS service；未知第三方直接返回 None（前端直开）。
    pub async fn launch_ticket(&self, target: &str, kind: &str) -> Result<Option<(String, i64)>> {
        self.ensure().await?;
        let service = if kind == "form" || target.contains("ehall.gzus.edu.cn") {
            self.cas.config().service.clone()
        } else if target.contains("/sso/lyiotlogin") || target.contains("/gzuslogin") {
            target.to_owned()
        } else {
            return Ok(None);
        };
        // ehall 表单用 ehall 的 TGT；jwxt/第二课堂用 jwxt 自己的客户端刷新 TGT
        // （实测 ehall TGT 换不了 jwxt 的 ST；jwxt TGT 也需要未过期）。
        let (cas, tgt) = if service.contains("jwxt.gzus.edu.cn") || service.contains("/gzuslogin") {
            let tgt = self.ensure_jwxt().await?;
            (&self.jwxt, tgt)
        } else {
            let tgt = self
                .cas
                .load_session()
                .cas_tgt
                .context("ehall 没有可用 TGT")?;
            (&self.cas, tgt)
        };
        let st = match cas.service_ticket_for(&tgt, &service).await {
            Ok(st) => st,
            Err(error) if error.to_string().contains("失效") => {
                let tgt = cas.auto_login(3).await?;
                cas.service_ticket_for(&tgt, &service).await?
            }
            Err(error) => return Err(error),
        };
        let mut url = url::Url::parse(&service)
            .with_context(|| format!("launch service 不是合法 URL：{service}"))?;
        url.query_pairs_mut().append_pair("ticket", &st);
        Ok(Some((url.to_string(), crate::util::now() + 120)))
    }
}

fn read_session(path: &std::path::Path) -> Option<Session> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

#[derive(Debug, Clone)]
pub struct BpmAttachment {
    pub orunid: String,
    pub display: String,
}

fn encode_uri_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_bpm_attachment_list(body: &str) -> Vec<BpmAttachment> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(pos) = rest.find("name=\"bpmfilenum\"") {
        let tail = &rest[pos + "name=\"bpmfilenum\"".len()..];
        let next = tail.find("name=\"bpmfilenum\"").unwrap_or(tail.len());
        let chunk = &tail[..next];
        rest = &tail[next..];
        let Some(value_rel) = chunk.find("value=\"") else {
            continue;
        };
        let value_and_rest = &chunk[value_rel + "value=\"".len()..];
        let Some(value_end) = value_and_rest.find('"') else {
            continue;
        };
        let orunid = value_and_rest[..value_end].to_owned();
        if orunid.is_empty() {
            continue;
        }
        let mut display = String::new();
        let mut cursor = chunk.find('>').map(|pos| &chunk[pos + 1..]).unwrap_or("");
        while let Some(a_start) = cursor.find("<a") {
            let after_a = &cursor[a_start + 2..];
            let Some(gt) = after_a.find('>') else {
                break;
            };
            let content = &after_a[gt + 1..];
            let Some(close) = content.find("</a>") else {
                break;
            };
            let text = content[..close].trim();
            if !text.is_empty() && !text.contains('<') {
                display = text.to_owned();
                break;
            }
            cursor = &content[close + 4..];
        }
        out.push(BpmAttachment { orunid, display });
    }
    out
}

impl EhallClient {
    async fn post_bpm_form(
        &self,
        path_and_query: &str,
        fields: &[(String, String)],
    ) -> Result<String> {
        self.ensure_bpm().await?;
        let url = format!(
            "{}/bpm/{}",
            self.base,
            path_and_query.trim_start_matches('/')
        );
        let (final_url, body) = self.cas.post_form(&url, fields).await?;
        if !Self::looks_like_login(&final_url, &body) {
            return Ok(body);
        }
        self.refresh_bpm_session().await?;
        let (final_url, body) = self.cas.post_form(&url, fields).await?;
        anyhow::ensure!(
            !Self::looks_like_login(&final_url, &body),
            "ehall 会话已失效（落点 {}）",
            truncate(&final_url, 100)
        );
        Ok(body)
    }

    pub async fn bpm_list_attachments(
        &self,
        doc_unid: &str,
        process_id: &str,
        fd_name: &str,
    ) -> Result<Vec<BpmAttachment>> {
        let nonce = format!(
            "{:.6}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or_default()
        );
        let body = self
            .post_bpm_form(
                &format!("rule?wf_num=R_S004_B001&dc={nonce}"),
                &[
                    ("Processid".to_owned(), process_id.to_owned()),
                    ("DocUnid".to_owned(), doc_unid.to_owned()),
                    ("FdName".to_owned(), fd_name.to_owned()),
                    ("ReadOnly".to_owned(), "false".to_owned()),
                ],
            )
            .await?;
        Ok(parse_bpm_attachment_list(&body))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn bpm_upload_attachment(
        &self,
        doc_unid: &str,
        process_id: &str,
        node_name: &str,
        fd_name: &str,
        filename: &str,
        content_type: Option<&str>,
        bytes: &[u8],
    ) -> Result<()> {
        self.ensure_bpm().await?;
        let url = format!("{}/bpm/rule?wf_num=R_S004_B002", self.base);
        let fields = vec![
            ("DocUnid".to_owned(), doc_unid.to_owned()),
            ("Processid".to_owned(), process_id.to_owned()),
            ("NodeName".to_owned(), encode_uri_component(node_name)),
            ("FdName".to_owned(), fd_name.to_owned()),
        ];
        let (final_url, body) = self
            .cas
            .post_multipart(&url, &fields, "file", filename, content_type, bytes)
            .await?;
        if !Self::looks_like_login(&final_url, &body) {
            return Ok(());
        }
        self.refresh_bpm_session().await?;
        let (final_url, body) = self
            .cas
            .post_multipart(&url, &fields, "file", filename, content_type, bytes)
            .await?;
        anyhow::ensure!(
            !Self::looks_like_login(&final_url, &body),
            "ehall 会话已失效（落点 {}）",
            truncate(&final_url, 100)
        );
        Ok(())
    }

    pub async fn bpm_delete_attachment(&self, orunid: &str) -> Result<()> {
        let body = self
            .post_bpm_form(
                "rule?wf_num=R_S004_B003",
                &[("wf_docunid".to_owned(), orunid.to_owned())],
            )
            .await?;
        if body.contains("Deleted") || body.trim().is_empty() {
            return Ok(());
        }
        eprintln!(
            "[affairs] delete attachment {orunid}: {}",
            truncate(body.trim(), 120)
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_attachment_list_ids_and_display_names() {
        let html = r#"<input type="checkbox" name="bpmfilenum" value="aaa111">1.<img src='filelist.gif' > <a href='#' title='x' onclick="OpenAttachment('aaa111');return false;">材料.pdf(12k)</a><br><input type="checkbox" name="bpmfilenum" value="bbb222">2.<img src='filelist.gif'> <a href='#'>附件二.png(3k)</a>"#;
        let list = parse_bpm_attachment_list(html);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].orunid, "aaa111");
        assert!(list[0].display.contains("材料.pdf"));
        assert_eq!(list[1].orunid, "bbb222");
        assert!(list[1].display.contains("附件二.png"));
        assert!(parse_bpm_attachment_list("").is_empty());
    }

    #[test]
    fn encodes_node_name_like_encode_uri_component() {
        assert_eq!(
            encode_uri_component("老师 代申请"),
            "%E8%80%81%E5%B8%88%20%E4%BB%A3%E7%94%B3%E8%AF%B7"
        );
    }
}
