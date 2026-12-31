use crate::folder::needs::NeedMap;
use crate::folder::sys::{
    StatInfo, exchange, fsync_dir, lstat, rename_noreplace, rename_over, set_mode, set_mtime,
};
use crate::model::FileInfo;
use crate::util::hash::{ContentHash, FileSignature};
use crate::util::paths::RelativePath;
use crate::util::sync::MutexExt;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

pub const PART_SUFFIX: &str = ".part";
pub const LINK_SUFFIX: &str = ".link";
pub const DISPLACED_SUFFIX: &str = ".displaced";
pub const ORIGIN_SUFFIX: &str = ".origin";
pub const DISPLACED_DIR: &str = ".synche/displaced";
pub const COPY_N_MAX: u32 = 99_999;
const HEX: &[u8; 16] = b"0123456789abcdef";

#[derive(Debug)]
pub enum Displaced {
    Parked(ContentHash),
    Removed,
    Changed(PathBuf, StatInfo),
    None,
}

#[derive(Debug)]
pub struct CommitOutcome {
    pub staged_stat: StatInfo,
    pub final_stat: Option<StatInfo>,
    pub displaced: Displaced,
}

pub async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

pub fn displaced_path(staged: &Path) -> PathBuf {
    displaced_path_n(staged, 0)
}

fn displaced_path_n(staged: &Path, n: u32) -> PathBuf {
    let mut name = staged.as_os_str().to_os_string();
    name.push(DISPLACED_SUFFIX);
    if n > 0 {
        name.push(format!(".{n}"));
    }
    PathBuf::from(name)
}

pub fn hash_hex(hash: &ContentHash) -> String {
    let mut out = String::with_capacity(64);
    for byte in hash {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

pub fn path_key(path: &RelativePath) -> String {
    blake3::hash(path.as_str().as_bytes()).to_hex().to_string()
}

pub fn part_key(path: &RelativePath, hash: &ContentHash) -> String {
    format!("{}.{}", path_key(path), hash_hex(hash))
}

pub fn part_path(tmp: &Path, path: &RelativePath, hash: &ContentHash) -> PathBuf {
    tmp.join(format!("{}{}", part_key(path, hash), PART_SUFFIX))
}

pub fn parked_path(parked: &Path, hash: &ContentHash) -> PathBuf {
    parked.join(hash_hex(hash))
}

pub fn prepare_staged(staged: &Path, row: &FileInfo) -> io::Result<StatInfo> {
    let mode = if row.executable { 0o755 } else { 0o644 };
    set_mode(staged, mode)?;
    set_mtime(staged, row.mtime_ns)?;
    let staged_file = std::fs::File::open(staged)?;
    Ok(crate::folder::sys::sig_of_meta(&staged_file.metadata()?))
}

pub fn check_name(rel: &RelativePath) -> Result<(), String> {
    match rel.unsafe_on_windows() {
        Some(name) if cfg!(windows) => Err(format!("Windows cannot hold the name {name:?}")),
        _ => Ok(()),
    }
}

pub fn check_ancestors(root: &Path, rel: &RelativePath) -> Result<(), String> {
    check_name(rel)?;
    let mut current = root.to_path_buf();
    let components: Vec<&str> = rel.as_str().split('/').collect();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component);
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if !meta.is_dir() {
            return Err(format!(
                "ancestor {} is a symlink or not a directory",
                current.display()
            ));
        }
        if crate::git::is_bare_repository(&current) {
            return Err(format!("bare repository at {}", current.display()));
        }
        if crate::git::boundary_kind_under(root, &current).is_some() {
            return Err(format!("repository boundary at {}", current.display()));
        }
    }
    Ok(())
}

pub fn ensure_parents(root: &Path, rel: &RelativePath) -> Result<Vec<RelativePath>, String> {
    let mut created = Vec::new();
    let mut current = root.to_path_buf();
    let components: Vec<&str> = rel.as_str().split('/').collect();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component);
        match std::fs::create_dir(&current) {
            Ok(()) => {
                let suffix = current.strip_prefix(root).unwrap_or(&current);
                let rel_path = RelativePath::from_disk(suffix).map_err(|e| e.to_string())?;
                created.push(rel_path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(created)
}

pub fn target_moved() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "target changed during commit")
}

