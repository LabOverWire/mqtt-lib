use mqtt5::broker::auth::{EnhancedAuthResult, EnhancedAuthStatus};
use mqtt5::broker::router::DeliveryLanes;
use mqtt5::broker::storage::{ClientSession, StorageBackend};
use mqtt5_protocol::error::{MqttError, Result};
use mqtt5_protocol::packet::auth::AuthPacket;
use mqtt5_protocol::packet::connack::ConnAckPacket;
use mqtt5_protocol::packet::connect::ConnectPacket;
use mqtt5_protocol::packet::Packet;
use mqtt5_protocol::protocol::v5::reason_codes::ReasonCode;
use mqtt5_protocol::{u64_to_u32_saturating, usize_to_u32_saturating};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tracing::{debug, error, info, warn};

use super::SharedWriter;
use crate::decoder::read_packet;
use crate::transport::WasmReader;

use super::{AuthState, PendingConnect, WasmClientHandler};

impl WasmClientHandler {
    pub(super) async fn wait_for_connect(
        &mut self,
        reader: &mut WasmReader,
        writer: &SharedWriter,
    ) -> Result<()> {
        let packet = read_packet(reader, self.protocol_version).await?;

        let Packet::Connect(connect) = packet else {
            error!("First packet must be CONNECT");
            return Err(MqttError::ProtocolError(
                "First packet must be CONNECT".to_string(),
            ));
        };
        self.handle_connect(*connect, writer).await?;
        while self.pending_connect.is_some() {
            match read_packet(reader, self.protocol_version).await? {
                Packet::Auth(auth) => self.handle_auth(auth, writer).await?,
                _ => {
                    return Err(MqttError::ProtocolError(
                        "Only AUTH may follow CONNECT before CONNACK".to_string(),
                    ))
                }
            }
        }
        Ok(())
    }

    pub(super) async fn handle_connect(
        &mut self,
        mut connect: ConnectPacket,
        writer: &SharedWriter,
    ) -> Result<()> {
        if connect.protocol_version != 4 && connect.protocol_version != 5 {
            let connack = if connect.protocol_version < 5 {
                ConnAckPacket::new_v311(false, ReasonCode::UnsupportedProtocolVersion)
            } else {
                ConnAckPacket::new(false, ReasonCode::UnsupportedProtocolVersion)
            };
            Self::write_packet(&Packet::ConnAck(connack), writer)?;
            return Err(MqttError::ProtocolError(
                "Unsupported protocol version".to_string(),
            ));
        }
        self.protocol_version = connect.protocol_version;

        let assigned_client_id = self.assign_client_id_if_empty(&mut connect, writer)?;

        self.check_load_balancer_redirect(&connect, writer)?;

        if !mqtt5_protocol::is_path_safe_client_id(&connect.client_id) {
            let connack = self.new_connack(false, ReasonCode::ClientIdentifierNotValid);
            Self::write_packet(&Packet::ConnAck(connack), writer)?;
            return Err(MqttError::InvalidClientId(connect.client_id));
        }

        let dummy_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

        if self.protocol_version == 5 {
            if let Some(auth_method) = connect.properties.get_authentication_method() {
                let auth_method = auth_method.clone();
                if self.auth_provider.supports_enhanced_auth() {
                    self.auth_method = Some(auth_method.clone());
                    self.auth_state = AuthState::InProgress;

                    let auth_data_owned = connect
                        .properties
                        .get_authentication_data()
                        .map(<[u8]>::to_vec);
                    let client_id_for_auth = connect.client_id.clone();
                    self.pending_connect = Some(PendingConnect {
                        connect,
                        assigned_client_id,
                    });

                    let result = self
                        .auth_provider
                        .authenticate_enhanced(
                            &auth_method,
                            auth_data_owned.as_deref(),
                            &client_id_for_auth,
                        )
                        .await?;

                    return self.process_enhanced_auth_result(result, writer).await;
                }
            }
        }

        let auth_result = self
            .auth_provider
            .authenticate(&connect, dummy_addr)
            .await?;

        if !auth_result.authenticated {
            let connack = self.new_connack(false, auth_result.reason_code);
            Self::write_packet(&Packet::ConnAck(connack), writer)?;
            return Err(MqttError::AuthenticationFailed);
        }

        self.validate_will_capabilities(&connect, writer)?;

        self.client_id = Some(connect.client_id.clone());
        self.user_id = auth_result.user_id;
        self.set_roles(Vec::new());
        self.keep_alive = mqtt5::time::Duration::from_secs(u64::from(connect.keep_alive));
        self.auth_state = AuthState::Completed;

        let session_present = self.handle_session(&connect, writer).await?;

        let mut connack = self.new_connack(session_present, ReasonCode::Success);

        if self.protocol_version == 5 {
            if let Some(ref assigned_id) = assigned_client_id {
                connack
                    .properties
                    .set_assigned_client_identifier(assigned_id.clone());
            }
            self.set_server_capability_properties(&mut connack);
        }

        Self::write_packet(&Packet::ConnAck(connack), writer)?;

        self.fire_client_connect(&connect.client_id, connect.clean_start);

        if session_present {
            self.restore_inflight_messages(writer).await?;
            self.advance_packet_id_past_inflight();
        }
        Ok(())
    }

