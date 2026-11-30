#![cfg(feature = "broker")]

use mqtt5::broker::auth::{
    AuthProvider, AuthRateLimiter, AuthResult, EnhancedAuthResult, EnhancedAuthStatus, Identity,
    RateLimitedAuthProvider,
};
use mqtt5::error::{MqttError, Result};
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::types::ConnectOptions;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ulid::Ulid;

const MAX_ATTEMPTS: u32 = 3;

fn address() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 40000)
}

#[derive(Clone, Copy)]
enum Outcome {
    Reject,
    Accept,
    Fail,
}

struct SlowProvider {
    calls: AtomicUsize,
    outcome: Outcome,
}

impl SlowProvider {
    fn new(outcome: Outcome) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            outcome,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AuthProvider for SlowProvider {
    fn authenticate<'a>(
        &'a self,
        _connect: &'a ConnectPacket,
        _client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            match self.outcome {
                Outcome::Reject => Ok(AuthResult::fail(ReasonCode::NotAuthorized)),
                Outcome::Accept => Ok(AuthResult::success()),
                Outcome::Fail => Err(MqttError::ProtocolError("provider failure".to_string())),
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

    fn supports_enhanced_auth(&self) -> bool {
        true
    }

    fn authenticate_enhanced<'a>(
        &'a self,
        auth_method: &'a str,
        _auth_data: Option<&'a [u8]>,
        _client_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            match self.outcome {
                Outcome::Reject => Ok(EnhancedAuthResult::fail(
                    auth_method,
                    ReasonCode::NotAuthorized,
                )),
                Outcome::Accept => Ok(EnhancedAuthResult::success(auth_method)),
                Outcome::Fail => Err(MqttError::ProtocolError("provider failure".to_string())),
            }
        })
    }
}

fn limited(inner: &Arc<SlowProvider>) -> Arc<RateLimitedAuthProvider> {
    Arc::new(RateLimitedAuthProvider::new(
        Arc::clone(inner) as Arc<dyn AuthProvider>,
        Arc::new(AuthRateLimiter::new(MAX_ATTEMPTS, 60, 300)),
    ))
}

fn connect_as(user: &str) -> ConnectPacket {
    ConnectPacket::new(
        ConnectOptions::new(format!("client-{user}"))
            .with_credentials(user, Ulid::new().to_string())
            .protocol_options,
    )
}

#[tokio::test]
async fn control_sequential_failures_lock_the_address_out() {
    let inner = SlowProvider::new(Outcome::Reject);
    let provider = limited(&inner);
    for n in 0..MAX_ATTEMPTS {
        let result = provider
            .authenticate(&connect_as(&format!("user{n}")), address())
            .await
            .unwrap();
        assert_eq!(result.reason_code, ReasonCode::NotAuthorized);
    }
    let locked = provider
        .authenticate(&connect_as("another"), address())
        .await
        .unwrap();
    assert_eq!(locked.reason_code, ReasonCode::ConnectionRateExceeded);
    assert_eq!(inner.calls(), MAX_ATTEMPTS as usize);
}

#[tokio::test]
async fn concurrent_attempts_from_one_address_stay_within_max_attempts() {
    let inner = SlowProvider::new(Outcome::Reject);
    let provider = limited(&inner);
    let attempts = (0..50)
        .map(|n| {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move {
                provider
                    .authenticate(&connect_as(&format!("user{n}")), address())
                    .await
                    .unwrap()
                    .authenticated
            })
        })
        .collect::<Vec<_>>();
    for attempt in attempts {
        assert!(!attempt.await.unwrap());
    }
    assert_eq!(inner.calls(), MAX_ATTEMPTS as usize);
}

#[tokio::test]
async fn concurrent_attempts_for_one_username_stay_within_max_attempts() {
    let inner = SlowProvider::new(Outcome::Reject);
    let provider = limited(&inner);
    let attempts = (0..50u8)
        .map(|n| {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move {
                let from = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 1, n)), 40000);
                provider
                    .authenticate(&connect_as("alice"), from)
                    .await
                    .unwrap()
                    .authenticated
            })
        })
        .collect::<Vec<_>>();
    for attempt in attempts {
        assert!(!attempt.await.unwrap());
    }
    assert_eq!(inner.calls(), MAX_ATTEMPTS as usize);
}

