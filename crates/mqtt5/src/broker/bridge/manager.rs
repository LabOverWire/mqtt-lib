//! Bridge manager for handling multiple bridge connections

use crate::broker::bridge::{
    BridgeConfig, BridgeConnection, BridgeError, BridgeStats, LoopPrevention, Result,
};
use crate::broker::router::MessageRouter;
use crate::packet::publish::PublishPacket;
use parking_lot::RwLock;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tracing::{debug, error, info};

struct RunningBridge {
    connection: Arc<BridgeConnection>,
    task: JoinHandle<()>,
    runtime: Handle,
    stopped: bool,
}

impl RunningBridge {
    async fn shut_down(mut self) -> Result<()> {
        let stopped = self.connection.stop().await;
        self.stopped = true;
        self.task.abort();
        if let Err(e) = (&mut self.task).await {
            if !e.is_cancelled() {
                error!(
                    "Bridge '{}' task failed: {e}",
                    self.connection.config().name
                );
            }
        }
        stopped
    }
}

impl Drop for RunningBridge {
    fn drop(&mut self) {
        self.task.abort();
        if !self.stopped {
            let connection = Arc::clone(&self.connection);
            self.runtime.spawn(async move { connection.close().await });
        }
    }
}

/// Manages multiple bridge connections
pub struct BridgeManager {
    bridges: Arc<RwLock<HashMap<String, RunningBridge>>>,
    router: Arc<MessageRouter>,
    loop_prevention: Arc<RwLock<Option<Arc<LoopPrevention>>>>,
    runtime_handle: Option<Handle>,
    state_dir: Option<PathBuf>,
}

impl BridgeManager {
    #[must_use]
    pub fn new(router: Arc<MessageRouter>) -> Self {
        Self {
            bridges: Arc::new(RwLock::new(HashMap::new())),
            router,
            loop_prevention: Arc::new(RwLock::new(None)),
            runtime_handle: None,
            state_dir: None,
        }
    }

    #[must_use]
    pub fn with_runtime(router: Arc<MessageRouter>, handle: Handle) -> Self {
        Self {
            bridges: Arc::new(RwLock::new(HashMap::new())),
            router,
            loop_prevention: Arc::new(RwLock::new(None)),
            runtime_handle: Some(handle),
            state_dir: None,
        }
    }

    /// Gives every bridge added afterwards a file under `dir` for the filters it subscribed
    /// on each remote (see [`BridgeConnection::with_state_dir`]).
    #[must_use]
    pub fn with_state_dir(mut self, dir: PathBuf) -> Self {
        self.state_dir = Some(dir);
        self
    }

    pub fn set_loop_prevention(&self, ttl: crate::time::Duration, cache_size: usize) {
        let lp = Arc::new(LoopPrevention::new(ttl, cache_size));
        *self.loop_prevention.write() = Some(lp);
        info!(
            ttl_secs = ttl.as_secs(),
            cache_size = cache_size,
            "Loop prevention configured at manager level"
        );
    }

    fn get_or_init_loop_prevention(&self, config: &BridgeConfig) -> Arc<LoopPrevention> {
        let mut guard = self.loop_prevention.write();
        if let Some(ref lp) = *guard {
            let existing_ttl = lp.ttl();
            let existing_cache_size = lp.max_cache_size();
            if config.loop_prevention_ttl != existing_ttl
                || config.loop_prevention_cache_size != existing_cache_size
            {
                tracing::warn!(
                    bridge = %config.name,
                    bridge_ttl_secs = config.loop_prevention_ttl.as_secs(),
                    bridge_cache_size = config.loop_prevention_cache_size,
                    active_ttl_secs = existing_ttl.as_secs(),
                    active_cache_size = existing_cache_size,
                    "Bridge has different loop prevention settings than active config; using active config"
                );
            }
            return lp.clone();
        }
        let lp = Arc::new(LoopPrevention::new(
            config.loop_prevention_ttl,
            config.loop_prevention_cache_size,
        ));
        *guard = Some(lp.clone());
        info!(
            ttl_secs = config.loop_prevention_ttl.as_secs(),
            cache_size = config.loop_prevention_cache_size,
            "Loop prevention initialized from bridge config"
        );
        lp
    }

