#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::config::{BrokerConfig, QuicConfig, StorageBackend, StorageConfig};
use mqtt5::broker::MqttBroker;
use mqtt5::{ConnectOptions, MqttClient};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

const ANSWER_DELAY: Duration = Duration::from_millis(1000);

async fn quic_broker() -> (
    SocketAddr,
    Vec<u8>,
    tokio::task::JoinHandle<()>,
    tempfile::TempDir,
) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("cert.pem"), generated.cert.pem()).unwrap();
    std::fs::write(
        dir.path().join("key.pem"),
        generated.signing_key.serialize_pem(),
    )
    .unwrap();
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
        .with_quic(
            QuicConfig::new(dir.path().join("cert.pem"), dir.path().join("key.pem"))
                .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap()),
        );
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let quic = broker.quic_local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    let running = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&v| v).await.unwrap();
    (quic, generated.cert.pem().into_bytes(), running, dir)
}

async fn relay(
    front: UdpSocket,
    target: SocketAddr,
    delay: Duration,
    open: Arc<AtomicBool>,
    forwarded: Arc<AtomicUsize>,
) {
    let front = Arc::new(front);
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    back.connect(target).await.unwrap();
    let peer: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    {
        let front = front.clone();
        let back = back.clone();
        let peer = peer.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65535];
            while let Ok(len) = back.recv(&mut buf).await {
                let datagram = buf[..len].to_vec();
                let front = front.clone();
                let to = *peer.lock().await;
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    if let Some(to) = to {
                        let _ = front.send_to(&datagram, to).await;
                    }
                });
            }
        });
    }
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        while let Ok((len, from)) = front.recv_from(&mut buf).await {
            if !open.load(Ordering::SeqCst) {
                continue;
            }
            forwarded.fetch_add(1, Ordering::SeqCst);
            *peer.lock().await = Some(from);
            let _ = back.send(&buf[..len]).await;
        }
    });
}

struct Outcome {
    disconnected: Option<mqtt5::Result<()>>,
    connected: mqtt5::Result<()>,
    still_connected: bool,
    through_second_address: usize,
}

async fn run(drop_disconnect: bool) -> Outcome {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let (quic, cert, running, dir) = quic_broker().await;
    let slow_front = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = slow_front.local_addr().unwrap().port();
    let gated_front = UdpSocket::bind(("::1", port)).await.unwrap();
    relay(
        slow_front,
        quic,
        ANSWER_DELAY,
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let gate = Arc::new(AtomicBool::new(false));
    let through_second = Arc::new(AtomicUsize::new(0));
    relay(
        gated_front,
        quic,
        Duration::ZERO,
        gate.clone(),
        through_second.clone(),
    )
    .await;

    let client = MqttClient::with_options(
        ConnectOptions::new("dropped-disconnect-multi-address").with_automatic_reconnect(false),
    );
    client
        .set_tls_config(None, None, Some(cert))
        .await
        .expect("test CA loads");
    client
        .set_quic_connect_timeout(Duration::from_secs(8))
        .await;
    client.set_quic_server_name("localhost", "localhost").await;
    let connecting = client.clone();
    let url = format!("quics://localhost:{port}");
    let connect = tokio::spawn(async move { connecting.connect(&url).await });
    tokio::time::sleep(ANSWER_DELAY + ANSWER_DELAY / 2).await;

    let disconnecting = {
        let client = client.clone();
        tokio::spawn(async move { client.disconnect().await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let disconnected = if drop_disconnect {
        disconnecting.abort();
        let aborted = disconnecting.await;
        assert!(
            aborted
                .as_ref()
                .is_err_and(tokio::task::JoinError::is_cancelled),
            "the disconnect finished before it was dropped: {aborted:?}"
        );
        None
    } else {
        Some(disconnecting.await.unwrap())
    };
    gate.store(true, Ordering::SeqCst);

    let connected = tokio::time::timeout(Duration::from_secs(15), connect)
        .await
        .unwrap()
        .unwrap();
    let still_connected = client.is_connected().await;
    running.abort();
    drop(dir);
    Outcome {
        disconnected,
        connected,
        still_connected,
        through_second_address: through_second.load(Ordering::SeqCst),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_disconnect_that_stopped_a_connect_keeps_it_from_trying_the_next_address() {
    let outcome = run(true).await;
    assert!(
        outcome.connected.is_err() && !outcome.still_connected,
        "a connect whose CONNACK wait was stopped by a polled disconnect returned {:?}, connected={}, datagrams through the second address={}",
        outcome.connected,
        outcome.still_connected,
        outcome.through_second_address
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_an_awaited_disconnect_leaves_the_connect_failed() {
    let outcome = run(false).await;
    assert!(
        outcome.connected.is_err()
            && !outcome.still_connected
            && outcome.through_second_address == 0,
        "disconnect {:?}, connect {:?}, connected={}, datagrams through the second address={}",
        outcome.disconnected,
        outcome.connected,
        outcome.still_connected,
        outcome.through_second_address
    );
}
