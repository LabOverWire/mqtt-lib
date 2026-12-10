//! MQTT v5.0 Client - Direct Async Implementation
//!
//! This client uses direct async/await patterns throughout.

use crate::callback::PublishCallback;
use crate::error::{MqttError, Result};
use crate::packet::publish::PublishPacket;
use crate::packet::subscribe::{SubscribePacket, SubscriptionOptions, TopicFilter};
use crate::packet::unsubscribe::UnsubscribePacket;
use crate::protocol::v5::properties::Properties;
use crate::session::flow_control::FlowControlManager;
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::tls::TlsConfig;
use crate::types::{ConnectOptions, ConnectResult, PublishOptions, SubscribeOptions};
use crate::QoS;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::instrument;

mod auth_handler;
pub mod auth_handlers;
mod builders;
mod connection;
#[cfg(not(target_arch = "wasm32"))]
mod direct;
#[cfg(feature = "transport-quic")]
pub(crate) use direct::{Flush, RoomReservation, UnifiedWriter};
mod error_recovery;
mod inner;
pub mod mock;
mod publish_outcome;
mod retry;
mod state;
pub mod r#trait;

pub use auth_handler::{AuthHandler, AuthResponse};
pub use auth_handlers::{JwtAuthHandler, PlainAuthHandler, ScramSha256AuthHandler};

pub use self::connection::{ConnectionEvent, DisconnectReason, ReconnectConfig};
pub use self::error_recovery::{
    is_recoverable, retry_delay, ErrorRecoveryConfig, RecoverableError, RetryState,
};
pub use self::mock::{MockCall, MockMqttClient};
pub use self::publish_outcome::{
    Delivery, IndeterminateReason, PublishHandle, PublishOutcome, PublishRejection, PublishResult,
};
pub use self::r#trait::MqttClientTrait;

pub use builders::ConnectionEventCallback;

pub(crate) async fn fire_connection_event(
    callbacks: &tokio::sync::RwLock<Vec<ConnectionEventCallback>>,
    event: ConnectionEvent,
) {
    let callbacks = callbacks.read().await.clone();
    for callback in callbacks {
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(event.clone())));
        if let Err(payload) = outcome {
            tracing::error!(
                ?event,
                "connection event callback panicked: {}",
                crate::callback::panic_message(&*payload)
            );
        }
    }
}

pub use self::direct::AckToken;
use self::direct::AutomaticReconnectLifecycle;
#[cfg(not(target_arch = "wasm32"))]
use self::direct::{
    DirectClientInner, QuotaClaim, ReadyPublish, StagedPublish, Transmitted, Written,
};

/// Thread-safe MQTT v5.0 client
///
/// # Examples
///
/// ## Basic usage
///
/// ```rust,no_run
/// use mqtt5::MqttClient;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let client = MqttClient::new("my-client-id");
///
///     client.connect("mqtt://localhost:1883").await?;
///
///     client.subscribe("temperature/room1", |msg| {
///         println!("Received: {} on topic {}",
///                  String::from_utf8_lossy(&msg.payload),
///                  msg.topic);
///     }).await?;
///
///     client.publish("temperature/room1", b"22.5").await?;
///
///     client.disconnect().await?;
///     Ok(())
/// }
/// ```
///
/// ## Advanced usage with options
///
/// ```rust,no_run
/// use mqtt5::{MqttClient, ConnectOptions, PublishOptions, QoS};
/// use std::time::Duration;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let options = ConnectOptions::new("my-client")
///         .with_clean_start(true)
///         .with_keep_alive(Duration::from_secs(30))
///         .with_credentials("user", b"pass");
///
///     let client = MqttClient::with_options(options);
///
///     client.connect("mqtts://broker.example.com:8883").await?;
///
///     let mut pub_options = PublishOptions::default();
///     pub_options.qos = QoS::ExactlyOnce;
///     pub_options.retain = true;
///
///     client.publish_with_options(
///         "status/device1",
///         b"online",
///         pub_options
///     ).await?;
///
///     Ok(())
/// }
/// ```
#[derive(Clone)]
pub struct MqttClient {
    pub(crate) inner: Arc<RwLock<DirectClientInner>>,
    pub(crate) connected: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) disconnect_requests: Arc<direct::DisconnectRequests>,
    pub(crate) connection_event_callbacks: Arc<RwLock<Vec<ConnectionEventCallback>>>,
    pub(crate) error_recovery_config: Arc<RwLock<error_recovery::ErrorRecoveryConfig>>,
    pub(crate) connection_mutex: Arc<tokio::sync::Mutex<()>>,
    pub(crate) monitor_wakeup: Arc<tokio::sync::Notify>,
    pub(crate) cancelled_connect: Arc<parking_lot::Mutex<Option<inner::ReplacedByConnect>>>,
    pub(crate) monitored_connect: Arc<parking_lot::Mutex<Option<u64>>>,
    pub(crate) unsettled_restore: Arc<parking_lot::Mutex<state::UnsettledRestore>>,
    pub(crate) tls_config: Arc<RwLock<StoredTlsConfig>>,
    pub(crate) transport_config: Arc<RwLock<crate::transport::ClientTransportConfig>>,
    #[cfg(feature = "transport-quic")]
    pub(crate) quic_client_config: Arc<RwLock<Option<(inner::QuicBuiltFor, quinn::ClientConfig)>>>,
}

/// The TLS configuration stored for connections made from a URL, and how many
/// times it has been stored: a QUIC configuration kept for early data is used
/// again only with the one it was built from
#[derive(Default)]
pub(crate) struct StoredTlsConfig {
    pub(crate) config: Option<TlsConfig>,
    pub(crate) times_stored: u64,
}

impl StoredTlsConfig {
    pub(crate) fn store(&mut self, config: TlsConfig) {
        self.config = Some(config);
        self.times_stored += 1;
    }

    pub(crate) fn restore(&mut self, config: Option<TlsConfig>, times_stored: u64) {
        if self.times_stored == times_stored {
            self.config = config;
            self.times_stored += 1;
        }
    }
}

