use mqtt5::broker::router::RoutableMessage;
use mqtt5::broker::storage::{InflightDirection, InflightMessage, InflightPhase, StorageBackend};
use mqtt5_protocol::error::{MqttError, Result};
use mqtt5_protocol::packet::disconnect::DisconnectPacket;
use mqtt5_protocol::packet::puback::PubAckPacket;
use mqtt5_protocol::packet::pubcomp::PubCompPacket;
use mqtt5_protocol::packet::publish::PublishPacket;
use mqtt5_protocol::packet::pubrec::PubRecPacket;
use mqtt5_protocol::packet::pubrel::PubRelPacket;
use mqtt5_protocol::packet::Packet;
use mqtt5_protocol::protocol::v5::reason_codes::ReasonCode;
use mqtt5_protocol::QoS;
use tracing::{debug, warn};

use super::SharedWriter;

use super::WasmClientHandler;

pub(super) fn refuses_sys_topic(allow_client_sys_publish: bool, topic: &str) -> bool {
    !allow_client_sys_publish && (topic == "$SYS" || topic.starts_with("$SYS/"))
}

impl WasmClientHandler {
    pub(super) async fn handle_publish(
        &mut self,
        mut publish: PublishPacket,
        writer: &SharedWriter,
    ) -> Result<()> {
        self.resolve_topic_alias(&mut publish, writer)?;
        if let Some(packet_id) = self.awaiting_pubrel(&publish) {
            return Self::write_packet(&Packet::PubRec(PubRecPacket::new(packet_id)), writer);
        }
        let client_id = self.client_id.as_ref().ok_or_else(|| {
            MqttError::ProtocolError("no client id for this connection".to_string())
        })?;
        self.stats.publish_received(publish.payload.len());
        publish.properties.inject_sender(self.user_id.as_deref());
        publish
            .properties
            .inject_client_id(Some(client_id.as_str()));

        let authorized = !refuses_sys_topic(self.allows_client_sys_publish(), &publish.topic_name)
            && self
                .auth_provider
                .authorize_publish(self.identity(client_id), &publish.topic_name)
                .await;

        if !authorized {
            warn!(
                "Client {client_id} not authorized to publish to {}",
                publish.topic_name
            );
            self.fire_publish_refused(client_id, &publish, false);
            return self.reject_publish(&publish, ReasonCode::NotAuthorized, writer);
        }

        let max_qos = self.config.read().map_or_else(
            |_| {
                warn!("Config read failed for max_qos, using default 2");
                2
            },
            |c| c.maximum_qos,
        );
        if (publish.qos as u8) > max_qos {
            debug!(
                "Client {client_id} sent QoS {} but max is {max_qos}",
                publish.qos as u8
            );
            return self.reject_publish(&publish, ReasonCode::QoSNotSupported, writer);
        }

        let payload_size = publish.payload.len();
        if !self
            .resource_monitor
            .can_send_message(client_id, payload_size)
            .await
        {
            warn!("Client {client_id} exceeded quota");
            return self.reject_publish(&publish, ReasonCode::QuotaExceeded, writer);
        }

        match publish.qos {
            QoS::AtMostOnce => {
                self.fire_client_publish(
                    client_id,
                    &publish.topic_name,
                    publish.qos as u8,
                    publish.retain,
                    payload_size,
                );
                self.router.route_message(&publish, Some(client_id)).await;
            }
            QoS::AtLeastOnce => {
                self.fire_client_publish(
                    client_id,
                    &publish.topic_name,
                    publish.qos as u8,
                    publish.retain,
                    payload_size,
                );
                let packet_id = Self::required_packet_id(&publish)?;
                self.router.route_message(&publish, Some(client_id)).await;
                let puback = PubAckPacket::new(packet_id);
                Self::write_packet(&Packet::PubAck(puback), writer)?;
            }
            QoS::ExactlyOnce => {
                self.fire_client_publish(
                    client_id,
                    &publish.topic_name,
                    publish.qos as u8,
                    publish.retain,
                    payload_size,
                );
                let packet_id = Self::required_packet_id(&publish)?;
                let inflight = InflightMessage::from_publish(
                    &publish,
                    client_id.clone(),
                    InflightDirection::Inbound,
                    InflightPhase::AwaitingPubrel,
                );
                if let Err(e) = self.storage.store_inflight_message(inflight).await {
                    debug!("failed to persist inbound inflight {packet_id}: {e}");
                }
                self.inflight_publishes.insert(packet_id, publish);
                let pubrec = PubRecPacket::new(packet_id);
                Self::write_packet(&Packet::PubRec(pubrec), writer)?;
            }
        }

        Ok(())
    }

