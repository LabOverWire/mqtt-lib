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

const METHOD: &str = "WINDOW";

fn address() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 40000)
}

#[derive(Default)]
struct CountingProvider {
    refusals: AtomicUsize,
}

impl AuthProvider for CountingProvider {
    fn authenticate<'a>(
        &'a self,
        connect: &'a ConnectPacket,
        _client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async move {
            if connect.username.as_deref() == Some("slow-error") {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                return Err(MqttError::ProtocolError("provider failure".to_string()));
            }
            self.refusals.fetch_add(1, Ordering::SeqCst);
            Ok(AuthResult::fail(ReasonCode::NotAuthorized))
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
        auth_data: Option<&'a [u8]>,
        _client_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        Box::pin(async move {
            if auth_data == Some(b"slow-continue") {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                return Ok(EnhancedAuthResult::continue_auth(
                    auth_method.to_string(),
                    None,
                ));
            }
            self.refusals.fetch_add(1, Ordering::SeqCst);
            Ok(EnhancedAuthResult::fail(
                auth_method,
                ReasonCode::NotAuthorized,
            ))
        })
    }
}

fn limited(inner: &Arc<CountingProvider>) -> Arc<RateLimitedAuthProvider> {
    Arc::new(RateLimitedAuthProvider::new(
        Arc::clone(inner) as Arc<dyn AuthProvider>,
        Arc::new(AuthRateLimiter::new(2, 1, 30)),
    ))
}

fn connect_as(user: &str) -> ConnectPacket {
    ConnectPacket::new(
        ConnectOptions::new(format!("c-{user}"))
            .with_credentials(user, Ulid::new().to_string())
            .protocol_options,
    )
}

async fn connect_refusals(straddle: bool) -> usize {
    let inner = Arc::new(CountingProvider::default());
    let provider = limited(&inner);
    if straddle {
        let provider = Arc::clone(&provider);
        tokio::spawn(async move {
            let outcome = provider
                .authenticate(&connect_as("slow-error"), address())
                .await;
            assert!(outcome.is_err());
        });
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    for n in 0..6 {
        let refused = provider
            .authenticate(&connect_as(&format!("u{n}")), address())
            .await
            .unwrap();
        assert!(!refused.authenticated);
    }
    if straddle {
        tokio::time::sleep(Duration::from_millis(600)).await;
        for n in 6..9 {
            let refused = provider
                .authenticate(&connect_as(&format!("u{n}")), address())
                .await
                .unwrap();
            assert!(!refused.authenticated);
        }
    }
    inner.refusals.load(Ordering::SeqCst)
}

async fn enhanced_step(
    provider: &RateLimitedAuthProvider,
    data: &'static [u8],
) -> EnhancedAuthResult {
    provider
        .authenticate_enhanced_from(METHOD, Some(data), "window", address())
        .await
        .unwrap()
}

#[tokio::test]
async fn control_connect_refusals_stop_at_max_attempts_inside_one_window() {
    assert_eq!(connect_refusals(false).await, 2);
}

#[tokio::test]
async fn a_connect_error_released_after_the_window_rolled_over_keeps_the_new_window_count() {
    assert_eq!(
        connect_refusals(true).await,
        2,
        "a release after the window rolled over must not lower the new window's count"
    );
}

#[tokio::test]
async fn control_enhanced_failures_stop_at_max_attempts_inside_one_window() {
    let inner = Arc::new(CountingProvider::default());
    let provider = limited(&inner);
    for _ in 0..4 {
        enhanced_step(&provider, b"bad").await;
    }
    assert_eq!(inner.refusals.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_enhanced_continue_released_after_the_window_rolled_over_keeps_the_new_window_count() {
    let inner = Arc::new(CountingProvider::default());
    let provider = limited(&inner);

    let straddling = {
        let provider = Arc::clone(&provider);
        tokio::spawn(async move { enhanced_step(&provider, b"slow-continue").await })
    };
    tokio::time::sleep(Duration::from_millis(1100)).await;

    assert_eq!(
        enhanced_step(&provider, b"bad").await.status,
        EnhancedAuthStatus::Failed
    );
    assert_eq!(
        straddling.await.unwrap().status,
        EnhancedAuthStatus::Continue
    );
    for _ in 0..3 {
        enhanced_step(&provider, b"bad").await;
    }

    let refusals = inner.refusals.load(Ordering::SeqCst);
    assert!(
        refusals <= 2,
        "max_attempts is 2, but the provider checked {refusals} failing steps inside one window"
    );
}

#[tokio::test]
async fn a_lockout_shorter_than_the_window_lasts_until_the_window_ends() {
    let limiter = AuthRateLimiter::new(2, 2, 1);
    let address = IpAddr::V4(Ipv4Addr::new(10, 8, 0, 1));
    let mut failures = 0;
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(1800) {
        if let Some(reservation) = limiter.reserve_attempt(address, None).await {
            reservation.count_as_failure();
            failures += 1;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        failures, 2,
        "failures reaching the provider inside one 2 s window with max_attempts 2 and a 1 s lockout"
    );
}

#[test]
fn cleanup_keeps_a_failure_that_is_still_inside_its_window() {
    let limiter = AuthRateLimiter::new(2, 60, 300);
    limiter.record_attempt(address().ip(), false);
    limiter.cleanup_expired();
    limiter.record_attempt(address().ip(), false);
    assert!(
        !limiter.check_rate_limit(address().ip()),
        "a cleanup dropped a failure inside its window, so two failures with max_attempts 2 did not lock the address"
    );
}
