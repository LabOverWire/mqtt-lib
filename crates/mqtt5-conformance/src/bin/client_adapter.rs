#![warn(clippy::pedantic)]

use tokio::io::BufReader;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    mqtt5_conformance::client_adapter::serve_mqtt5_adapter(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}
