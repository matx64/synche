use super::harness::{Expect, FOLDER, Sim};
use crate::folder::{ApiCommand, FolderMsg, FolderStateKind};
use crate::model::{MAX_AXES, Version};
use crate::net::messages::Close;
use crate::net::sim::Sabotage;
use crate::store::{FileWrite, StoreLimits};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::pin::Pin;

type Script = for<'a> fn(&'a mut Sim) -> Pin<Box<dyn Future<Output = Expect> + 'a>>;

macro_rules! rows {
    ($($row:ident),+ $(,)?) => {
        &[$((stringify!($row), (|sim| Box::pin($row(sim))) as Script)),+]
    };
}

async fn run(table: &[(&str, Script)]) {
    let only = std::env::var("SYNCHE_SIM_ROW").ok();
    for (index, (name, script)) in table.iter().enumerate() {
        if only.as_deref().is_some_and(|only| only != *name) {
            continue;
        }
        let seed = 0x5EED_0000 + index as u64;
        eprintln!("row {name} seed {seed}");
        let mut sim = Sim::new(seed);
        let expect = script(&mut sim).await;
        sim.settle().await;
        sim.check(&expect).await;
        sim.finish().await;
    }
}

fn content(tag: u8, len: usize) -> String {
    String::from(tag as char).repeat(len)
}

fn mode(sim: &Sim, node: usize, rel: &str) -> u32 {
    std::fs::metadata(sim.path(node, rel))
        .expect("metadata")
        .permissions()
        .mode()
}

fn copy_contents(sim: &Sim, node: usize) -> Vec<String> {
    sim.copies(node).into_iter().map(|(_, text)| text).collect()
}

async fn seeded(sim: &mut Sim, nodes: usize, files: &[(&str, &str)]) {
    sim.mesh(nodes).await;
    for (rel, text) in files {
        sim.write(0, rel, text);
    }
    sim.settle().await;
}

async fn ignoring(sim: &mut Sim, ignores: [&[&str]; 2]) {
    for ignore in ignores {
        let node = sim.add_node(StoreLimits::default()).await;
        sim.add_folder(node, ignore);
    }
    sim.join(0, 1).await;
    sim.settle().await;
}

async fn create_appears(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("a.txt", "one")]).await;
    assert_eq!(sim.read(1, "a.txt").as_deref(), Some("one"));
    Expect::kept(&["one"])
}

async fn edit_ping_pong(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("p", "first")]).await;
    sim.write(1, "p", "second from b");
    sim.settle().await;
    sim.write(0, "p", "third from a again");
    sim.settle().await;
    assert_eq!(sim.read(1, "p").as_deref(), Some("third from a again"));
    assert!(sim.copies(0).is_empty() && sim.copies(1).is_empty());
    Expect::kept(&["third from a again"])
}

async fn executable_bit(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("run.sh", "#!/bin/sh")]).await;
    sim.set_executable(0, "run.sh");
    sim.settle().await;
    assert_ne!(mode(sim, 1, "run.sh") & 0o100, 0);
    Expect::kept(&["#!/bin/sh"])
}

async fn concurrent_edit_while_partitioned(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("c", "base")]).await;
    sim.partition(0, 1);
    sim.write(0, "c", "edited on a");
    sim.write(1, "c", "edited on b, longer");
    sim.write_aged(0, "same", "identical on both", 100);
    sim.write(1, "same", "identical on both");
    sim.run_for(2_000).await;
    sim.heal(0, 1);
    sim.settle().await;
    assert_eq!((sim.copies(0).len(), sim.copies(1).len()), (1, 1));
    Expect::kept(&["edited on a", "edited on b, longer", "identical on both"])
}

async fn delete_while_peer_offline(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("gone", "short lived")]).await;
    sim.stop(1).await;
    sim.remove(0, "gone");
    sim.run_for(2_000).await;
    sim.start(1).await;
    Expect::default().gone(&["gone"])
}

async fn delete_while_stopped(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("gone", "short lived")]).await;
    sim.stop(0).await;
    sim.remove(0, "gone");
    sim.start(0).await;
    Expect::default().gone(&["gone"])
}

async fn delete_against_edit(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("f", "base")]).await;
    sim.partition(0, 1);
    sim.remove(0, "f");
    sim.write(1, "f", "edited while deleted");
    sim.run_for(2_000).await;
    sim.heal(0, 1);
    sim.settle().await;
    assert_eq!(sim.read(0, "f").as_deref(), Some("edited while deleted"));
    Expect::kept(&["edited while deleted"])
}

async fn directory_delete_with_children(sim: &mut Sim) -> Expect {
    let files = [
        ("d/x", "x"),
        ("d/y", "y"),
        ("d/sub/z", "z"),
        ("ação/w", "w"),
    ];
    seeded(sim, 2, &files).await;
    sim.remove(0, "d");
    sim.remove(0, "ação");
    sim.settle().await;
    sim.restart(1).await;
    Expect::default().gone(&["d", "d/x", "d/sub/z", "ação", "ação/w"])
}

async fn directory_delete_against_child_create(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("d/x", "x")]).await;
    sim.partition(0, 1);
    sim.remove(0, "d");
    sim.write(1, "d/new", "concurrent child");
    sim.run_for(2_000).await;
    sim.heal(0, 1);
    sim.settle().await;
    assert_eq!(sim.read(0, "d/new").as_deref(), Some("concurrent child"));
    Expect::kept(&["concurrent child"]).gone(&["d/x"])
}

async fn directory_delete_over_ignored_children(sim: &mut Sim) -> Expect {
    ignoring(sim, [&[], &["d/trace"]]).await;
    sim.write(1, "d/trace", "only on b");
    sim.write(0, "d/x", "x");
    sim.settle().await;
    sim.remove(0, "d");
    sim.settle().await;
    sim.restart(1).await;
    sim.settle().await;
    assert_eq!(sim.read(1, "d/trace").as_deref(), Some("only on b"));
    assert!(!sim.path(1, "d/x").exists());
    assert!(!sim.path(0, "d").exists());
    Expect::default().gone(&["d/x"]).among(&[])
}

