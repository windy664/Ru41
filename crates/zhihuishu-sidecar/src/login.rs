//! 智慧树登录态维护（宿主版）：先验活，失效才走机构 SSO 浏览器（zhs-sso-browser）。
//!
//! 取代旧的 `zhihuishu-login.sh`（docker exec 版）。浏览器统一走 ru41-browserd 的
//! 共享 headed CDP 实例。
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use serde_json::Value;

use crate::log;

#[derive(ClapArgs, Debug, Clone)]
pub struct LoginArgs {
    #[arg(long, env = "SIDECAR_DATA", default_value = "/app/data")]
    pub data_dir: PathBuf,
    /// zhs-sso-browser 可执行文件
    #[arg(
        long,
        env = "RU41_ZHS_SSO_BROWSER_BIN",
        default_value = "/scripts/zhs-sso-browser"
    )]
    pub sso_browser_bin: PathBuf,
    /// 共享浏览器 CDP URL（落不到这个 env 时再读 RU41_BROWSER_CDP_URL）
    #[arg(long, env = "RU41_ZHS_CDP_URL")]
    pub cdp_url: Option<String>,
}

fn now_secs() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// 采集器门户探针是否要求强制浏览器登录：
/// `portal_ok=false` 且 36 小时内仍作数。
pub fn probe_forces_browser(probe_path: &Path, now: f64) -> bool {
    let Ok(raw) = std::fs::read_to_string(probe_path) else {
        return false;
    };
    let Ok(data) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let portal_ok = data.get("portal_ok").and_then(|v| v.as_bool());
    if portal_ok != Some(false) {
        return false;
    }
    let ts = data.get("ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
    now - ts < 36.0 * 3600.0
}

fn cdp_url(args: &LoginArgs) -> String {
    if let Some(url) = &args.cdp_url
        && !url.trim().is_empty()
    {
        return url.clone();
    }
    std::env::var("RU41_BROWSER_CDP_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "ws://127.0.0.1:3001/chromium?headed=1".to_owned())
}

fn child_command(args: &LoginArgs, extra: &[&str]) -> tokio::process::Command {
    let cookies = args.data_dir.join("cookies.json");
    let creds = args.data_dir.join("cas_creds.json");
    let mut cmd = tokio::process::Command::new(&args.sso_browser_bin);
    cmd.args(extra)
        .env("RU41_ZHS_COOKIES", &cookies)
        .env("RU41_ZHS_CAS_CREDS", &creds)
        .env("RU41_ZHS_CDP_URL", cdp_url(args));
    cmd
}

pub async fn run(args: LoginArgs) -> Result<()> {
    std::fs::create_dir_all(&args.data_dir).ok();
    let probe = args.data_dir.join("login_probe.json");
    if probe_forces_browser(&probe, now_secs()) {
        log("[login] 采集探针：门户会话失效（polymas 仍有效）⇒ 强制走浏览器登录");
        let status = child_command(&args, &[])
            .status()
            .await
            .with_context(|| format!("启动 {} 失败", args.sso_browser_bin.display()))?;
        if status.success() {
            let _ = std::fs::remove_file(&probe);
            return Ok(());
        }
        bail!("zhs-sso-browser 退出码 {:?}", status.code());
    }

    let verify = child_command(&args, &["--verify-only"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .with_context(|| format!("启动 {} 失败", args.sso_browser_bin.display()))?;
    if verify.success() {
        log("[login] 会话有效，跳过");
        return Ok(());
    }

    log("[login] 会话已失效 ⇒ 走学校 CAS 单点登录（浏览器）");
    let status = child_command(&args, &[])
        .status()
        .await
        .with_context(|| format!("启动 {} 失败", args.sso_browser_bin.display()))?;
    if status.success() {
        Ok(())
    } else {
        bail!("zhs-sso-browser 退出码 {:?}", status.code());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_forces_browser_only_false_and_recent() {
        let dir = std::env::temp_dir().join(format!("login-probe-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("login_probe.json");
        let now = 1_800_000_000.0;
        std::fs::write(&path, r#"{"ts":1799999900,"portal_ok":false}"#).unwrap();
        assert!(probe_forces_browser(&path, now));
        std::fs::write(&path, r#"{"ts":1799999900,"portal_ok":true}"#).unwrap();
        assert!(!probe_forces_browser(&path, now));
        std::fs::write(&path, r#"{"ts":1700000000,"portal_ok":false}"#).unwrap();
        assert!(!probe_forces_browser(&path, now));
        std::fs::write(&path, "not json").unwrap();
        assert!(!probe_forces_browser(&path, now));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
