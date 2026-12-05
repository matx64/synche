use super::*;
use ed25519_dalek::SigningKey;

const HASH_A: [u8; 32] = [0xaa; 32];
const HASH_B: [u8; 32] = [0xbb; 32];

fn device(seed: u8) -> DeviceId {
    DeviceId::from_bytes(
        SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes(),
    )
}

fn info(path: &str, version: &[(u64, u64)]) -> FileInfo {
    FileInfo {
        path: RelativePath::try_new(path).unwrap(),
        kind: Kind::File,
        size: 3,
        mtime_ns: 1_000,
        executable: false,
        hash: Some(HASH_A),
        symlink_target: None,
        deleted: false,
        version: Version::from_pairs(version.to_vec()),
        modified_by: device(1),
        seq: 1,
    }
}

fn tombstone(path: &str, version: &[(u64, u64)]) -> FileInfo {
    let mut row = info(path, version);
    row.deleted = true;
    row.hash = None;
    row
}

#[test]
fn version_model_compare_and_merge() {
    let a = info("docs/a.txt", &[(1, 3)]);
    let b = info("docs/a.txt", &[(2, 7)]);

    assert_eq!(
        a.compare(&b),
        Cmp::Equal,
        "equal content, different vectors"
    );
    match merge(&a, &b).expect("merge") {
        Apply::Row(row) => {
            assert_eq!(
                row.version.to_pairs(),
                vec![(1, 3), (2, 7)],
                "pointwise max"
            );
            assert_eq!(
                row.mtime_ns, a.mtime_ns,
                "metadata tiebreak keeps the larger pair"
            );
        }
        _ => panic!("equal merge should produce a row"),
    }
    match merge(&b, &a).expect("merge") {
        Apply::Row(row) => assert_eq!(row.version.to_pairs(), vec![(1, 3), (2, 7)]),
        _ => panic!("equal merge should produce a row"),
    }
    assert_eq!(
        merge(&a, &a),
        Ok(Apply::Unchanged),
        "equal merge that changes no field draws nothing"
    );
    let mut touched = info("docs/a.txt", &[(2, 7)]);
    touched.mtime_ns = 5_000;
    touched.modified_by = device(2);
    for (local, other) in [(&a, &touched), (&touched, &a)] {
        match merge(local, other).expect("merge") {
            Apply::Row(row) => assert_eq!(
                (row.version.to_pairs(), row.mtime_ns, row.modified_by),
                (vec![(1, 3), (2, 7)], 5_000, device(2)),
                "equal merge gives the same row in both directions"
            ),
            _ => panic!("equal merge should produce a row"),
        }
    }

    let mut exec_b = info("docs/a.txt", &[(1, 3)]);
    exec_b.executable = true;
    assert_ne!(
        exec_b.compare(&a),
        Cmp::Equal,
        "equal content except executable"
    );
    assert_eq!(
        exec_b.compare(&a),
        Cmp::Concurrent,
        "same vectors, content differs"
    );

    let dom = info("docs/a.txt", &[(1, 9)]);
    let mut sub = info("docs/a.txt", &[(1, 2)]);
    sub.hash = Some(HASH_B);
    assert_eq!(dom.compare(&sub), Cmp::Dominates);
    assert_eq!(sub.compare(&dom), Cmp::Dominated);

    let conc_a = info("docs/a.txt", &[(1, 2)]);
    let mut conc_b = info("docs/a.txt", &[(2, 3)]);
    conc_b.hash = Some(HASH_B);
    assert_eq!(conc_a.compare(&conc_b), Cmp::Concurrent);

    let live = info("docs/a.txt", &[(1, 1)]);
    let dead = tombstone("docs/a.txt", &[(1, 1)]);
    assert_ne!(
        live.compare(&dead),
        Cmp::Equal,
        "tombstone vs live is never Equal"
    );
    assert_eq!(live.compare(&dead), Cmp::Concurrent);
    let newer_live = info("docs/a.txt", &[(1, 2)]);
    assert_eq!(newer_live.compare(&dead), Cmp::Dominates);
    assert_eq!(dead.compare(&newer_live), Cmp::Dominated);

    let file_row = info("docs/a.txt", &[(1, 1)]);
    let mut dir_row = info("docs/a.txt", &[(1, 1)]);
    dir_row.kind = Kind::Dir;
    dir_row.hash = None;
    assert_eq!(
        file_row.compare(&dir_row),
        Cmp::Concurrent,
        "kind differs, same vectors"
    );

    let x = info("docs/x.txt", &[(1, 1)]);
    let mut y = info("docs/y.txt", &[(2, 1)]);
    y.mtime_ns = 2_000;
    y.hash = Some(HASH_B);
    let mut z = info("docs/z.txt", &[(3, 1)]);
    z.mtime_ns = 3_000;
    z.hash = Some(HASH_B);
    for order in [
        [&x, &y, &z],
        [&z, &y, &x],
        [&y, &x, &z],
        [&y, &z, &x],
        [&z, &x, &y],
        [&x, &z, &y],
    ] {
        let winner = order
            .into_iter()
            .fold(order[0], |acc, row| winner(acc, row).0);
        assert!(
            std::ptr::eq(winner, &z),
            "same winner from every pairwise order, got {}",
            winner.path
        );
    }
    let mut u = info("docs/u.txt", &[(4, 1)]);
    let mut v = info("docs/v.txt", &[(5, 1)]);
    u.mtime_ns = 4_000;
    v.mtime_ns = 4_000;
    u.modified_by = device(4);
    v.modified_by = device(5);
    let tie_winner = if u.modified_by.as_bytes() > v.modified_by.as_bytes() {
        &u
    } else {
        &v
    };
    for order in [[&u, &v], [&v, &u]] {
        let tied = order
            .into_iter()
            .fold(order[0], |acc, row| winner(acc, row).0);
        assert!(
            std::ptr::eq(tied, tie_winner),
            "tied mtime and hash are broken by modified_by"
        );
    }

    match merge(&x, &z).expect("merge") {
        Apply::Conflict { row, copy } => {
            assert_eq!(
                row.version.to_pairs(),
                vec![(1, 1), (3, 1)],
                "merged vector is max"
            );
            assert_eq!(
                copy.as_ref().map(|c| c.mtime_ns),
                Some(1_000),
                "loser content kept"
            );
        }
        _ => panic!("concurrent merge should produce a conflict"),
    }

    let mut only_exec = info("docs/e.txt", &[(1, 1)]);
    only_exec.executable = true;
    match merge(&only_exec, &info("docs/e.txt", &[(1, 1)])).expect("merge") {
        Apply::Conflict { copy, .. } => {
            assert!(copy.is_none(), "exec-only loser leaves nothing to keep")
        }
        _ => panic!("expected conflict"),
    }
}

