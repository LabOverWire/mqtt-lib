#![cfg(feature = "broker")]

use mqtt5::{ConnectOptions, MqttClient, WillMessage};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

fn certs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_certs")
}

async fn silent_tls_server() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let chain = CertificateDer::pem_file_iter(certs().join("server.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(certs().join("server.key")).unwrap();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handshakes = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&handshakes);
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            if let Ok(tls) = acceptor.accept(stream).await {
                counting.fetch_add(1, Ordering::SeqCst);
                held.push(tls);
            }
        }
    });
    (addr, handshakes, server)
}

fn will_of(size: usize) -> WillMessage {
    let mut will = WillMessage::new("tls-buffered-tail/will", b"gone".to_vec());
    let full = size / 60_000;
    let rest = size % 60_000;
    let mut properties: Vec<(String, String)> = (0..full)
        .map(|i| (format!("k{i}"), "v".repeat(60_000)))
        .collect();
    properties.push(("rest".to_string(), "v".repeat(rest)));
    will.properties.user_properties = properties;
    will
}

async fn disconnect_time(size: usize) -> (Duration, String) {
    let (addr, handshakes, server) = silent_tls_server().await;
    let client = MqttClient::with_options(
        ConnectOptions::new("tls-buffered-tail")
            .with_automatic_reconnect(false)
            .with_connect_packet_timeout(Duration::from_secs(3))
            .with_will(will_of(size)),
    );
    client
        .set_tls_config(
            None,
            None,
            Some(std::fs::read(certs().join("ca.pem")).unwrap()),
        )
        .await
        .unwrap();
    let connecting = client.clone();
    let url = format!("mqtts://localhost:{}", addr.port());
    let connect = tokio::spawn(async move { connecting.connect(&url).await });
    while handshakes.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let disconnected = client.disconnect().await;
    let took = started.elapsed();
    let connected = connect.await.unwrap();
    server.abort();
    (
        took,
        format!("disconnect {disconnected:?}, connect {connected:?}"),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tls_disconnect_is_prompt_when_the_connect_ends_in_rustls_buffer() {
    let mut slow = Vec::new();
    let mut size = 760_000;
    while size <= 960_000 {
        let (took, outcome) = disconnect_time(size).await;
        tracing::info!(size, ?took, %outcome, "connect size");
        if took > Duration::from_secs(1) {
            slow.push((size, took, outcome));
        }
        size += 20_000;
    }
    assert!(slow.is_empty(), "slow disconnects: {slow:?}");
}
