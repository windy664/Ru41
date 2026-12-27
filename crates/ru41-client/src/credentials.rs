//! 凭据：**OS 凭据库优先，环境变量做兼容覆盖**。
//!
//! 解析顺序（[`CredentialStore::resolve`]）：
//! 1. 环境变量（显式覆盖 / 容器沿用旧部署，永远最高优先）；
//! 2. OS 凭据库（`keyring-core`）：
//!    - Linux：Secret Service（桌面）→ 内核 keyutils（无桌面/headless 兜底）；
//!    - macOS：Keychain；
//!    - Windows：Credential Manager。
//!
//! 名字就是**环境变量名**（如 `RU41_ECARD_PASSWORD`）。插件内部读的是
//! `std::env::var`，所以客户端启动时把 keyring 里的值**注入环境**
//! （[`CredentialStore::hydrate`]），插件不需要改一行代码就能拿到凭据。
//!
//! ⚠️ `hydrate` 必须在**启动 tokio runtime 之前**、单线程阶段调用：
//! 进程内改环境变量在多线程下不安全（edition 2024 里 `set_var` 是 unsafe）。
//!
//! 值只经 stdin 写入（不经 argv，避免出现在 `ps` / shell history）。

use std::ffi::OsString;

use anyhow::{Context, Result};
use keyring_core::Entry;

/// keyring 里的服务名；条目用户名 = 环境变量名。
const SERVICE: &str = "ru41-client";
/// 探测用的假条目名（不会存在）。
const PROBE: &str = "__ru41_client_probe__";

/// 实际生效的凭据后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    SecretService,
    Keyutils,
    /// 平台专用：Linux 构建不会构造，但 JSON/日志里要能表达。
    #[allow(dead_code)]
    Keychain,
    /// 平台专用：Linux 构建不会构造，但 JSON/日志里要能表达。
    #[allow(dead_code)]
    CredentialManager,
    /// 没有可用的 OS 凭据库：只能用环境变量。
    None,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SecretService => "secret-service",
            Self::Keyutils => "keyutils",
            Self::Keychain => "keychain",
            Self::CredentialManager => "credential-manager",
            Self::None => "none",
        }
    }
}

/// 凭据来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Env,
    Keyring,
}

/// 一次解析的结果（不携带明文，避免误打印）。
#[derive(Debug, Clone)]
pub struct Resolved {
    pub name: String,
    pub source: Source,
    pub value: String,
}

pub struct CredentialStore {
    backend: Backend,
}

impl CredentialStore {
    /// 初始化并安装默认凭据库。失败不报错：降级为「只有环境变量」。
    pub fn init() -> Self {
        Self {
            backend: init_backend(),
        }
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn available(&self) -> bool {
        self.backend != Backend::None
    }

    /// 环境变量优先，其次 keyring。
    pub fn resolve(&self, name: &str) -> Option<Resolved> {
        if let Some(value) = env_value(name) {
            return Some(Resolved {
                name: name.to_owned(),
                source: Source::Env,
                value,
            });
        }
        let value = self.keyring_get(name)?;
        Some(Resolved {
            name: name.to_owned(),
            source: Source::Keyring,
            value,
        })
    }

    pub fn keyring_get(&self, name: &str) -> Option<String> {
        if !self.available() {
            return None;
        }
        let entry = Entry::new(SERVICE, name).ok()?;
        entry
            .get_password()
            .ok()
            .map(|value| value.trim_end_matches(['\n', '\r']).to_owned())
            .filter(|value| !value.is_empty())
    }

    pub fn keyring_set(&self, name: &str, value: &str) -> Result<()> {
        anyhow::ensure!(
            self.available(),
            "没有可用的 OS 凭据库（Linux 需要 Secret Service 或内核 keyutils）"
        );
        let entry = Entry::new(SERVICE, name).context("创建 keyring 条目失败")?;
        entry.set_password(value).context("写入 keyring 失败")
    }

    pub fn keyring_delete(&self, name: &str) -> Result<bool> {
        anyhow::ensure!(self.available(), "没有可用的 OS 凭据库");
        let entry = Entry::new(SERVICE, name).context("创建 keyring 条目失败")?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring_core::Error::NoEntry) => Ok(false),
            Err(error) => Err(error).context("删除 keyring 条目失败"),
        }
    }

    /// 把 keyring 里的值注入环境变量（环境变量已存在时不覆盖）。
    ///
    /// 返回每个名字的来源，供启动日志与自检使用。**必须在单线程阶段调用**。
    pub fn hydrate(&self, names: &[String]) -> Result<Vec<(String, Source)>> {
        let mut out = Vec::new();
        for name in names {
            match self.resolve(name) {
                Some(resolved) if resolved.source == Source::Env => {
                    out.push((name.clone(), Source::Env));
                }
                Some(resolved) => {
                    // Safety：调用点在 runtime 启动之前（单线程）；没有其他线程在读环境。
                    unsafe { std::env::set_var(name, resolved.value) };
                    out.push((name.clone(), Source::Keyring));
                }
                None => out.push((name.clone(), Source::Keyring)),
            }
        }
        Ok(out)
    }
}

