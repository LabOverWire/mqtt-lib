mod auth;
mod change_only;
mod echo_suppression;
mod storage;
mod tls;
mod transport;

pub use auth::{
    AuthConfig, AuthMethod, ClaimPattern, FederatedAuthMode, FederatedJwtConfig, JwtAlgorithm,
    JwtConfig, JwtIssuerConfig, JwtKeySource, JwtRoleMapping, RateLimitConfig, RoleMergeMode,
    MAX_JWKS_INTERVAL_SECS, MIN_JWKS_INTERVAL_SECS,
};
pub use change_only::ChangeOnlyDeliveryConfig;
pub use echo_suppression::EchoSuppressionConfig;
pub use storage::{StorageBackend, StorageConfig};
pub use tls::TlsConfig;
pub use transport::{
    ClusterListenerConfig, ClusterTransport, QuicConfig, ServerDeliveryStrategy, WebSocketConfig,
};

#[cfg(not(target_arch = "wasm32"))]
use crate::broker::bridge::BridgeConfig;
use crate::error::Result;
#[cfg(feature = "opentelemetry")]
use crate::telemetry::TelemetryConfig;
use crate::time::Duration;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use super::events::BrokerEventHandler;

fn default_client_channel_capacity() -> usize {
    10000
}

fn default_max_outbound_inflight() -> u16 {
    64
}

fn default_drain_batch() -> usize {
    64
}

