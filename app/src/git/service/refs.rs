use super::command::{GitError, WorkTree};
use crate::folder::{BranchDivergence, FolderCtx};
use crate::model::DeviceId;
use crate::net::messages::{Head, ObjectFormat, RepoState};
use std::collections::BTreeMap;

const HEADS: &str = "refs/heads/";
const PASSES: usize = 3;
#[cfg(test)]
const READ_HOLD: &str = "refs-read";

#[derive(Debug, Clone, PartialEq)]
struct LocalState {
    tips: BTreeMap<String, String>,
    branches: BTreeMap<String, String>,
    head_target: Option<String>,
    head_oid: Option<String>,
}

enum BranchOutcome {
    Created,
    Moved,
    Current,
    Behind,
    Lost,
    Diverged(u32, u32),
}

enum HeadOutcome {
    Moved,
    Current,
    Lost,
    Nothing,
}

fn zero_oid(format: ObjectFormat) -> String {
    "0".repeat(match format {
        ObjectFormat::Sha1 => 40,
        ObjectFormat::Sha256 => 64,
    })
}

fn head_branch(state: &RepoState) -> Option<&str> {
    match &state.head {
        Head::Branch(name, _) => Some(name),
        _ => None,
    }
}

fn detached_label(oid: &str) -> String {
    format!("(detached {})", &oid[..8])
}