#[tokio::test]
async fn successful_concurrent_logins_are_not_limited() {
    let inner = SlowProvider::new(Outcome::Accept);
    let provider = limited(&inner);
    let attempts = (0..MAX_ATTEMPTS)
        .map(|n| {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move {
                provider
                    .authenticate(&connect_as(&format!("user{n}")), address())
                    .await
                    .unwrap()
                    .authenticated
            })
        })
        .collect::<Vec<_>>();
    for attempt in attempts {
        assert!(attempt.await.unwrap());
    }
    let after = provider
        .authenticate(&connect_as("later"), address())
        .await
        .unwrap();
    assert!(after.authenticated);
}

#[tokio::test]
async fn provider_errors_do_not_count_against_the_limit() {
    let inner = SlowProvider::new(Outcome::Fail);
    let provider = limited(&inner);
    for n in 0..(MAX_ATTEMPTS * 3) {
        let result = provider
            .authenticate(&connect_as(&format!("user{n}")), address())
            .await;
        assert!(result.is_err());
    }
    assert_eq!(inner.calls(), (MAX_ATTEMPTS * 3) as usize);
}

#[tokio::test]
async fn excess_concurrent_logins_are_turned_away_without_a_lockout() {
    let inner = SlowProvider::new(Outcome::Accept);
    let provider = limited(&inner);
    let attempts = (0..MAX_ATTEMPTS + 2)
        .map(|n| {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move {
                provider
                    .authenticate(&connect_as(&format!("user{n}")), address())
                    .await
                    .unwrap()
            })
        })
        .collect::<Vec<_>>();
    let mut turned_away = 0;
    for attempt in attempts {
        let result = attempt.await.unwrap();
        if !result.authenticated {
            assert_eq!(result.reason_code, ReasonCode::ConnectionRateExceeded);
            turned_away += 1;
        }
    }
    assert_eq!(turned_away, 2);
    let retry = provider
        .authenticate(&connect_as("retry"), address())
        .await
        .unwrap();
    assert!(retry.authenticated);
}

async fn enhanced_status(provider: &RateLimitedAuthProvider) -> Result<EnhancedAuthStatus> {
    provider
        .authenticate_enhanced_from("SLOW", Some(b"response"), "client", address())
        .await
        .map(|result| result.status)
}

#[tokio::test]
async fn concurrent_enhanced_exchanges_from_one_address_stay_within_max_attempts() {
    let inner = SlowProvider::new(Outcome::Reject);
    let provider = limited(&inner);
    let attempts = (0..50)
        .map(|_| {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move { enhanced_status(&provider).await.unwrap() })
        })
        .collect::<Vec<_>>();
    for attempt in attempts {
        assert_eq!(attempt.await.unwrap(), EnhancedAuthStatus::Failed);
    }
    assert_eq!(inner.calls(), MAX_ATTEMPTS as usize);
}

#[tokio::test]
async fn successful_enhanced_exchanges_are_not_counted() {
    let inner = SlowProvider::new(Outcome::Accept);
    let provider = limited(&inner);
    for _ in 0..(MAX_ATTEMPTS * 3) {
        assert_eq!(
            enhanced_status(&provider).await.unwrap(),
            EnhancedAuthStatus::Success
        );
    }
    assert_eq!(inner.calls(), (MAX_ATTEMPTS * 3) as usize);
}

#[tokio::test]
async fn enhanced_provider_errors_are_not_counted() {
    let inner = SlowProvider::new(Outcome::Fail);
    let provider = limited(&inner);
    for _ in 0..(MAX_ATTEMPTS * 3) {
        assert!(enhanced_status(&provider).await.is_err());
    }
    assert_eq!(inner.calls(), (MAX_ATTEMPTS * 3) as usize);
}
