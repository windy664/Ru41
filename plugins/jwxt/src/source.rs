//! 教务系统（正方 jwglxt）协议客户端：联奕 CAS 单点登录 + 课表查询。
//!
//! 登录链路（协议调研见 docs/jwxt-recon.md）：
//! 1. CAS REST `POST /v1/tickets`（Ohdave 裸 RSA 密码；该校强制图形验证码，
//!    为算术题，模块内置模板匹配求解器自动完成，见 captcha.rs）；
//! 2. `POST /v1/tickets/<TGT>` 换 ST（免验证码）；
//! 3. `GET <jwxt>/sso/lyiotlogin?ticket=<ST>` 302 链建立教务会话；
//! 4. `POST /jwglxt/kbcx/xskbcx_cxXsgrkb.html?gnmkdm=N2151` 拉整学期课表。
//!
//! 会话（TGT + cookie）持久化到本地文件；实测该校 TGT 时效很短（分钟级），
//! 所以轮询路径 = 会话复用 → TGT 换 ST → 自动验证码登录，全程无需人工。
//! 仅当密码错误/账号锁定等硬失败时才提醒人工介入。

use anyhow::{Context, Result};
use ru41::adapters::cas_login::{BROWSER_UA, CasClient, CasConfig, CasJar, Session, host_of};
use ru41::domain::timetable::CourseMeeting;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// 统一构建教务 HTTP 客户端：UA/超时/cookie jar + DNS 兜底覆盖
/// （系统解析失败的 host 走公共 DoH 直连，见 [`ru41::util::with_dns_fallback`]）。
fn build_http(user_agent: &str, jar: &Arc<CasJar>, hosts: &[String]) -> reqwest::Client {
    let pairs: Vec<(&str, u16)> = hosts.iter().map(|h| (h.as_str(), 443u16)).collect();
    ru41::util::with_dns_fallback(
        ru41::util::http_client_builder()
            .user_agent(user_agent)
            .cookie_provider(jar.clone()),
        &pairs,
    )
    .build()
    .expect("reqwest client build")
}
/// 教务侧验票入口（联奕签发的 service）。
pub const SSO_PATH: &str = "/sso/lyiotlogin";

/// 学生个人课表（正方 jwglxt），一次返回整学期。
const TIMETABLE_PATH: &str = "/jwglxt/kbcx/xskbcx_cxXsgrkb.html";
/// 课表功能码（正方固定值）。
const GNMKDM_KB: &str = "N2151";

/// 学生考试安排查询（正方 jwglxt，考试管理→学生考试信息）。
const EXAM_PATH: &str = "/jwglxt/kwgl/kscx_cxXsksxxIndex.html";
/// 考试查询功能码（正方固定值）。
const GNMKDM_EXAM: &str = "N358105";

/// 一条考试安排（kbList 之外的第二类教务数据，随学期快照落库）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExamEntry {
    /// 课程名（kcmc）。
    pub course: String,
    /// 课程号（kch）。
    pub course_id: String,
    /// 考试名称（ksmc），如「2026-2027学年第一学期期末考试」。
    pub exam_name: String,
    /// 考试时间原文（kssj），如 `2027-01-12(15:00-16:30)`。
    pub time: String,
    /// 考场（cdmc）。
    pub room: String,
    /// 座位号（zwh）。
    pub seat: String,
    /// 考试方式（ksfs），如「笔试」。
    pub method: String,
    /// 校区（xqmc）。
    pub campus: String,
    /// 学分（xf）。
    pub credits: String,
}

/// 学期码：正方 xqm 编码。3=第一学期、12=第二学期、16=第三学期。
pub const TERM_CODES: [(&str, &str); 3] = [("3", "1"), ("12", "2"), ("16", "3")];

