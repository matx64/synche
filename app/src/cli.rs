use crate::domain::{HttpOverrides, PortOverrides};
use clap::Parser;
use std::{net::IpAddr, path::PathBuf};

/// Command-line arguments for the `synche` binary.
///
/// `--version` and `--help` are provided automatically by clap; `--version`
/// prints the crate version (`CARGO_PKG_VERSION`), the single source of truth.
///
/// Port flags override the optional `[ports]` block in `config.toml`, which in
/// turn overrides the built-in defaults (precedence CLI > config > default).
#[derive(Parser, Debug)]
#[command(
    name = "synche",
    version,
    about = "Local-network peer-to-peer file sync",
    long_about = None,
)]
pub struct Cli {
    /// Root directory for all Synche state (config, data, logs); overrides the
    /// OS-default directories. Lets two instances run side-by-side on one host.
    #[arg(long, value_name = "PATH")]
    pub config_dir: Option<PathBuf>,

    /// Port for the web GUI / HTTP API (default 42880).
    #[arg(long, value_name = "PORT")]
    pub http_port: Option<u16>,

    /// Port advertised for mDNS presence/discovery (default 42881).
    #[arg(long, value_name = "PORT")]
    pub presence_port: Option<u16>,

    /// TCP port for peer transport — handshakes, metadata, transfers (default 42882).
    #[arg(long, value_name = "PORT")]
    pub transport_port: Option<u16>,

    /// IP address the web GUI / HTTP API binds to (default 127.0.0.1). Use e.g.
    /// 0.0.0.0 to expose the GUI on the LAN — the API has no authentication.
    #[arg(long, value_name = "IP")]
    pub http_bind: Option<IpAddr>,
}

impl Cli {
    /// Collects the three port flags into a [`PortOverrides`]. Unset flags stay
    /// `None` so they fall back to config and then defaults.
    pub fn port_overrides(&self) -> PortOverrides {
        PortOverrides {
            http: self.http_port,
            presence: self.presence_port,
            transport: self.transport_port,
        }
    }

    /// Collects the HTTP bind flag into an [`HttpOverrides`]. Unset flags stay
    /// `None` so they fall back to config and then defaults.
    pub fn http_overrides(&self) -> HttpOverrides {
        HttpOverrides {
            bind: self.http_bind,
        }
    }
}