pub fn is_target_moved(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

pub fn displaced_kept() -> io::Error {
    io::Error::other("displaced content kept in tmp")
}

pub fn is_displaced_kept(error: &io::Error) -> bool {
    error.to_string() == "displaced content kept in tmp"
}

fn sig_matches_stat(sig: &FileSignature, stat: &StatInfo) -> bool {
    sig.dev == stat.dev
        && sig.ino == stat.ino
        && sig.size == stat.size
        && sig.mtime_ns == stat.mtime_ns
}

pub fn commit_file(
    root: &Path,
    rel: &RelativePath,
    staged: &Path,
    expected_sig: Option<FileSignature>,
    local_hash: Option<ContentHash>,
    wants_hash: &dyn Fn(&ContentHash) -> bool,
) -> io::Result<CommitOutcome> {
    check_ancestors(root, rel).map_err(io::Error::other)?;
    let target = root.join(rel.as_str());
    let target_dir = target.parent().unwrap_or(root).to_path_buf();
    let parked = root.join(".synche/tmp/parked");
    let staged_stat = lstat(staged)?;
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if case_insensitive_volume(root, &target_dir) && case_collides(&target_dir, &file_name) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "case-insensitive name collision",
        ));
    }
    if let Ok(stat) = lstat(&target)
        && stat.is_dir()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target is a directory",
        ));
    }
    let displaced = match expected_sig {
        None => match rename_noreplace(staged, &target) {
            Ok(()) => Displaced::None,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(target_moved()),
            Err(e) => return Err(e),
        },
        Some(expected) => match exchange(staged, &target) {
            Ok(()) => {
                let aside = match move_aside(staged) {
                    Ok(aside) => aside,
                    Err(error) => {
                        if exchange(staged, &target).is_ok() {
                            return Err(error);
                        }
                        if quarantine_under(
                            &root.join(DISPLACED_DIR),
                            staged,
                            &format!("{}.aside", unique_stamp()),
                        )
                        .is_some()
                        {
                            return Err(target_moved());
                        }
                        let _ = std::fs::rename(staged, displaced_path_n(staged, 1000));
                        return Err(displaced_kept());
                    }
                };
                let now_aside = lstat(&aside)?;
                finish_displaced(
                    &parked,
                    &aside,
                    &now_aside,
                    Some(expected),
                    local_hash,
                    wants_hash,
                )?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(target_moved()),
            Err(_) => {
                match lstat(&target) {
                    Ok(stat) if sig_matches_stat(&expected, &stat) => {}
                    _ => return Err(target_moved()),
                }
                if let Some(hash) = local_hash
                    && wants_hash(&hash)
                {
                    let _ = std::fs::create_dir_all(&parked);
                    park_copy(&target, &parked_path(&parked, &hash), &hash)?;
                    rename_over(staged, &target)?;
                    Displaced::Parked(hash)
                } else {
                    rename_over(staged, &target)?;
                    Displaced::Removed
                }
            }
        },
    };
    fsync_dir(&target_dir)?;
    let final_stat = lstat(&target).ok();
    Ok(CommitOutcome {
        staged_stat,
        final_stat,
        displaced,
    })
}

pub fn case_collides(dir: &Path, file_name: &str) -> bool {
    if file_name.is_empty() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name != file_name && name.eq_ignore_ascii_case(file_name)
    })
}

fn case_insensitive_volume(root: &Path, dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u64, bool>>> =
            std::sync::OnceLock::new();
        let Ok(dev) = std::fs::metadata(dir).map(|meta| meta.dev()) else {
            return false;
        };
        let cache = CACHE.get_or_init(Default::default);
        if let Some(known) = cache.locked().get(&dev) {
            return *known;
        }
        let probed = probe_case_insensitive(&root.join(".synche/tmp"));
        if let Some(value) = probed {
            cache.locked().insert(dev, value);
        }
        probed.unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        static CACHE: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, bool>>,
        > = std::sync::OnceLock::new();
        let cache = CACHE.get_or_init(Default::default);
        if let Some(known) = cache.locked().get(root) {
            return *known;
        }
        let probed = probe_case_insensitive(&root.join(".synche/tmp"));
        if let Some(value) = probed {
            cache.locked().insert(root.to_path_buf(), value);
        }
        probed.unwrap_or(false)
    }
}

fn probe_case_insensitive(tmp: &Path) -> Option<bool> {
    let _ = std::fs::create_dir_all(tmp);
    let lower = tmp.join(format!(".case-probe-{}", std::process::id()));
    let upper = tmp.join(format!(".CASE-PROBE-{}", std::process::id()));
    std::fs::write(&lower, b"").ok()?;
    let insensitive = std::fs::symlink_metadata(&upper).is_ok();
    let _ = std::fs::remove_file(&lower);
    Some(insensitive)
}