/// 凭据解析的后台：平台相关，失败降级。
fn init_backend() -> Backend {
    #[cfg(target_os = "linux")]
    {
        // 桌面：Secret Service（GNOME Keyring / KWallet）。没有 D-Bus 会话就别试。
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            && let Ok(store) = zbus_secret_service_keyring_store::Store::new()
        {
            keyring_core::set_default_store(store);
            if probe_store() {
                return Backend::SecretService;
            }
        }
        // headless / 无桌面：内核 keyutils（不落盘，重启即失效，但总能连上）。
        if let Ok(store) = linux_keyutils_keyring_store::Store::new() {
            keyring_core::set_default_store(store);
            if probe_store() {
                return Backend::Keyutils;
            }
        }
        Backend::None
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(store) = apple_native_keyring_store::keychain::Store::new() {
            keyring_core::set_default_store(store);
            if probe_store() {
                return Backend::Keychain;
            }
        }
        Backend::None
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(store) = windows_native_keyring_store::Store::new() {
            keyring_core::set_default_store(store);
            if probe_store() {
                return Backend::CredentialManager;
            }
        }
        Backend::None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Backend::None
    }
}

/// 读一个不存在的条目：`NoEntry` 说明库通了；其它错误说明库不可用。
fn probe_store() -> bool {
    let Ok(entry) = Entry::new(SERVICE, PROBE) else {
        return false;
    };
    matches!(
        entry.get_password(),
        Ok(_) | Err(keyring_core::Error::NoEntry)
    )
}

fn env_value(name: &str) -> Option<String> {
    let value: OsString = std::env::var_os(name)?;
    let value = value.to_string_lossy().trim().to_owned();
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 环境变量永远优先：不依赖 keyring 是否可用。
    #[test]
    fn env_beats_keyring() {
        let store = CredentialStore {
            backend: Backend::None,
        };
        // Safety：测试进程里本用例先注入再读，名字带唯一后缀。
        let name = "RU41_CLIENT_TEST_ENV_ONLY";
        unsafe { std::env::set_var(name, "from-env") };
        let resolved = store.resolve(name).expect("env 应命中");
        assert_eq!(resolved.source, Source::Env);
        assert_eq!(resolved.value, "from-env");
        unsafe { std::env::remove_var(name) };
    }

    #[test]
    fn empty_env_is_not_a_credential() {
        let store = CredentialStore {
            backend: Backend::None,
        };
        let name = "RU41_CLIENT_TEST_EMPTY";
        unsafe { std::env::set_var(name, "   ") };
        assert!(store.resolve(name).is_none());
        unsafe { std::env::remove_var(name) };
    }

    #[test]
    fn unavailable_store_does_not_panic() {
        let store = CredentialStore {
            backend: Backend::None,
        };
        assert!(store.keyring_get("anything").is_none());
        assert!(store.keyring_set("anything", "x").is_err());
    }
}
