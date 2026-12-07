use super::command::{GitError, WorkTree};
use crate::folder::{BranchDivergence, FolderCtx, GitNote};
use crate::model::DeviceId;
use crate::model::FolderId;
use crate::net::messages::{Head, ObjectFormat, RepoState};
use crate::store::Store;
use crate::util::paths::device_id_text;
use std::collections::{BTreeMap, HashSet};

const HEADS: &str = "refs/heads/";
const PASSES: usize = 3;

#[derive(Debug, Clone, PartialEq)]
struct LocalState {
    tips: BTreeMap<String, String>,
    branches: BTreeMap<String, String>,
    head: Head,
}

enum BranchOutcome {
    Created,
    Moved,
    Current,
    DeletedLocally,
    Behind,
    Lost,
    Diverged(u32, u32),
}

enum HeadOutcome {
    Moved,
    Adopted,
    Kept,
    Refused,
    Lost,
}

fn zero_oid(format: ObjectFormat) -> String {
    "0".repeat(match format {
        ObjectFormat::Sha1 => 40,
        ObjectFormat::Sha256 => 64,
    })
}

pub(super) fn head_fields(head: &Head) -> (&'static str, &str, &str) {
    match head {
        Head::Branch(name, oid) => ("branch", name, oid),
        Head::Detached(oid) => ("detached", "", oid),
        Head::Unborn(name) => ("unborn", name, ""),
    }
}

pub(super) fn head_from_fields(kind: &str, name: &str, oid: &str) -> Option<Head> {
    match kind {
        "branch" if !name.is_empty() && !oid.is_empty() => {
            Some(Head::Branch(name.to_string(), oid.to_string()))
        }
        "detached" if !oid.is_empty() => Some(Head::Detached(oid.to_string())),
        "unborn" if !name.is_empty() => Some(Head::Unborn(name.to_string())),
        _ => None,
    }
}

fn head_branch(state: &RepoState) -> Option<&str> {
    match &state.head {
        Head::Branch(name, _) => Some(name),
        _ => None,
    }
}

async fn read_local(tree: &WorkTree, remote: &str) -> Result<LocalState, GitError> {
    let tips = list_refs(tree, &format!("refs/remotes/{remote}/")).await?;
    let branches = list_refs(tree, HEADS).await?;
    let head = read_head(tree).await?;
    Ok(LocalState {
        tips,
        branches,
        head,
    })
}

fn head_targets(head: &Head, branch: &str) -> bool {
    matches!(head, Head::Branch(name, _) | Head::Unborn(name) if name == branch)
}

