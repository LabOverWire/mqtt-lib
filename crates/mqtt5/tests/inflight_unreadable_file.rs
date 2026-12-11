#![cfg(all(feature = "broker", unix))]

use mqtt5::broker::config::{BrokerConfig, StorageBackend as StorageKind, StorageConfig};
use mqtt5::broker::storage::{
    FileBackend, InflightDirection, InflightMessage, InflightPhase, StorageBackend,
};
use mqtt5::broker::MqttBroker;
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn inflight(client_id: &str, packet_id: u16) -> InflightMessage {
    let publish = PublishPacket::new("t".to_string(), b"x".to_vec(), QoS::ExactlyOnce)
        .with_packet_id(packet_id);
    InflightMessage::from_publish(
        &publish,
        client_id.to_string(),
        InflightDirection::Outbound,
        InflightPhase::AwaitingPubrec,
    )
}

async fn start_and_stop_broker(
    base_dir: &Path,
    locked: &Path,
    restore_mode: u32,
) -> (bool, String) {
    set_mode(locked, 0o000);
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("addr"))
        .with_storage(
            StorageConfig::new()
                .with_backend(StorageKind::File)
                .with_base_dir(base_dir.to_path_buf()),
        );
    let mut broker = MqttBroker::with_config(config)
        .await
        .expect("broker builds");
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    let run = tokio::spawn(async move { broker.run().await });
    let became_ready = tokio::time::timeout(Duration::from_secs(5), ready.wait_for(|&up| up))
        .await
        .is_ok_and(|outcome| outcome.is_ok());
    shutdown.shutdown();
    let outcome = tokio::time::timeout(Duration::from_secs(5), run).await;
    set_mode(locked, restore_mode);
    let stopped_cleanly = matches!(outcome, Ok(Ok(Ok(()))));
    (became_ready && stopped_cleanly, format!("{outcome:?}"))
}

#[tokio::test]
async fn unreadable_inflight_file_does_not_stop_broker_startup() {
    let dir = tempfile::tempdir().expect("temp dir");
    let client_dir = dir.path().join("inflight").join("client-a");
    std::fs::create_dir_all(&client_dir).expect("inflight dir");
    let file = client_dir.join("inbound_1.json");
    std::fs::write(&file, b"{}").expect("write file");

    let (started, outcome) = start_and_stop_broker(dir.path(), &file, 0o644).await;

    assert!(
        started,
        "one unreadable inflight file kept the broker from starting: {outcome}"
    );
    assert_eq!(
        std::fs::read(&file).expect("file left in place"),
        b"{}",
        "the unreadable inflight file was not left alone"
    );
}

#[tokio::test]
async fn unreadable_client_inflight_directory_does_not_stop_broker_startup() {
    let dir = tempfile::tempdir().expect("temp dir");
    let client_dir = dir.path().join("inflight").join("client-a");
    std::fs::create_dir_all(&client_dir).expect("inflight dir");
    let file = client_dir.join("inbound_1.json");
    std::fs::write(&file, b"{}").expect("write file");

    let (started, outcome) = start_and_stop_broker(dir.path(), &client_dir, 0o755).await;

    assert!(
        started,
        "one unreadable inflight directory kept the broker from starting: {outcome}"
    );
    assert_eq!(
        std::fs::read(&file).expect("file left in place"),
        b"{}",
        "the unreadable inflight directory was not left alone"
    );
}

#[tokio::test]
async fn unreadable_client_inflight_directory_loads_as_empty() {
    let dir = tempfile::tempdir().expect("temp dir");
    let backend = FileBackend::new(dir.path()).await.expect("backend");
    backend
        .store_inflight_message(inflight("client-a", 1))
        .await
        .expect("store 1");
    backend
        .store_inflight_message(inflight("client-b", 1))
        .await
        .expect("store other client");
    backend.flush_queue_writes().await;

    let client_dir = dir.path().join("inflight").join("client-a");
    set_mode(&client_dir, 0o000);
    let loaded = backend.get_inflight_messages("client-a").await;
    let cleanup = backend.cleanup_expired().await;
    let other = backend.get_inflight_messages("client-b").await;
    set_mode(&client_dir, 0o755);

    assert_eq!(
        loaded
            .expect("an unreadable inflight directory failed the session load")
            .len(),
        0
    );
    assert!(cleanup.is_ok(), "cleanup failed: {cleanup:?}");
    assert_eq!(other.expect("other client loads").len(), 1);
    assert!(
        client_dir.join("outbound_1.json").exists(),
        "the unreadable inflight directory was not left alone"
    );
}

#[tokio::test]
async fn unreadable_inflight_file_does_not_hide_the_rest_of_the_session() {
    let dir = tempfile::tempdir().expect("temp dir");
    let backend = FileBackend::new(dir.path()).await.expect("backend");
    backend
        .store_inflight_message(inflight("client-a", 1))
        .await
        .expect("store 1");
    backend
        .store_inflight_message(inflight("client-a", 2))
        .await
        .expect("store 2");
    backend.flush_queue_writes().await;

    let unreadable = dir
        .path()
        .join("inflight")
        .join("client-a")
        .join("outbound_1.json");
    assert!(unreadable.exists(), "inflight file was not persisted");
    set_mode(&unreadable, 0o000);

    let loaded = backend.get_inflight_messages("client-a").await;
    let cleanup = backend.cleanup_expired().await;
    set_mode(&unreadable, 0o644);

    let packet_ids: Vec<u16> = loaded
        .expect("one unreadable inflight file failed the whole session load")
        .iter()
        .map(|message| message.packet_id)
        .collect();
    assert_eq!(packet_ids, vec![2]);
    assert!(cleanup.is_ok(), "cleanup failed: {cleanup:?}");
    assert!(
        unreadable.exists(),
        "the unreadable inflight file was not left alone"
    );
}
