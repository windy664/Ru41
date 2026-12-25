//! 内嵌课程 AI 网关进程：`ru41 serve` 拉起 `ru41-gateway`，并把 `/v1/*`
//! 反向代理到它（同一个端口、同一份 Ru41 token）。
//!
//! - 网关代码仍是 polymas（`ru41-gateway` 三行薄壳），不在 Ru41 复制；
//! - 子进程退出时由 [`GatewayProcess`] 的 Drop 杀掉，避免残留；
//! - 代理层在 `ingress::http::gateway`。

use anyhow::{Context, Result, bail};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::bootstrap::config::GatewaySection;

/// 一个已启动的网关子进程。
pub struct GatewayProcess {
    child: Child,
    pub base_url: String,
    pub api_key: Option<String>,
}

impl GatewayProcess {
    /// 按配置启动；`None` = 未启用。
    pub fn start(section: &GatewaySection) -> Result<Option<Self>> {
        if !section.is_enabled() {
            return Ok(None);
        }
        let listen = section.listen_or_default();
        let bin = resolve_bin(section.bin.as_deref())?;
        let api_key = std::env::var(section.api_key_env_or_default())
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());

        let mut cmd = Command::new(&bin);
        cmd.env("POLYMAS_RUST_HTTP", "1")
            .env("POLYMAS_ADDR", &listen)
            .env("POLYMAS_ALLOW_PROD_PORT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if let Some(key) = &api_key {
            cmd.env("POLYMAS_API_KEY", key);
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("启动课程 AI 网关失败: {}", bin.display()))?;
        let process = Self {
            child,
            base_url: format!("http://{listen}"),
            api_key,
        };
        process.wait_ready(section.start_timeout_secs_or_default())?;
        Ok(Some(process))
    }

    fn wait_ready(&self, timeout_secs: u64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect_timeout(
                &listen_addr(&self.base_url)?,
                Duration::from_millis(400),
            )
            .is_ok()
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        bail!(
            "课程 AI 网关在 {} 秒内没有就绪: {}",
            timeout_secs,
            self.base_url
        )
    }
}

impl Drop for GatewayProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn listen_addr(base_url: &str) -> Result<std::net::SocketAddr> {
    let rest = base_url
        .strip_prefix("http://")
        .unwrap_or(base_url)
        .trim_end_matches('/');
    rest.parse()
        .with_context(|| format!("网关地址不是 host:port: {rest}"))
}

fn resolve_bin(configured: Option<&str>) -> Result<PathBuf> {
    if let Some(path) = configured.filter(|s| !s.trim().is_empty()) {
        let path = PathBuf::from(path);
        if path.exists() {
            return Ok(path);
        }
        bail!("配置的网关可执行文件不存在: {}", path.display());
    }
    if let Ok(path) = std::env::var("RU41_GATEWAY_BIN")
        && !path.trim().is_empty()
        && Path::new(&path).exists()
    {
        return Ok(PathBuf::from(path));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("ru41-gateway");
        if sibling.exists() {
            return Ok(sibling);
        }
    }
    Ok(PathBuf::from("ru41-gateway"))
}
