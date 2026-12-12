//! Connection state management and reconnection logic

use crate::callback::CallbackId;
use crate::error::{MqttError, Result};
use crate::packet::subscribe::SubscribePacket;
use crate::packet::subscribe::SubscriptionOptions;
use crate::protocol::v5::properties::Properties;
use tokio::time::Duration;

use super::connection::{ConnectionEvent, ReconnectConfig};
use super::direct::{AutomaticReconnectLifecycle, DirectClientInner};
use super::direct::{StoredSubscription, SubscriptionCallback, SubscriptionPersistence};
use super::MqttClient;
use crate::transport::tls::TlsConfig;

#[cfg(feature = "transport-websocket")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebSocketSettings {
    /// The configuration set with `ConnectOptions::with_websocket_config`
    Configured,
    Redirected {
        keeps_tls: bool,
    },
}

/// What an automatic reconnection connects to
#[derive(Clone)]
pub(crate) enum Reconnection {
    /// The address given to `connect`
    Address(String),
    /// The TLS configuration given to `connect_with_tls`, used as it was given
    Tls(Box<TlsConfig>),
}

impl std::fmt::Display for Reconnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Address(address) => f.write_str(address),
            Self::Tls(config) => write!(f, "{} ({}) over TLS", config.addr, config.hostname),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ClientTransportType {
    Tcp,
    Tls,
    #[cfg(feature = "transport-websocket")]
    WebSocket(String, WebSocketSettings),
    #[cfg(feature = "transport-websocket")]
    WebSocketSecure(String, WebSocketSettings),
    #[cfg(feature = "transport-quic")]
    Quic,
    #[cfg(feature = "transport-quic")]
    QuicSecure,
}

impl ClientTransportType {
    pub(crate) fn redirected(self, keeps_tls: bool) -> Self {
        match (self, keeps_tls) {
            #[cfg(feature = "transport-websocket")]
            (Self::WebSocket(url, _), keeps_tls) => {
                Self::WebSocket(url, WebSocketSettings::Redirected { keeps_tls })
            }
            #[cfg(feature = "transport-websocket")]
            (Self::WebSocketSecure(url, _), keeps_tls) => {
                Self::WebSocketSecure(url, WebSocketSettings::Redirected { keeps_tls })
            }
            (other, _) => other,
        }
    }

    pub(crate) fn is_websocket_secure(&self) -> bool {
        match self {
            #[cfg(feature = "transport-websocket")]
            Self::WebSocketSecure(..) => true,
            _ => false,
        }
    }

    /// Whether the connection verifies the server's certificate: mqtts://,
    /// wss:// and quics://
    pub(crate) fn is_secure(&self) -> bool {
        match self {
            Self::Tls => true,
            #[cfg(feature = "transport-websocket")]
            Self::WebSocketSecure(..) => true,
            #[cfg(feature = "transport-quic")]
            Self::QuicSecure => true,
            _ => false,
        }
    }

    pub(crate) fn opens_concurrently(&self) -> bool {
        match self {
            #[cfg(feature = "transport-quic")]
            Self::Quic | Self::QuicSecure => true,
            _ => false,
        }
    }

