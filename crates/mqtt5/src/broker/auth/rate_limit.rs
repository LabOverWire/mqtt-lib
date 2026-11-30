use crate::broker::auth::Identity;
use crate::error::Result;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::futures::Notified;
use tokio::sync::Notify;
use tracing::warn;

use crate::packet::connect::ConnectPacket;

use super::{AuthProvider, AuthResult, EnhancedAuthResult, EnhancedAuthStatus, ReasonCode};

type EnhancedAuthFuture<'a> = Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>>;

#[derive(Debug, Clone)]
struct RateLimitEntry {
    failures: u32,
    in_flight: u32,
    window_start: Instant,
}

enum Admission<'a> {
    Reserved(AttemptReservation<'a>),
    Refused,
    Busy,
}

pub struct AuthRateLimiter {
    ip_entries: Arc<Mutex<HashMap<IpAddr, RateLimitEntry>>>,
    username_entries: Arc<Mutex<HashMap<String, RateLimitEntry>>>,
    last_prune: Mutex<Instant>,
    settled: Notify,
    max_attempts: u32,
    window_duration: Duration,
    lockout_duration: Duration,
}

impl AuthRateLimiter {
    #[must_use]
    pub fn new(max_attempts: u32, window_secs: u64, lockout_secs: u64) -> Self {
        Self {
            ip_entries: Arc::new(Mutex::new(HashMap::new())),
            username_entries: Arc::new(Mutex::new(HashMap::new())),
            last_prune: Mutex::new(Instant::now()),
            settled: Notify::new(),
            max_attempts,
            window_duration: Duration::from_secs(window_secs),
            lockout_duration: Duration::from_secs(lockout_secs.max(window_secs)),
        }
    }

    #[must_use]
    pub fn check_rate_limit(&self, addr: IpAddr) -> bool {
        self.check_rate_limit_with_username(addr, None)
    }

    #[must_use]
    pub fn check_rate_limit_with_username(&self, addr: IpAddr, username: Option<&str>) -> bool {
        self.prune_if_due();
        let now = Instant::now();
        if !self.admits(&mut self.ip_entries.lock(), &addr, now) {
            return false;
        }
        if let Some(name) = username {
            if !self.admits(&mut self.username_entries.lock(), &name.to_string(), now) {
                warn!(username = %name, "rate limit exceeded for username, rejecting authentication");
                return false;
            }
        }
        true
    }

    fn admits<K: std::hash::Hash + Eq + std::fmt::Display>(
        &self,
        entries: &mut HashMap<K, RateLimitEntry>,
        key: &K,
        now: Instant,
    ) -> bool {
        let Some(entry) = entries.get_mut(key) else {
            return true;
        };
        if entry.failures >= self.max_attempts
            && now.duration_since(entry.window_start) < self.lockout_duration
        {
            warn!(key = %key, "rate limit exceeded, rejecting authentication");
            return false;
        }
        self.roll_window(entry, now);
        if entry.failures == 0 && entry.in_flight == 0 {
            entries.remove(key);
        }
        true
    }

    fn roll_window(&self, entry: &mut RateLimitEntry, now: Instant) {
        let lifetime = if entry.failures >= self.max_attempts {
            self.lockout_duration
        } else {
            self.window_duration
        };
        if now.duration_since(entry.window_start) >= lifetime {
            entry.failures = 0;
            entry.window_start = now;
        }
    }

    fn has_room<K: std::hash::Hash + Eq>(
        &self,
        entries: &HashMap<K, RateLimitEntry>,
        key: &K,
    ) -> bool {
        entries
            .get(key)
            .is_none_or(|entry| entry.failures + entry.in_flight < self.max_attempts)
    }

