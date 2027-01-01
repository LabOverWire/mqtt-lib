use crate::broker::auth::Identity;
use crate::broker::events::{
    ClientPublishEvent, ClientPublishRefusedEvent, MessageDeliveredEvent, PublishAction,
};
use crate::broker::storage::{
    InflightDirection, InflightMessage, InflightPhase, QueueHandle, StorageBackend,
};
use crate::error::{MqttError, Result};
use crate::packet::disconnect::DisconnectPacket;
use crate::packet::puback::PubAckPacket;
use crate::packet::pubcomp::PubCompPacket;
use crate::packet::publish::PublishPacket;
use crate::packet::pubrec::PubRecPacket;
use crate::packet::pubrel::PubRelPacket;
use crate::packet::Packet;
use crate::protocol::v5::properties::{PropertyId, PropertyValue};
use crate::protocol::v5::reason_codes::ReasonCode;
use crate::transport::packet_io::encode_packet_to_buffer;
use crate::QoS;
use crate::Transport;
use bytes::Bytes;
use std::sync::Arc;
use tracing::{debug, warn};

#[cfg(feature = "opentelemetry")]
use crate::telemetry::propagation;

use crate::broker::router::RoutableMessage;

use super::{write_until_stalled, ClientHandler, InflightPublish, WRITE_BATCH_BYTES};

pub(super) fn refuses_sys_topic(allow_client_sys_publish: bool, topic: &str) -> bool {
    !allow_client_sys_publish && (topic == "$SYS" || topic.starts_with("$SYS/"))
}

fn response_topic(publish: &PublishPacket) -> Option<Arc<str>> {
    match publish.properties.get(PropertyId::ResponseTopic) {
        Some(PropertyValue::Utf8String(topic)) => Some(Arc::from(topic.as_str())),
        _ => None,
    }
}

fn correlation_data(publish: &PublishPacket) -> Option<Bytes> {
    match publish.properties.get(PropertyId::CorrelationData) {
        Some(PropertyValue::BinaryData(data)) => Some(data.clone()),
        _ => None,
    }
}

fn user_properties(publish: &PublishPacket) -> Vec<(String, String)> {
    publish
        .properties
        .get_all(PropertyId::UserProperty)
        .unwrap_or_default()
        .iter()
        .filter_map(|value| match value {
            PropertyValue::Utf8StringPair(key, value) => Some((key.clone(), value.clone())),
            _ => None,
        })
        .collect()
}

pub(super) fn publish_refused_event(
    publish: &PublishPacket,
    client_id: &str,
    user_id: Option<&str>,
    roles: &Arc<[String]>,
    is_will: bool,
) -> ClientPublishRefusedEvent {
    ClientPublishRefusedEvent {
        client_id: Arc::from(client_id),
        user_id: user_id.map(Arc::from),
        roles: Arc::clone(roles),
        topic: Arc::from(publish.topic_name.as_str()),
        payload: publish.payload.clone(),
        qos: publish.qos,
        reason_code: ReasonCode::NotAuthorized,
        response_topic: response_topic(publish),
        correlation_data: correlation_data(publish),
        user_properties: user_properties(publish),
        is_will,
    }
}

fn acknowledged_packet_id(publish: &PublishPacket) -> Result<u16> {
    publish.packet_id.ok_or_else(|| {
        MqttError::ProtocolError("PUBLISH with QoS above 0 has no packet identifier".to_string())
    })
}

impl ClientHandler {
    #[cfg(feature = "opentelemetry")]
    pub(super) async fn route_with_trace_context(
        &self,
        publish: &PublishPacket,
        client_id: &str,
    ) -> Result<()> {
        let user_props = propagation::extract_user_properties(&publish.properties);
        if let Some(span_context) = propagation::extract_trace_context(&user_props) {
            use opentelemetry::trace::TraceContextExt;
            use tracing::Instrument;
            use tracing_opentelemetry::OpenTelemetrySpanExt;

            let parent_cx =
                opentelemetry::Context::current().with_remote_span_context(span_context);
            let span = tracing::info_span!("broker_publish");
            let _ = span.set_parent(parent_cx);

            self.route_publish(publish, Some(client_id))
                .instrument(span)
                .await;
        } else {
            self.route_publish(publish, Some(client_id)).await;
        }
        Ok(())
    }

    pub(super) async fn handle_publish(&mut self, mut publish: PublishPacket) -> Result<()> {
        let Some(client_id) = self.client_id.clone() else {
            return Err(MqttError::ProtocolError(
                "PUBLISH received before CONNECT".to_string(),
            ));
        };

        let resent = self.awaiting_pubrel(&publish);
        if resent.is_none() {
            self.check_receive_maximum(&client_id, &publish).await?;
        }
        self.resolve_topic_alias(&mut publish)?;
        Self::validate_publish_properties(&publish)?;
        if let Some(packet_id) = resent {
            debug!(
                packet_id,
                "QoS 2 PUBLISH resent before its PUBREL, acknowledged again [MQTT-4.3.3-10]"
            );
            let mut pubrec = PubRecPacket::new(packet_id);
            pubrec.reason_code = ReasonCode::Success;
            return self.write_to_client(Packet::PubRec(pubrec)).await;
        }

        let payload_size = publish.payload.len();
        self.stats.publish_received(payload_size);
        publish.properties.inject_sender(self.user_id.as_deref());
        publish.properties.inject_client_id(Some(&client_id));

        let authorized =
            !refuses_sys_topic(self.config.allow_client_sys_publish, &publish.topic_name)
                && self
                    .auth_provider
                    .authorize_publish(
                        Identity::new(&client_id, self.user_id.as_deref()).with_roles(&self.roles),
                        &publish.topic_name,
                    )
                    .await;

        if !authorized {
            warn!(
                "Client {client_id} (user: {:?}) not authorized to publish to topic: {}",
                self.user_id, publish.topic_name
            );
            if let Some(ref handler) = self.config.event_handler {
                handler
                    .on_publish_refused(publish_refused_event(
                        &publish,
                        &client_id,
                        self.user_id.as_deref(),
                        &self.roles,
                        false,
                    ))
                    .await;
            }
            return self
                .refuse_publish(
                    &publish,
                    ReasonCode::NotAuthorized,
                    "Not authorized to publish",
                )
                .await;
        }

        if (publish.qos as u8) > self.config.maximum_qos {
            debug!(
                "Client {client_id} sent QoS {} but max is {}",
                publish.qos as u8, self.config.maximum_qos
            );
            let reason = format!(
                "QoS {} not supported (maximum: {})",
                publish.qos as u8, self.config.maximum_qos
            );
            return self
                .refuse_publish(&publish, ReasonCode::QoSNotSupported, &reason)
                .await;
        }

        if publish.retain && !publish.payload.is_empty() {
            if let Some(err) = self.check_retained_limits(&publish, &client_id).await? {
                return err;
            }
        }

        if !self
            .resource_monitor
            .can_send_message(&client_id, payload_size)
            .await
        {
            warn!("Message from {client_id} dropped due to rate limit");
            return self
                .refuse_publish(&publish, ReasonCode::QuotaExceeded, "Rate limit exceeded")
                .await;
        }

        match self.fire_publish_event(&publish, &client_id).await {
            PublishAction::Continue => {
                self.route_publish_by_qos(publish.qos, publish, &client_id)
                    .await
            }
            PublishAction::Handled => self.complete_qos_handshake(publish).await,
            PublishAction::Transform(mut modified) => {
                modified.packet_id = publish.packet_id;
                self.route_publish_by_qos(publish.qos, modified, &client_id)
                    .await
            }
        }
    }