pub(crate) async fn read_head(tree: &WorkTree) -> Result<Head, GitError> {
    let symbolic = tree.read(&["symbolic-ref", "--quiet", "HEAD"]).await?;
    let target = match symbolic.code {
        Some(0) => Some(symbolic.line()),
        Some(1) => None,
        _ => return Err(symbolic.failure()),
    };
    let commit = tree
        .read(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"])
        .await?;
    let oid = (commit.code == Some(0)).then(|| commit.line());
    match (target, oid) {
        (Some(target), Some(oid)) => Ok(match target.strip_prefix(HEADS) {
            Some(name) => Head::Branch(name.to_string(), oid),
            None => Head::Detached(oid),
        }),
        (Some(target), None) => Ok(Head::Unborn(
            target.strip_prefix(HEADS).unwrap_or(&target).to_string(),
        )),
        (None, Some(oid)) => Ok(Head::Detached(oid)),
        (None, None) => Ok(Head::Detached(String::new())),
    }
}

async fn list_refs(tree: &WorkTree, prefix: &str) -> Result<BTreeMap<String, String>, GitError> {
    let listed = tree
        .read(&[
            "for-each-ref",
            "--format=%(objectname)%00%(refname)%00%(symref)",
            prefix,
        ])
        .await?
        .success()?;
    let mut out = BTreeMap::new();
    for line in listed.stdout.split(|byte| *byte == b'\n') {
        let mut fields = line.split(|byte| *byte == 0);
        let (Some(oid), Some(name), Some(symref)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if !symref.is_empty() || !(oid.len() == 40 || oid.len() == 64) {
            continue;
        }
        let Some(name) = name.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        out.insert(
            String::from_utf8_lossy(name).into_owned(),
            String::from_utf8_lossy(oid).into_owned(),
        );
    }
    Ok(out)
}

async fn ref_oid(tree: &WorkTree, name: &str) -> Result<Option<String>, GitError> {
    let out = tree
        .read(&["rev-parse", "--quiet", "--verify", name])
        .await?;
    Ok((out.code == Some(0)).then(|| out.line()))
}

async fn symbolic_target(tree: &WorkTree, name: &str) -> Result<Option<String>, GitError> {
    let out = tree.read(&["symbolic-ref", "--quiet", name]).await?;
    Ok((out.code == Some(0)).then(|| out.line()))
}

async fn is_ancestor(tree: &WorkTree, old: &str, new: &str) -> Result<bool, GitError> {
    let out = tree
        .read(&["merge-base", "--is-ancestor", old, new])
        .await?;
    match out.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(out.failure()),
    }
}

async fn count_range(tree: &WorkTree, from: &str, to: &str) -> Result<u32, GitError> {
    let out = tree
        .read(&["rev-list", "--count", &format!("{from}..{to}")])
        .await?
        .success()?;
    out.line()
        .parse::<u32>()
        .map_err(|_| GitError::Failed("git counted commits badly".to_string()))
}

async fn cas_ref_update(
    tree: &WorkTree,
    name: &str,
    record: &str,
    expected: Option<&str>,
) -> Result<bool, GitError> {
    let input = format!("{record}\0");
    let args: &[&str] = &["update-ref", "--stdin", "-z"];
    match tree.write_input(args, &input).await {
        Ok(_) => Ok(true),
        Err(error) => {
            let current = ref_oid(tree, name).await?;
            let unchanged = match expected {
                None => current.is_none(),
                Some(expected) => current.as_deref() == Some(expected),
            };
            if unchanged { Err(error) } else { Ok(false) }
        }
    }
}

async fn cas_detached_move(tree: &WorkTree, tip: &str, old: &str) -> Result<bool, GitError> {
    let input = format!("update HEAD\0{tip}\0{old}\0");
    let args: &[&str] = &["update-ref", "--stdin", "-z", "--no-deref"];
    match tree.write_input(args, &input).await {
        Ok(_) => Ok(true),
        Err(error) => {
            let current = ref_oid(tree, "HEAD").await?;
            if current.as_deref() == Some(old) {
                Err(error)
            } else {
                Ok(false)
            }
        }
    }
}

async fn cas_symref_swap(
    tree: &WorkTree,
    wanted: &str,
    kind: &str,
    value: &str,
    expected_target: &str,
) -> Result<bool, GitError> {
    let input = format!("option no-deref\0symref-update HEAD\0{wanted}\0{kind}\0{value}\0");
    let args: &[&str] = &["update-ref", "--stdin", "-z"];
    match tree.write_input(args, &input).await {
        Ok(_) => Ok(true),
        Err(error) => {
            let current = symbolic_target(tree, "HEAD").await?;
            if current.as_deref() == Some(expected_target) {
                Err(error)
            } else {
                Ok(false)
            }
        }
    }
}

async fn move_branch(
    tree: &WorkTree,
    branch: &str,
    tip: &str,
    local: Option<&str>,
    deleted: &HashSet<String>,
    seen: &HashSet<String>,
    zero: &str,
) -> Result<BranchOutcome, GitError> {
    let name = format!("{HEADS}{branch}");
    let Some(local_tip) = local else {
        if deleted.contains(branch) || seen.contains(branch) {
            return Ok(BranchOutcome::DeletedLocally);
        }
        return cas_ref_update(tree, &name, &format!("update {name}\0{tip}\0{zero}"), None)
            .await
            .map(|applied| {
                if applied {
                    BranchOutcome::Created
                } else {
                    BranchOutcome::Lost
                }
            });
    };
    if local_tip == tip {
        return Ok(BranchOutcome::Current);
    }
    if is_ancestor(tree, local_tip, tip).await? {
        cas_ref_update(
            tree,
            &name,
            &format!("update {name}\0{tip}\0{local_tip}"),
            Some(local_tip),
        )
        .await
        .map(|applied| {
            if applied {
                BranchOutcome::Moved
            } else {
                BranchOutcome::Lost
            }
        })
    } else if is_ancestor(tree, tip, local_tip).await? {
        Ok(BranchOutcome::Behind)
    } else {
        diverged(tree, tip, local_tip).await
    }
}

async fn diverged(tree: &WorkTree, tip: &str, local_tip: &str) -> Result<BranchOutcome, GitError> {
    let ahead = count_range(tree, tip, local_tip).await?;
    let behind = count_range(tree, local_tip, tip).await?;
    Ok(BranchOutcome::Diverged(ahead, behind))
}

async fn follow_head(
    tree: &WorkTree,
    peer_head: &Head,
    start: &Head,
    head_now: &Head,
) -> Result<HeadOutcome, GitError> {
    match peer_head {
        Head::Unborn(_) => Ok(HeadOutcome::Kept),
        Head::Branch(branch, tip) => match start {
            Head::Branch(name, _) => {
                if matches!(head_now, Head::Branch(name, oid) if name == branch && oid == tip) {
                    return Ok(HeadOutcome::Adopted);
                }
                let target = format!("{HEADS}{name}");
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "ref", &target, &target)
                    .await
                    .map(applied)
            }
            Head::Unborn(name) => {
                let target = format!("{HEADS}{name}");
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "ref", &target, &target)
                    .await
                    .map(applied)
            }
            Head::Detached(oid) => {
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "oid", oid, "")
                    .await
                    .map(applied)
            }
        },
        Head::Detached(tip) => match head_now {
            Head::Detached(old) => {
                if old == tip {
                    return Ok(HeadOutcome::Adopted);
                }
                if is_ancestor(tree, tip, old).await? {
                    return Ok(HeadOutcome::Kept);
                }
                if !is_ancestor(tree, old, tip).await? {
                    return Ok(HeadOutcome::Refused);
                }
                cas_detached_move(tree, tip, old).await.map(applied)
            }
            Head::Branch(_, old) => {
                if old == tip || is_ancestor(tree, old, tip).await? {
                    cas_detached_move(tree, tip, old).await.map(applied)
                } else {
                    Ok(HeadOutcome::Refused)
                }
            }
            Head::Unborn(_) => Ok(HeadOutcome::Kept),
        },
    }
}