    pub async fn reserve_attempt(
        &self,
        addr: IpAddr,
        username: Option<&str>,
    ) -> Option<AttemptReservation<'_>> {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            match self.try_reserve(addr, username, settled.as_mut()) {
                Admission::Reserved(reservation) => return Some(reservation),
                Admission::Refused => return None,
                Admission::Busy => settled.await,
            }
        }
    }

    fn try_reserve(
        &self,
        addr: IpAddr,
        username: Option<&str>,
        settled: Pin<&mut Notified<'_>>,
    ) -> Admission<'_> {
        self.prune_if_due();
        let mut ip_entries = self.ip_entries.lock();
        let mut username_entries = self.username_entries.lock();
        let now = Instant::now();
        if !self.admits(&mut ip_entries, &addr, now) {
            return Admission::Refused;
        }
        let name = username.map(str::to_string);
        if let Some(name) = &name {
            if !self.admits(&mut username_entries, name, now) {
                warn!(username = %name, "rate limit exceeded for username, rejecting authentication");
                return Admission::Refused;
            }
        }
        let username_has_room = name
            .as_ref()
            .is_none_or(|name| self.has_room(&username_entries, name));
        if !self.has_room(&ip_entries, &addr) || !username_has_room {
            settled.enable();
            return Admission::Busy;
        }
        Self::start(&mut ip_entries, addr, now);
        if let Some(name) = &name {
            Self::start(&mut username_entries, name.clone(), now);
        }
        Admission::Reserved(AttemptReservation {
            limiter: self,
            addr,
            username: name,
            settled: false,
        })
    }

    fn start<K: std::hash::Hash + Eq>(
        entries: &mut HashMap<K, RateLimitEntry>,
        key: K,
        now: Instant,
    ) {
        entries
            .entry(key)
            .or_insert(RateLimitEntry {
                failures: 0,
                in_flight: 0,
                window_start: now,
            })
            .in_flight += 1;
    }

    fn finish<K: std::hash::Hash + Eq>(
        entries: &mut HashMap<K, RateLimitEntry>,
        key: &K,
        settle: impl FnOnce(&mut RateLimitEntry),
    ) {
        let Some(entry) = entries.get_mut(key) else {
            return;
        };
        entry.in_flight = entry.in_flight.saturating_sub(1);
        settle(entry);
        if entry.failures == 0 && entry.in_flight == 0 {
            entries.remove(key);
        }
    }

    pub fn record_attempt(&self, addr: IpAddr, success: bool) {
        self.record_attempt_with_username(addr, None, success);
    }

    pub fn record_attempt_with_username(
        &self,
        addr: IpAddr,
        username: Option<&str>,
        success: bool,
    ) {
        self.prune_if_due();
        let now = Instant::now();
        if !success {
            self.fail(&mut self.ip_entries.lock(), addr, now);
        }
        if let Some(name) = username {
            let mut username_entries = self.username_entries.lock();
            if success {
                Self::clear_failures(&mut username_entries, name);
            } else {
                self.fail(&mut username_entries, name.to_string(), now);
            }
        }
    }

    fn clear_failures(entries: &mut HashMap<String, RateLimitEntry>, name: &str) {
        let Some(entry) = entries.get_mut(name) else {
            return;
        };
        entry.failures = 0;
        if entry.in_flight == 0 {
            entries.remove(name);
        }
    }

    fn fail<K: std::hash::Hash + Eq>(
        &self,
        entries: &mut HashMap<K, RateLimitEntry>,
        key: K,
        now: Instant,
    ) {
        let entry = entries.entry(key).or_insert(RateLimitEntry {
            failures: 0,
            in_flight: 0,
            window_start: now,
        });
        self.count_failure(entry, now);
    }

    fn count_failure(&self, entry: &mut RateLimitEntry, now: Instant) {
        self.roll_window(entry, now);
        entry.failures += 1;
    }

    pub fn cleanup_expired(&self) {
        self.prune(Instant::now());
    }

    fn prune_if_due(&self) {
        let now = Instant::now();
        {
            let mut last_prune = self.last_prune.lock();
            if now.duration_since(*last_prune) < self.window_duration {
                return;
            }
            *last_prune = now;
        }
        self.prune(now);
    }

    fn prune(&self, now: Instant) {
        self.ip_entries
            .lock()
            .retain(|_, entry| self.is_live(entry, now));
        self.username_entries
            .lock()
            .retain(|_, entry| self.is_live(entry, now));
    }

    fn is_live(&self, entry: &RateLimitEntry, now: Instant) -> bool {
        let lifetime = if entry.failures >= self.max_attempts {
            self.lockout_duration
        } else {
            self.window_duration
        };
        entry.in_flight > 0 || now.duration_since(entry.window_start) < lifetime
    }
}

#[must_use]
pub struct AttemptReservation<'a> {
    limiter: &'a AuthRateLimiter,
    addr: IpAddr,
    username: Option<String>,
    settled: bool,
}