    fn assign_client_id_if_empty(
        &self,
        connect: &mut ConnectPacket,
        writer: &SharedWriter,
    ) -> Result<Option<String>> {
        if !connect.client_id.is_empty() {
            return Ok(None);
        }
        if self.protocol_version == 4 && !connect.clean_start {
            warn!("Rejecting connection: empty client ID without CleanSession");
            let connack = self.new_connack(false, ReasonCode::ClientIdentifierNotValid);
            Self::write_packet(&Packet::ConnAck(connack), writer)?;
            return Err(MqttError::InvalidClientId(String::new()));
        }
        let mut random = [0u8; 16];
        if let Err(e) = getrandom::fill(&mut random) {
            warn!("Cannot assign a client ID: {e}");
            let connack = self.new_connack(false, ReasonCode::ServerUnavailable);
            Self::write_packet(&Packet::ConnAck(connack), writer)?;
            return Err(MqttError::Io(format!(
                "failed to generate a client ID: {e}"
            )));
        }
        let generated_id = format!("wasm-auto-{:032x}", u128::from_be_bytes(random));
        debug!("Generated client ID '{generated_id}' for empty client ID");
        connect.client_id.clone_from(&generated_id);
        Ok(Some(generated_id))
    }

    pub(super) fn new_connack(
        &self,
        session_present: bool,
        reason_code: ReasonCode,
    ) -> ConnAckPacket {
        if self.protocol_version == 4 {
            ConnAckPacket::new_v311(session_present, reason_code)
        } else {
            ConnAckPacket::new(session_present, reason_code)
        }
    }

    pub(super) fn maximum_session_expiry(&self) -> u32 {
        self.config.read().map_or(u32::MAX, |config| {
            u64_to_u32_saturating(config.session_expiry_interval.as_secs())
        })
    }

    fn adopt_client_limits(&mut self, connect: &ConnectPacket) {
        self.client_receive_maximum = connect
            .properties
            .get_receive_maximum()
            .unwrap_or(u16::MAX)
            .max(1);
        self.client_max_packet_size = connect.properties.get_maximum_packet_size();
    }