fn default_max_connect_packet_size() -> usize {
    65_536
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadBalancerConfig {
    pub backends: Vec<String>,
}

impl LoadBalancerConfig {
    #[must_use]
    pub fn new(backends: Vec<String>) -> Self {
        Self { backends }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.backends.is_empty()
    }

    #[must_use]
    pub fn select_backend(&self, client_id: &str) -> Option<&str> {
        if self.backends.is_empty() {
            return None;
        }
        let mut hasher = DefaultHasher::new();
        client_id.hash(&mut hasher);
        let hash = mqtt5_protocol::u64_to_usize_saturating(hasher.finish());
        Some(&self.backends[hash % self.backends.len()])
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct BrokerConfig {
    pub bind_addresses: Vec<SocketAddr>,
    pub max_clients: usize,
    pub max_pending_connections: Option<usize>,
    #[cfg_attr(not(target_arch = "wasm32"), serde(with = "humantime_serde"))]
    #[serde(skip_serializing_if = "is_unlimited_session_expiry")]
    pub session_expiry_interval: Duration,
    pub max_packet_size: usize,
    #[serde(default = "default_max_connect_packet_size")]
    pub max_connect_packet_size: usize,
    pub topic_alias_maximum: u16,
    pub retain_available: bool,
    pub maximum_qos: u8,
    pub wildcard_subscription_available: bool,
    pub subscription_identifier_available: bool,
    pub shared_subscription_available: bool,
    #[serde(default)]
    pub max_subscriptions_per_client: usize,
    #[serde(default)]
    pub max_retained_messages: usize,
    #[serde(default)]
    pub max_retained_message_size: usize,
    #[serde(default = "default_client_channel_capacity")]
    pub client_channel_capacity: usize,
    #[serde(default = "default_max_outbound_inflight")]
    pub max_outbound_inflight: u16,
    #[serde(default = "default_drain_batch")]
    pub drain_batch: usize,
    #[cfg_attr(not(target_arch = "wasm32"), serde(with = "humantime_serde"))]
    pub server_keep_alive: Option<Duration>,
    #[serde(default)]
    pub server_receive_maximum: Option<u16>,
    pub response_information: Option<String>,
    pub auth_config: AuthConfig,
    pub tls_config: Option<TlsConfig>,
    pub websocket_config: Option<WebSocketConfig>,
    pub websocket_tls_config: Option<WebSocketConfig>,
    pub quic_config: Option<QuicConfig>,
    pub cluster_listener_config: Option<ClusterListenerConfig>,
    pub storage_config: StorageConfig,
    #[serde(default)]
    pub change_only_delivery_config: ChangeOnlyDeliveryConfig,
    #[serde(default)]
    pub echo_suppression_config: EchoSuppressionConfig,
    pub sys_topics_enabled: bool,
    pub allow_client_sys_publish: bool,
    #[cfg_attr(not(target_arch = "wasm32"), serde(with = "humantime_serde"))]
    pub sys_topics_interval: Duration,
    #[serde(default)]
    pub max_outbound_rate_per_client: u32,
    #[serde(default)]
    pub max_message_rate_per_client: u32,
    #[serde(default)]
    pub max_bandwidth_per_client: u64,
    #[serde(default)]
    pub server_delivery_strategy: ServerDeliveryStrategy,
    #[cfg(not(target_arch = "wasm32"))]
    #[serde(default)]
    pub bridges: Vec<BridgeConfig>,
    #[cfg(feature = "opentelemetry")]
    #[serde(skip)]
    pub opentelemetry_config: Option<TelemetryConfig>,
    #[serde(default)]
    pub load_balancer: Option<LoadBalancerConfig>,
    #[serde(skip)]
    pub event_handler: Option<Arc<dyn BrokerEventHandler>>,
}

impl std::fmt::Debug for BrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("BrokerConfig");
        d.field("bind_addresses", &self.bind_addresses)
            .field("max_clients", &self.max_clients)
            .field("max_pending_connections", &self.max_pending_connections)
            .field("session_expiry_interval", &self.session_expiry_interval)
            .field("max_packet_size", &self.max_packet_size)
            .field("max_connect_packet_size", &self.max_connect_packet_size)
            .field("topic_alias_maximum", &self.topic_alias_maximum)
            .field("retain_available", &self.retain_available)
            .field("maximum_qos", &self.maximum_qos)
            .field(
                "wildcard_subscription_available",
                &self.wildcard_subscription_available,
            )
            .field(
                "subscription_identifier_available",
                &self.subscription_identifier_available,
            )
            .field(
                "shared_subscription_available",
                &self.shared_subscription_available,
            )
            .field(
                "max_subscriptions_per_client",
                &self.max_subscriptions_per_client,
            )
            .field("max_retained_messages", &self.max_retained_messages)
            .field("max_retained_message_size", &self.max_retained_message_size)
            .field("client_channel_capacity", &self.client_channel_capacity)
            .field("max_outbound_inflight", &self.max_outbound_inflight)
            .field("drain_batch", &self.drain_batch)
            .field("server_keep_alive", &self.server_keep_alive)
            .field("server_receive_maximum", &self.server_receive_maximum)
            .field("response_information", &self.response_information)
            .field("auth_config", &self.auth_config)
            .field("tls_config", &self.tls_config)
            .field("websocket_config", &self.websocket_config)
            .field("websocket_tls_config", &self.websocket_tls_config)
            .field("quic_config", &self.quic_config)
            .field("cluster_listener_config", &self.cluster_listener_config)
            .field("storage_config", &self.storage_config)
            .field(
                "change_only_delivery_config",
                &self.change_only_delivery_config,
            )
            .field("echo_suppression_config", &self.echo_suppression_config)
            .field("sys_topics_enabled", &self.sys_topics_enabled)
            .field("allow_client_sys_publish", &self.allow_client_sys_publish)
            .field("sys_topics_interval", &self.sys_topics_interval)
            .field(
                "max_outbound_rate_per_client",
                &self.max_outbound_rate_per_client,
            )
            .field(
                "max_message_rate_per_client",
                &self.max_message_rate_per_client,
            )
            .field("max_bandwidth_per_client", &self.max_bandwidth_per_client)
            .field("server_delivery_strategy", &self.server_delivery_strategy)
            .field("load_balancer", &self.load_balancer);
        #[cfg(not(target_arch = "wasm32"))]
        d.field("bridges", &self.bridges);
        #[cfg(feature = "opentelemetry")]
        d.field("opentelemetry_config", &self.opentelemetry_config);
        d.field("event_handler", &self.event_handler.as_ref().map(|_| "..."))
            .finish()
    }
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            bind_addresses: vec![
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 1883)),
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 1883)),
            ],
            max_clients: 10000,
            max_pending_connections: None,
            session_expiry_interval: Duration::from_secs(u64::from(u32::MAX)),
            max_packet_size: 268_435_456,
            max_connect_packet_size: default_max_connect_packet_size(),
            topic_alias_maximum: 65535,
            retain_available: true,
            maximum_qos: 2,
            wildcard_subscription_available: true,
            subscription_identifier_available: true,
            shared_subscription_available: true,
            max_subscriptions_per_client: 0,
            max_retained_messages: 0,
            max_retained_message_size: 0,
            client_channel_capacity: default_client_channel_capacity(),
            max_outbound_inflight: default_max_outbound_inflight(),
            drain_batch: default_drain_batch(),
            server_keep_alive: None,
            server_receive_maximum: None,
            response_information: None,
            auth_config: AuthConfig::default(),
            tls_config: None,
            websocket_config: None,
            websocket_tls_config: None,
            quic_config: None,
            cluster_listener_config: None,
            storage_config: StorageConfig::default(),
            change_only_delivery_config: ChangeOnlyDeliveryConfig::default(),
            echo_suppression_config: EchoSuppressionConfig::default(),
            sys_topics_enabled: true,
            allow_client_sys_publish: false,
            sys_topics_interval: Duration::from_secs(10),
            max_outbound_rate_per_client: 0,
            max_message_rate_per_client: 0,
            max_bandwidth_per_client: 0,
            server_delivery_strategy: ServerDeliveryStrategy::default(),
            #[cfg(not(target_arch = "wasm32"))]
            bridges: vec![],
            #[cfg(feature = "opentelemetry")]
            opentelemetry_config: None,
            load_balancer: None,
            event_handler: None,
        }
    }
}