    fn awaiting_pubrel(&self, publish: &PublishPacket) -> Option<u16> {
        publish.packet_id.filter(|id| {
            publish.dup
                && publish.qos == QoS::ExactlyOnce
                && self.inflight_publishes.contains_key(id)
        })
    }

    async fn check_receive_maximum(
        &mut self,
        client_id: &str,
        publish: &PublishPacket,
    ) -> Result<()> {
        if publish.qos != QoS::AtMostOnce
            && self.inflight_publishes.len() >= usize::from(self.server_receive_maximum)
        {
            warn!(
                client_id = %client_id,
                inflight = self.inflight_publishes.len(),
                server_receive_maximum = self.server_receive_maximum,
                "Receive maximum exceeded"
            );
            if self.protocol_version == 5 {
                let disconnect = DisconnectPacket::new(ReasonCode::ReceiveMaximumExceeded);
                self.write_to_client(Packet::Disconnect(disconnect)).await?;
            }
            return Err(MqttError::ProtocolError(
                "Client exceeded server receive maximum".to_string(),
            ));
        }
        Ok(())
    }

    fn resolve_topic_alias(&mut self, publish: &mut PublishPacket) -> Result<()> {
        if let Some(alias) = publish.properties.get_topic_alias() {
            if alias == 0 || alias > self.config.topic_alias_maximum {
                return Err(MqttError::ProtocolError(format!(
                    "Invalid topic alias: {alias} (maximum: {})",
                    self.config.topic_alias_maximum
                )));
            }

            if publish.topic_name.is_empty() {
                if let Some(topic) = self.topic_aliases.get(&alias) {
                    publish.topic_name.clone_from(topic);
                } else {
                    return Err(MqttError::ProtocolError(format!(
                        "Topic alias {alias} not found"
                    )));
                }
            } else {
                self.topic_aliases.insert(alias, publish.topic_name.clone());
            }
            publish.properties.remove_topic_alias();
        } else if publish.topic_name.is_empty() {
            return Err(MqttError::ProtocolError(
                "Empty topic name without topic alias".to_string(),
            ));
        }
        Ok(())
    }

    fn validate_publish_properties(publish: &PublishPacket) -> Result<()> {
        if publish.properties.get_subscription_identifier().is_some() {
            return Err(MqttError::ProtocolError(
                "PUBLISH from client must not contain Subscription Identifier [MQTT-3.3.4-6]"
                    .to_string(),
            ));
        }

        crate::validate_topic_name(&publish.topic_name)?;

        if let Some(PropertyValue::Utf8String(response_topic)) =
            publish.properties.get(PropertyId::ResponseTopic)
        {
            crate::validate_topic_name(response_topic)?;
        }
        Ok(())
    }

    async fn route_publish_by_qos(
        &mut self,
        received_qos: QoS,
        publish: PublishPacket,
        client_id: &str,
    ) -> Result<()> {
        match received_qos {
            QoS::AtMostOnce => {
                #[cfg(feature = "opentelemetry")]
                self.route_with_trace_context(&publish, client_id).await?;
                #[cfg(not(feature = "opentelemetry"))]
                self.route_publish(&publish, Some(client_id)).await;
            }
            QoS::AtLeastOnce => {
                #[cfg(feature = "opentelemetry")]
                self.route_with_trace_context(&publish, client_id).await?;
                #[cfg(not(feature = "opentelemetry"))]
                self.route_publish(&publish, Some(client_id)).await;

                let mut puback = PubAckPacket::new(acknowledged_packet_id(&publish)?);
                puback.reason_code = ReasonCode::Success;
                self.write_to_client(Packet::PubAck(puback)).await?;
            }
            QoS::ExactlyOnce => {
                let packet_id = acknowledged_packet_id(&publish)?;
                if let Some(ref storage) = self.storage {
                    let inflight = InflightMessage::from_publish(
                        &publish,
                        client_id.to_string(),
                        InflightDirection::Inbound,
                        InflightPhase::AwaitingPubrel,
                    );
                    if let Err(e) = storage.store_inflight_message(inflight).await {
                        debug!("failed to persist inbound inflight {packet_id}: {e}");
                    }
                }
                self.inflight_publishes
                    .insert(packet_id, InflightPublish::Pending(publish));
                let mut pubrec = PubRecPacket::new(packet_id);
                pubrec.reason_code = ReasonCode::Success;
                self.write_to_client(Packet::PubRec(pubrec)).await?;
            }
        }
        Ok(())
    }

    async fn complete_qos_handshake(&mut self, publish: PublishPacket) -> Result<()> {
        match publish.qos {
            QoS::AtMostOnce => {}
            QoS::AtLeastOnce => {
                let mut puback = PubAckPacket::new(acknowledged_packet_id(&publish)?);
                puback.reason_code = ReasonCode::Success;
                self.write_to_client(Packet::PubAck(puback)).await?;
            }
            QoS::ExactlyOnce => {
                let packet_id = acknowledged_packet_id(&publish)?;
                self.inflight_publishes
                    .insert(packet_id, InflightPublish::Handled);
                let mut pubrec = PubRecPacket::new(packet_id);
                pubrec.reason_code = ReasonCode::Success;
                self.write_to_client(Packet::PubRec(pubrec)).await?;
            }
        }
        Ok(())
    }