impl MqttClient {
    /// Checks if the client is connected
    pub fn is_connected(&self) -> impl Future<Output = bool> + Send + 'static {
        let connected = Arc::clone(&self.connected);
        async move { connected.load(std::sync::atomic::Ordering::SeqCst) }
    }

    #[cfg(feature = "broker")]
    pub(crate) async fn subscription_identifiers_available(&self) -> bool {
        self.inner.read().await.subscription_identifiers_available()
    }

    #[cfg(feature = "broker")]
    pub(crate) async fn pubrels_awaiting_pubcomp(&self) -> Vec<u16> {
        self.inner.read().await.pubrels_awaiting_pubcomp().await
    }

    #[cfg(feature = "broker")]
    pub(crate) async fn forget_ack_subscriptions(&self) {
        self.inner
            .read()
            .await
            .stored_ack_subscriptions
            .lock()
            .clear();
    }

    /// Returns the keep-alive interval currently in effect.
    ///
    /// On MQTT v5 this reflects the value after `ServerKeepAlive` negotiation:
    /// if the broker returned a `ServerKeepAlive` property in CONNACK the
    /// returned value matches the broker-imposed interval, otherwise it matches
    /// the value passed to [`ConnectOptions::with_keep_alive`].
    ///
    /// Per `[MQTT-3.2.2-22]` a broker-returned `ServerKeepAlive` always wins,
    /// including the case where the client requested `Duration::ZERO`
    /// (disabled): a non-zero `ServerKeepAlive` will re-enable keep-alive on
    /// the connection. A `ServerKeepAlive` of zero disables keep-alive.
    ///
    /// Before the first successful `connect()` call this returns the value
    /// configured on the [`ConnectOptions`]. A returned value of
    /// `Duration::ZERO` means keep-alive is disabled.
    pub async fn keep_alive(&self) -> std::time::Duration {
        self.inner.read().await.negotiated_keep_alive()
    }

    /// Gets the client ID
    pub async fn client_id(&self) -> String {
        self.inner
            .read()
            .await
            .session
            .read()
            .await
            .client_id()
            .to_string()
    }

    /// Sets a callback for connection events
    ///
    /// The callback receives every [`ConnectionEvent`]: `Connecting` on the initial connect,
    /// `Connected` on each accepted `CONNACK`, `Reconnecting` before each automatic retry,
    /// `ReconnectFailed` when automatic reconnection gives up, and `Disconnected` with the
    /// cause whenever the connection ends. Each connection emits at most one `Disconnected`.
    /// Callbacks run inline on the client's tasks, so keep them short and non-blocking.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use mqtt5::{MqttClient, ConnectionEvent, DisconnectReason};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = MqttClient::new("my-client");
    ///
    /// client.on_connection_event(|event| {
    ///     match event {
    ///         ConnectionEvent::Connecting => {
    ///             println!("Connecting...");
    ///         }
    ///         ConnectionEvent::Connected { session_present, keep_alive } => {
    ///             println!("Connected! Session present: {session_present}, keep-alive: {keep_alive:?}");
    ///         }
    ///         ConnectionEvent::Disconnected { reason } => {
    ///             println!("Disconnected: {:?}", reason);
    ///         }
    ///         ConnectionEvent::Reconnecting { attempt } => {
    ///             println!("Reconnecting attempt {}", attempt);
    ///         }
    ///         ConnectionEvent::ReconnectFailed { error } => {
    ///             println!("Reconnection failed: {error}");
    ///         }
    ///         _ => {}
    ///     }
    /// }).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the callback storage is inaccessible
    pub async fn on_connection_event<F>(&self, callback: F) -> Result<()>
    where
        F: Fn(ConnectionEvent) + Send + Sync + 'static,
    {
        let mut callbacks = self.connection_event_callbacks.write().await;
        callbacks.push(Arc::new(callback));
        Ok(())
    }

    /// Connects to the MQTT broker with default options
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use mqtt5::MqttClient;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = MqttClient::new("my-client");
    ///
    /// // Connect via TCP
    /// client.connect("mqtt://broker.example.com:1883").await?;
    ///
    /// // Or connect via TLS
    /// // client.connect("mqtts://secure.broker.com:8883").await?;
    ///
    /// // Or use just host:port (defaults to TCP)
    /// // client.connect("localhost:1883").await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if connection fails, address is invalid, or transport cannot be established
    #[instrument(skip(self))]
    pub async fn connect(&self, address: &str) -> Result<()> {
        let client_id = self.client_id().await;
        tracing::trace!(client_id = %client_id, address = %address, "MQTT CLIENT - connect() method called");
        tracing::info!(client_id = %client_id, address = %address, "Initiating MQTT connection");

        let result = {
            let connection_guard = self.connection_mutex.lock().await;
            self.settle_cancelled_connect().await;
            let options = self.inner.read().await.options.clone();
            let result = self.connect_with_options_internal(address, options).await;
            drop(connection_guard);
            result
        };

        match result {
            Ok(connect_result) => {
                tracing::info!(client_id = %client_id, session_present = %connect_result.session_present, "Successfully connected to MQTT broker");
                Ok(())
            }
            Err(e) => {
                tracing::error!(client_id = %client_id, error = %e, "Failed to connect to MQTT broker");
                Err(e)
            }
        }
    }

    /// Connects to the MQTT broker with custom options
    ///
    /// Returns `session_present` flag from CONNACK
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    #[instrument(skip(self, options), fields(client_id = %options.client_id, clean_start = %options.clean_start), level = "debug")]
    pub async fn connect_with_options(
        &self,
        address: &str,
        options: ConnectOptions,
    ) -> Result<ConnectResult> {
        let connection_guard = self.connection_mutex.lock().await;
        self.settle_cancelled_connect().await;
        let result = self.connect_with_options_internal(address, options).await;
        drop(connection_guard);
        result
    }

    /// Connects to the MQTT broker using a custom TLS configuration
    ///
    /// Automatic reconnections connect with the same configuration, unless
    /// the options turn them off
    /// ([`ConnectOptions::with_automatic_reconnect`]). A server redirect is
    /// followed with it too, to an mqtts:// address only. It is also stored
    /// for later connections made from a URL, as with `set_tls_config`.
    ///
    /// # Errors
    ///
    /// Returns an error if connection fails or TLS configuration is invalid
    pub async fn connect_with_tls(
        &self,
        tls_config: crate::transport::tls::TlsConfig,
    ) -> Result<()> {
        let connection_guard = self.connection_mutex.lock().await;
        self.settle_cancelled_connect().await;
        let options = self.inner.read().await.options.clone();
        let result = self
            .connect_with_tls_and_options_internal(tls_config, options)
            .await;
        drop(connection_guard);
        result.map(|_| ())
    }

    /// Connects to the MQTT broker using custom TLS configuration and connect options
    ///
    /// Returns `session_present` flag from CONNACK. The configuration is used
    /// as with [`connect_with_tls`](Self::connect_with_tls).
    ///
    /// # Errors
    ///
    /// Returns an error if connection fails or configuration is invalid
    pub async fn connect_with_tls_and_options(
        &self,
        tls_config: crate::transport::tls::TlsConfig,
        options: ConnectOptions,
    ) -> Result<ConnectResult> {
        let connection_guard = self.connection_mutex.lock().await;
        self.settle_cancelled_connect().await;
        let result = self
            .connect_with_tls_and_options_internal(tls_config, options)
            .await;
        drop(connection_guard);
        result
    }

    /// Disconnects from the MQTT broker
    ///
    /// Once the client has started closing the connection, dropping the returned future
    /// does not stop it: the disconnect finishes in the background and still fires
    /// [`ConnectionEvent::Disconnected`]. Dropped before that,
    /// it leaves a connected client connected. A connect that is waiting for its CONNACK
    /// stops and returns an error once it sees the request, even if the returned future
    /// is dropped afterwards; a future dropped before that leaves the connect waiting.
    /// An automatic reconnection stopped this way is tried again unless the disconnect
    /// completes.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    #[instrument(skip(self))]
    pub async fn disconnect(&self) -> Result<()> {
        let request = self.disconnect_requests.begin();
        let client_id = self.client_id().await;
        tracing::info!(client_id = %client_id, "Initiating MQTT disconnect");

        let mut inner = Arc::clone(&self.inner).write_owned().await;
        request.carry_out();
        inner.automatic_reconnect_lifecycle = AutomaticReconnectLifecycle::Stopped;
        self.monitor_wakeup.notify_one();
        let callbacks = Arc::clone(&self.connection_event_callbacks);
        let disconnected = tokio::spawn(async move {
            let disconnected = inner.disconnect().await;
            if disconnected.is_ok() {
                fire_connection_event(
                    &callbacks,
                    ConnectionEvent::Disconnected {
                        reason: DisconnectReason::ClientInitiated,
                    },
                )
                .await;
            }
            disconnected
        })
        .await
        .unwrap_or_else(|e| Err(MqttError::ConnectionError(format!("disconnect task: {e}"))));
        match disconnected {
            Ok(()) => {
                tracing::info!(client_id = %client_id, "Successfully disconnected from MQTT broker");
                Ok(())
            }
            Err(e) => {
                tracing::error!(client_id = %client_id, error = %e, "Failed to disconnect from MQTT broker");
                Err(e)
            }
        }
    }

    /// Publishes a message to a topic
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    #[instrument(skip(self, topic, payload))]
    pub async fn publish(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
    ) -> Result<PublishResult> {
        let options = PublishOptions::default();
        self.publish_with_options(topic, payload, options).await
    }

    /// Publishes a message to a topic with specific `QoS` (compatibility method)
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn publish_qos(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
        qos: QoS,
    ) -> Result<PublishResult> {
        let options = PublishOptions {
            qos,
            ..Default::default()
        };
        self.publish_with_options(topic, payload, options).await
    }

    /// Publishes a message with custom options
    ///
    /// Returns [`PublishResult::Sent`] once a live publish is written (`QoS` 0) or
    /// acknowledged (`QoS` 1/2). Returns [`PublishResult::Queued`] when a `QoS` 1/2
    /// publish is queued while disconnected, or when it was sent but the connection
    /// ended, the client disconnected or the acknowledgement did not arrive in time;
    /// await its handle for the eventual [`crate::PublishOutcome`].
    ///
    /// A publish waits before it is committed while 1 MiB or more is already waiting to
    /// be written on its connection or stream, and goes ahead, whatever its size, once
    /// less than 1 MiB is pending. Over QUIC with
    /// `StreamStrategy::DataPerTopic` or `StreamStrategy::DataPerSubscription`, a
    /// publish to a topic that has no cached data stream waits while all cached streams
    /// are still writing, and when the connection's flow control is exhausted it waits
    /// until one of them drains, the connection closes or the client disconnects. Wrap
    /// the call in a timeout if it must finish within a bound.
    ///
    /// # Errors
    ///
    /// Returns an error when the publish is definitely not delivered: invalid topic or
    /// options, not connected without offline queueing, a capability violation, no send
    /// quota (or, for `QoS` 0, no end to the resends after a reconnect) within the
    /// backpressure timeout (`FlowControlExceeded`), a failed write before the message
    /// was stored, or an error reason code in PUBACK or PUBREC (`PublishFailed`).
    #[instrument(skip(self, topic, payload, options), fields(qos = ?options.qos, retain = %options.retain))]
    pub async fn publish_with_options(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
        options: PublishOptions,
    ) -> Result<PublishResult> {
        let topic_str = topic.into();
        let payload_vec = payload.into();
        let client_id = self.client_id().await;

        tracing::debug!(
            client_id = %client_id,
            topic = %topic_str,
            payload_len = payload_vec.len(),
            qos = ?options.qos,
            retain = %options.retain,
            "Publishing MQTT message"
        );

        let staged = self
            .inner
            .read()
            .await
            .stage_publish(topic_str.clone(), payload_vec, options)
            .await;
        let outcome = match staged {
            Ok(StagedPublish::Queued(handle)) => Ok(PublishResult::Queued(handle)),
            Ok(StagedPublish::Ready(publish)) => match self.write_staged_publish(publish).await {
                Ok(written) => written.settle().await,
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        };
        match outcome {
            Ok(result) => {
                match &result {
                    PublishResult::Sent(delivery) => {
                        tracing::debug!(client_id = %client_id, topic = %topic_str, ?delivery, "Published message");
                    }
                    PublishResult::Queued(_) => {
                        tracing::debug!(client_id = %client_id, topic = %topic_str, "Queued message while disconnected");
                    }
                }
                Ok(result)
            }
            Err(e) => {
                tracing::error!(client_id = %client_id, topic = %topic_str, error = %e, "Failed to publish MQTT message");
                Err(e)
            }
        }
    }

    /// Starts a publish and returns once its PUBLISH packet is written, without
    /// waiting for the acknowledgement.
    ///
    /// The returned [`PublishHandle`] yields the [`crate::PublishOutcome`]: a `QoS` 0
    /// publish is already settled as [`crate::Delivery::Unconfirmed`], and a `QoS` 1/2
    /// publish settles when the server acknowledges or refuses it. A publish made while
    /// disconnected with offline queueing enabled is queued, as with
    /// [`Self::publish_with_options`], and its handle settles after the client
    /// reconnects. A publish that was written but not acknowledged before the
    /// connection ended settles on the next connection: with its acknowledgement if it
    /// is re-sent there, and otherwise as [`crate::PublishOutcome::Indeterminate`] with
    /// the [`crate::IndeterminateReason`] it was not re-sent for, such as a discarded
    /// session after a Clean Start 1 connect.
    ///
    /// When the server's Receive Maximum is reached, the call waits for send quota
    /// before writing. Calls made one after another from a single task therefore write
    /// their PUBLISH packets in call order while keeping up to Receive Maximum of them
    /// in flight, which preserves the order of messages on a topic. Concurrent calls
    /// from separate tasks are written in whatever order they reach the connection.
    /// Over QUIC with `StreamStrategy::DataPerPublish`, or for `QoS` 0 messages sent as
    /// datagrams, each PUBLISH travels separately and QUIC does not order them against
    /// one another, so the server can receive them in a different order. After a
    /// reconnect, a `QoS` 0 publish also waits until the client has written the messages
    /// it resends.
    ///
    /// A publish waits before it is committed while 1 MiB or more is already waiting to
    /// be written on its connection or stream, and goes ahead, whatever its size, once
    /// less than 1 MiB is pending. Over QUIC with
    /// `StreamStrategy::DataPerTopic` or `StreamStrategy::DataPerSubscription`, a
    /// publish to a topic that has no cached data stream waits while all cached streams
    /// are still writing, and when the connection's flow control is exhausted it waits
    /// until one of them drains, the connection closes or the client disconnects. Wrap
    /// the call in a timeout if it must finish within a bound.
    ///
    /// # Errors
    ///
    /// Returns an error when the publish is definitely not sent: invalid topic or
    /// options, not connected without offline queueing, a capability violation, no send
    /// quota (or, for `QoS` 0, no end to the resends) within the backpressure timeout,
    /// or a failed write of a `QoS` 0 message or before the message was stored. A
    /// refusal in PUBACK or PUBREC is reported by the handle as
    /// [`crate::PublishRejection::Refused`], not as an error.
    #[instrument(skip(self, topic, payload, options), fields(qos = ?options.qos, retain = %options.retain))]
    pub async fn begin_publish(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
        options: PublishOptions,
    ) -> Result<PublishHandle> {
        let staged = self
            .inner
            .read()
            .await
            .stage_publish(topic.into(), payload.into(), options)
            .await?;
        match staged {
            StagedPublish::Queued(handle) => Ok(handle),
            StagedPublish::Ready(ready) => self
                .write_staged_publish(ready)
                .await
                .map(Written::into_handle),
        }
    }

    async fn write_staged_publish(&self, mut ready: Box<ReadyPublish>) -> Result<Written> {
        loop {
            let flow = Arc::clone(self.inner.read().await.session.read().await.flow_control());
            let claim = if let Some(pid) = ready.packet_id() {
                Some(QuotaClaim::acquire(flow, pid).await?)
            } else {
                FlowControlManager::wait_for_replay(&flow).await?;
                None
            };
            let transmitted = self
                .inner
                .read()
                .await
                .transmit_publish(ready, claim)
                .await?;
            match transmitted {
                Transmitted::Written(written) => return Ok(written),
                Transmitted::Restaged(next) => ready = next,
                Transmitted::Flushing(flushing, delivery) => {
                    flushing.await?;
                    return Ok(Written::Sent(delivery));
                }
            }
        }
    }

    /// Subscribes to a topic with a callback
    ///
    /// Like a publish, the call waits while 1 MiB or more is waiting to be written on its
    /// connection or topic stream. See [`Self::subscribe_with_options`] for what each outcome
    /// means.
    ///
    /// # Errors
    ///
    /// Returns an error if subscription fails, topic filter is invalid, or client is not connected
    #[instrument(skip(self, topic_filter, callback))]
    pub async fn subscribe<F>(
        &self,
        topic_filter: impl Into<String>,
        callback: F,
    ) -> Result<(u16, QoS)>
    where
        F: Fn(crate::types::Message) + Send + Sync + 'static,
    {
        let options = SubscribeOptions::default();
        self.subscribe_with_options(topic_filter, options, callback)
            .await
    }

    /// Subscribes to a topic with custom options and a callback
    ///
    /// Over QUIC with `StreamStrategy::DataPerTopic` or
    /// `StreamStrategy::DataPerSubscription`, a call for a topic filter that has no
    /// cached data stream waits while all cached streams are still writing, and when the
    /// connection's flow control is exhausted it waits until one of them drains, the
    /// connection closes or the client disconnects. Like a publish, the call also waits
    /// while 1 MiB or more is waiting to be written on its connection or topic stream. Wrap
    /// the call in a timeout if it must finish within a bound.
    ///
    /// The call returns `Ok` only once the SUBACK grants the subscription, and the callback
    /// stays registered only then. A call that fails or is cancelled, for example by a
    /// timeout around it, keeps nothing locally: no callback and no subscription for a
    /// reconnect to restore. If its SUBSCRIBE was already sent, the server may still hold the
    /// subscription. Such a call leaves the callbacks of earlier subscriptions to the same
    /// filter in place. The callback is registered when the SUBSCRIBE is committed to the
    /// connection, before any SUBACK or retained message can arrive, so an `unsubscribe` of the
    /// same filter that was committed earlier does not remove it. The call does not hold up
    /// `disconnect` while it waits for the SUBACK.
    ///
    /// # Errors
    ///
    /// Returns [`MqttError::NotConnected`] when the SUBSCRIBE was not sent, including when a
    /// `disconnect` interrupts the call before the packet is committed to the connection.
    /// Returns [`MqttError::OutcomeUnknown`] when the SUBSCRIBE was sent but the connection
    /// closed before its SUBACK arrived: the server may or may not hold the subscription, and
    /// the client keeps neither the callback nor the subscription for a reconnect to restore,
    /// so subscribe again or unsubscribe to settle it. Returns [`MqttError::Timeout`] when no
    /// SUBACK arrives within 10 seconds, [`MqttError::SubscriptionDenied`] when the server
    /// refuses the subscription, and other errors for invalid filters or options.
    #[instrument(skip(self, topic_filter, options, callback), fields(qos = ?options.qos), level = "debug")]
    pub async fn subscribe_with_options<F>(
        &self,
        topic_filter: impl Into<String>,
        options: SubscribeOptions,
        callback: F,
    ) -> Result<(u16, QoS)>
    where
        F: Fn(crate::types::Message) + Send + Sync + 'static,
    {
        let topic_filter_str = topic_filter.into();
        let client_id = self.client_id().await;

        tracing::debug!(
            client_id = %client_id,
            topic_filter = %topic_filter_str,
            qos = ?options.qos,
            "Subscribing to MQTT topic"
        );

        let wrapped_callback = move |packet: PublishPacket| {
            let msg = crate::types::Message::from(packet);
            callback(msg);
        };

        match self
            .subscribe_with_options_raw(topic_filter_str.clone(), options, wrapped_callback)
            .await
        {
            Ok((packet_id, granted_qos)) => {
                tracing::debug!(
                    client_id = %client_id,
                    topic_filter = %topic_filter_str,
                    packet_id = %packet_id,
                    granted_qos = ?granted_qos,
                    "Successfully subscribed to MQTT topic"
                );
                Ok((packet_id, granted_qos))
            }
            Err(e) => {
                tracing::error!(
                    client_id = %client_id,
                    topic_filter = %topic_filter_str,
                    error = %e,
                    "Failed to subscribe to MQTT topic"
                );
                Err(e)
            }
        }
    }

    /// Subscribes to a topic, delivering each inbound message with an
    /// [`AckToken`] the application resolves after durable processing.
    ///
    /// Like a publish, the call waits while 1 MiB or more is waiting to be written on its
    /// connection or topic stream, and its outcomes follow [`Self::subscribe_with_options`]:
    /// a call that fails or is cancelled keeps no callback and nothing for a reconnect to
    /// restore. A filter delivers to the callback of its newest call, so a call that fails or
    /// is cancelled leaves delivery with the newest remaining one, and an `unsubscribe` of the
    /// filter removes them all.
    ///
    /// The acknowledgement (PUBACK/PUBREC) is withheld until the token is acked,
    /// applying Receive-Maximum backpressure. Requires connection-wide deferred ack
    /// (`ConnectOptions::with_deferred_ack(true)` plus a persistent session).
    ///
    /// Delivery is **at-least-once**: the callback must be idempotent. A message can be
    /// delivered more than once across a reconnect — both when it was acked (a crash
    /// before the session's ack durably reached the broker) and when it was rejected (a
    /// lost error acknowledgement; see [`AckToken::reject`]). Exactly-once applies only
    /// to a message whose ack completes on a session that survives in memory.
    ///
    /// Acknowledgements leave in arrival order (`[MQTT-4.6.0-2]`/`[MQTT-4.6.0-3]`), so an
    /// unresolved token blocks every later PUBACK/PUBREC on the connection, including the
    /// automatic ones for plain [`subscribe`](Self::subscribe) callbacks, and holding it
    /// keeps those messages in the broker's in-flight window. Resolve tokens promptly;
    /// see [`AckToken`] for details.
    ///
    /// # Errors
    /// Returns an error if `deferred_ack` was not enabled on the connection, or if the
    /// subscription fails.
    pub async fn subscribe_with_ack<F>(
        &self,
        topic_filter: impl Into<String>,
        options: SubscribeOptions,
        callback: F,
    ) -> Result<(u16, QoS)>
    where
        F: Fn(PublishPacket, AckToken) + Send + Sync + 'static,
    {
        let topic_filter = topic_filter.into();
        let inner = self.inner.read().await;

        if !inner.options.deferred_ack {
            return Err(MqttError::Configuration(
                "subscribe_with_ack requires ConnectOptions::with_deferred_ack(true)".to_string(),
            ));
        }

        let callback: crate::client::direct::ack::AckPublishCallback = Arc::new(callback);
        let callback = crate::client::direct::SubscriptionCallback::Ack(
            Arc::clone(&inner.ack_callbacks),
            callback,
        );
        let stored_ack_subscriptions = Arc::clone(&inner.stored_ack_subscriptions);

        let packet = build_subscribe_packet(
            &topic_filter,
            &options,
            inner.options.protocol_version.as_u8(),
        );

        let sent = inner
            .send_subscribe(
                packet,
                callback,
                crate::client::direct::SubscriptionPersistence::PersistAck,
            )
            .await;
        drop(inner);
        let sent = sent?;
        let callback_id = sent.callback_id();
        let results = sent.acknowledged().await?;
        let &(packet_id, qos) = results.first().ok_or_else(|| {
            MqttError::ProtocolError("No results returned for subscription".to_string())
        })?;
        stored_ack_subscriptions
            .lock()
            .retain(|(topic, .., id)| *topic != topic_filter || *id >= callback_id);
        Ok((packet_id, qos))
    }

    /// Registers a deferred-ack callback for `topic_filter` without sending a SUBSCRIBE.
    ///
    /// Use it before connecting when the broker may hold a persistent session for this client:
    /// messages the broker flushes right after CONNACK then reach the callback instead of
    /// being auto-acknowledged and dropped. A later `subscribe_with_ack` for the same filter
    /// replaces the callback.
    ///
    /// # Errors
    /// Returns `Configuration` when deferred ack is not enabled in the connect options.
    pub async fn register_ack_callback<F>(
        &self,
        topic_filter: impl Into<String>,
        callback: F,
    ) -> Result<()>
    where
        F: Fn(PublishPacket, AckToken) + Send + Sync + 'static,
    {
        let topic_filter = topic_filter.into();
        let inner = self.inner.read().await;
        if !inner.options.deferred_ack {
            return Err(MqttError::Configuration(
                "register_ack_callback requires ConnectOptions::with_deferred_ack(true)"
                    .to_string(),
            ));
        }
        let callback: crate::client::direct::ack::AckPublishCallback = Arc::new(callback);
        inner.ack_callbacks.register(&topic_filter, callback);
        Ok(())
    }

    #[doc(hidden)]
    async fn subscribe_with_options_raw<F>(
        &self,
        topic_filter: impl Into<String>,
        options: SubscribeOptions,
        callback: F,
    ) -> Result<(u16, QoS)>
    where
        F: Fn(PublishPacket) + Send + Sync + 'static,
    {
        let topic_filter = topic_filter.into();

        let inner = self.inner.read().await;
        let callback: PublishCallback = Arc::new(callback);
        let callback = crate::client::direct::SubscriptionCallback::Plain(
            Arc::clone(&inner.callback_manager),
            callback,
        );

        let filter = TopicFilter {
            filter: topic_filter.clone(),
            options: SubscriptionOptions {
                qos: options.qos,
                no_local: options.no_local,
                retain_as_published: options.retain_as_published,
                retain_handling: match options.retain_handling {
                    crate::types::RetainHandling::SendAtSubscribe => {
                        crate::packet::subscribe::RetainHandling::SendAtSubscribe
                    }
                    crate::types::RetainHandling::SendIfNew => {
                        crate::packet::subscribe::RetainHandling::SendAtSubscribeIfNew
                    }
                    crate::types::RetainHandling::DontSend => {
                        crate::packet::subscribe::RetainHandling::DoNotSend
                    }
                },
            },
        };

        let mut packet = SubscribePacket {
            packet_id: 0,
            filters: vec![filter],
            properties: Properties::default(),
            protocol_version: inner.options.protocol_version.as_u8(),
        };

        if let Some(sub_id) = options.subscription_identifier {
            packet = packet.with_subscription_identifier(sub_id);
        }

        let sent = inner
            .send_subscribe(
                packet,
                callback,
                crate::client::direct::SubscriptionPersistence::Persist,
            )
            .await;
        drop(inner);
        let results = sent?.acknowledged().await?;
        results.first().copied().ok_or_else(|| {
            MqttError::ProtocolError("No results returned for subscription".to_string())
        })
    }

    /// Unsubscribes from a topic
    ///
    /// Over QUIC with `StreamStrategy::DataPerTopic` or
    /// `StreamStrategy::DataPerSubscription`, a call for a topic filter that has no
    /// cached data stream waits while all cached streams are still writing, and when the
    /// connection's flow control is exhausted it waits until one of them drains, the
    /// connection closes or the client disconnects. Like a publish, the call also waits
    /// while 1 MiB or more is waiting to be written on its connection or topic stream. Wrap
    /// the call in a timeout if it must finish within a bound.
    ///
    /// Once the UNSUBSCRIBE is committed to the connection, the client removes the filter's
    /// callbacks and the subscription it would restore on a reconnect, whatever the outcome.
    /// The call does not hold up `disconnect` while it waits for the UNSUBACK.
    ///
    /// # Errors
    ///
    /// Returns [`MqttError::NotConnected`] when the UNSUBSCRIBE was not sent, including when a
    /// `disconnect` interrupts the call before the packet is committed to the connection; the
    /// subscription and its callbacks are then left as they were. Returns
    /// [`MqttError::OutcomeUnknown`] when the UNSUBSCRIBE was sent but the connection closed
    /// before its UNSUBACK arrived, so the server may still hold the subscription, and
    /// [`MqttError::Timeout`] when no UNSUBACK arrives within 10 seconds.
    #[instrument(skip(self, topic_filter))]
    pub async fn unsubscribe(&self, topic_filter: impl Into<String>) -> Result<()> {
        let topic_filter = topic_filter.into();
        let client_id = self.client_id().await;

        tracing::info!(
            client_id = %client_id,
            topic_filter = %topic_filter,
            "Unsubscribing from MQTT topic"
        );

        let inner = self.inner.read().await;
        let packet = UnsubscribePacket {
            packet_id: 0,
            filters: vec![topic_filter.clone()],
            properties: Properties::default(),
            protocol_version: inner.options.protocol_version.as_u8(),
        };
        let sent = inner.send_unsubscribe(packet).await;
        drop(inner);
        let acknowledged = match sent {
            Ok(sent) => sent.acknowledged().await,
            Err(e) => Err(e),
        };

        match acknowledged {
            Ok(()) => {
                tracing::info!(
                    client_id = %client_id,
                    topic_filter = %topic_filter,
                    "Successfully unsubscribed from MQTT topic"
                );
                Ok(())
            }
            Err(e) => {
                tracing::error!(
                    client_id = %client_id,
                    topic_filter = %topic_filter,
                    error = %e,
                    "Failed to unsubscribe from MQTT topic"
                );
                Err(e)
            }
        }
    }

    /// Subscribe to multiple topics at once
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn subscribe_many<F>(
        &self,
        topics: Vec<(&str, QoS)>,
        callback: F,
    ) -> Result<Vec<(u16, QoS)>>
    where
        F: Fn(crate::types::Message) + Send + Sync + 'static + Clone,
    {
        let mut results = Vec::new();
        for (topic, qos) in topics {
            let opts = SubscribeOptions {
                qos,
                ..Default::default()
            };
            let result = self
                .subscribe_with_options(topic, opts, callback.clone())
                .await?;
            results.push(result);
        }
        Ok(results)
    }

    /// Unsubscribe from multiple topics at once
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn unsubscribe_many(&self, topics: Vec<&str>) -> Result<Vec<(String, Result<()>)>> {
        let mut results = Vec::with_capacity(topics.len());

        for topic in topics {
            let topic_string = topic.to_string();
            let result = self.unsubscribe(topic).await;
            results.push((topic_string, result));
        }

        Ok(results)
    }

    /// Publish a retained message
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn publish_retain(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
    ) -> Result<PublishResult> {
        let opts = PublishOptions {
            retain: true,
            ..Default::default()
        };
        self.publish_with_options(topic, payload, opts).await
    }

    /// Publish with `QoS` 0 (convenience method)
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn publish_qos0(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
    ) -> Result<PublishResult> {
        self.publish_qos(topic, payload, QoS::AtMostOnce).await
    }

    /// Publish with `QoS` 1 (convenience method)
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn publish_qos1(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
    ) -> Result<PublishResult> {
        self.publish_qos(topic, payload, QoS::AtLeastOnce).await
    }

    /// Publish with `QoS` 2 (convenience method)
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn publish_qos2(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
    ) -> Result<PublishResult> {
        self.publish_qos(topic, payload, QoS::ExactlyOnce).await
    }

    /// Check if message queuing is enabled
    pub async fn is_queue_on_disconnect(&self) -> bool {
        let inner = self.inner.read().await;
        inner.is_queue_on_disconnect()
    }

    /// Set whether to queue messages when disconnected
    pub async fn set_queue_on_disconnect(&self, enabled: bool) {
        let mut inner = self.inner.write().await;
        inner.set_queue_on_disconnect(enabled);
    }

    /// Get error recovery configuration
    pub async fn error_recovery_config(&self) -> error_recovery::ErrorRecoveryConfig {
        self.error_recovery_config.read().await.clone()
    }

    /// Set error recovery configuration
    pub async fn set_error_recovery_config(&self, config: error_recovery::ErrorRecoveryConfig) {
        *self.error_recovery_config.write().await = config;
    }

    /// Clear all connection event callbacks
    pub async fn clear_connection_event_callbacks(&self) {
        self.connection_event_callbacks.write().await.clear();
    }

    /// Get direct access to session state (for testing)
    #[cfg(test)]
    pub async fn session_state(&self) -> Arc<RwLock<crate::session::SessionState>> {
        Arc::clone(&self.inner.read().await.session)
    }

    /// Sets an authentication handler for enhanced authentication
    pub async fn set_auth_handler(&self, handler: impl AuthHandler + 'static) {
        self.inner.write().await.set_auth_handler(handler);
    }

    /// Initiates re-authentication with the broker
    ///
    /// Returns `Ok` once the AUTH packet is written. The server's answer is handled when it
    /// arrives, by the auth handler.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Client is not connected, or a `disconnect` interrupted the call before the AUTH
    ///   packet was committed to the connection: [`MqttError::NotConnected`], and the AUTH
    ///   was not sent
    /// - The AUTH was committed but the connection closed before it was written:
    ///   [`MqttError::OutcomeUnknown`], since part or all of it may have reached the server
    /// - No auth handler is configured
    /// - No authentication method was used during initial connection
    pub async fn reauthenticate(&self) -> Result<()> {
        let written = self.inner.read().await.send_reauthenticate().await?;
        written.await.map_err(|_| MqttError::OutcomeUnknown)
    }

    /// Simulate abnormal disconnection (for testing will messages)
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn disconnect_abnormally(&self) -> Result<()> {
        let request = self.disconnect_requests.begin_abnormal();
        let mut inner = self.inner.write().await;
        request.carry_out();
        inner.disconnect_with_packet(false).await
    }

    #[cfg(feature = "transport-quic")]
    pub async fn quic_connection(&self) -> Option<Arc<quinn::Connection>> {
        self.inner.read().await.quic_connection.clone()
    }

    #[cfg(feature = "transport-quic")]
    pub async fn was_zero_rtt(&self) -> bool {
        self.inner.read().await.zero_rtt_accepted
    }

    /// Triggers QUIC connection migration by rebinding the endpoint to a new UDP socket.
    ///
    /// # Errors
    ///
    /// Returns `NotConnected` if the client is not connected, or `ConnectionError`
    /// if the transport is not QUIC or rebinding fails.
    #[cfg(all(not(target_arch = "wasm32"), feature = "transport-quic"))]
    pub async fn migrate(&self) -> Result<()> {
        self.inner.read().await.migrate()
    }

    /// Discards a flow's state at the remote peer by opening a bidirectional QUIC stream
    /// with `clean_start=1` and all persistent flags cleared.
    ///
    /// # Errors
    ///
    /// Returns `NotConnected` if the client is not connected, `ConnectionError`
    /// if the transport is not QUIC, or `Timeout` if the peer does not respond.
    #[cfg(all(not(target_arch = "wasm32"), feature = "transport-quic"))]
    pub async fn discard_flow(&self, flow_id: crate::transport::flow::FlowId) -> Result<()> {
        self.inner.read().await.discard_flow(flow_id).await
    }
}