/// 课表响应（只取需要的字段；其余宽容忽略）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimetableResponse {
    #[serde(default)]
    kb_list: Vec<KbEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KbEntry {
    #[serde(default)]
    kcmc: Option<String>,
    #[serde(rename = "kch_id", default)]
    course_id: Option<String>,
    #[serde(default)]
    xm: Option<String>,
    #[serde(default)]
    xqj: Option<serde_json::Value>,
    #[serde(default)]
    jc: Option<String>,
    #[serde(default)]
    jcs: Option<String>,
    #[serde(default)]
    zcd: Option<String>,
    #[serde(default)]
    cdmc: Option<String>,
    #[serde(default)]
    kcxz: Option<String>,
    #[serde(default)]
    jxbmc: Option<String>,
    #[serde(default)]
    xnm: Option<serde_json::Value>,
    #[serde(default)]
    xqm: Option<serde_json::Value>,
}

/// 考试查询响应（正方 doType=query 的分页包装，只取 items）。
#[derive(Debug, Deserialize)]
struct ExamResponse {
    #[serde(default)]
    items: Vec<ExamItem>,
}

#[derive(Debug, Deserialize)]
struct ExamItem {
    #[serde(default)]
    kcmc: String,
    #[serde(default)]
    kch: String,
    #[serde(default)]
    ksmc: String,
    #[serde(default)]
    kssj: String,
    #[serde(default)]
    cdmc: String,
    #[serde(default)]
    zwh: String,
    #[serde(default)]
    ksfs: String,
    #[serde(default)]
    xqmc: String,
    #[serde(default)]
    xf: String,
}

/// CAS 登录失败的具体形态，调用方据此决定提示语。
#[derive(Debug, thiserror::Error)]
pub enum JwxtError {
    /// 自动登录仍无法建立会话（验证码风格变化等）；手动兜底：
    /// `ru41 jwxt login` 下载验证码图，人工读数后 `--captcha <答案>` 提交。
    #[error(
        "自动登录失败：可手动运行 `ru41 jwxt login` 查看验证码后用 `--captcha <答案>` 完成登录"
    )]
    LoginRequired,
    /// CAS 拒绝（密码错误、账号锁定等）。
    #[error("CAS 登录被拒绝：{0}")]
    CasRejected(String),
    /// 其他网络/协议错误。
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// 教务协议客户端：CAS 登录复用核心 cas_login::CasClient（与智慧树同一份实现），
/// 这里只保留教务自己的会话判定与课表接口。
#[derive(Clone)]
pub struct JwxtClient {
    cas: CasClient,
    http: reqwest::Client,
    jwxt_base: String,
}

impl JwxtClient {
    pub fn new(
        username: Option<String>,
        password: Option<String>,
        cas_base: String,
        cas_modulus: String,
        cas_exponent: String,
        jwxt_base: String,
        session_path: PathBuf,
    ) -> Self {
        let mut hosts = vec![host_of(&cas_base), host_of(&jwxt_base)];
        hosts.retain(|h| !h.is_empty());
        let jar = Arc::new(CasJar::default());
        let http = build_http(concat!("ru41/", env!("CARGO_PKG_VERSION")), &jar, &hosts);
        let cfg = CasConfig {
            cas_base,
            modulus: cas_modulus,
            exponent: cas_exponent,
            username,
            password,
            service: format!("{jwxt_base}{SSO_PATH}"),
            session_path,
            extra_hosts: vec![host_of(&jwxt_base)],
        };
        let cas = CasClient::with_parts(cfg, jar, http.clone());
        Self {
            cas,
            http,
            jwxt_base,
        }
    }

    /// 测试用：浏览器 UA（部分校园中间件对非浏览器 UA 敏感）。
    pub fn with_browser_ua(self) -> Self {
        let cfg = self.cas.config().clone();
        let hosts = vec![host_of(&cfg.cas_base), host_of(&self.jwxt_base)];
        let jar = self.cas.jar();
        let http = build_http(BROWSER_UA, &jar, &hosts);
        let cas = CasClient::with_parts(cfg, jar, http.clone());
        Self {
            cas,
            http,
            jwxt_base: self.jwxt_base,
        }
    }

    fn load_session(&self) -> Session {
        self.cas.load_session()
    }

    /// 生成图形验证码并保存 PNG，返回 (uid, 图片路径)；两步式人工登录用。
    pub async fn download_captcha(&self) -> Result<(String, PathBuf)> {
        self.cas.download_captcha().await
    }