async fn recreate_after_delete(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("f", "first life")]).await;
    sim.remove(0, "f");
    sim.settle().await;
    sim.write(0, "f", "second life");
    sim.settle().await;
    assert_eq!(sim.read(1, "f").as_deref(), Some("second life"));
    Expect::kept(&["second life"])
}

async fn file_replaced_by_directory(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("f", "a file")]).await;
    sim.replace_with_dir(0, "f", "inner", "child");
    sim.settle().await;
    assert_eq!(sim.read(1, "f/inner").as_deref(), Some("child"));
    assert!(sim.copies(1).is_empty());
    Expect::kept(&["child"])
}

async fn directory_replaced_by_file_against_child_create(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("d/old", "old child")]).await;
    sim.partition(0, 1);
    sim.replace_with_file(0, "d", "now a file");
    sim.write(1, "d/new", "concurrent child");
    sim.run_for(2_000).await;
    sim.heal(0, 1);
    sim.settle().await;
    assert_eq!(sim.read(0, "d/new").as_deref(), Some("concurrent child"));
    assert_eq!(copy_contents(sim, 1), vec!["now a file".to_string()]);
    Expect::kept(&["concurrent child", "now a file"]).gone(&["d/old"])
}

async fn directory_replaced_by_file(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("d/one", "one"), ("d/deep/two", "two")]).await;
    sim.replace_with_file(0, "d", "flat");
    sim.settle().await;
    assert_eq!(sim.read(1, "d").as_deref(), Some("flat"));
    assert!(sim.copies(0).is_empty() && sim.copies(1).is_empty());
    Expect::kept(&["flat"])
}

async fn directory_replaced_by_symlink(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("d/one", "one")]).await;
    sim.replace_with_symlink(0, "d", "elsewhere");
    sim.settle().await;
    assert_eq!(sim.read_link(1, "d").as_deref(), Some("elsewhere"));
    assert_eq!(sim.read(1, "d/one"), None);
    assert!(sim.copies(0).is_empty() && sim.copies(1).is_empty());
    Expect::kept(&[]).gone(&["d/one"])
}

async fn child_promoted_over_its_directory(sim: &mut Sim) -> Expect {
    let big = content(b'p', 300_000);
    seeded(sim, 2, &[("d/big", &big)]).await;
    sim.sabotage(
        0,
        1,
        Some(Sabotage {
            kill_after_bytes: Some(65_536),
            ..Sabotage::default()
        }),
    );
    sim.rename(0, "d/big", "tmp");
    sim.remove(0, "d");
    sim.rename(0, "tmp", "d");
    sim.settle().await;
    assert_eq!(sim.read(0, "d").as_deref(), Some(big.as_str()));
    assert_eq!(sim.read(1, "d").as_deref(), Some(big.as_str()));
    Expect::kept(&[&big]).gone(&["d/big", "tmp"])
}

async fn rename_without_transfer(sim: &mut Sim) -> Expect {
    let big = content(b'r', 300_000);
    seeded(sim, 2, &[("big", &big)]).await;
    sim.sabotage(
        0,
        1,
        Some(Sabotage {
            kill_after_bytes: Some(65_536),
            ..Sabotage::default()
        }),
    );
    sim.settle().await;
    sim.rename(0, "big", "moved");
    sim.settle().await;
    assert_eq!(sim.read(1, "moved").as_deref(), Some(big.as_str()));
    Expect::kept(&[&big]).gone(&["big"])
}

async fn interrupted_transfer(sim: &mut Sim) -> Expect {
    sim.mesh(2).await;
    let big = content(b'i', 1_200_000);
    sim.sabotage(
        0,
        1,
        Some(Sabotage {
            kill_after_bytes: Some(600_000),
            ..Sabotage::default()
        }),
    );
    sim.settle().await;
    sim.write(0, "big", &big);
    let tmp = sim.path(1, ".synche/tmp");
    sim.until("partial bytes staged", || {
        std::fs::read_dir(&tmp)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
                    .map(|entry| entry.metadata().map(|meta| meta.len()).unwrap_or(0))
                    .sum::<u64>()
            })
            .unwrap_or(0)
            > 0
    })
    .await;
    assert!(!sim.path(1, "big").exists(), "partial file visible");
    let held: u64 = std::fs::read_dir(sim.path(1, ".synche/tmp"))
        .expect("tmp")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
        .map(|entry| entry.metadata().expect("part").len())
        .sum();
    assert!(held > 0, "nothing to resume from");
    sim.sabotage(0, 1, None);
    Expect::kept(&[&big])
}

async fn row_above_the_axis_cap(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("base", "shared")]).await;
    sim.partition(0, 1);
    sim.write(0, "wide", "too much history");
    sim.until_row(0, "wide").await;
    sim.run_for(3_000).await;
    let row = sim.row(0, "wide").await.expect("indexed");
    let mut file = row.file.clone();
    let mut axes = file.version.to_pairs();
    axes.extend((1..=MAX_AXES as u64).map(|axis| (axis, 1)));
    file.version = Version::from_pairs(axes);
    let store = sim.running(0).store.clone();
    let mut tx = store.begin_folder_tx(FOLDER).await.expect("tx");
    let write = FileWrite {
        file: file.clone(),
        local_sig: row.local_sig,
        ignored: Some(false),
    };
    tx.put_files(&[write], &[file.seq], 0).await.expect("widen");
    tx.commit().await.expect("commit");
    sim.write(0, "fine", "travels");
    sim.run_for(3_000).await;
    let ends = sim.net.ends().len();
    sim.heal(0, 1);
    sim.until_row(1, "fine").await;
    sim.settle().await;
    assert!(sim.row(1, "wide").await.is_none());
    assert_eq!(sim.net.ends().len(), ends, "the session stays up");
    std::fs::remove_file(sim.path(0, "wide")).expect("remove");
    let mut tx = store.begin_folder_tx(FOLDER).await.expect("tx");
    tx.drop_rows(&[file.path]).await.expect("drop");
    tx.commit().await.expect("commit");
    Expect::kept(&["shared", "travels"])
}

