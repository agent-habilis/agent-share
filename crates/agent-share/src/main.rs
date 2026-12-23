//! Thin binary shim. All CLI logic lives in the library
//! ([`agent_share::run_cli`]); `main` owns only process-level concerns the
//! library must not: tracing init and the client identity.

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    habilis_network::set_client_identity(habilis_network::ClientIdentity::new(
        "agent-share",
        env!("CARGO_PKG_VERSION"),
    )?);
    agent_share::run_cli().await
}
