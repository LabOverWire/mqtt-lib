#![cfg(feature = "broker")]

use mqtt5::broker::config::{BrokerConfig, StorageBackend, StorageConfig};
use mqtt5::broker::MqttBroker;
use mqtt5::{
    ConnectOptions, Delivery, Message, MqttClient, MqttError, PublishOutcome, PublishResult, QoS,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};

const PROMPTLY: Duration = Duration::from_secs(2);

fn waiting_options(client_id: &str) -> ConnectOptions {
    ConnectOptions::new(client_id)
        .with_automatic_reconnect(false)
        .with_connect_packet_timeout(Duration::from_secs(30))
}

async fn silent_server() -> (String, oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (connect_read, connect_seen) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 256];
        let read = socket.read(&mut buffer).await;
        assert!(matches!(read, Ok(n) if n > 0 && buffer[0] == 0x10));
        let _ = connect_read.send(());
        tokio::time::sleep(Duration::from_secs(120)).await;
    });
    (format!("mqtt://{addr}"), connect_seen)
}

async fn while_connect_waits_for_connack<F, Fut, T>(client: &MqttClient, call: F) -> Option<T>
where
    F: FnOnce(MqttClient) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let (url, connect_seen) = silent_server().await;
    let connecting = {
        let client = client.clone();
        tokio::spawn(async move { client.connect(&url).await })
    };
    tokio::time::timeout(Duration::from_secs(5), connect_seen)
        .await
        .expect("the server received CONNECT")
        .expect("the server reported CONNECT");
    let returned = tokio::time::timeout(PROMPTLY, call(client.clone()))
        .await
        .ok();
    connecting.abort();
    returned
}

#[tokio::test]
async fn publish_qos0_returns_not_connected_while_connect_waits_for_connack() {
    let client = MqttClient::with_options(waiting_options("during-connect-qos0"));
    let returned = while_connect_waits_for_connack(&client, |client| async move {
        client
            .publish_qos("during/connect", b"x".to_vec(), QoS::AtMostOnce)
            .await
    })
    .await;
    assert!(
        matches!(returned, Some(Err(MqttError::NotConnected))),
        "QoS 0 publish during a connect: {returned:?}"
    );
}

#[tokio::test]
async fn publish_qos1_returns_not_connected_without_offline_queue_while_connect_waits_for_connack()
{
    let client = MqttClient::with_options(waiting_options("during-connect-qos1-refused"));
    client.set_queue_on_disconnect(false).await;
    let returned = while_connect_waits_for_connack(&client, |client| async move {
        client
            .publish_qos("during/connect", b"x".to_vec(), QoS::AtLeastOnce)
            .await
    })
    .await;
    assert!(
        matches!(returned, Some(Err(MqttError::NotConnected))),
        "QoS 1 publish during a connect without offline queue: {returned:?}"
    );
}

#[tokio::test]
async fn publish_qos1_is_queued_with_offline_queue_while_connect_waits_for_connack() {
    let client = MqttClient::with_options(waiting_options("during-connect-qos1-queued"));
    client.set_queue_on_disconnect(true).await;
    let returned = while_connect_waits_for_connack(&client, |client| async move {
        client
            .publish_qos("during/connect", b"x".to_vec(), QoS::AtLeastOnce)
            .await
    })
    .await;
    assert!(
        matches!(returned, Some(Ok(PublishResult::Queued(_)))),
        "QoS 1 publish during a connect with offline queue: {returned:?}"
    );
}

#[tokio::test]
async fn subscribe_returns_not_connected_while_connect_waits_for_connack() {
    let client = MqttClient::with_options(waiting_options("during-connect-subscribe"));
    let returned = while_connect_waits_for_connack(&client, |client| async move {
        client.subscribe("during/connect", |_| {}).await
    })
    .await;
    assert!(
        matches!(returned, Some(Err(MqttError::NotConnected))),
        "subscribe during a connect: {returned:?}"
    );
}

#[tokio::test]
async fn unsubscribe_returns_not_connected_while_connect_waits_for_connack() {
    let client = MqttClient::with_options(waiting_options("during-connect-unsubscribe"));
    let returned = while_connect_waits_for_connack(&client, |client| async move {
        client.unsubscribe("during/connect").await
    })
    .await;
    assert!(
        matches!(returned, Some(Err(MqttError::NotConnected))),
        "unsubscribe during a connect: {returned:?}"
    );
}

#[tokio::test]
async fn client_id_returns_the_configured_id_while_connect_waits_for_connack() {
    let client = MqttClient::with_options(waiting_options("during-connect-client-id"));
    let returned =
        while_connect_waits_for_connack(&client, |client| async move { client.client_id().await })
            .await;
    assert_eq!(returned.as_deref(), Some("during-connect-client-id"));
}

#[tokio::test]
async fn control_calls_return_the_same_on_a_client_that_is_not_connected() {
    let client = MqttClient::with_options(waiting_options("not-connected-control"));
    client.set_queue_on_disconnect(true).await;
    let qos0 = client
        .publish_qos("during/connect", b"x".to_vec(), QoS::AtMostOnce)
        .await;
    let qos1 = client
        .publish_qos("during/connect", b"x".to_vec(), QoS::AtLeastOnce)
        .await;
    let subscribed = client.subscribe("during/connect", |_| {}).await;
    assert!(matches!(qos0, Err(MqttError::NotConnected)), "{qos0:?}");
    assert!(matches!(qos1, Ok(PublishResult::Queued(_))), "{qos1:?}");
    assert!(
        matches!(subscribed, Err(MqttError::NotConnected)),
        "{subscribed:?}"
    );
    assert_eq!(client.client_id().await, "not-connected-control");
}