async fn crash_between_commit_and_row(sim: &mut Sim) -> Expect {
    sim.mesh(2).await;
    let hold = sim.hold("after_commit", 1);
    sim.write(0, "c", "committed before the row");
    sim.reached(&hold).await;
    sim.crash(1).await;
    drop(hold);
    sim.start(1).await;
    sim.settle().await;
    assert!(sim.copies(0).is_empty() && sim.copies(1).is_empty());
    Expect::kept(&["committed before the row"])
}

async fn stop_inside_a_batch(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("s", "before the stop")]).await;
    sim.partition(0, 1);
    sim.write(0, "p", "first in the batch");
    sim.write(0, "q", "second in the batch");
    sim.run_for(3_000).await;
    let hold = sim.hold("batch", 1);
    sim.heal(0, 1);
    sim.reached(&hold).await;
    sim.running(1).handles[&FOLDER].ctx.request_stop();
    hold.release();
    sim.restart(1).await;
    Expect::kept(&[
        "before the stop",
        "first in the batch",
        "second in the batch",
    ])
}

async fn power_loss_with_clock_back(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("w", "before the cut"), ("other", "untouched")]).await;
    sim.crash(0).await;
    sim.set_clock(0, -3_600_000);
    sim.start(0).await;
    sim.write(0, "w", "after the cut, clock behind");
    sim.settle().await;
    assert_eq!(
        sim.read(1, "w").as_deref(),
        Some("after the cut, clock behind")
    );
    Expect::kept(&["after the cut, clock behind", "untouched"])
}

async fn store_lost(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("same", "identical"), ("diff", "base")]).await;
    sim.partition(0, 1);
    sim.write(1, "diff", "version on b");
    sim.stop(0).await;
    sim.delete_store(0);
    sim.write(0, "diff", "version on a, different");
    sim.start(0).await;
    sim.heal(0, 1);
    sim.settle().await;
    assert_eq!((sim.copies(0).len(), sim.copies(1).len()), (1, 1));
    Expect::kept(&["identical", "version on b", "version on a, different"])
}

async fn store_restored(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("f", "base")]).await;
    sim.stop(0).await;
    let snapshot = sim.snapshot_store(0, "before");
    sim.start(0).await;
    sim.run_for(70_000).await;
    sim.write(0, "f", "edit the restore forgets");
    sim.write(0, "dropped", "only the lost store and b have this");
    sim.settle().await;
    sim.stop(0).await;
    sim.partition(0, 1);
    sim.restore_store(0, &snapshot);
    std::fs::remove_file(sim.path(0, "dropped")).expect("remove");
    sim.start(0).await;
    sim.run_for(2_000).await;
    sim.write(0, "f", "edit after the restore");
    sim.write(0, "fresh", "new after the restore");
    sim.run_for(2_000).await;
    sim.heal(0, 1);
    Expect::kept(&[
        "edit the restore forgets",
        "edit after the restore",
        "new after the restore",
        "only the lost store and b have this",
    ])
}

async fn restored_and_synced(sim: &mut Sim) {
    seeded(
        sim,
        2,
        &[("k1", "first kept"), ("k2", "second kept"), ("k3", "third")],
    )
    .await;
}

async fn batches_during_restore_final_chunk(sim: &mut Sim) -> Expect {
    restored_and_synced(sim).await;
    sim.mount_other_drive(0).await;
    std::fs::remove_file(sim.path(0, "k1")).expect("remove");
    let hold = sim.hold("batch", 0);
    sim.write(1, "n", "new on b during the restore");
    sim.reached(&hold).await;
    sim.partition(0, 1);
    let before = sim.running(0).handles[&FOLDER].ctx.status().epoch;
    sim.rescan(0);
    sim.until("the restore moved the epoch", || {
        sim.running(0).handles[&FOLDER].ctx.status().epoch != before
    })
    .await;
    hold.release();
    sim.run_for(1_000).await;
    let stale = sim
        .running(0)
        .store
        .progress_for(FOLDER, &sim.nodes[1].device)
        .await
        .expect("progress read");
    assert!(
        stale.is_none(),
        "a batch with a stale epoch wrote progress {stale:?}"
    );
    sim.heal(0, 1);
    Expect::kept(&["first kept", "new on b during the restore"])
}

async fn batch_refused_by_guard_failure(sim: &mut Sim) -> Expect {
    restored_and_synced(sim).await;
    let row = sim.folder_row(1).await;
    sim.running(1)
        .store
        .purge_folder(FOLDER)
        .await
        .expect("purge");
    sim.write(0, "n", "sent while the folder row is gone");
    sim.until("the folder paused", || {
        matches!(sim.state(1), FolderStateKind::Paused(_))
    })
    .await;
    sim.running(1)
        .store
        .upsert_folder(&row)
        .await
        .expect("row back");
    sim.until_row(1, "n").await;
    sim.settle().await;
    Expect::kept(&[
        "first kept",
        "second kept",
        "third",
        "sent while the folder row is gone",
    ])
}

async fn batch_commit_failure_pauses_exchange(sim: &mut Sim) -> Expect {
    restored_and_synced(sim).await;
    sqlx::query(
        "CREATE TRIGGER block_progress BEFORE INSERT ON progress BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
    )
    .execute(sim.running(1).store.test_pool())
    .await
    .expect("trigger on");
    sim.write(0, "n", "written while commits fail");
    sim.until("the folder paused", || {
        matches!(sim.state(1), FolderStateKind::Paused(_))
    })
    .await;
    sqlx::query("DROP TRIGGER block_progress")
        .execute(sim.running(1).store.test_pool())
        .await
        .expect("trigger off");
    sim.until_row(1, "n").await;
    sim.settle().await;
    Expect::kept(&[
        "first kept",
        "second kept",
        "third",
        "written while commits fail",
    ])
}

