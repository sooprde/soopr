#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "sooprtheme",
    version,
    about = "Out-of-process theming daemon for soopr"
)]
struct Cli {}

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let _cli = Cli::parse();
    let polarity = soopr_theme::ThemePolarity::Dark;
    let uniforms = soopr_ipc::ThemeGpuUniforms::default();
    let _cfg = soopr_config::SooprConfig::default();

    tracing::info!(
        ?polarity,
        theme = %uniforms.theme_name,
        "sooprtheme Milestone 0 bootstrap binary ready (full extraction daemon arrives in M6)"
    );
}