    /// Adds a new bridge.
    ///
    /// # Errors
    /// Returns an error if a bridge with the same name already exists, or if the
    /// configuration is invalid (see [`BridgeConfig::validate`]).
    pub fn add_bridge(&self, config: BridgeConfig) -> Result<()> {
        if self.bridges.read().contains_key(&config.name) {
            return Err(already_exists(&config.name));
        }

        let bridge = self.build_bridge(config)?;
        self.launch_bridge(bridge)
    }

    fn build_bridge(&self, config: BridgeConfig) -> Result<Arc<BridgeConnection>> {
        let bridge = BridgeConnection::new(config, self.router.clone())?;
        let bridge = match &self.state_dir {
            Some(dir) => bridge.with_state_dir(dir),
            None => bridge,
        };
        self.get_or_init_loop_prevention(bridge.config());
        Ok(Arc::new(bridge))
    }

    fn launch_bridge(&self, bridge: Arc<BridgeConnection>) -> Result<()> {
        let mut bridges = self.bridges.write();
        let Entry::Vacant(slot) = bridges.entry(bridge.config().name.clone()) else {
            return Err(already_exists(&bridge.config().name));
        };

        bridge.start();

        let runtime = self.runtime_handle.clone().unwrap_or_else(Handle::current);
        let bridge_clone = bridge.clone();
        let task = runtime.spawn(async move {
            if let Err(e) = Box::pin(bridge_clone.run()).await {
                error!("Bridge task error: {e}");
            }
        });

        slot.insert(RunningBridge {
            connection: bridge,
            task,
            runtime,
            stopped: false,
        });
        Ok(())
    }

    /// Removes a bridge.
    ///
    /// The bridge and its task leave the manager together before the bridge is stopped,
    /// so a bridge of the same name added while this call waits for the stop is kept
    /// running.
    ///
    /// # Errors
    /// Returns an error if the bridge is not found or stop fails.
    pub async fn remove_bridge(&self, name: &str) -> Result<()> {
        let removed = self.bridges.write().remove(name);
        let Some(running) = removed else {
            return Err(BridgeError::ConfigurationError(format!(
                "Bridge '{name}' not found"
            )));
        };

        running.shut_down().await?;
        info!("Removed bridge '{name}'");
        Ok(())
    }

    /// Handles outgoing messages (called by `MessageRouter`).
    pub async fn handle_outgoing(&self, packet: &PublishPacket) {
        debug!(
            topic = %packet.topic_name,
            payload_len = packet.payload.len(),
            "handle_outgoing called"
        );

        if packet.topic_name.starts_with("$SYS/") {
            debug!(topic = %packet.topic_name, "skipping $SYS topic");
            return;
        }

        let loop_prevention = self.loop_prevention.read().clone();
        if let Some(lp) = loop_prevention {
            if !lp.check_message(packet).await {
                debug!(
                    topic = %packet.topic_name,
                    "Message loop detected, not forwarding to bridges"
                );
                return;
            }
        }

        let bridge_list = self.connections();

        if bridge_list.is_empty() {
            debug!(topic = %packet.topic_name, "no bridges configured");
            return;
        }

        debug!(
            topic = %packet.topic_name,
            bridge_count = bridge_list.len(),
            "forwarding to bridges"
        );

        for (name, bridge) in bridge_list {
            debug!(bridge = %name, topic = %packet.topic_name, "calling forward_message");
            bridge.forward_message(packet);
        }
    }

    /// Gets statistics for all bridges
    pub async fn get_all_stats(&self) -> HashMap<String, BridgeStats> {
        let bridge_list = self.connections();

        let mut stats = HashMap::new();
        for (name, bridge) in bridge_list {
            stats.insert(name, bridge.get_stats().await);
        }
        stats
    }

    /// Gets statistics for a specific bridge
    pub async fn get_bridge_stats(&self, name: &str) -> Option<BridgeStats> {
        let bridge = {
            let bridges = self.bridges.read();
            bridges.get(name).map(|running| running.connection.clone())
        };
        if let Some(bridge) = bridge {
            Some(bridge.get_stats().await)
        } else {
            None
        }
    }

