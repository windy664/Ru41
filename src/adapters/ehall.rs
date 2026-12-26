//! ehall 事务中心客户端：复用 Ru41 的 CAS TGT / cookie，只读页签与卡片。
//!
//! 登录链路与 jwxt 同源：CAS TGT → 换 ehall 的 ST（service=`/shiro-cas`）
//! → 种下 ehall 的 Authorization/customsid；之后走只读 JSON API。
//! 不把 Cookie/JWT 交给前端；launch 只返回一次性 ST 的启动 URL。

use crate::{
    adapters::cas_login::{CasClient, CasConfig, Session, host_of, truncate},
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
            .unwrap_or_else(|| Config::default_data_dir().join("jwxt/session.json"));
        let session_path = Config::default_data_dir().join("ehall/session.json");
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

    /// BPM 页面/接口还要求 `/shiro-cas` 种下的 `BPM_SID`；只有 myPage 探活成功
    /// 但缺这个 cookie 时要补一次验票。
    pub async fn ensure_bpm(&self) -> Result<()> {
        self.ensure().await?;
        if self.cas.has_cookie("BPM_SID") {
            return Ok(());
        }
        if let Some(tgt) = self.cas.load_session().cas_tgt
            && self.establish(&tgt).await.is_ok()
            && self.cas.has_cookie("BPM_SID")
        {
            return Ok(());
        }
        if let Some(tgt) = read_session(&self.jwxt_session_path).and_then(|s| s.cas_tgt) {
            let _ = self.cas.persist_tgt(&tgt);
            if self.establish(&tgt).await.is_ok() && self.cas.has_cookie("BPM_SID") {
                return Ok(());
            }
        }
        let tgt = self
            .cas
            .auto_login(3)
            .await
            .context("ehall 登录失败：需要有效 TGT 或 [sources.jwxt]/RU41_JWXT_* 账密")?;
        self.establish(&tgt).await?;
        anyhow::ensure!(
            self.cas.has_cookie("BPM_SID"),
            "ehall 验票后仍未拿到 BPM_SID"
        );
        Ok(())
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
            if self.establish(&tgt).await.is_ok() && self.cas.has_cookie("BPM_SID") {
                return Ok(());
            }
        }
        if let Some(tgt) = read_session(&self.jwxt_session_path).and_then(|s| s.cas_tgt) {
            had_tgt = true;
            let _ = self.cas.persist_tgt(&tgt);
            if self.establish(&tgt).await.is_ok() && self.cas.has_cookie("BPM_SID") {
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