async fn reset_between_folder_entries(sim: &mut Sim) -> Expect {
    restored_and_synced(sim).await;
    sim.partition(0, 1);
    sim.mount_other_drive(0).await;
    std::fs::remove_file(sim.path(0, "k1")).expect("remove");
    sim.sabotage(
        1,
        0,
        Some(Sabotage {
            delay_ms: Some(1_500),
            ..Sabotage::default()
        }),
    );
    sim.heal(0, 1);
    sim.run_for(2_500).await;
    sim.rescan(0);
    sim.run_for(15_000).await;
    sim.sabotage(1, 0, None);
    Expect::kept(&["first kept"])
}

async fn reset_inside_entry_building(sim: &mut Sim) -> Expect {
    restored_and_synced(sim).await;
    sim.mount_other_drive(0).await;
    std::fs::remove_file(sim.path(0, "k1")).expect("remove");
    let hold = sim.hold("entry_build", 0);
    sim.drop_connection(0, 1);
    sim.reached(&hold).await;
    sim.rescan(0);
    sim.run_for(1_000).await;
    hold.release();
    sim.settle().await;
    assert_eq!(sim.read(0, "k1").as_deref(), Some("first kept"));
    sim.mount_other_drive(0).await;
    std::fs::remove_file(sim.path(0, "k2")).expect("remove");
    let hold = sim.hold("reset_commit", 0);
    sim.rescan(0);
    sim.reached(&hold).await;
    sim.run_for(2_000).await;
    hold.release();
    Expect::kept(&["first kept", "second kept"])
}

async fn pause_and_resume(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("p", "base")]).await;
    sim.command(0, ApiCommand::Pause);
    sim.run_for(2_000).await;
    sim.write(1, "p", "written while a was paused");
    sim.run_for(3_000).await;
    assert_eq!(sim.read(0, "p").as_deref(), Some("base"));
    sim.command(0, ApiCommand::Resume);
    sim.settle().await;
    assert_eq!(
        sim.read(0, "p").as_deref(),
        Some("written while a was paused")
    );
    Expect::kept(&["written while a was paused"])
}

async fn data_dir_restored_after_a_rotation(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("k", "base")]).await;
    sim.stop(0).await;
    let stale = sim.snapshot_store(0, "stale");
    sim.start(0).await;
    sim.run_for(70_000).await;
    sim.write(0, "bump", "moves the generation");
    sim.settle().await;
    sim.stop(0).await;
    sim.restore_store(0, &stale);
    sim.start(0).await;
    sim.settle().await;
    sim.stop(0).await;
    let snapshot = sim.snapshot_data_dir(0, "all");
    sim.start(0).await;
    for index in 0..6 {
        sim.write(0, &format!("later{index}"), format!("later {index}"));
    }
    sim.settle().await;
    sim.stop(0).await;
    sim.restore_data_dir(0, &snapshot);
    sim.start(0).await;
    sim.write(0, "fresh", "written after the full restore");
    sim.settle().await;
    assert_eq!(
        sim.read(1, "fresh").as_deref(),
        Some("written after the full restore")
    );
    Expect::kept(&["written after the full restore", "later 5"])
}

async fn folder_snapshot_then_more(sim: &mut Sim) -> std::path::PathBuf {
    seeded(sim, 2, &[("k1", "version one")]).await;
    sim.stop(0).await;
    let snapshot = sim.snapshot_folder(0, "backup");
    sim.start(0).await;
    sim.run_for(70_000).await;
    sim.write(0, "k2", "made after the backup on a");
    sim.write(1, "k3", "made after the backup on b");
    sim.settle().await;
    snapshot
}

async fn folder_restored_from_older_backup(sim: &mut Sim) -> Expect {
    let snapshot = folder_snapshot_then_more(sim).await;
    sim.stop(0).await;
    sim.restore_folder(0, &snapshot);
    sim.start(0).await;
    Expect::kept(&[
        "version one",
        "made after the backup on a",
        "made after the backup on b",
    ])
}

async fn older_backup_drive(sim: &mut Sim) -> Expect {
    let snapshot = folder_snapshot_then_more(sim).await;
    sim.write(1, "k1", "edited on b since the backup");
    sim.settle().await;
    sim.stop(0).await;
    sim.restore_folder(0, &snapshot);
    sim.mount_other_drive(0).await;
    sim.start(0).await;
    sim.settle().await;
    assert_eq!(
        sim.read(1, "k1").as_deref(),
        Some("edited on b since the backup")
    );
    Expect::kept(&[
        "edited on b since the backup",
        "version one",
        "made after the backup on a",
        "made after the backup on b",
    ])
}

async fn current_backup_drive(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("k", "base")]).await;
    sim.stop(0).await;
    let snapshot = sim.snapshot_folder(0, "current");
    sim.start(0).await;
    sim.write(1, "since", "made on b after the backup");
    sim.settle().await;
    sim.stop(0).await;
    sim.restore_folder(0, &snapshot);
    sim.mount_other_drive(0).await;
    sim.start(0).await;
    Expect::kept(&["base", "made on b after the backup"])
}

async fn root_missing_at_start(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("k", "must survive")]).await;
    sim.stop(0).await;
    let root = sim.nodes[0].root();
    std::fs::rename(&root, sim.scratch("unmounted")).expect("unmount");
    sim.start(0).await;
    sim.settle().await;
    assert!(matches!(sim.state(0), FolderStateKind::Paused(_)));
    assert!(!sim.row(0, "k").await.expect("row").file.deleted);
    assert!(!sim.row(1, "k").await.expect("row").file.deleted);
    Expect::kept(&["must survive"]).among(&[1])
}

