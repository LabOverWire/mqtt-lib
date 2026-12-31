#![cfg(feature = "broker")]

use mqtt5::broker::acl::{AclManager, AclRule, Permission};
use mqtt5::broker::auth::{ComprehensiveAuthProvider, PasswordAuthProvider};
use mqtt5::broker::config::{BrokerConfig, StorageBackend, StorageConfig};
use mqtt5::broker::MqttBroker;
use mqtt5::types::Message;
use mqtt5::MqttClient;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const WAIT: Duration = Duration::from_secs(3);

fn base(allow: bool) -> BrokerConfig {
    BrokerConfig::default()
        .with_sys_topics_enabled(false)
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_allow_client_sys_publish(allow)
}

async fn run(broker: MqttBroker) -> SocketAddr {
    let mut broker = broker;
    let addr = broker.local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&r| r).await.unwrap();
    addr
}

async fn read_packet(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut header = [0u8; 1];
    let read = tokio::time::timeout(WAIT, stream.read(&mut header))
        .await
        .ok()?
        .unwrap_or(0);
    if read == 0 {
        return None;
    }
    let mut len = 0usize;
    let mut shift = 0;
    loop {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await.ok()?;
        len |= usize::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await.ok()?;
    Some((header[0], body))
}

async fn connect(addr: SocketAddr, version: u8, id: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut body = vec![
        0x00, 0x04, b'M', b'Q', b'T', b'T', version, 0x02, 0x00, 0x3c,
    ];
    if version == 5 {
        body.push(0x00);
    }
    body.extend_from_slice(&u16::try_from(id.len()).unwrap().to_be_bytes());
    body.extend_from_slice(id.as_bytes());
    let mut packet = vec![0x10, u8::try_from(body.len()).unwrap()];
    packet.extend(body);
    stream.write_all(&packet).await.unwrap();
    let (header, connack) = read_packet(&mut stream).await.unwrap();
    assert_eq!(header, 0x20);
    assert_eq!(connack[1], 0);
    stream
}

fn publish_packet(
    version: u8,
    qos: u8,
    topic: &str,
    alias: Option<u16>,
    packet_id: u16,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&u16::try_from(topic.len()).unwrap().to_be_bytes());
    body.extend_from_slice(topic.as_bytes());
    if qos > 0 {
        body.extend_from_slice(&packet_id.to_be_bytes());
    }
    if version == 5 {
        match alias {
            Some(a) => {
                body.push(3);
                body.push(0x23);
                body.extend_from_slice(&a.to_be_bytes());
            }
            None => body.push(0),
        }
    }
    body.extend_from_slice(b"hi");
    let mut packet = vec![0x30 | (qos << 1), u8::try_from(body.len()).unwrap()];
    packet.extend(body);
    packet
}

async fn watcher(addr: SocketAddr, filter: &str) -> (MqttClient, Arc<Mutex<usize>>) {
    let client = MqttClient::new(format!(
        "sysraw-watch-{}",
        filter.replace(['/', '$', '#', '+'], "_")
    ));
    client.connect(&format!("mqtt://{addr}")).await.unwrap();
    let count = Arc::new(Mutex::new(0usize));
    let seen = Arc::clone(&count);
    let filter_topic = filter.to_string();
    client
        .subscribe(filter, move |message: Message| {
            if message.topic == filter_topic {
                *seen.lock().unwrap() += 1;
            }
        })
        .await
        .unwrap();
    (client, count)
}

#[tokio::test]
async fn v311_qos1_publish_on_sys_closes_connection_and_qos0_is_dropped() {
    let addr = run(MqttBroker::with_config(base(false)).await.unwrap()).await;
    let (watching, count) = watcher(addr, "$SYS/v311").await;

    let mut q0 = connect(addr, 4, "sysraw-v311-q0").await;
    q0.write_all(&publish_packet(4, 0, "$SYS/v311", None, 0))
        .await
        .unwrap();
    q0.write_all(&[0xC0, 0x00]).await.unwrap();
    let pingresp = read_packet(&mut q0).await;
    assert_eq!(
        pingresp.map(|p| p.0),
        Some(0xD0),
        "QoS 0 connection stays open"
    );

    let mut q1 = connect(addr, 4, "sysraw-v311-q1").await;
    q1.write_all(&publish_packet(4, 1, "$SYS/v311", None, 9))
        .await
        .unwrap();
    let mut first_byte = [0u8; 1];
    let read = tokio::time::timeout(WAIT, q1.read(&mut first_byte)).await;
    assert!(
        matches!(read, Ok(Ok(0))),
        "QoS 1 connection closed without PUBACK, got {read:?}"
    );

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*count.lock().unwrap(), 0);
    watching.disconnect().await.unwrap();
}