impl AttemptReservation<'_> {
    pub fn count_as_failure(mut self) {
        self.settled = true;
        let limiter = self.limiter;
        let now = Instant::now();
        AuthRateLimiter::finish(&mut limiter.ip_entries.lock(), &self.addr, |entry| {
            limiter.count_failure(entry, now);
        });
        if let Some(name) = &self.username {
            AuthRateLimiter::finish(&mut limiter.username_entries.lock(), name, |entry| {
                limiter.count_failure(entry, now);
            });
        }
        limiter.settled.notify_waiters();
    }

    pub fn release_successful(mut self) {
        self.settled = true;
        let limiter = self.limiter;
        AuthRateLimiter::finish(&mut limiter.ip_entries.lock(), &self.addr, |_| {});
        if let Some(name) = &self.username {
            AuthRateLimiter::finish(&mut limiter.username_entries.lock(), name, |entry| {
                entry.failures = 0;
            });
        }
        limiter.settled.notify_waiters();
    }
}

impl Drop for AttemptReservation<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let limiter = self.limiter;
        AuthRateLimiter::finish(&mut limiter.ip_entries.lock(), &self.addr, |_| {});
        if let Some(name) = &self.username {
            AuthRateLimiter::finish(&mut limiter.username_entries.lock(), name, |_| {});
        }
        limiter.settled.notify_waiters();
    }
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new(5, 60, 300)
    }
}

pub struct RateLimitedAuthProvider {
    inner: Arc<dyn AuthProvider>,
    rate_limiter: Arc<AuthRateLimiter>,
}

impl RateLimitedAuthProvider {
    pub fn new(inner: Arc<dyn AuthProvider>, rate_limiter: Arc<AuthRateLimiter>) -> Self {
        Self {
            inner,
            rate_limiter,
        }
    }

    pub fn with_default_limits(inner: Arc<dyn AuthProvider>) -> Self {
        Self::new(inner, Arc::new(AuthRateLimiter::default()))
    }

    fn limit_enhanced<'a>(
        &'a self,
        auth_method: &'a str,
        client_addr: SocketAddr,
        exchange: impl FnOnce() -> EnhancedAuthFuture<'a> + Send + 'a,
    ) -> EnhancedAuthFuture<'a> {
        Box::pin(async move {
            let Some(reservation) = self
                .rate_limiter
                .reserve_attempt(client_addr.ip(), None)
                .await
            else {
                return Ok(EnhancedAuthResult::fail_with_reason(
                    auth_method,
                    ReasonCode::ConnectionRateExceeded,
                    "Rate limit exceeded",
                ));
            };
            let outcome = exchange().await;
            if matches!(&outcome, Ok(result) if result.status == EnhancedAuthStatus::Failed) {
                reservation.count_as_failure();
            }
            outcome
        })
    }
}