    async fn refuse_publish(
        &mut self,
        publish: &PublishPacket,
        reason_code: ReasonCode,
        reason: &str,
    ) -> Result<()> {
        let Some(packet_id) = publish.packet_id else {
            return Ok(());
        };
        if self.protocol_version != 5 {
            warn!(
                packet_id,
                ?reason_code,
                reason,
                "Closing MQTT 3.1.1 connection: it has no way to refuse a PUBLISH [MQTT-3.3.5-2]"
            );
            return Err(MqttError::PublishFailed(reason_code));
        }
        let reason = self.request_problem_information.then(|| reason.to_string());
        let packet = match publish.qos {
            QoS::AtMostOnce => return Ok(()),
            QoS::AtLeastOnce => {
                let mut puback = PubAckPacket::new(packet_id);
                puback.reason_code = reason_code;
                if let Some(reason) = reason {
                    puback.properties.set_reason_string(reason);
                }
                Packet::PubAck(puback)
            }
            QoS::ExactlyOnce => {
                let mut pubrec = PubRecPacket::new(packet_id);
                pubrec.reason_code = reason_code;
                if let Some(reason) = reason {
                    pubrec.properties.set_reason_string(reason);
                }
                Packet::PubRec(pubrec)
            }
        };
        debug!(packet_id, ?reason_code, "Refusing PUBLISH");
        self.write_to_client(packet).await
    }

    async fn check_retained_limits(
        &mut self,
        publish: &PublishPacket,
        client_id: &str,
    ) -> Result<Option<Result<()>>> {
        let max_size = self.router.max_retained_message_size();
        if max_size > 0 && publish.payload.len() > max_size {
            let len = publish.payload.len();
            debug!("Client {client_id} retained message too large ({len} > {max_size})");
            return Ok(Some(
                self.refuse_publish(
                    publish,
                    ReasonCode::QuotaExceeded,
                    "Retained message too large",
                )
                .await,
            ));
        }

        if self.router.retained_store_full(&publish.topic_name).await {
            let max = self.router.max_retained_messages();
            debug!("Client {client_id} retained message limit of {max} reached");
            return Ok(Some(
                self.refuse_publish(
                    publish,
                    ReasonCode::QuotaExceeded,
                    "Retained message limit exceeded",
                )
                .await,
            ));
        }
        Ok(None)
    }

    async fn fire_publish_event(&self, publish: &PublishPacket, client_id: &str) -> PublishAction {
        if let Some(ref handler) = self.config.event_handler {
            let event = ClientPublishEvent {
                client_id: client_id.to_string().into(),
                user_id: self.user_id.as_deref().map(Arc::from),
                roles: Arc::clone(&self.roles),
                topic: publish.topic_name.clone().into(),
                payload: publish.payload.clone(),
                qos: publish.qos,
                retain: publish.retain,
                packet_id: publish.packet_id,
                response_topic: response_topic(publish),
                correlation_data: correlation_data(publish),
            };
            handler.on_client_publish(event).await
        } else {
            PublishAction::Continue
        }
    }

    pub(super) async fn handle_puback(&mut self, puback: &PubAckPacket) {
        if self.outbound_inflight.remove(&puback.packet_id).is_some() {
            if let (Some(storage), Some(client_id)) = (&self.storage, self.client_id.as_deref()) {
                if let Err(e) = storage
                    .remove_inflight_message(
                        client_id,
                        puback.packet_id,
                        InflightDirection::Outbound,
                    )
                    .await
                {
                    debug!(
                        "failed to remove outbound inflight {}: {e}",
                        puback.packet_id
                    );
                }
            }
            tracing::trace!(
                packet_id = puback.packet_id,
                inflight = self.outbound_inflight.len(),
                "Released outbound flow control quota on PUBACK"
            );

            if let Some(ref handler) = self.config.event_handler {
                if let Some(ref client_id) = self.client_id {
                    let event = MessageDeliveredEvent {
                        client_id: Arc::from(client_id.as_str()),
                        packet_id: puback.packet_id,
                        qos: QoS::AtLeastOnce,
                    };
                    handler.on_message_delivered(event).await;
                }
            }

            self.inflight_order.retain(|id| *id != puback.packet_id);
            self.notify_queue();
        }
    }

    /// Handles a PUBREC from a subscriber for an outbound `QoS` 2 message.
    ///
    /// Per `[MQTT-4.3.3-4]` a PUBREL is sent only for a Reason Code below `0x80`. A PUBREC
    /// with a Reason Code of `0x80` or greater terminates the exchange: the in-flight entry
    /// is dropped, the outbound quota freed, queued messages drained, and no PUBREL is sent.
    pub(super) async fn handle_pubrec(&mut self, pubrec: PubRecPacket) -> Result<()> {
        if pubrec.reason_code.is_error() {
            if self.outbound_inflight.remove(&pubrec.packet_id).is_some() {
                if let (Some(storage), Some(client_id)) = (&self.storage, self.client_id.as_deref())
                {
                    if let Err(e) = storage
                        .remove_inflight_message(
                            client_id,
                            pubrec.packet_id,
                            InflightDirection::Outbound,
                        )
                        .await
                    {
                        debug!(
                            "failed to remove rejected outbound inflight {}: {e}",
                            pubrec.packet_id
                        );
                    }
                }
                self.inflight_order.retain(|id| *id != pubrec.packet_id);
                self.awaiting_pubcomp.remove(&pubrec.packet_id);
                self.notify_queue();
            }
            return Ok(());
        }

        if let Some(routable) = self.outbound_inflight.get(&pubrec.packet_id) {
            self.awaiting_pubcomp.insert(pubrec.packet_id);
            if let (Some(storage), Some(client_id)) = (&self.storage, self.client_id.as_ref()) {
                let inflight = InflightMessage::from_publish(
                    &routable.publish,
                    client_id.clone(),
                    InflightDirection::Outbound,
                    InflightPhase::AwaitingPubcomp,
                )
                .with_received_at_ms(routable.received_at_ms);
                if let Err(e) = storage.store_inflight_message(inflight).await {
                    debug!(
                        "failed to update inflight phase for {}: {e}",
                        pubrec.packet_id
                    );
                }
            }
        }
        let mut pub_rel = PubRelPacket::new(pubrec.packet_id);
        pub_rel.reason_code = ReasonCode::Success;
        self.write_to_client(Packet::PubRel(pub_rel)).await
    }

    pub(super) async fn handle_pubrel(&mut self, pubrel: PubRelPacket) -> Result<()> {
        let Some(client_id) = self.client_id.clone() else {
            return Err(MqttError::ProtocolError(
                "PUBREL received before CONNECT".to_string(),
            ));
        };
        let reason_code = if let Some(entry) = self.inflight_publishes.remove(&pubrel.packet_id) {
            if let Some(ref storage) = self.storage {
                if let Err(e) = storage
                    .remove_inflight_message(
                        &client_id,
                        pubrel.packet_id,
                        InflightDirection::Inbound,
                    )
                    .await
                {
                    debug!(
                        "failed to remove inbound inflight {}: {e}",
                        pubrel.packet_id
                    );
                }
            }

            if let InflightPublish::Pending(publish) = entry {
                #[cfg(feature = "opentelemetry")]
                self.route_with_trace_context(&publish, &client_id).await?;
                #[cfg(not(feature = "opentelemetry"))]
                self.route_publish(&publish, Some(&client_id)).await;
            }

            ReasonCode::Success
        } else if self.protocol_version == 5 {
            ReasonCode::PacketIdentifierNotFound
        } else {
            ReasonCode::Success
        };

        let pubcomp = PubCompPacket::new_with_reason(pubrel.packet_id, reason_code);
        self.write_to_client(Packet::PubComp(pubcomp)).await
    }

