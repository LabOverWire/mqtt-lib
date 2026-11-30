#![cfg(feature = "broker")]

use mqtt5::broker::config::{StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

const APPLIED: &str = "Config watch updated for new connections";
const WATCHER_STARTED: &str = "Configuration hot-reload system started";
const WATCHER_RELOADED: &str = "Configuration successfully reloaded";
const WATCHER_POLL: Duration = Duration::from_secs(5);
const AUTH_FAILED: &str = "Failed to recreate auth provider";

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    fn count(&self, line: &str) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .matches(line)
            .count()
    }

    async fn wait_for(&self, line: &str, times: usize, within: Duration) {
        let deadline = Instant::now() + within;
        while self.count(line) < times {
            assert!(
                Instant::now() < deadline,
                "{line:?} logged {} times, expected {times}",
                self.count(line)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn config(max_clients: usize, acl_file: Option<&Path>) -> BrokerConfig {
    let mut config = BrokerConfig::default()
        .with_sys_topics_enabled(false)
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory));
    config.max_clients = max_clients;
    config.auth_config.acl_file = acl_file.map(Path::to_path_buf);
    config
}

fn write_config(path: &Path, config: &BrokerConfig) {
    std::fs::write(path, serde_json::to_string(config).unwrap()).unwrap();
}

async fn start_broker(
    path: &Path,
    initial: &BrokerConfig,
    log: &Log,
) -> (mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
    write_config(path, initial);
    let mut broker = MqttBroker::with_config_file(initial.clone(), path.to_path_buf())
        .await
        .unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    log.wait_for(WATCHER_STARTED, 1, Duration::from_secs(5))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    (reload, handle)
}

fn capture() -> (Log, tracing::subscriber::DefaultGuard) {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("mqtt5::broker=info")
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (log, guard)
}

#[tokio::test]
async fn a_manually_reloaded_change_is_not_applied_again_by_the_file_watcher() {
    let (log, _guard) = capture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let (reload, handle) = start_broker(&path, &config(1000, None), &log).await;

    write_config(&path, &config(2000, None));
    reload.send(()).await.unwrap();
    log.wait_for(APPLIED, 1, Duration::from_secs(5)).await;

    tokio::time::sleep(WATCHER_POLL + Duration::from_secs(1)).await;
    handle.abort();

    assert_eq!(log.count(APPLIED), 1);
    assert_eq!(log.count(WATCHER_RELOADED), 0);
}

#[tokio::test]
async fn a_manual_reload_after_the_file_watcher_applied_the_change_applies_it_again_once() {
    let (log, _guard) = capture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let (reload, handle) = start_broker(&path, &config(1000, None), &log).await;

    write_config(&path, &config(2000, None));
    log.wait_for(WATCHER_RELOADED, 1, WATCHER_POLL * 2).await;
    log.wait_for(APPLIED, 1, Duration::from_secs(5)).await;

    reload.send(()).await.unwrap();
    log.wait_for(APPLIED, 2, Duration::from_secs(5)).await;
    tokio::time::sleep(WATCHER_POLL + Duration::from_secs(1)).await;
    handle.abort();

    assert_eq!(log.count(APPLIED), 2);
    assert_eq!(log.count(WATCHER_RELOADED), 1);
}

#[tokio::test]
async fn control_a_second_manual_reload_of_a_new_change_is_applied() {
    let (log, _guard) = capture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let (reload, handle) = start_broker(&path, &config(1000, None), &log).await;

    write_config(&path, &config(2000, None));
    reload.send(()).await.unwrap();
    log.wait_for(APPLIED, 1, Duration::from_secs(5)).await;

    write_config(&path, &config(3000, None));
    reload.send(()).await.unwrap();
    log.wait_for(APPLIED, 2, Duration::from_secs(5)).await;
    handle.abort();

    assert_eq!(log.count(APPLIED), 2);
}

#[tokio::test]
async fn a_manually_reloaded_acl_file_change_is_not_applied_again_by_the_file_watcher() {
    let (log, _guard) = capture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let acl = dir.path().join("acl.txt");
    std::fs::write(&acl, "topic readwrite #\n").unwrap();
    let (reload, handle) = start_broker(&path, &config(1000, Some(&acl)), &log).await;

    std::fs::write(&acl, "topic readwrite #\ntopic read $SYS/#\n").unwrap();
    reload.send(()).await.unwrap();
    log.wait_for(APPLIED, 1, Duration::from_secs(1)).await;

    tokio::time::sleep(WATCHER_POLL + Duration::from_secs(1)).await;
    handle.abort();

    assert_eq!(log.count(APPLIED), 1);
}

#[tokio::test]
async fn a_manual_reload_retries_a_config_whose_auth_provider_failed_to_build() {
    let (log, _guard) = capture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let first_acl = dir.path().join("acl_a.txt");
    let second_acl = dir.path().join("acl_b.txt");
    std::fs::write(&first_acl, "user * topic # permission readwrite\n").unwrap();
    let (reload, handle) = start_broker(&path, &config(1000, Some(&first_acl)), &log).await;

    write_config(&path, &config(1000, Some(&second_acl)));
    reload.send(()).await.unwrap();
    log.wait_for(AUTH_FAILED, 1, Duration::from_secs(2)).await;

    std::fs::write(&second_acl, "user * topic # permission readwrite\n").unwrap();
    reload.send(()).await.unwrap();
    log.wait_for(APPLIED, 1, Duration::from_secs(5)).await;
    handle.abort();

    assert_eq!(log.count(AUTH_FAILED), 1);
}

fn write_with_mtime(path: &Path, config: &BrokerConfig, mtime: std::time::SystemTime) {
    write_config(path, config);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

#[tokio::test]
async fn an_edit_with_the_mtime_of_a_manual_reload_is_applied_by_the_file_watcher() {
    let (log, _guard) = capture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let (reload, handle) = start_broker(&path, &config(1000, None), &log).await;

    let mtime = std::time::SystemTime::now() + Duration::from_secs(100);
    write_with_mtime(&path, &config(2000, None), mtime);
    reload.send(()).await.unwrap();
    log.wait_for(APPLIED, 1, Duration::from_secs(5)).await;

    write_with_mtime(&path, &config(3000, None), mtime);
    log.wait_for(WATCHER_RELOADED, 1, WATCHER_POLL * 2).await;
    log.wait_for(APPLIED, 2, Duration::from_secs(5)).await;
    handle.abort();

    assert_eq!(log.count(APPLIED), 2);
}
