//! 客户端路径布局：**平台目录**优先，容器习惯（`/etc/ru41`、`/data`）不再是默认。
//!
//! 解析顺序（先命中先用）：
//!
//! | 用途 | 候选 |
//! |---|---|
//! | 主配置 | `--config` → `$RU41_CONFIG` → `$RU41_HOME/ru41.toml` → `<config_dir>/ru41/ru41.toml` → `<config_dir>/ru41/config.toml` → `./ru41.toml` |
//! | 插件配置 | `$RU41_HOME/plugins.d` → `<config_dir>/ru41/plugins.d` |
//! | 数据目录 | `$RU41_HOME/data` → `<data_dir>/ru41` |
//! | 数据库 | `--db` → `<数据目录>/state.db` |
//!
//! `config_dir` / `data_dir` 来自 `dirs`：Linux 是 `$XDG_CONFIG_HOME`/`$XDG_DATA_HOME`
//! （缺省 `~/.config`、`~/.local/share`），macOS 是 `~/Library/Application Support`，
//! Windows 是 `%APPDATA%` / `%LOCALAPPDATA%`。
//!
//! 解析是**纯函数**（[`resolve`] 接收 [`Roots`]），测试可以注入假 HOME/XDG，
//! 不依赖进程环境。

use std::path::{Path, PathBuf};

use anyhow::Result;

/// 解析输入：全部来自环境或显式参数，测试可注入。
#[derive(Debug, Clone)]
pub struct Roots {
    pub cwd: PathBuf,
    /// `$RU41_HOME`（可选，裸机部署沿用它）。
    pub ru41_home: Option<PathBuf>,
    /// `$RU41_CONFIG`（可选）。
    pub ru41_config: Option<PathBuf>,
    /// 平台配置根（`dirs::config_dir()`）。
    pub config_dir: PathBuf,
    /// 平台数据根（`dirs::data_dir()`）。
    pub data_dir: PathBuf,
}

impl Roots {
    pub fn from_env() -> Result<Self> {
        let cwd = std::env::current_dir()?;
        let home = dirs::home_dir();
        let config_dir = dirs::config_dir()
            .or_else(|| home.as_ref().map(|h| h.join(".config")))
            .unwrap_or_else(|| cwd.clone());
        let data_dir = dirs::data_dir()
            .or_else(|| home.as_ref().map(|h| h.join(".local/share")))
            .unwrap_or_else(|| cwd.clone());
        Ok(Self {
            cwd,
            ru41_home: ru41::bootstrap::config::Config::ru41_home(),
            ru41_config: std::env::var_os("RU41_CONFIG").map(PathBuf::from),
            config_dir,
            data_dir,
        })
    }
}

/// 解析结果。
#[derive(Debug, Clone)]
pub struct ClientPaths {
    /// 实际使用的主配置；不存在时 `None`（走全默认配置）。
    pub config: Option<PathBuf>,
    pub plugin_root: PathBuf,
    pub data_dir: PathBuf,
    pub db: PathBuf,
}

impl ClientPaths {
    pub fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "config": self.config.as_ref().map(|p| p.display().to_string()),
            "plugin_root": self.plugin_root.display().to_string(),
            "data_dir": self.data_dir.display().to_string(),
            "db": self.db.display().to_string(),
        })
    }
}

/// 纯解析：不创建目录、不读文件（只做 `is_file` 判断）。
pub fn resolve(
    roots: &Roots,
    explicit_config: Option<&Path>,
    explicit_db: Option<&Path>,
) -> Result<ClientPaths> {
    let config = if let Some(path) = explicit_config {
        anyhow::ensure!(
            path.is_file(),
            "配置文件不存在：{0}（--config 显式指定时不会回退）",
            path.display()
        );
        Some(path.to_path_buf())
    } else {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(path) = &roots.ru41_config {
            candidates.push(path.clone());
        }
        if let Some(home) = &roots.ru41_home {
            candidates.push(home.join("ru41.toml"));
        }
        candidates.push(roots.config_dir.join("ru41").join("ru41.toml"));
        // 兼容旧布局（`~/.config/ru41/config.toml` / 仓库根目录开发用法）。
        candidates.push(roots.config_dir.join("ru41").join("config.toml"));
        candidates.push(roots.cwd.join("ru41.toml"));
        candidates.into_iter().find(|path| path.is_file())
    };

    // 插件配置根与宿主同一套规则：优先主配置旁边的 plugins.d（部署时配置、
    // 插件配置、数据库通常在一个目录树里），其次 RU41_HOME，最后平台目录。
    let plugin_root = roots
        .ru41_home
        .as_ref()
        .map(|home| home.join("plugins.d"))
        .or_else(|| {
            config
                .as_deref()
                .and_then(Path::parent)
                .map(|parent| parent.join("plugins.d"))
        })
        .unwrap_or_else(|| roots.config_dir.join("ru41").join("plugins.d"));

    let data_dir = roots
        .ru41_home
        .as_ref()
        .map(|home| home.join("data"))
        .unwrap_or_else(|| roots.data_dir.join("ru41"));

    let db = match explicit_db {
        Some(path) => path.to_path_buf(),
        None => data_dir.join("state.db"),
    };

    Ok(ClientPaths {
        config,
        plugin_root,
        data_dir,
        db,
    })
}