    pub(super) async fn handle_session(
        &mut self,
        connect: &ConnectPacket,
        writer: &SharedWriter,
    ) -> Result<bool> {
        let client_id = connect.client_id.clone();
        let requested = ClientSession::expiry_from_connect(connect);
        let granted = ClientSession::granted_expiry(requested, self.maximum_session_expiry());
        self.connect_session_expiry = requested;
        self.adopt_client_limits(connect);
        self.advertised_session_expiry = (requested != Some(granted)).then_some(granted);

        let slot = self.router.lock_session(&client_id).await;
        let resumable = self
            .storage
            .get_session(&client_id)
            .await?
            .filter(|session| !connect.clean_start && session.expiry_interval != Some(0));
        if let Some(session) = resumable.as_ref() {
            if session.user_id.as_deref() != self.user_id.as_deref() {
                drop(slot);
                warn!(
                    client_id = %client_id,
                    session_user = ?session.user_id,
                    current_user = ?self.user_id,
                    "Session user mismatch, rejecting connection"
                );
                let connack = self.new_connack(false, ReasonCode::NotAuthorized);
                Self::write_packet(&Packet::ConnAck(connack), writer)?;
                return Err(MqttError::AuthenticationFailed);
            }
        }
        let resume = resumable.is_some();
        let mut session = match resumable {
            Some(mut session) => {
                self.drop_unauthorized_subscriptions(&mut session).await;
                session.will_message.clone_from(&connect.will);
                session.will_delay_interval = connect
                    .will
                    .as_ref()
                    .and_then(|will| will.properties.will_delay_interval);
                session
            }
            None => ClientSession::new_with_will(
                client_id.clone(),
                granted != 0,
                Some(granted),
                connect.will.clone(),
            ),
        };
        session.expiry_interval = Some(granted);
        session.persistent = granted != 0;
        session.user_id.clone_from(&self.user_id);
        session.assign_subscription_instances();

        let generation = self.router.allocate_generation();
        session.mark_connected(generation);
        if let Err(e) = self.storage.store_session(session.clone()).await {
            drop(slot);
            warn!(client_id = %client_id, "Failed to store the claimed session: {e}");
            let connack = self.new_connack(false, ReasonCode::ServerUnavailable);
            Self::write_packet(&Packet::ConnAck(connack), writer)?;
            return Err(e);
        }

        let (disconnect_tx, disconnect_rx) = tokio::sync::oneshot::channel();
        let queue = self.router.queue_handle(&client_id);
        let registration = self
            .router
            .register_unbound_session(
                generation,
                client_id.clone(),
                DeliveryLanes {
                    qos1_tx: self.qos1_tx.clone(),
                    qos0_tx: self.qos0_tx.clone(),
                },
                queue.clone(),
                disconnect_tx,
                !resume,
            )
            .await;
        self.generation = generation;
        self.queue_epoch = registration.epoch;
        self.released_rx = registration.released;
        self.resumed = resume;
        self.disconnect_rx = Some(disconnect_rx);
        self.queue = Some(queue);

        if !resume {
            if let Err(e) = self.storage.remove_all_inflight_messages(&client_id).await {
                warn!(client_id = %client_id, "Failed to discard inflight messages on clean start: {e}");
            }
        }
        if let Err(e) = self
            .router
            .set_client_subscriptions(&slot, Some(&session))
            .await
        {
            warn!(client_id = %client_id, "Failed to install session subscriptions: {e}");
        }
        drop(slot);

        *self.session.borrow_mut() = Some(session);
        Ok(resume)
    }

    pub(super) async fn drop_unauthorized_subscriptions(
        &self,
        session: &mut ClientSession,
    ) -> Vec<String> {
        let mut unauthorized = Vec::new();
        for key in session.subscriptions.keys() {
            let authorized = self
                .auth_provider
                .authorize_subscribe(self.identity(&session.client_id), &key.topic_filter)
                .await;
            if !authorized {
                unauthorized.push(key.clone());
            }
        }
        for key in &unauthorized {
            session.subscriptions.remove(key);
        }
        unauthorized
            .into_iter()
            .map(|key| key.topic_filter)
            .collect()
    }

    pub(super) async fn process_enhanced_auth_result(
        &mut self,
        result: EnhancedAuthResult,
        writer: &SharedWriter,
    ) -> Result<()> {
        match result.status {
            EnhancedAuthStatus::Success => {
                self.auth_state = AuthState::Completed;
                self.user_id.clone_from(&result.user_id);
                self.set_roles(result.roles.clone().map(Vec::from_iter).unwrap_or_default());

                if let Some(pending) = self.pending_connect.take() {
                    self.validate_will_capabilities(&pending.connect, writer)?;
                    self.client_id = Some(pending.connect.client_id.clone());
                    self.keep_alive =
                        mqtt5::time::Duration::from_secs(u64::from(pending.connect.keep_alive));

                    let session_present = self.handle_session(&pending.connect, writer).await?;

                    let mut connack = self.new_connack(session_present, ReasonCode::Success);
                    if let Some(ref assigned_id) = pending.assigned_client_id {
                        connack
                            .properties
                            .set_assigned_client_identifier(assigned_id.clone());
                    }

                    connack
                        .properties
                        .set_authentication_method(result.auth_method);
                    if let Some(data) = result.auth_data {
                        connack.properties.set_authentication_data(data.into());
                    }

                    self.set_server_capability_properties(&mut connack);

                    Self::write_packet(&Packet::ConnAck(connack), writer)?;

                    self.fire_client_connect(
                        &pending.connect.client_id,
                        pending.connect.clean_start,
                    );

                    if session_present {
                        self.restore_inflight_messages(writer).await?;
                        self.advance_packet_id_past_inflight();
                    }
                }

                Ok(())
            }
            EnhancedAuthStatus::Continue => {
                let mut auth_packet = AuthPacket::new(ReasonCode::ContinueAuthentication);
                auth_packet
                    .properties
                    .set_authentication_method(result.auth_method);
                if let Some(data) = result.auth_data {
                    auth_packet.properties.set_authentication_data(data.into());
                }
                Self::write_packet(&Packet::Auth(auth_packet), writer)?;
                Ok(())
            }
            EnhancedAuthStatus::Failed => {
                self.auth_state = AuthState::NotStarted;
                self.pending_connect = None;

                let connack = self.new_connack(false, result.reason_code);
                Self::write_packet(&Packet::ConnAck(connack), writer)?;
                Err(MqttError::AuthenticationFailed)
            }
        }
    }