    /// 上次下载的验证码 uid（人工两步式登录用）。
    pub fn pending_captcha_uid(&self) -> Option<String> {
        self.cas.pending_captcha_uid()
    }

    /// CAS 账密登录（需验证码答案），成功后持久化 TGT。
    pub async fn cas_login(&self, captcha_uid: &str, captcha_code: &str) -> Result<()> {
        self.cas.login(captcha_uid, captcha_code).await.map(|_| ())
    }

    /// 用 TGT 换 ST 并建立教务会话（落到登录页视为失败，换新 ST 重试一次）。
    async fn establish_session(&self, tgt: &str) -> Result<()> {
        self.cas
            .establish(tgt, Some("login_slogin"))
            .await
            .map(|_| ())
    }

    /// 自动登录：下载验证码 → 本地求解 → 提交，最多 3 张。
    pub async fn cas_login_auto(&self) -> Result<()> {
        self.cas.auto_login(3).await.map(|_| ())
    }

    /// 确保教务会话可用：持久化 cookie 有效则复用，其次 TGT 换新 ST；
    /// 都不行时走自动验证码登录。只有密码错误/账号锁定等硬失败才返回错误。
    pub async fn ensure_session(&self) -> std::result::Result<(), JwxtError> {
        if self.session_valid().await {
            return Ok(());
        }
        if let Some(tgt) = self.load_session().cas_tgt {
            if self.establish_session(&tgt).await.is_ok() && self.session_valid().await {
                return Ok(());
            }
            // TGT 失效：清除本地记录，转自动登录
            let _ = self.cas.clear_tgt();
        }
        self.cas_login_auto().await.map_err(|err| {
            let text = err.to_string();
            if text.contains("PASSERROR") || text.contains("USERLOCK") {
                JwxtError::CasRejected(text)
            } else {
                JwxtError::Other(err)
            }
        })?;
        let Some(tgt) = self.load_session().cas_tgt else {
            return Err(JwxtError::LoginRequired);
        };
        self.establish_session(&tgt)
            .await
            .map_err(JwxtError::Other)?;
        if self.session_valid().await {
            Ok(())
        } else {
            Err(JwxtError::LoginRequired)
        }
    }

    /// 教务会话是否有效（课表接口返回 JSON 而非跳登录页）。
    /// 探测用的学期参数不影响判定：任何会话下该接口都返回 JSON（可能空表）。
    async fn session_valid(&self) -> bool {
        // 只看接口是否返回 JSON（空表也算登录），但学期参数必须合法；
        // 用当前学期推断，别把探测钉死在某一年。
        let (xnm, xqm) = ru41::domain::timetable::infer_term(chrono::Local::now().date_naive());
        matches!(self.timetable_raw(&xnm, &xqm).await, Ok(Some(_)))
    }

    /// 课表原始响应；会话有效时返回 Some(JSON 文本)，被踢回登录页返回 None。
    async fn timetable_raw(&self, xnm: &str, xqm: &str) -> Result<Option<String>> {
        let response = self
            .http
            .post(format!("{}{TIMETABLE_PATH}", self.jwxt_base))
            .query(&[("gnmkdm", GNMKDM_KB)])
            .form(&[("xnm", xnm), ("xqm", xqm), ("gnmkdm", GNMKDM_KB)])
            .send()
            .await
            .context("课表请求失败")?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let text = response.text().await.context("课表响应读取失败")?;
        if content_type.contains("json") {
            Ok(Some(text))
        } else {
            // 302 跟随后落到登录页 HTML：会话失效
            Ok(None)
        }
    }

    /// 考试安排原始响应；会话有效时返回 Some(JSON 文本)，被踢回登录页返回 None。
    async fn exam_raw(&self, xnm: &str, xqm: &str) -> Result<Option<String>> {
        let response = self
            .http
            .post(format!(
                "{}{EXAM_PATH}?doType=query&gnmkdm={GNMKDM_EXAM}",
                self.jwxt_base
            ))
            .form(&[
                ("xnm", xnm),
                ("xqm", xqm),
                ("_search", "false"),
                ("queryModel.showCount", "500"),
                ("queryModel.currentPage", "1"),
                ("queryModel.sortName", ""),
                ("queryModel.sortOrder", "asc"),
            ])
            .send()
            .await
            .context("考试安排请求失败")?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let text = response.text().await.context("考试安排响应读取失败")?;
        if content_type.contains("json") {
            Ok(Some(text))
        } else {
            // 302 跟随后落到登录页 HTML：会话失效
            Ok(None)
        }
    }

