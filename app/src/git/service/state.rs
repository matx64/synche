use super::GitService;
use super::command::{GitError, WorkTree};
use super::linked::{Locator, Spot, label};
use crate::folder::links::LinkState;
use crate::folder::{FolderCtx, WorktreeState, WorktreeView};
use crate::model::{DeviceId, FolderId};
use crate::net::messages::{Head, LinkedWorktree, MAX_WORKTREES, ObjectFormat, RepoState};
use std::path::PathBuf;

const HEADS: &str = "refs/heads/";
const ZERO_STAMP: (u64, DeviceId) = (0, DeviceId::from_bytes([0; 32]));

pub(super) struct RawWorktree {
    pub(super) abs: PathBuf,
    pub(super) head: Option<Head>,
    pub(super) bare: bool,
    pub(super) prunable: bool,
}

pub(super) fn note_key(repo: &str, path: &str) -> String {
    format!("{repo}\u{1}{path}")
}

pub(super) fn head_text(head: &Head) -> String {
    match head {
        Head::Branch(name, _) => name.clone(),
        Head::Detached(oid) => format!("detached {}", oid.get(..12).unwrap_or(oid)),
        Head::Unborn(name) => format!("{name} (no commits yet)"),
    }
}

pub(super) async fn worktree_list(tree: &WorkTree) -> Result<Vec<RawWorktree>, GitError> {
    let listed = tree
        .read(&["worktree", "list", "--porcelain"])
        .await?
        .success()?;
    let mut out = Vec::new();
    let mut abs: Option<PathBuf> = None;
    let mut oid: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut detached = false;
    let mut bare = false;
    let mut prunable = false;
    for line in listed.stdout.split(|byte| *byte == b'\n') {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(path) = abs.take() {
                let head = match (oid.take(), branch.take(), detached, bare) {
                    (Some(oid), Some(name), false, false) => Some(Head::Branch(name, oid)),
                    (Some(oid), None, true, false) => Some(Head::Detached(oid)),
                    (None, Some(name), false, false) => Some(Head::Unborn(name)),
                    _ => None,
                };
                detached = false;
                out.push(RawWorktree {
                    abs: path,
                    head,
                    bare,
                    prunable,
                });
                bare = false;
                prunable = false;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            abs = Some(PathBuf::from(rest));
        } else if let Some(rest) = line.strip_prefix("HEAD ") {
            oid = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("branch ") {
            branch = rest.strip_prefix(HEADS).map(str::to_string);
        } else if line == "detached" {
            detached = true;
        } else if line == "bare" {
            bare = true;
        } else if line.starts_with("prunable") {
            prunable = true;
        }
    }
    Ok(out)
}

pub(super) async fn read_state(
    service: &GitService,
    tree: &WorkTree,
    ctx: &FolderCtx,
    path: &str,
    raws: Vec<RawWorktree>,
) -> Result<(RepoState, Vec<String>, Vec<WorktreeView>), GitError> {
    let format = tree
        .read(&["rev-parse", "--show-object-format"])
        .await?
        .success()?;
    let object_format = ObjectFormat::parse(&format.line())
        .ok_or_else(|| GitError::Failed("unknown object format".to_string()))?;
    let symbolic = tree.read(&["symbolic-ref", "--quiet", "HEAD"]).await?;
    let branch = match symbolic.code {
        Some(0) => {
            let name = symbolic.line();
            Some(name.strip_prefix(HEADS).unwrap_or(&name).to_string())
        }
        Some(1) => None,
        _ => return Err(symbolic.failure()),
    };
    let commit = tree
        .read(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"])
        .await?;
    let oid = (commit.code == Some(0)).then(|| commit.line());
    let head = match (branch, oid) {
        (Some(branch), Some(oid)) => Head::Branch(branch, oid),
        (Some(branch), None) => Head::Unborn(branch),
        (None, Some(oid)) => Head::Detached(oid),
        (None, None) => return Err(commit.failure()),
    };
    let branches = branch_names(tree).await?;
    let mut worktrees = Vec::new();
    let mut views = Vec::new();
    let mut linked = Vec::new();
    let mut locator = Locator::new(service, ctx);
    for raw in raws {
        if raw.bare || raw.prunable || locator.is_main(&raw, path) {
            continue;
        }
        let rel = match locator.spot(&raw.abs) {
            Spot::Inside(rel) => rel,
            Spot::Apart(link) => {
                let Some(head) = raw.head else {
                    continue;
                };
                let running = link.filter(|link| {
                    link.state == LinkState::Local || service.registry.get(link.folder).is_some()
                });
                let text = head_text(&head);
                let (state, note) = match running {
                    Some(link) if link.state == LinkState::Local => (WorktreeState::Local, None),
                    Some(link) => {
                        linked.push(LinkedWorktree {
                            folder_id: link.folder,
                            name: label(tree, &raw.abs),
                            head,
                        });
                        (WorktreeState::Synced, None)
                    }
                    None => (
                        WorktreeState::Pending,
                        ctx.peers()
                            .is_empty()
                            .then(|| "syncs once the folder is shared".to_string()),
                    ),
                };
                views.push(WorktreeView {
                    path: raw.abs.to_string_lossy().into_owned(),
                    head: Some(text),
                    state,
                    note,
                });
                continue;
            }
        };
        let Some(head) = raw.head.clone() else {
            continue;
        };
        let text = head_text(&head);
        if ctx.is_local_worktree(&rel) {
            views.push(WorktreeView {
                path: rel.as_str().to_string(),
                head: Some(text),
                state: WorktreeState::Local,
                note: None,
            });
            continue;
        }
        if worktrees.len() < MAX_WORKTREES {
            worktrees.push(crate::net::messages::WorktreeInfo {
                path: rel.as_str().to_string(),
                head,
            });
        }
        views.push(WorktreeView {
            path: rel.as_str().to_string(),
            head: Some(text),
            state: WorktreeState::Synced,
            note: None,
        });
    }
    views.sort_by(|a, b| a.path.cmp(&b.path));
    let mut unlinked: Vec<FolderId> = service
        .registry
        .links()
        .of(ctx.spec.folder_id, path)
        .into_iter()
        .filter(|link| link.state == LinkState::Removed)
        .map(|link| link.folder)
        .collect();
    unlinked.truncate(MAX_WORKTREES);
    linked.truncate(MAX_WORKTREES);
    Ok((
        RepoState {
            folder_id: ctx.spec.folder_id,
            repo: path.to_string(),
            object_format,
            head,
            head_stamp: ZERO_STAMP,
            worktrees,
            marks: Vec::new(),
            linked,
            unlinked,
            refs: refs_digest(tree, HEADS).await?,
        },
        branches,
        views,
    ))
}

async fn branch_names(repo: &WorkTree) -> Result<Vec<String>, GitError> {
    let listed = repo
        .read(&["for-each-ref", "--format=%(refname)", HEADS])
        .await?
        .success()?;
    Ok(listed
        .stdout
        .split(|byte| *byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter_map(|name| name.strip_prefix(HEADS))
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect())
}

pub(super) async fn refs_digest(repo: &WorkTree, prefix: &str) -> Result<[u8; 32], GitError> {
    let listed = repo
        .read(&[
            "for-each-ref",
            "--format=%(objectname)%00%(refname)%00%(symref)",
            prefix,
        ])
        .await?
        .success()?;
    let mut hasher = blake3::Hasher::new();
    for line in listed.stdout.split(|byte| *byte == b'\n') {
        let mut fields = line.split(|byte| *byte == 0);
        let (Some(oid), Some(name), Some(symref)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if !symref.is_empty() {
            continue;
        }
        let Some(name) = name.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        for part in [name, b"\0", oid, b"\n"] {
            hasher.update(part);
        }
    }
    Ok(*hasher.finalize().as_bytes())
}
