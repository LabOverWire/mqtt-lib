use crate::broker::client_handler::ExternalInput;
use crate::broker::config::ServerDeliveryStrategy;
use crate::error::{MqttError, Result};
use crate::transport::flow::{DataFlowHeader, FlowFlags, FlowId, FlowIdGenerator};
use crate::transport::packet_io::{read_packet_within_budget, ReadBudget, ReadShare};
use crate::QoS;
use bytes::BytesMut;
use quinn::{Connection, RecvStream, SendStream};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};

pub(super) type PacketSender = mpsc::Sender<ExternalInput>;

struct ServerStreamInfo {
    stream: SendStream,
    flow_id: FlowId,
    ack_reader: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ServerStreamInfo {
    fn drop(&mut self) {
        if let Some(handle) = self.ack_reader.take() {
            handle.abort();
        }
    }
}
fn spawn_ack_reader(
    connection: Arc<Connection>,
    mut recv: RecvStream,
    flow_id: FlowId,
    protocol_version: u8,
    max_packet_size: usize,
    packet_tx: PacketSender,
    mut share: Option<ReadShare>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = BytesMut::new();
        loop {
            match read_packet_within_budget(
                &mut recv,
                protocol_version,
                &mut buffer,
                max_packet_size,
                share.as_mut(),
            )
            .await
            {
                Ok((packet, permit)) => {
                    trace!(
                        flow_id = ?flow_id,
                        packet_type = %packet.packet_type_name(),
                        "Read ack from server data flow"
                    );
                    if packet_tx
                        .send(ExternalInput::Packet(packet, Some(flow_id.raw()), permit))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e @ (MqttError::ClientClosed | MqttError::ConnectionError(_))) => {
                    trace!(flow_id = ?flow_id, "Server data flow ack reader ended: {e}");
                    break;
                }
                Err(e) => {
                    crate::broker::quic_acceptor::close_on_protocol_error(
                        &connection,
                        connection.remote_address(),
                        "server data flow",
                        &e,
                    );
                    break;
                }
            }
        }
    })
}

const MAX_TOPIC_STREAMS: usize = 100;
const FLOW_EXPIRE_INTERVAL: u64 = 300;

enum StreamRoute {
    Stream(ServerStreamInfo),
    Control,
}

pub(super) enum Delivery {
    Sent,
    UseControlStream,
}

fn shared_slot(topic: &str) -> usize {
    let mut hasher = DefaultHasher::new();
    topic.hash(&mut hasher);
    let slots = MAX_TOPIC_STREAMS as u64;
    usize::try_from(hasher.finish() % slots).unwrap_or_default()
}

pub struct ServerStreamManager {
    connection: Arc<Connection>,
    protocol_version: u8,
    max_packet_size: usize,
    strategy: ServerDeliveryStrategy,
    topic_owners: HashMap<String, usize>,
    topic_routes: Box<[Option<StreamRoute>; MAX_TOPIC_STREAMS]>,
    flow_routes: HashMap<u64, StreamRoute>,
    flow_id_generator: FlowIdGenerator,
    header_buffer: BytesMut,
    packet_tx: Option<PacketSender>,
    read_budget: Option<ReadBudget>,
}

impl ServerStreamManager {
    pub fn new(connection: Arc<Connection>, protocol_version: u8, max_packet_size: usize) -> Self {
        Self {
            connection,
            protocol_version,
            max_packet_size,
            strategy: ServerDeliveryStrategy::default(),
            topic_owners: HashMap::with_capacity(MAX_TOPIC_STREAMS),
            topic_routes: Box::new(std::array::from_fn(|_| None)),
            flow_routes: HashMap::new(),
            flow_id_generator: FlowIdGenerator::new(),
            header_buffer: BytesMut::with_capacity(32),
            packet_tx: None,
            read_budget: None,
        }
    }
    #[must_use]
    pub(super) fn with_read_budget(mut self, budget: ReadBudget) -> Self {
        self.read_budget = Some(budget);
        self
    }

    #[must_use]
    pub(super) fn with_packet_tx(mut self, packet_tx: PacketSender) -> Self {
        self.packet_tx = Some(packet_tx);
        self
    }
    fn start_ack_reader(
        &self,
        recv: RecvStream,
        flow_id: FlowId,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let Some(tx) = self.packet_tx.clone() else {
            warn!(
                flow_id = ?flow_id,
                "No packet channel for server data flow; QoS>0 acks on this flow cannot be read"
            );
            return None;
        };
        Some(spawn_ack_reader(
            self.connection.clone(),
            recv,
            flow_id,
            self.protocol_version,
            self.max_packet_size,
            tx,
            self.read_budget.as_ref().map(ReadBudget::share),
        ))
    }