    /// 拉取并解析整学期考试安排。会话失效时返回 [`JwxtError::LoginRequired`]。
    pub async fn exams(
        &self,
        xnm: &str,
        xqm: &str,
    ) -> std::result::Result<Vec<ExamEntry>, JwxtError> {
        let Some(raw) = self.exam_raw(xnm, xqm).await.map_err(JwxtError::Other)? else {
            self.ensure_session().await?;
            let raw = self
                .exam_raw(xnm, xqm)
                .await
                .map_err(JwxtError::Other)?
                .context("重试后仍未取到考试安排（登录态失效）")
                .map_err(JwxtError::Other)?;
            return decode_exams(&raw);
        };
        decode_exams(&raw)
    }

    /// 拉取并解析整学期课表。会话失效时返回 [`JwxtError::LoginRequired`]。
    pub async fn timetable(
        &self,
        xnm: &str,
        xqm: &str,
    ) -> std::result::Result<Vec<CourseMeeting>, JwxtError> {
        let Some(raw) = self
            .timetable_raw(xnm, xqm)
            .await
            .map_err(JwxtError::Other)?
        else {
            self.ensure_session().await?;
            let raw = self
                .timetable_raw(xnm, xqm)
                .await
                .map_err(JwxtError::Other)?
                .context("重试后仍未取到课表（登录态失效）")
                .map_err(JwxtError::Other)?;
            return decode_timetable(&raw);
        };
        decode_timetable(&raw)
    }
}

/// 解析课表 JSON（kbList → CourseMeeting；字段缺失/异常行跳过不致命）。
pub fn decode_timetable(raw: &str) -> std::result::Result<Vec<CourseMeeting>, JwxtError> {
    let response: TimetableResponse =
        serde_json::from_str(raw).map_err(|err| JwxtError::Other(anyhow::anyhow!(err)))?;
    let mut meetings = Vec::new();
    for entry in response.kb_list {
        let Some(course) = entry.kcmc else { continue };
        let weekday = match entry.xqj.as_ref().and_then(value_as_u8) {
            Some(day @ 1..=7) => day,
            _ => continue,
        };
        let sections_raw = entry.jc.or(entry.jcs).unwrap_or_default();
        let (start_section, end_section) = parse_sections(&sections_raw);
        let weeks_raw = entry.zcd.unwrap_or_default();
        meetings.push(CourseMeeting {
            course,
            course_id: entry.course_id.unwrap_or_default(),
            teacher: entry.xm.unwrap_or_default(),
            classroom: entry.cdmc.unwrap_or_default(),
            weekday,
            start_section,
            end_section,
            weeks: parse_weeks(&weeks_raw),
            sections_raw,
            weeks_raw,
            class_type: entry.kcxz.unwrap_or_default(),
            class_group: entry.jxbmc.unwrap_or_default(),
            xnm: entry
                .xnm
                .and_then(|v| value_as_string(&v))
                .unwrap_or_default(),
            xqm: entry
                .xqm
                .and_then(|v| value_as_string(&v))
                .unwrap_or_default(),
        });
    }
    Ok(meetings)
}

/// 解析考试查询 JSON（items → ExamEntry；未知字段宽容忽略）。
pub fn decode_exams(raw: &str) -> std::result::Result<Vec<ExamEntry>, JwxtError> {
    let response: ExamResponse =
        serde_json::from_str(raw).map_err(|err| JwxtError::Other(anyhow::anyhow!(err)))?;
    Ok(response
        .items
        .into_iter()
        .filter(|item| !item.kcmc.trim().is_empty() || !item.kssj.trim().is_empty())
        .map(|item| ExamEntry {
            course: item.kcmc,
            course_id: item.kch,
            exam_name: item.ksmc,
            time: item.kssj,
            room: item.cdmc,
            seat: item.zwh,
            method: item.ksfs,
            campus: item.xqmc,
            credits: item.xf,
        })
        .collect())
}

