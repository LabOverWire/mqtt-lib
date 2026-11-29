//! With federated JWT, each connection has the roles of the token it authenticated with,
//! whatever the user's other connections do.
#![cfg(feature = "broker")]

use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};
use mqtt5::broker::config::{
    AuthConfig, FederatedAuthMode, FederatedJwtConfig, JwtAlgorithm, JwtIssuerConfig, JwtKeySource,
    RateLimitConfig, StorageBackend, StorageConfig,
};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::client::{AuthHandler, AuthResponse};
use mqtt5::packet::suback::SubAckReasonCode;
use mqtt5::types::{ConnectOptions, WillMessage};
use mqtt5::{MqttClient, MqttError, PublishOptions, QoS, SubscribeOptions, WillProperties};
use ring::hmac;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ISSUER: &str = "https://issuer.test";
const SECRET: &[u8] = b"federated-roles-test-secret";

struct Broker {
    addr: SocketAddr,
    handle: tokio::task::JoinHandle<()>,
    _files: (tempfile::NamedTempFile, tempfile::NamedTempFile),
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// A broker that trusts the `roles` claim of tokens from `ISSUER`. A reader may read
/// `a/#`, an admin may read and write `admin/#`, and a publisher may write anything.
async fn broker() -> Broker {
    let key = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(key.path(), SECRET).unwrap();
    let acl = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        acl.path(),
        "role reader topic a/# permission read\n\
         role admin topic admin/# permission readwrite\n\
         role publisher topic # permission write\n",
    )
    .unwrap();
    let issuer = JwtIssuerConfig::new(
        "test",
        ISSUER,
        JwtKeySource::StaticFile {
            algorithm: JwtAlgorithm::HS256,
            path: key.path().to_path_buf(),
        },
    )
    .with_auth_mode(FederatedAuthMode::TrustedRoles)
    .with_trusted_role_claims(vec!["roles".into()]);
    let mut auth = AuthConfig::default()
        .with_federated_jwt(FederatedJwtConfig {
            issuers: vec![issuer],
            clock_skew_secs: 60,
        })
        .with_acl_file(acl.path().to_path_buf());
    auth.allow_anonymous = false;
    auth.rate_limit = RateLimitConfig {
        enabled: false,
        ..Default::default()
    };
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: true,
            ..Default::default()
        })
        .with_auth(auth);
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    Broker {
        addr,
        handle,
        _files: (key, acl),
    }
}

fn token(sub: &str, roles: &[&str]) -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let claims = serde_json::json!({ "iss": ISSUER, "sub": sub, "exp": exp, "roles": roles });
    let message = format!(
        "{}.{}",
        BASE64_URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#),
        BASE64_URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, SECRET),
        message.as_bytes(),
    );
    format!(
        "{message}.{}",
        BASE64_URL_SAFE_NO_PAD.encode(signature.as_ref())
    )
}

fn options(client_id: &str, sub: &str, roles: &[&str]) -> ConnectOptions {
    ConnectOptions::new(client_id)
        .with_authentication_method("JWT")
        .with_authentication_data(token(sub, roles))
        .with_automatic_reconnect(false)
}

async fn connected(broker: &Broker, options: ConnectOptions) -> MqttClient {
    let client = MqttClient::with_options(options);
    client
        .connect(&format!("mqtt://{}", broker.addr))
        .await
        .expect("connected");
    client
}

async fn subscribed(client: &MqttClient, filter: &str) -> Arc<Mutex<Vec<String>>> {
    let topics = Arc::new(Mutex::new(Vec::new()));
    let seen = topics.clone();
    client
        .subscribe_with_options(
            filter,
            SubscribeOptions {
                qos: QoS::AtLeastOnce,
                ..Default::default()
            },
            move |message| seen.lock().unwrap().push(message.topic.clone()),
        )
        .await
        .expect("subscription granted");
    topics
}