impl MqttClientTrait for MqttClient {
    fn is_connected(&self) -> impl Future<Output = bool> + Send + '_ {
        self.is_connected()
    }

    fn client_id(&self) -> impl Future<Output = String> + Send + '_ {
        self.client_id()
    }

    fn connect<'a>(&'a self, address: &'a str) -> impl Future<Output = Result<()>> + Send + 'a {
        self.connect(address)
    }

    fn connect_with_options<'a>(
        &'a self,
        address: &'a str,
        options: ConnectOptions,
    ) -> impl Future<Output = Result<ConnectResult>> + Send + 'a {
        Box::pin(self.connect_with_options(address, options))
    }

    fn disconnect(&self) -> impl Future<Output = Result<()>> + Send + '_ {
        self.disconnect()
    }

    fn publish<'a>(
        &'a self,
        topic: impl Into<String> + Send + 'a,
        payload: impl Into<Vec<u8>> + Send + 'a,
    ) -> impl Future<Output = Result<PublishResult>> + Send + 'a {
        self.publish(topic, payload)
    }

    fn publish_qos<'a>(
        &'a self,
        topic: impl Into<String> + Send + 'a,
        payload: impl Into<Vec<u8>> + Send + 'a,
        qos: QoS,
    ) -> impl Future<Output = Result<PublishResult>> + Send + 'a {
        self.publish_qos(topic, payload, qos)
    }

    fn publish_with_options<'a>(
        &'a self,
        topic: impl Into<String> + Send + 'a,
        payload: impl Into<Vec<u8>> + Send + 'a,
        options: PublishOptions,
    ) -> impl Future<Output = Result<PublishResult>> + Send + 'a {
        self.publish_with_options(topic, payload, options)
    }

    fn subscribe<'a, F>(
        &'a self,
        topic_filter: impl Into<String> + Send + 'a,
        callback: F,
    ) -> impl Future<Output = Result<(u16, QoS)>> + Send + 'a
    where
        F: Fn(crate::types::Message) + Send + Sync + 'static,
    {
        self.subscribe(topic_filter, callback)
    }

    fn subscribe_with_options<'a, F>(
        &'a self,
        topic_filter: impl Into<String> + Send + 'a,
        options: SubscribeOptions,
        callback: F,
    ) -> impl Future<Output = Result<(u16, QoS)>> + Send + 'a
    where
        F: Fn(crate::types::Message) + Send + Sync + 'static,
    {
        self.subscribe_with_options(topic_filter, options, callback)
    }

    fn unsubscribe<'a>(
        &'a self,
        topic_filter: impl Into<String> + Send + 'a,
    ) -> impl Future<Output = Result<()>> + Send + 'a {
        self.unsubscribe(topic_filter)
    }

    fn subscribe_many<'a, F>(
        &'a self,
        topics: Vec<(&'a str, QoS)>,
        callback: F,
    ) -> impl Future<Output = Result<Vec<(u16, QoS)>>> + Send + 'a
    where
        F: Fn(crate::types::Message) + Send + Sync + 'static + Clone,
    {
        self.subscribe_many(topics, callback)
    }

    fn unsubscribe_many<'a>(
        &'a self,
        topics: Vec<&'a str>,
    ) -> impl Future<Output = Result<Vec<(String, Result<()>)>>> + Send + 'a {
        self.unsubscribe_many(topics)
    }

    fn publish_retain<'a>(
        &'a self,
        topic: impl Into<String> + Send + 'a,
        payload: impl Into<Vec<u8>> + Send + 'a,
    ) -> impl Future<Output = Result<PublishResult>> + Send + 'a {
        self.publish_retain(topic, payload)
    }

    fn publish_qos0<'a>(
        &'a self,
        topic: impl Into<String> + Send + 'a,
        payload: impl Into<Vec<u8>> + Send + 'a,
    ) -> impl Future<Output = Result<PublishResult>> + Send + 'a {
        self.publish_qos0(topic, payload)
    }

    fn publish_qos1<'a>(
        &'a self,
        topic: impl Into<String> + Send + 'a,
        payload: impl Into<Vec<u8>> + Send + 'a,
    ) -> impl Future<Output = Result<PublishResult>> + Send + 'a {
        self.publish_qos1(topic, payload)
    }

    fn publish_qos2<'a>(
        &'a self,
        topic: impl Into<String> + Send + 'a,
        payload: impl Into<Vec<u8>> + Send + 'a,
    ) -> impl Future<Output = Result<PublishResult>> + Send + 'a {
        self.publish_qos2(topic, payload)
    }

    fn is_queue_on_disconnect(&self) -> impl Future<Output = bool> + Send + '_ {
        self.is_queue_on_disconnect()
    }

    fn set_queue_on_disconnect(&self, enabled: bool) -> impl Future<Output = ()> + Send + '_ {
        self.set_queue_on_disconnect(enabled)
    }
}

