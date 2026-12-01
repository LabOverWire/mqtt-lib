use mqtt5::broker::auth_mechanisms::generate_scram_credential_line_with_iterations;
use mqtt5::broker::config::{AuthConfig, BrokerConfig, StorageBackend, StorageConfig};
use mqtt5::broker::{
    AuthProvider, EnhancedAuthStatus, MqttBroker, ScramCredentialStore, ScramCredentials,
    ScramSha256AuthProvider,
};
use mqtt5::{AuthHandler, AuthResponse, ScramSha256AuthHandler};
use std::future::Future;
use std::pin::Pin;

type AuthFuture<'a, T> = Pin<Box<dyn Future<Output = mqtt5::Result<T>> + Send + 'a>>;
use mqtt5::types::ConnectOptions;
use mqtt5::MqttClient;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use ulid::Ulid;

const METHOD: &str = "SCRAM-SHA-256";

struct Slow(ScramSha256AuthHandler);

impl AuthHandler for Slow {
    fn handle_challenge<'a>(
        &'a self,
        m: &'a str,
        d: Option<&'a [u8]>,
    ) -> AuthFuture<'a, AuthResponse> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            self.0.handle_challenge(m, d).await
        })
    }
    fn initial_response<'a>(&'a self, m: &'a str) -> AuthFuture<'a, Option<Vec<u8>>> {
        self.0.initial_response(m)
    }
    fn complete_authentication<'a>(
        &'a self,
        m: &'a str,
        d: Option<&'a [u8]>,
    ) -> AuthFuture<'a, AuthResponse> {
        self.0.complete_authentication(m, d)
    }
}

async fn start(pw: &str) -> (SocketAddr, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scram.txt");
    std::fs::write(
        &path,
        format!(
            "{}\n",
            generate_scram_credential_line_with_iterations("alice", pw, 4096).unwrap()
        ),
    )
    .unwrap();
    let mut config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: false,
            ..Default::default()
        });
    config.auth_config = AuthConfig::new()
        .with_scram_file(path)
        .with_allow_anonymous(false);
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    (addr, dir)
}

async fn victim(addr: SocketAddr, pw: &str) -> mqtt5::Result<()> {
    let c =
        MqttClient::with_options(ConnectOptions::new("victim").with_authentication_method(METHOD));
    c.set_auth_handler(Slow(ScramSha256AuthHandler::new("alice", pw)))
        .await;
    c.connect(&format!("mqtt://{addr}")).await
}

#[tokio::test]
async fn control_victim_connects_without_interference() {
    let pw = Ulid::new().to_string();
    let (addr, _d) = start(&pw).await;
    assert!(victim(addr, &pw).await.is_ok());
}

#[tokio::test]
async fn a_connect_under_the_same_client_id_does_not_abort_a_pending_handshake() {
    let pw = Ulid::new().to_string();
    let (addr, _d) = start(&pw).await;
    let v = tokio::spawn({
        let pw = pw.clone();
        async move { victim(addr, &pw).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a =
        MqttClient::with_options(ConnectOptions::new("victim").with_authentication_method(METHOD));
    a.set_auth_handler(ScramSha256AuthHandler::new(
        "alice",
        Ulid::new().to_string(),
    ))
    .await;
    let attack = a.connect(&format!("mqtt://{addr}")).await;
    assert!(attack.is_err());
    let result = v.await.unwrap();
    assert!(result.is_ok(), "victim handshake aborted: {result:?}");
}

struct Store;

impl ScramCredentialStore for Store {
    fn get_credentials(&self, username: &str) -> Option<ScramCredentials> {
        (username == "alice").then(|| {
            ScramCredentials::from_password_with_iterations(&Ulid::new().to_string(), 4096).unwrap()
        })
    }
}

async fn client_first(
    provider: &ScramSha256AuthProvider<Store>,
    client_id: &str,
) -> EnhancedAuthStatus {
    provider
        .authenticate_enhanced(METHOD, Some(b"n,,n=alice,r=clientnonce"), client_id)
        .await
        .unwrap()
        .status
}

#[tokio::test]
async fn a_second_handshake_under_the_same_client_id_is_not_refused() {
    let provider = ScramSha256AuthProvider::new(Arc::new(Store));
    assert_eq!(
        client_first(&provider, "victim").await,
        EnhancedAuthStatus::Continue
    );
    assert_eq!(
        client_first(&provider, "victim").await,
        EnhancedAuthStatus::Continue
    );
}