impl BrokerConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_bind_addresses(mut self, addrs: Vec<SocketAddr>) -> Self {
        self.bind_addresses = addrs;
        self
    }

    #[must_use]
    pub fn add_bind_address(mut self, addr: impl Into<SocketAddr>) -> Self {
        self.bind_addresses.push(addr.into());
        self
    }

    #[must_use]
    pub fn with_bind_address(mut self, addr: impl Into<SocketAddr>) -> Self {
        self.bind_addresses = vec![addr.into()];
        self
    }

    #[must_use]
    pub fn with_max_clients(mut self, max: usize) -> Self {
        self.max_clients = max;
        self
    }

    #[must_use]
    pub fn with_max_pending_connections(mut self, max: usize) -> Self {
        self.max_pending_connections = Some(max);
        self
    }

    #[must_use]
    pub fn pending_connection_limit(&self) -> usize {
        self.max_pending_connections
            .unwrap_or_else(|| (self.max_clients / 4).max(1))
    }

    #[must_use]
    pub fn with_session_expiry(mut self, interval: Duration) -> Self {
        self.session_expiry_interval = interval;
        self
    }

    #[must_use]
    pub fn with_max_packet_size(mut self, size: usize) -> Self {
        self.max_packet_size = size;
        self
    }

    #[must_use]
    pub fn with_max_connect_packet_size(mut self, size: usize) -> Self {
        self.max_connect_packet_size = size;
        self
    }

    #[must_use]
    pub fn connect_packet_limit(&self) -> usize {
        self.max_connect_packet_size.min(self.max_packet_size)
    }

    #[must_use]
    pub fn with_maximum_qos(mut self, qos: u8) -> Self {
        self.maximum_qos = qos.min(2);
        self
    }

    #[must_use]
    pub fn with_retain_available(mut self, available: bool) -> Self {
        self.retain_available = available;
        self
    }

    #[must_use]
    pub fn with_max_subscriptions_per_client(mut self, max: usize) -> Self {
        self.max_subscriptions_per_client = max;
        self
    }

    #[must_use]
    pub fn with_max_retained_messages(mut self, max: usize) -> Self {
        self.max_retained_messages = max;
        self
    }

    #[must_use]
    pub fn with_max_retained_message_size(mut self, max: usize) -> Self {
        self.max_retained_message_size = max;
        self
    }

    #[must_use]
    pub fn with_client_channel_capacity(mut self, capacity: usize) -> Self {
        self.client_channel_capacity = capacity;
        self
    }

    #[must_use]
    pub fn with_max_outbound_inflight(mut self, window: u16) -> Self {
        self.max_outbound_inflight = window;
        self
    }

    #[must_use]
    pub fn with_drain_batch(mut self, batch: usize) -> Self {
        self.drain_batch = batch;
        self
    }

    #[must_use]
    pub fn with_auth(mut self, auth: AuthConfig) -> Self {
        self.auth_config = auth;
        self
    }

    #[must_use]
    pub fn with_tls(mut self, tls: TlsConfig) -> Self {
        self.tls_config = Some(tls);
        self
    }

    #[must_use]
    pub fn with_websocket(mut self, ws: WebSocketConfig) -> Self {
        self.websocket_config = Some(ws);
        self
    }

    #[must_use]
    pub fn with_websocket_tls(mut self, ws_tls: WebSocketConfig) -> Self {
        self.websocket_tls_config = Some(ws_tls);
        self
    }

    #[must_use]
    pub fn with_quic(mut self, quic: QuicConfig) -> Self {
        self.quic_config = Some(quic);
        self
    }

    #[must_use]
    pub fn with_cluster_listener(mut self, cluster: ClusterListenerConfig) -> Self {
        self.cluster_listener_config = Some(cluster);
        self
    }

    #[must_use]
    pub fn with_storage(mut self, storage: StorageConfig) -> Self {
        self.storage_config = storage;
        self
    }

    #[must_use]
    pub fn with_change_only_delivery(mut self, config: ChangeOnlyDeliveryConfig) -> Self {
        self.change_only_delivery_config = config;
        self
    }

    #[must_use]
    pub fn with_echo_suppression(mut self, config: EchoSuppressionConfig) -> Self {
        self.echo_suppression_config = config;
        self
    }

    #[must_use]
    pub fn with_sys_topics_enabled(mut self, enabled: bool) -> Self {
        self.sys_topics_enabled = enabled;
        self
    }

    #[must_use]
    pub fn with_allow_client_sys_publish(mut self, allow: bool) -> Self {
        self.allow_client_sys_publish = allow;
        self
    }

    #[must_use]
    pub fn with_sys_topics_interval(mut self, interval: Duration) -> Self {
        self.sys_topics_interval = interval;
        self
    }

    #[must_use]
    pub fn with_max_outbound_rate_per_client(mut self, rate: u32) -> Self {
        self.max_outbound_rate_per_client = rate;
        self
    }

    #[must_use]
    pub fn with_server_delivery_strategy(mut self, strategy: ServerDeliveryStrategy) -> Self {
        self.server_delivery_strategy = strategy;
        self
    }

    #[must_use]
    pub fn with_server_receive_maximum(mut self, val: u16) -> Self {
        self.server_receive_maximum = Some(val);
        self
    }

    #[must_use]
    #[cfg(feature = "opentelemetry")]
    pub fn with_opentelemetry(mut self, config: TelemetryConfig) -> Self {
        self.opentelemetry_config = Some(config);
        self
    }

    #[must_use]
    pub fn with_load_balancer(mut self, config: LoadBalancerConfig) -> Self {
        self.load_balancer = Some(config);
        self
    }

    #[must_use]
    pub fn with_event_handler(mut self, handler: Arc<dyn BrokerEventHandler>) -> Self {
        self.event_handler = Some(handler);
        self
    }

    #[must_use]
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn with_code_only_fields_from(mut self, current: &Self) -> Self {
        self.event_handler.clone_from(&current.event_handler);
        #[cfg(feature = "opentelemetry")]
        self.opentelemetry_config
            .clone_from(&current.opentelemetry_config);
        self
    }

    /// Validates the configuration
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is invalid
    pub fn validate(&self) -> Result<&Self> {
        if self.max_clients == 0 {
            return Err(crate::error::MqttError::Configuration(
                "max_clients must be greater than 0".to_string(),
            ));
        }

        if self.max_pending_connections == Some(0) {
            return Err(crate::error::MqttError::Configuration(
                "max_pending_connections must be greater than 0".to_string(),
            ));
        }

        if self.max_packet_size < 1024 {
            return Err(crate::error::MqttError::Configuration(
                "max_packet_size must be at least 1024 bytes".to_string(),
            ));
        }

        if self.max_connect_packet_size == 0 {
            return Err(crate::error::MqttError::Configuration(
                "max_connect_packet_size must be greater than 0".to_string(),
            ));
        }

        if self.maximum_qos > 2 {
            return Err(crate::error::MqttError::Configuration(
                "maximum_qos must be 0, 1, or 2".to_string(),
            ));
        }

        if self.sys_topics_enabled && self.sys_topics_interval.is_zero() {
            return Err(crate::error::MqttError::Configuration(
                "sys_topics_interval must be greater than zero".to_string(),
            ));
        }

        if let (AuthMethod::JwtFederated, Some(federated)) = (
            self.auth_config.auth_method,
            &self.auth_config.federated_jwt_config,
        ) {
            federated.validate()?;
        }

        for ws in [&self.websocket_config, &self.websocket_tls_config]
            .into_iter()
            .flatten()
        {
            if let Some(health_path) = &ws.health_path {
                if !health_path.starts_with('/') {
                    return Err(crate::error::MqttError::Configuration(format!(
                        "WebSocket health_path '{health_path}' must start with '/'"
                    )));
                }
                if health_path
                    .chars()
                    .any(|c| c == '?' || c == '#' || c.is_whitespace() || c.is_control())
                {
                    return Err(crate::error::MqttError::Configuration(format!(
                        "WebSocket health_path '{health_path}' must be a plain path without a query, fragment or whitespace"
                    )));
                }
                if *health_path == ws.path {
                    return Err(crate::error::MqttError::Configuration(format!(
                        "WebSocket health_path '{health_path}' must differ from the WebSocket path"
                    )));
                }
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut seen_names = std::collections::HashSet::with_capacity(self.bridges.len());
            for bridge in &self.bridges {
                bridge.validate()?;
                if !seen_names.insert(bridge.name.as_str()) {
                    return Err(crate::error::MqttError::Configuration(format!(
                        "duplicate bridge name '{}'",
                        bridge.name
                    )));
                }
            }
        }

        Ok(self)
    }
}