    pub(super) async fn handle_pubcomp(&mut self, pubcomp: &PubCompPacket) {
        if self.outbound_inflight.remove(&pubcomp.packet_id).is_some() {
            if let (Some(storage), Some(client_id)) = (&self.storage, self.client_id.as_deref()) {
                if let Err(e) = storage
                    .remove_inflight_message(
                        client_id,
                        pubcomp.packet_id,
                        InflightDirection::Outbound,
                    )
                    .await
                {
                    debug!(
                        "failed to remove outbound inflight {}: {e}",
                        pubcomp.packet_id
                    );
                }
            }
            tracing::trace!(
                packet_id = pubcomp.packet_id,
                inflight = self.outbound_inflight.len(),
                "Released outbound flow control quota on PUBCOMP"
            );

            if let Some(ref handler) = self.config.event_handler {
                if let Some(ref client_id) = self.client_id {
                    let event = MessageDeliveredEvent {
                        client_id: Arc::from(client_id.as_str()),
                        packet_id: pubcomp.packet_id,
                        qos: QoS::ExactlyOnce,
                    };
                    handler.on_message_delivered(event).await;
                }
            }

            self.inflight_order.retain(|id| *id != pubcomp.packet_id);
            self.awaiting_pubcomp.remove(&pubcomp.packet_id);
            self.notify_queue();
        }
    }

    /// Whether `routable` was routed for a subscription the session no longer holds, wherever it
    /// waited. A delivery already started, sent again with DUP and its packet identifier, is
    /// completed.
    fn withheld(&self, routable: &RoutableMessage) -> bool {
        !routable.started()
            && self.session.as_ref().is_some_and(|session| {
                !session.delivers(routable.subscription_instance, &routable.publish.topic_name)
            })
    }

    pub(super) async fn send_routable(&mut self, routable: RoutableMessage) -> Result<()> {
        if self.withheld(&routable) {
            debug!(
                topic = %routable.publish.topic_name,
                instance = ?routable.subscription_instance,
                "Withholding PUBLISH routed for a subscription the session no longer holds"
            );
            return Ok(());
        }
        if routable.expired() && !routable.started() {
            debug!(
                topic = %routable.publish.topic_name,
                "Dropping PUBLISH whose Message Expiry Interval passed before its delivery started"
            );
            return Ok(());
        }
        self.pending_target_flow = routable.target_flow;
        let result = self.send_publish(routable).await;
        self.pending_target_flow = None;
        result
    }

    /// Whether the client's authorization covers `publish`. A delivery already started, sent
    /// again with DUP and its packet identifier, is completed.
    async fn delivery_authorized(&self, publish: &PublishPacket) -> bool {
        if !self.auth_provider.checks_delivery() || (publish.dup && publish.packet_id.is_some()) {
            return true;
        }
        self.auth_provider
            .authorize_delivery(
                Identity::new(
                    self.client_id.as_deref().unwrap_or_default(),
                    self.user_id.as_deref(),
                )
                .with_roles(&self.roles),
                &publish.topic_name,
            )
            .await
    }

    pub(super) async fn send_publish(&mut self, routable: RoutableMessage) -> Result<()> {
        let RoutableMessage {
            mut publish,
            target_flow,
            subscription_instance,
            received_at_ms,
        } = routable.restamped();
        if !self.delivery_authorized(&publish).await {
            debug!(
                topic = %publish.topic_name,
                "Withholding PUBLISH on a topic the client is not authorized to receive"
            );
            return Ok(());
        }
        publish.protocol_version = self.protocol_version;
        if publish.qos != QoS::AtMostOnce {
            debug_assert!(
                self.outbound_inflight.len() < usize::from(self.window),
                "QoS>0 send outside the outbound window"
            );
            let reusable = publish.packet_id.is_some_and(|id| {
                id != 0
                    && !self.outbound_inflight.contains_key(&id)
                    && !self.inflight_publishes.contains_key(&id)
            });
            if !reusable {
                publish.packet_id = Some(self.next_packet_id());
            }
        }

        let payload_size = publish.payload.len();
        tracing::debug!(
            topic = %publish.topic_name,
            qos = ?publish.qos,
            retain = publish.retain,
            payload_len = payload_size,
            packet_id = ?publish.packet_id,
            "Sending PUBLISH to client"
        );
        let qos = publish.qos;
        #[cfg(all(not(target_arch = "wasm32"), feature = "transport-quic"))]
        let quic_route = self
            .quic_connection
            .clone()
            .map(|conn| (conn, publish.topic_name.clone()));
        self.write_buffer.clear();
        let packet = Packet::Publish(publish);
        encode_packet_to_buffer(&packet, &mut self.write_buffer)?;
        if let Some(max) = self.client_max_packet_size {
            if self.write_buffer.len() > max as usize {
                debug!(
                    packet_size = self.write_buffer.len(),
                    max_packet_size = max,
                    "Discarding PUBLISH exceeding client Maximum Packet Size"
                );
                return Ok(());
            }
        }
        if let Packet::Publish(publish) = packet {
            if let (Some(packet_id), true) = (publish.packet_id, qos != QoS::AtMostOnce) {
                if let (Some(storage), Some(client_id)) = (&self.storage, self.client_id.as_ref()) {
                    let inflight = InflightMessage::from_publish(
                        &publish,
                        client_id.clone(),
                        InflightDirection::Outbound,
                        InflightPhase::AwaitingPubrec,
                    )
                    .with_received_at_ms(received_at_ms);
                    if let Err(e) = storage.store_inflight_message(inflight).await {
                        debug!("failed to persist outbound inflight {packet_id}: {e}");
                    }
                }
                self.inflight_order.retain(|id| *id != packet_id);
                self.inflight_order.push_back(packet_id);
                self.outbound_inflight.insert(
                    packet_id,
                    RoutableMessage {
                        publish,
                        target_flow,
                        subscription_instance,
                        received_at_ms,
                    },
                );
            }
        }
        #[cfg(all(not(target_arch = "wasm32"), feature = "transport-quic"))]
        if let Some((conn, topic_name)) = quic_route {
            return self
                .write_quic_publish(conn, &topic_name, qos, payload_size)
                .await;
        }
        self.batch_publish(payload_size).await
    }