async fn unignore_after_both_edited(sim: &mut Sim) -> Expect {
    seeded(sim, 2, &[("s", "base"), ("t", "old t")]).await;
    sim.stop(1).await;
    sim.set_ignore(1, &["s", "t"]);
    sim.start(1).await;
    sim.settle().await;
    sim.write(0, "s", "edited on a while ignored");
    sim.write(0, "t", "t edited on a only");
    sim.write(1, "s", "edited on b while ignored, longer");
    sim.settle().await;
    sim.stop(1).await;
    sim.set_ignore(1, &[]);
    sim.start(1).await;
    sim.settle().await;
    assert_eq!(sim.read(1, "t").as_deref(), Some("t edited on a only"));
    assert_eq!(sim.copies(1).len(), 1);
    Expect::kept(&[
        "edited on a while ignored",
        "edited on b while ignored, longer",
        "t edited on a only",
    ])
}

async fn ignore_pattern_removed(sim: &mut Sim) -> Expect {
    ignoring(sim, [&[], &["secret"]]).await;
    sim.write(0, "secret", "sent while ignored");
    sim.settle().await;
    assert!(!sim.path(1, "secret").exists());
    sim.stop(1).await;
    sim.set_ignore(1, &[]);
    sim.start(1).await;
    sim.settle().await;
    assert_eq!(sim.read(1, "secret").as_deref(), Some("sent while ignored"));
    Expect::kept(&["sent while ignored"])
}

async fn ignored_paths_stay_home(sim: &mut Sim) -> Expect {
    ignoring(sim, [&["private"], &[]]).await;
    sim.write(0, "private", "never leaves");
    sim.write(0, "public", "travels");
    sim.settle().await;
    assert!(!sim.path(1, "private").exists());
    assert!(sim.row(1, "private").await.is_none());
    sim.stop(1).await;
    sim.write(0, "later", "indexed before it was ignored");
    sim.until_row(0, "later").await;
    sim.stop(0).await;
    sim.set_ignore(0, &["private", "later"]);
    sim.start(0).await;
    sim.run_for(3_000).await;
    sim.start(1).await;
    sim.settle().await;
    assert!(sim.row(1, "later").await.is_none());
    let needs = sim.running(1).store.needs_for_folder(FOLDER).await;
    assert!(
        needs
            .expect("needs")
            .iter()
            .all(|need| need.path.as_str() != "later")
    );
    Expect::kept(&["travels"])
}

#[tokio::test(start_paused = true)]
async fn t9_two_node_convergence() {
    run(rows![
        create_appears,
        edit_ping_pong,
        executable_bit,
        concurrent_edit_while_partitioned,
        delete_while_peer_offline,
        delete_while_stopped,
        delete_against_edit,
        directory_delete_with_children,
        directory_delete_against_child_create,
        directory_delete_over_ignored_children,
        recreate_after_delete,
        file_replaced_by_directory,
        directory_replaced_by_file,
        directory_replaced_by_symlink,
        child_promoted_over_its_directory,
        directory_replaced_by_file_against_child_create,
        rename_without_transfer,
        interrupted_transfer,
        row_above_the_axis_cap,
        crash_between_commit_and_row,
        stop_inside_a_batch,
        power_loss_with_clock_back,
        store_lost,
        store_restored,
        batches_during_restore_final_chunk,
        batch_refused_by_guard_failure,
        batch_commit_failure_pauses_exchange,
        reset_between_folder_entries,
        reset_inside_entry_building,
        pause_and_resume,
        data_dir_restored_after_a_rotation,
        folder_restored_from_older_backup,
        older_backup_drive,
        current_backup_drive,
        root_missing_at_start,
        unignore_after_both_edited,
        ignore_pattern_removed,
        ignored_paths_stay_home,
        served_trust_reset_does_not_fire_again,
    ])
    .await;
}

async fn folderless(sim: &mut Sim, limits: &[StoreLimits]) {
    for limits in limits {
        let node = sim.add_node(*limits).await;
        sim.add_folder(node, &[]);
    }
}

async fn chain(sim: &mut Sim) {
    folderless(sim, &[StoreLimits::default(); 3]).await;
    sim.join(0, 1).await;
    sim.join(1, 2).await;
    sim.settle().await;
}

fn assert_unpaired(sim: &Sim, node: usize, other: usize) {
    let device = sim.nodes[other].device;
    assert!(!sim.running(node).trust.is_trusted(&device));
    assert!(!sim.running(node).sessions.is_live(&device));
}

async fn revoke(sim: &mut Sim, node: usize, other: usize) {
    let device = sim.nodes[other].device;
    sim.running(node)
        .trust
        .revoke(&device)
        .await
        .expect("revoke");
    sim.running(node).sessions.note_revoked(&device);
    sim.net.disconnect(node, other);
}

fn cut(sim: &mut Sim, pairs: &[(usize, usize)]) {
    for (a, b) in pairs {
        sim.partition(*a, *b);
    }
}

fn mend(sim: &mut Sim, pairs: &[(usize, usize)]) {
    for (a, b) in pairs {
        sim.heal(*a, *b);
    }
}

async fn transitive(sim: &mut Sim) -> Expect {
    chain(sim).await;
    sim.write(0, "t", "from a");
    sim.settle().await;
    assert_eq!(sim.read(2, "t").as_deref(), Some("from a"));
    Expect::kept(&["from a"])
}

async fn three_concurrent_edits(sim: &mut Sim) -> Expect {
    seeded(sim, 3, &[("c", "base")]).await;
    let all = [(0, 1), (0, 2), (1, 2)];
    cut(sim, &all);
    sim.write(0, "c", "edit of a");
    sim.write(1, "c", "edit of b, longer");
    sim.write(2, "c", "edit of c, longest of all");
    sim.run_for(2_000).await;
    mend(sim, &all);
    sim.settle().await;
    for node in 0..3 {
        assert_eq!(sim.copies(node).len(), 2, "node {node}");
    }
    Expect::kept(&[
        "edit of a",
        "edit of b, longer",
        "edit of c, longest of all",
    ])
}