fn applied(applied: bool) -> HeadOutcome {
    if applied {
        HeadOutcome::Moved
    } else {
        HeadOutcome::Lost
    }
}

fn place(repo: &str) -> &str {
    if repo.is_empty() { "." } else { repo }
}

pub(super) async fn apply(
    tree: &WorkTree,
    ctx: &FolderCtx,
    store: &Store,
    device: DeviceId,
    local_id: DeviceId,
    remote: &str,
    state: &RepoState,
) -> Result<(), GitError> {
    if !ctx.shared(&device) {
        return Ok(());
    }
    let zero = zero_oid(state.object_format);
    let folder: FolderId = ctx.spec.folder_id;
    let repo = state.repo.as_str();
    let deleted: HashSet<String> = store
        .git_deleted(folder, repo)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut rows = Vec::new();
    let mut diverged_head = false;
    let mut seen: HashSet<String> = store
        .git_seen(folder, repo)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    for _ in 0..PASSES {
        let entered;
        let ours = {
            let loaded = store.git_stamp(folder, repo).await.ok().flatten().map_or(
                (0, DeviceId::from_bytes([0; 32])),
                |(counter, device, ..)| {
                    (
                        counter.max(0) as u64,
                        DeviceId::from_bytes(device.as_slice().try_into().unwrap_or([0; 32])),
                    )
                },
            );
            entered = loaded;
            loaded
        };
        let local = read_local(tree, remote).await?;
        #[cfg(test)]
        holds::at(place(repo)).await;
        rows.clear();
        let mut lost = false;
        let mut moved_head = false;
        let mut touched_checkout = false;
        let mut at_tip = false;
        let peer_branch = head_branch(state);
        for (branch, tip) in &local.tips {
            let checked_out = head_targets(&local.head, branch);
            let outcome = move_branch(
                tree,
                branch,
                tip,
                local.branches.get(branch).map(String::as_str),
                &deleted,
                &seen,
                &zero,
            )
            .await?;
            match outcome {
                BranchOutcome::Created | BranchOutcome::Moved => {
                    touched_checkout |= checked_out;
                    at_tip |= peer_branch == Some(branch.as_str());
                }
                BranchOutcome::Current => {
                    at_tip |= peer_branch == Some(branch.as_str());
                }
                BranchOutcome::DeletedLocally => {
                    if let Err(error) = store.record_git_deleted(folder, repo, branch).await {
                        tracing::warn!("could not record the deleted branch: {error}");
                    }
                }
                BranchOutcome::Behind => {}
                BranchOutcome::Lost => lost = true,
                BranchOutcome::Diverged(ahead, behind) => {
                    rows.push(BranchDivergence {
                        branch: branch.clone(),
                        ahead,
                        behind,
                    });
                }
            }
        }
        let head_now = read_head(tree).await?;
        let head_ready = match &state.head {
            Head::Branch(branch, _) => local.tips.contains_key(branch) && at_tip,
            Head::Detached(tip) => ref_oid(tree, &format!("{tip}^{{commit}}")).await?.is_some(),
            Head::Unborn(_) => true,
        };
        let mut adopted: Option<(u64, DeviceId)> = None;
        let skip = !head_ready || state.head_stamp <= ours || state.head_stamp.1 == local_id;
        if skip {
            diverged_head = diverged_head && !head_ready;
        } else {
            match follow_head(tree, &state.head, &local.head, &head_now).await? {
                HeadOutcome::Moved => {
                    moved_head = true;
                    adopted = Some(state.head_stamp);
                    diverged_head = false;
                }
                HeadOutcome::Adopted => {
                    adopted = Some(state.head_stamp);
                    diverged_head = false;
                }
                HeadOutcome::Kept => {}
                HeadOutcome::Refused => diverged_head = true,
                HeadOutcome::Lost => lost = true,
            }
        }
        if let Some((counter, stamp_device)) = adopted {
            let (kind, name, oid) = head_fields(&state.head);
            if let Err(error) = store
                .set_git_stamp(
                    folder,
                    repo,
                    counter as i64,
                    stamp_device.as_bytes(),
                    (kind.into(), name.into(), oid.into()),
                )
                .await
            {
                tracing::warn!("could not store the adopted head stamp: {error}");
            }
        }
        if moved_head || touched_checkout || adopted.is_some_and(|stamp| stamp != entered) {
            tree.write(&["reset", "--mixed", "--quiet", "HEAD"]).await?;
        }
        if !lost {
            seen.extend(local.branches.keys().cloned());
            if let Err(error) = store
                .remember_git_seen(folder, repo, &seen.iter().cloned().collect::<Vec<_>>())
                .await
            {
                tracing::warn!("could not remember the seen branches: {error}");
            }
            break;
        }
    }
    ctx.set_git_divergences(repo, device, rows);
    let note =
        diverged_head.then(|| format!("head diverged in {}: {}", place(repo), device.short()));
    set_head_note(ctx, repo, device, note.as_deref());
    Ok(())
}

