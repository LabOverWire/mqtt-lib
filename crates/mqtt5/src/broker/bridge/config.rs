//! Bridge configuration types

use crate::time::Duration;
use crate::transport::StreamStrategy;
use crate::QoS;
pub use mqtt5_protocol::BridgeDirection;
use serde::{Deserialize, Serialize};

/// Bridge connection configuration
#[derive(Clone, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct BridgeConfig {
    /// Unique name for this bridge
    pub name: String,

    /// Remote broker address (hostname:port)
    pub remote_address: String,

    /// Client ID to use when connecting to remote broker
    pub client_id: String,

    /// Username for authentication (optional)
    pub username: Option<String>,

    /// Password for authentication (optional)
    pub password: Option<String>,

    /// Transport protocol to use for the bridge connection
    #[serde(default)]
    pub protocol: BridgeProtocol,

    /// Whether to use TLS (optional, deprecated: use `protocol` instead)
    #[serde(default)]
    pub use_tls: bool,

    /// TLS server name for verification (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_server_name: Option<String>,

    /// Path to CA certificate file for TLS verification (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,

    /// Path to client certificate file for mTLS (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_cert_file: Option<String>,

    /// Path to client private key file for mTLS (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_key_file: Option<String>,

    /// Disable TLS certificate verification (for testing only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insecure: Option<bool>,

    /// QUIC stream strategy (only used when protocol is quic or quics)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_stream_strategy: Option<StreamStrategy>,

    /// Enable `MQoQ` flow headers for QUIC connections
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_flow_headers: Option<bool>,

    /// Enable QUIC datagrams for `QoS` 0 messages
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_datagrams: Option<bool>,

    /// Maximum concurrent QUIC streams
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_max_streams: Option<usize>,

    /// Fallback protocols to try if primary protocol fails
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_protocols: Vec<BridgeProtocol>,

    /// Convenience flag: fall back to TCP if primary protocol fails
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback_tcp: bool,

    /// Allow the password to be sent over a plain TCP fallback (`fallback_tcp`, or `tcp` in
    /// `fallback_protocols`) when the primary protocol is encrypted. Without it such a bridge
    /// is refused by `validate` and never attempts the plain TCP fallback
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_fallback_credentials_without_tls: bool,

    /// ALPN protocols (e.g., `["x-amzn-mqtt-ca"]` for AWS `IoT`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpn_protocols: Option<Vec<String>>,

    /// Indicate this is a bridge connection (mosquitto compatibility)
    #[serde(default = "default_try_private")]
    pub try_private: bool,

    /// Whether to start with a clean session
    #[serde(default = "default_clean_start")]
    pub clean_start: bool,

    /// Keep-alive interval in seconds
    #[serde(default = "default_keepalive")]
    pub keepalive: u16,

    /// MQTT protocol version
    #[serde(default)]
    pub protocol_version: MqttVersion,

    /// Delay between reconnection attempts (deprecated: use `initial_reconnect_delay`)
    #[serde(with = "humantime_serde", default = "default_reconnect_delay")]
    pub reconnect_delay: Duration,

    /// Initial delay for first reconnection attempt
    #[serde(with = "humantime_serde", default = "default_reconnect_delay")]
    pub initial_reconnect_delay: Duration,

    /// Maximum delay between reconnection attempts
    #[serde(with = "humantime_serde", default = "default_max_reconnect_delay")]
    pub max_reconnect_delay: Duration,

    /// Multiplier for exponential backoff
    #[serde(default = "default_backoff_multiplier")]
    pub backoff_multiplier: f64,

    /// Maximum reconnection attempts (None = infinite)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_reconnect_attempts: Option<u32>,

    /// Number of connection retries per broker before trying fallback protocol
    #[serde(default = "default_connection_retries")]
    pub connection_retries: u8,

    /// Delay before first retry attempt (quick retry)
    #[serde(with = "humantime_serde", default = "default_first_retry_delay")]
    pub first_retry_delay: Duration,

    /// Enable jitter on retry delays (±25%) to prevent thundering herd
    #[serde(default = "default_retry_jitter")]
    pub retry_jitter: bool,

    #[serde(default = "default_outbound_queue_capacity")]
    pub outbound_queue_capacity: usize,

    /// Backup broker addresses for failover
    #[serde(default)]
    pub backup_brokers: Vec<String>,

    /// Interval for health-checking primary broker when connected to backup, doubled after each
    /// failback that ends on a backup again, up to `max_reconnect_delay` but never below this interval
    #[serde(
        with = "humantime_serde",
        default = "default_primary_health_check_interval"
    )]
    pub primary_health_check_interval: Duration,

    /// Whether to automatically failback to primary when it becomes available
    #[serde(default = "default_enable_failback")]
    pub enable_failback: bool,

    /// Topic mappings for this bridge
    #[serde(default)]
    pub topics: Vec<TopicMapping>,

    /// Loop prevention TTL - how long to remember message fingerprints
    #[serde(with = "humantime_serde", default = "default_loop_prevention_ttl")]
    pub loop_prevention_ttl: Duration,

    /// Loop prevention cache size - maximum number of fingerprints to store
    #[serde(default = "default_loop_prevention_cache_size")]
    pub loop_prevention_cache_size: usize,
}

