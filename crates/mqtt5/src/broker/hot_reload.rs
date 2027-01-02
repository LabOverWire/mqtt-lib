//! Configuration hot-reload system for the MQTT broker
//!
//! Reloads the broker configuration without restarting the broker.

use crate::broker::config::BrokerConfig;
use crate::error::{MqttError, Result};
use crate::time::{SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::sync::{broadcast, RwLock};
use tracing::{debug, error, info, warn};

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Configuration change notification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigChangeEvent {
    /// Timestamp of the change (seconds since UNIX epoch)
    pub timestamp: u64,
    /// Type of configuration change
    pub change_type: ConfigChangeType,
    /// Path to the changed configuration file
    pub config_path: PathBuf,
    /// Previous configuration hash
    pub previous_hash: u64,
    /// New configuration hash
    pub new_hash: u64,
}

/// Types of configuration changes
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConfigChangeType {
    /// Complete configuration reload
    FullReload,
    /// Authentication configuration changed
    AuthConfig,
    /// TLS configuration changed
    TlsConfig,
    /// Resource limits changed
    ResourceLimits,
    /// WebSocket configuration changed
    WebSocketConfig,
    /// Bridge configuration changed
    BridgeConfig,
    /// Storage configuration changed
    StorageConfig,
}

/// Hot-reload manager for broker configuration
pub struct HotReloadManager {
    /// Current configuration
    current_config: Arc<RwLock<BrokerConfig>>,
    /// Configuration file path
    config_path: PathBuf,
    /// Change notification sender
    change_sender: broadcast::Sender<ConfigChangeEvent>,
    /// File system watcher handle
    watcher_handle: Option<tokio::task::JoinHandle<()>>,
    /// Last known file modification time
    last_modified: Arc<RwLock<Option<crate::time::SystemTime>>>,
    /// Last known content hashes of linked auth files (ACL, password, SCRAM)
    linked_hashes: Arc<RwLock<HashMap<PathBuf, u64>>>,
    /// Configuration hash for change detection
    config_hash: Arc<RwLock<u64>>,
}

impl HotReloadManager {
    /// Creates a new hot-reload manager.
    ///
    /// # Errors
    /// This function currently does not return errors but the signature allows for future validation.
    pub fn new(config: BrokerConfig, config_path: PathBuf) -> Result<Self> {
        let (change_sender, _) = broadcast::channel(100);

        let initial_hash = Self::calculate_config_hash(&config);

        let manager = Self {
            current_config: Arc::new(RwLock::new(config)),
            config_path,
            change_sender,
            watcher_handle: None,
            last_modified: Arc::new(RwLock::new(None)),
            linked_hashes: Arc::new(RwLock::new(HashMap::new())),
            config_hash: Arc::new(RwLock::new(initial_hash)),
        };

        Ok(manager)
    }

    /// Starts the hot-reload system.
    ///
    /// # Errors
    /// This function currently does not return errors but the signature allows for future IO errors.
    pub async fn start(&mut self) -> Result<()> {
        info!("Starting configuration hot-reload system");

        if let Ok(metadata) = fs::metadata(&self.config_path).await {
            if let Ok(modified) = metadata.modified() {
                *self.last_modified.write().await = Some(modified);
            }
        }

        let linked_paths = Self::linked_auth_files(&*self.current_config.read().await);
        {
            let mut hashes = self.linked_hashes.write().await;
            for path in linked_paths.into_iter().flatten() {
                if let Some(hash) = Self::hash_file(&path).await {
                    hashes.insert(path, hash);
                }
            }
        }

        let watcher = self.start_file_watcher();
        self.watcher_handle = Some(watcher);

        info!(
            "Configuration hot-reload system started, monitoring: {:?}",
            self.config_path
        );
        Ok(())
    }

    /// Starts the file system watcher
    fn start_file_watcher(&self) -> tokio::task::JoinHandle<()> {
        let config_path = self.config_path.clone();
        let last_modified = self.last_modified.clone();
        let linked_hashes = self.linked_hashes.clone();
        let config_hash = self.config_hash.clone();
        let current_config = self.current_config.clone();
        let change_sender = self.change_sender.clone();

        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(crate::time::Duration::from_secs(5));

            loop {
                interval.tick().await;

                match Self::check_file_changed(&config_path, &last_modified).await {
                    Ok(true) => {
                        info!("Configuration file changed, reloading: {:?}", config_path);

                        match Self::reload_config_file(&config_path).await {
                            Ok(new_config) => {
                                let new_hash = Self::calculate_config_hash(&new_config);
                                let old_hash = *config_hash.read().await;

                                if new_hash == old_hash {
                                    debug!("Configuration file changed but content hash unchanged");
                                } else {
                                    if let Err(e) = new_config.validate() {
                                        error!(
                                            "Invalid configuration file, ignoring reload: {}",
                                            e
                                        );
                                        continue;
                                    }

                                    Self::store_parsed_config(&current_config, new_config).await;
                                    *config_hash.write().await = new_hash;

                                    let event = ConfigChangeEvent {
                                        timestamp: unix_timestamp_secs(),
                                        change_type: ConfigChangeType::FullReload,
                                        config_path: config_path.clone(),
                                        previous_hash: old_hash,
                                        new_hash,
                                    };

                                    if let Err(e) = change_sender.send(event) {
                                        warn!("Failed to send config change notification: {e}");
                                    }

                                    info!("Configuration successfully reloaded");
                                }
                            }
                            Err(e) => {
                                error!("Failed to reload configuration: {e}");
                            }
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        warn!("Error checking configuration file: {e}");
                    }
                }

                if Self::check_linked_files_changed(&current_config, &linked_hashes).await {
                    let hash = *config_hash.read().await;
                    let event = ConfigChangeEvent {
                        timestamp: unix_timestamp_secs(),
                        change_type: ConfigChangeType::AuthConfig,
                        config_path: config_path.clone(),
                        previous_hash: hash,
                        new_hash: hash,
                    };
                    if let Err(e) = change_sender.send(event) {
                        warn!("Failed to send auth file change notification: {e}");
                    }
                }
            }
        });

        handle
    }

    fn linked_auth_files(config: &BrokerConfig) -> [Option<PathBuf>; 3] {
        [
            config.auth_config.acl_file.clone(),
            config.auth_config.password_file.clone(),
            config.auth_config.scram_file.clone(),
        ]
    }

    async fn hash_file(path: &Path) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let bytes = fs::read(path).await.ok()?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        Some(hasher.finish())
    }

    async fn check_linked_files_changed(
        current_config: &Arc<RwLock<BrokerConfig>>,
        linked_hashes: &Arc<RwLock<HashMap<PathBuf, u64>>>,
    ) -> bool {
        let paths = {
            let config = current_config.read().await;
            Self::linked_auth_files(&config)
        };

        let mut hashes = linked_hashes.write().await;
        let mut changed = false;

        for path in paths.into_iter().flatten() {
            let Some(hash) = Self::hash_file(&path).await else {
                continue;
            };

            match hashes.get(&path) {
                Some(&last) if hash != last => {
                    info!("Linked auth file changed, reloading: {path:?}");
                    hashes.insert(path, hash);
                    changed = true;
                }
                Some(_) => {}
                None => {
                    hashes.insert(path, hash);
                }
            }
        }

        changed
    }

    /// Checks if the configuration file has been modified
    async fn check_file_changed(
        config_path: &Path,
        last_modified: &Arc<RwLock<Option<crate::time::SystemTime>>>,
    ) -> Result<bool> {
        let metadata = fs::metadata(config_path)
            .await
            .map_err(|e| MqttError::Io(format!("Failed to read config file metadata: {e}")))?;

        let current_modified = metadata
            .modified()
            .map_err(|e| MqttError::Io(format!("Failed to get file modification time: {e}")))?;

        let mut last_mod = last_modified.write().await;

        if let Some(last) = *last_mod {
            if current_modified > last {
                *last_mod = Some(current_modified);
                return Ok(true);
            }
        } else {
            *last_mod = Some(current_modified);
        }

        Ok(false)
    }

    /// Reloads configuration from file.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or contains invalid JSON/TOML.
    pub async fn reload_config_file(config_path: &Path) -> Result<BrokerConfig> {
        let config_content = fs::read_to_string(config_path)
            .await
            .map_err(|e| MqttError::Io(format!("Failed to read config file: {e}")))?;

        let config = if config_path.extension().and_then(|s| s.to_str()) == Some("toml") {
            toml::from_str(&config_content)
                .map_err(|e| MqttError::Configuration(format!("Invalid TOML config: {e}")))?
        } else {
            serde_json::from_str(&config_content)
                .map_err(|e| MqttError::Configuration(format!("Invalid JSON config: {e}")))?
        };

        Ok(config)
    }

    async fn store_parsed_config(current_config: &RwLock<BrokerConfig>, parsed: BrokerConfig) {
        let mut config = current_config.write().await;
        *config = parsed.with_code_only_fields_from(&config);
    }

    fn calculate_config_hash(config: &BrokerConfig) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        let json = serde_json::to_string(config).unwrap_or_default();
        json.hash(&mut hasher);
        hasher.finish()
    }

    /// Gets the current configuration
    pub async fn get_config(&self) -> BrokerConfig {
        self.current_config.read().await.clone()
    }

    /// Manually triggers a configuration reload. Sends a change event and returns `true` when
    /// the config file or a linked auth file changed; returns `false` and sends nothing when
    /// neither did.
    ///
    /// # Errors
    /// Returns an error if the config file cannot be read or the new config is invalid.
    pub async fn reload_now(&self) -> Result<bool> {
        info!("Manually triggering configuration reload");

        let new_config = Self::reload_config_file(&self.config_path).await?;
        let new_hash = Self::calculate_config_hash(&new_config);
        let old_hash = *self.config_hash.read().await;

        let change_type = if new_hash == old_hash {
            if !Self::check_linked_files_changed(&self.current_config, &self.linked_hashes).await {
                info!("Configuration file and linked files unchanged");
                return Ok(false);
            }
            ConfigChangeType::AuthConfig
        } else {
            new_config.validate()?;

            Self::store_parsed_config(&self.current_config, new_config).await;
            *self.config_hash.write().await = new_hash;
            Self::check_linked_files_changed(&self.current_config, &self.linked_hashes).await;
            ConfigChangeType::FullReload
        };

        let event = ConfigChangeEvent {
            timestamp: unix_timestamp_secs(),
            change_type,
            config_path: self.config_path.clone(),
            previous_hash: old_hash,
            new_hash,
        };

        if let Err(e) = self.change_sender.send(event) {
            warn!("Failed to send config change notification: {e}");
        }

        info!("Configuration manually reloaded successfully");
        Ok(true)
    }

    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    #[must_use]
    pub fn current_config_handle(&self) -> Arc<RwLock<BrokerConfig>> {
        Arc::clone(&self.current_config)
    }

    #[must_use]
    pub fn subscribe_to_changes(&self) -> broadcast::Receiver<ConfigChangeEvent> {
        self.change_sender.subscribe()
    }

    /// Applies specific configuration changes without full reload.
    ///
    /// # Errors
    /// Returns an error if the updated configuration fails validation.
    pub async fn apply_partial_config(
        &self,
        change_type: ConfigChangeType,
        update_fn: impl FnOnce(&mut BrokerConfig),
    ) -> Result<()> {
        info!("Applying partial configuration change: {:?}", change_type);

        let mut config = self.current_config.write().await;
        let old_hash = Self::calculate_config_hash(&config);

        update_fn(&mut config);

        config.validate()?;

        let new_hash = Self::calculate_config_hash(&config);

        let event = ConfigChangeEvent {
            timestamp: unix_timestamp_secs(),
            change_type,
            config_path: self.config_path.clone(),
            previous_hash: old_hash,
            new_hash,
        };

        if let Err(e) = self.change_sender.send(event) {
            warn!("Failed to send config change notification: {e}");
        }

        info!("Partial configuration change applied successfully");
        Ok(())
    }

    #[must_use]
    pub fn get_stats(&self) -> HotReloadStats {
        HotReloadStats {
            config_path: self.config_path.clone(),
            current_hash: futures::executor::block_on(async { *self.config_hash.read().await }),
            subscribers: self.change_sender.receiver_count(),
        }
    }
}

