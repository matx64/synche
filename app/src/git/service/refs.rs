use super::GitService;
use super::command::{GitError, WorkTree};
use super::state::RawWorktree;
use crate::folder::ignore::{ChainCache, IgnoreRules};
use crate::folder::{BranchDivergence, FolderCtx, GitNote};
use crate::model::DeviceId;
use crate::net::messages::{Head, ObjectFormat, RepoState};
use crate::util::paths::{RelativePath, device_id_text, real_path};
use crate::util::sync::MutexExt as _;
use std::collections::{BTreeMap, BTreeSet, HashSet};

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

pub(super) fn head_position(head: &Head) -> (&'static str, &str) {
    match head {
        Head::Branch(name, _) => ("branch", name),
        Head::Detached(oid) => ("detached", oid),
        Head::Unborn(name) => ("unborn", name),
    }
}

fn head_commit(head: &Head) -> Option<&str> {
    match head {
        Head::Branch(_, oid) | Head::Detached(oid) => Some(oid),
        Head::Unborn(_) => None,
    }
}

pub(crate) async fn announced_branches(
    tree: &WorkTree,
    remotes: &[String],
) -> Result<BTreeSet<String>, GitError> {
    let tracked = list_refs(tree, "refs/remotes/").await?;
    Ok(tracked
        .into_keys()
        .filter_map(|key| {
            let (remote, branch) = key.split_once('/')?;
            remotes
                .iter()
                .any(|name| name == remote)
                .then(|| branch.to_string())
        })
        .collect())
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

pub(super) async fn list_refs(
    tree: &WorkTree,
    prefix: &str,
) -> Result<BTreeMap<String, String>, GitError> {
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
) -> Result<bool, GitError> {
    let input = format!("option no-deref\0symref-update HEAD\0{wanted}\0{kind}\0{value}\0");
    let args: &[&str] = &["update-ref", "--stdin", "-z"];
    match tree.write_input(args, &input).await {
        Ok(_) => Ok(true),
        Err(error) => {
            let current = read_head(tree).await?;
            let untouched = match (kind, &current) {
                ("ref", Head::Branch(name, _) | Head::Unborn(name)) => {
                    format!("{HEADS}{name}") == value
                }
                ("oid", Head::Detached(oid)) => oid == value,
                _ => false,
            };
            if untouched { Err(error) } else { Ok(false) }
        }
    }
}

async fn move_branch(
    tree: &WorkTree,
    branch: &str,
    tip: &str,
    local: Option<&str>,
    deleted: &HashSet<String>,
    fresh: bool,
    zero: &str,
) -> Result<BranchOutcome, GitError> {
    let name = format!("{HEADS}{branch}");
    let Some(local_tip) = local else {
        if !fresh && deleted.contains(branch) {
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

async fn tip_reachable(tree: &WorkTree, oid: &str) -> Result<bool, GitError> {
    let out = tree
        .read(&[
            "for-each-ref",
            "--count=1",
            "--contains",
            oid,
            "--format=%(refname)",
            HEADS,
        ])
        .await?
        .success()?;
    Ok(!out.stdout.is_empty())
}

async fn reachable(tree: &WorkTree, oid: &str, tip: &str) -> Result<bool, GitError> {
    if is_ancestor(tree, oid, tip).await? {
        return Ok(true);
    }
    tip_reachable(tree, oid).await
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
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "ref", &target)
                    .await
                    .map(applied)
            }
            Head::Unborn(name) => {
                let target = format!("{HEADS}{name}");
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "ref", &target)
                    .await
                    .map(applied)
            }
            Head::Detached(oid) => {
                if !reachable(tree, oid, tip).await? {
                    return Ok(HeadOutcome::Refused);
                }
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "oid", oid)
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
                if !tip_reachable(tree, tip).await? {
                    return Ok(HeadOutcome::Refused);
                }
                cas_detached_move(tree, tip, old).await.map(applied)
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

async fn refresh_worktrees(
    ctx: &FolderCtx,
    service: &GitService,
    key: &super::RepoKey,
    worktrees: &[RawWorktree],
    moved: &BTreeSet<String>,
    elsewhere: &BTreeMap<String, String>,
) {
    let mut due = service
        .stale_worktrees
        .locked()
        .get(key)
        .cloned()
        .unwrap_or_default();
    if moved.is_empty() && due.is_empty() {
        return;
    }
    let root = real_path(&ctx.root).unwrap_or_else(|_| ctx.root.clone());
    let mut listed = BTreeSet::new();
    for raw in worktrees {
        if raw.bare || raw.prunable || raw.abs == root.join(&key.1) {
            continue;
        }
        let Some(rel) = raw
            .abs
            .strip_prefix(&root)
            .ok()
            .and_then(|rest| rest.to_str())
            .and_then(|rest| RelativePath::try_new(rest).ok())
        else {
            continue;
        };
        listed.insert(rel.clone());
        let branch = match &raw.head {
            Some(Head::Branch(branch, _)) => Some(branch),
            _ => None,
        };
        if branch.is_some_and(|branch| elsewhere.contains_key(branch)) {
            due.remove(&rel);
            continue;
        }
        if !branch.is_some_and(|branch| moved.contains(branch)) && !due.contains(&rel) {
            continue;
        }
        let worktree = WorkTree::with_retries(
            ctx.abs(&rel),
            service.env.clone(),
            service.lock_retries.clone(),
        );
        match worktree
            .write(&["reset", "--mixed", "--quiet", "HEAD", "--"])
            .await
        {
            Ok(_) => {
                due.remove(&rel);
            }
            Err(error) => {
                tracing::warn!("could not refresh the worktree index: {error}");
                due.insert(rel);
            }
        }
    }
    due.retain(|rel| listed.contains(rel));
    let mut all = service.stale_worktrees.locked();
    if due.is_empty() {
        all.remove(key);
    } else {
        all.insert(key.clone(), due);
    }
}

fn checked_out_elsewhere(
    ctx: &FolderCtx,
    repo: &str,
    worktrees: &[RawWorktree],
) -> BTreeMap<String, String> {
    let root = real_path(&ctx.root).unwrap_or_else(|_| ctx.root.clone());
    let rules = IgnoreRules::new(ctx.spec.ignore_patterns.clone());
    let mut cache = ChainCache::new();
    let mut out = BTreeMap::new();
    for raw in worktrees {
        if raw.bare || raw.prunable || raw.abs == root.join(repo) {
            continue;
        }
        let Some(name) = (match &raw.head {
            Some(Head::Branch(name, _) | Head::Unborn(name)) => Some(name),
            _ => None,
        }) else {
            continue;
        };
        let Some(rel) = raw
            .abs
            .strip_prefix(&root)
            .ok()
            .and_then(|rest| rest.to_str())
            .and_then(|rest| RelativePath::try_new(rest).ok())
        else {
            out.insert(name.clone(), raw.abs.to_string_lossy().into_owned());
            continue;
        };
        if ctx.is_local_worktree(&rel)
            || rules.decide(&ctx.root, &rel, true, &mut cache).is_ignored()
        {
            out.insert(name.clone(), rel.as_str().to_string());
        }
    }
    out
}

fn set_checkout_notes(
    service: &GitService,
    ctx: &FolderCtx,
    key: &super::RepoKey,
    current: &BTreeMap<String, String>,
    local: &LocalState,
) {
    let mut held = BTreeMap::new();
    for (branch, path) in current {
        let held_back = local.tips.get(branch).is_some_and(|tip| {
            local.branches.get(branch).map(String::as_str) != Some(tip.as_str())
        });
        if held_back {
            held.insert(branch.clone(), path.clone());
        }
    }
    let previous = service.checkouts.locked().remove(key).unwrap_or_default();
    for (branch, path) in &held {
        ctx.set_git_note(
            GitNote::Checkout,
            &format!("{}\u{1}{branch}", key.1),
            Some(format!(
                "branch {branch} checked out in an unsynced worktree: {path}"
            )),
        );
    }
    for branch in previous.keys() {
        if !held.contains_key(branch) {
            ctx.set_git_note(GitNote::Checkout, &format!("{}\u{1}{branch}", key.1), None);
        }
    }
    if !held.is_empty() {
        service.checkouts.locked().insert(key.clone(), held);
    }
}

fn place(repo: &str) -> &str {
    if repo.is_empty() { "." } else { repo }
}

pub(super) async fn apply(
    tree: &WorkTree,
    ctx: &FolderCtx,
    service: &GitService,
    device: DeviceId,
    remote: &str,
    state: &RepoState,
) -> Result<(), GitError> {
    if !ctx.shared(&device) {
        return Ok(());
    }
    let zero = zero_oid(state.object_format);
    let folder = ctx.spec.folder_id;
    let repo = state.repo.as_str();
    let key = (folder, repo.to_string());
    let stored: HashSet<String> = service
        .store
        .git_deleted(folder, repo)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut rows = Vec::new();
    let mut diverged_head = false;
    let mut elsewhere = BTreeMap::new();
    let mut snapshot: Option<LocalState> = None;
    for _ in 0..PASSES {
        let local = read_local(tree, remote).await?;
        let fresh = matches!(local.head, Head::Unborn(_)) && local.branches.is_empty();
        let ours = service.observe_head(&key, &local.head, fresh).await;
        let mut recorded = stored.clone();
        let disk: BTreeSet<String> = local.branches.keys().cloned().collect();
        for branch in service.remembered_branches(&key).difference(&disk) {
            if stored.contains(branch) {
                continue;
            }
            if let Err(error) = service.store.record_git_deleted(folder, repo, branch).await {
                tracing::warn!("could not record a deleted branch: {error}");
            }
            recorded.insert(branch.clone());
        }
        #[cfg(all(test, unix))]
        holds::at(place(repo)).await;
        let worktrees = super::state::worktree_list(tree).await?;
        elsewhere = checked_out_elsewhere(ctx, repo, &worktrees);
        rows.clear();
        let mut lost = false;
        let mut moved_head = false;
        let mut at_tip = false;
        let mut checked_out_moved = false;
        let mut moved = BTreeSet::new();
        let mut latest = local.branches.clone();
        let peer_branch = head_branch(state);
        for (branch, tip) in &local.tips {
            if elsewhere.contains_key(branch) {
                continue;
            }
            let outcome = move_branch(
                tree,
                branch,
                tip,
                local.branches.get(branch).map(String::as_str),
                &recorded,
                fresh,
                &zero,
            )
            .await?;
            match outcome {
                BranchOutcome::Created | BranchOutcome::Moved => {
                    at_tip |= peer_branch == Some(branch.as_str());
                    checked_out_moved |= matches!(
                        &local.head,
                        Head::Branch(name, _) | Head::Unborn(name) if name == branch
                    );
                    moved.insert(branch.clone());
                    latest.insert(branch.clone(), tip.clone());
                }
                BranchOutcome::Current | BranchOutcome::Behind => {
                    at_tip |= peer_branch == Some(branch.as_str());
                }
                BranchOutcome::DeletedLocally => {}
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
        let mut adopted = false;
        if let Some((ours, _)) = ours {
            if head_ready && state.head_stamp > ours {
                match follow_head(tree, &state.head, &local.head, &head_now).await? {
                    HeadOutcome::Moved => {
                        moved_head = true;
                        adopted = true;
                        diverged_head = false;
                    }
                    HeadOutcome::Adopted => {
                        adopted = true;
                        diverged_head = false;
                    }
                    HeadOutcome::Kept => {}
                    HeadOutcome::Refused => diverged_head = true,
                    HeadOutcome::Lost => lost = true,
                }
            } else {
                diverged_head &= !head_ready;
            }
        }
        if adopted {
            service.force(&(folder, repo.to_string()));
            let (kind, name) = head_position(&state.head);
            if let Err(error) = service
                .store
                .set_git_stamp(
                    folder,
                    repo,
                    state.head_stamp.0 as i64,
                    state.head_stamp.1.as_bytes(),
                    kind,
                    name,
                )
                .await
            {
                tracing::warn!("could not store the adopted head stamp: {error}");
            }
        }
        let entry = head_commit(&local.head);
        if moved_head || adopted || checked_out_moved {
            let head_after = read_head(tree).await?;
            if head_commit(&head_after) != entry {
                tree.write(&["reset", "--mixed", "--quiet", "HEAD", "--"])
                    .await?;
            }
        }
        refresh_worktrees(ctx, service, &key, &worktrees, &moved, &elsewhere).await;
        snapshot = Some(local);
        if !lost {
            break;
        }
    }
    let Some(local) = snapshot else {
        return Ok(());
    };
    set_checkout_notes(service, ctx, &key, &elsewhere, &local);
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

#[cfg(all(test, unix))]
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
