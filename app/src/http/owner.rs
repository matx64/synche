use axum::{
    extract::connect_info::Connected,
    http::{HeaderMap, header},
    serve::IncomingStream,
};
use std::net::{IpAddr, SocketAddr};
use tokio::net::TcpListener;

pub type OwnerCheck = fn(Connection) -> bool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connection {
    pub client: SocketAddr,
    pub server: Option<SocketAddr>,
}

impl Connected<IncomingStream<'_, TcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self {
            client: canonical(*stream.remote_addr()),
            server: stream.io().local_addr().ok().map(canonical),
        }
    }
}

fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

pub async fn request_allowed(
    check: OwnerCheck,
    connection: Option<Connection>,
    headers: &HeaderMap,
) -> bool {
    let Some(connection) = connection else {
        return false;
    };
    let on_this_machine = connection.server.is_some_and(|server| {
        same_host(connection.client.ip(), server.ip()) && addressed_to(headers, server)
    });
    on_this_machine
        && tokio::task::spawn_blocking(move || check(connection))
            .await
            .unwrap_or(false)
}

pub fn check_for(bound: SocketAddr) -> OwnerCheck {
    if cfg!(windows) && bound.ip().is_unspecified() {
        |_| false
    } else {
        is_same_user
    }
}

fn same_host(client: IpAddr, server: IpAddr) -> bool {
    client == server || (client.is_loopback() && server.is_loopback())
}

fn addressed_to(headers: &HeaderMap, server: SocketAddr) -> bool {
    let text = |name| headers.get(name).map(|value| value.to_str().unwrap_or(""));
    let is_server = |authority: &str| authority.parse() == Ok(server);
    let origin = text(header::ORIGIN).or_else(|| text(header::REFERER));
    let relayed =
        headers.contains_key(header::FORWARDED) || headers.contains_key("x-forwarded-for");
    !relayed
        && text(header::HOST).is_some_and(is_server)
        && origin.is_none_or(|origin| {
            origin
                .strip_prefix("http://")
                .and_then(|rest| rest.split('/').next())
                .is_some_and(is_server)
        })
}

#[cfg(target_os = "linux")]
pub fn is_same_user(connection: Connection) -> bool {
    let own = unsafe { libc::geteuid() };
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|table| std::fs::read_to_string(table).ok())
        .find_map(|table| client_uid(&table, connection))
        == Some(own)
}

#[cfg(target_os = "linux")]
pub(crate) fn client_uid(table: &str, connection: Connection) -> Option<u32> {
    const ESTABLISHED: &str = "01";
    table.lines().skip(1).find_map(|line| {
        let mut fields = line.split_ascii_whitespace().skip(1);
        let local = proc_addr(fields.next()?)?;
        let remote = proc_addr(fields.next()?)?;
        let established = fields.next()? == ESTABLISHED;
        let uid = fields.nth(3)?.parse().ok()?;
        (established && local == connection.client && Some(remote) == connection.server)
            .then_some(uid)
    })
}

#[cfg(target_os = "linux")]
fn proc_addr(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let mut bytes = Vec::with_capacity(16);
    for word in ip.as_bytes().chunks(8) {
        let word = u32::from_str_radix(std::str::from_utf8(word).ok()?, 16).ok()?;
        bytes.extend(word.to_ne_bytes());
    }
    let ip = match bytes.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
        _ => IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
    };
    Some(canonical(SocketAddr::new(
        ip,
        u16::from_str_radix(port, 16).ok()?,
    )))
}

#[cfg(target_os = "macos")]
pub fn is_same_user(connection: Connection) -> bool {
    let Some(server) = connection.server else {
        return false;
    };
    let own = unsafe { libc::geteuid() };
    let Ok(output) = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-sTCP:ESTABLISHED", "-Fn", "-u"])
        .arg(own.to_string())
        .arg(format!("-iTCP:{}", connection.client.port()))
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        line.strip_prefix('n')
            .and_then(|pair| pair.split_once("->"))
            .is_some_and(|(local, remote)| {
                local.parse().map(canonical) == Ok(connection.client)
                    && remote.parse().map(canonical) == Ok(server)
            })
    })
}

