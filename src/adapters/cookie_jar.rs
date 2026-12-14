//! 最小 cookie 存储：按 (域, 名) 存值，可快照 / 回灌。
//!
//! 联奕 CAS、图书馆、学习通都需要同一套「按域匹配 + 可持久化」的 jar；
//! 之前三处各复制一份，行为一旦漂移（比如 host 匹配规则）就会互相打架。
//! 这里只保留最朴素的语义：同名跨域以先种下的为准，与浏览器一致。

use reqwest::cookie::CookieStore;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// 简单 cookie jar（线程安全，可克隆快照）。
#[derive(Default)]
pub struct SimpleJar {
    cookies: Mutex<BTreeMap<(String, String), String>>,
}

impl SimpleJar {
    pub fn host_matches(domain: &str, host: &str) -> bool {
        host == domain || host.ends_with(&format!(".{domain}"))
    }

    /// 全部 cookie（域, 名, 值），按 (域, 名) 升序。
    pub fn snapshot(&self) -> Vec<(String, String, String)> {
        self.cookies
            .lock()
            .unwrap()
            .iter()
            .map(|((domain, name), value)| (domain.clone(), name.clone(), value.clone()))
            .collect()
    }

    /// 同名取第一个非空值（跨域同名以先种下的为准，与浏览器一致）。
    pub fn merged(&self) -> BTreeMap<String, String> {
        let mut out: BTreeMap<String, String> = BTreeMap::new();
        for (_, name, value) in self.snapshot() {
            if value.is_empty() {
                continue;
            }
            out.entry(name).or_insert(value);
        }
        out
    }

    /// 取第一个非空的同名 cookie（学习通按名字找 `_uid`/`fid`）。
    pub fn get(&self, name: &str) -> Option<String> {
        self.cookies
            .lock()
            .unwrap()
            .iter()
            .find(|((_, key), value)| key == name && !value.is_empty())
            .map(|(_, value)| value.clone())
    }

    /// 把快照回灌进 jar（会话文件恢复）。
    pub fn restore(&self, cookies: &[(String, String, String)]) {
        let mut jar = self.cookies.lock().unwrap();
        for (domain, name, value) in cookies {
            jar.insert((domain.clone(), name.clone()), value.clone());
        }
    }
}

impl CookieStore for SimpleJar {
    fn set_cookies(
        &self,
        cookie_headers: &mut dyn Iterator<Item = &reqwest::header::HeaderValue>,
        url: &url::Url,
    ) {
        let host = url.host_str().unwrap_or_default().to_owned();
        let mut jar = self.cookies.lock().unwrap();
        for raw in cookie_headers {
            let Ok(text) = raw.to_str() else { continue };
            let mut parts = text.split(';');
            let Some(kv) = parts.next() else { continue };
            let Some((name, value)) = kv.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let domain = parts
                .filter_map(|attr| {
                    let attr = attr.trim();
                    attr.strip_prefix("domain=")
                        .or_else(|| attr.strip_prefix("Domain="))
                })
                .map(|d| d.trim_start_matches('.').to_owned())
                .next()
                .unwrap_or(host.clone());
            jar.insert((domain, name.to_owned()), value.trim().to_owned());
        }
    }

    fn cookies(&self, url: &url::Url) -> Option<reqwest::header::HeaderValue> {
        let host = url.host_str().unwrap_or_default();
        let jar = self.cookies.lock().unwrap();
        let pairs: Vec<String> = jar
            .iter()
            .filter(|((domain, _), value)| Self::host_matches(domain, host) && !value.is_empty())
            .map(|((_, name), value)| format!("{name}={value}"))
            .collect();
        if pairs.is_empty() {
            return None;
        }
        reqwest::header::HeaderValue::from_str(&pairs.join("; ")).ok()
    }
}
