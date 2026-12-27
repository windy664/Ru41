//! 学习通笔记同步：引擎实现在独立项目 `windy664/chaoxing-notes`（源码依赖）。
//!
//! 本模块只做宿主侧适配：
//! - `engine`：把 ru41 的命令转成引擎 `Command` 并执行；
//! - [`backend`]：统一的笔记后端抽象（chaoxing / git / 未来的 onenote）。
pub mod backend;

#[cfg(unix)]
pub use chaoxing_notes::{Command as EngineCommand, cli_run};

use crate::ingress::cli::NotesCommand;

/// 把宿主子命令转成引擎命令；`Sync`/`Backends` 不走这里。
#[cfg(unix)]
fn to_engine(cmd: &NotesCommand) -> Option<EngineCommand> {
    Some(match cmd {
        NotesCommand::Folders { parent } => EngineCommand::Folders {
            parent: parent.clone(),
        },
        NotesCommand::Status => EngineCommand::Status,
        NotesCommand::Bootstrap {
            folder,
            vault,
            depth,
        } => EngineCommand::Bootstrap {
            folder: folder.clone(),
            vault: vault.clone(),
            depth: *depth,
        },
        NotesCommand::Run {
            folder,
            vault,
            depth,
            images_only,
            full,
        } => EngineCommand::Run {
            folder: folder.clone(),
            vault: vault.clone(),
            depth: *depth,
            images_only: *images_only,
            full: *full,
        },
        NotesCommand::Pull { folder, out, depth } => EngineCommand::Pull {
            folder: folder.clone(),
            out: out.clone(),
            depth: *depth,
        },
        NotesCommand::Push {
            folder,
            file,
            title,
        } => EngineCommand::Push {
            folder: folder.clone(),
            file: file.clone(),
            title: title.clone(),
        },
        NotesCommand::Mkfolder { parent, name } => EngineCommand::Mkfolder {
            parent: parent.clone(),
            name: name.clone(),
        },
        NotesCommand::Rmfolder { cid } => EngineCommand::Rmfolder { cid: cid.clone() },
        NotesCommand::Sync { .. } | NotesCommand::Backends => return None,
    })
}

/// 执行引擎子命令（chaoxing 专属）；`Sync`/`Backends` 由 [`backend`] 处理。
#[cfg(unix)]
pub async fn run_engine(
    cdp: &str,
    cookies: Option<&std::path::Path>,
    cmd: &NotesCommand,
) -> anyhow::Result<serde_json::Value> {
    match to_engine(cmd) {
        Some(engine) => match cookies {
            Some(path) => chaoxing_notes::cli_run_with_cookies(cdp, path, &engine).await,
            None => cli_run(cdp, &engine).await,
        },
        None => anyhow::bail!("该子命令由笔记后端抽象处理，不走学习通引擎"),
    }
}

/// 非 unix：引擎（`chaoxing-notes`）根本没编进来（它依赖 `flock` / 进程组等 unix 能力），
/// 所以这里不假装能用，直接把「不支持」当结果返回。
#[cfg(not(unix))]
pub async fn run_engine(
    _cdp: &str,
    _cookies: Option<&std::path::Path>,
    _cmd: &NotesCommand,
) -> anyhow::Result<serde_json::Value> {
    anyhow::bail!(
        "笔记同步引擎只在 unix 上可用（当前平台 {}/{} 未编译 chaoxing-notes）",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}