    async fn batch_publish(&mut self, payload_size: usize) -> Result<()> {
        if !self.write_batch.has_room_for(self.write_buffer.len()) {
            self.flush_write_batch().await?;
        }
        if self.write_buffer.len() > WRITE_BATCH_BYTES {
            let encoded = std::mem::take(&mut self.write_buffer);
            let written = self.write_publish_bytes(&encoded).await;
            self.write_buffer = encoded;
            written?;
            self.stats.publish_sent(payload_size);
            return Ok(());
        }
        self.write_batch.push(&self.write_buffer, payload_size);
        Ok(())
    }

    pub(super) async fn flush_write_batch(&mut self) -> Result<()> {
        if self.write_batch.bytes.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.write_batch.bytes);
        let written = self.write_publish_bytes(&batch).await;
        self.write_batch.bytes = batch;
        let (publishes, payload_bytes) = self.write_batch.take_counts();
        written?;
        self.stats.publishes_sent(publishes, payload_bytes);
        Ok(())
    }

    async fn write_publish_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let write_timeout = self.write_timeout();
        let (written, shutdown_deadline) = write_until_stalled(
            self.transport.write(bytes),
            write_timeout,
            self.shutdown_deadline,
            self.shutdown_rx.as_mut(),
            self.disconnect_rx.as_mut(),
        )
        .await;
        self.shutdown_deadline = shutdown_deadline;
        self.written(written, "PUBLISH", write_timeout)
    }

    /// Wakes this handler's drain; every trigger goes through the queue's Notify.
    pub(super) fn notify_queue(&self) {
        if let Some(queue) = &self.queue {
            queue.notify();
        }
    }

    /// One drain batch: at most `min(free window, drain_batch)` messages from the front of
    /// the session queue, only when the QoS>0 lane is empty (it is older than the queue).
    /// Re-arms itself through the Notify when anything is left, so the socket is serviced in
    /// between batches.
    pub(super) async fn drain_backlog(&mut self) -> Result<()> {
        let Some(queue) = self.queue.clone() else {
            return Ok(());
        };
        if queue.count() == 0 || !self.qos1_rx.is_empty() {
            return Ok(());
        }
        let free = usize::from(self.window).saturating_sub(self.outbound_inflight.len());
        if free == 0 {
            return Ok(());
        }
        let batch = queue.take(free.min(self.config.drain_batch.max(1))).await;
        let started = tokio::time::Instant::now();
        let budget = self.batch_time_budget();
        let mut pending = batch.into_iter();
        while let Some(message) = pending.next() {
            if self.being_displaced() {
                self.held.push(message);
                self.held.extend(pending);
                return self.flush_write_batch().await;
            }
            let routable = RoutableMessage::from_queued(&message);
            if let Err(e) = self.send_routable(routable).await {
                self.held.extend(pending);
                return Err(e);
            }
            if started.elapsed() > budget {
                queue.requeue_front_in_epoch(pending.collect(), self.queue_epoch);
                break;
            }
        }
        self.flush_write_batch().await?;
        queue.finish_drain();
        if queue.count() > 0 {
            queue.notify();
        }
        Ok(())
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "transport-quic"))]
    fn build_server_stream_manager(
        &self,
        conn: Arc<quinn::Connection>,
    ) -> crate::broker::server_stream_manager::ServerStreamManager {
        let manager = crate::broker::server_stream_manager::ServerStreamManager::new(
            conn,
            self.protocol_version,
            self.config.max_packet_size,
        )
        .with_strategy(self.server_delivery_strategy);
        let manager = match self.read_share.as_ref() {
            Some(share) => manager.with_read_budget(share.budget().clone()),
            None => manager,
        };
        match self.quic_packet_tx.clone() {
            Some(tx) => manager.with_packet_tx(tx),
            None => manager,
        }
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "transport-quic"))]
    async fn write_quic_publish(
        &mut self,
        conn: Arc<quinn::Connection>,
        topic: &str,
        qos: QoS,
        payload_size: usize,
    ) -> Result<()> {
        let write_timeout = self.write_timeout();
        let shutdown_deadline = self.shutdown_deadline;
        let mut shutdown_rx = self.shutdown_rx.take();
        let mut disconnect_rx = self.disconnect_rx.take();
        let (written, shutdown_deadline) = write_until_stalled(
            self.write_quic_publish_bytes(conn, topic, qos),
            write_timeout,
            shutdown_deadline,
            shutdown_rx.as_mut(),
            disconnect_rx.as_mut(),
        )
        .await;
        self.shutdown_rx = shutdown_rx;
        self.disconnect_rx = disconnect_rx;
        self.shutdown_deadline = shutdown_deadline;
        self.written(written, "PUBLISH", write_timeout)?;
        self.stats.publish_sent(payload_size);
        Ok(())
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "transport-quic"))]
    async fn write_quic_publish_bytes(
        &mut self,
        conn: Arc<quinn::Connection>,
        topic: &str,
        qos: QoS,
    ) -> Result<()> {
        use crate::broker::config::ServerDeliveryStrategy;
        use crate::broker::server_stream_manager::Delivery;

        if self.pending_target_flow.is_none()
            && self.server_delivery_strategy == ServerDeliveryStrategy::ControlOnly
        {
            return self.transport.write(&self.write_buffer).await;
        }
        let manager = match self.server_stream_manager.take() {
            Some(manager) => manager,
            None => self.build_server_stream_manager(conn),
        };
        let manager = self.server_stream_manager.insert(manager);
        let delivery = match self.pending_target_flow {
            Some(flow_id) => {
                manager
                    .write_publish_to_flow(flow_id, &self.write_buffer)
                    .await?
            }
            None => {
                manager
                    .write_publish(topic, &self.write_buffer, qos)
                    .await?
            }
        };
        match delivery {
            Delivery::Sent => Ok(()),
            Delivery::UseControlStream => self.transport.write(&self.write_buffer).await,
        }
    }

    /// Reloads the session's persisted inflight state after a restart: unacknowledged
    /// publishes go back to the front of the queue and are re-sent as duplicates through the
    /// normal window, outbound exactly-once messages awaiting completion get their release
    /// packet again, and inbound exactly-once state is restored so a repeated publish is not
    /// delivered twice.
    pub(super) async fn load_persisted_inflight(&mut self, queue: &QueueHandle) -> Result<()> {
        let (Some(storage), Some(client_id)) = (self.storage.clone(), self.client_id.clone())
        else {
            return Ok(());
        };
        let mut inflights = match storage.get_inflight_messages(&client_id).await {
            Ok(msgs) => msgs,
            Err(e) => {
                warn!("failed to load inflight messages for {client_id}: {e}");
                return Ok(());
            }
        };
        inflights.sort_by_key(|msg| (msg.stored_at_secs, msg.packet_id));

        let mut requeue = Vec::new();
        for msg in inflights {
            match msg.direction {
                InflightDirection::Outbound => match msg.phase {
                    InflightPhase::AwaitingPubrec => {
                        requeue.push(msg.to_resend());
                    }
                    InflightPhase::AwaitingPubcomp => {
                        self.inflight_order.push_back(msg.packet_id);
                        self.outbound_inflight
                            .insert(msg.packet_id, RoutableMessage::from_inflight(&msg));
                        self.awaiting_pubcomp.insert(msg.packet_id);
                        let mut pubrel = PubRelPacket::new(msg.packet_id);
                        pubrel.reason_code = ReasonCode::Success;
                        self.write_to_client(Packet::PubRel(pubrel)).await?;
                    }
                    InflightPhase::AwaitingPubrel => {}
                },
                InflightDirection::Inbound => {
                    let publish = msg.to_publish_packet();
                    self.inflight_publishes
                        .insert(msg.packet_id, InflightPublish::Pending(publish));
                }
            }
        }
        if !requeue.is_empty() {
            let packet_ids: Vec<u16> = requeue.iter().filter_map(|m| m.packet_id).collect();
            debug!(
                client_id = %client_id,
                count = requeue.len(),
                "Re-queued persisted inflight messages for redelivery"
            );
            queue.requeue_front_in_epoch(requeue, self.queue_epoch);
            for packet_id in packet_ids {
                if let Err(e) = storage
                    .remove_inflight_message(&client_id, packet_id, InflightDirection::Outbound)
                    .await
                {
                    debug!("failed to remove reloaded inflight {packet_id}: {e}");
                }
            }
        }
        self.advance_packet_id_past_inflight();
        Ok(())
    }
}

