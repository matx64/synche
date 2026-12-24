use super::*;
use std::str::FromStr;

fn rel(path: &str) -> RelativePath {
    RelativePath::try_new(path).unwrap()
}

const HASH: [u8; 32] = [7u8; 32];
const DEVICE: DeviceId = DeviceId::from_bytes([9u8; 32]);

fn long_stem(bytes: usize) -> String {
    let mut stem = String::new();
    while stem.len() < bytes {
        stem.push('a');
    }
    stem
}

#[test]
fn paths_and_conflict_names() {
    for path in [
        "",
        "/tmp/file",
        "..",
        "../file",
        "../etc/passwd",
        "a/../../b",
        "sync/../../file",
        "a/./b",
        "a//b",
        "a/b/",
        "a/.",
        "a/..",
        "a\\b\\c",
        "a/b\\c",
        "a\0b",
        "sync/\0",
    ] {
        assert!(
            RelativePath::try_new(path).is_err(),
            "expected reject: {path:?}"
        );
    }
    for path in ["sync", "sync/file.txt", "sync/nested/file.txt"] {
        assert!(rel(path).is_safe_sync_path(), "{path}");
    }
    for (path, unsafe_name) in [
        ("C:/Users/me/file", Some("C:")),
        ("repo/file.txt:stream", Some("file.txt:stream")),
        ("repo/.git./config", Some(".git.")),
        ("repo/.git /config", Some(".git ")),
        ("repo/git~1/config", Some("git~1")),
        ("SYNCHE~1/folder.toml", Some("SYNCHE~1")),
        ("a/nul.txt", Some("nul.txt")),
        ("a/COM1", Some("COM1")),
        ("a/.gitignore", None),
        ("a/git~notes", None),
        ("a/com10.txt", None),
        ("a/console.log", None),
    ] {
        assert_eq!(rel(path).unsafe_on_windows(), unsafe_name, "{path}");
    }
    assert!(
        RelativePath::try_new(&long_stem(256)).is_err(),
        "component above 255 bytes"
    );
    assert!(
        rel(&long_stem(255)).is_safe_sync_path(),
        "component at 255 bytes"
    );
    let deep = format!("{}/{}", long_stem(100), long_stem(4000));
    assert!(
        RelativePath::try_new(&deep).is_err(),
        "path above 4096 bytes"
    );

    assert_eq!(
        RelativePath::validate("cafe\u{0301}.txt"),
        Err(PathError::NotNfc),
        "validate rejects non-NFC wire paths"
    );
    assert!(
        RelativePath::validate("caf\u{e9}.txt").is_ok(),
        "validate accepts NFC"
    );
    let nfd = "cafe\u{0301}.txt";
    let normalized = RelativePath::try_new(nfd).unwrap();
    assert_eq!(
        normalized.as_str(),
        "caf\u{e9}.txt",
        "NFD input becomes NFC"
    );
    let from_string = RelativePath::try_from(normalized.as_str().to_string());
    assert_eq!(
        from_string.as_ref(),
        Ok(&normalized),
        "TryFrom<String> keeps NFC"
    );
    assert!(
        RelativePath::try_from("a/./b".to_string()).is_err(),
        "TryFrom<String> validates"
    );
    assert_eq!(
        RelativePath::from_str("cafe\u{0301}.txt"),
        Err(PathError::NotNfc),
        "TryFrom<&str> is strict about NFC"
    );
    assert_eq!(
        RelativePath::from_str("a//b"),
        Err(PathError::Unsafe),
        "TryFrom<&str> validates"
    );

    for origin in [
        "reports/img.jpg",
        "reports/README",
        "reports/2024/archive.tar.gz",
    ] {
        let origin = rel(origin);
        let copy = origin
            .conflict_file_name(1_717_000_000_000, &DEVICE, &HASH, None)
            .expect("copy name");
        assert!(copy.is_conflict_file(), "{copy}");
        assert_eq!(copy.conflict_origin().as_ref(), Some(&origin), "{copy}");
    }

    let long_ext = rel(&format!("a.{}", long_stem(70)));
    let copy = long_ext
        .conflict_file_name(1_717_000_000_000, &DEVICE, &HASH, None)
        .expect("copy name");
    assert!(copy.is_conflict_file(), "{copy}");
    assert_eq!(
        copy.conflict_origin().as_ref(),
        Some(&long_ext),
        "an over-long extension stays in the stem, origin is the whole name"
    );
    let dot_origin = rel("reports/file.");
    let copy = dot_origin
        .conflict_file_name(1, &DEVICE, &HASH, None)
        .expect("copy name");
    assert!(copy.is_conflict_file(), "{copy}");
    assert_eq!(
        copy.conflict_origin().as_ref(),
        Some(&dot_origin),
        "trailing dot stays in the origin"
    );

    let copy = rel("reports/img.jpg");
    let copy_of_copy = copy
        .conflict_file_name(42, &DEVICE, &HASH, None)
        .expect("copy name");
    assert!(copy_of_copy.is_conflict_file(), "{copy_of_copy}");
    assert_eq!(
        copy_of_copy.conflict_origin().as_ref(),
        Some(&copy),
        "conflict of a conflict parses to the previous copy"
    );

    for path in [
        "sync/foo_CONFLICT_notvalid.txt",
        "sync/foo_CONFLICT_abc_abcdefgh1234_a1b2c3d4.txt",
        "sync/foo_CONFLICT_123_abcdefgh1234_zzzzzzzz.txt",
        "sync/foo_CONFLICT_123_abcdefgh1234_a1b2c3d.txt",
        "sync/foo_CONFLICT_123_abcdefgh1234_a1b2c3d4_999999.txt",
        "sync/foo_CONFLICT_123_abcdefgh1234_a1b2c3d4_.txt",
        "sync/photo.png",
    ] {
        let path = rel(path);
        assert!(!path.is_conflict_file(), "should not detect: {path}");
        assert_eq!(path.conflict_origin(), None, "{path}");
    }

    let multi = format!("{}é{}", long_stem(199), long_stem(49));
    assert_eq!(multi.len(), 250, "origin name is 250 bytes");
    let multi_path = rel(&format!("reports/{multi}.txt"));
    let copy = multi_path
        .conflict_file_name(4_000_000_000, &DEVICE, &HASH, None)
        .expect("copy name");
    let name = copy.as_str().rsplit('/').next().unwrap();
    assert!(
        name.len() <= 255,
        "copy name within 255 bytes: {}",
        name.len()
    );
    assert!(copy.is_conflict_file(), "{copy}");
    let cut_multi = rel(&format!("reports/{}.txt", long_stem(199)));
    assert_eq!(
        copy.as_str(),
        format!(
            "reports/{}_CONFLICT_4000_brro1nejbrro_07070707.txt",
            long_stem(199)
        ),
        "cut on a character boundary, extension kept"
    );
    assert_eq!(copy.conflict_origin().as_ref(), Some(&cut_multi));
    assert_eq!(multi_path.conflict_trunc().as_ref(), Ok(&cut_multi));

    let deep_dir = std::iter::repeat_n(long_stem(250), 15)
        .chain(std::iter::once(long_stem(150)))
        .collect::<Vec<_>>()
        .join("/");
    let near_cap = rel(&format!("{deep_dir}/{}", long_stem(170)));
    assert!(
        RelativePath::try_new(near_cap.as_str()).is_ok(),
        "origin path near 4096 bytes"
    );
    let copy = near_cap
        .conflict_file_name(1, &DEVICE, &HASH, None)
        .expect("copy name");
    assert!(
        copy.as_str().len() <= 4096,
        "copy path within 4096 bytes: {}",
        copy.as_str().len()
    );
    let name = copy.as_str().rsplit('/').next().unwrap();
    assert!(
        name.len() <= 255,
        "copy name within 255 bytes: {}",
        name.len()
    );

    let long_origin = rel(&format!("reports/{}.txt", long_stem(204)));
    let with_n = long_origin
        .conflict_file_name(1, &DEVICE, &HASH, Some(99999))
        .expect("copy name");
    assert!(with_n.is_conflict_file(), "{with_n}");
    assert!(
        with_n.as_str().rsplit('/').next().unwrap().len() <= 255,
        "truncated copy with _99999 stays within 255 bytes"
    );
    assert_eq!(
        with_n.as_str(),
        format!(
            "reports/{}_CONFLICT_0_brro1nejbrro_07070707_99999.txt",
            long_stem(200)
        ),
        "the stem is cut against the fixed reserve"
    );
    assert_eq!(
        with_n.conflict_origin(),
        Some(rel(&format!("reports/{}.txt", long_stem(200)))),
        "conflict_origin returns trunc(P) for a truncated copy"
    );

    let four_digit = multi_path
        .conflict_file_name(4_000_000_000, &DEVICE, &HASH, None)
        .expect("copy name");
    let negative = multi_path
        .conflict_file_name(-5, &DEVICE, &HASH, None)
        .expect("copy name");
    let no_stem = rel("_CONFLICT_1_ybndrfg8ejkm_deadbeef");
    assert!(!no_stem.is_conflict_file(), "{no_stem}");
    assert_eq!(no_stem.conflict_origin(), None, "{no_stem}");
    let no_stem_sub = rel("sub/_CONFLICT_1_ybndrfg8ejkm_deadbeef");
    assert!(!no_stem_sub.is_conflict_file(), "{no_stem_sub}");
    assert_eq!(no_stem_sub.conflict_origin(), None, "{no_stem_sub}");
    for hostile in [
        ".._CONFLICT_1_ybndrfg8ejkm_deadbeef",
        "a/._CONFLICT_1_ybndrfg8ejkm_deadbeef",
        "a/.._CONFLICT_1_ybndrfg8ejkm_deadbeef_7",
    ] {
        let hostile = rel(hostile);
        assert!(!hostile.is_conflict_file(), "{hostile}");
        assert_eq!(hostile.conflict_origin(), None, "{hostile}");
    }

    let deep_dir = std::iter::repeat_n(long_stem(250), 16)
        .chain(std::iter::once(long_stem(72)))
        .collect::<Vec<_>>()
        .join("/");
    assert_eq!(deep_dir.len(), 4088, "directory near the path cap");
    let deep_origin = rel(&format!("{deep_dir}/a.txt"));
    assert!(
        RelativePath::try_new(deep_origin.as_str()).is_ok(),
        "the origin itself still fits 4096 bytes"
    );
    assert!(
        deep_origin
            .conflict_file_name(1, &DEVICE, &HASH, None)
            .is_err(),
        "a copy that cannot fit within 4096 bytes is an error"
    );
    assert!(
        deep_origin.conflict_trunc().is_err(),
        "trunc of an unnameable origin is an error too"
    );

    assert_eq!(
        four_digit.conflict_origin().as_ref(),
        Some(&cut_multi),
        "4-digit ms"
    );
    assert_eq!(
        negative.conflict_origin().as_ref(),
        Some(&cut_multi),
        "negative mtime"
    );
    let negative_name = negative.as_str().rsplit('/').next().unwrap();
    assert!(
        negative_name.contains("_CONFLICT_0_"),
        "negative mtime is written as 0, got {negative_name}"
    );

    assert_eq!(
        device_id_from_text(&"y".repeat(52)),
        Some([0u8; 32]),
        "canonical 52-character text decodes"
    );
    let padded = "ybndrfg8ejkmcpqxot1uwisza345h769".repeat(2);
    assert_eq!(padded.len(), 64);
    assert!(
        device_id_from_text(&padded[..52]).is_none(),
        "nonzero leftover bits are rejected"
    );
    assert!(device_id_from_text(&padded[..48]).is_none(), "short text");
}