/// 确保数据目录存在（数据库父目录也一并创建）。
pub fn ensure_data_dir(paths: &ClientPaths) -> Result<()> {
    std::fs::create_dir_all(&paths.data_dir)?;
    if let Some(parent) = paths.db.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(dir: &Path) -> Roots {
        Roots {
            cwd: dir.join("cwd"),
            ru41_home: None,
            ru41_config: None,
            config_dir: dir.join("config"),
            data_dir: dir.join("data"),
        }
    }

    #[test]
    fn defaults_are_platform_dirs_not_container_paths() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        std::fs::create_dir_all(&roots.cwd).unwrap();

        let paths = resolve(&roots, None, None).unwrap();
        assert_eq!(paths.config, None, "没有配置文件就走全默认");
        assert_eq!(paths.data_dir, dir.path().join("data/ru41"));
        assert_eq!(paths.db, dir.path().join("data/ru41/state.db"));
        assert_eq!(paths.plugin_root, dir.path().join("config/ru41/plugins.d"));
        assert!(!paths.db.starts_with("/data"), "容器路径不能是客户端默认");
    }

    #[test]
    fn platform_config_dir_wins_over_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        std::fs::create_dir_all(roots.cwd.clone()).unwrap();
        std::fs::create_dir_all(roots.config_dir.join("ru41")).unwrap();
        std::fs::write(roots.config_dir.join("ru41/ru41.toml"), "").unwrap();
        std::fs::write(roots.cwd.join("ru41.toml"), "").unwrap();

        let paths = resolve(&roots, None, None).unwrap();
        assert_eq!(
            paths.config,
            Some(roots.config_dir.join("ru41/ru41.toml")),
            "平台配置目录优先于当前目录（分发形态）"
        );
    }

    #[test]
    fn ru41_home_beats_platform_dirs_and_keeps_plugins_beside_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut roots = roots(dir.path());
        roots.ru41_home = Some(dir.path().join("home"));
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        std::fs::write(dir.path().join("home/ru41.toml"), "").unwrap();

        let paths = resolve(&roots, None, None).unwrap();
        assert_eq!(paths.config, Some(dir.path().join("home/ru41.toml")));
        assert_eq!(paths.data_dir, dir.path().join("home/data"));
        assert_eq!(paths.plugin_root, dir.path().join("home/plugins.d"));
    }

    #[test]
    fn plugin_root_sits_beside_the_config_file() {
        // 部署时配置、plugins.d、数据库通常在一个目录树里；插件配置必须跟着
        // 主配置走，而不是跳到平台目录（否则 --config 指到别处就读不到插件配置）。
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let deployment = dir.path().join("deploy");
        std::fs::create_dir_all(deployment.join("plugins.d/papers")).unwrap();
        let config = deployment.join("ru41.toml");
        std::fs::write(&config, "").unwrap();

        let paths = resolve(&roots, Some(&config), None).unwrap();
        assert_eq!(paths.plugin_root, deployment.join("plugins.d"));
    }

    #[test]
    fn explicit_paths_are_respected() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let config = dir.path().join("custom.toml");
        std::fs::write(&config, "").unwrap();

        let paths = resolve(&roots, Some(&config), Some(&dir.path().join("x.db"))).unwrap();
        assert_eq!(paths.config.as_deref(), Some(config.as_path()));
        assert_eq!(paths.db, dir.path().join("x.db"));
    }

    #[test]
    fn missing_explicit_config_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let missing = dir.path().join("nope.toml");
        assert!(resolve(&roots, Some(&missing), None).is_err());
    }
}