#[cfg(all(test, feature = "transport-websocket"))]
mod write_batch_tests {
    use super::super::{ClientHandler, Lane, LoopExit, WRITE_BATCH_BYTES};
    use crate::broker::auth::AllowAllAuthProvider;
    use crate::broker::config::BrokerConfig;
    use crate::broker::resource_monitor::{ResourceLimits, ResourceMonitor};
    use crate::broker::router::{DeliveryLanes, MessageRouter, RoutableMessage};
    use crate::broker::storage::{unix_millis_now, QueueLimits, QueueRegistry, QueuedMessage};
    use crate::broker::sys_topics::BrokerStats;
    use crate::broker::transport::BrokerTransport;
    use crate::broker::websocket_server::WebSocketStreamWrapper;
    use crate::error::MqttError;
    use crate::packet::publish::PublishPacket;
    use crate::packet::Packet;
    use crate::time::Duration;
    use crate::transport::packet_io::decode_buffered_packet;
    use crate::QoS;
    use bytes::BytesMut;
    use futures_util::StreamExt;
    use std::collections::HashSet;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
    use tokio::sync::{broadcast, oneshot};
    use tokio::time::Instant;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::WebSocketStream;

    const FRAME_WAIT: Duration = Duration::from_secs(2);

    struct Received {
        frames: usize,
        largest_frame: usize,
        publishes: Vec<PublishPacket>,
    }

    async fn handler_with_peer() -> (
        ClientHandler,
        WebSocketStream<DuplexStream>,
        Arc<BrokerStats>,
        broadcast::Sender<()>,
    ) {
        let (server_io, client_io) = tokio::io::duplex(4 * 1024 * 1024);
        let client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let (handler, stats, shutdown_tx) = handler_on(server_io).await;
        (handler, client_ws, stats, shutdown_tx)
    }

    async fn handler_on(
        server_io: DuplexStream,
    ) -> (ClientHandler, Arc<BrokerStats>, broadcast::Sender<()>) {
        let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let stats = Arc::new(BrokerStats::new());
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let mut handler = ClientHandler::new(
            BrokerTransport::websocket(WebSocketStreamWrapper::new(server_ws)),
            "127.0.0.1:27001".parse().expect("peer address"),
            Arc::new(BrokerConfig::default()),
            Arc::new(MessageRouter::new()),
            Arc::new(AllowAllAuthProvider),
            None,
            Arc::clone(&stats),
            Arc::new(ResourceMonitor::new(ResourceLimits::default())),
            shutdown_rx,
        );
        handler.protocol_version = 5;
        handler.client_id = Some("batched".to_string());
        handler.window = 1000;
        (handler, stats, shutdown_tx)
    }

    fn routable(index: usize, payload_len: usize, qos: QoS) -> RoutableMessage {
        RoutableMessage {
            publish: PublishPacket::new(format!("batch/{index}"), vec![b'x'; payload_len], qos),
            target_flow: None,
            subscription_instance: None,
            received_at_ms: unix_millis_now(),
        }
    }

    async fn receive_publishes(
        client_ws: &mut WebSocketStream<DuplexStream>,
        expected: usize,
    ) -> Received {
        let mut buffer = BytesMut::new();
        let mut received = Received {
            frames: 0,
            largest_frame: 0,
            publishes: Vec::new(),
        };
        while received.publishes.len() < expected {
            let frame = tokio::time::timeout(FRAME_WAIT, client_ws.next())
                .await
                .expect("frame arrives without further traffic")
                .expect("stream open")
                .expect("frame read");
            let Message::Binary(data) = frame else {
                continue;
            };
            received.frames += 1;
            received.largest_frame = received.largest_frame.max(data.len());
            buffer.extend_from_slice(&data);
            while let Some(packet) =
                decode_buffered_packet(&mut buffer, 5, usize::MAX).expect("decodes")
            {
                let Packet::Publish(publish) = packet else {
                    panic!("only PUBLISH expected, got {packet:?}");
                };
                received.publishes.push(publish);
            }
        }
        assert!(buffer.is_empty(), "no partial packet left after the batch");
        received
    }

    #[tokio::test]
    async fn lane_backlog_reaches_the_transport_in_fewer_writes_than_messages() {
        let (mut handler, mut client_ws, stats, _shutdown_tx) = handler_with_peer().await;
        let messages = 20;
        for index in 0..messages {
            handler
                .qos0_tx
                .try_send(routable(index, 16, QoS::AtMostOnce))
                .expect("lane has room");
        }
        let first = handler.qos0_rx.try_recv().expect("first queued");
        handler
            .send_lane_batch(first, Lane::Qos0)
            .await
            .expect("batch sent");

        let received = receive_publishes(&mut client_ws, messages).await;
        assert_eq!(received.frames, 1, "the whole backlog leaves in one write");
        let topics: Vec<String> = received
            .publishes
            .iter()
            .map(|publish| publish.topic_name.clone())
            .collect();
        let expected: Vec<String> = (0..messages)
            .map(|index| format!("batch/{index}"))
            .collect();
        assert_eq!(topics, expected, "order is preserved inside the batch");
        assert_eq!(stats.publish_sent.load(Ordering::Relaxed), messages as u64);
        assert_eq!(
            stats.bytes_sent.load(Ordering::Relaxed),
            (messages * 16) as u64
        );
    }