impl std::fmt::Debug for BridgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeConfig")
            .field("name", &self.name)
            .field("remote_address", &self.remote_address)
            .field("client_id", &self.client_id)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("protocol", &self.protocol)
            .field("use_tls", &self.use_tls)
            .field("insecure", &self.insecure)
            .field("topics", &self.topics)
            .finish_non_exhaustive()
    }
}

/// Topic mapping configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicMapping {
    /// Topic pattern (can include MQTT wildcards)
    pub pattern: String,

    /// Direction of message flow
    pub direction: BridgeDirection,

    /// Quality of Service level
    #[serde(default = "default_qos")]
    pub qos: QoS,

    /// Prefix to add to local topics (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_prefix: Option<String>,

    /// Prefix to add to remote topics (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_prefix: Option<String>,
}

impl From<&TopicMapping> for mqtt5_protocol::TopicMappingCore {
    fn from(mapping: &TopicMapping) -> Self {
        Self {
            pattern: mapping.pattern.clone(),
            direction: mapping.direction,
            qos: mapping.qos,
            local_prefix: mapping.local_prefix.clone(),
            remote_prefix: mapping.remote_prefix.clone(),
        }
    }
}

/// Transport protocol for bridge connections
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BridgeProtocol {
    /// Plain TCP (mqtt://)
    #[default]
    Tcp,
    /// TLS over TCP (mqtts://)
    Tls,
    /// QUIC (quic://), which verifies the server certificate like `QuicSecure` unless
    /// `insecure` is set
    Quic,
    /// QUIC with certificate verification (quics://)
    QuicSecure,
}

/// MQTT protocol version
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MqttVersion {
    /// MQTT 3.1
    #[serde(rename = "mqttv31")]
    V31,
    /// MQTT 3.1.1
    #[serde(rename = "mqttv311")]
    V311,
    /// MQTT 5.0
    #[serde(rename = "mqttv50")]
    #[default]
    V50,
}

fn default_try_private() -> bool {
    true
}

fn default_clean_start() -> bool {
    false
}

fn default_keepalive() -> u16 {
    60
}

fn default_reconnect_delay() -> Duration {
    Duration::from_secs(5)
}

fn default_max_reconnect_delay() -> Duration {
    Duration::from_secs(300)
}

fn default_backoff_multiplier() -> f64 {
    2.0
}

fn default_qos() -> QoS {
    QoS::AtMostOnce
}

fn default_primary_health_check_interval() -> Duration {
    Duration::from_secs(30)
}

fn default_enable_failback() -> bool {
    true
}

fn default_connection_retries() -> u8 {
    3
}

fn default_first_retry_delay() -> Duration {
    Duration::from_secs(1)
}

fn default_retry_jitter() -> bool {
    true
}

fn default_outbound_queue_capacity() -> usize {
    1000
}

fn default_loop_prevention_ttl() -> Duration {
    Duration::from_secs(60)
}

fn default_loop_prevention_cache_size() -> usize {
    10000
}