async fn restored_store_lost_edit_on_third(sim: &mut Sim) -> Expect {
    seeded(sim, 3, &[("f", "base")]).await;
    sim.stop(0).await;
    let snapshot = sim.snapshot_store(0, "before");
    sim.start(0).await;
    sim.run_for(70_000).await;
    cut(sim, &[(0, 1), (1, 2)]);
    sim.write(0, "f", "edit only c saw");
    sim.settle().await;
    sim.stop(0).await;
    sim.partition(0, 2);
    sim.restore_store(0, &snapshot);
    sim.heal(0, 1);
    sim.start(0).await;
    sim.settle().await;
    sim.write(0, "f", "edit after the restore, before c");
    sim.settle().await;
    mend(sim, &[(0, 2), (1, 2)]);
    Expect::kept(&["edit only c saw", "edit after the restore, before c"])
}

async fn restored_data_dir_with_uneven_progress(sim: &mut Sim) -> Expect {
    seeded(sim, 3, &[("k", "base")]).await;
    sim.stop(0).await;
    let snapshot = sim.snapshot_data_dir(0, "all");
    sim.start(0).await;
    sim.settle().await;
    cut(sim, &[(0, 1), (1, 2)]);
    for index in 0..4 {
        sim.write(0, &format!("old{index}"), format!("old {index}"));
    }
    sim.settle().await;
    sim.stop(0).await;
    sim.partition(0, 2);
    sim.restore_data_dir(0, &snapshot);
    sim.heal(0, 1);
    sim.start(0).await;
    sim.settle().await;
    for index in 0..9 {
        sim.write(0, &format!("new{index}"), format!("new {index}"));
    }
    sim.settle().await;
    sim.heal(0, 2);
    sim.settle().await;
    for index in 0..9 {
        assert_eq!(
            sim.read(2, &format!("new{index}")),
            Some(format!("new {index}"))
        );
    }
    sim.heal(1, 2);
    Expect::kept(&["new 0", "new 8"])
}

async fn replica_cap(sim: &mut Sim) -> Expect {
    let capped = StoreLimits {
        replica_cap: 2,
        ..StoreLimits::default()
    };
    folderless(
        sim,
        &[StoreLimits::default(), StoreLimits::default(), capped],
    )
    .await;
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        sim.join(a, b).await;
    }
    sim.settle().await;
    for round in 0..3 {
        for node in 0..2 {
            sim.restart(node).await;
            sim.write(node, &format!("r{round}n{node}"), format!("{round} {node}"));
            sim.settle().await;
        }
    }
    for file in 0..4 {
        sim.write(0, &format!("burst{file}"), format!("burst {file}"));
    }
    sim.settle().await;
    let warning = sim.running(2).handles[&FOLDER].ctx.status().warning;
    assert!(
        warning
            .as_deref()
            .is_some_and(|w| w.contains("replica limit")),
        "{warning:?}"
    );
    assert!(sim.running(2).sessions.is_live(&sim.nodes[0].device));
    assert_eq!(sim.net.closes_sent(&Close::Resync), 0);
    Expect::kept(&["2 1"]).among(&[0, 1])
}

async fn conflict_resolved_by_the_winner(sim: &mut Sim) -> Expect {
    seeded(sim, 3, &[("c", "base")]).await;
    cut(sim, &[(0, 1), (0, 2)]);
    sim.write_aged(0, "c", "older edit, the loser", 100);
    sim.write(1, "c", "newer edit");
    sim.run_for(2_000).await;
    mend(sim, &[(0, 1), (0, 2)]);
    sim.settle().await;
    for node in 0..3 {
        assert_eq!(copy_contents(sim, node), vec!["older edit, the loser"]);
        assert_eq!(sim.read(node, "c").as_deref(), Some("newer edit"));
    }
    Expect::kept(&["older edit, the loser", "newer edit"])
}

async fn winner_fetches_the_loser(sim: &mut Sim) -> Expect {
    chain(sim).await;
    sim.write(0, "c", "base");
    sim.settle().await;
    cut(sim, &[(0, 1), (1, 2)]);
    let loser = content(b'l', 200_000);
    sim.write_aged(0, "c", &loser, 100);
    sim.write(1, "c", "newer edit on b");
    sim.run_for(2_000).await;
    sim.sabotage(
        0,
        1,
        Some(Sabotage {
            kill_after_bytes: Some(65_536),
            ..Sabotage::default()
        }),
    );
    sim.heal(0, 1);
    sim.run_for(5_000).await;
    assert!(sim.copies(1).is_empty());
    sim.heal(1, 2);
    sim.until("the winner's edit reached c", || {
        sim.read(2, "c").as_deref() == Some("newer edit on b")
    })
    .await;
    sim.partition(1, 2);
    sim.sabotage(0, 1, None);
    sim.settle().await;
    sim.stop(0).await;
    sim.heal(1, 2);
    sim.settle().await;
    assert_eq!(copy_contents(sim, 2), vec![loser.clone()]);
    Expect::kept(&[&loser, "newer edit on b"])
}

async fn unpaired_author_through_a_vouch(sim: &mut Sim) -> Expect {
    chain(sim).await;
    sim.write(2, "v", "authored by c");
    sim.settle().await;
    assert_eq!(sim.read(0, "v").as_deref(), Some("authored by c"));
    assert_unpaired(sim, 0, 2);
    Expect::kept(&["authored by c"])
}

async fn revoked_author_through_a_forwarder(sim: &mut Sim) -> Expect {
    seeded(sim, 3, &[("k", "base")]).await;
    revoke(sim, 0, 2).await;
    sim.restart(2).await;
    sim.write(2, "late", "authored after the revocation");
    sim.settle().await;
    assert_eq!(
        sim.read(0, "late").as_deref(),
        Some("authored after the revocation")
    );
    assert!(sim.running(0).sessions.is_live(&sim.nodes[1].device));
    assert_unpaired(sim, 0, 2);
    Expect::kept(&["authored after the revocation"])
}