#[tokio::test]
async fn topic_alias_cannot_reach_sys() {
    let addr = run(MqttBroker::with_config(base(false)).await.unwrap()).await;
    let (watching, count) = watcher(addr, "$SYS/alias").await;
    let mut s = connect(addr, 5, "sysraw-alias").await;

    s.write_all(&publish_packet(5, 1, "$SYS/alias", Some(1), 1))
        .await
        .unwrap();
    let first = read_packet(&mut s).await.unwrap();
    s.write_all(&publish_packet(5, 1, "", Some(1), 2))
        .await
        .unwrap();
    let second = read_packet(&mut s).await.unwrap();
    assert_eq!((first.0, first.1[2]), (0x40, 0x87));
    assert_eq!((second.0, second.1[2]), (0x40, 0x87));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*count.lock().unwrap(), 0);
    watching.disconnect().await.unwrap();
}

async fn acl_broker(allow: bool, rule: AclRule) -> SocketAddr {
    let provider = Arc::new(ComprehensiveAuthProvider::with_providers(
        PasswordAuthProvider::new().with_anonymous(true),
        AclManager::allow_all(),
    ));
    provider.acl_manager().add_rule(rule).await;
    let broker = MqttBroker::with_config(base(allow))
        .await
        .unwrap()
        .with_auth_provider(provider);
    run(broker).await
}

async fn v5_qos1_reason(addr: SocketAddr, id: &str, topic: &str) -> u8 {
    let mut s = connect(addr, 5, id).await;
    s.write_all(&publish_packet(5, 1, topic, None, 3))
        .await
        .unwrap();
    let (header, body) = read_packet(&mut s).await.unwrap();
    assert_eq!(header, 0x40);
    body.get(2).copied().unwrap_or(0)
}

#[tokio::test]
async fn explicit_acl_write_on_sys_does_not_lift_refusal_but_acl_deny_holds_under_opt_out() {
    let allow_rule = AclRule::new("*".to_string(), "$SYS/#".to_string(), Permission::ReadWrite);
    let refused = acl_broker(false, allow_rule).await;
    let r1 = v5_qos1_reason(refused, "sysraw-acl-1", "$SYS/app").await;

    let deny_rule = AclRule::new("*".to_string(), "$SYS/#".to_string(), Permission::Deny);
    let opted = acl_broker(true, deny_rule).await;
    let r2 = v5_qos1_reason(opted, "sysraw-acl-2", "$SYS/app").await;
    let r3 = v5_qos1_reason(opted, "sysraw-acl-3", "other/app").await;
    assert_eq!(r1, 0x87);
    assert_eq!(r2, 0x87);
    assert_eq!(r3, 0x00);
}

fn write_config(path: &Path, config: &BrokerConfig) {
    std::fs::write(path, serde_json::to_string(config).unwrap()).unwrap();
}

#[tokio::test]
async fn reloaded_opt_out_applies_to_connections_accepted_after_the_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let initial = base(false);
    write_config(&path, &initial);
    let broker = MqttBroker::with_config_file(initial.clone(), path.clone())
        .await
        .unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let addr = run(broker).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut early = connect(addr, 5, "sysraw-reload-early").await;
    write_config(&path, &base(true));
    reload.send(()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;

    let late = v5_qos1_reason(addr, "sysraw-reload-late", "$SYS/app").await;
    early
        .write_all(&publish_packet(5, 1, "$SYS/app", None, 4))
        .await
        .unwrap();
    let (_, body) = read_packet(&mut early).await.unwrap();
    let early_reason = body.get(2).copied().unwrap_or(0);
    assert_eq!(late, 0x00);
    assert_eq!(early_reason, 0x87);
}