async fn publish(broker: &Broker, topic: &str) {
    let bob = connected(broker, options("bob", "bob", &["publisher"])).await;
    bob.publish_with_options(
        topic,
        b"for readers".to_vec(),
        PublishOptions {
            qos: QoS::AtLeastOnce,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    bob.disconnect().await.unwrap();
}

/// Asserts the broker refuses the subscription as not authorized and keeps the connection.
async fn refused(client: &MqttClient, filter: &str) {
    let result = client
        .subscribe_with_options(filter, SubscribeOptions::default(), |_| {})
        .await;
    assert!(
        matches!(
            result,
            Err(MqttError::SubscriptionDenied(
                SubAckReasonCode::NotAuthorized
            ))
        ),
        "{filter}: {result:?}"
    );
    assert!(client.is_connected().await);
}

async fn settled(topics: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    tokio::time::sleep(Duration::from_millis(300)).await;
    topics.lock().unwrap().clone()
}

#[tokio::test]
async fn a_connection_keeps_its_roles_when_another_connection_of_its_user_ends() {
    let broker = broker().await;
    let phone = connected(&broker, options("alice-phone", "alice", &["reader"])).await;
    let received = subscribed(&phone, "a/#").await;
    let laptop = connected(&broker, options("alice-laptop", "alice", &["reader"])).await;
    laptop.disconnect().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    publish(&broker, "a/x").await;
    assert_eq!(settled(&received).await, ["a/x"]);
    assert!(phone.is_connected().await);
}

#[tokio::test]
async fn a_connection_that_takes_over_keeps_its_roles_when_the_one_replaced_ends() {
    let broker = broker().await;
    let first = connected(&broker, options("alice", "alice", &["reader"])).await;
    subscribed(&first, "a/#").await;
    let second = connected(&broker, options("alice", "alice", &["reader"])).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let received = subscribed(&second, "a/#").await;
    publish(&broker, "a/x").await;
    assert_eq!(settled(&received).await, ["a/x"]);
    drop(first);
}

#[tokio::test]
async fn a_connection_gets_no_role_from_a_later_token_of_its_user() {
    let broker = broker().await;
    let kiosk = connected(&broker, options("alice-kiosk", "alice", &["reader"])).await;
    let _laptop = connected(
        &broker,
        options("alice-laptop", "alice", &["reader", "admin"]),
    )
    .await;
    refused(&kiosk, "admin/#").await;
}

#[tokio::test]
async fn a_connection_keeps_its_roles_when_a_later_token_of_its_user_has_fewer() {
    let broker = broker().await;
    let laptop = connected(
        &broker,
        options("alice-laptop", "alice", &["reader", "admin"]),
    )
    .await;
    let _kiosk = connected(&broker, options("alice-kiosk", "alice", &["reader"])).await;
    let received = subscribed(&laptop, "admin/#").await;
    publish(&broker, "admin/x").await;
    assert_eq!(settled(&received).await, ["admin/x"]);
}

#[tokio::test]
async fn a_single_connection_has_the_roles_of_its_token() {
    let broker = broker().await;
    let phone = connected(&broker, options("alice-phone", "alice", &["reader"])).await;
    let received = subscribed(&phone, "a/#").await;
    publish(&broker, "a/x").await;
    assert_eq!(settled(&received).await, ["a/x"]);
    refused(&phone, "admin/#").await;
}

/// Re-authenticates with the token it holds.
struct Token(String);

impl AuthHandler for Token {
    fn handle_challenge<'a>(
        &'a self,
        _auth_method: &'a str,
        _challenge_data: Option<&'a [u8]>,
    ) -> Pin<Box<dyn Future<Output = mqtt5::Result<AuthResponse>> + Send + 'a>> {
        Box::pin(async { Ok(AuthResponse::Success) })
    }

    fn initial_response<'a>(
        &'a self,
        _auth_method: &'a str,
    ) -> Pin<Box<dyn Future<Output = mqtt5::Result<Option<Vec<u8>>>> + Send + 'a>> {
        Box::pin(async move { Ok(Some(self.0.clone().into_bytes())) })
    }
}

#[tokio::test]
async fn a_reauthentication_changes_only_its_own_connections_roles() {
    let broker = broker().await;
    let laptop = connected(
        &broker,
        options("alice-laptop", "alice", &["reader", "admin"]),
    )
    .await;
    let phone = connected(
        &broker,
        options("alice-phone", "alice", &["reader", "admin"]),
    )
    .await;
    phone
        .set_auth_handler(Token(token("alice", &["reader"])))
        .await;
    phone.reauthenticate().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    refused(&phone, "admin/#").await;
    let phone_received = subscribed(&phone, "a/#").await;
    let laptop_received = subscribed(&laptop, "admin/#").await;
    publish(&broker, "admin/x").await;
    publish(&broker, "a/x").await;
    assert_eq!(settled(&laptop_received).await, ["admin/x"]);
    assert_eq!(settled(&phone_received).await, ["a/x"]);
}

#[tokio::test]
async fn a_will_is_published_with_the_roles_of_its_connection() {
    let broker = broker().await;
    let carol = connected(&broker, options("carol", "carol", &["admin"])).await;
    let received = subscribed(&carol, "admin/#").await;
    let laptop = connected(
        &broker,
        options("alice-laptop", "alice", &["admin"])
            .with_will(WillMessage::new("admin/alice-gone", b"gone".to_vec())),
    )
    .await;
    laptop.disconnect_abnormally().await.unwrap();
    assert_eq!(settled(&received).await, ["admin/alice-gone"]);
}

#[tokio::test]
async fn a_delayed_will_is_published_with_the_roles_of_its_connection() {
    let broker = broker().await;
    let carol = connected(&broker, options("carol", "carol", &["admin"])).await;
    let received = subscribed(&carol, "admin/#").await;
    let mut will = WillMessage::new("admin/alice-gone", b"gone".to_vec());
    will.properties = WillProperties {
        will_delay_interval: Some(1),
        ..Default::default()
    };
    let laptop = connected(
        &broker,
        options("alice-laptop", "alice", &["admin"])
            .with_session_expiry_interval(60)
            .with_will(will),
    )
    .await;
    laptop.disconnect_abnormally().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(settled(&received).await, ["admin/alice-gone"]);
}

#[tokio::test]
async fn a_resumed_session_keeps_the_subscriptions_its_token_allows() {
    let broker = broker().await;
    let phone = connected(
        &broker,
        options("alice-phone", "alice", &["reader"])
            .with_clean_start(false)
            .with_session_expiry_interval(60),
    )
    .await;
    let received = subscribed(&phone, "a/#").await;
    phone.disconnect().await.unwrap();
    publish(&broker, "a/while-away").await;
    phone
        .connect(&format!("mqtt://{}", broker.addr))
        .await
        .expect("reconnected");
    publish(&broker, "a/after").await;
    assert_eq!(settled(&received).await, ["a/while-away", "a/after"]);
}