fn move_aside(staged: &Path) -> io::Result<PathBuf> {
    let mut n = 0u32;
    loop {
        let candidate = displaced_path_n(staged, n);
        match rename_noreplace(staged, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        n += 1;
        if n > 999 {
            return Err(io::Error::other("no free displaced name"));
        }
    }
}

fn finish_displaced(
    parked: &Path,
    displaced: &Path,
    displaced_stat: &StatInfo,
    expected_sig: Option<FileSignature>,
    local_hash: Option<ContentHash>,
    wants_hash: &dyn Fn(&ContentHash) -> bool,
) -> io::Result<Displaced> {
    let matches_expected = expected_sig.is_some_and(|sig| sig_matches_stat(&sig, displaced_stat));
    if !matches_expected {
        return Ok(Displaced::Changed(displaced.to_path_buf(), *displaced_stat));
    }
    if displaced_stat.is_regular()
        && let Some(hash) = local_hash
        && wants_hash(&hash)
    {
        let _ = std::fs::create_dir_all(parked);
        std::fs::rename(displaced, parked_path(parked, &hash))?;
        return Ok(Displaced::Parked(hash));
    }
    let _ = std::fs::remove_file(displaced);
    Ok(Displaced::Removed)
}

pub enum DeleteOutcome {
    Parked(ContentHash),
    Gone,
    Removed,
    Changed(PathBuf),
}

pub fn commit_delete(
    root: &Path,
    rel: &RelativePath,
    expected_sig: Option<FileSignature>,
    hash: Option<ContentHash>,
    wants_hash: &dyn Fn(&ContentHash) -> bool,
) -> io::Result<DeleteOutcome> {
    check_ancestors(root, rel).map_err(io::Error::other)?;
    let target = root.join(rel.as_str());
    match lstat(&target) {
        Ok(stat) if stat.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target is a directory",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DeleteOutcome::Gone),
        Err(e) => return Err(e),
    }
    let tmp = root.join(".synche/tmp");
    std::fs::create_dir_all(&tmp)?;
    let stem = format!("{}.{}.del", path_key(rel), unique_stamp());
    let held = displaced_path(&tmp.join(&stem));
    let sidecar = tmp.join(format!("{stem}{ORIGIN_SUFFIX}"));
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&sidecar)?;
        file.write_all(rel.as_str().as_bytes())?;
        file.sync_all()?;
    }
    let _ = fsync_dir(&tmp);
    match std::fs::rename(&target, &held) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&sidecar);
            return Ok(DeleteOutcome::Gone);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&sidecar);
            return Err(e);
        }
    }
    let _ = fsync_dir(&tmp);
    let stat = lstat(&held)?;
    if stat.is_dir() {
        let _ = rename_noreplace(&held, &target);
        let _ = std::fs::remove_file(&sidecar);
        let _ = fsync_dir(&tmp);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target is a directory",
        ));
    }
    let validated = match expected_sig {
        Some(sig) => sig_matches_stat(&sig, &stat),
        None => {
            stat.is_regular()
                && hash.is_some_and(|expected| {
                    crate::util::hash::compute_hash_blocking(&held)
                        .is_ok_and(|hashed| hashed.hash == expected)
                })
        }
    };
    if !validated {
        if let Some(dir) = target.parent() {
            fsync_dir(dir)?;
        }
        return Ok(DeleteOutcome::Changed(held));
    }
    let outcome = match hash {
        Some(hash) if wants_hash(&hash) && stat.is_regular() => {
            let parked = root.join(".synche/tmp/parked");
            std::fs::create_dir_all(&parked)?;
            std::fs::rename(&held, parked_path(&parked, &hash))?;
            let _ = fsync_dir(&parked);
            let _ = std::fs::remove_file(&sidecar);
            DeleteOutcome::Parked(hash)
        }
        _ => {
            std::fs::remove_file(&held)?;
            let _ = std::fs::remove_file(&sidecar);
            DeleteOutcome::Removed
        }
    };
    if let Some(dir) = target.parent() {
        fsync_dir(dir)?;
    }
    Ok(outcome)
}

fn unique_stamp() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{nanos}-{n}")
}

pub fn create_dir(root: &Path, rel: &RelativePath) -> io::Result<()> {
    std::fs::create_dir(root.join(rel.as_str()))
}

pub fn stage_symlink(tmp: &Path, name: &str, target_str: &str) -> io::Result<PathBuf> {
    #[cfg(not(unix))]
    {
        let _ = (tmp, name, target_str);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks unsupported",
        ))
    }
    #[cfg(unix)]
    {
        let staged = tmp.join(format!("{name}{PART_SUFFIX}.link"));
        let _ = std::fs::remove_file(&staged);
        std::os::unix::fs::symlink(target_str, &staged)?;
        Ok(staged)
    }
}

