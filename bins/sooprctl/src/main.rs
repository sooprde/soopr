#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "sooprctl", version, about = "CLI controller for sooprwm")]
struct Cli {
    /// Emit machine-readable JSON output (Milestone 3a IPC client).
    #[arg(short = 'j', long = "json")]
    json: bool,
}

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    let defaults = soopr_ipc::ThemeGpuUniforms::default();
    let _cfg = soopr_config::SooprConfig::default();

    tracing::info!(
        json = cli.json,
        default_theme = %defaults.theme_name,
        "sooprctl Milestone 0 bootstrap binary ready (full IPC commands arrive in M3a)"
    );
}
