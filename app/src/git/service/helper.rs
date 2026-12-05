use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

pub const HELPER_NAME: &str = "git-remote-synche";
pub const SOCKET_ENV: &str = "SYNCHE_GIT_SOCKET";
pub(super) const ACCEPTED: u8 = 0;
pub(super) const REFUSED: u8 = 1;
const CHUNK: usize = 64 * 1024;

pub fn invoked_as_helper(argv0: &Path) -> bool {
    argv0.file_name().is_some_and(|name| name == HELPER_NAME)
}

pub fn main() -> i32 {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    let Some(url) = args.next().or(first) else {
        eprintln!("synche: {HELPER_NAME} is run by git");
        return 128;
    };
    let Some(socket) = std::env::var_os(SOCKET_ENV).map(PathBuf::from) else {
        eprintln!("synche: {SOCKET_ENV} is not set");
        return 128;
    };
    match run(&url, &socket, io::stdin(), io::stdout().lock()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("synche: {error}");
            128
        }
    }
}

pub fn run(
    url: &str,
    socket: &Path,
    input: impl Read + Send + 'static,
    mut output: impl Write,
) -> io::Result<()> {
    let mut input = BufReader::new(input);
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(());
        }
        match line.trim_end() {
            "" => return Ok(()),
            "capabilities" => {
                output.write_all(b"connect\n\n")?;
                output.flush()?;
            }
            "connect git-upload-pack" => break,
            other => {
                return Err(io::Error::other(format!("unsupported command {other:?}")));
            }
        }
    }
    let mut daemon = UnixStream::connect(socket)?;
    let length = u32::try_from(url.len()).map_err(|_| io::Error::other("url is too long"))?;
    daemon.write_all(&length.to_le_bytes())?;
    daemon.write_all(url.as_bytes())?;
    let mut status = [0u8; 1];
    daemon.read_exact(&mut status)?;
    if status[0] != ACCEPTED {
        let mut reason = String::new();
        daemon.read_to_string(&mut reason)?;
        return Err(io::Error::other(reason));
    }
    output.write_all(b"\n")?;
    output.flush()?;
    let mut upstream = daemon.try_clone()?;
    std::thread::spawn(move || {
        let _ = io::copy(&mut input, &mut upstream);
        let _ = upstream.shutdown(Shutdown::Write);
    });
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let read = daemon.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        output.write_all(&buffer[..read])?;
        output.flush()?;
    }
}