#[derive(Debug)]
pub struct CopyNameError;

pub async fn materialize_copy(
    root: PathBuf,
    loser: FileInfo,
    local_content: Option<PathBuf>,
) -> Result<Option<RelativePath>, CopyNameError> {
    tokio::task::spawn_blocking(move || {
        materialize_copy_blocking(&root, &loser, local_content.as_deref())
    })
    .await
    .map_err(|_| CopyNameError)?
}

fn materialize_copy_blocking(
    root: &Path,
    loser: &FileInfo,
    local_content: Option<&Path>,
) -> Result<Option<RelativePath>, CopyNameError> {
    let Some(hash) = loser.hash else {
        return Err(CopyNameError);
    };
    let origin = &loser.path;
    check_ancestors(root, origin).map_err(|_| CopyNameError)?;
    for n in candidate_ns() {
        let candidate = origin
            .conflict_file_name(loser.mtime_ns, &loser.modified_by, &hash, n)
            .map_err(|_| CopyNameError)?;
        let candidate_abs = root.join(candidate.as_str());
        match local_content {
            Some(source) => {
                let staged = root
                    .join(".synche/tmp")
                    .join(format!("{}.copy", path_key(&candidate)));
                match copy_through(source, &staged, &candidate_abs, &hash) {
                    Ok(()) => return Ok(Some(candidate)),
                    Err(error) => {
                        let _ = std::fs::remove_file(&staged);
                        if existing_matches(&candidate_abs, &hash) {
                            return Ok(Some(candidate));
                        }
                        if error.kind() != io::ErrorKind::AlreadyExists {
                            return Err(CopyNameError);
                        }
                    }
                }
            }
            None => {
                if !candidate_abs.exists() {
                    return Ok(Some(candidate));
                }
                if existing_matches(&candidate_abs, &hash) {
                    return Ok(Some(candidate));
                }
            }
        }
    }
    Err(CopyNameError)
}

pub fn symlink_copy_hash(target: &str) -> ContentHash {
    *blake3::hash(target.as_bytes()).as_bytes()
}

pub fn materialize_symlink_copy(
    root: &Path,
    loser: &FileInfo,
) -> Result<RelativePath, CopyNameError> {
    #[cfg(not(unix))]
    {
        let _ = (root, loser);
        Err(CopyNameError)
    }
    #[cfg(unix)]
    {
        let target = loser.symlink_target.as_deref().ok_or(CopyNameError)?;
        check_ancestors(root, &loser.path).map_err(|_| CopyNameError)?;
        let hash = symlink_copy_hash(target);
        for n in candidate_ns() {
            let candidate = loser
                .path
                .conflict_file_name(loser.mtime_ns, &loser.modified_by, &hash, n)
                .map_err(|_| CopyNameError)?;
            let candidate_abs = root.join(candidate.as_str());
            match std::os::unix::fs::symlink(target, &candidate_abs) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if std::fs::read_link(&candidate_abs)
                        .is_ok_and(|existing| existing.to_string_lossy() == target)
                    {
                        return Ok(candidate);
                    }
                }
                Err(_) => return Err(CopyNameError),
            }
        }
        Err(CopyNameError)
    }
}

pub fn quarantine_displaced(
    root: &Path,
    displaced: &Path,
    origin: &RelativePath,
) -> Option<PathBuf> {
    quarantine_under(
        &root.join(".synche/displaced"),
        displaced,
        &path_key(origin),
    )
}

fn quarantine_under(dir: &Path, displaced: &Path, key: &str) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut n = 0u32;
    loop {
        let target = dir.join(format!("{key}.{stamp}.{n}"));
        if std::fs::symlink_metadata(&target).is_err() {
            return rename_noreplace(displaced, &target).ok().map(|()| target);
        }
        n += 1;
        if n > 1000 {
            return None;
        }
    }
}

fn candidate_ns() -> impl Iterator<Item = Option<u32>> {
    std::iter::once(None).chain((2u32..=COPY_N_MAX).map(Some))
}

fn existing_matches(candidate_abs: &Path, hash: &ContentHash) -> bool {
    matches!(
        crate::util::hash::compute_hash_blocking(candidate_abs),
        Ok(hashed) if hashed.hash == *hash
    )
}

fn park_copy(source: &Path, parked: &Path, hash: &ContentHash) -> io::Result<()> {
    if existing_matches(parked, hash) {
        return Ok(());
    }
    let _ = std::fs::remove_file(parked);
    copy_create_new(source, parked)
}

