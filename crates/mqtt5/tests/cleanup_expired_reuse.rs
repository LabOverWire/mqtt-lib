#![cfg(feature = "broker")]

use mqtt5::broker::storage::{
    FileBackend, InflightDirection, InflightMessage, InflightPhase, StorageBackend,
};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::sync::Arc;

const PACKET_ID: u16 = 7;
const CLIENTS: usize = 64;

fn inbound(client_id: &str, expired: bool) -> InflightMessage {
    let publish = PublishPacket::new("t".to_string(), b"x".to_vec(), QoS::ExactlyOnce)
        .with_packet_id(PACKET_ID);
    let mut message = InflightMessage::from_publish(
        &publish,
        client_id.to_string(),
        InflightDirection::Inbound,
        InflightPhase::AwaitingPubrel,
    );
    if expired {
        message.message_expiry_interval = Some(1);
        message.received_at_ms = Some(1000);
        message.expires_at_secs = Some(2);
    } else {
        message.message_expiry_interval = None;
        message.expires_at_secs = None;
    }
    message
}

async fn lost_rewrites(with_cleanup: bool) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FileBackend::new(dir.path()).await.unwrap());
    let clients: Arc<[String; CLIENTS]> =
        Arc::new(std::array::from_fn(|index| format!("reuse-{index}")));
    let mut lost = Vec::new();
    for round in 0..40u16 {
        for client_id in clients.iter() {
            backend
                .store_inflight_message(inbound(client_id, true))
                .await
                .unwrap();
        }
        backend.flush_queue_writes().await;
        let writer = Arc::clone(&backend);
        let ids = Arc::clone(&clients);
        let rewrites = tokio::spawn(async move {
            for client_id in ids.iter() {
                writer
                    .remove_inflight_message(client_id, PACKET_ID, InflightDirection::Inbound)
                    .await
                    .unwrap();
                writer
                    .store_inflight_message(inbound(client_id, false))
                    .await
                    .unwrap();
                writer.flush_queue_writes().await;
            }
        });
        if with_cleanup {
            let cleaned = backend.cleanup_expired().await;
            assert!(cleaned.is_ok(), "{cleaned:?}");
        }
        rewrites.await.unwrap();
        backend.flush_queue_writes().await;
        for client_id in clients.iter() {
            let held = backend.get_inflight_messages(client_id).await.unwrap();
            if !held.iter().any(|m| m.packet_id == PACKET_ID) {
                lost.push(format!("round {round} {client_id}"));
            }
            backend
                .remove_inflight_message(client_id, PACKET_ID, InflightDirection::Inbound)
                .await
                .unwrap();
        }
        backend.flush_queue_writes().await;
    }
    lost
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleanup_of_an_expired_record_never_removes_its_reused_packet_id_rewrite() {
    let lost = lost_rewrites(true).await;
    assert!(lost.is_empty(), "lost {} writes: {lost:?}", lost.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_without_cleanup_no_reused_packet_id_rewrite_is_lost() {
    let lost = lost_rewrites(false).await;
    assert!(lost.is_empty(), "lost {} writes: {lost:?}", lost.len());
}

#[tokio::test]
async fn cleanup_still_deletes_an_expired_record_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let backend = FileBackend::new(dir.path()).await.unwrap();
    backend
        .store_inflight_message(inbound("expired-only", true))
        .await
        .unwrap();
    backend.flush_queue_writes().await;
    let file = dir
        .path()
        .join("inflight")
        .join("expired-only")
        .join(format!("inbound_{PACKET_ID}.json"));
    assert!(file.exists(), "the expired record was written to {file:?}");
    backend.cleanup_expired().await.unwrap();
    backend.flush_queue_writes().await;
    assert!(!file.exists(), "the expired record is still on disk");
}