fn is_unlimited_session_expiry(interval: &Duration) -> bool {
    *interval >= Duration::from_secs(u64::from(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = BrokerConfig::default();
        assert_eq!(config.bind_addresses.len(), 2);
        assert_eq!(config.bind_addresses[0].to_string(), "0.0.0.0:1883");
        assert_eq!(config.bind_addresses[1].to_string(), "[::]:1883");
        assert_eq!(config.max_clients, 10000);
        assert_eq!(config.maximum_qos, 2);
        assert!(config.retain_available);
    }

    #[test]
    fn test_partial_config_uses_defaults() {
        let config: BrokerConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.max_clients, 10000);
        assert_eq!(config.maximum_qos, 2);
        assert!(config.retain_available);
        assert_eq!(config.bind_addresses.len(), 2);
    }

    #[test]
    fn test_partial_config_overrides_single_field() {
        let config: BrokerConfig = serde_json::from_str(r#"{"max_clients": 42}"#).unwrap();
        assert_eq!(config.max_clients, 42);
        assert_eq!(config.maximum_qos, 2);
        assert!(config.retain_available);
        assert!(config.auth_config.allow_anonymous);
    }

    #[test]
    fn test_partial_nested_config_uses_defaults() {
        let config: BrokerConfig =
            serde_json::from_str(r#"{"auth_config": {"allow_anonymous": false}}"#).unwrap();
        assert!(!config.auth_config.allow_anonymous);
        assert_eq!(config.auth_config.auth_method, AuthMethod::None);
        assert!(config.auth_config.rate_limit.enabled);
    }

    #[test]
    fn test_partial_storage_config_uses_defaults() {
        let config: BrokerConfig =
            serde_json::from_str(r#"{"storage_config": {"enable_persistence": false}}"#).unwrap();
        assert!(!config.storage_config.enable_persistence);
        assert_eq!(config.storage_config.backend, StorageBackend::File);
        assert_eq!(
            config.storage_config.base_dir,
            std::path::PathBuf::from("./mqtt_storage")
        );
    }

    #[test]
    fn test_config_builder() {
        let config = BrokerConfig::new()
            .with_bind_address("127.0.0.1:1884".parse::<SocketAddr>().unwrap())
            .with_max_clients(5000)
            .with_maximum_qos(1)
            .with_retain_available(false);

        assert_eq!(config.bind_addresses.len(), 1);
        assert_eq!(config.bind_addresses[0].to_string(), "127.0.0.1:1884");
        assert_eq!(config.max_clients, 5000);
        assert_eq!(config.maximum_qos, 1);
        assert!(!config.retain_available);
    }

    #[test]
    fn pending_connection_limit_defaults_to_a_quarter_of_max_clients() {
        assert_eq!(BrokerConfig::default().pending_connection_limit(), 2500);
        assert_eq!(
            BrokerConfig::default()
                .with_max_clients(3)
                .pending_connection_limit(),
            1
        );
        assert_eq!(
            BrokerConfig::default()
                .with_max_clients(3)
                .with_max_pending_connections(7)
                .pending_connection_limit(),
            7
        );
        let parsed: BrokerConfig =
            serde_json::from_str(r#"{"max_pending_connections": 9}"#).unwrap();
        assert_eq!(parsed.pending_connection_limit(), 9);
    }

    #[test]
    fn zero_max_pending_connections_is_rejected() {
        assert!(BrokerConfig::default()
            .with_max_pending_connections(0)
            .validate()
            .is_err());
    }

    #[test]
    fn test_sys_topics_defaults() {
        let config = BrokerConfig::default();
        assert!(config.sys_topics_enabled);
        assert_eq!(config.sys_topics_interval, Duration::from_secs(10));
    }

    #[test]
    fn test_sys_topics_builder() {
        let config = BrokerConfig::new()
            .with_sys_topics_enabled(false)
            .with_sys_topics_interval(Duration::from_secs(30));
        assert!(!config.sys_topics_enabled);
        assert_eq!(config.sys_topics_interval, Duration::from_secs(30));
    }

    #[test]
    fn test_partial_config_sys_topics_default() {
        let config: BrokerConfig = serde_json::from_str("{}").unwrap();
        assert!(config.sys_topics_enabled);
        assert_eq!(config.sys_topics_interval, Duration::from_secs(10));
    }

    #[test]
    fn test_config_validation() {
        let mut config = BrokerConfig::default();
        assert!(config.validate().is_ok());

        config.max_clients = 0;
        assert!(config.validate().is_err());

        config.max_clients = 1000;
        config.max_packet_size = 512;
        assert!(config.validate().is_err());

        config.max_packet_size = 1024;
        config.maximum_qos = 3;
        assert!(config.validate().is_err());

        config.maximum_qos = 2;
        config.max_connect_packet_size = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_invalid_bridge_rejected() {
        use crate::broker::bridge::{BridgeConfig, BridgeDirection};
        use crate::QoS;

        let mut config = BrokerConfig::default();
        config
            .bridges
            .push(BridgeConfig::new("bridge", "remote.broker:1883"));
        assert!(config.validate().is_err());

        config.bridges[0] = BridgeConfig::new("bridge", "remote.broker:1883").add_topic(
            "sensors/#",
            BridgeDirection::Out,
            QoS::AtLeastOnce,
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_zero_sys_topics_interval_rejected_when_enabled() {
        let config = BrokerConfig::default().with_sys_topics_interval(Duration::ZERO);
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_zero_sys_topics_interval_allowed_when_disabled() {
        let config = BrokerConfig::default()
            .with_sys_topics_enabled(false)
            .with_sys_topics_interval(Duration::ZERO);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_federated_jwt_jwks_settings_validation() {
        fn config_with(refresh: u64, ttl: u64) -> BrokerConfig {
            let mut config = BrokerConfig::default();
            config.auth_config.federated_jwt_config = Some(FederatedJwtConfig {
                issuers: vec![JwtIssuerConfig::new(
                    "g",
                    "https://accounts.google.com",
                    JwtKeySource::Jwks {
                        uri: "https://www.googleapis.com/oauth2/v3/certs".to_string(),
                        fallback_key_file: "fallback.pem".into(),
                        refresh_interval_secs: refresh,
                        cache_ttl_secs: ttl,
                    },
                )],
                clock_skew_secs: 60,
            });
            config.auth_config.auth_method = AuthMethod::JwtFederated;
            config
        }

        const MAX_SECS: u64 = MAX_JWKS_INTERVAL_SECS;
        assert!(config_with(3600, 86400).validate().is_ok());
        assert!(config_with(1, 0).validate().is_ok());
        assert!(config_with(MAX_SECS, MAX_SECS).validate().is_ok());
        assert!(config_with(0, 86400).validate().is_err());
        assert!(config_with(MAX_SECS + 1, 86400).validate().is_err());
        assert!(config_with(3600, MAX_SECS + 1).validate().is_err());
        assert!(config_with(3600, u64::MAX).validate().is_err());

        let message = config_with(0, 86400)
            .validate()
            .map(|_| ())
            .err()
            .map(|error| error.to_string());
        assert_eq!(
            message.as_deref(),
            Some(
                "Configuration error: issuer 'g': JWKS refresh_interval_secs must be in 1..=31536000 seconds, got 0"
            )
        );

        let mut disabled = config_with(0, u64::MAX);
        if let Some(federated) = disabled.auth_config.federated_jwt_config.as_mut() {
            federated.issuers[0].enabled = false;
        }
        assert!(disabled.validate().is_ok());

        let mut unused = config_with(0, u64::MAX);
        unused.auth_config.auth_method = AuthMethod::Password;
        assert!(unused.validate().is_ok());
    }

    #[test]
    fn test_tls_config() {
        let tls = TlsConfig::new("cert.pem".into(), "key.pem".into())
            .with_ca_file("ca.pem".into())
            .with_require_client_cert(true);

        assert_eq!(tls.cert_file.to_str().unwrap(), "cert.pem");
        assert_eq!(tls.key_file.to_str().unwrap(), "key.pem");
        assert_eq!(tls.ca_file.unwrap().to_str().unwrap(), "ca.pem");
        assert!(tls.require_client_cert);
    }

    #[test]
    fn test_quic_config() {
        let quic = QuicConfig::new("cert.pem".into(), "key.pem".into())
            .with_ca_file("ca.pem".into())
            .with_require_client_cert(true)
            .with_bind_address("0.0.0.0:14567".parse::<SocketAddr>().unwrap());

        assert_eq!(quic.cert_file.to_str().unwrap(), "cert.pem");
        assert_eq!(quic.key_file.to_str().unwrap(), "key.pem");
        assert_eq!(quic.ca_file.unwrap().to_str().unwrap(), "ca.pem");
        assert!(quic.require_client_cert);
        assert_eq!(quic.bind_addresses.len(), 1);
        assert_eq!(quic.bind_addresses[0].to_string(), "0.0.0.0:14567");
    }

    #[test]
    fn test_websocket_config() {
        let ws = WebSocketConfig::new()
            .with_bind_address("0.0.0.0:8443".parse::<SocketAddr>().unwrap())
            .with_path("/ws")
            .with_tls(true);

        assert_eq!(ws.bind_addresses.len(), 1);
        assert_eq!(ws.bind_addresses[0].to_string(), "0.0.0.0:8443");
        assert_eq!(ws.path, "/ws");
        assert!(ws.use_tls);
        assert_eq!(ws.health_path, None);
    }

    #[test]
    fn websocket_health_path_defaults_to_none_when_absent_from_the_config_file() {
        let config: BrokerConfig = serde_json::from_str(
            r#"{"websocket_config": {"bind_addresses": ["127.0.0.1:8080"], "path": "/mqtt"}}"#,
        )
        .unwrap();
        assert_eq!(config.websocket_config.unwrap().health_path, None);
    }

    #[test]
    fn websocket_health_path_is_read_from_the_config_file() {
        let config: BrokerConfig =
            serde_json::from_str(r#"{"websocket_tls_config": {"health_path": "/health"}}"#)
                .unwrap();
        assert_eq!(
            config.websocket_tls_config.unwrap().health_path.as_deref(),
            Some("/health")
        );
    }

    #[test]
    fn websocket_health_path_must_start_with_a_slash() {
        let config = BrokerConfig::default()
            .with_websocket(WebSocketConfig::new().with_health_path("health"));
        assert!(config.validate().is_err());
    }

    #[test]
    fn websocket_health_path_must_differ_from_the_websocket_path() {
        let config = BrokerConfig::default()
            .with_websocket_tls(WebSocketConfig::new().with_health_path("/mqtt"));
        assert!(config.validate().is_err());
    }

    #[test]
    fn websocket_health_path_must_be_a_plain_path() {
        for health_path in ["/health?x", "/health#x", "/he alth"] {
            let config = BrokerConfig::default()
                .with_websocket(WebSocketConfig::new().with_health_path(health_path));
            assert!(config.validate().is_err(), "{health_path} was accepted");
        }
    }

    #[test]
    fn websocket_health_path_is_accepted_when_valid() {
        let config = BrokerConfig::default()
            .with_websocket(WebSocketConfig::new().with_health_path("/health"));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_storage_config() {
        let storage = StorageConfig::new()
            .with_backend(StorageBackend::Memory)
            .with_base_dir("/tmp/mqtt".into())
            .with_cleanup_interval(Duration::from_secs(1800))
            .with_persistence(false);

        assert_eq!(storage.backend, StorageBackend::Memory);
        assert_eq!(storage.base_dir.to_str().unwrap(), "/tmp/mqtt");
        assert_eq!(storage.cleanup_interval, Duration::from_secs(1800));
        assert!(!storage.enable_persistence);
    }
}