fn copy_create_new(source: &Path, target: &Path) -> io::Result<()> {
    let mut source_file = std::fs::File::open(source)?;
    let mut target_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    std::io::copy(&mut source_file, &mut target_file)?;
    let meta = source_file.metadata()?;
    target_file.set_permissions(meta.permissions())?;
    target_file.set_modified(meta.modified()?)?;
    target_file.sync_all()
}

fn copy_through(source: &Path, staged: &Path, target: &Path, hash: &ContentHash) -> io::Result<()> {
    if let Some(tmp) = staged.parent() {
        std::fs::create_dir_all(tmp)?;
    }
    let _ = std::fs::remove_file(staged);
    copy_create_new(source, staged)?;
    if !existing_matches(staged, hash) {
        return Err(io::Error::other("content changed while being copied"));
    }
    rename_noreplace(staged, target)?;
    if let Some(parent) = target.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

fn wanted_hashes(needs: &NeedMap) -> HashSet<String> {
    needs
        .values()
        .filter_map(|need| need.row.target.hash.as_ref().map(hash_hex))
        .collect()
}

pub fn sweep_tmp(tmp: &Path, parked: &Path, needs: &NeedMap) -> io::Result<()> {
    let _ = std::fs::create_dir_all(tmp);
    let _ = std::fs::create_dir_all(parked);
    let wanted = wanted_hashes(needs);
    let wanted_keys: HashSet<String> = needs.keys().map(path_key).collect();
    let root = tmp
        .parent()
        .and_then(|synche| synche.parent())
        .map(Path::to_path_buf);
    for entry in std::fs::read_dir(tmp)? {
        let entry = entry?;
        if entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(stem) = displaced_stem(&name) {
            sweep_displaced(root.as_deref(), tmp, &entry.path(), stem);
            continue;
        }
        if let Some(stem) = name.strip_suffix(ORIGIN_SUFFIX) {
            let held = displaced_path(&tmp.join(stem));
            if !held.exists() {
                let _ = std::fs::remove_file(entry.path());
            }
            continue;
        }
        let part = name.strip_suffix(LINK_SUFFIX).unwrap_or(&name);
        if let Some(stem) = part.strip_suffix(PART_SUFFIX)
            && stem
                .split_once('.')
                .is_some_and(|(key, _)| wanted_keys.contains(key))
        {
            continue;
        }
        let _ = std::fs::remove_file(entry.path());
    }
    for entry in std::fs::read_dir(parked)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !wanted.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn displaced_stem(name: &str) -> Option<&str> {
    if let Some(stem) = name.strip_suffix(DISPLACED_SUFFIX) {
        return Some(stem);
    }
    let dot = name.rfind('.')?;
    let (stem, index) = name.split_at(dot);
    let n = &index[1..];
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.strip_suffix(DISPLACED_SUFFIX)
}

fn sweep_displaced(root: Option<&Path>, tmp: &Path, held: &Path, stem: &str) {
    let sidecar = tmp.join(format!("{stem}{ORIGIN_SUFFIX}"));
    let origin = std::fs::read_to_string(&sidecar)
        .ok()
        .and_then(|text| RelativePath::try_new(&text).ok());
    if let Some(origin) = origin.as_ref()
        && let Some(root) = root
        && restore_displaced(root, held, origin)
    {
        let _ = std::fs::remove_file(&sidecar);
        return;
    }
    let kept = root.and_then(|folder| quarantine_under(&folder.join(DISPLACED_DIR), held, stem));
    let quarantined = kept.is_some();
    match kept {
        Some(path) => tracing::warn!("quarantined displaced content at {}", path.display()),
        None => tracing::warn!(
            "displaced content {} could not be quarantined",
            held.display()
        ),
    }
    if quarantined {
        let _ = std::fs::remove_file(&sidecar);
    }
}

fn restore_displaced(root: &Path, held: &Path, origin: &RelativePath) -> bool {
    if check_ancestors(root, origin).is_err() {
        return false;
    }
    let target = root.join(origin.as_str());
    if std::fs::symlink_metadata(&target).is_ok() {
        return false;
    }
    if rename_noreplace(held, &target).is_err() {
        return false;
    }
    if let Some(dir) = target.parent() {
        let _ = fsync_dir(dir);
    }
    true
}

pub fn sweep_parked_after_rescan(parked: &Path, needs: &NeedMap) -> io::Result<()> {
    if !parked.is_dir() {
        return Ok(());
    }
    let wanted = wanted_hashes(needs);
    for entry in std::fs::read_dir(parked)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !wanted.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}