async fn replacement_for_a_lost_device(sim: &mut Sim) -> Expect {
    folderless(sim, &[StoreLimits::default(); 2]).await;
    sim.join(0, 1).await;
    sim.write(0, "a1", "made by the lost device");
    sim.write(0, "a2", "also by the lost device");
    sim.settle().await;
    sim.stop(0).await;
    revoke(sim, 1, 0).await;
    folderless(sim, &[StoreLimits::default()]).await;
    sim.join(1, 2).await;
    sim.settle().await;
    assert_eq!(
        sim.read(2, "a2").as_deref(),
        Some("also by the lost device")
    );
    Expect::kept(&["made by the lost device", "also by the lost device"]).among(&[1, 2])
}

async fn cleared_vouches(sim: &mut Sim) -> Expect {
    chain(sim).await;
    sim.write(2, "v", "first from c");
    sim.settle().await;
    sim.running(0)
        .trust
        .clear_vouches(FOLDER)
        .await
        .expect("clear");
    sim.write(2, "w", "second from c");
    let store = sim.running(0).store.clone();
    let mut logged = 0;
    for _ in 0..2_000 {
        logged = store
            .test_count("SELECT COUNT(*) FROM h2_rejections", &[])
            .await;
        if logged > 0 {
            break;
        }
        sim.step(20).await;
    }
    assert!(logged > 0, "the w rejection never landed on a");
    let epoch = sim.running(0).handles[&FOLDER].ctx.status().epoch;
    let reset = sim.hold("reset_commit", 0);
    sim.drop_connection(0, 1);
    sim.reached(&reset).await;
    assert_eq!(
        sim.running(0).handles[&FOLDER].ctx.status().epoch,
        epoch,
        "the epoch moves only after the progress delete commits"
    );
    reset.release();
    sim.settle().await;
    assert_ne!(sim.running(0).handles[&FOLDER].ctx.status().epoch, epoch);
    assert_eq!(sim.read(0, "w").as_deref(), Some("second from c"));
    assert_unpaired(sim, 0, 2);
    Expect::kept(&["second from c"])
}

async fn evicted_records_refetched(sim: &mut Sim) -> Expect {
    let small = StoreLimits {
        untrusted_record_cap: 2,
        ..StoreLimits::default()
    };
    folderless(
        sim,
        &[small, StoreLimits::default(), StoreLimits::default()],
    )
    .await;
    sim.join(1, 2).await;
    sim.pair(0, 1).await;
    sim.set_share(0, 1, true);
    sim.net.connect(0, 1);
    sim.settle().await;
    for round in 0..5 {
        sim.restart(2).await;
        sim.write(2, &format!("d{round}"), format!("from d {round}"));
        sim.settle().await;
        sim.drop_connection(0, 1);
        sim.settle().await;
    }
    assert!(sim.read(0, "d0").is_none());
    assert_eq!(sim.net.closes_sent(&Close::Resync), 0);
    let reset_hold = sim.hold("reset_commit", 0);
    let hold = sim.hold("batch", 0);
    sim.set_share(1, 0, true);
    sim.reached(&reset_hold).await;
    reset_hold.release();
    sim.reached(&hold).await;
    assert_eq!(sim.net.closes_sent(&Close::Resync), 1);
    hold.release();
    let second = sim.hold("reset_commit", 0);
    sim.settle().await;
    assert!(!second.reached());
    drop(second);
    sim.settle().await;
    assert_eq!(sim.net.closes_sent(&Close::Resync), 1);
    for round in 0..5 {
        assert_eq!(
            sim.read(0, &format!("d{round}")),
            Some(format!("from d {round}"))
        );
    }
    assert_unpaired(sim, 0, 2);
    Expect::kept(&["from d 0", "from d 4"])
}

async fn served_trust_reset_does_not_fire_again(sim: &mut Sim) -> Expect {
    let blind = StoreLimits {
        rejection_log_cap: 0,
        ..StoreLimits::default()
    };
    folderless(sim, &[blind, StoreLimits::default()]).await;
    sim.settle().await;
    for _ in 0..10 {
        sim.step(0).await;
    }
    let store = sim.running(0).store.clone();
    let trust = sim.running(0).trust.clone();
    let device = sim.nodes[1].device;
    let first = sim.hold("reset_commit", 0);
    let (done, served) = tokio::sync::oneshot::channel();
    sim.running(0).handles[&FOLDER]
        .msgs
        .send(FolderMsg::TrustReset(done))
        .await
        .expect("folder alive");
    for _ in 0..2_000 {
        if first.reached() {
            break;
        }
        sim.step(0).await;
    }
    assert!(first.reached(), "the trust reset never started");
    trust.pair(device, "node1").await.expect("pair");
    first.release();
    let second = sim.hold("reset_commit", 0);
    served.await.expect("trust reset served");
    store
        .log_h2_rejection(FOLDER, 7, None)
        .await
        .expect("log rejection");
    sim.run_for(30_000).await;
    assert!(
        !second.reached(),
        "the change a trust reset served must not reset again"
    );
    trust.revoke(&device).await.expect("revoke");
    sim.reached(&second).await;
    second.release();
    Expect::kept(&[])
}

async fn overflowed_rejection_log(sim: &mut Sim) -> Expect {
    let blind = StoreLimits {
        rejection_log_cap: 0,
        ..StoreLimits::default()
    };
    folderless(
        sim,
        &[blind, StoreLimits::default(), StoreLimits::default()],
    )
    .await;
    sim.join(0, 1).await;
    sim.join(1, 2).await;
    sim.settle().await;
    sim.running(0)
        .trust
        .clear_vouches(FOLDER)
        .await
        .expect("clear");
    sim.write(2, "o", "rejected until c is paired");
    let store = sim.running(0).store.clone();
    let mut overflowed = 0;
    for _ in 0..2_000 {
        overflowed = store
            .test_count(
                "SELECT COUNT(*) FROM folders WHERE rejections_overflow != 0",
                &[],
            )
            .await;
        if overflowed > 0 {
            break;
        }
        sim.step(20).await;
    }
    assert!(overflowed > 0, "the overflow flag never set");
    assert!(sim.read(0, "o").is_none());
    let device = sim.nodes[2].device;
    sim.running(0)
        .trust
        .pair(device, "node2")
        .await
        .expect("pair");
    sim.run_for(1_000).await;
    assert!(sim.read(0, "o").is_none());
    sim.crash(0).await;
    sim.start(0).await;
    sim.until_row(0, "o").await;
    assert_eq!(
        sim.read(0, "o").as_deref(),
        Some("rejected until c is paired")
    );
    Expect::kept(&["rejected until c is paired"])
}

