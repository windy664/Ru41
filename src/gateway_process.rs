//! 内嵌课程 AI 网关：`ru41 serve` / `ru41 worker` 在本进程内起 polymas，
//! `ru41 serve` 还会把同端口的 `/v1/*` 反向代理到它（同一个端口、同一份 Ru41 token）。
//!
//! - 默认**进程内嵌入**（`polymas::serve::start`），不依赖外部 `ru41-gateway` 二进制；
//! - `[gateway].bin` 显式给了可执行文件时仍走子进程（兼容旧部署/独立网关）；
//! - 子进程由 [`GatewayProcess`] 的 Drop 杀掉；嵌入实例 Drop 只置停止标志；
//! - 代理层在 `ingress::http::gateway`。

use anyhow::{Context, Result, anyhow, bail};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::bootstrap::config::GatewaySection;

enum Runtime {
    Embedded(polymas::serve::ServerHandle),
    Child(Child),
}

/// 一个已启动的网关。
pub struct GatewayProcess {
    runtime: Runtime,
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
        let api_key = std::env::var(section.api_key_env_or_default())
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());

        // 显式配置了二进制 ⇒ 保留旧的子进程模式（独立网关/测试替身）。
        if let Some(bin) = section
            .bin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let bin = PathBuf::from(bin);
            if !bin.exists() {
                bail!("配置的网关可执行文件不存在: {}", bin.display());
            }
            let child = spawn_child(&bin, &listen, api_key.as_deref())?;
            let process = Self {
                runtime: Runtime::Child(child),
                base_url: format!("http://{listen}"),
                api_key,
            };
            process.wait_ready(section.start_timeout_secs_or_default())?;
            return Ok(Some(process));
        }

        // 默认：进程内嵌入。绑定同步完成，返回即已监听。
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.insert("POLYMAS_RUST_HTTP".to_owned(), "1".to_owned());
        env.insert("POLYMAS_ADDR".to_owned(), listen.clone());
        env.insert("POLYMAS_ALLOW_PROD_PORT".to_owned(), "1".to_owned());
        if let Some(key) = &api_key {
            env.insert("POLYMAS_API_KEY".to_owned(), key.clone());
        }
        let server = polymas::serve::start(env)
            .map_err(|error| anyhow::anyhow!("启动内嵌课程 AI 网关失败: {error}"))?;
        let base_url = server.base_url().to_owned();
        Ok(Some(Self {
            runtime: Runtime::Embedded(server),
            base_url,
            api_key,
        }))
    }

    /// 网关实际提供的模型 id 列表（`GET /v1/models`，含上游模型与课程别名）。
    ///
    /// 在独立线程里发请求：`reqwest::blocking` 不能在 tokio runtime 里构造，
    /// 而启动路径（serve/worker）是 async 的。失败只告警，调用方回退到默认模型。
    pub fn model_ids(&self) -> Vec<String> {
        // 网关刚起时 worker 线程还在 warmup，/v1/models 可能只回默认模型 +
        // 静态别名，拿不到上游模型。等上游模型出现再返回，避免「API 进程有
        // 134 个、worker 只有几十个」这种两边模型目录不一致。
        let mut last: Vec<String> = Vec::new();
        for attempt in 0..8 {
            match self.try_model_ids() {
                Ok((ids, upstream)) => {
                    last = ids;
                    if upstream > 0 {
                        eprintln!(
                            "[gateway] /v1/models: {} 个（upstream={upstream}）",
                            last.len()
                        );
                        return last;
                    }
                }
                Err(error) if attempt == 7 => {
                    eprintln!("[gateway] 拉取 /v1/models 失败: {error:#}");
                }
                Err(_) => {}
            }
            if attempt < 7 {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        eprintln!(
            "[gateway] /v1/models 未等到上游模型（回退 {} 个）",
            last.len()
        );
        last
    }

    fn try_model_ids(&self) -> Result<(Vec<String>, usize)> {
        let url = format!("{}/v1/models", self.base_url.trim_end_matches('/'));
        let api_key = self.api_key.clone();
        std::thread::spawn(move || -> Result<(Vec<String>, usize)> {
            let client = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .context("创建网关模型列表客户端失败")?;
            let mut request = client.get(&url);
            if let Some(key) = api_key {
                request = request.bearer_auth(key);
            }
            let body: serde_json::Value = request
                .send()
                .with_context(|| format!("请求 {url} 失败"))?
                .error_for_status()
                .with_context(|| format!("{url} 返回非 2xx"))?
                .json()
                .context("解析网关 /v1/models 失败")?;
            let mut ids = Vec::new();
            let mut upstream = 0usize;
            for item in body
                .get("data")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(id) = item
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                if item.get("kind").and_then(serde_json::Value::as_str) == Some("upstream") {
                    upstream += 1;
                }
                if !ids.iter().any(|existing| existing == id) {
                    ids.push(id.to_owned());
                }
            }
            Ok((ids, upstream))
        })
        .join()
        .map_err(|_| anyhow!("网关模型列表线程 panic"))?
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
        match &mut self.runtime {
            Runtime::Embedded(server) => server.shutdown(),
            Runtime::Child(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn spawn_child(bin: &Path, listen: &str, api_key: Option<&str>) -> Result<Child> {
    let mut cmd = Command::new(bin);
    cmd.env("POLYMAS_RUST_HTTP", "1")
        .env("POLYMAS_ADDR", listen)
        .env("POLYMAS_ALLOW_PROD_PORT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(key) = api_key {
        cmd.env("POLYMAS_API_KEY", key);
    }
    cmd.spawn()
        .with_context(|| format!("启动课程 AI 网关失败: {}", bin.display()))
}

fn listen_addr(base_url: &str) -> Result<std::net::SocketAddr> {
    let rest = base_url
        .strip_prefix("http://")
        .unwrap_or(base_url)
        .trim_end_matches('/');
    rest.parse()
        .with_context(|| format!("网关地址不是 host:port: {rest}"))
}