    pub(crate) fn dials_by_url(&self) -> bool {
        match self {
            #[cfg(feature = "transport-websocket")]
            Self::WebSocket(..) | Self::WebSocketSecure(..) => true,
            _ => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct UnsettledRestore {
    rounds: u64,
    unsettled: Option<u64>,
}

impl UnsettledRestore {
    fn is_unsettled(&self) -> bool {
        self.unsettled.is_some()
    }

    fn begin(&mut self) -> u64 {
        self.rounds += 1;
        self.unsettled = Some(self.rounds);
        self.rounds
    }

    fn settle(&mut self, round: u64) {
        if self.unsettled == Some(round) {
            self.unsettled = None;
        }
    }
}

fn is_settled(restored: &Result<()>) -> bool {
    !matches!(
        restored,
        Err(MqttError::NotConnected
            | MqttError::OutcomeUnknown
            | MqttError::Timeout
            | MqttError::ConnectionError(_)
            | MqttError::ConnectionClosedByPeer
            | MqttError::ClientClosed
            | MqttError::Io(_))
    )
}

impl MqttClient {
    pub(crate) async fn trigger_connection_event(&self, event: ConnectionEvent) {
        super::fire_connection_event(&self.connection_event_callbacks, event).await;
    }

    #[cfg(feature = "transport-quic")]
    pub(crate) async fn recover_quic_flows(&self, session_resumed: bool) {
        let inner = self.inner.read().await;
        match inner.recover_flows(session_resumed).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(recovered = n, "Recovered QUIC flows after reconnect"),
            Err(e) => tracing::warn!(error = %e, "Failed to recover QUIC flows"),
        }
    }

    pub(crate) async fn restore_subscriptions_after_connect(
        &self,
        stored_subs: Vec<StoredSubscription>,
        session_resumed: bool,
    ) {
        if session_resumed && !self.unsettled_restore.lock().is_unsettled() {
            self.restore_callbacks(stored_subs).await;
            return;
        }
        let round = self.unsettled_restore.lock().begin();
        let plain_settled = self.resubscribe_stored(stored_subs).await;
        let ack_settled = self.restore_ack_subscriptions_after_lost_session().await;
        if plain_settled && ack_settled {
            self.unsettled_restore.lock().settle(round);
        }
    }

    async fn restore_callbacks(&self, stored_subs: Vec<StoredSubscription>) {
        if stored_subs.is_empty() {
            return;
        }
        tracing::info!("Session resumed, restoring {} callbacks", stored_subs.len());
        let inner = self.inner.read().await;
        for (topic, _, _, callback_id) in stored_subs {
            if !inner.callback_manager.restore_callback(callback_id) {
                tracing::warn!("Failed to restore callback for {topic}: not found in registry");
            }
        }
    }

    async fn resubscribe_stored(&self, stored_subs: Vec<StoredSubscription>) -> bool {
        if stored_subs.is_empty() {
            return true;
        }
        tracing::info!(
            "Session not resumed, restoring {} subscriptions",
            stored_subs.len()
        );
        let mut settled = true;
        for (topic, options, subscription_identifier, callback_id) in stored_subs {
            let restored = self
                .resubscribe_internal(&topic, options, subscription_identifier, callback_id)
                .await;
            if let Err(e) = &restored {
                tracing::warn!("Failed to restore subscription to {}: {}", topic, e);
            }
            settled &= is_settled(&restored);
        }
        settled
    }

    async fn restore_ack_subscriptions_after_lost_session(&self) -> bool {
        let inner = self.inner.read().await;
        let subs = inner.stored_ack_subscriptions.lock().clone();
        drop(inner);
        if subs.is_empty() {
            return true;
        }
        tracing::info!(
            "Session not resumed, re-subscribing {} deferred-ack subscription(s)",
            subs.len()
        );
        let mut settled = true;
        for (topic, options, subscription_identifier, callback_id) in subs {
            let restored = self
                .resubscribe_ack_internal(&topic, options, subscription_identifier, callback_id)
                .await;
            if let Err(e) = &restored {
                tracing::warn!("Failed to re-subscribe deferred-ack topic {topic}: {e}");
            }
            settled &= is_settled(&restored);
        }
        settled
    }

    async fn resubscribe_ack_internal(
        &self,
        topic: &str,
        options: SubscriptionOptions,
        subscription_identifier: Option<u32>,
        callback_id: CallbackId,
    ) -> Result<()> {
        self.resubscribe_skipping_persistence(topic, options, subscription_identifier, callback_id)
            .await
    }

    async fn resubscribe_skipping_persistence(
        &self,
        topic: &str,
        options: SubscriptionOptions,
        subscription_identifier: Option<u32>,
        callback_id: CallbackId,
    ) -> Result<()> {
        let inner = self.inner.read().await;
        let mut properties = Properties::new();
        if let Some(id) = subscription_identifier {
            properties.set_subscription_identifier(id);
        }
        let packet = SubscribePacket {
            packet_id: 0,
            filters: vec![crate::packet::subscribe::TopicFilter {
                filter: topic.to_string(),
                options,
            }],
            properties,
            protocol_version: inner.options.protocol_version.as_u8(),
        };
        let sent = inner
            .send_subscribe(
                packet,
                SubscriptionCallback::Restored(callback_id),
                SubscriptionPersistence::Skip,
            )
            .await?;
        drop(inner);
        sent.acknowledged().await?;
        Ok(())
    }

    /// Whether a reconnection started for connect number `connect` is to stop:
    /// reconnection was stopped, or the client was asked to connect since
    async fn is_reconnect_stopped(&self, connect: u64) -> bool {
        Self::reconnect_stopped(&*self.inner.read().await, connect)
    }

    fn reconnect_stopped(inner: &DirectClientInner, connect: u64) -> bool {
        inner.automatic_reconnect_lifecycle == AutomaticReconnectLifecycle::Stopped
            || inner.connects != connect
    }

    /// Reconnects whenever the connection made by connect number `connect` is
    /// lost, until reconnection is stopped or the client is asked to connect
    /// again
    pub(crate) async fn monitor_connection(&self, connect: u64) {
        tracing::info!("Starting connection monitor task");

        let failure = self.watch_connection(connect).await;

        {
            let mut monitored = self.monitored_connect.lock();
            if *monitored == Some(connect) {
                *monitored = None;
            }
        }

        if let Some(error) = failure {
            self.trigger_connection_event(ConnectionEvent::ReconnectFailed { error })
                .await;
        }
    }

    /// Reconnects for connect number `connect` until reconnection stops,
    /// returning the error it gave up on, if it did
    async fn watch_connection(&self, connect: u64) -> Option<MqttError> {
        loop {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
                () = self.monitor_wakeup.notified() => {}
            }

            if self.is_reconnect_stopped(connect).await {
                tracing::info!("Reconnection disabled, exiting connection monitor");
                return None;
            }

            let inner = self.inner.read().await;
            if !inner.is_connected() {
                if let Some(refusal) = inner
                    .ended_by_server_disconnect()
                    .filter(Self::refused_for_good)
                {
                    tracing::warn!("Not reconnecting: {refusal}");
                    return Some(refusal);
                }
                tracing::info!(
                    "Connection monitor detected disconnection, triggering reconnection logic"
                );

                let reconnect_config = inner.options.reconnect_config.clone();
                let reconnection = inner.reconnection.clone();
                drop(inner);

                if !reconnect_config.enabled {
                    tracing::info!("Reconnection disabled, exiting connection monitor");
                    return None;
                }

                let Some(reconnection) = reconnection else {
                    tracing::info!("No last address available for reconnection");
                    return Some(MqttError::ConnectionError(
                        "no address recorded for reconnection".to_string(),
                    ));
                };
                tracing::info!(
                    address = %reconnection,
                    "Starting reconnection attempt"
                );
                if let Err(e) = self
                    .attempt_reconnection(&reconnection, &reconnect_config, connect)
                    .await
                {
                    tracing::error!("Reconnection failed: {e}");
                    return Some(e);
                }
            }
        }
    }

    /// Attempt reconnection with exponential backoff
    ///
    /// # Errors
    ///
    /// Returns an error if max reconnection attempts exceeded
    pub(crate) async fn attempt_reconnection(
        &self,
        reconnection: &Reconnection,
        config: &ReconnectConfig,
        connect: u64,
    ) -> Result<()> {
        tracing::info!(
            address = %reconnection,
            max_attempts = ?config.max_attempts,
            initial_delay = ?config.initial_delay,
            "Starting reconnection loop"
        );

        let mut delay = config.initial_delay;

        loop {
            if self.is_reconnect_stopped(connect).await {
                tracing::info!("Automatic reconnect disabled, exiting reconnection loop");
                return Ok(());
            }

            let attempt = {
                let inner = self.inner.read().await;
                if inner.is_connected() {
                    tracing::info!("Already connected, stopping reconnection attempts");
                    return Ok(());
                }
                inner.reconnect_attempt + 1
            };

            tracing::info!(
                attempt = attempt,
                max_attempts = ?config.max_attempts,
                delay = ?delay,
                "Attempting reconnection #{}", attempt
            );

            if let Some(max) = config.max_attempts {
                if attempt > max {
                    tracing::error!(
                        attempt = attempt,
                        max_attempts = max,
                        "Max reconnection attempts exceeded"
                    );
                    return Err(MqttError::ConnectionError(
                        "Max reconnection attempts exceeded".to_string(),
                    ));
                }
            }

            self.trigger_connection_event(ConnectionEvent::Reconnecting { attempt })
                .await;

            tokio::time::sleep(delay).await;

            let connection_guard = self.connection_mutex.lock().await;

            {
                let mut inner = self.inner.write().await;
                if Self::reconnect_stopped(&inner, connect) {
                    tracing::info!("Automatic reconnect disabled before attempt, exiting");
                    return Ok(());
                }
                if inner.is_connected() {
                    tracing::info!("Connected during wait, stopping reconnection attempts");
                    return Ok(());
                }
                inner.reconnect_attempt = attempt;
            }

            tracing::info!(
                attempt = attempt,
                address = %reconnection,
                "Making connection attempt #{} to {}", attempt, reconnection
            );
            let reconnection_result = match reconnection {
                Reconnection::Address(address) => self.connect_internal(address).await,
                Reconnection::Tls(tls_config) => {
                    self.connect_with_tls_config(TlsConfig::clone(tls_config))
                        .await
                }
            };

            drop(connection_guard);

            match reconnection_result {
                Ok(_) => {
                    tracing::info!("Reconnected successfully after {} attempts", attempt);
                    return Ok(());
                }
                Err(e) if Self::refused_for_good(&e) => {
                    tracing::warn!("Reconnection attempt {attempt} refused for good: {e}");
                    return Err(e);
                }
                Err(e) => {
                    tracing::warn!("Reconnection attempt {} failed: {}", attempt, e);

                    delay =
                        Duration::try_from_secs_f64(delay.as_secs_f64() * config.backoff_factor())
                            .map_or(config.max_delay, |next| next.min(config.max_delay));
                }
            }
        }
    }

    /// Internal method to resubscribe with stored options and callback
    ///
    /// # Errors
    ///
    /// Returns an error if resubscription fails
    pub(crate) async fn resubscribe_internal(
        &self,
        topic: &str,
        options: SubscriptionOptions,
        subscription_identifier: Option<u32>,
        callback_id: CallbackId,
    ) -> Result<()> {
        let inner = self.inner.read().await;
        let _ = inner.callback_manager.restore_callback(callback_id);
        drop(inner);

        self.resubscribe_skipping_persistence(topic, options, subscription_identifier, callback_id)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ConnectOptions;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_connect_that_beats_a_reconnection_leaves_no_attempt_counted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("mqtt://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(&[0x20, 3, 0, 0, 0]).await;
                    while stream.read(&mut buf).await.unwrap_or(0) > 0 {}
                });
            }
        });
        let options = ConnectOptions::new("no-left-over").with_automatic_reconnect(false);
        let client = MqttClient::with_options(options.clone());
        let config = ReconnectConfig {
            enabled: true,
            initial_delay: Duration::from_millis(0),
            max_delay: Duration::from_millis(0),
            backoff_factor_tenths: 10,
            max_attempts: None,
        };
        for trial in 0..4000u64 {
            let monitor = client.clone();
            let target = Reconnection::Address(url.clone());
            let retry = config.clone();
            let connect = client.inner.read().await.connects;
            let spin = std::time::Duration::from_micros((trial % 60) * 10);
            let reconnection = tokio::spawn(async move {
                let started = std::time::Instant::now();
                while started.elapsed() < spin {
                    std::hint::spin_loop();
                }
                monitor.attempt_reconnection(&target, &retry, connect).await
            });
            let _ = client.connect_with_options(&url, options.clone()).await;
            tokio::time::timeout(std::time::Duration::from_secs(30), reconnection)
                .await
                .expect("the reconnection did not end")
                .unwrap()
                .unwrap();
            let left_over = std::mem::take(&mut client.inner.write().await.reconnect_attempt);
            assert_eq!(left_over, 0, "trial {trial}");
            let _ = client.disconnect_abnormally().await;
        }
    }

    #[tokio::test]
    async fn a_tls_connect_clears_the_attempt_count() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let chain = vec![rustls::pki_types::CertificateDer::from(
            cert.cert.der().to_vec(),
        )];
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(stream).await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tls.read(&mut buf).await;
            tls.write_all(&[0x20, 3, 0, 0, 0]).await.unwrap();
            while tls.read(&mut buf).await.unwrap_or(0) > 0 {}
        });
        let options = ConnectOptions::new("tls-count").with_automatic_reconnect(false);
        let client = MqttClient::with_options(options.clone());
        client.inner.write().await.reconnect_attempt = 3;
        let tls =
            crate::transport::tls::TlsConfig::new(addr, "localhost").with_verify_server_cert(false);
        client
            .connect_with_tls_and_options(tls, options)
            .await
            .unwrap();
        assert_eq!(client.inner.read().await.reconnect_attempt, 0);
    }
}