async fn reset_survives_a_restart(sim: &mut Sim) -> Expect {
    folderless(
        sim,
        &[
            StoreLimits::default(),
            StoreLimits::default(),
            StoreLimits::default(),
        ],
    )
    .await;
    sim.join(0, 1).await;
    sim.join(1, 2).await;
    sim.settle().await;
    sim.running(0)
        .trust
        .clear_vouches(FOLDER)
        .await
        .expect("clear");
    sim.write(2, "o", "rejected until c is paired");
    let store = sim.running(0).store.clone();
    let mut logged = 0;
    for _ in 0..2_000 {
        logged = store
            .test_count(
                "SELECT COUNT(*) FROM h2_rejections WHERE device IS NOT NULL",
                &[],
            )
            .await;
        if logged > 0 {
            break;
        }
        sim.step(20).await;
    }
    assert!(logged > 0, "the o rejection never landed on a");
    assert!(
        store.test_count("SELECT COUNT(*) FROM replicas", &[]).await >= 1,
        "c's replica record missing before the crash"
    );
    assert!(sim.read(0, "o").is_none());
    let device = sim.nodes[2].device;
    sim.running(0)
        .trust
        .pair(device, "node2")
        .await
        .expect("pair");
    sim.running(0).trust.revoke(&device).await.expect("revoke");
    sim.drop_connection(0, 1);
    let vouches_before = store.vouches_version().await.unwrap_or(0);
    let mut stored = 0;
    for _ in 0..2_000 {
        stored = store.vouches_version().await.unwrap_or(0);
        if stored > vouches_before {
            break;
        }
        sim.step(20).await;
    }
    assert!(
        stored > vouches_before,
        "b's vouch re-delivery never landed"
    );
    let mut settled = false;
    for _ in 0..3 {
        sim.drop_connection(0, 1);
        let before = store.vouches_version().await.unwrap_or(0);
        let mut bumped = false;
        for _ in 0..40 {
            let version = store.vouches_version().await.unwrap_or(0);
            if version > before {
                bumped = true;
                break;
            }
            sim.step(20).await;
        }
        if !bumped {
            settled = true;
            break;
        }
    }
    assert!(settled, "the vouch tables never settled before the crash");
    sim.crash(0).await;
    sim.start(0).await;
    let store = sim.running(0).store.clone();
    let mut cleared = false;
    for _ in 0..2_000 {
        if store
            .test_count("SELECT COUNT(*) FROM h2_rejections", &[])
            .await
            == 0
        {
            cleared = true;
            break;
        }
        sim.step(20).await;
    }
    assert!(cleared, "the pending reset never fired after the restart");
    Expect::default().among(&[1, 2])
}

async fn stored_record_reset_survives_a_crash(sim: &mut Sim) -> Expect {
    chain(sim).await;
    sim.write(2, "v", "first from c");
    sim.settle().await;
    assert_eq!(sim.read(0, "v").as_deref(), Some("first from c"));
    sim.partition(0, 1);
    sim.run_for(2_000).await;
    let b = sim.nodes[1].device;
    let c = sim.nodes[2].device;
    let store = sim.running(0).store.clone();
    let seeded = store
        .test_exec(
            "INSERT INTO missing_resync (peer, replica, attempts, next_allowed, lacks)
             SELECT ?, replica, 1, 9000000000000000, 0 FROM replicas WHERE device = ?",
            &[b.as_bytes().as_slice(), c.as_bytes().as_slice()],
        )
        .await;
    assert!(seeded > 0);
    store
        .test_exec(
            "DELETE FROM replicas WHERE device = ?",
            &[c.as_bytes().as_slice()],
        )
        .await;
    sim.write(2, "w", "second from c");
    sim.until_row(1, "w").await;
    assert_eq!(sim.read(1, "w").as_deref(), Some("second from c"));
    sim.heal(0, 1);
    let mut logged = 0;
    for _ in 0..2_000 {
        logged = store
            .test_count(
                "SELECT COUNT(*) FROM h2_rejections WHERE device IS NULL",
                &[],
            )
            .await;
        if logged > 0 {
            break;
        }
        sim.step(20).await;
    }
    assert!(logged > 0, "the missing-record rejection never landed on a");
    store
        .test_exec(
            "DELETE FROM replicas_have WHERE device = ?",
            &[b.as_bytes().as_slice()],
        )
        .await;
    sim.drop_connection(0, 1);
    let mut have = 0;
    for _ in 0..2_000 {
        have = store
            .test_count(
                "SELECT COUNT(*) FROM replicas WHERE device = ?",
                &[c.as_bytes().as_slice()],
            )
            .await;
        if have > 0 {
            break;
        }
        sim.step(20).await;
    }
    assert!(have > 0, "c's record never came back to a");
    sim.run_for(500).await;
    assert!(sim.read(0, "w").is_none());
    sim.crash(0).await;
    sim.start(0).await;
    sim.until_row(0, "w").await;
    assert_eq!(sim.read(0, "w").as_deref(), Some("second from c"));
    Expect::kept(&["second from c"])
}

#[tokio::test(start_paused = true)]
async fn t9_three_node_convergence() {
    run(rows![
        transitive,
        three_concurrent_edits,
        restored_store_lost_edit_on_third,
        restored_data_dir_with_uneven_progress,
        replica_cap,
        conflict_resolved_by_the_winner,
        winner_fetches_the_loser,
        unpaired_author_through_a_vouch,
        revoked_author_through_a_forwarder,
        replacement_for_a_lost_device,
        cleared_vouches,
        evicted_records_refetched,
        overflowed_rejection_log,
        reset_survives_a_restart,
        stored_record_reset_survives_a_crash,
    ])
    .await;
}
