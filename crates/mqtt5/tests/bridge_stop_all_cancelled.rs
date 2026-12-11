#![cfg(feature = "broker")]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection, BridgeManager};
use mqtt5::broker::router::MessageRouter;
use mqtt5::time::Duration;
use mqtt5::QoS;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Context;

async fn counting_remote() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    (addr, accepted)
}

fn config(name: &str, remote: &str) -> BridgeConfig {
    let mut config =
        BridgeConfig::new(name, remote).add_topic("t/#", BridgeDirection::Both, QoS::AtLeastOnce);
    config.client_id = format!("{name}-client");
    config.first_retry_delay = Duration::from_millis(20);
    config.initial_reconnect_delay = Duration::from_millis(20);
    config.reconnect_delay = Duration::from_millis(20);
    config.max_reconnect_delay = Duration::from_millis(50);
    config.retry_jitter = false;
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_stop_all_does_not_orphan_running_bridges() {
    let manager = Arc::new(BridgeManager::new(Arc::new(MessageRouter::new())));
    let mut counters = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let (remote, accepted) = counting_remote().await;
        manager.add_bridge(config(name, &remote)).unwrap();
        counters.push((name, accepted));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut stopping = Box::pin(manager.stop_all());
    let first_poll = stopping.as_mut().poll(&mut cx);
    drop(stopping);
    assert!(first_poll.is_pending(), "stop_all finished in one poll");

    manager.stop_all().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let before: Vec<usize> = counters
        .iter()
        .map(|(_, c)| c.load(Ordering::SeqCst))
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let still_connecting: Vec<&str> = counters
        .iter()
        .zip(before)
        .filter(|((_, c), b)| c.load(Ordering::SeqCst) > *b)
        .map(|((name, _), _)| *name)
        .collect();

    assert!(
        still_connecting.is_empty(),
        "bridges {still_connecting:?} keep reconnecting after stop_all returned Ok: a cancelled stop_all took them out of the manager without stopping them"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridges_waiting_behind_a_stalled_stop_all_can_still_be_removed() {
    let manager = Arc::new(BridgeManager::new(Arc::new(MessageRouter::new())));
    let mut counters = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let (remote, accepted) = counting_remote().await;
        manager.add_bridge(config(name, &remote)).unwrap();
        counters.push((name, accepted));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut stalled = Box::pin(manager.stop_all());
    assert!(stalled.as_mut().poll(&mut cx).is_pending());

    let mut results = Vec::new();
    for (name, _) in &counters {
        results.push((*name, manager.remove_bridge(name).await.is_ok()));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before: Vec<usize> = counters
        .iter()
        .map(|(_, c)| c.load(Ordering::SeqCst))
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let still_connecting: Vec<&str> = counters
        .iter()
        .zip(before)
        .filter(|((_, c), b)| c.load(Ordering::SeqCst) > *b)
        .map(|((name, _), _)| *name)
        .collect();
    drop(stalled);
    manager.stop_all().await.unwrap();

    assert!(
        still_connecting.is_empty(),
        "while stop_all is stalled on one bridge, {still_connecting:?} keep running and remove_bridge cannot reach them: {results:?}"
    );
}
