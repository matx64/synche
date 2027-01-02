mod cli;
mod installer;

use clap::Parser;
use std::time::Duration;
use synche::git::service::helper;

const EXIT_TIMEOUT: Duration = Duration::from_millis(200);

fn main() {
    if std::env::args_os()
        .next()
        .is_some_and(|argv0| helper::invoked_as_helper(argv0.as_ref()))
    {
        std::process::exit(helper::main());
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("synche: {error}");
            std::process::exit(1);
        }
    };
    runtime.block_on(run());
    runtime.shutdown_timeout(EXIT_TIMEOUT);
}

async fn run() {
    let args = cli::Cli::parse();
    let outcome = match &args.command {
        Some(cli::Command::Update | cli::Command::Uninstall) if args.config_dir.is_some() => {
            Err("--config-dir does not apply to update and uninstall".to_string())
        }
        Some(cli::Command::Open { paste }) => cli::run_open(&args, *paste).await,
        Some(cli::Command::Share { path, devices }) => cli::run_share(&args, path, devices).await,
        Some(cli::Command::ResetIdentity) => cli::run_reset_identity(&args).await,
        Some(cli::Command::Update) => installer::update(),
        Some(cli::Command::Uninstall) => installer::uninstall(),
        None => start(&args).await,
    };
    if let Err(message) = outcome {
        eprintln!("synche: {message}");
        std::process::exit(1);
    }
}

async fn start(args: &cli::Cli) -> Result<(), String> {
    let dirs = match &args.config_dir {
        Some(path) => synche::util::dirs::SyncheDirs::rooted_at(path).map_err(|e| e.to_string())?,
        None => synche::util::dirs::SyncheDirs::from_os().map_err(|e| e.to_string())?,
    };
    let _log_guards = synche::util::logging::init(dirs.log_dir()).map_err(|e| e.to_string())?;
    tracing::info!("Synche v{}", env!("CARGO_PKG_VERSION"));
    synche::supervisor::run(dirs, args.ports())
        .await
        .map_err(|e| e.to_string())
}