async fn read_local(tree: &WorkTree, remote: &str) -> Result<LocalState, GitError> {
    let tips = list_refs(tree, &format!("refs/remotes/{remote}/")).await?;
    let branches = list_refs(tree, HEADS).await?;
    let symbolic = tree.read(&["symbolic-ref", "--quiet", "HEAD"]).await?;
    let head_target = match symbolic.code {
        Some(0) => Some(symbolic.line()),
        Some(1) => None,
        _ => return Err(symbolic.failure()),
    };
    let commit = tree
        .read(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"])
        .await?;
    let head_oid = (commit.code == Some(0)).then(|| commit.line());
    Ok(LocalState {
        tips,
        branches,
        head_target,
        head_oid,
    })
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

async fn verified(tree: &WorkTree, oid: &str) -> Result<Option<String>, GitError> {
    ref_oid(tree, &format!("{oid}^{{commit}}")).await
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

async fn cas_update(
    tree: &WorkTree,
    name: &str,
    args: &[&str],
    old: Option<&str>,
) -> Result<bool, GitError> {
    match tree.write(args).await {
        Ok(_) => Ok(true),
        Err(error) => {
            let current = ref_oid(tree, name).await?;
            let unchanged = match old {
                None => current.is_none(),
                Some(old) => current.as_deref() == Some(old),
            };
            if unchanged { Err(error) } else { Ok(false) }
        }
    }
}

async fn move_branch(
    tree: &WorkTree,
    branch: &str,
    tip: &str,
    local: Option<&String>,
    zero: &str,
) -> Result<BranchOutcome, GitError> {
    let name = format!("{HEADS}{branch}");
    let Some(old) = local else {
        return cas_update(tree, &name, &["update-ref", &name, tip, zero], None)
            .await
            .map(|applied| {
                if applied {
                    BranchOutcome::Created
                } else {
                    BranchOutcome::Lost
                }
            });
    };
    if old == tip {
        return Ok(BranchOutcome::Current);
    }
    if is_ancestor(tree, old, tip).await? {
        return cas_update(
            tree,
            &name,
            &["update-ref", &name, tip, old],
            Some(old.as_str()),
        )
        .await
        .map(|applied| {
            if applied {
                BranchOutcome::Moved
            } else {
                BranchOutcome::Lost
            }
        });
    }
    if is_ancestor(tree, tip, old).await? {
        return Ok(BranchOutcome::Behind);
    }
    let ahead = count_range(tree, tip, old).await?;
    let behind = count_range(tree, old, tip).await?;
    Ok(BranchOutcome::Diverged(ahead, behind))
}

async fn follow_head(
    tree: &WorkTree,
    state: &RepoState,
    local: &LocalState,
    at_tip: bool,
    rows: &mut Vec<BranchDivergence>,
) -> Result<HeadOutcome, GitError> {
    match &state.head {
        Head::Unborn(_) => Ok(HeadOutcome::Nothing),
        Head::Branch(branch, _) => {
            let Some(target) = &local.head_target else {
                return Ok(HeadOutcome::Nothing);
            };
            let wanted = format!("{HEADS}{branch}");
            if target == &wanted || !at_tip {
                return Ok(HeadOutcome::Current);
            }
            let input = format!("option no-deref\nsymref-update HEAD {wanted} ref {target}\n");
            match tree.write_input(&["update-ref", "--stdin"], &input).await {
                Ok(_) => Ok(HeadOutcome::Moved),
                Err(error) => {
                    let current = tree.read(&["symbolic-ref", "--quiet", "HEAD"]).await?;
                    let now = (current.code == Some(0)).then(|| current.line());
                    if now.as_deref() == Some(target.as_str()) {
                        Err(error)
                    } else {
                        Ok(HeadOutcome::Lost)
                    }
                }
            }
        }
        Head::Detached(tip) => {
            let Some(old) = &local.head_oid else {
                return Ok(HeadOutcome::Nothing);
            };
            if local.head_target.is_none() && old == tip {
                return Ok(HeadOutcome::Current);
            }
            if is_ancestor(tree, old, tip).await? {
                return cas_update(
                    tree,
                    "HEAD",
                    &["update-ref", "--no-deref", "HEAD", tip, old],
                    Some(old.as_str()),
                )
                .await
                .map(|applied| {
                    if applied {
                        HeadOutcome::Moved
                    } else {
                        HeadOutcome::Lost
                    }
                });
            }
            if is_ancestor(tree, tip, old).await? {
                return Ok(HeadOutcome::Current);
            }
            if local.head_target.is_none() {
                rows.push(BranchDivergence {
                    branch: detached_label(tip),
                    ahead: count_range(tree, tip, old).await?,
                    behind: count_range(tree, old, tip).await?,
                });
            }
            Ok(HeadOutcome::Nothing)
        }
    }
}

pub(super) async fn apply(
    tree: &WorkTree,
    ctx: &FolderCtx,
    device: DeviceId,
    remote: &str,
    state: &RepoState,
) -> Result<(), GitError> {
    let zero = zero_oid(state.object_format);
    let mut head_locked = false;
    let mut rows = Vec::new();
    for _ in 0..PASSES {
        let local = read_local(tree, remote).await?;
        #[cfg(test)]
        holds::at(READ_HOLD).await;
        rows.clear();
        let mut lost = false;
        let mut moved_head = false;
        let mut touched_checkout = false;
        let mut work = local.tips.clone();
        if let Head::Branch(name, announced) = &state.head
            && !work.contains_key(name)
            && let Some(oid) = verified(tree, announced).await?
        {
            work.insert(name.clone(), oid);
        }
        let mut at_tip = false;
        for (branch, tip) in &work {
            let target = format!("{HEADS}{branch}");
            let checked_out = local.head_target.as_deref() == Some(target.as_str());
            let head_branch = head_branch(state) == Some(branch.as_str());
            match move_branch(tree, branch, tip, local.branches.get(branch), &zero).await? {
                BranchOutcome::Created | BranchOutcome::Moved => {
                    touched_checkout |= checked_out;
                    at_tip |= head_branch;
                }
                BranchOutcome::Current => at_tip |= head_branch,
                BranchOutcome::Behind => {}
                BranchOutcome::Lost => lost = true,
                BranchOutcome::Diverged(ahead, behind) => rows.push(BranchDivergence {
                    branch: branch.clone(),
                    ahead,
                    behind,
                }),
            }
        }
        if !head_locked {
            match follow_head(tree, state, &local, at_tip, &mut rows).await? {
                HeadOutcome::Moved => moved_head = true,
                HeadOutcome::Lost => head_locked = true,
                HeadOutcome::Current | HeadOutcome::Nothing => {}
            }
        }
        if moved_head || touched_checkout {
            tree.write(&["reset", "--mixed", "--quiet", "HEAD"]).await?;
        }
        if !lost {
            break;
        }
    }
    ctx.set_git_divergences(&state.repo, device, rows);
    Ok(())
}

#[cfg(test)]
pub(crate) mod holds {
    use crate::util::sync::MutexExt;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use tokio::sync::Semaphore;

    pub(crate) static HELD: AtomicBool = AtomicBool::new(false);
    static GATES: OnceLock<Mutex<HashMap<&'static str, Arc<Semaphore>>>> = OnceLock::new();

    fn gates() -> &'static Mutex<HashMap<&'static str, Arc<Semaphore>>> {
        GATES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(crate) fn open(name: &'static str) -> Arc<Semaphore> {
        let gate = gates()
            .locked()
            .entry(name)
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

    pub(super) async fn at(name: &'static str) {
        let gate = gates().locked().get(name).cloned();
        if let Some(gate) = gate {
            HELD.store(true, Ordering::Release);
            let _ = gate.acquire().await;
            HELD.store(false, Ordering::Release);
        }
    }
}
