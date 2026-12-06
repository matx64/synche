use super::command::{GitError, WorkTree};
use crate::folder::{BranchDivergence, FolderCtx, GitNote};
use crate::model::{DeviceId, FolderId};
use crate::net::messages::{Head, ObjectFormat, RepoState};
use crate::store::Store;
use crate::util::paths::device_id_text;
#[cfg(test)]
use crate::util::sync::MutexExt;
use std::collections::{BTreeMap, HashMap};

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
    Adopted,
    Behind,
    Kept,
    Lost,
    Diverged(u32, u32),
}

enum HeadOutcome {
    Moved,
    AgreedAtPeer,
    AgreedAtLocal,
    Left,
    Lost,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HeadDecision {
    Move,
    AdoptLocal,
    Agreed,
    Diverged,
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

async fn read_head(tree: &WorkTree) -> Result<Head, GitError> {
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
    base: Option<&str>,
    zero: &str,
    unborn: bool,
) -> Result<BranchOutcome, GitError> {
    let name = format!("{HEADS}{branch}");
    let Some(local_tip) = local else {
        if base.is_some() && !unborn {
            return Ok(BranchOutcome::Kept);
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
    match base {
        Some(base) if local_tip != base && base == tip => Ok(BranchOutcome::Adopted),
        _ => {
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
    }
}

async fn diverged(tree: &WorkTree, tip: &str, local_tip: &str) -> Result<BranchOutcome, GitError> {
    let ahead = count_range(tree, tip, local_tip).await?;
    let behind = count_range(tree, local_tip, tip).await?;
    Ok(BranchOutcome::Diverged(ahead, behind))
}

pub(super) fn heads_agree(a: &Head, b: &Head) -> bool {
    match (a, b) {
        (Head::Branch(x, _), Head::Branch(y, _)) => x == y,
        _ => a == b,
    }
}

pub(super) fn decide_head(base: Option<&Head>, start: &Head, peer: &Head) -> HeadDecision {
    match base {
        None => {
            if heads_agree(start, peer) {
                HeadDecision::Agreed
            } else if matches!(start, Head::Unborn(_))
                || matches!(
                    (start, peer),
                    (Head::Branch(local, _), Head::Branch(remote, _)) if local == remote
                )
            {
                HeadDecision::Move
            } else {
                HeadDecision::Diverged
            }
        }
        Some(base) => {
            if heads_agree(start, base) {
                if heads_agree(peer, base) {
                    HeadDecision::Agreed
                } else {
                    HeadDecision::Move
                }
            } else if heads_agree(peer, base) || heads_agree(peer, start) {
                HeadDecision::AdoptLocal
            } else if matches!(start, Head::Unborn(_))
                || matches!(
                    (base, start, peer),
                    (
                        Head::Branch(base_branch, _),
                        Head::Branch(start_branch, start_tip),
                        Head::Detached(peer_tip)
                    ) if start_branch == base_branch && start_tip == peer_tip
                )
            {
                HeadDecision::Move
            } else {
                HeadDecision::Diverged
            }
        }
    }
}

async fn follow_head(
    tree: &WorkTree,
    peer_head: &Head,
    start: &Head,
    head_now: &Head,
    base: Option<&Head>,
) -> Result<(HeadOutcome, bool), GitError> {
    let moved = |applied| {
        if applied {
            (HeadOutcome::Moved, false)
        } else {
            (HeadOutcome::Lost, false)
        }
    };
    match decide_head(base, start, peer_head) {
        HeadDecision::Agreed => return Ok((HeadOutcome::AgreedAtPeer, false)),
        HeadDecision::AdoptLocal => return Ok((HeadOutcome::AgreedAtLocal, false)),
        HeadDecision::Diverged => return Ok((HeadOutcome::Left, true)),
        HeadDecision::Move => {}
    }
    match peer_head {
        Head::Unborn(_) => Ok((HeadOutcome::Left, false)),
        Head::Branch(branch, tip) => match start {
            Head::Branch(name, _) => {
                if matches!(head_now, Head::Branch(name, oid) if name == branch && oid == tip) {
                    return Ok((HeadOutcome::AgreedAtPeer, false));
                }
                let target = format!("{HEADS}{name}");
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "ref", &target, &target)
                    .await
                    .map(moved)
            }
            Head::Unborn(name) => {
                let target = format!("{HEADS}{name}");
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "ref", &target, &target)
                    .await
                    .map(moved)
            }
            Head::Detached(oid) => {
                cas_symref_swap(tree, &format!("{HEADS}{branch}"), "oid", oid, "")
                    .await
                    .map(moved)
            }
        },
        Head::Detached(tip) => match head_now {
            Head::Detached(old) => {
                if old == tip {
                    return Ok((HeadOutcome::AgreedAtPeer, false));
                }
                if is_ancestor(tree, tip, old).await? {
                    return Ok((HeadOutcome::AgreedAtLocal, false));
                }
                if !is_ancestor(tree, old, tip).await? {
                    return Ok((HeadOutcome::Left, true));
                }
                cas_detached_move(tree, tip, old).await.map(moved)
            }
            Head::Branch(_, old) => {
                if old == tip || is_ancestor(tree, old, tip).await? {
                    cas_detached_move(tree, tip, old).await.map(moved)
                } else {
                    Ok((HeadOutcome::Left, true))
                }
            }
            Head::Unborn(_) => Ok((HeadOutcome::Left, false)),
        },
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
    remote: &str,
    state: &RepoState,
    offered: &[(u64, Head)],
) -> Result<Option<u64>, GitError> {
    if !ctx.shared(&device) {
        return Ok(None);
    }
    let mut settled = None;
    #[cfg(test)]
    if remote == "beta" && holds::DELAY.locked().as_deref() == Some(state.repo.as_str()) {
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    }
    let zero = zero_oid(state.object_format);
    let folder: FolderId = ctx.spec.folder_id;
    let repo = state.repo.as_str();
    let mut base_head = load_head(store, device, folder, repo).await;
    let loaded_branches = store.agreed_branches(device, folder, repo).await;
    let mut base_branches: HashMap<String, String> =
        loaded_branches.unwrap_or_default().into_iter().collect();
    let mut rows = Vec::new();
    let mut diverged_head = false;
    let mut last = None;
    for _ in 0..PASSES {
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
            let base = base_branches.get(branch).map(String::as_str);
            let outcome = move_branch(
                tree,
                branch,
                tip,
                local.branches.get(branch).map(String::as_str),
                base,
                &zero,
                matches!(&local.head, Head::Unborn(_)),
            )
            .await?;
            match outcome {
                BranchOutcome::Created | BranchOutcome::Moved => {
                    base_branches.insert(branch.clone(), tip.clone());
                    touched_checkout |= checked_out;
                    at_tip |= peer_branch == Some(branch.as_str());
                }
                BranchOutcome::Current => {
                    base_branches.insert(branch.clone(), tip.clone());
                    at_tip |= peer_branch == Some(branch.as_str());
                }
                BranchOutcome::Adopted => {}
                BranchOutcome::Lost => lost = true,
                BranchOutcome::Diverged(ahead, behind) => {
                    rows.push(BranchDivergence {
                        branch: branch.clone(),
                        ahead,
                        behind,
                    });
                }
                BranchOutcome::Behind | BranchOutcome::Kept => {}
            }
        }
        for (branch, local_tip) in &local.branches {
            if local.tips.contains_key(branch) {
                continue;
            }
            let checked_out = matches!(&local.head, Head::Branch(name, _) if name == branch);
            let base = base_branches.get(branch).map(String::as_str);
            if checked_out || base != Some(local_tip.as_str()) {
                continue;
            }
            let name = format!("{HEADS}{branch}");
            match cas_ref_update(
                tree,
                &name,
                &format!("delete {name}\0{local_tip}"),
                Some(local_tip),
            )
            .await
            {
                Ok(true) => {
                    base_branches.remove(branch);
                }
                Ok(false) => lost = true,
                Err(error) => return Err(error),
            }
        }
        let head_now = read_head(tree).await?;
        let head_ready = match &state.head {
            Head::Branch(branch, _) => local.tips.contains_key(branch) && at_tip,
            Head::Detached(tip) => ref_oid(tree, &format!("{tip}^{{commit}}")).await?.is_some(),
            Head::Unborn(_) => true,
        };
        let echo = (decide_head(base_head.as_ref(), &local.head, &state.head)
            == HeadDecision::Move)
            .then(|| {
                offered
                    .iter()
                    .rev()
                    .find(|(_, head)| heads_agree(head, &state.head))
                    .map(|(seq, _)| *seq)
            })
            .flatten();
        let (outcome, diverged) = if let Some(seq) = echo {
            settled = Some(seq);
            (HeadOutcome::AgreedAtLocal, false)
        } else if head_ready {
            follow_head(
                tree,
                &state.head,
                &local.head,
                &head_now,
                base_head.as_ref(),
            )
            .await?
        } else {
            (HeadOutcome::Left, diverged_head)
        };
        if echo.is_none() {
            if matches!(outcome, HeadOutcome::Moved | HeadOutcome::AgreedAtPeer) {
                settled = offered.iter().map(|(seq, _)| *seq).max();
            } else if matches!(outcome, HeadOutcome::AgreedAtLocal)
                && heads_agree(&state.head, &local.head)
            {
                settled = offered
                    .iter()
                    .rev()
                    .find(|(_, head)| heads_agree(head, &state.head))
                    .map(|(seq, _)| *seq);
            }
        }
        match outcome {
            HeadOutcome::Moved => {
                moved_head = true;
                base_head = Some(state.head.clone());
            }
            HeadOutcome::AgreedAtPeer => base_head = Some(state.head.clone()),
            HeadOutcome::AgreedAtLocal => base_head = Some(state.head.clone()),
            HeadOutcome::Left => {}
            HeadOutcome::Lost => lost = true,
        }
        diverged_head = diverged;
        if moved_head || touched_checkout {
            tree.write(&["reset", "--mixed", "--quiet", "HEAD"]).await?;
        }
        last = Some(local);
        if !lost {
            break;
        }
    }
    ctx.set_git_divergences(repo, device, rows);
    let note =
        diverged_head.then(|| format!("head diverged in {}: {}", place(repo), device.short()));
    set_head_note(ctx, repo, device, note.as_deref());
    if let Some(head) = base_head.as_ref() {
        let (kind, name, oid) = head_fields(head);
        if let Err(error) = store
            .set_agreed_head(device, folder, repo, kind, name, oid)
            .await
        {
            tracing::warn!("could not store the agreed head: {error}");
        }
    }
    let known: Vec<(String, String)> = match &last {
        Some(local) => base_branches
            .into_iter()
            .filter(|(branch, _)| {
                local.tips.contains_key(branch) || local.branches.contains_key(branch)
            })
            .collect(),
        None => Vec::new(),
    };
    if let Err(error) = store
        .set_agreed_branches(device, folder, repo, &known)
        .await
    {
        tracing::warn!("could not store the agreed branches: {error}");
    }
    Ok(settled)
}

async fn load_head(store: &Store, device: DeviceId, folder: FolderId, repo: &str) -> Option<Head> {
    let (kind, name, oid) = store.agreed_head(device, folder, repo).await.ok()??;
    head_from_fields(&kind, &name, &oid)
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

    pub(crate) static DELAY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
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