/// Statistics for the hot-reload system
#[derive(Debug, Serialize)]
pub struct HotReloadStats {
    pub config_path: PathBuf,
    pub current_hash: u64,
    pub subscribers: usize,
}

/// Integration helper for broker components
pub struct ConfigSubscriber {
    receiver: broadcast::Receiver<ConfigChangeEvent>,
    component_name: String,
}

impl ConfigSubscriber {
    #[must_use]
    pub fn new(receiver: broadcast::Receiver<ConfigChangeEvent>, component_name: String) -> Self {
        Self {
            receiver,
            component_name,
        }
    }

    /// Waits for the next configuration change.
    ///
    /// # Errors
    /// Returns an error if the change channel is closed.
    pub async fn wait_for_change(&mut self) -> Result<ConfigChangeEvent> {
        loop {
            match self.receiver.recv().await {
                Ok(event) => {
                    debug!(
                        "Component '{}' received config change: {:?}",
                        self.component_name, event.change_type
                    );
                    return Ok(event);
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(MqttError::InvalidState(
                        "Config change channel closed".to_string(),
                    ));
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                        "Component '{}' lagged behind, skipped {} config changes",
                        self.component_name, skipped
                    );
                }
            }
        }
    }

    /// Checks for pending configuration changes without blocking
    pub fn try_recv_change(&mut self) -> Option<ConfigChangeEvent> {
        match self.receiver.try_recv() {
            Ok(event) => {
                debug!(
                    "Component '{}' received config change: {:?}",
                    self.component_name, event.change_type
                );
                Some(event)
            }
            Err(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn federated_config(refresh_interval_secs: u64) -> BrokerConfig {
        use crate::broker::config::{
            AuthMethod, FederatedJwtConfig, JwtIssuerConfig, JwtKeySource,
        };
        let mut config = BrokerConfig::default();
        config.auth_config.auth_method = AuthMethod::JwtFederated;
        config.auth_config.federated_jwt_config = Some(FederatedJwtConfig {
            issuers: vec![JwtIssuerConfig::new(
                "g",
                "https://accounts.google.com",
                JwtKeySource::Jwks {
                    uri: "https://www.googleapis.com/oauth2/v3/certs".to_string(),
                    fallback_key_file: "fallback.pem".into(),
                    refresh_interval_secs,
                    cache_ttl_secs: 86400,
                },
            )],
            clock_skew_secs: 60,
        });
        config
    }

    fn refresh_interval(config: &BrokerConfig) -> Option<u64> {
        use crate::broker::config::JwtKeySource;
        let federated = config.auth_config.federated_jwt_config.as_ref()?;
        match federated.issuers.first()?.key_source {
            JwtKeySource::Jwks {
                refresh_interval_secs,
                ..
            } => Some(refresh_interval_secs),
            JwtKeySource::StaticFile { .. } => None,
        }
    }

    #[tokio::test]
    async fn reload_with_a_zero_jwks_refresh_interval_keeps_the_running_config() {
        let temp_file = NamedTempFile::new().unwrap();
        tokio::fs::write(
            temp_file.path(),
            serde_json::to_string_pretty(&federated_config(0)).unwrap(),
        )
        .await
        .unwrap();
        let manager =
            HotReloadManager::new(federated_config(3600), temp_file.path().to_path_buf()).unwrap();

        let refused = manager
            .reload_now()
            .await
            .err()
            .map(|error| error.to_string());
        assert!(
            refused
                .as_deref()
                .is_some_and(|message| message.contains("refresh_interval_secs")),
            "{refused:?}"
        );
        assert_eq!(refresh_interval(&manager.get_config().await), Some(3600));
    }

    #[tokio::test]
    async fn test_hot_reload_manager() {
        let temp_file = NamedTempFile::new().unwrap();
        let initial_config = BrokerConfig::default();
        let config_json = serde_json::to_string_pretty(&initial_config).unwrap();

        tokio::fs::write(temp_file.path(), config_json)
            .await
            .unwrap();

        let mut manager =
            HotReloadManager::new(initial_config.clone(), temp_file.path().to_path_buf()).unwrap();

        let mut subscriber =
            ConfigSubscriber::new(manager.subscribe_to_changes(), "test".to_string());

        manager.start().await.unwrap();

        let mut updated_config = initial_config;
        updated_config.max_clients = 5000;
        let updated_json = serde_json::to_string_pretty(&updated_config).unwrap();

        tokio::fs::write(temp_file.path(), updated_json)
            .await
            .unwrap();

        let change_result = tokio::time::timeout(
            crate::time::Duration::from_secs(2),
            subscriber.wait_for_change(),
        )
        .await;

        match change_result {
            Ok(Ok(event)) => {
                assert!(matches!(event.change_type, ConfigChangeType::FullReload));

                let current_config = manager.get_config().await;
                assert_eq!(current_config.max_clients, 5000);
            }
            Ok(Err(e)) => panic!("Failed to receive config change: {e}"),
            Err(_) => {
                info!("File watcher timeout, testing manual reload");
                let reloaded = manager.reload_now().await.unwrap();
                assert!(reloaded);

                let current_config = manager.get_config().await;
                assert_eq!(current_config.max_clients, 5000);
            }
        }
    }

    #[tokio::test]
    async fn test_partial_config_update() {
        let temp_file = NamedTempFile::new().unwrap();
        let initial_config = BrokerConfig::default();

        let manager =
            HotReloadManager::new(initial_config, temp_file.path().to_path_buf()).unwrap();

        manager
            .apply_partial_config(ConfigChangeType::ResourceLimits, |config| {
                config.max_clients = 10000;
            })
            .await
            .unwrap();

        let updated_config = manager.get_config().await;
        assert_eq!(updated_config.max_clients, 10000);
    }

    #[tokio::test]
    async fn test_config_validation() {
        let temp_file = NamedTempFile::new().unwrap();
        let initial_config = BrokerConfig::default();

        let manager =
            HotReloadManager::new(initial_config, temp_file.path().to_path_buf()).unwrap();

        let result = manager
            .apply_partial_config(ConfigChangeType::ResourceLimits, |config| {
                config.max_clients = 0;
            })
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_config_change_event_timestamp() {
        let temp_file = NamedTempFile::new().unwrap();
        let initial_config = BrokerConfig::default();

        let manager =
            HotReloadManager::new(initial_config.clone(), temp_file.path().to_path_buf()).unwrap();

        let mut subscriber =
            ConfigSubscriber::new(manager.subscribe_to_changes(), "timestamp_test".to_string());

        let before_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        manager
            .apply_partial_config(ConfigChangeType::ResourceLimits, |config| {
                config.max_clients = 3000;
            })
            .await
            .unwrap();

        let after_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let event = subscriber.wait_for_change().await.unwrap();

        assert!(event.timestamp >= before_timestamp);
        assert!(event.timestamp <= after_timestamp);
        assert!(matches!(
            event.change_type,
            ConfigChangeType::ResourceLimits
        ));
    }

    #[tokio::test]
    async fn test_linked_auth_file_first_sight_is_not_a_change() {
        let acl = NamedTempFile::new().unwrap();
        tokio::fs::write(acl.path(), "topic readwrite #\n")
            .await
            .unwrap();

        let mut config = BrokerConfig::default();
        config.auth_config.acl_file = Some(acl.path().to_path_buf());
        let current = Arc::new(RwLock::new(config));
        let hashes = Arc::new(RwLock::new(HashMap::new()));

        assert!(!HotReloadManager::check_linked_files_changed(&current, &hashes).await);
        assert!(hashes.read().await.contains_key(acl.path()));
    }

    #[tokio::test]
    async fn test_linked_auth_file_change_detected() {
        let acl = NamedTempFile::new().unwrap();
        tokio::fs::write(acl.path(), "topic readwrite #\n")
            .await
            .unwrap();

        let mut config = BrokerConfig::default();
        config.auth_config.acl_file = Some(acl.path().to_path_buf());
        let current = Arc::new(RwLock::new(config));
        let hashes = Arc::new(RwLock::new(HashMap::new()));

        assert!(!HotReloadManager::check_linked_files_changed(&current, &hashes).await);

        tokio::fs::write(acl.path(), "topic readwrite #\ntopic read $SYS/#\n")
            .await
            .unwrap();

        assert!(HotReloadManager::check_linked_files_changed(&current, &hashes).await);
        assert!(!HotReloadManager::check_linked_files_changed(&current, &hashes).await);
    }

    struct NoopHandler;

    impl crate::broker::events::BrokerEventHandler for NoopHandler {}

    #[tokio::test]
    async fn reload_now_keeps_fields_set_in_code() {
        let temp_file = NamedTempFile::new().unwrap();
        let changed = BrokerConfig::default().with_max_clients(4321);
        tokio::fs::write(temp_file.path(), serde_json::to_string(&changed).unwrap())
            .await
            .unwrap();

        let handler: Arc<dyn crate::broker::events::BrokerEventHandler> = Arc::new(NoopHandler);
        let initial = BrokerConfig::default().with_event_handler(Arc::clone(&handler));
        #[cfg(feature = "opentelemetry")]
        let initial = initial.with_opentelemetry(crate::telemetry::TelemetryConfig::new(
            "reload-test-service",
        ));

        let manager = HotReloadManager::new(initial, temp_file.path().to_path_buf()).unwrap();
        assert!(manager.reload_now().await.unwrap());

        let reloaded = manager.get_config().await;
        assert_eq!(reloaded.max_clients, 4321);
        assert!(reloaded
            .event_handler
            .as_ref()
            .is_some_and(|kept| Arc::ptr_eq(kept, &handler)));
        #[cfg(feature = "opentelemetry")]
        assert_eq!(
            reloaded
                .opentelemetry_config
                .as_ref()
                .map(|telemetry| telemetry.service_name.as_str()),
            Some("reload-test-service")
        );
    }

    #[tokio::test]
    async fn test_linked_auth_file_absent_is_ignored() {
        let mut config = BrokerConfig::default();
        config.auth_config.acl_file = Some(PathBuf::from("/nonexistent/acl.txt"));
        let current = Arc::new(RwLock::new(config));
        let hashes = Arc::new(RwLock::new(HashMap::new()));

        assert!(!HotReloadManager::check_linked_files_changed(&current, &hashes).await);
    }
}