impl AuthProvider for RateLimitedAuthProvider {
    fn authenticate<'a>(
        &'a self,
        connect: &'a ConnectPacket,
        client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async move {
            let Some(reservation) = self
                .rate_limiter
                .reserve_attempt(client_addr.ip(), connect.username.as_deref())
                .await
            else {
                return Ok(AuthResult::fail_with_reason(
                    ReasonCode::ConnectionRateExceeded,
                    "Rate limit exceeded".to_string(),
                ));
            };

            let result = self.inner.authenticate(connect, client_addr).await?;
            if result.authenticated {
                reservation.release_successful();
            } else {
                reservation.count_as_failure();
            }
            Ok(result)
        })
    }

    fn authorize_publish<'a>(
        &'a self,
        identity: Identity<'a>,
        topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { self.inner.authorize_publish(identity, topic).await })
    }

    fn authorize_subscribe<'a>(
        &'a self,
        identity: Identity<'a>,
        topic_filter: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { self.inner.authorize_subscribe(identity, topic_filter).await })
    }

    fn checks_delivery(&self) -> bool {
        self.inner.checks_delivery()
    }

    fn authorize_delivery<'a>(
        &'a self,
        identity: Identity<'a>,
        topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        self.inner.authorize_delivery(identity, topic)
    }

    fn supports_enhanced_auth(&self) -> bool {
        self.inner.supports_enhanced_auth()
    }

    fn authenticate_enhanced<'a>(
        &'a self,
        auth_method: &'a str,
        auth_data: Option<&'a [u8]>,
        client_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        self.inner
            .authenticate_enhanced(auth_method, auth_data, client_id)
    }

    fn authenticate_enhanced_from<'a>(
        &'a self,
        auth_method: &'a str,
        auth_data: Option<&'a [u8]>,
        client_id: &'a str,
        client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        self.limit_enhanced(auth_method, client_addr, move || {
            self.inner
                .authenticate_enhanced_from(auth_method, auth_data, client_id, client_addr)
        })
    }

    fn reauthenticate<'a>(
        &'a self,
        auth_method: &'a str,
        auth_data: Option<&'a [u8]>,
        client_id: &'a str,
        user_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        self.inner
            .reauthenticate(auth_method, auth_data, client_id, user_id)
    }

    fn reauthenticate_from<'a>(
        &'a self,
        auth_method: &'a str,
        auth_data: Option<&'a [u8]>,
        client_id: &'a str,
        user_id: Option<&'a str>,
        client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        self.limit_enhanced(auth_method, client_addr, move || {
            self.inner
                .reauthenticate_from(auth_method, auth_data, client_id, user_id, client_addr)
        })
    }

    fn cleanup_session<'a>(
        &'a self,
        user_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.inner.cleanup_session(user_id).await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    fn address(index: u16) -> IpAddr {
        IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, index))
    }

    fn tracked(limiter: &AuthRateLimiter) -> (usize, usize) {
        (
            limiter.ip_entries.lock().len(),
            limiter.username_entries.lock().len(),
        )
    }

    #[test]
    fn entries_no_longer_checked_are_pruned_after_the_window() {
        let limiter = AuthRateLimiter::new(3, 1, 1);
        for index in 0..100 {
            limiter.record_attempt_with_username(
                address(index),
                Some(&format!("user-{index}")),
                false,
            );
        }
        assert_eq!(tracked(&limiter), (100, 100));
        std::thread::sleep(Duration::from_millis(1100));
        assert!(limiter.check_rate_limit_with_username(address(1000), Some("someone-else")));
        assert_eq!(
            tracked(&limiter),
            (0, 0),
            "entries whose window ended must be removed without their key being checked again"
        );
    }

    #[test]
    fn locked_entries_outlive_the_window_until_the_lockout_ends() {
        let limiter = AuthRateLimiter::new(2, 1, 30);
        limiter.record_attempt(address(1), false);
        limiter.record_attempt(address(1), false);
        limiter.record_attempt(address(2), false);
        std::thread::sleep(Duration::from_millis(1100));
        limiter.record_attempt(address(3), false);
        assert_eq!(tracked(&limiter), (2, 0));
        assert!(!limiter.check_rate_limit(address(1)));
        assert!(limiter.check_rate_limit(address(2)));
    }

    #[tokio::test]
    async fn reserved_attempts_are_pruned_after_the_window() {
        let limiter = AuthRateLimiter::new(3, 1, 1);
        for index in 0..100 {
            limiter
                .reserve_attempt(address(index), Some(&format!("user-{index}")))
                .await
                .unwrap()
                .count_as_failure();
        }
        assert_eq!(tracked(&limiter), (100, 100));
        std::thread::sleep(Duration::from_millis(1100));
        limiter
            .reserve_attempt(address(1000), Some("someone-else"))
            .await
            .unwrap()
            .count_as_failure();
        assert_eq!(tracked(&limiter), (1, 1));
    }

    #[tokio::test]
    async fn entries_with_attempts_in_flight_survive_pruning() {
        let limiter = AuthRateLimiter::new(3, 1, 1);
        let running = limiter
            .reserve_attempt(address(1), Some("user"))
            .await
            .unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        limiter.cleanup_expired();
        assert_eq!(tracked(&limiter), (1, 1));
        running.count_as_failure();
        assert_eq!(limiter.ip_entries.lock()[&address(1)].failures, 1);
        assert_eq!(limiter.username_entries.lock()["user"].failures, 1);
    }

    #[tokio::test]
    async fn a_dropped_reservation_is_released() {
        let limiter = AuthRateLimiter::new(1, 60, 300);
        drop(
            limiter
                .reserve_attempt(address(1), Some("user"))
                .await
                .unwrap(),
        );
        assert_eq!(tracked(&limiter), (0, 0));
        assert!(limiter.check_rate_limit_with_username(address(1), Some("user")));
    }

    #[tokio::test]
    async fn a_failure_settled_after_the_window_rolled_over_counts_in_the_new_window() {
        let limiter = AuthRateLimiter::new(5, 1, 30);
        limiter
            .reserve_attempt(address(1), Some("user"))
            .await
            .unwrap()
            .count_as_failure();
        let earlier = limiter
            .reserve_attempt(address(1), Some("user"))
            .await
            .unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        limiter
            .reserve_attempt(address(1), Some("user"))
            .await
            .unwrap()
            .count_as_failure();
        drop(earlier);
        assert_eq!(limiter.ip_entries.lock()[&address(1)].failures, 1);
        assert_eq!(limiter.username_entries.lock()["user"].failures, 1);
        assert_eq!(limiter.ip_entries.lock()[&address(1)].in_flight, 0);
    }

    #[tokio::test]
    async fn an_attempt_over_a_full_budget_of_running_attempts_waits_for_one_to_settle() {
        let limiter = Arc::new(AuthRateLimiter::new(1, 60, 300));
        let running = limiter.reserve_attempt(address(1), None).await.unwrap();
        let waiting = {
            let limiter = Arc::clone(&limiter);
            tokio::spawn(async move {
                limiter
                    .reserve_attempt(address(1), None)
                    .await
                    .map(AttemptReservation::release_successful)
                    .is_some()
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        running.release_successful();
        assert!(waiting.await.unwrap());
        assert_eq!(tracked(&limiter), (0, 0));
    }

    #[tokio::test]
    async fn a_waiting_attempt_is_refused_once_the_running_one_fails() {
        let limiter = Arc::new(AuthRateLimiter::new(1, 60, 300));
        let running = limiter.reserve_attempt(address(1), None).await.unwrap();
        let waiting = {
            let limiter = Arc::clone(&limiter);
            tokio::spawn(async move { limiter.reserve_attempt(address(1), None).await.is_some() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        running.count_as_failure();
        assert!(!waiting.await.unwrap());
    }

    #[tokio::test]
    async fn an_abandoned_wait_holds_nothing() {
        let limiter = AuthRateLimiter::new(1, 60, 300);
        let running = limiter.reserve_attempt(address(1), None).await.unwrap();
        let abandoned = tokio::time::timeout(
            Duration::from_millis(50),
            limiter.reserve_attempt(address(1), None),
        )
        .await;
        assert!(abandoned.is_err());
        running.release_successful();
        assert_eq!(tracked(&limiter), (0, 0));
    }

    #[tokio::test]
    async fn a_username_success_clears_its_failures_but_keeps_other_running_attempts() {
        let limiter = AuthRateLimiter::new(3, 60, 300);
        limiter
            .reserve_attempt(address(1), Some("user"))
            .await
            .unwrap()
            .count_as_failure();
        let other = limiter
            .reserve_attempt(address(2), Some("user"))
            .await
            .unwrap();
        limiter
            .reserve_attempt(address(3), Some("user"))
            .await
            .unwrap()
            .release_successful();
        let entry = limiter.username_entries.lock()["user"].clone();
        assert_eq!((entry.failures, entry.in_flight), (0, 1));
        assert_eq!(limiter.ip_entries.lock()[&address(1)].failures, 1);
        other.count_as_failure();
        assert_eq!(limiter.username_entries.lock()["user"].failures, 1);
    }

    #[test]
    fn record_attempt_success_keeps_earlier_failures_of_the_address() {
        let limiter = AuthRateLimiter::new(2, 60, 300);
        limiter.record_attempt(address(1), false);
        limiter.record_attempt(address(1), false);
        assert!(!limiter.check_rate_limit(address(1)));
        limiter.record_attempt(address(1), true);
        assert!(!limiter.check_rate_limit(address(1)));
        assert_eq!(limiter.ip_entries.lock()[&address(1)].failures, 2);
    }

    #[test]
    fn cleanup_expired_keeps_counting_entries_inside_their_window() {
        let limiter = AuthRateLimiter::new(5, 30, 1);
        limiter.record_attempt(address(1), false);
        std::thread::sleep(Duration::from_millis(1100));
        limiter.cleanup_expired();
        assert_eq!(tracked(&limiter), (1, 0));
    }
}
