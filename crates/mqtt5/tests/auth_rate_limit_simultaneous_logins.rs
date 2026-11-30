#![cfg(feature = "broker")]

use mqtt5::broker::auth::{AuthProvider, AuthResult, Identity, PasswordAuthProvider};
use mqtt5::broker::config::{AuthConfig, StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::error::Result;
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::{ConnectOptions, MqttClient};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ulid::Ulid;

const CLIENTS: usize = 20;
const DEFAULT_MAX_ATTEMPTS: usize = 5;

fn base_config(auth: AuthConfig) -> BrokerConfig {
    BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: false,
            ..Default::default()
        })
        .with_auth(auth)
}

fn run(mut broker: MqttBroker) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let addr = broker.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    (addr, handle)
}

async fn connect_all(addr: SocketAddr, username: &str, password: &str) -> Vec<String> {
    let attempts = (0..CLIENTS)
        .map(|index| {
            let options = ConnectOptions::new(format!("simultaneous-{index}"))
                .with_credentials(username, password);
            tokio::spawn(async move {
                let client = MqttClient::with_options(options);
                client
                    .connect(&format!("mqtt://{addr}"))
                    .await
                    .map_err(|error| format!("{error}"))
            })
        })
        .collect::<Vec<_>>();
    let mut refusals = Vec::new();
    for attempt in attempts {
        if let Err(error) = attempt.await.unwrap() {
            refusals.push(error);
        }
    }
    refusals
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn simultaneous_correct_password_logins_from_one_address_all_succeed() {
    let password = Ulid::new().to_string();
    let dir = tempfile::tempdir().unwrap();
    let password_file = dir.path().join("passwords");
    let hash = PasswordAuthProvider::hash_password(&password).unwrap();
    std::fs::write(&password_file, format!("device:{hash}\n")).unwrap();
    let broker = MqttBroker::with_config(base_config(AuthConfig {
        allow_anonymous: false,
        password_file: Some(password_file),
        ..Default::default()
    }))
    .await
    .unwrap();
    let (addr, handle) = run(broker);

    let refusals = connect_all(addr, "device", &password).await;
    assert!(
        refusals.is_empty(),
        "{} of {CLIENTS} correct logins refused: {refusals:?}",
        refusals.len()
    );
    handle.abort();
}

struct CountingProvider {
    calls: AtomicUsize,
    password: String,
}

impl CountingProvider {
    fn new(password: &str) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            password: password.to_string(),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AuthProvider for CountingProvider {
    fn authenticate<'a>(
        &'a self,
        connect: &'a ConnectPacket,
        _client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            if connect.password.as_deref() == Some(self.password.as_bytes()) {
                Ok(AuthResult::success_with_user(
                    connect.username.clone().unwrap_or_default(),
                ))
            } else {
                Ok(AuthResult::fail(ReasonCode::BadUsernameOrPassword))
            }
        })
    }

    fn authorize_publish<'a>(
        &'a self,
        _identity: Identity<'a>,
        _topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }

    fn authorize_subscribe<'a>(
        &'a self,
        _identity: Identity<'a>,
        _topic_filter: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }
}

async fn start_with_installed(
    provider: &Arc<CountingProvider>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let broker = MqttBroker::with_config(base_config(AuthConfig {
        allow_anonymous: true,
        ..Default::default()
    }))
    .await
    .unwrap()
    .with_auth_provider(Arc::clone(provider) as Arc<dyn AuthProvider>);
    run(broker)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn simultaneous_correct_logins_through_an_installed_provider_all_succeed() {
    let password = Ulid::new().to_string();
    let provider = CountingProvider::new(&password);
    let (addr, handle) = start_with_installed(&provider).await;

    let refusals = connect_all(addr, "device", &password).await;
    assert!(
        refusals.is_empty(),
        "{} of {CLIENTS} correct logins refused: {refusals:?}",
        refusals.len()
    );
    assert_eq!(provider.calls(), CLIENTS);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn simultaneous_wrong_guesses_reach_the_provider_at_most_max_attempts_times() {
    let provider = CountingProvider::new(&Ulid::new().to_string());
    let (addr, handle) = start_with_installed(&provider).await;

    let refusals = connect_all(addr, "device", &Ulid::new().to_string()).await;
    assert_eq!(refusals.len(), CLIENTS, "every wrong guess must be refused");
    assert_eq!(
        provider.calls(),
        DEFAULT_MAX_ATTEMPTS,
        "only the attempts within the limit may reach the provider"
    );
    handle.abort();
}