    fn awaiting_pubrel(&self, publish: &PublishPacket) -> Option<u16> {
        let packet_id = publish.packet_id.filter(|id| {
            publish.dup
                && publish.qos == QoS::ExactlyOnce
                && self.inflight_publishes.contains_key(id)
        })?;
        debug!(
            packet_id,
            "QoS 2 PUBLISH resent before its PUBREL, acknowledged again [MQTT-4.3.3-10]"
        );
        Some(packet_id)
    }

    fn resolve_topic_alias(
        &mut self,
        publish: &mut PublishPacket,
        writer: &SharedWriter,
    ) -> Result<()> {
        let refusal = match publish.properties.get_topic_alias() {
            Some(alias) if alias == 0 || alias > self.topic_alias_maximum => Some((
                ReasonCode::TopicAliasInvalid,
                format!(
                    "Invalid topic alias: {alias} (maximum: {})",
                    self.topic_alias_maximum
                ),
            )),
            Some(alias) if publish.topic_name.is_empty() => match self.topic_aliases.get(&alias) {
                Some(topic) => {
                    publish.topic_name.clone_from(topic);
                    None
                }
                None => Some((
                    ReasonCode::TopicAliasInvalid,
                    format!("Topic alias {alias} not found"),
                )),
            },
            Some(alias) => {
                self.topic_aliases.insert(alias, publish.topic_name.clone());
                None
            }
            None if publish.topic_name.is_empty() => Some((
                ReasonCode::ProtocolError,
                "Empty topic name without topic alias".to_string(),
            )),
            None => None,
        };
        let Some((reason_code, message)) = refusal else {
            publish.properties.remove_topic_alias();
            return Ok(());
        };
        warn!(reason = ?reason_code, "{message}");
        if self.protocol_version == 5 {
            let disconnect = DisconnectPacket::new(reason_code);
            Self::write_packet(&Packet::Disconnect(disconnect), writer)?;
        }
        Err(MqttError::ProtocolError(message))
    }

    fn required_packet_id(publish: &PublishPacket) -> Result<u16> {
        publish
            .packet_id
            .ok_or_else(|| MqttError::MalformedPacket("Packet ID required for QoS > 0".to_string()))
    }

    fn reject_publish(
        &self,
        publish: &PublishPacket,
        reason_code: ReasonCode,
        writer: &SharedWriter,
    ) -> Result<()> {
        let Some(packet_id) = publish.packet_id else {
            return Ok(());
        };
        if self.protocol_version != 5 {
            warn!(
                packet_id,
                ?reason_code,
                "Closing MQTT 3.1.1 connection: it has no way to refuse a PUBLISH [MQTT-3.3.5-2]"
            );
            return Err(MqttError::PublishFailed(reason_code));
        }
        match publish.qos {
            QoS::AtLeastOnce => {
                let mut puback = PubAckPacket::new(packet_id);
                puback.reason_code = reason_code;
                Self::write_packet(&Packet::PubAck(puback), writer)
            }
            QoS::ExactlyOnce => {
                let mut pubrec = PubRecPacket::new(packet_id);
                pubrec.reason_code = reason_code;
                Self::write_packet(&Packet::PubRec(pubrec), writer)
            }
            QoS::AtMostOnce => Ok(()),
        }
    }

    pub(super) async fn handle_puback(&mut self, puback: &PubAckPacket) {
        self.finish_outbound(puback.packet_id).await;
        if let Some(client_id) = self.client_id.as_ref() {
            self.fire_message_delivered(client_id, puback.packet_id, 1);
        }
    }