    #[must_use]
    pub fn list_bridges(&self) -> Vec<String> {
        self.bridges.read().keys().cloned().collect()
    }

    /// Stops all bridges.
    ///
    /// # Errors
    /// Returns an error if any bridge fails to stop.
    pub async fn stop_all(&self) -> Result<()> {
        info!("Stopping all bridges");

        let names = self.list_bridges();
        for name in names {
            let removed = self.bridges.write().remove(&name);
            let Some(running) = removed else {
                continue;
            };
            debug!("Stopping bridge '{name}'");
            if let Err(e) = running.shut_down().await {
                error!("Failed to stop bridge '{name}': {e}");
            }
        }

        Ok(())
    }

    /// Reloads bridge configuration.
    ///
    /// The new configuration is checked before the running bridge of the same name is
    /// stopped, so a refused configuration leaves that bridge running.
    ///
    /// # Errors
    /// Returns an error if the configuration is invalid (see [`BridgeConfig::validate`]),
    /// in which case the running bridge is kept, if stopping the running bridge fails
    /// (see [`Self::remove_bridge`]), or if a bridge of the same name was added while the
    /// running one was being stopped, in which case the added bridge is kept and the
    /// reloaded configuration is not applied.
    pub async fn reload_bridge(&self, config: BridgeConfig) -> Result<()> {
        let bridge = self.build_bridge(config)?;
        let name = bridge.config().name.clone();

        let removed = self.bridges.write().remove(&name);
        if let Some(running) = removed {
            running.shut_down().await?;
            info!("Removed bridge '{name}'");
        }

        self.launch_bridge(bridge)
    }

    fn connections(&self) -> Vec<(String, Arc<BridgeConnection>)> {
        self.bridges
            .read()
            .iter()
            .map(|(name, running)| (name.clone(), running.connection.clone()))
            .collect()
    }
}

fn already_exists(name: &str) -> BridgeError {
    BridgeError::ConfigurationError(format!("Bridge '{name}' already exists"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::bridge::BridgeDirection;
    use crate::QoS;

    #[test]
    fn refused_bridge_does_not_set_loop_prevention() {
        let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
        let mut config = BridgeConfig::new("refused", "127.0.0.1:1").add_topic(
            "t/#",
            BridgeDirection::Both,
            QoS::AtLeastOnce,
        );
        config.clean_start = true;
        config.loop_prevention_ttl = crate::time::Duration::from_secs(7);
        assert!(manager.add_bridge(config).is_err());
        assert!(manager.loop_prevention.read().is_none());
    }

    #[tokio::test]
    async fn test_bridge_manager_lifecycle() {
        use crate::broker::config::{BrokerConfig, StorageBackend, StorageConfig};
        use crate::broker::server::MqttBroker;

        let router = Arc::new(MessageRouter::new());
        let manager = BridgeManager::new(router);

        let storage_config = StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: true,
            ..Default::default()
        };

        let config = BrokerConfig::default()
            .with_bind_address("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .with_storage(storage_config);

        let mut broker = MqttBroker::with_config(config)
            .await
            .expect("Failed to create broker");
        let broker_addr = broker.local_addr().expect("Failed to get broker address");

        let broker_handle = tokio::spawn(async move { broker.run().await });

        tokio::time::sleep(crate::time::Duration::from_millis(100)).await;

        let config = BridgeConfig::new("test-bridge", format!("{broker_addr}")).add_topic(
            "test/#",
            BridgeDirection::Both,
            QoS::AtMostOnce,
        );

        assert!(manager.add_bridge(config.clone()).is_ok());

        let bridges = manager.list_bridges();
        assert_eq!(bridges.len(), 1);
        assert!(bridges.contains(&"test-bridge".to_string()));

        assert!(manager.add_bridge(config).is_err());

        broker_handle.abort();

        assert!(manager.remove_bridge("test-bridge").await.is_ok());

        let bridges = manager.list_bridges();
        assert_eq!(bridges.len(), 0);
    }
}