fn set_head_note(ctx: &FolderCtx, repo: &str, device: DeviceId, note: Option<&str>) {
    let key = format!("{repo}\u{1}{}", device_id_text(device));
    let text = note.map(|text| text.to_string());
    ctx.set_git_note(GitNote::Head, &key, text);
}

#[cfg(test)]
pub(crate) mod holds {
    use crate::util::sync::MutexExt as _;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    use tokio::sync::Semaphore;

    static GATES: OnceLock<Mutex<HashMap<String, Arc<Semaphore>>>> = OnceLock::new();
    static HELD: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

    fn gates() -> &'static Mutex<HashMap<String, Arc<Semaphore>>> {
        GATES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn held() -> &'static Mutex<HashMap<String, usize>> {
        HELD.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(crate) fn open(name: &str) -> Arc<Semaphore> {
        let gate = gates()
            .locked()
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(0)))
            .clone();
        while let Ok(permit) = gate.try_acquire() {
            std::mem::forget(permit);
        }
        gate
    }

    pub(crate) fn release(gate: &Arc<Semaphore>) {
        gate.add_permits(1024);
    }

    pub(crate) fn is_held(name: &str) -> bool {
        held().locked().get(name).copied().unwrap_or(0) > 0
    }

    pub(crate) async fn at(name: &str) {
        let gate = gates().locked().get(name).cloned();
        if let Some(gate) = gate {
            *held().locked().entry(name.to_string()).or_insert(0) += 1;
            let _ = gate.acquire().await;
            if let Some(count) = held().locked().get_mut(name) {
                *count = count.saturating_sub(1);
            }
        }
    }
}
