use mqtt5::broker::router::{DeliveryLanes, LaneReceivers, MessageRouter, SubscriptionRequest};
use mqtt5::broker::{DynamicStorage, MemoryBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::collections::HashSet;
use std::sync::Arc;

async fn connect_member(router: &MessageRouter, client_id: &str, filter: &str) -> LaneReceivers {
    connect_member_at(router, client_id, filter, QoS::AtLeastOnce).await
}

async fn connect_member_at(
    router: &MessageRouter,
    client_id: &str,
    filter: &str,
    qos: QoS,
) -> LaneReceivers {
    let (lanes, receivers) = DeliveryLanes::channel(10);
    let (disconnect_tx, _disconnect_rx) = tokio::sync::oneshot::channel();
    router
        .register_client(
            client_id.to_string(),
            lanes,
            router.queue_handle(client_id),
            disconnect_tx,
        )
        .await;
    router
        .subscribe(SubscriptionRequest::new(client_id, filter, qos))
        .await
        .unwrap();
    receivers
}

fn pair(group: &str, filter: &str) -> (String, String) {
    (group.to_string(), filter.to_string())
}

async fn served_for(router: &MessageRouter, topic: &str) -> Vec<(String, String, bool)> {
    router
        .shared_subscriptions_for(topic)
        .await
        .into_iter()
        .map(|served| (served.group, served.filter, served.has_online_member))
        .collect()
}

fn memory_router() -> (MessageRouter, Arc<DynamicStorage>) {
    let storage = Arc::new(DynamicStorage::Memory(MemoryBackend::new()));
    (MessageRouter::with_storage(Arc::clone(&storage)), storage)
}

#[tokio::test]
async fn name_only_selection_serves_every_filter_of_the_group() {
    let router = MessageRouter::new();
    let mut wildcard = connect_member(&router, "member-wildcard", "$share/g/sh/+").await;
    let mut exact = connect_member(&router, "member-exact", "$share/g/sh/x").await;
    let publish = PublishPacket::new("sh/x", &b"x"[..], QoS::AtLeastOnce);
    let selected = HashSet::from(["g".to_string()]);
    router
        .route_message_local_only_with_share_groups(&publish, None, &selected)
        .await;

    assert!(
        wildcard.qos1.try_recv().is_ok(),
        "(g, sh/+) missed the publish"
    );
    assert!(
        exact.qos1.try_recv().is_ok(),
        "(g, sh/x) missed the publish"
    );
}

#[tokio::test]
async fn pair_selection_serves_only_the_listed_subscription() {
    let router = MessageRouter::new();
    let mut plain = connect_member(&router, "plain", "sh/x").await;
    let mut wildcard = connect_member(&router, "member-wildcard", "$share/g/sh/+").await;
    let mut exact = connect_member(&router, "member-exact", "$share/g/sh/x").await;
    let publish = PublishPacket::new("sh/x", &b"x"[..], QoS::AtLeastOnce);
    let selected = HashSet::from([pair("g", "sh/x")]);
    router
        .route_message_local_only_with_share_subscriptions(&publish, None, &selected)
        .await;

    assert!(
        plain.qos1.try_recv().is_ok(),
        "plain subscriber missed the publish"
    );
    assert!(
        exact.qos1.try_recv().is_ok(),
        "listed (g, sh/x) missed the publish"
    );
    assert!(
        wildcard.qos1.try_recv().is_err(),
        "unlisted (g, sh/+) got the publish"
    );
}

#[tokio::test]
async fn pair_selection_does_not_queue_unlisted_offline_subscriptions() {
    let (router, storage) = memory_router();
    connect_member(&router, "member-wildcard", "$share/g/sh/+").await;
    connect_member(&router, "member-exact", "$share/g/sh/x").await;
    router.disconnect_client("member-wildcard").await;
    router.disconnect_client("member-exact").await;
    let publish = PublishPacket::new("sh/x", &b"x"[..], QoS::AtLeastOnce);
    let selected = HashSet::from([pair("g", "sh/+")]);
    router
        .route_message_local_only_with_share_subscriptions(&publish, None, &selected)
        .await;

    let queued_wildcard = storage
        .get_queued_messages("member-wildcard")
        .await
        .unwrap();
    let queued_exact = storage.get_queued_messages("member-exact").await.unwrap();
    assert_eq!(
        queued_wildcard.len(),
        1,
        "listed offline (g, sh/+) was not queued the message"
    );
    assert!(
        queued_exact.is_empty(),
        "unlisted offline (g, sh/x) was queued a message"
    );
}

#[tokio::test]
async fn query_lists_online_and_offline_shared_subscriptions() {
    let (router, _storage) = memory_router();
    connect_member(&router, "plain", "sh/x").await;
    connect_member(&router, "member-online", "$share/g/sh/+").await;
    connect_member(&router, "member-gone", "$share/g/sh/+").await;
    connect_member(&router, "member-offline", "$share/q/sh/x").await;
    connect_member(&router, "member-elsewhere", "$share/g/other/+").await;
    router.disconnect_client("member-gone").await;
    router.disconnect_client("member-offline").await;

    assert_eq!(
        served_for(&router, "sh/x").await,
        vec![
            ("g".to_string(), "sh/+".to_string(), true),
            ("q".to_string(), "sh/x".to_string(), false),
        ]
    );
    assert!(
        served_for(&router, "nothing/here").await.is_empty(),
        "a topic no shared subscription matches was reported as served"
    );
}

#[tokio::test]
async fn query_omits_offline_subscriptions_whose_queued_member_subscribed_at_qos_0() {
    let (router, storage) = memory_router();
    connect_member_at(&router, "member-qos0", "$share/g/sh/+", QoS::AtMostOnce).await;
    connect_member(&router, "member-qos1-second", "$share/g/sh/+").await;
    connect_member(&router, "member-qos1", "$share/q/sh/x").await;
    router.disconnect_client("member-qos0").await;
    router.disconnect_client("member-qos1-second").await;
    router.disconnect_client("member-qos1").await;

    assert_eq!(
        served_for(&router, "sh/x").await,
        vec![("q".to_string(), "sh/x".to_string(), false)]
    );
    let publish = PublishPacket::new("sh/x", &b"x"[..], QoS::ExactlyOnce);
    let selected = HashSet::from([pair("g", "sh/+"), pair("q", "sh/x")]);
    router
        .route_message_local_only_with_share_subscriptions(&publish, None, &selected)
        .await;
    let mut queued = Vec::new();
    for client_id in ["member-qos0", "member-qos1-second", "member-qos1"] {
        queued.push(storage.get_queued_messages(client_id).await.unwrap().len());
    }
    assert_eq!(queued, [0, 0, 1]);
}

#[tokio::test]
async fn query_omits_offline_subscriptions_without_storage() {
    let router = MessageRouter::new();
    connect_member(&router, "member-online", "$share/g/sh/+").await;
    connect_member(&router, "member-offline", "$share/q/sh/x").await;
    router.disconnect_client("member-offline").await;

    assert_eq!(
        served_for(&router, "sh/x").await,
        vec![("g".to_string(), "sh/+".to_string(), true)]
    );
}

#[tokio::test]
async fn query_agrees_with_what_routing_delivers_and_queues() {
    let (router, storage) = memory_router();
    let mut online = connect_member(&router, "member-online", "$share/g/sh/+").await;
    connect_member(&router, "member-offline", "$share/q/sh/x").await;
    router.disconnect_client("member-offline").await;

    let served = served_for(&router, "sh/x").await;
    assert_eq!(served.len(), 2, "unexpected query result {served:?}");
    for (group, filter, has_online_member) in served {
        let publish = PublishPacket::new("sh/x", &b"x"[..], QoS::AtLeastOnce);
        let selected = HashSet::from([pair(&group, &filter)]);
        router
            .route_message_local_only_with_share_subscriptions(&publish, None, &selected)
            .await;
        let delivered = online.qos1.try_recv().is_ok();
        let queued = storage
            .get_queued_messages("member-offline")
            .await
            .unwrap()
            .len();
        assert_eq!(
            (delivered, queued),
            if has_online_member {
                (true, 0)
            } else {
                (false, 1)
            },
            "routing ({group}, {filter}) disagreed with has_online_member={has_online_member}"
        );
    }
}
