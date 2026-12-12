//! 手工冒烟：用真实的学校 CAS 走一遍智慧树 SSO，把 cookie 写到指定文件。
//!
//! 只给部署验证用（不进生产路径）。凭据从文件读，避免出现在命令行与日志里：
//!   RU41_ZHS_CAS_CREDS=/data/cas_creds.json \
//!   RU41_ZHS_COOKIE=/data/_rs_sso_test.json \
//!   RU41_ZHS_SESSION=/tmp/zhs-session.json \
//!   ./sso_smoke
use ru41_plugin_zhihuishu::sso::{self, SsoConfig};

/// 逐跳跟一遍票据回跳，打印每跳的状态与 Set-Cookie 名（排障用）。
async fn trace(cfg: &SsoConfig) -> anyhow::Result<()> {
    let cas = cfg.cas_client();
    // 预灌存量 cookie（与生产 ensure 同一行为）
    if let Ok(seed) = std::env::var("RU41_ZHS_SEED") {
        let entries = ru41::adapters::cas_login::storage_state_entries(std::path::Path::new(&seed));
        println!("seed {} 条 cookie from {seed}", entries.len());
        cas.seed(&entries);
    }
    let tgt = cas.auto_login(3).await?;
    println!("TGT={}", &tgt[..tgt.len().min(12)]);
    let st = cas.service_ticket(&tgt).await?;
    println!("ST={}", &st[..st.len().min(12)]);
    let service = cfg
        .service
        .clone()
        .unwrap_or_else(|| ru41_plugin_zhihuishu::sso::ZHS_SERVICE.to_owned());
    let mut url = {
        let mut parsed = url::Url::parse(&service)?;
        parsed.query_pairs_mut().append_pair("ticket", &st);
        parsed.to_string()
    };
    let http = reqwest::Client::builder()
        .user_agent(ru41::adapters::cas_login::BROWSER_UA)
        .cookie_provider(cas.jar())
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    for hop in 1..=12 {
        let resp = http.get(&url).send().await?;
        let status = resp.status();
        let cookies: Vec<String> = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(|v| v.split('=').next().unwrap_or_default().to_owned())
            .collect();
        println!(
            "[{hop}] {status} {} set-cookie={cookies:?}",
            &url[..url.len().min(120)]
        );
        let Some(location) = resp.headers().get(reqwest::header::LOCATION) else {
            let body = resp.text().await.unwrap_or_default();
            println!("FINAL body[..200]={:?}", &body[..body.len().min(200)]);
            break;
        };
        let location = location.to_str()?.to_owned();
        url = url::Url::parse(&url)?.join(&location)?.to_string();
    }
    println!(
        "jar={:?}",
        cas.jar().merged().keys().cloned().collect::<Vec<_>>()
    );

    // 再试后续候选跳：中转页之后的几种入口，看哪条能种下 ai-poly
    let gologin = "https://onlineservice-api.zhihuishu.com/gateway/f/v1/login/gologin";
    let sso_login = format!(
        "https://cloudapi.polymas.com/oauth/login/ssoLogin?redirect={}",
        gologin.replace(':', "%3A").replace('/', "%2F")
    );
    let candidates = [
        "https://user.zhihuishu.com/zhsuser/login/isLogin".to_owned(),
        sso_login.clone(),
        format!(
            "https://passport.zhihuishu.com/login?service={}",
            sso_login.replace(':', "%3A").replace('/', "%2F")
        ),
    ];
    for (index, candidate) in candidates.iter().enumerate() {
        let resp = http.get(candidate).send().await?;
        let status = resp.status();
        let cookies: Vec<String> = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(|v| v.split('=').next().unwrap_or_default().to_owned())
            .collect();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let body = resp.text().await.unwrap_or_default();
        println!(
            "[probe {index}] {status} {} set-cookie={cookies:?} location={} body[..160]={:?}",
            &candidate[..candidate.len().min(100)],
            &location[..location.len().min(100)],
            &body[..body.len().min(160)]
        );
    }
    println!(
        "jar-after-probe={:?}",
        cas.jar().merged().keys().cloned().collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let creds_path =
        std::env::var("RU41_ZHS_CAS_CREDS").unwrap_or_else(|_| "/data/cas_creds.json".into());
    let cookie_path =
        std::env::var("RU41_ZHS_COOKIE").unwrap_or_else(|_| "/tmp/zhs-cookies.json".into());
    let session_path =
        std::env::var("RU41_ZHS_SESSION").unwrap_or_else(|_| "/tmp/zhs-session.json".into());

    let raw = std::fs::read_to_string(&creds_path)
        .map_err(|e| anyhow::anyhow!("读不到凭据 {creds_path}: {e}"))?;
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    let username = value
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let password = value
        .get("password")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    anyhow::ensure!(
        !username.is_empty() && !password.is_empty(),
        "{creds_path} 缺 username/password"
    );

    let cfg = SsoConfig {
        cas_base: ru41::adapters::cas::GZUS_CAS_BASE.to_owned(),
        cas_modulus: ru41::adapters::cas::GZUS_CAS_MODULUS.to_owned(),
        cas_exponent: ru41::adapters::cas::GZUS_CAS_EXPONENT.to_owned(),
        service: std::env::var("RU41_ZHS_SERVICE").ok(),
        username: Some(username),
        password: Some(password),
        cookie_path: cookie_path.clone().into(),
        session_path: session_path.into(),
    };

    if std::env::var("RU41_ZHS_TRACE").is_ok() {
        trace(&cfg).await?;
        return Ok(());
    }

    let outcome = sso::ensure(&cfg, true).await?;
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    println!("cookie 文件: {cookie_path}");
    std::process::exit(if outcome.ok() { 0 } else { 1 });
}
