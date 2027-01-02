mod cli;
mod installer;
mod tray;

use clap::Parser;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::time::Duration;
use synche::git::service::helper;
use synche::net::session_types::CloseSignal;
use synche::supervisor::TrayView;
use tokio::runtime::Runtime;
use tokio::sync::watch;

const EXIT_TIMEOUT: Duration = Duration::from_millis(200);
const FAILURE: i32 = 1;

fn main() {
    if std::env::args_os()
        .next()
        .is_some_and(|argv0| helper::invoked_as_helper(argv0.as_ref()))
    {
        std::process::exit(helper::main());
    }
    let args = cli::Cli::parse();
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("synche: {error}");
            std::process::exit(FAILURE);
        }
    };
    if args.command.is_some() {
        std::process::exit(finish(runtime, run(&args)));
    }
    let (views, shown) = watch::channel(None);
    let quit = CloseSignal::default();
    let close_signal = quit.clone();
    let (tray_open, tray_closed) = mpsc::channel::<()>();
    let daemon = std::thread::spawn(move || {
        let code = finish(runtime, start(&args, views, close_signal));
        let _ = tray_closed.recv_timeout(tray::CLOSE_TIMEOUT);
        std::process::exit(code);
    });
    if catch_unwind(AssertUnwindSafe(|| tray::run(shown, quit))).is_err() {
        tracing::warn!("the tray icon stopped");
    }
    drop(tray_open);
    let _ = daemon.join();
    std::process::exit(FAILURE);
}

fn finish(runtime: Runtime, work: impl Future<Output = Result<(), String>>) -> i32 {
    let outcome = catch_unwind(AssertUnwindSafe(|| runtime.block_on(work)));
    runtime.shutdown_timeout(EXIT_TIMEOUT);
    match outcome {
        Ok(Ok(())) => 0,
        Ok(Err(message)) => {
            let _ = writeln!(std::io::stderr(), "synche: {message}");
            FAILURE
        }
        Err(_) => FAILURE,
    }
}

async fn run(args: &cli::Cli) -> Result<(), String> {
    match &args.command {
        Some(cli::Command::Update | cli::Command::Uninstall) if args.config_dir.is_some() => {
            Err("--config-dir does not apply to update and uninstall".to_string())
        }
        Some(cli::Command::Open { paste }) => cli::run_open(args, *paste).await,
        Some(cli::Command::Share { path, devices }) => cli::run_share(args, path, devices).await,
        Some(cli::Command::ResetIdentity) => cli::run_reset_identity(args).await,
        Some(cli::Command::Update) => installer::update(),
        Some(cli::Command::Uninstall) => installer::uninstall(),
        None => Ok(()),
    }
}

async fn start(
    args: &cli::Cli,
    views: watch::Sender<Option<TrayView>>,
    close_signal: CloseSignal,
) -> Result<(), String> {
    let dirs = match &args.config_dir {
        Some(path) => synche::util::dirs::SyncheDirs::rooted_at(path).map_err(|e| e.to_string())?,
        None => synche::util::dirs::SyncheDirs::from_os().map_err(|e| e.to_string())?,
    };
    let _log_guards = synche::util::logging::init(dirs.log_dir()).map_err(|e| e.to_string())?;
    tracing::info!("Synche v{}", env!("CARGO_PKG_VERSION"));
    synche::supervisor::run(dirs, args.ports(), views, close_signal)
        .await
        .map_err(|e| e.to_string())
}