    #[must_use]
    pub fn with_strategy(mut self, strategy: ServerDeliveryStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    pub(super) async fn write_publish(
        &mut self,
        topic: &str,
        encoded_packet: &[u8],
        qos: QoS,
    ) -> Result<Delivery> {
        match self.strategy {
            ServerDeliveryStrategy::ControlOnly => Ok(Delivery::UseControlStream),
            ServerDeliveryStrategy::PerTopic => {
                self.write_on_topic_stream(topic, encoded_packet).await
            }
            ServerDeliveryStrategy::PerPublish => {
                self.write_on_ephemeral_stream(topic, encoded_packet, qos)
                    .await
            }
        }
    }

    pub(super) async fn write_publish_to_flow(
        &mut self,
        flow_id: u64,
        encoded_packet: &[u8],
    ) -> Result<Delivery> {
        let route = match self.flow_routes.remove(&flow_id) {
            Some(route) => route,
            None => self.open_route(Some(FlowId::from(flow_id))).await?,
        };
        write_on_route(
            self.flow_routes.entry(flow_id).or_insert(route),
            encoded_packet,
        )
        .await
    }

    pub fn remove_flow_stream(&mut self, flow_id: u64) {
        if let Some(StreamRoute::Stream(mut info)) = self.flow_routes.remove(&flow_id) {
            let _ = info.stream.finish();
            debug!(
                flow_id = flow_id,
                server_flow_id = ?info.flow_id,
                "Closed server stream for flow"
            );
        }
    }

    fn topic_slot(&mut self, topic: &str) -> usize {
        if let Some(&slot) = self.topic_owners.get(topic) {
            return slot;
        }
        let next = self.topic_owners.len();
        if next < MAX_TOPIC_STREAMS {
            self.topic_owners.insert(topic.to_string(), next);
            next
        } else {
            shared_slot(topic)
        }
    }

    async fn write_on_topic_stream(
        &mut self,
        topic: &str,
        encoded_packet: &[u8],
    ) -> Result<Delivery> {
        let slot = self.topic_slot(topic);
        let route = match self.topic_routes[slot].take() {
            Some(route) => route,
            None => self.open_route(None).await?,
        };
        write_on_route(self.topic_routes[slot].insert(route), encoded_packet).await
    }

    fn try_open_bi(&self) -> Result<Option<(SendStream, RecvStream)>> {
        let opening = std::pin::pin!(self.connection.open_bi());
        match opening.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(Ok(streams)) => Ok(Some(streams)),
            Poll::Ready(Err(e)) => Err(MqttError::ConnectionError(format!(
                "failed to open server QUIC stream: {e}"
            ))),
            Poll::Pending => Ok(None),
        }
    }

    async fn open_route(&mut self, bound_flow: Option<FlowId>) -> Result<StreamRoute> {
        let Some((send, recv)) = self.try_open_bi()? else {
            debug!("Peer stream limit reached; route uses the control stream");
            return Ok(StreamRoute::Control);
        };

        let flow_id = self.flow_id_generator.next_server();
        let mut info = ServerStreamInfo {
            ack_reader: self.start_ack_reader(recv, bound_flow.unwrap_or(flow_id)),
            stream: send,
            flow_id,
        };

        self.header_buffer.clear();
        let header = DataFlowHeader::server(flow_id, FLOW_EXPIRE_INTERVAL, FlowFlags::default());
        header.encode(&mut self.header_buffer);

        info.stream
            .write_all(&self.header_buffer)
            .await
            .map_err(|e| {
                MqttError::ConnectionError(format!("failed to write server flow header: {e}"))
            })?;

        debug!(flow_id = ?flow_id, "Opened new server stream");

        Ok(StreamRoute::Stream(info))
    }

    async fn write_on_ephemeral_stream(
        &mut self,
        topic: &str,
        encoded_packet: &[u8],
        qos: QoS,
    ) -> Result<Delivery> {
        let flow_id = self.flow_id_generator.next_server();

        let mut send = if qos == QoS::AtMostOnce {
            self.connection.open_uni().await.map_err(|e| {
                MqttError::ConnectionError(format!("failed to open server QUIC stream: {e}"))
            })?
        } else {
            let (send, recv) = self.connection.open_bi().await.map_err(|e| {
                MqttError::ConnectionError(format!("failed to open server QUIC stream: {e}"))
            })?;
            drop(self.start_ack_reader(recv, flow_id));
            send
        };

        self.header_buffer.clear();
        let header = DataFlowHeader::server(flow_id, FLOW_EXPIRE_INTERVAL, FlowFlags::default());
        header.encode(&mut self.header_buffer);

        send.write_all(&self.header_buffer).await.map_err(|e| {
            MqttError::ConnectionError(format!("failed to write server flow header: {e}"))
        })?;

        write_to_stream(&mut send, encoded_packet).await?;

        let _ = send.finish();

        tokio::task::yield_now().await;

        debug!(topic = %topic, flow_id = ?flow_id, "Sent publish on ephemeral server stream");

        Ok(Delivery::Sent)
    }

    pub fn close_all_streams(&mut self) {
        let topic_routes = self.topic_routes.iter_mut().filter_map(Option::take);
        for route in topic_routes.chain(self.flow_routes.drain().map(|(_, route)| route)) {
            if let StreamRoute::Stream(mut info) = route {
                let _ = info.stream.finish();
                trace!(flow_id = ?info.flow_id, "Closed server stream");
            }
        }
        self.topic_owners.clear();
    }
}

impl Drop for ServerStreamManager {
    fn drop(&mut self) {
        self.close_all_streams();
    }
}

async fn write_on_route(route: &mut StreamRoute, encoded_packet: &[u8]) -> Result<Delivery> {
    match route {
        StreamRoute::Stream(info) => {
            write_to_stream(&mut info.stream, encoded_packet).await?;
            Ok(Delivery::Sent)
        }
        StreamRoute::Control => Ok(Delivery::UseControlStream),
    }
}

async fn write_to_stream(stream: &mut SendStream, data: &[u8]) -> Result<()> {
    stream
        .write_all(data)
        .await
        .map_err(|e| MqttError::ConnectionError(format!("QUIC server stream write error: {e}")))
}
