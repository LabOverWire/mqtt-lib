#![cfg(feature = "broker")]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection, BridgeManager};
use mqtt5::broker::router::MessageRouter;
use mqtt5::time::Duration;
use mqtt5::QoS;
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::task::JoinHandle;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

struct StopPause {
    paused: tokio::sync::oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

fn pauses() -> &'static Mutex<HashMap<String, StopPause>> {
    static PAUSES: OnceLock<Mutex<HashMap<String, StopPause>>> = OnceLock::new();
    PAUSES.get_or_init(|| {
        let subscriber = tracing_subscriber::registry().with(PauseStopLayer);
        tracing::subscriber::set_global_default(subscriber).unwrap();
        Mutex::new(HashMap::new())
    })
}

struct MessageText(String);

impl Visit for MessageText {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

struct PauseStopLayer;

impl<S: Subscriber> Layer<S> for PauseStopLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut text = MessageText(String::new());
        event.record(&mut text);
        let Some(name) = text
            .0
            .strip_prefix("Stopping bridge '")
            .and_then(|rest| rest.strip_suffix('\''))
        else {
            return;
        };
        let pause = pauses().lock().unwrap().remove(name);
        if let Some(pause) = pause {
            pause.paused.send(()).unwrap();
            pause.release.recv().unwrap();
        }
    }
}

fn pause_next_stop(name: &str) -> (tokio::sync::oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    pauses().lock().unwrap().insert(
        name.to_string(),
        StopPause {
            paused: paused_tx,
            release: release_rx,
        },
    );
    (paused_rx, release_tx)
}

fn closed_address() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!("127.0.0.1:{port}")
}

fn config(name: &str, client_id: &str) -> BridgeConfig {
    let mut config = BridgeConfig::new(name, closed_address()).add_topic(
        "t/#",
        BridgeDirection::Both,
        QoS::AtLeastOnce,
    );
    config.client_id = client_id.to_string();
    config.first_retry_delay = Duration::from_millis(20);
    config.initial_reconnect_delay = Duration::from_millis(20);
    config.reconnect_delay = Duration::from_millis(20);
    config.max_reconnect_delay = Duration::from_millis(50);
    config.retry_jitter = false;
    config
}

async fn add_while_stop_is_paused<T: Send + 'static>(
    manager: &BridgeManager,
    name: &str,
    paused: tokio::sync::oneshot::Receiver<()>,
    release: &mpsc::Sender<()>,
    taking_down: JoinHandle<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(10), paused)
        .await
        .expect("the running bridge was never stopped")
        .unwrap();
    assert!(
        !manager.list_bridges().contains(&name.to_string()),
        "the name is free while the running bridge is being stopped"
    );
    manager
        .add_bridge(config(name, &format!("{name}-added")))
        .unwrap();
    release.send(()).unwrap();
    taking_down.await.unwrap()
}

async fn attempts(manager: &BridgeManager, name: &str) -> u64 {
    manager
        .get_bridge_stats(name)
        .await
        .map_or(0, |stats| stats.connection_attempts)
}

async fn assert_added_bridge_keeps_running(manager: &BridgeManager, name: &str) {
    let start = attempts(manager, name).await;
    let grew = tokio::time::timeout(Duration::from_secs(5), async {
        while attempts(manager, name).await <= start + 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let listed = manager.list_bridges();
    let end = attempts(manager, name).await;
    manager.stop_all().await.unwrap();
    assert_eq!(listed, vec![name.to_string()]);
    assert!(
        grew.is_ok(),
        "the bridge added while '{name}' was being removed is listed but its task is not running: connection attempts stayed at {start} -> {end}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_added_while_the_name_is_removed_keeps_running() {
    let name = "removed";
    let manager = Arc::new(BridgeManager::new(Arc::new(MessageRouter::new())));
    let (paused, release) = pause_next_stop(name);
    manager.add_bridge(config(name, "old")).unwrap();

    let removing = Arc::clone(&manager);
    let remove = tokio::spawn(async move { removing.remove_bridge(name).await });
    let removed = add_while_stop_is_paused(&manager, name, paused, &release, remove).await;

    assert!(removed.is_ok(), "{removed:?}");
    assert_added_bridge_keeps_running(&manager, name).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_added_while_the_name_is_reloaded_keeps_running() {
    let name = "reloaded";
    let manager = Arc::new(BridgeManager::new(Arc::new(MessageRouter::new())));
    let (paused, release) = pause_next_stop(name);
    manager.add_bridge(config(name, "old")).unwrap();

    let reloading = Arc::clone(&manager);
    let reload_config = config(name, "reloaded");
    let reload = tokio::spawn(async move { reloading.reload_bridge(reload_config).await });
    let reloaded = add_while_stop_is_paused(&manager, name, paused, &release, reload).await;

    assert!(
        reloaded.is_err(),
        "the reload replaced the bridge added while it was stopping the old one"
    );
    assert_added_bridge_keeps_running(&manager, name).await;
}
