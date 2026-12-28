//! git→gix 迁移的**对照测试**：同一个仓库，逐个方法比较 GixVault 与 GitVault。
//!
//! 只比较 gix 已接管的只读/历史子集；写/远端/rebase 仍由 GitVault 实现，
//! 所以不在这里重复验证。测试仓库用系统 git 创建（夹具与生产仓库同构）。

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use ru41::adapters::vault::GitVault;
use ru41::adapters::vault_gix::GixVault;
use ru41::ports::vault::Vault;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn commit(dir: &Path, files: &[(&str, &str)], removed: &[&str], message: &str) -> String {
    for (path, content) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    for path in removed {
        let _ = std::fs::remove_file(dir.join(path));
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn pair(dir: &Path) -> (Arc<dyn Vault>, Arc<dyn Vault>) {
    let cli: Arc<dyn Vault> = Arc::new(GitVault::new(dir, "origin", "main"));
    let gix: Arc<dyn Vault> = Arc::new(GixVault::new(dir, "origin", "main"));
    (cli, gix)
}

/// 建仓库：两个提交，覆盖新增/修改/删除/重命名/中文路径。
fn fixture() -> (tempfile::TempDir, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Vault Test"]);
    git(root, &["config", "user.email", "vault@test.local"]);

    let first = commit(
        root,
        &[
            ("a.md", "first\n"),
            ("dir/b.md", "bee\n"),
            ("gone.md", "bye\n"),
        ],
        &[],
        "feat: 第一条\n\n正文不该进 subject",
    );
    let second = commit(
        root,
        &[
            ("a.md", "first changed\n"),
            ("dir/c.md", "bee\n"),
            ("dir/中文.md", "中文内容\n"),
        ],
        &["gone.md", "dir/b.md"],
        "fix: 第二条",
    );
    (dir, first, second)
}

#[test]
fn head_sha_and_subject_match_git_cli() {
    let (dir, first, second) = fixture();
    let (cli, gix) = pair(dir.path());

    assert_eq!(gix.head_sha().unwrap(), cli.head_sha().unwrap());
    assert_eq!(gix.head_sha().unwrap(), second);
    assert_eq!(
        gix.head_subject(&second).unwrap(),
        cli.head_subject(&second).unwrap()
    );
    assert_eq!(gix.head_subject(&second).unwrap(), "fix: 第二条");
    assert_eq!(gix.head_subject(&first).unwrap(), "feat: 第一条");
}

#[test]
fn changed_files_and_entries_match_git_cli() {
    let (dir, first, second) = fixture();
    let (cli, gix) = pair(dir.path());

    let mut gix_files = gix.changed_files(&first, &second).unwrap();
    let mut cli_files = cli.changed_files(&first, &second).unwrap();
    gix_files.sort();
    cli_files.sort();
    assert_eq!(gix_files, cli_files, "changed_files 不一致");
    assert!(gix_files.contains(&"gone.md".to_owned()));
    assert!(gix_files.contains(&"dir/c.md".to_owned()));
    assert!(gix_files.contains(&"dir/中文.md".to_owned()));

    let mut gix_entries = gix.changed_entries(&first, &second).unwrap();
    let mut cli_entries = cli.changed_entries(&first, &second).unwrap();
    gix_entries.sort();
    cli_entries.sort();
    assert_eq!(
        gix_entries, cli_entries,
        "changed_entries 不一致（含删除标记）"
    );
    assert!(
        gix_entries.contains(&("gone.md".to_owned(), true)),
        "删除要标 true"
    );
    // 重命名按 --no-renames 语义 = 旧路径删除 + 新路径新增。
    assert!(gix_entries.contains(&("dir/b.md".to_owned(), true)));
    assert!(gix_entries.contains(&("dir/c.md".to_owned(), false)));
}

#[test]
fn list_files_and_read_file_at_match_git_cli() {
    let (dir, first, second) = fixture();
    let (cli, gix) = pair(dir.path());

    assert_eq!(
        gix.list_files(&first, "dir/").unwrap(),
        cli.list_files(&first, "dir/").unwrap()
    );
    assert_eq!(
        gix.list_files(&second, "").unwrap(),
        cli.list_files(&second, "").unwrap()
    );

    for (rev, path) in [
        (&first, "a.md"),
        (&second, "a.md"),
        (&second, "dir/中文.md"),
        (&first, "dir/c.md"),
        (&second, "no-such-file.md"),
    ] {
        assert_eq!(
            gix.read_file_at(rev, path).unwrap(),
            cli.read_file_at(rev, path).unwrap(),
            "read_file_at({rev}, {path}) 不一致"
        );
    }
    assert_eq!(
        gix.read_file_at(&second, "dir/中文.md").unwrap().as_deref(),
        Some("中文内容\n")
    );
    assert!(
        gix.read_file_at(&second, "no-such-file.md")
            .unwrap()
            .is_none()
    );
}

#[test]
fn is_ancestor_matches_git_cli() {
    let (dir, first, second) = fixture();
    let (cli, gix) = pair(dir.path());

    assert_eq!(
        gix.is_ancestor(&first, &second).unwrap(),
        cli.is_ancestor(&first, &second).unwrap()
    );
    assert!(gix.is_ancestor(&first, &second).unwrap());
    assert_eq!(
        gix.is_ancestor(&second, &first).unwrap(),
        cli.is_ancestor(&second, &first).unwrap()
    );
    assert!(!gix.is_ancestor(&second, &first).unwrap());
}

#[test]
fn delegated_write_and_commit_still_use_working_cli_path() {
    let (dir, _first, _second) = fixture();
    let (cli, gix) = pair(dir.path());

    gix.write_file("notes/新笔记.md", "正文\n").unwrap();
    assert!(gix.commit_all("[ru41] 对照测试").unwrap());

    // 提交后两边的 HEAD / subject 必须一致（gix 读到的就是 CLI 写出来的）。
    assert_eq!(gix.head_sha().unwrap(), cli.head_sha().unwrap());
    assert_eq!(
        gix.head_subject(&gix.head_sha().unwrap()).unwrap(),
        "[ru41] 对照测试"
    );
    assert_eq!(
        gix.read_file_at(&gix.head_sha().unwrap(), "notes/新笔记.md")
            .unwrap()
            .as_deref(),
        Some("正文\n")
    );
}

/// 建一个带 .gitignore 的仓库（提交基线）。
fn ignored_fixture(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "Vault Test"]);
    git(dir, &["config", "user.email", "vault@test.local"]);
    std::fs::write(dir.join(".gitignore"), "*.tmp\n/.obsidian/\n").unwrap();
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::write(dir.join("notes/a.md"), "a\n").unwrap();
    std::fs::write(dir.join("gone.md"), "bye\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "baseline"]);
}

/// 对两个工作区施加同样的改动（新增/修改/删除/重命名 + 被忽略文件）。
fn apply_changes(dir: &Path) {
    std::fs::write(dir.join("notes/a.md"), "a changed\n").unwrap();
    std::fs::write(dir.join("notes/new.md"), "new\n").unwrap();
    std::fs::remove_file(dir.join("gone.md")).unwrap();
    std::fs::rename(dir.join("notes/new.md"), dir.join("notes/renamed.md")).unwrap();
    std::fs::write(dir.join("noise.tmp"), "ignored\n").unwrap();
    std::fs::create_dir_all(dir.join(".obsidian")).unwrap();
    std::fs::write(dir.join(".obsidian/workspace.json"), "ignored\n").unwrap();
}

fn status_lines(dir: &Path) -> Vec<String> {
    git(dir, &["status", "--porcelain"])
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn tree_files(dir: &Path) -> Vec<String> {
    git(dir, &["ls-tree", "-r", "--name-only", "HEAD"])
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn commit_all_matches_git_cli_on_ignored_fixture() {
    let gix_dir = tempfile::tempdir().unwrap();
    let cli_dir = tempfile::tempdir().unwrap();
    ignored_fixture(gix_dir.path());
    ignored_fixture(cli_dir.path());
    apply_changes(gix_dir.path());
    apply_changes(cli_dir.path());

    let gix: Arc<dyn Vault> = Arc::new(GixVault::new(gix_dir.path(), "origin", "main"));
    let cli: Arc<dyn Vault> = Arc::new(GitVault::new(cli_dir.path(), "origin", "main"));

    assert!(gix.commit_all("[ru41] gix 提交").unwrap(), "有改动应提交");
    assert!(cli.commit_all("[ru41] cli 提交").unwrap(), "有改动应提交");

    // 工作区干净（index 与 HEAD、index 与磁盘都一致）。
    assert_eq!(status_lines(gix_dir.path()), Vec::<String>::new());
    assert_eq!(status_lines(cli_dir.path()), Vec::<String>::new());

    // tree 文件集合一致，且被忽略的文件/目录没有进 tree。
    assert_eq!(tree_files(gix_dir.path()), tree_files(cli_dir.path()));
    let files = tree_files(gix_dir.path());
    assert!(files.contains(&"notes/a.md".to_owned()));
    assert!(files.contains(&"notes/renamed.md".to_owned()));
    assert!(!files.contains(&"gone.md".to_owned()));
    assert!(!files.iter().any(|path| path.ends_with(".tmp")));
    assert!(!files.iter().any(|path| path.starts_with(".obsidian/")));
    assert!(!files.iter().any(|path| path.starts_with(".git/")));

    // 内容一致：同一提交路径下读到的文件字节相同。
    for path in ["notes/a.md", "notes/renamed.md"] {
        assert_eq!(
            gix.read_file_at(&gix.head_sha().unwrap(), path).unwrap(),
            cli.read_file_at(&cli.head_sha().unwrap(), path).unwrap(),
            "{path} 内容不一致"
        );
    }

    // 没有新改动时返回 false（两边一致，都不产生空提交）。
    let before = cli.head_sha().unwrap();
    assert!(!gix.commit_all("noop").unwrap(), "gix 不应产生空提交");
    assert!(!cli.commit_all("noop").unwrap(), "cli 不应产生空提交");
    assert_eq!(cli.head_sha().unwrap(), before);
}

/// 本地 bare 远端 + 两个克隆（gix / cli），用来做 fetch/push 的对照。
fn remote_fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let bare = tempfile::tempdir().unwrap();
    git(bare.path(), &["init", "-q", "--bare", "-b", "main"]);

    let work = tempfile::tempdir().unwrap();
    git(work.path(), &["init", "-q", "-b", "main"]);
    git(work.path(), &["config", "user.name", "Vault Test"]);
    git(work.path(), &["config", "user.email", "vault@test.local"]);
    std::fs::write(work.path().join("README.md"), "init\n").unwrap();
    git(work.path(), &["add", "-A"]);
    git(work.path(), &["commit", "-q", "-m", "init"]);
    git(
        work.path(),
        &["remote", "add", "origin", bare.path().to_str().unwrap()],
    );
    git(work.path(), &["push", "-q", "-u", "origin", "main"]);

    let clone = |dir: &Path| {
        git(
            dir.parent().unwrap(),
            &[
                "clone",
                "-q",
                bare.path().to_str().unwrap(),
                dir.file_name().unwrap().to_str().unwrap(),
            ],
        );
        git(dir, &["config", "user.name", "Vault Test"]);
        git(dir, &["config", "user.email", "vault@test.local"]);
    };
    let gix_dir = tempfile::tempdir().unwrap();
    let cli_dir = tempfile::tempdir().unwrap();
    // clone 需要目标目录尚不存在；tempdir 已存在，改用「克隆到子目录再上移」不划算，
    // 直接 init + 配 origin 也等价。
    for dir in [gix_dir.path(), cli_dir.path()] {
        git(dir, &["init", "-q", "-b", "main"]);
        // gix 的 fetch/commit 会写 reflog 与提交对象，必须有 committer/author。
        // CI 上没有全局 git 身份，仓库内必须显式配置（本地开发环境通常有全局身份，
        // 所以这个缺口只在 CI 暴露）。
        git(dir, &["config", "user.name", "Vault Test"]);
        git(dir, &["config", "user.email", "vault@test.local"]);
        git(
            dir,
            &["remote", "add", "origin", bare.path().to_str().unwrap()],
        );
        git(dir, &["fetch", "-q", "origin"]);
        git(dir, &["reset", "-q", "--hard", "origin/main"]);
    }
    let _ = clone;
    (bare, work, gix_dir, cli_dir)
}

#[test]
fn gix_fetch_matches_git_cli_on_local_bare_remote() {
    let (bare, work, gix_dir, cli_dir) = remote_fixture();

    // 远端前进一个提交。
    std::fs::write(work.path().join("new.md"), "remote change\n").unwrap();
    git(work.path(), &["add", "-A"]);
    git(work.path(), &["commit", "-q", "-m", "remote second"]);
    git(work.path(), &["push", "-q", "origin", "main"]);
    let remote_head = git(work.path(), &["rev-parse", "HEAD"]);

    let gix: Arc<dyn Vault> = Arc::new(GixVault::new(gix_dir.path(), "origin", "main"));
    let cli: Arc<dyn Vault> = Arc::new(GitVault::new(cli_dir.path(), "origin", "main"));
    gix.fetch().unwrap();
    cli.fetch().unwrap();

    // 两边更新后的远端跟踪引用一致，并且指向远端最新提交。
    assert_eq!(gix.remote_head().unwrap(), remote_head);
    assert_eq!(cli.remote_head().unwrap(), remote_head);
    assert_eq!(
        git(gix_dir.path(), &["rev-parse", "origin/main"]),
        git(cli_dir.path(), &["rev-parse", "origin/main"])
    );
    assert_eq!(
        gix.head_subject(&gix.remote_head().unwrap()).unwrap(),
        "remote second"
    );
    let _ = bare;
}

#[test]
fn gix_push_delegation_advances_bare_remote_like_git_cli() {
    let (bare, _work, gix_dir, cli_dir) = remote_fixture();
    let gix: Arc<dyn Vault> = Arc::new(GixVault::new(gix_dir.path(), "origin", "main"));
    let cli: Arc<dyn Vault> = Arc::new(GitVault::new(cli_dir.path(), "origin", "main"));

    // gix 提交 + push（push 仍走 GitVault 委托）。
    gix.write_file("gix.txt", "from gix\n").unwrap();
    assert!(gix.commit_all("[ru41] gix").unwrap());
    gix.push().unwrap();
    assert_eq!(
        git(bare.path(), &["rev-parse", "main"]),
        gix.head_sha().unwrap(),
        "gix 侧 push 后远端应等于本地 HEAD"
    );

    // CLI 侧先对齐 gix 推上去的远端，再提交 + push（两个写者场景）。
    cli.fetch().unwrap();
    cli.checkout_hard(&cli.remote_head().unwrap()).unwrap();
    cli.write_file("cli.txt", "from cli\n").unwrap();
    assert!(cli.commit_all("[ru41] cli").unwrap());
    cli.push().unwrap();
    assert_eq!(
        git(bare.path(), &["rev-parse", "main"]),
        cli.head_sha().unwrap(),
        "cli 侧 push 后远端应等于本地 HEAD"
    );
}
