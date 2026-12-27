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
