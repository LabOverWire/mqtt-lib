#![cfg(feature = "broker")]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection, BridgeManager};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerConfig, MqttBroker, StorageConfig};
use mqtt5::time::Duration;
use mqtt5::QoS;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Context;

async fn remote_broker() -> SocketAddr {
    let config = BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_storage(StorageConfig::new().with_persistence(false));
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&is_ready| is_ready).await.unwrap();
    addr
}

async fn counting_proxy(upstream: SocketAddr) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let live = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&live);
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            let live = Arc::clone(&counted);
            tokio::spawn(async move {
                let Ok(mut outbound) = tokio::net::TcpStream::connect(upstream).await else {
                    return;
                };
                live.fetch_add(1, Ordering::SeqCst);
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                live.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (addr, live)
}

fn config(name: &str, remote: SocketAddr) -> BridgeConfig {
    let mut config = BridgeConfig::new(name, remote.to_string()).add_topic(
        "t/#",
        BridgeDirection::Both,
        QoS::AtLeastOnce,
    );
    config.client_id = format!("{name}-client");
    config.keepalive = 2;
    config
}

async fn connected_manager(name: &str) -> (Arc<BridgeManager>, Arc<AtomicUsize>) {
    let remote = remote_broker().await;
    let (proxy, live) = counting_proxy(remote).await;
    let manager = Arc::new(BridgeManager::new(Arc::new(MessageRouter::new())));
    manager.add_bridge(config(name, proxy)).unwrap();
    for _ in 0..300 {
        if manager
            .get_bridge_stats(name)
            .await
            .is_some_and(|s| s.connected)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(live.load(Ordering::SeqCst), 1, "bridge never connected");
    (manager, live)
}

async fn live_after_keepalives(live: &AtomicUsize) -> usize {
    for _ in 0..120 {
        if live.load(Ordering::SeqCst) == 0 {
            return 0;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    live.load(Ordering::SeqCst)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_manager_closes_remote_connection() {
    let (manager, live) = connected_manager("dropped").await;
    drop(manager);
    let still = live_after_keepalives(&live).await;
    assert_eq!(
        still, 0,
        "{still} remote connection(s) still open 6s after the manager was dropped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_remove_closes_remote_connection() {
    let (manager, live) = connected_manager("cancelled").await;
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut removing = Box::pin(manager.remove_bridge("cancelled"));
    assert!(removing.as_mut().poll(&mut cx).is_pending());
    drop(removing);
    assert!(manager.list_bridges().is_empty());
    let still = live_after_keepalives(&live).await;
    assert_eq!(
        still, 0,
        "{still} remote connection(s) still open 6s after the remove was cancelled"
    );
}