fn value_as_u8(value: &serde_json::Value) -> Option<u8> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())?
        .try_into()
        .ok()
}

fn value_as_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        other if !other.is_null() => Some(other.to_string()),
        _ => None,
    }
}

/// 解析节次文本："9-10节" / "9-10" / "13-16节" → (起始节, 结束节)。
pub fn parse_sections(text: &str) -> (Option<u8>, Option<u8>) {
    let cleaned: String = text
        .chars()
        .map(|c| match c {
            '－' | '—' | '–' | '～' | '~' => '-',
            '，' | '、' => ',',
            other => other,
        })
        .collect();
    let digits: String = cleaned
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-' || *c == ',')
        .collect();
    let mut parts = digits.split(['-', ',']).filter(|p| !p.is_empty());
    let start = parts.next().and_then(|p| p.parse().ok());
    let end = parts.next().and_then(|p| p.parse().ok());
    match (start, end) {
        (Some(s), Some(e)) => (Some(s), Some(e)),
        (Some(s), None) => (Some(s), Some(s)),
        _ => (None, None),
    }
}

/// 解析周次文本："第3周" → [3]；"4-19周" → 4..=19；"1,3,5周" → [1,3,5]。
/// 无法识别的部分跳过；返回升序列表。
pub fn parse_weeks(text: &str) -> Vec<u32> {
    let cleaned: String = text
        .chars()
        .map(|c| match c {
            '－' | '—' | '–' | '～' | '~' => '-',
            '，' | '、' => ',',
            other => other,
        })
        .collect();
    let mut weeks = Vec::new();
    // 逗号（含全角）视作分隔符；连字符在片段内表达范围
    for token in cleaned.split(|c: char| !(c.is_ascii_digit() || c == '-')) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((start, end)) = token.split_once('-')
            && let (Ok(s), Ok(e)) = (start.parse::<u32>(), end.parse::<u32>())
        {
            weeks.extend(s..=e);
            continue;
        }
        if let Ok(week) = token.parse::<u32>() {
            weeks.push(week);
        }
    }
    weeks.sort_unstable();
    weeks.dedup();
    weeks
}

pub use ru41::adapters::cas::ohdave_encrypt;

