//! 极简 CDP 客户端：连接一个已登录的 Chromium，顺序执行命令。
use anyhow::{Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::{Duration, sleep};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

pub struct Cdp {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next: u64,
    target_id: String,
}

impl Cdp {
    pub async fn connect(base: &str) -> Result<Self> {
        // 每次同步都开一个干净标签页，避免复用残留的编辑器/详情页
        let client = reqwest::Client::new();
        let page: Value = client
            .put(format!("{base}/json/new?about:blank"))
            .send()
            .await?
            .json()
            .await?;
        let url = page["webSocketDebuggerUrl"]
            .as_str()
            .ok_or_else(|| anyhow!("target 缺少 webSocketDebuggerUrl"))?;
        let target_id = page["id"].as_str().unwrap_or_default().to_string();
        let (ws, _) = connect_async(url).await?;
        let mut c = Self {
            ws,
            next: 0,
            target_id,
        };
        c.send("Page.enable", json!({})).await?;
        c.send("Runtime.enable", json!({})).await?;
        c.send("Network.enable", json!({})).await?;
        Ok(c)
    }

    pub async fn send(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        let msg = json!({"id": id, "method": method, "params": params});
        self.ws.send(Message::Text(msg.to_string().into())).await?;
        loop {
            let m = tokio::time::timeout(std::time::Duration::from_secs(120), self.ws.next())
                .await
                .map_err(|_| anyhow!("CDP {method} 超时（120s 无响应）"))?
                .ok_or_else(|| anyhow!("CDP 连接关闭"))??;
            let text = match m {
                Message::Text(t) => t.to_string(),
                Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => bail!("CDP 连接被关闭"),
                _ => continue,
            };
            let v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                if let Some(err) = v.get("error") {
                    bail!("CDP {method}: {err}");
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    pub async fn eval(&mut self, expr: &str) -> Result<Value> {
        let r = self
            .send(
                "Runtime.evaluate",
                json!({"expression": expr, "awaitPromise": true, "returnByValue": true}),
            )
            .await?;
        if let Some(ex) = r.get("exceptionDetails") {
            bail!("JS 异常: {ex}");
        }
        Ok(r.get("result")
            .and_then(|x| x.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn eval_str(&mut self, expr: &str) -> Result<String> {
        let v = self.eval(expr).await?;
        Ok(match v {
            Value::String(s) => s,
            Value::Null => String::new(),
            other => other.to_string(),
        })
    }

    pub async fn nav(&mut self, url: &str, wait_ms: u64) -> Result<()> {
        self.send("Page.navigate", json!({"url": url})).await?;
        sleep(Duration::from_millis(wait_ms)).await;
        Ok(())
    }

    pub async fn insert_text(&mut self, text: &str) -> Result<()> {
        self.send("Input.insertText", json!({"text": text})).await?;
        Ok(())
    }

    pub async fn click_js(&mut self, expr: &str) -> Result<bool> {
        let v = self
            .eval(&format!(
                "(()=>{{const e={expr}; if(!e) return false; e.click(); return true;}})()"
            ))
            .await?;
        Ok(v.as_bool().unwrap_or(false))
    }

    pub async fn url(&mut self) -> Result<String> {
        self.eval_str("location.href").await
    }

    /// 返回浏览器里所有 cookie：(name, value, domain)
    pub async fn cookies(&mut self) -> Result<Vec<(String, String, String)>> {
        let v = self.send("Network.getAllCookies", json!({})).await?;
        let mut out = Vec::new();
        for c in v["cookies"].as_array().cloned().unwrap_or_default() {
            out.push((
                c["name"].as_str().unwrap_or("").to_string(),
                c["value"].as_str().unwrap_or("").to_string(),
                c["domain"].as_str().unwrap_or("").to_string(),
            ));
        }
        Ok(out)
    }

    pub async fn close(&mut self) {
        let _ = self
            .send("Target.closeTarget", json!({"targetId": self.target_id}))
            .await;
    }
}
