#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(super) use unix::{Endpoint, Listener, Stream, connect, terminate};
#[cfg(unix)]
pub use unix::{HELPER_FILE, current_binary, install_helper, socket_path};
#[cfg(windows)]
pub(super) use windows::{Endpoint, Listener, Stream, connect, terminate};
#[cfg(windows)]
pub use windows::{HELPER_FILE, current_binary, install_helper, socket_path};
