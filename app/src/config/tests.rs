use super::*;
use std::path::Path;

async fn write_config(dir: &Path, contents: &str) {
    fs::write(dir.join(CONFIG_FILE), contents).await.unwrap();
}

#[tokio::test]
async fn config_load_upgrade_and_save() {
    let dir = tempfile::tempdir().unwrap();

    write_config(
        dir.path(),
        "home_path = \"/tmp/synche-home\"\n\
         [ports]\n\
         http = 42880\n\
         presence = 42881\n\
         transport = 42882\n\
         [http]\n\
         bind = \"127.0.0.1\"\n\
         [[directory]]\n\
         name = \"docs\"\n\
         [[directory]]\n\
         name = \"pics\"\n",
    )
    .await;

    let loaded = load(dir.path()).await.unwrap();
    assert_eq!(
        loaded.legacy_folders,
        vec!["docs", "pics"],
        "0.0.x directory names are reported"
    );
    let dropped_ports: Vec<&String> = loaded
        .warnings
        .iter()
        .filter(|w| w.contains("[ports]"))
        .collect();
    assert_eq!(
        dropped_ports.len(),
        2,
        "presence and transport dropped with a warning"
    );
    let config = loaded.doc.config();
    assert_eq!(config.home_path, PathBuf::from("/tmp/synche-home"));
    assert_eq!(config.http_port, Some(42880), "[ports] http is kept");
    assert_eq!(config.http_bind, Some("127.0.0.1".parse().unwrap()));
    let backup = dir.path().join("config.toml.0.0.x.bak");
    assert!(backup.exists(), "backup written");
    let backup_text = fs::read_to_string(&backup).await.unwrap();
    assert!(
        backup_text.contains("[[directory]]"),
        "backup is the original file"
    );

    let after_load = fs::read_to_string(dir.path().join(CONFIG_FILE))
        .await
        .unwrap();
    assert!(
        !after_load.contains("directory"),
        "the upgraded document is saved right after the backup, legacy folders reported once"
    );
    assert!(
        !after_load.contains("presence"),
        "legacy ports dropped on the load-time save"
    );

    loaded.doc.save(dir.path()).await.unwrap();
    let rewritten = fs::read_to_string(dir.path().join(CONFIG_FILE))
        .await
        .unwrap();
    assert!(
        !rewritten.contains("directory"),
        "directory list dropped on rewrite"
    );
    assert!(
        !rewritten.contains("presence"),
        "presence dropped on rewrite"
    );
    assert!(
        !rewritten.contains("transport"),
        "transport dropped on rewrite"
    );
    assert!(rewritten.contains("42880"), "http port kept on rewrite");

    write_config(
        dir.path(),
        "# a user comment\n\
         home_path = \"/tmp/synche-home\"\n\
         mystery = 1\n\
         [ports]\n\
         sync = 42882\n",
    )
    .await;
    let loaded = load(dir.path()).await.unwrap();
    assert!(
        loaded.warnings.iter().any(|w| w.contains("mystery")),
        "unknown key warns"
    );
    assert_eq!(loaded.doc.config().sync_port, Some(42882));
    assert_eq!(loaded.legacy_folders, Vec::<String>::new());
    let mut doc = loaded.doc;
    doc.set_sync_port(Some(1234));
    doc.save(dir.path()).await.unwrap();
    let rewritten = fs::read_to_string(dir.path().join(CONFIG_FILE))
        .await
        .unwrap();
    assert!(
        rewritten.contains("mystery = 1"),
        "unknown key kept on rewrite"
    );
    assert!(
        rewritten.contains("# a user comment"),
        "comments kept on rewrite"
    );
    assert!(
        rewritten.contains("sync = 1234"),
        "typed edit landed on disk"
    );

    write_config(dir.path(), "home_path = \nbroken").await;
    let err = load(dir.path()).await.unwrap_err();
    assert!(
        matches!(err, ConfigError::Parse(_)),
        "invalid TOML is fatal, got {err:?}"
    );

    let id = DeviceId::from_bytes([1u8; 32]).short();
    write_config(
        dir.path(),
        &format!("home_path = \"/tmp/h\"\n[device]\nid = \"{id}\"\n"),
    )
    .await;
    let err = load(dir.path()).await.unwrap_err();
    assert!(
        matches!(err, ConfigError::InvalidValue { key: "device", .. }),
        "a single [device] table must not silently drop trusted devices, got {err:?}"
    );
}