async fn broker() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory));
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&v| v).await.unwrap();
    (addr, handle)
}

async fn answer_holding_proxy(
    upstream: SocketAddr,
) -> (SocketAddr, Arc<AtomicUsize>, watch::Sender<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let forwarded = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&forwarded);
    let (release, released) = watch::channel(false);
    tokio::spawn(async move {
        let (downstream, _) = listener.accept().await.unwrap();
        let up = TcpStream::connect(upstream).await.unwrap();
        let (mut down_read, mut down_write) = downstream.into_split();
        let (mut up_read, mut up_write) = up.into_split();
        tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            while let Ok(read) = down_read.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                counting.fetch_add(read, Ordering::SeqCst);
                if up_write.write_all(&buffer[..read]).await.is_err() {
                    break;
                }
            }
            let _ = up_write.shutdown().await;
        });
        let mut released = released;
        let _ = released.wait_for(|&go| go).await;
        let _ = tokio::io::copy(&mut up_read, &mut down_write).await;
    });
    (addr, forwarded, release)
}

async fn counting_watcher(broker: SocketAddr, topic: &str) -> (MqttClient, Arc<AtomicUsize>) {
    let watcher = MqttClient::new(format!("watcher-{}", topic.replace('/', "-")));
    watcher.connect(&format!("mqtt://{broker}")).await.unwrap();
    let received = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&received);
    watcher
        .subscribe_with_options(
            topic,
            mqtt5::SubscribeOptions {
                qos: QoS::AtLeastOnce,
                ..Default::default()
            },
            move |_: Message| {
                counting.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .unwrap();
    (watcher, received)
}

async fn wait_forwarded(forwarded: &AtomicUsize) {
    while forwarded.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn a_publish_queued_during_connect_is_delivered_once_after_connack() {
    let (broker_addr, broker) = broker().await;
    let (watcher, received) = counting_watcher(broker_addr, "during/connect/queued").await;
    let (proxy_addr, forwarded, release) = answer_holding_proxy(broker_addr).await;
    let client = MqttClient::with_options(waiting_options("during-connect-queued-delivery"));
    client.set_queue_on_disconnect(true).await;
    let connecting = {
        let client = client.clone();
        let url = format!("mqtt://{proxy_addr}");
        tokio::spawn(async move { client.connect(&url).await })
    };
    wait_forwarded(&forwarded).await;

    let qos1 = tokio::time::timeout(
        PROMPTLY,
        client.publish_qos("during/connect/queued", b"q1".to_vec(), QoS::AtLeastOnce),
    )
    .await
    .expect("QoS 1 publish waited behind the connect");
    let qos0 = tokio::time::timeout(
        PROMPTLY,
        client.publish_qos("during/connect/queued", b"q0".to_vec(), QoS::AtMostOnce),
    )
    .await
    .expect("QoS 0 publish waited behind the connect");
    assert!(matches!(qos0, Err(MqttError::NotConnected)), "{qos0:?}");
    let Ok(PublishResult::Queued(handle)) = qos1 else {
        panic!("QoS 1 publish during the connect was not queued: {qos1:?}");
    };

    release.send_replace(true);
    let connected = tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .unwrap()
        .unwrap();
    assert!(connected.is_ok(), "connect failed: {connected:?}");
    let outcome = tokio::time::timeout(Duration::from_secs(5), handle.outcome())
        .await
        .expect("queued publish did not settle after CONNACK");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let delivered = received.load(Ordering::SeqCst);
    client.disconnect().await.ok();
    watcher.disconnect().await.ok();
    broker.abort();
    assert!(
        matches!(
            outcome,
            PublishOutcome::Delivered(Delivery::AtLeastOnce { .. })
        ),
        "{outcome:?}"
    );
    assert_eq!(
        delivered, 1,
        "the queued publish reached the watcher {delivered} times"
    );
}

#[tokio::test]
async fn a_publish_refused_during_connect_is_not_sent_after_connack() {
    let (broker_addr, broker) = broker().await;
    let (watcher, received) = counting_watcher(broker_addr, "during/connect/refused").await;
    let (proxy_addr, forwarded, release) = answer_holding_proxy(broker_addr).await;
    let client = MqttClient::with_options(waiting_options("during-connect-refused-delivery"));
    client.set_queue_on_disconnect(false).await;
    let connecting = {
        let client = client.clone();
        let url = format!("mqtt://{proxy_addr}");
        tokio::spawn(async move { client.connect(&url).await })
    };
    wait_forwarded(&forwarded).await;

    let qos1 = tokio::time::timeout(
        PROMPTLY,
        client.publish_qos("during/connect/refused", b"q1".to_vec(), QoS::AtLeastOnce),
    )
    .await
    .expect("QoS 1 publish waited behind the connect");
    assert!(matches!(qos1, Err(MqttError::NotConnected)), "{qos1:?}");

    release.send_replace(true);
    let connected = tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .unwrap()
        .unwrap();
    assert!(connected.is_ok(), "connect failed: {connected:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let delivered = received.load(Ordering::SeqCst);
    client.disconnect().await.ok();
    watcher.disconnect().await.ok();
    broker.abort();
    assert_eq!(delivered, 0, "a refused publish reached the watcher");
}
