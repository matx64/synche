use super::command::{GitError, WorkTree};
use crate::model::{DeviceId, FolderId};
use crate::net::messages::{Head, ObjectFormat, RepoState};

const HEADS: &str = "refs/heads/";
const ZERO_STAMP: (u64, DeviceId) = (0, DeviceId::from_bytes([0; 32]));

pub(super) async fn read_state(
    repo: &WorkTree,
    folder_id: FolderId,
    path: &str,
) -> Result<(RepoState, Vec<String>), GitError> {
    let format = repo
        .read(&["rev-parse", "--show-object-format"])
        .await?
        .success()?;
    let object_format = ObjectFormat::parse(&format.line())
        .ok_or_else(|| GitError::Failed("unknown object format".to_string()))?;
    let symbolic = repo.read(&["symbolic-ref", "--quiet", "HEAD"]).await?;
    let branch = match symbolic.code {
        Some(0) => {
            let name = symbolic.line();
            Some(name.strip_prefix(HEADS).unwrap_or(&name).to_string())
        }
        Some(1) => None,
        _ => return Err(symbolic.failure()),
    };
    let commit = repo
        .read(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"])
        .await?;
    let oid = (commit.code == Some(0)).then(|| commit.line());
    let head = match (branch, oid) {
        (Some(branch), Some(oid)) => Head::Branch(branch, oid),
        (Some(branch), None) => Head::Unborn(branch),
        (None, Some(oid)) => Head::Detached(oid),
        (None, None) => return Err(commit.failure()),
    };
    let branches = branch_names(repo).await?;
    Ok((
        RepoState {
            folder_id,
            repo: path.to_string(),
            object_format,
            head,
            head_stamp: ZERO_STAMP,
            worktrees: Vec::new(),
            refs: refs_digest(repo, HEADS).await?,
        },
        branches,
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