    #[tokio::test]
    async fn qos1_lane_batch_tracks_every_message_inflight() {
        let (mut handler, mut client_ws, _stats, _shutdown_tx) = handler_with_peer().await;
        let messages = 12;
        for index in 0..messages {
            handler
                .qos1_tx
                .try_send(routable(index, 16, QoS::AtLeastOnce))
                .expect("lane has room");
        }
        let first = handler.qos1_rx.try_recv().expect("first queued");
        handler
            .send_lane_batch(first, Lane::Qos1)
            .await
            .expect("batch sent");

        let received = receive_publishes(&mut client_ws, messages).await;
        assert!(
            received.frames < messages,
            "{} writes for {messages} messages",
            received.frames
        );
        let sent_ids: HashSet<u16> = received
            .publishes
            .iter()
            .map(|publish| publish.packet_id.expect("QoS 1 carries a packet id"))
            .collect();
        let inflight_ids: HashSet<u16> = handler.outbound_inflight.keys().copied().collect();
        assert_eq!(sent_ids.len(), messages, "packet ids are distinct");
        assert_eq!(
            sent_ids, inflight_ids,
            "every sent message is tracked inflight"
        );
    }

    #[tokio::test]
    async fn qos1_lane_batch_stops_at_the_client_receive_maximum() {
        let (mut handler, mut client_ws, _stats, _shutdown_tx) = handler_with_peer().await;
        handler.window = 5;
        for index in 0..12 {
            handler
                .qos1_tx
                .try_send(routable(index, 16, QoS::AtLeastOnce))
                .expect("lane has room");
        }
        let first = handler.qos1_rx.try_recv().expect("first queued");
        handler
            .send_lane_batch(first, Lane::Qos1)
            .await
            .expect("batch sent");

        let received = receive_publishes(&mut client_ws, 5).await;
        assert_eq!(received.publishes.len(), 5);
        assert_eq!(handler.outbound_inflight.len(), 5);
        assert_eq!(handler.qos1_rx.len(), 7, "the rest waits for the window");
    }

    #[tokio::test]
    async fn batch_writes_are_bounded_by_the_byte_cap() {
        let (mut handler, mut client_ws, _stats, _shutdown_tx) = handler_with_peer().await;
        let messages = 40;
        let payload_len = 4000;
        for index in 0..messages {
            handler
                .qos0_tx
                .try_send(routable(index, payload_len, QoS::AtMostOnce))
                .expect("lane has room");
        }
        let first = handler.qos0_rx.try_recv().expect("first queued");
        handler
            .send_lane_batch(first, Lane::Qos0)
            .await
            .expect("batch sent");

        let received = receive_publishes(&mut client_ws, messages).await;
        assert!(
            received.frames < messages,
            "{} writes for {messages} messages",
            received.frames
        );
        assert!(
            received.frames >= messages * payload_len / WRITE_BATCH_BYTES,
            "{} writes cannot carry {messages} messages under the cap",
            received.frames
        );
        assert!(
            received.largest_frame <= WRITE_BATCH_BYTES,
            "largest write {} exceeds the cap",
            received.largest_frame
        );
    }

    #[tokio::test]
    async fn single_message_is_written_immediately() {
        let (mut handler, mut client_ws, _stats, _shutdown_tx) = handler_with_peer().await;
        handler
            .send_lane_batch(routable(0, 16, QoS::AtMostOnce), Lane::Qos0)
            .await
            .expect("sent");

        let received = tokio::time::timeout(
            Duration::from_millis(200),
            receive_publishes(&mut client_ws, 1),
        )
        .await
        .expect("delivered without further traffic");
        assert_eq!(received.frames, 1);
        assert_eq!(received.publishes[0].topic_name, "batch/0");
    }

    #[tokio::test]
    async fn session_backlog_drain_reaches_the_transport_in_fewer_writes_than_messages() {
        let (mut handler, mut client_ws, _stats, _shutdown_tx) = handler_with_peer().await;
        let queue = QueueRegistry::new(QueueLimits::default(), None).handle("batched");
        let messages = 30;
        for index in 0..messages {
            queue.push(QueuedMessage::new(
                PublishPacket::new(format!("batch/{index}"), vec![b'y'; 16], QoS::AtLeastOnce),
                "batched".to_string(),
                QoS::AtLeastOnce,
                None,
            ));
        }
        handler.queue = Some(Arc::clone(&queue));
        handler.drain_backlog().await.expect("drained");

        let received = receive_publishes(&mut client_ws, messages).await;
        assert!(
            received.frames < messages,
            "{} writes for {messages} messages",
            received.frames
        );
        assert_eq!(handler.outbound_inflight.len(), messages);
        assert_eq!(queue.count(), 0);
        assert!(!queue.draining(), "the drain finished after the write");
    }

    async fn send_qos0_backlog(
        handler: &mut ClientHandler,
        messages: usize,
        payload_len: usize,
    ) -> crate::error::Result<()> {
        for index in 0..messages {
            handler
                .qos0_tx
                .try_send(routable(index, payload_len, QoS::AtMostOnce))
                .expect("lane has room");
        }
        let first = handler.qos0_rx.try_recv().expect("first queued");
        handler.send_lane_batch(first, Lane::Qos0).await
    }

    #[tokio::test(start_paused = true)]
    async fn slow_consumer_that_keeps_reading_is_not_treated_as_stalled() {
        let (server_io, mut client_io) = tokio::io::duplex(8 * 1024);
        let (mut handler, _stats, _shutdown_tx) = handler_on(server_io).await;
        handler.keep_alive = Duration::from_secs(1);
        let write_timeout = handler.write_timeout();
        let reader = tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            let mut total = 0usize;
            while let Ok(read @ 1..) = client_io.read(&mut chunk).await {
                total += read;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            total
        });

        let started = Instant::now();
        let result = send_qos0_backlog(&mut handler, 30, 1000).await;
        let elapsed = started.elapsed();
        drop(handler);
        let total = reader.await.expect("reader finishes");

        assert!(
            elapsed > write_timeout,
            "the backlog took {elapsed:?}, so the consumer never had to outlast {write_timeout:?}"
        );
        assert!(
            result.is_ok(),
            "a consumer reading 10 KB/s was cut off after {elapsed:?}: {result:?}"
        );
        assert!(total > 30 * 1000, "only {total} bytes reached the consumer");
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_that_stops_reading_is_disconnected_after_the_write_timeout() {
        let (server_io, client_io) = tokio::io::duplex(8 * 1024);
        let (mut handler, _stats, _shutdown_tx) = handler_on(server_io).await;
        handler.keep_alive = Duration::from_secs(1);
        let write_timeout = handler.write_timeout();

        let started = Instant::now();
        let result = send_qos0_backlog(&mut handler, 30, 1000).await;
        let elapsed = started.elapsed();
        drop(client_io);

        assert!(
            matches!(result, Err(MqttError::Timeout)),
            "expected a stalled-write timeout, got {result:?}"
        );
        assert!(
            elapsed >= write_timeout && elapsed <= write_timeout + Duration::from_millis(2),
            "disconnected after {elapsed:?}, write timeout is {write_timeout:?}"
        );
    }