/// 校方 CAS 前端配置的 RSA 公钥（与浏览器内 JS 同源，密文可被服务端解密）。
/// 测试向量沿用生产公钥；换密钥时只改核心 `GZUS_CAS_MODULUS`。
pub const CAS_TEST_MODULUS: &str = ru41::adapters::cas::GZUS_CAS_MODULUS;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infer_term;

    /// 与校方 CAS 前端 JS（node 执行同源 module）的输出逐字节一致。
    /// 这两个向量由真实页面代码生成，改动加密实现必须保持它们通过。
    #[test]
    fn ohdave_encrypt_matches_frontend_vectors() {
        assert_eq!(
            ohdave_encrypt("TESTPASS123", "010001", CAS_TEST_MODULUS),
            "574f115af2fb253cc526e8cf990330391d9d1a91175839e77e6a7ca290318ea0e3dec3d3141c15dce4875b9b613df1b034e6bf66ab3a2e399d90b08abf5cfeb20e58a4460334b8413a8529741e1cf9ada3c1673fd4e6e6a33ff7871b91e0e3d275086469dab45b912a5b7236023acc0b9009a31d30872fb5169293b4217dd545"
        );
        assert_eq!(
            ohdave_encrypt("abc123", "010001", CAS_TEST_MODULUS),
            "754a54d655d2c24a649ee9cba2e62348dffde8493adcfe7b78a9b3d499c7579b74013e5eda83b580f99a6060583ae9d57fba94b8a90496338a4fb3becb289194844d892f3e8af62f83f3e195ffe7b134b3dbc4a2c87cfe3f41b3e6436c1fdc76b696ddcd8bc1e5c5007784dbb87864bb0292859a5977997c470720b523387728"
        );
    }

    #[test]
    fn parse_sections_handles_common_forms() {
        assert_eq!(parse_sections("9-10节"), (Some(9), Some(10)));
        assert_eq!(parse_sections("13-16节"), (Some(13), Some(16)));
        assert_eq!(parse_sections("5"), (Some(5), Some(5)));
        assert_eq!(parse_sections("1-2节"), (Some(1), Some(2)));
        assert_eq!(parse_sections("第N节"), (None, None));
    }

    #[test]
    fn parse_weeks_handles_ranges_and_lists() {
        assert_eq!(parse_weeks("第3周"), vec![3]);
        assert_eq!(parse_weeks("4-19周"), (4..=19).collect::<Vec<_>>());
        assert_eq!(parse_weeks("1,3,5周"), vec![1, 3, 5]);
        assert_eq!(parse_weeks("10-18周"), (10..=18).collect::<Vec<_>>());
        assert!(parse_weeks("无").is_empty());
    }

    #[test]
    fn decode_timetable_parses_kb_list() {
        let raw = r#"{"qsxqj":1,"xsxx":{"XNM":"2026"},"kbList":[
            {"kcmc":"军事理论","kch_id":"ABC123","xm":"鲁鲜亮","xqj":1,"jc":"9-10节",
             "jcs":"9-10","zcd":"第3周","cdmc":"T301","kcxz":"必修","jxbmc":"(2026-2027-1)-GE1062-08","xnm":"2026","xqm":"3"},
            {"kcmc":"缺星期行","xqj":"x"},
            {"kcmc":"范围周次","kch_id":"DEF","xm":"刘丹","xqj":4,"jc":"13-16节","zcd":"4-19周","cdmc":"B101","xnm":"2026","xqm":"3"}
        ]}"#;
        let meetings = decode_timetable(raw).expect("decode");
        assert_eq!(meetings.len(), 2);
        assert_eq!(meetings[0].course, "军事理论");
        assert_eq!(meetings[0].weekday, 1);
        assert_eq!(meetings[0].start_section, Some(9));
        assert_eq!(meetings[0].weeks, vec![3]);
        assert_eq!(meetings[0].xnm, "2026");
        assert_eq!(meetings[1].weeks.len(), 16);
        // 签名稳定：同字段不同顺序的字段集应产出同一签名
        assert_eq!(meetings[0].signature(), "ABC123|1|9-10节|第3周|T301|鲁鲜亮");
    }

    #[test]
    fn decode_exams_parses_items_and_skips_empty_rows() {
        let raw = r#"{"currentPage":1,"items":[
            {"kcmc":"思想道德与法治","kch":"GE1050","ksmc":"期末考试","kssj":"2027-01-12(15:00-16:30)","cdmc":"T101","zwh":"1","ksfs":"笔试","xqmc":"广州校区","xf":"3.0","unknown":"忽略"},
            {"kcmc":"","kssj":""}
        ],"totalCount":1}"#;
        let exams = decode_exams(raw).expect("decode");
        assert_eq!(exams.len(), 1);
        assert_eq!(exams[0].course, "思想道德与法治");
        assert_eq!(exams[0].course_id, "GE1050");
        assert_eq!(exams[0].time, "2027-01-12(15:00-16:30)");
        assert_eq!(exams[0].room, "T101");
        assert_eq!(exams[0].seat, "1");
        assert_eq!(exams[0].method, "笔试");
    }

    #[test]
    fn infer_term_follows_semester_calendar() {
        use chrono::NaiveDate;
        let d = |m, day| NaiveDate::from_ymd_opt(2026, m, day).unwrap();
        assert_eq!(infer_term(d(10, 20)), ("2026".to_owned(), "3".to_owned()));
        assert_eq!(infer_term(d(1, 15)), ("2025".to_owned(), "3".to_owned()));
        assert_eq!(infer_term(d(3, 1)), ("2025".to_owned(), "12".to_owned()));
        assert_eq!(infer_term(d(6, 30)), ("2025".to_owned(), "12".to_owned()));
    }
}