#[test]
fn version_model_hostile_peer_rules() {
    let key = SigningKey::from_bytes(&[9u8; 32]);
    let record = ReplicaRecord::sign(&key, [1u8; 16]);

    let mut records = Records::default();
    let id = records.admit(record).unwrap();
    assert_eq!(records.get(id).unwrap().device, device(9));
    assert_eq!(
        records.admit(record),
        Ok(id),
        "identical duplicate record is deduplicated"
    );

    let mut tampered = record;
    tampered.sig[0] ^= 0xff;
    assert_eq!(
        records.admit(tampered),
        Ok(id),
        "re-admission compares (device, nonce), not the signature"
    );
    assert_eq!(
        records.get(id).unwrap().sig,
        record.sig,
        "the originally admitted record stands"
    );

    let mut bad_sig = ReplicaRecord::sign(&key, [2u8; 16]);
    bad_sig.sig[10] ^= 0x01;
    assert_eq!(
        records.admit(bad_sig),
        Err(RecordError::BadSignature),
        "record with a bad signature is rejected"
    );

    let trusted = |d: &DeviceId| d == &device(9);
    let untrusted = |_: &DeviceId| false;

    let ok = info("f.txt", &[(id, 1)]);
    assert_eq!(ok.check_peer(id, Some(1), &records, trusted), Ok(()));

    let poisoned = info("f.txt", &[(id, POISON_FLOOR)]);
    assert_eq!(
        poisoned.check_peer(id, Some(1), &records, trusted),
        Err(PeerReject::Poisoned),
        "counter in poison band"
    );

    let unknown_axis = info("f.txt", &[(id + 1, 1)]);
    assert_eq!(
        unknown_axis.check_peer(id, None, &records, trusted),
        Err(PeerReject::MissingRecord(id + 1)),
        "axis without a record"
    );

    assert_eq!(
        ok.check_peer(id, None, &records, untrusted),
        Err(PeerReject::UntrustedKey(id)),
        "record of an untrusted device"
    );

    let own_claim = info("f.txt", &[(id, 7)]);
    assert_eq!(
        own_claim.check_peer(id, Some(5), &records, trusted),
        Err(PeerReject::OwnAxisClaim),
        "claim above the issued maximum"
    );
    assert_eq!(
        own_claim.check_peer(id, None, &records, trusted),
        Err(PeerReject::OwnAxisClaim),
        "claim on the current replica that has issued nothing"
    );

    let axes: Vec<(u64, u64)> = (0..=MAX_AXES as u64).map(|i| (i, 1)).collect();
    let huge = info("f.txt", &axes);
    assert_eq!(
        huge.check_peer(id, None, &records, trusted),
        Err(PeerReject::TooManyAxes),
        "vector above the axis cap"
    );
    let at_cap = info("f.txt", &axes[..MAX_AXES]);
    assert_eq!(
        at_cap.check_peer(id, None, &records, trusted),
        Err(PeerReject::MissingRecord(0)),
        "a vector at the axis cap passes the size rule"
    );

    let author = Version::from_pairs(vec![(id, 1)]);
    let next = author.author(id, 10).expect("room");
    assert_eq!(next.get(id), Some(10));
    let guarded = author.author(id, 0).expect("room");
    assert_eq!(
        guarded.get(id),
        Some(2),
        "authoring never lowers or repeats an axis"
    );
}