    fn check_load_balancer_redirect(
        &self,
        connect: &ConnectPacket,
        writer: &SharedWriter,
    ) -> Result<()> {
        if let Ok(config) = self.config.read() {
            if let Some(ref lb) = config.load_balancer {
                let client_id = &connect.client_id;
                if let Some(backend) = lb.select_backend(client_id) {
                    let backend = backend.to_string();
                    if self.protocol_version == 4 {
                        warn!(
                            client_id = %client_id,
                            backend = %backend,
                            "Refusing MQTT 3.1.1 client: a load balancer redirect needs MQTT 5, so it must connect to a backend directly"
                        );
                        let connack = self.new_connack(false, ReasonCode::ServerUnavailable);
                        Self::write_packet(&Packet::ConnAck(connack), writer)?;
                        return Err(MqttError::ServerUnavailable);
                    }
                    info!(
                        client_id = %client_id,
                        backend = %backend,
                        "Redirecting client to backend"
                    );
                    let connack = self
                        .new_connack(false, ReasonCode::UseAnotherServer)
                        .with_server_reference(backend);
                    Self::write_packet(&Packet::ConnAck(connack), writer)?;
                    return Err(MqttError::UseAnotherServer);
                }
            }
        }
        Ok(())
    }

    fn validate_will_capabilities(
        &self,
        connect: &ConnectPacket,
        writer: &SharedWriter,
    ) -> Result<()> {
        if let Some(ref will) = connect.will {
            if let Ok(config) = self.config.read() {
                if (will.qos as u8) > config.maximum_qos {
                    let connack = self.new_connack(false, ReasonCode::QoSNotSupported);
                    Self::write_packet(&Packet::ConnAck(connack), writer)?;
                    return Err(MqttError::ProtocolError(
                        "Will QoS exceeds server maximum".to_string(),
                    ));
                }
                if will.retain && !config.retain_available {
                    let connack = self.new_connack(false, ReasonCode::RetainNotSupported);
                    Self::write_packet(&Packet::ConnAck(connack), writer)?;
                    return Err(MqttError::ProtocolError("Retain not supported".to_string()));
                }
            }
        }
        Ok(())
    }

    fn set_server_capability_properties(&mut self, connack: &mut ConnAckPacket) {
        if let Some(granted) = self.advertised_session_expiry {
            connack.properties.set_session_expiry_interval(granted);
        }
        if let Ok(config) = self.config.read() {
            if config.maximum_qos < 2 {
                connack.properties.set_maximum_qos(config.maximum_qos);
            }
            connack
                .properties
                .set_retain_available(config.retain_available);
            connack
                .properties
                .set_maximum_packet_size(usize_to_u32_saturating(config.max_packet_size));
            connack
                .properties
                .set_topic_alias_maximum(config.topic_alias_maximum);
            self.topic_alias_maximum = config.topic_alias_maximum;
            connack
                .properties
                .set_wildcard_subscription_available(config.wildcard_subscription_available);
            connack
                .properties
                .set_subscription_identifier_available(config.subscription_identifier_available);
            connack
                .properties
                .set_shared_subscription_available(config.shared_subscription_available);
        }
    }
}