impl BridgeConfig {
    /// Creates a new bridge configuration
    pub fn new(name: impl Into<String>, remote_address: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            name: name.clone(),
            remote_address: remote_address.into(),
            client_id: format!("bridge-{name}"),
            username: None,
            password: None,
            protocol: BridgeProtocol::Tcp,
            use_tls: false,
            tls_server_name: None,
            ca_file: None,
            client_cert_file: None,
            client_key_file: None,
            insecure: None,
            quic_stream_strategy: None,
            quic_flow_headers: None,
            quic_datagrams: None,
            quic_max_streams: None,
            fallback_protocols: Vec::new(),
            fallback_tcp: false,
            allow_fallback_credentials_without_tls: false,
            alpn_protocols: None,
            try_private: true,
            clean_start: false,
            keepalive: 60,
            protocol_version: MqttVersion::V50,
            reconnect_delay: Duration::from_secs(5),
            initial_reconnect_delay: Duration::from_secs(5),
            max_reconnect_delay: Duration::from_secs(300),
            backoff_multiplier: 2.0,
            max_reconnect_attempts: None,
            connection_retries: 3,
            first_retry_delay: Duration::from_secs(1),
            retry_jitter: true,
            outbound_queue_capacity: default_outbound_queue_capacity(),
            backup_brokers: Vec::new(),
            primary_health_check_interval: Duration::from_secs(30),
            enable_failback: true,
            topics: Vec::new(),
            loop_prevention_ttl: Duration::from_secs(60),
            loop_prevention_cache_size: 10000,
        }
    }

    /// Adds a topic mapping to the bridge
    #[must_use]
    pub fn add_topic(
        mut self,
        pattern: impl Into<String>,
        direction: BridgeDirection,
        qos: QoS,
    ) -> Self {
        self.topics.push(TopicMapping {
            pattern: pattern.into(),
            direction,
            qos,
            local_prefix: None,
            remote_prefix: None,
        });
        self
    }

    /// Adds a backup broker address
    #[must_use]
    pub fn add_backup_broker(mut self, address: impl Into<String>) -> Self {
        self.backup_brokers.push(address.into());
        self
    }

    /// The error for a client certificate set without its key, or a key without its certificate.
    #[must_use]
    pub(crate) fn unpaired_client_auth_error(&self) -> Option<String> {
        match (&self.client_cert_file, &self.client_key_file) {
            (Some(_), None) => Some(format!(
                "Bridge '{}' sets client_cert_file without client_key_file: the client certificate and key must be given together",
                self.name
            )),
            (None, Some(_)) => Some(format!(
                "Bridge '{}' sets client_key_file without client_cert_file: the client certificate and key must be given together",
                self.name
            )),
            _ => None,
        }
    }

    /// Whether the password would be sent unencrypted: the primary protocol is encrypted, a
    /// fallback reaches plain TCP, `use_tls` does not turn that fallback into TLS, a password is
    /// set and `allow_fallback_credentials_without_tls` is not.
    #[must_use]
    fn password_reaches_plain_fallback(&self) -> bool {
        let falls_back_to_plain_tcp =
            self.fallback_tcp || self.fallback_protocols.contains(&BridgeProtocol::Tcp);
        !self.use_tls
            && self.protocol != BridgeProtocol::Tcp
            && falls_back_to_plain_tcp
            && self.password.is_some()
            && !self.allow_fallback_credentials_without_tls
    }

    /// Validates the configuration.
    ///
    /// # Errors
    /// Returns an error for an empty name, client ID or topic list, an empty topic pattern,
    /// `clean_start` set, a protocol version other than MQTT 5.0, a negative or non-finite
    /// `backoff_multiplier`, a zero `outbound_queue_capacity`, a zero
    /// `primary_health_check_interval` with failback enabled and backup brokers configured,
    /// `client_cert_file` or `client_key_file` set without the other, or a password that a plain
    /// TCP fallback from an encrypted protocol would send unencrypted without
    /// `allow_fallback_credentials_without_tls`.
    pub fn validate(&self) -> crate::Result<()> {
        use crate::error::MqttError;

        if self.name.is_empty() {
            return Err(MqttError::Configuration(
                "Bridge name cannot be empty".into(),
            ));
        }

        if self.client_id.is_empty() {
            return Err(MqttError::Configuration("Client ID cannot be empty".into()));
        }

        if self.topics.is_empty() {
            return Err(MqttError::Configuration(
                "Bridge must have at least one topic mapping".into(),
            ));
        }

        if self.outbound_queue_capacity == 0 {
            return Err(MqttError::Configuration(
                "Bridge outbound_queue_capacity must be at least 1".into(),
            ));
        }

        if self.clean_start {
            return Err(MqttError::Configuration(
                "Bridge sessions must persist (clean_start = false) so remote deliveries are acknowledged only once routed locally".into(),
            ));
        }

        if self.protocol_version != MqttVersion::V50 {
            return Err(MqttError::Configuration(
                "Bridge connections require MQTT 5.0 (session expiry and receive maximum)".into(),
            ));
        }

        if !self.backoff_multiplier.is_finite() || self.backoff_multiplier < 0.0 {
            return Err(MqttError::Configuration(
                "backoff_multiplier must be a finite number of at least zero".into(),
            ));
        }

        if self.enable_failback
            && !self.backup_brokers.is_empty()
            && self.primary_health_check_interval.is_zero()
        {
            return Err(MqttError::Configuration(
                "primary_health_check_interval must be greater than zero when failback to the primary is enabled with backup brokers"
                    .into(),
            ));
        }

        if let Some(message) = self.unpaired_client_auth_error() {
            return Err(MqttError::Configuration(message));
        }

        if self.password_reaches_plain_fallback() {
            return Err(MqttError::Configuration(format!(
                "Bridge '{}' falls back from {:?} to plain TCP and would send its password unencrypted: remove the TCP fallback or the password, set use_tls, or set allow_fallback_credentials_without_tls to true",
                self.name, self.protocol
            )));
        }

        for topic in &self.topics {
            if topic.pattern.is_empty() {
                return Err(MqttError::Configuration(
                    "Topic pattern cannot be empty".into(),
                ));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bridge_config_creation() {
        let config = BridgeConfig::new("test-bridge", "remote.broker:1883")
            .add_topic("sensors/+/data", BridgeDirection::Out, QoS::AtLeastOnce)
            .add_backup_broker("backup.broker:1883");

        assert_eq!(config.name, "test-bridge");
        assert_eq!(config.client_id, "bridge-test-bridge");
        assert_eq!(config.topics.len(), 1);
        assert_eq!(config.backup_brokers.len(), 1);
    }

    #[test]
    fn test_bridge_config_validation() {
        let mut config = BridgeConfig::new("test", "broker:1883");
        assert!(config.validate().is_err());

        config = config.add_topic("test/#", BridgeDirection::Both, QoS::AtMostOnce);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn backoff_multiplier_must_be_finite_and_not_negative() {
        let mut config = BridgeConfig::new("test", "broker:1883").add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );
        for refused in [-1.0, f64::NAN, f64::INFINITY] {
            config.backoff_multiplier = refused;
            assert!(config.validate().is_err(), "{refused}");
        }
        config.backoff_multiplier = 0.0;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn failback_needs_a_nonzero_health_check_interval() {
        let mut config = BridgeConfig::new("test", "broker:1883").add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );
        config.primary_health_check_interval = Duration::ZERO;
        assert!(config.validate().is_ok());

        config = config.add_backup_broker("backup:1883");
        assert!(config.validate().is_err());

        config.enable_failback = false;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_try_private_serialization() {
        let mut config = BridgeConfig::new("test-bridge", "remote.broker:1883").add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );
        config.try_private = true;

        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"try_private\":true"));

        let deserialized: BridgeConfig = serde_json::from_str(&json).unwrap();
        assert!(deserialized.try_private);
        assert_eq!(deserialized.name, "test-bridge");
    }

    #[test]
    fn test_try_private_default_value() {
        let config = BridgeConfig::new("test-bridge", "remote.broker:1883").add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );

        assert!(config.try_private);

        let json = r#"{
            "name": "test-bridge",
            "client_id": "bridge-test-bridge",
            "remote_address": "remote.broker:1883",
            "topics": [{
                "pattern": "test/#",
                "direction": "both",
                "qos": "AtMostOnce"
            }]
        }"#;

        let deserialized: BridgeConfig = serde_json::from_str(json).unwrap();
        assert!(deserialized.try_private);
    }

    #[test]
    fn test_try_private_false_serialization() {
        let mut config = BridgeConfig::new("test-bridge", "remote.broker:1883").add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );
        config.try_private = false;

        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"try_private\":false"));

        let deserialized: BridgeConfig = serde_json::from_str(&json).unwrap();
        assert!(!deserialized.try_private);
    }

    #[test]
    fn test_loop_prevention_defaults() {
        let config = BridgeConfig::new("test-bridge", "remote.broker:1883").add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );

        assert_eq!(config.loop_prevention_ttl, Duration::from_secs(60));
        assert_eq!(config.loop_prevention_cache_size, 10000);
    }

    #[test]
    fn test_loop_prevention_serialization() {
        let mut config = BridgeConfig::new("test-bridge", "remote.broker:1883").add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );
        config.loop_prevention_ttl = Duration::from_secs(120);
        config.loop_prevention_cache_size = 5000;

        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"loop_prevention_ttl\":\"2m\""));
        assert!(json.contains("\"loop_prevention_cache_size\":5000"));

        let deserialized: BridgeConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.loop_prevention_ttl, Duration::from_secs(120));
        assert_eq!(deserialized.loop_prevention_cache_size, 5000);
    }

    #[test]
    fn test_loop_prevention_from_json() {
        let json = r#"{
            "name": "test-bridge",
            "client_id": "bridge-test",
            "remote_address": "broker:1883",
            "loop_prevention_ttl": "5m",
            "loop_prevention_cache_size": 20000,
            "topics": [{
                "pattern": "test/#",
                "direction": "both",
                "qos": "AtMostOnce"
            }]
        }"#;

        let config: BridgeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.loop_prevention_ttl, Duration::from_secs(300));
        assert_eq!(config.loop_prevention_cache_size, 20000);
    }
}