#[cfg(windows)]
pub use windows::is_same_user;

#[cfg(windows)]
mod windows {
    use super::{Connection, canonical};
    use std::net::{IpAddr, SocketAddr};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
        TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const TABLE_ATTEMPTS: usize = 4;

    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn is_same_user(connection: Connection) -> bool {
        let Some(client) = client_pid(connection)
            .and_then(open_process)
            .and_then(|process| token_user(process.0))
        else {
            return false;
        };
        let Some(own) = token_user(unsafe { GetCurrentProcess() }) else {
            return false;
        };
        unsafe { EqualSid(sid(&client), sid(&own)) != 0 }
    }

    fn client_pid(connection: Connection) -> Option<u32> {
        let v4 = rows::<MIB_TCPROW_OWNER_PID>(AF_INET.into())
            .into_iter()
            .map(|row| {
                (
                    row.dwState,
                    addr(row.dwLocalAddr.to_ne_bytes(), row.dwLocalPort),
                    addr(row.dwRemoteAddr.to_ne_bytes(), row.dwRemotePort),
                    row.dwOwningPid,
                )
            });
        let v6 = rows::<MIB_TCP6ROW_OWNER_PID>(AF_INET6.into())
            .into_iter()
            .map(|row| {
                (
                    row.dwState,
                    addr(row.ucLocalAddr, row.dwLocalPort),
                    addr(row.ucRemoteAddr, row.dwRemotePort),
                    row.dwOwningPid,
                )
            });
        v4.chain(v6)
            .find(|(state, local, remote, _)| {
                i32::try_from(*state) == Ok(MIB_TCP_STATE_ESTAB)
                    && *local == connection.client
                    && Some(*remote) == connection.server
            })
            .map(|(_, _, _, pid)| pid)
    }

    fn addr(ip: impl Into<IpAddr>, port: u32) -> SocketAddr {
        let [high, low, _, _] = port.to_ne_bytes();
        canonical(SocketAddr::new(ip.into(), u16::from_be_bytes([high, low])))
    }

    fn rows<Row: Copy>(family: u32) -> Vec<Row> {
        let mut size = 0u32;
        let mut table: Vec<u32> = Vec::new();
        for _ in 0..TABLE_ATTEMPTS {
            let target = if table.is_empty() {
                null_mut()
            } else {
                table.as_mut_ptr().cast()
            };
            let status = unsafe {
                GetExtendedTcpTable(
                    target,
                    &mut size,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_CONNECTIONS,
                    0,
                )
            };
            if status == NO_ERROR && !table.is_empty() {
                let room = (table.len() - 1) * size_of::<u32>() / size_of::<Row>();
                let count = (table[0] as usize).min(room);
                let first = table[1..].as_ptr().cast::<Row>();
                return (0..count)
                    .map(|index| unsafe { first.add(index).read_unaligned() })
                    .collect();
            }
            size += 1024;
            table = vec![0; (size as usize).div_ceil(size_of::<u32>())];
        }
        Vec::new()
    }

    fn open_process(pid: u32) -> Option<Owned> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        (!process.is_null()).then_some(Owned(process))
    }

    fn token_user(process: HANDLE) -> Option<Vec<u64>> {
        let mut token: HANDLE = null_mut();
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return None;
        }
        let token = Owned(token);
        let mut size = 0u32;
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size) };
        let mut user = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
        if (size as usize) < size_of::<TOKEN_USER>() {
            return None;
        }
        let read = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                user.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        };
        (read != 0).then_some(user)
    }

    fn sid(user: &[u64]) -> *mut core::ffi::c_void {
        unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn is_same_user(_: Connection) -> bool {
    false
}
