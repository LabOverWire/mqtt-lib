#![cfg(all(feature = "broker", feature = "transport-websocket"))]
mod common;
use common::cli_helpers::{run_cli_command, run_cli_pub, CliResult};
use common::find_workspace_root;
use mqtt5::broker::config::{
    BrokerConfig, StorageBackend, StorageConfig, TlsConfig as BrokerTlsConfig, WebSocketConfig,
};
use mqtt5::broker::MqttBroker;
use std::net::SocketAddr;

struct WssBroker {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WssBroker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_wss_broker() -> WssBroker {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let workspace_root = find_workspace_root();
    let tls_config = BrokerTlsConfig::new(
        workspace_root.join("test_certs/server.pem"),
        workspace_root.join("test_certs/server.key"),
    )
    .with_require_client_cert(false)
    .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap());

    let ws_tls_config = WebSocketConfig::new()
        .with_bind_addresses(vec!["127.0.0.1:0".parse().unwrap()])
        .with_path("/mqtt".to_string());

    let storage_config = StorageConfig {
        backend: StorageBackend::Memory,
        enable_persistence: true,
        ..Default::default()
    };

    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(storage_config)
        .with_tls(tls_config)
        .with_websocket_tls(ws_tls_config);

    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let wss_port = broker.ws_tls_local_addr().unwrap().port();
    let mut ready = broker.ready_receiver();
    let task = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&up| up).await.unwrap();
    WssBroker {
        url: format!("wss://localhost:{wss_port}/mqtt"),
        task,
    }
}

fn ca_cert() -> String {
    find_workspace_root()
        .join("test_certs/ca.pem")
        .display()
        .to_string()
}

fn assert_succeeded(command: &str, result: &CliResult) {
    assert!(
        result.success,
        "{command} over wss:// with --ca-cert failed\nstdout: {}\nstderr: {}",
        result.stdout, result.stderr
    );
}

#[tokio::test]
async fn pub_uses_ca_cert_for_wss() {
    let broker = start_wss_broker().await;
    let url = &broker.url;
    let ca = ca_cert();

    let result = run_cli_pub(url, "cli/wss/pub", "hello", &["--ca-cert", &ca]).await;

    assert_succeeded("pub", &result);
}

#[tokio::test]
async fn sub_uses_ca_cert_for_wss() {
    let broker = start_wss_broker().await;
    let url = &broker.url;
    let ca = ca_cert();

    let published = run_cli_pub(
        url,
        "cli/wss/sub",
        "retained",
        &["--ca-cert", &ca, "--retain"],
    )
    .await;
    assert_succeeded("pub", &published);

    let result = run_cli_command(&[
        "sub",
        "--url",
        url,
        "--topic",
        "cli/wss/sub",
        "--count",
        "1",
        "--non-interactive",
        "--ca-cert",
        &ca,
    ])
    .await;

    assert_succeeded("sub", &result);
    assert!(
        result.stdout_contains("retained"),
        "stdout: {}",
        result.stdout
    );
}

#[tokio::test]
async fn bench_throughput_uses_ca_cert_for_wss() {
    let broker = start_wss_broker().await;
    let url = &broker.url;
    let ca = ca_cert();

    let result = run_cli_command(&[
        "bench",
        "--url",
        url,
        "--duration",
        "1",
        "--warmup",
        "0",
        "--ca-cert",
        &ca,
    ])
    .await;

    assert_succeeded("bench --mode throughput", &result);
}

#[tokio::test]
async fn bench_connections_uses_ca_cert_for_wss() {
    let broker = start_wss_broker().await;
    let url = &broker.url;
    let ca = ca_cert();

    let result = run_cli_command(&[
        "bench",
        "--mode",
        "connections",
        "--url",
        url,
        "--duration",
        "1",
        "--warmup",
        "0",
        "--concurrency",
        "1",
        "--ca-cert",
        &ca,
    ])
    .await;

    assert_succeeded("bench --mode connections", &result);
    let output: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
    let results = &output["results"];
    assert_eq!(results["failed"], 0, "stderr: {}", result.stderr);
    assert!(
        results["successful"].as_u64().unwrap() > 0,
        "stderr: {}",
        result.stderr
    );
}
