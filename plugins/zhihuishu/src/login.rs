//! 智慧树登录方式抽象。
//!
//! 目前有三条路：
//! - `sso`：学校统一身份认证（CAS，纯 HTTP；学校关闭 SSO 时保留代码但不可用）
//! - `password`：账号密码（CAS 人机验证未通过，先留 TODO，不自动尝试）
//! - `qrcode`：知到 App 扫码（`crate::qr`）
//!
//! 外部只依赖 [`LoginService`]；以后新增登录方式只加枚举分支/provider，不改
//! job、CLI 与 cookie 写回路径。
use std::future::Future;
use std::pin::Pin;

use anyhow::Result;

use crate::qr::{self, QrChallenge, QrPoll};
use crate::sso::{self, Outcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethod {
    Sso,
    Password,
    QrCode,
}

impl LoginMethod {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sso" | "cas" => Some(Self::Sso),
            "password" | "pwd" | "account" => Some(Self::Password),
            "qr" | "qrcode" | "qr-code" | "scan" => Some(Self::QrCode),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sso => "sso",
            Self::Password => "password",
            Self::QrCode => "qrcode",
        }
    }
}

pub type LoginFuture<'a> = Pin<Box<dyn Future<Output = Result<Outcome>> + Send + 'a>>;

/// 所有登录方式共用的接口：保证 cookie 最终都落到同一个路径、同一套验活口径。
pub trait LoginProvider: Send + Sync {
    fn method(&self) -> LoginMethod;
    fn ensure<'a>(&'a self, force: bool) -> LoginFuture<'a>;
}

#[derive(Clone, Debug)]
pub struct LoginService {
    pub method: LoginMethod,
    pub sso: sso::SsoConfig,
    pub qr: qr::QrConfig,
}

impl LoginService {
    pub fn from_section(section: &crate::ZhihuishuSection) -> Result<Self> {
        let method = section
            .login_method
            .as_deref()
            .and_then(LoginMethod::parse)
            .unwrap_or(LoginMethod::Sso);
        let sso = section.resolved_sso()?;
        let mut qr = qr::QrConfig::new(sso.cookie_path.clone());
        if let Some(service) = section.qr_service.as_deref()
            && !service.trim().is_empty()
        {
            qr.service = service.trim().to_owned();
        }
        Ok(Self { method, sso, qr })
    }

    /// 按配置执行一次「确保登录态」；二维码方式需要用户交互，不能在这里阻塞。
    pub async fn ensure(&self, force: bool) -> Result<Outcome> {
        match self.method {
            LoginMethod::Sso => sso::ensure(&self.sso, force).await,
            LoginMethod::Password => Ok(Outcome::failed(
                "账号密码登录待修复：CAS 人机验证未通过（TODO）；不自动尝试，避免触发风控".into(),
            )),
            LoginMethod::QrCode => {
                let current = ru41::adapters::cas_login::storage_state_map(&self.sso.cookie_path);
                if !force
                    && current
                        .get("ai-poly")
                        .map(|v| !v.is_empty())
                        .unwrap_or(false)
                {
                    match sso::verify(&current).await? {
                        Some(200) => {
                            let mut outcome = Outcome::new("valid");
                            outcome.code = Some(200);
                            outcome.detail = "存量 cookies.json 仍有效，跳过扫码".into();
                            return Ok(outcome);
                        }
                        code => eprintln!("[zhihuishu-login] 扫码方式验活 code={code:?}"),
                    }
                }
                Ok(Outcome::failed(
                    "二维码登录需要交互：请运行 `ru41 zhihuishu qr` 生成链接，用知到 App 扫码"
                        .into(),
                ))
            }
        }
    }

    pub async fn qr_begin(&self) -> Result<QrChallenge> {
        qr::begin(self.qr.clone()).await
    }

    pub async fn qr_poll(&self, challenge: &QrChallenge) -> Result<QrPoll> {
        challenge.poll().await
    }

    pub async fn qr_wait(&self, challenge: QrChallenge) -> Result<Outcome> {
        let poll = challenge.wait().await?;
        if !poll.completed {
            let reason = poll
                .message
                .clone()
                .unwrap_or_else(|| format!("status={}", poll.status));
            return Ok(Outcome::failed(format!("扫码未完成：{reason}")));
        }
        let outcome = challenge.complete(poll).await?;
        let status = match outcome.status.as_str() {
            "valid" => "valid",
            "refreshed" => "refreshed",
            _ => "failed",
        };
        Ok(Outcome {
            status,
            code: outcome.code,
            changed: outcome.changed,
            detail: outcome.detail,
        })
    }
}

impl LoginProvider for LoginService {
    fn method(&self) -> LoginMethod {
        self.method
    }

    fn ensure<'a>(&'a self, force: bool) -> LoginFuture<'a> {
        Box::pin(async move { self.ensure(force).await })
    }
}

/// 兼容旧调用：登录态自检 job 仍只关心「有效 / 续期 / 失败」。
pub async fn ensure_sso(cfg: &sso::SsoConfig, force: bool) -> Result<Outcome> {
    sso::ensure(cfg, force).await
}

pub fn _assert_provider_is_object_safe() {
    fn _takes(_: &dyn LoginProvider) {}
}
