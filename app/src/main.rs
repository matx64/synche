mod cli;

use clap::Parser;

#[tokio::main]
async fn main() {
    let args = cli::Cli::parse();
    let outcome = match &args.command {
        Some(cli::Command::Open { paste }) => cli::run_open(&args, *paste).await,
        Some(cli::Command::ResetIdentity) => cli::run_reset_identity(&args).await,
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