    pub(super) async fn handle_pubrec(
        &self,
        pubrec: &PubRecPacket,
        writer: &SharedWriter,
    ) -> Result<()> {
        if pubrec.reason_code.is_error() {
            self.finish_outbound(pubrec.packet_id).await;
            return Ok(());
        }
        self.outbound_inflight
            .borrow_mut()
            .mark_released(pubrec.packet_id);
        let inflight = self.client_id.as_ref().and_then(|client_id| {
            self.outbound_inflight
                .borrow()
                .get(pubrec.packet_id)
                .map(|routable| {
                    InflightMessage::from_publish(
                        &routable.publish,
                        client_id.clone(),
                        InflightDirection::Outbound,
                        InflightPhase::AwaitingPubcomp,
                    )
                    .with_received_at_ms(routable.received_at_ms)
                })
        });
        if let Some(inflight) = inflight {
            if let Err(e) = self.storage.store_inflight_message(inflight).await {
                debug!(
                    "failed to update inflight phase for {}: {e}",
                    pubrec.packet_id
                );
            }
        }
        Self::write_packet(&Packet::PubRel(PubRelPacket::new(pubrec.packet_id)), writer)?;
        Ok(())
    }

    pub(super) async fn handle_pubrel(
        &mut self,
        pubrel: PubRelPacket,
        writer: &SharedWriter,
    ) -> Result<()> {
        let client_id = self.client_id.as_ref().ok_or_else(|| {
            MqttError::ProtocolError("no client id for this connection".to_string())
        })?;
        let reason_code = if let Some(publish) = self.inflight_publishes.remove(&pubrel.packet_id) {
            if let Err(e) = self
                .storage
                .remove_inflight_message(client_id, pubrel.packet_id, InflightDirection::Inbound)
                .await
            {
                debug!(
                    "failed to remove inbound inflight {}: {e}",
                    pubrel.packet_id
                );
            }
            self.router.route_message(&publish, Some(client_id)).await;
            ReasonCode::Success
        } else if self.protocol_version == 5 {
            ReasonCode::PacketIdentifierNotFound
        } else {
            ReasonCode::Success
        };

        let pubcomp = PubCompPacket::new_with_reason(pubrel.packet_id, reason_code);
        Self::write_packet(&Packet::PubComp(pubcomp), writer)?;
        Ok(())
    }

    pub(super) async fn handle_pubcomp(&mut self, pubcomp: &PubCompPacket) {
        self.finish_outbound(pubcomp.packet_id).await;
        if let Some(client_id) = self.client_id.as_ref() {
            self.fire_message_delivered(client_id, pubcomp.packet_id, 2);
        }
    }

    async fn finish_outbound(&self, packet_id: u16) {
        self.outbound_inflight.borrow_mut().remove(packet_id);
        if let Some(client_id) = self.client_id.as_ref() {
            if let Err(e) = self
                .storage
                .remove_inflight_message(client_id, packet_id, InflightDirection::Outbound)
                .await
            {
                debug!("failed to remove outbound inflight {packet_id}: {e}");
            }
        }
        self.acknowledged.notify_one();
    }

    /// Restores the exactly-once state of a resumed session: a PUBREL goes again for each
    /// outbound delivery the client has received, and inbound ones wait for their PUBREL. The
    /// forwarder resends unacknowledged deliveries once the session is handed over.
    pub(super) async fn restore_inflight_messages(&mut self, writer: &SharedWriter) -> Result<()> {
        let client_id = self.client_id.as_ref().ok_or_else(|| {
            MqttError::ProtocolError("no client id for this connection".to_string())
        })?;
        let mut inflights = match self.storage.get_inflight_messages(client_id).await {
            Ok(msgs) => msgs,
            Err(e) => {
                warn!("failed to load inflight messages for {client_id}: {e}");
                return Ok(());
            }
        };

        inflights.sort_by_key(|msg| (msg.stored_at_secs, msg.packet_id));

        for msg in inflights {
            match (msg.direction, msg.phase) {
                (InflightDirection::Outbound, InflightPhase::AwaitingPubcomp) => {
                    self.outbound_inflight
                        .borrow_mut()
                        .insert_released(msg.packet_id, RoutableMessage::from_inflight(&msg));
                    let pubrel = PubRelPacket::new(msg.packet_id);
                    Self::write_packet(&Packet::PubRel(pubrel), writer)?;
                }
                (InflightDirection::Inbound, _) => {
                    self.inflight_publishes
                        .insert(msg.packet_id, msg.to_publish_packet());
                }
                (InflightDirection::Outbound, _) => {}
            }
        }
        Ok(())
    }
}
