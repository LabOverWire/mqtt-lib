#![cfg(feature = "broker")]

use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};
use mqtt5::broker::auth::{AuthProvider, Identity};
use mqtt5::broker::config::{
    AuthConfig, FederatedAuthMode, FederatedJwtConfig, JwtAlgorithm, JwtIssuerConfig, JwtKeySource,
    RateLimitConfig, StorageBackend, StorageConfig,
};
use mqtt5::broker::events::{BrokerEventHandler, ClientPublishEvent, PublishAction};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::client::{AuthHandler, AuthResponse};
use mqtt5::types::{ConnectOptions, PublishProperties};
use mqtt5::{MqttClient, PublishOptions, QoS};
use ring::hmac;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex};

const ISSUER: &str = "https://issuer.test";
const SECRET: &[u8] = b"publish-event-roles-secret";

struct Recorder(mpsc::Sender<ClientPublishEvent>);

impl BrokerEventHandler for Recorder {
    fn on_client_publish<'a>(
        &'a self,
        event: ClientPublishEvent,
    ) -> Pin<Box<dyn Future<Output = PublishAction> + Send + 'a>> {
        Box::pin(async move {
            self.0.send(event).await.unwrap();
            PublishAction::Continue
        })
    }
}

struct Broker {
    addr: SocketAddr,
    auth: Arc<dyn AuthProvider>,
    events: Mutex<mpsc::Receiver<ClientPublishEvent>>,
    handle: tokio::task::JoinHandle<()>,
    _files: (tempfile::NamedTempFile, tempfile::NamedTempFile),
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl Broker {
    async fn next_event(&self) -> ClientPublishEvent {
        tokio::time::timeout(Duration::from_secs(5), self.events.lock().await.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

async fn broker(port: u16) -> Broker {
    let key = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(key.path(), SECRET).unwrap();
    let acl = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        acl.path(),
        "role writer topic $DB/# permission readwrite\n\
         role writer topic resp/# permission readwrite\n\
         role auditor topic audit/# permission readwrite\n",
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
    let (sender, events) = mpsc::channel(16);
    let config = BrokerConfig::default()
        .with_bind_address(SocketAddr::from(([127, 0, 0, 1], port)))
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: false,
            ..Default::default()
        })
        .with_auth(auth)
        .with_event_handler(Arc::new(Recorder(sender)));
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let auth = broker.auth_provider();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    Broker {
        addr,
        auth,
        events: Mutex::new(events),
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

async fn connected(broker: &Broker, client_id: &str, sub: &str, roles: &[&str]) -> MqttClient {
    let client = MqttClient::with_options(
        ConnectOptions::new(client_id)
            .with_authentication_method("JWT")
            .with_authentication_data(token(sub, roles))
            .with_automatic_reconnect(false),
    );
    client
        .connect(&format!("mqtt://{}", broker.addr))
        .await
        .unwrap();
    client
}

async fn request(client: &MqttClient, topic: &str, response_topic: &str) {
    client
        .publish_with_options(
            topic,
            b"request".to_vec(),
            PublishOptions {
                qos: QoS::AtLeastOnce,
                properties: PublishProperties {
                    response_topic: Some(response_topic.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

async fn may_publish(broker: &Broker, identity: Identity<'_>, topic: &str) -> bool {
    broker.auth.authorize_publish(identity, topic).await
}

#[tokio::test]
async fn a_publish_event_carries_the_roles_the_broker_authorized_it_with() {
    let broker = broker(32500).await;
    let alice = connected(&broker, "alice", "alice", &["writer"]).await;
    request(&alice, "$DB/users/create", "resp/alice").await;
    let event = broker.next_event().await;
    assert_eq!(&*event.client_id, "alice");
    assert_eq!(&*event.roles, ["writer".to_string()]);
    let response_topic = event.response_topic.clone().unwrap();
    assert!(may_publish(&broker, event.identity(), &event.topic).await);
    assert!(may_publish(&broker, event.identity(), &response_topic).await);
    assert!(
        !may_publish(
            &broker,
            Identity::new(&event.client_id, event.user_id.as_deref()),
            &response_topic
        )
        .await
    );
}

#[tokio::test]
async fn each_connection_of_a_user_has_its_own_roles_in_its_publish_events() {
    let broker = broker(32501).await;
    let laptop = connected(&broker, "alice-laptop", "alice", &["writer"]).await;
    let kiosk = connected(&broker, "alice-kiosk", "alice", &["auditor"]).await;
    request(&kiosk, "audit/log", "resp/alice-kiosk").await;
    let kiosk_event = broker.next_event().await;
    request(&laptop, "$DB/users/create", "resp/alice-laptop").await;
    let laptop_event = broker.next_event().await;
    assert_eq!(&*kiosk_event.client_id, "alice-kiosk");
    assert_eq!(&*kiosk_event.roles, ["auditor".to_string()]);
    assert_eq!(&*laptop_event.client_id, "alice-laptop");
    assert_eq!(&*laptop_event.roles, ["writer".to_string()]);
    assert!(may_publish(&broker, kiosk_event.identity(), &kiosk_event.topic).await);
    assert!(!may_publish(&broker, kiosk_event.identity(), "resp/alice-kiosk").await);
    assert!(may_publish(&broker, laptop_event.identity(), "resp/alice-laptop").await);
    assert!(!may_publish(&broker, laptop_event.identity(), "audit/log").await);
}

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
async fn a_publish_event_after_reauthentication_carries_the_new_roles() {
    let broker = broker(32502).await;
    let alice = connected(&broker, "alice", "alice", &["writer", "auditor"]).await;
    request(&alice, "audit/log", "resp/alice").await;
    let before = broker.next_event().await;
    alice
        .set_auth_handler(Token(token("alice", &["auditor"])))
        .await;
    alice.reauthenticate().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    request(&alice, "audit/log", "resp/alice").await;
    let after = broker.next_event().await;
    let mut roles_before = before.roles.to_vec();
    roles_before.sort();
    assert_eq!(roles_before, ["auditor", "writer"]);
    assert_eq!(&*after.roles, ["auditor".to_string()]);
    assert!(may_publish(&broker, before.identity(), "resp/alice").await);
    assert!(!may_publish(&broker, after.identity(), "resp/alice").await);
}

#[tokio::test]
async fn a_publish_event_after_a_session_takeover_carries_the_new_connection_roles() {
    let broker = broker(32503).await;
    let first = connected(&broker, "alice", "alice", &["writer"]).await;
    request(&first, "$DB/users/create", "resp/alice").await;
    let first_event = broker.next_event().await;
    let second = connected(&broker, "alice", "alice", &["auditor"]).await;
    request(&second, "audit/log", "resp/alice").await;
    let second_event = broker.next_event().await;
    assert_eq!(&*first_event.roles, ["writer".to_string()]);
    assert_eq!(&*second_event.roles, ["auditor".to_string()]);
    assert!(!may_publish(&broker, second_event.identity(), "resp/alice").await);
}