    #[tokio::test]
    async fn packet_larger_than_the_batch_cap_does_not_grow_the_batch_buffer() {
        let (mut handler, mut client_ws, stats, _shutdown_tx) = handler_with_peer().await;
        let payload_len = 2 * 1024 * 1024;
        let sent = tokio::spawn(async move {
            handler
                .send_lane_batch(routable(0, payload_len, QoS::AtMostOnce), Lane::Qos0)
                .await
                .expect("sent");
            handler
        });

        let received = receive_publishes(&mut client_ws, 1).await;
        let handler = sent.await.expect("sender finishes");
        assert_eq!(received.publishes[0].payload.len(), payload_len);
        assert_eq!(stats.publish_sent.load(Ordering::Relaxed), 1);
        assert!(
            handler.write_batch.bytes.capacity() <= 2 * WRITE_BATCH_BYTES,
            "batch buffer keeps {} bytes after one large packet",
            handler.write_batch.bytes.capacity()
        );
    }

    const MASKED_PINGREQ: [u8; 8] = [0x82, 0x82, 0, 0, 0, 0, 0xC0, 0x00];

    fn spawn_slow_reader(mut client_read: ReadHalf<DuplexStream>, read_chunk: usize) {
        tokio::spawn(async move {
            let mut chunk = vec![0u8; read_chunk];
            while let Ok(1..) = client_read.read(&mut chunk).await {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
    }

    fn spawn_pinger(mut client_write: WriteHalf<DuplexStream>, ping_every: Duration) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(ping_every).await;
                if client_write.write_all(&MASKED_PINGREQ).await.is_err() {
                    return;
                }
            }
        });
    }

    async fn serve_slow_consumer(
        messages: usize,
        payload_len: usize,
        read_chunk: usize,
        ping_every: Duration,
    ) -> Option<crate::error::Result<LoopExit>> {
        let (server_io, client_io) = tokio::io::duplex(1024);
        let (mut handler, _stats, _shutdown_tx) = handler_on(server_io).await;
        handler.keep_alive = Duration::from_secs(1);
        let (client_read, client_write) = tokio::io::split(client_io);
        spawn_slow_reader(client_read, read_chunk);
        spawn_pinger(client_write, ping_every);
        for index in 0..messages {
            handler
                .qos0_tx
                .try_send(routable(index, payload_len, QoS::AtMostOnce))
                .expect("lane has room");
        }
        let (takeover_tx, takeover_rx) = oneshot::channel();
        handler.disconnect_rx = Some(takeover_rx);
        let outcome = tokio::time::timeout(Duration::from_secs(30), handler.handle_packets())
            .await
            .ok();
        drop(takeover_tx);
        outcome
    }

    #[tokio::test(start_paused = true)]
    async fn pinging_client_survives_a_batch_flush_longer_than_the_keep_alive() {
        let outcome = serve_slow_consumer(30, 1000, 256, Duration::from_millis(500)).await;
        assert!(outcome.is_none(), "handler exited: {outcome:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn pinging_client_survives_a_large_packet_write_longer_than_the_keep_alive() {
        let outcome = serve_slow_consumer(1, 100_000, 1024, Duration::from_millis(500)).await;
        assert!(outcome.is_none(), "handler exited: {outcome:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn silent_client_times_out_after_a_slow_batch_flush() {
        let outcome = serve_slow_consumer(30, 1000, 256, Duration::from_secs(1000)).await;
        assert!(
            matches!(outcome, Some(Err(MqttError::KeepAliveTimeout))),
            "{outcome:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn takeover_during_a_slow_consumer_write_ends_it_and_hands_off_unacked_messages() {
        let (server_io, client_io) = tokio::io::duplex(1024);
        let (mut handler, _stats, _shutdown_tx) = handler_on(server_io).await;
        handler.keep_alive = Duration::from_secs(1);
        handler.bound = true;
        let (client_read, client_write) = tokio::io::split(client_io);
        spawn_slow_reader(client_read, 256);
        spawn_pinger(client_write, Duration::from_millis(500));
        let router = Arc::clone(&handler.router);
        let queue = router.queue_handle("batched");
        let (takeover_tx, takeover_rx) = oneshot::channel();
        router
            .register_session_as(
                1,
                "batched".to_string(),
                DeliveryLanes {
                    qos1_tx: handler.qos1_tx.clone(),
                    qos0_tx: handler.qos0_tx.clone(),
                },
                Arc::clone(&queue),
                takeover_tx,
                false,
            )
            .await;
        handler.disconnect_rx = Some(takeover_rx);
        handler.queue = Some(Arc::clone(&queue));
        handler.handoff_baseline = queue.handoffs();
        let messages = 30;
        for index in 0..messages {
            handler
                .qos1_tx
                .try_send(routable(index, 1000, QoS::AtLeastOnce))
                .expect("lane has room");
        }
        let displacer_queue = Arc::clone(&queue);
        let displacer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let (qos1_tx, _qos1_rx) = tokio::sync::mpsc::channel(8);
            let (qos0_tx, _qos0_rx) = tokio::sync::mpsc::channel(8);
            let (new_tx, _new_rx) = oneshot::channel();
            let registration = router
                .register_session_as(
                    2,
                    "batched".to_string(),
                    DeliveryLanes { qos1_tx, qos0_tx },
                    displacer_queue,
                    new_tx,
                    false,
                )
                .await;
            let noticed_at = Instant::now();
            let released = registration.released.expect("an older owner hands off");
            let released = tokio::time::timeout(Duration::from_secs(60), released).await;
            (noticed_at, released.is_ok_and(|released| released.is_ok()))
        });

        let exit = tokio::time::timeout(Duration::from_secs(60), handler.handle_packets())
            .await
            .expect("handler exits");
        let exited_at = Instant::now();
        let Ok(LoopExit::TakenOver(notice)) = exit else {
            panic!("expected a takeover exit, got {exit:?}");
        };
        handler.hand_off(&queue, notice).await;
        let (noticed_at, released) = displacer.await.expect("displacer finishes");

        assert!(
            exited_at - noticed_at < Duration::from_millis(100),
            "the handler noticed the takeover {:?} after it was sent",
            exited_at - noticed_at
        );
        assert!(released, "the new session saw the hand-off released");
        assert_eq!(
            queue.count(),
            messages,
            "every unacknowledged QoS 1 message goes back to the session queue"
        );
    }
}