fn build_subscribe_packet(
    topic_filter: &str,
    options: &SubscribeOptions,
    protocol_version: u8,
) -> SubscribePacket {
    let filter = TopicFilter {
        filter: topic_filter.to_string(),
        options: SubscriptionOptions {
            qos: options.qos,
            no_local: options.no_local,
            retain_as_published: options.retain_as_published,
            retain_handling: match options.retain_handling {
                crate::types::RetainHandling::SendAtSubscribe => {
                    crate::packet::subscribe::RetainHandling::SendAtSubscribe
                }
                crate::types::RetainHandling::SendIfNew => {
                    crate::packet::subscribe::RetainHandling::SendAtSubscribeIfNew
                }
                crate::types::RetainHandling::DontSend => {
                    crate::packet::subscribe::RetainHandling::DoNotSend
                }
            },
        },
    };

    let mut packet = SubscribePacket {
        packet_id: 0,
        filters: vec![filter],
        properties: Properties::default(),
        protocol_version,
    };

    if let Some(sub_id) = options.subscription_identifier {
        packet = packet.with_subscription_identifier(sub_id);
    }

    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Duration;

    #[tokio::test]
    async fn disconnect_cancelled_before_it_holds_the_client_withdraws_its_request() {
        let client = MqttClient::new("withdrawn-disconnect");
        let held = client.inner.read().await;
        let requests = Arc::clone(&held.disconnect_requests);
        let mut disconnect = Box::pin(client.disconnect());

        let waiting = tokio::time::timeout(Duration::from_millis(100), &mut disconnect)
            .await
            .is_err();
        let requested_while_waiting = requests.pending();
        drop(disconnect);
        drop(held);

        assert!(waiting, "disconnect must wait while the client is held");
        assert!(
            requested_while_waiting,
            "a waiting disconnect interrupts other waits"
        );
        assert!(
            !requests.pending(),
            "a cancelled disconnect left its request in place, so later waits are still interrupted"
        );
    }

    async fn read_frame(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let first = stream.read_u8().await.ok()?;
        let mut remaining = 0usize;
        let mut shift = 0;
        loop {
            let byte = stream.read_u8().await.ok()?;
            remaining |= usize::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let mut frame = vec![first];
        let mut body = vec![0u8; remaining];
        stream.read_exact(&mut body).await.ok()?;
        frame.extend_from_slice(&body);
        Some(frame)
    }

    #[tokio::test]
    async fn cancelled_publish_does_not_keep_its_receive_maximum_slot() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (publish_tx, mut publishes) = tokio::sync::mpsc::unbounded_channel::<u16>();
        let (ack_tx, mut acks) = tokio::sync::mpsc::unbounded_channel::<u16>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_frame(&mut stream).await.unwrap();
            stream
                .write_all(&[0x20, 0x06, 0x00, 0x00, 0x03, 0x21, 0x00, 0x01])
                .await
                .unwrap();
            loop {
                tokio::select! {
                    frame = read_frame(&mut stream) => {
                        let Some(frame) = frame else { break };
                        if frame[0] >> 4 == 3 {
                            let topic_len = usize::from(u16::from_be_bytes([frame[1], frame[2]]));
                            let at = 3 + topic_len;
                            publish_tx
                                .send(u16::from_be_bytes([frame[at], frame[at + 1]]))
                                .unwrap();
                        }
                    }
                    Some(packet_id) = acks.recv() => {
                        let [high, low] = packet_id.to_be_bytes();
                        stream.write_all(&[0x40, 0x02, high, low]).await.unwrap();
                    }
                }
            }
        });

        let client = MqttClient::with_options(
            ConnectOptions::new("cancel-quota-e2e").with_automatic_reconnect(false),
        );
        client.connect(&format!("mqtt://{addr}")).await.unwrap();
        let qos1 = PublishOptions {
            qos: QoS::AtLeastOnce,
            ..Default::default()
        };

        let first = {
            let client = client.clone();
            let qos1 = qos1.clone();
            tokio::spawn(async move {
                client
                    .publish_with_options("t/a", b"a".to_vec(), qos1)
                    .await
            })
        };
        let first_id = publishes.recv().await.unwrap();

        let second = {
            let client = client.clone();
            let qos1 = qos1.clone();
            tokio::spawn(async move {
                client
                    .publish_with_options("t/b", b"b".to_vec(), qos1)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !second.is_finished(),
            "the second publish must wait for Receive Maximum 1"
        );

        let held = client.inner.write().await;
        ack_tx.send(first_id).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        second.abort();
        assert!(second.await.unwrap_err().is_cancelled());
        drop(held);
        first.await.unwrap().unwrap();

        let third = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .publish_with_options("t/c", b"c".to_vec(), qos1)
                    .await
            })
        };
        let third_id = tokio::time::timeout(Duration::from_secs(2), publishes.recv())
            .await
            .expect("a cancelled publish must not keep the only Receive Maximum slot")
            .unwrap();
        ack_tx.send(third_id).unwrap();
        third.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_client_creation() {
        let client = MqttClient::new("test-client");
        assert!(!client.is_connected().await);
        assert_eq!(client.client_id().await, "test-client");
    }

    #[test]
    fn test_parse_ipv6_address() {
        let (transport, host, port) = MqttClient::parse_address("mqtts://[::1]:9999").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tls));
        assert_eq!(host, "[::1]");
        assert_eq!(port, 9999);

        let (transport, host, port) = MqttClient::parse_address("mqtts://[::1]").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tls));
        assert_eq!(host, "[::1]");
        assert_eq!(port, 8883);
    }

    #[test]
    fn test_parse_address() {
        let (transport, host, port) = MqttClient::parse_address("mqtt://localhost:1883").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tcp));
        assert_eq!(host, "localhost");
        assert_eq!(port, 1883);

        let (transport, host, port) = MqttClient::parse_address("mqtt://localhost").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tcp));
        assert_eq!(host, "localhost");
        assert_eq!(port, 1883);

        let (transport, host, port) =
            MqttClient::parse_address("mqtts://broker.example.com").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tls));
        assert_eq!(host, "broker.example.com");
        assert_eq!(port, 8883);

        let (transport, host, port) =
            MqttClient::parse_address("mqtts://secure.broker:9999").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tls));
        assert_eq!(host, "secure.broker");
        assert_eq!(port, 9999);

        let (transport, host, port) =
            MqttClient::parse_address("tcp://192.168.1.100:1234").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tcp));
        assert_eq!(host, "192.168.1.100");
        assert_eq!(port, 1234);

        let (transport, host, port) =
            MqttClient::parse_address("ssl://secure.broker.com:8883").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tls));
        assert_eq!(host, "secure.broker.com");
        assert_eq!(port, 8883);

        let (transport, host, port) = MqttClient::parse_address("localhost").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tcp));
        assert_eq!(host, "localhost");
        assert_eq!(port, 1883);

        let (transport, host, port) = MqttClient::parse_address("broker.local:9999").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tcp));
        assert_eq!(host, "broker.local");
        assert_eq!(port, 9999);

        #[cfg(feature = "transport-websocket")]
        {
            let (transport, host, port) = MqttClient::parse_address("ws://localhost").unwrap();
            assert!(matches!(
                transport,
                state::ClientTransportType::WebSocket(..)
            ));
            assert_eq!(host, "localhost");
            assert_eq!(port, 80);

            let (transport, host, port) = MqttClient::parse_address("ws://localhost:8080").unwrap();
            assert!(matches!(
                transport,
                state::ClientTransportType::WebSocket(..)
            ));
            assert_eq!(host, "localhost");
            assert_eq!(port, 8080);

            let (transport, host, port) = MqttClient::parse_address("wss://secure.broker").unwrap();
            assert!(matches!(
                transport,
                state::ClientTransportType::WebSocketSecure(..)
            ));
            assert_eq!(host, "secure.broker");
            assert_eq!(port, 443);

            let (transport, host, port) =
                MqttClient::parse_address("wss://secure.broker:8443").unwrap();
            assert!(matches!(
                transport,
                state::ClientTransportType::WebSocketSecure(..)
            ));
            assert_eq!(host, "secure.broker");
            assert_eq!(port, 8443);

            let (transport, host, port) =
                MqttClient::parse_address("ws://broker.emqx.io:8083/mqtt").unwrap();
            if let state::ClientTransportType::WebSocket(url, _) = transport {
                assert_eq!(url, "ws://broker.emqx.io:8083/mqtt");
            } else {
                panic!("Expected WebSocket transport type");
            }
            assert_eq!(host, "broker.emqx.io");
            assert_eq!(port, 8083);

            let (transport, host, port) =
                MqttClient::parse_address("wss://broker.hivemq.com:8884/mqtt").unwrap();
            if let state::ClientTransportType::WebSocketSecure(url, _) = transport {
                assert_eq!(url, "wss://broker.hivemq.com:8884/mqtt");
            } else {
                panic!("Expected WebSocketSecure transport type");
            }
            assert_eq!(host, "broker.hivemq.com");
            assert_eq!(port, 8884);
        }

        #[cfg(not(feature = "transport-websocket"))]
        {
            assert!(MqttClient::parse_address("ws://localhost").is_err());
            assert!(MqttClient::parse_address("wss://secure.broker").is_err());
        }

        let (transport, host, port) = MqttClient::parse_address("[::1]:1883").unwrap();
        assert!(matches!(transport, state::ClientTransportType::Tcp));
        assert_eq!(host, "[::1]");
        assert_eq!(port, 1883);
    }
}
