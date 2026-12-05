use super::{GitCapability, GitVersion, RepoKind, boundary_kind, repo_kind};
use tempfile::TempDir;

enum Row {
    Version(&'static str, Option<(bool, GitVersion)>),
    Pointer(&'static str, Option<RepoKind>),
    Oversized,
    Directory,
    Absent,
    LinkToWorktree,
}

fn version(major: u32, minor: u32, patch: u32) -> GitVersion {
    GitVersion {
        major,
        minor,
        patch,
    }
}

#[test]
fn t12_repo_detection() {
    let rows = [
        (
            "minimum version",
            Row::Version("git version 2.48.0\n", Some((true, version(2, 48, 0)))),
        ),
        (
            "last version below the minimum",
            Row::Version("git version 2.47.9", Some((false, version(2, 47, 9)))),
        ),
        (
            "single digit minor",
            Row::Version("git version 2.5.0", Some((false, version(2, 5, 0)))),
        ),
        (
            "next major",
            Row::Version("git version 3.0", Some((true, version(3, 0, 0)))),
        ),
        (
            "apple suffix",
            Row::Version(
                "git version 2.39.5 (Apple Git-154)",
                Some((false, version(2, 39, 5))),
            ),
        ),
        (
            "windows suffix",
            Row::Version(
                "git version 2.48.1.windows.1",
                Some((true, version(2, 48, 1))),
            ),
        ),
        (
            "release candidate suffix",
            Row::Version("git version 2.49-rc1", Some((true, version(2, 49, 0)))),
        ),
        ("unreadable output", Row::Version("hub version 9.9.9", None)),
        ("git directory", Row::Directory),
        ("no .git", Row::Absent),
        (
            "relative worktree pointer",
            Row::Pointer(
                "gitdir: ../.git/worktrees/wt\n",
                Some(RepoKind::LinkedWorktree),
            ),
        ),
        (
            "worktree of a bare main repository",
            Row::Pointer(
                "gitdir: /srv/tool.git/worktrees/wt\r\n",
                Some(RepoKind::LinkedWorktree),
            ),
        ),
        (
            "submodule pointer",
            Row::Pointer(
                "gitdir: ../../.git/modules/vendor/lib\n",
                Some(RepoKind::Submodule),
            ),
        ),
        (
            "submodule checked out under a worktrees directory",
            Row::Pointer(
                "gitdir: ../../.git/modules/worktrees/lib\n",
                Some(RepoKind::Submodule),
            ),
        ),
        (
            "worktree of a submodule",
            Row::Pointer(
                "gitdir: /src/app/.git/modules/lib/worktrees/wt\n",
                Some(RepoKind::LinkedWorktree),
            ),
        ),
        (
            "separate git directory",
            Row::Pointer("gitdir: /srv/stores/app.git\n", Some(RepoKind::Repository)),
        ),
        (
            "a .git file that points nowhere",
            Row::Pointer("notes\n", None),
        ),
        (
            "gitdir below the first line",
            Row::Pointer("notes\ngitdir: ../.git/worktrees/wt\n", None),
        ),
        ("oversized .git file", Row::Oversized),
        ("symlink to a worktree", Row::LinkToWorktree),
    ];
    for (name, row) in rows {
        let temp = TempDir::new().expect("temp dir");
        let dir = temp.path().join("work");
        std::fs::create_dir_all(&dir).expect("work tree");
        match row {
            Row::Version(output, expected) => {
                let capability = GitCapability::from_version_output(output);
                assert_eq!(
                    capability
                        .version()
                        .map(|found| (capability.supported(), found)),
                    expected,
                    "{name}"
                );
                assert_eq!(
                    capability.warning().is_none(),
                    capability.supported(),
                    "{name}: only a capable git is silent"
                );
            }
            Row::Pointer(text, expected) => {
                std::fs::write(dir.join(".git"), text).expect("pointer");
                assert_eq!(repo_kind(&dir), expected, "{name}");
                assert_eq!(
                    boundary_kind(&dir),
                    expected.filter(|kind| *kind != RepoKind::Repository),
                    "{name}"
                );
            }
            Row::Oversized => {
                let text = format!("gitdir: ../.git/worktrees/wt\n{}", "x".repeat(4096));
                std::fs::write(dir.join(".git"), text).expect("pointer");
                assert_eq!(repo_kind(&dir), None, "{name}");
            }
            Row::Directory => {
                std::fs::create_dir_all(dir.join(".git")).expect("git dir");
                assert_eq!(repo_kind(&dir), Some(RepoKind::Repository), "{name}");
                assert_eq!(boundary_kind(&dir), None, "{name}");
            }
            Row::Absent => assert_eq!(repo_kind(&dir), None, "{name}"),
            Row::LinkToWorktree => {
                std::fs::write(dir.join(".git"), "gitdir: ../.git/worktrees/wt\n")
                    .expect("pointer");
                let link = temp.path().join("link");
                std::os::unix::fs::symlink(&dir, &link).expect("link");
                assert_eq!(
                    boundary_kind(&link),
                    None,
                    "{name}: a symlink syncs as a symlink"
                );
            }
        }
    }
}
