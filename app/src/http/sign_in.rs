use super::auth::TICKET_TTL_MS;
use std::ffi::OsStr;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const OPENER_GRACE: Duration = Duration::from_secs(3);
const OPENER_POLL: Duration = Duration::from_millis(50);
const STALE_PAGE: Duration = Duration::from_millis(2 * TICKET_TTL_MS.unsigned_abs());

pub fn browser_addr(bound: SocketAddr) -> SocketAddr {
    let ip = match bound.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, bound.port())
}

pub fn page_dir(data_dir: &Path) -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|root| PathBuf::from(root).join("synche"))
        .unwrap_or_else(|| data_dir.join("open"))
}

pub fn page(addr: SocketAddr, ticket: &str) -> String {
    format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Synche</title></head>
<body><p>Signing in to Synche&hellip;</p>
<form method="POST" action="http://{addr}/auth" id="f"><input type="hidden" name="ticket" value="{ticket}"></form>
<script>document.getElementById('f').submit()</script>
</body></html>
"#
    )
}

pub fn write_page(dir: &Path, html: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut tag = [0u8; 8];
    getrandom::fill(&mut tag).map_err(|e| e.to_string())?;
    let path = dir.join(format!("open-{:016x}.html", u64::from_be_bytes(tag)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        options.mode(0o600);
    }
    remove_stale_pages(dir);
    let mut file = options.open(&path).map_err(|e| e.to_string())?;
    file.write_all(html.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(path)
}

fn remove_stale_pages(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|time| time.elapsed().is_ok_and(|age| age > STALE_PAGE));
        if stale && name.starts_with("open-") && name.ends_with(".html") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub fn open_in_browser(target: impl AsRef<OsStr>) -> Result<(), String> {
    launch(opener(target.as_ref())?)
}

#[cfg(target_os = "linux")]
pub fn open_from_service(target: &str) -> Result<(), String> {
    let mut command = Command::new("systemd-run");
    command
        .args(["--user", "--quiet", "--collect", "--wait"])
        .args(["--property=KillMode=process", "xdg-open", target]);
    launch(command).or_else(|_| open_in_browser(target))
}

#[cfg(not(target_os = "linux"))]
pub fn open_from_service(target: &str) -> Result<(), String> {
    open_in_browser(target)
}

fn launch(mut command: Command) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let child = command.spawn().map_err(|e| e.to_string())?;
    wait_briefly(child)
}

fn wait_briefly(mut child: Child) -> Result<(), String> {
    let deadline = Instant::now() + OPENER_GRACE;
    while Instant::now() < deadline {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(format!("the browser opener failed ({status})")),
            None => std::thread::sleep(OPENER_POLL),
        }
    }
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(target_os = "windows")]
fn opener(target: &OsStr) -> Result<Command, String> {
    let mut command = Command::new("cmd");
    command.args(["/C", "start", ""]).arg(target);
    Ok(command)
}

#[cfg(target_os = "macos")]
fn opener(target: &OsStr) -> Result<Command, String> {
    let mut command = Command::new("open");
    command.arg(target);
    Ok(command)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn opener(target: &OsStr) -> Result<Command, String> {
    let desktop = ["DISPLAY", "WAYLAND_DISPLAY", "BROWSER"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    if !desktop {
        return Err("there is no desktop session".to_string());
    }
    let mut command = Command::new("xdg-open");
    command.arg(target);
    Ok(command)
}

pub fn command_line(subcommand: &str) -> String {
    let mut args = std::env::args_os().map(|arg| arg.to_string_lossy().into_owned());
    let program = args.next().unwrap_or_else(|| "synche".to_string());
    let program = if on_path(Path::new(&program)) {
        "synche".to_string()
    } else {
        program
    };
    let call = if cfg!(windows) && program.contains(' ') {
        "& "
    } else {
        ""
    };
    let words: Vec<String> = std::iter::once(program).chain(args).map(quoted).collect();
    format!("{call}{} {subcommand}", words.join(" "))
}

fn quoted(word: String) -> String {
    if word.contains(' ') {
        format!("\"{word}\"")
    } else {
        word
    }
}

fn on_path(program: &Path) -> bool {
    let Ok(running) = std::env::current_exe().and_then(|exe| exe.canonicalize()) else {
        return false;
    };
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    program.file_stem().is_some_and(|stem| stem == "synche")
        && std::env::split_paths(&path)
            .map(|dir| dir.join(format!("synche{}", std::env::consts::EXE_SUFFIX)))
            .find(|candidate| candidate.is_file())
            .is_some_and(|found| found.canonicalize().is_ok_and(|found| found == running))
}
