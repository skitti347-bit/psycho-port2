use anyhow::Result;
use clap::Parser;

/// Memory-first compatibility layer for an Xbox Series title.
#[derive(Parser, Debug)]
#[command(name = "psycho-port2", version, about)]
struct Args {
    /// Directory containing game_scarlett_master.exe
    #[arg(long, env = "PSYCHO_GAME_DIR")]
    game_dir: std::path::PathBuf,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let exe = args.game_dir.join(psycho_port2_core::GAME_EXE);
    anyhow::ensure!(
        exe.is_file(),
        "{} not found in {}",
        psycho_port2_core::GAME_EXE,
        args.game_dir.display()
    );

    tracing::info!(
        game_dir = %args.game_dir.display(),
        "psycho-port2 M0: process up, dump found"
    );
    Ok(())
}
