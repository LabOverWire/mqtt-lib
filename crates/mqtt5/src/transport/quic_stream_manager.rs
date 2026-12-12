use crate::client::{Flush, RoomReservation, UnifiedWriter};
use crate::error::{MqttError, Result};
use crate::transport::client_config::StreamStrategy;
use crate::transport::flow::{DataFlowHeader, FlowFlags, FlowId, FlowIdGenerator};
use bytes::BytesMut;
use mqtt5_protocol::packet::Packet;
use parking_lot::Mutex;
use quinn::{Connection, SendStream};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{debug, instrument, trace, warn};

type SharedWriter = Arc<UnifiedWriter>;

#[derive(Clone)]
enum TopicRoute {
    Stream(SharedWriter, FlowId),
    Control,
}

impl TopicRoute {
    fn flow_id(&self) -> Option<FlowId> {
        match self {
            Self::Stream(_, flow_id) => Some(*flow_id),
            Self::Control => None,
        }
    }

    fn is_open(&self) -> bool {
        match self {
            Self::Stream(stream, _) => !stream.is_closed(),
            Self::Control => true,
        }
    }
}

const MAX_DATA_STREAMS: usize = 100;

pub(crate) struct ResumableRoutes {
    flow_ids: FlowIdGenerator,
    owners: HashMap<String, usize>,
    flows: [Option<FlowId>; MAX_DATA_STREAMS],
}

struct TopicRoutes {
    owners: HashMap<String, usize>,
    routes: [Option<TopicRoute>; MAX_DATA_STREAMS],
    resumable: [Option<FlowId>; MAX_DATA_STREAMS],
}

impl TopicRoutes {
    fn new() -> Self {
        Self {
            owners: HashMap::with_capacity(MAX_DATA_STREAMS),
            routes: std::array::from_fn(|_| None),
            resumable: [None; MAX_DATA_STREAMS],
        }
    }

    fn flow_id(&self, slot: usize) -> Option<FlowId> {
        self.routes[slot]
            .as_ref()
            .and_then(TopicRoute::flow_id)
            .or(self.resumable[slot])
    }

    fn free_slot(&self) -> Option<usize> {
        let mut owned = [false; MAX_DATA_STREAMS];
        for &slot in self.owners.values() {
            owned[slot] = true;
        }
        owned.iter().position(|taken| !taken)
    }

    fn assigned_slot(&self, topic: &str) -> Option<usize> {
        self.owners
            .get(topic)
            .copied()
            .or_else(|| self.free_slot().is_none().then(|| shared_slot(topic)))
    }

    fn claim(&mut self, topic: &str) -> bool {
        if self.owners.contains_key(topic) {
            return true;
        }
        let free = self.free_slot();
        if let Some(slot) = free {
            self.owners.insert(topic.to_string(), slot);
        }
        free.is_some()
    }

    fn slot(&mut self, topic: &str) -> usize {
        if let Some(slot) = self.assigned_slot(topic) {
            return slot;
        }
        let slot = self.free_slot().unwrap_or_else(|| shared_slot(topic));
        self.owners.insert(topic.to_string(), slot);
        slot
    }

    fn carried(&self, slot: usize) -> bool {
        self.flow_id(slot).is_some() || matches!(self.routes[slot], Some(TopicRoute::Control))
    }
}

fn shared_slot(topic: &str) -> usize {
    let mut hasher = DefaultHasher::new();
    topic.hash(&mut hasher);
    let slots = MAX_DATA_STREAMS as u64;
    usize::try_from(hasher.finish() % slots).unwrap_or_default()
}

enum OpenAttempt {
    Opened(SendStream),
    Blocked,
}

struct FlowStreamInfo {
    stream: SharedWriter,
    last_used: Instant,
}

const DEFAULT_FLOW_EXPIRE_INTERVAL: u64 = 300;

pub struct QuicStreamManager {
    connection: Arc<Connection>,
    strategy: StreamStrategy,
    topic_routes: Mutex<TopicRoutes>,
    flow_streams: Mutex<HashMap<FlowId, FlowStreamInfo>>,
    dedicated_slots: Arc<Semaphore>,
    closed: AtomicBool,
    flow_id_generator: Mutex<FlowIdGenerator>,
    flow_expire_interval: u64,
    flow_flags: FlowFlags,
    enable_flow_headers: bool,
}

impl QuicStreamManager {
    #[must_use]
    pub fn new(connection: Arc<Connection>, strategy: StreamStrategy) -> Self {
        Self {
            connection,
            strategy,
            topic_routes: Mutex::new(TopicRoutes::new()),
            flow_streams: Mutex::new(HashMap::new()),
            dedicated_slots: Arc::new(Semaphore::new(MAX_DATA_STREAMS)),
            closed: AtomicBool::new(false),
            flow_id_generator: Mutex::new(FlowIdGenerator::new()),
            flow_expire_interval: DEFAULT_FLOW_EXPIRE_INTERVAL,
            flow_flags: FlowFlags::default(),
            enable_flow_headers: false,
        }
    }

    #[must_use]
    pub fn with_flow_headers(mut self, enable: bool) -> Self {
        self.enable_flow_headers = enable;
        self
    }

    #[must_use]
    pub fn with_flow_expire_interval(mut self, seconds: u64) -> Self {
        self.flow_expire_interval = seconds;
        self
    }

    #[must_use]
    pub fn with_flow_flags(mut self, flags: FlowFlags) -> Self {
        self.flow_flags = flags;
        self
    }

    #[must_use]
    pub(crate) fn with_resumable_routes(mut self, resumable: Option<ResumableRoutes>) -> Self {
        let Some(resumable) = resumable else {
            return self;
        };
        *self.flow_id_generator.get_mut() = resumable.flow_ids;
        if self.enable_flow_headers {
            let routes = self.topic_routes.get_mut();
            for &slot in resumable.owners.values() {
                if resumable.flows[slot].is_none() {
                    routes.routes[slot] = Some(TopicRoute::Control);
                }
            }
            routes.owners = resumable.owners;
            routes.resumable = resumable.flows;
        }
        self
    }

    pub(crate) fn resumable_routes(&self) -> ResumableRoutes {
        let routes = self.topic_routes.lock();
        let (owners, flows) = if self.enable_flow_headers {
            (
                routes
                    .owners
                    .iter()
                    .filter(|(_, &slot)| routes.carried(slot))
                    .map(|(topic, &slot)| (topic.clone(), slot))
                    .collect(),
                std::array::from_fn(|slot| routes.flow_id(slot)),
            )
        } else {
            (HashMap::new(), [None; MAX_DATA_STREAMS])
        };
        ResumableRoutes {
            flow_ids: *self.flow_id_generator.lock(),
            owners,
            flows,
        }
    }

    pub(crate) fn slots_on_flows<'a>(
        &self,
        subscriptions: impl IntoIterator<Item = (&'a str, FlowId)>,
    ) -> [bool; MAX_DATA_STREAMS] {
        let routes = self.topic_routes.lock();
        let mut slots = [false; MAX_DATA_STREAMS];
        for (topic, flow_id) in subscriptions {
            if let Some(&slot) = routes.owners.get(topic) {
                slots[slot] |= routes.flow_id(slot) == Some(flow_id);
            }
        }
        slots
    }

    pub(crate) fn forget_carried_routes(&self) {
        let mut routes = self.topic_routes.lock();
        routes.resumable = [None; MAX_DATA_STREAMS];
        for route in &mut routes.routes {
            if matches!(route, Some(TopicRoute::Control)) {
                *route = None;
            }
        }
    }

    pub(crate) async fn recover_topic_routes(&self, subscribed: [bool; MAX_DATA_STREAMS]) -> usize {
        let mut recovered = 0;
        for slot in (0..MAX_DATA_STREAMS).filter(|&slot| subscribed[slot]) {
            let Some((writer, flow_id)) = self.reopen_resumable(slot) else {
                continue;
            };
            match writer.write_prefix().await {
                Ok(()) => {
                    debug!(slot, flow_id = ?flow_id, "Recovered topic route flow");
                    recovered += 1;
                }
                Err(e) => {
                    warn!(slot, flow_id = ?flow_id, error = %e, "Topic route flow not recovered");
                }
            }
        }
        recovered
    }

    fn reopen_resumable(&self, slot: usize) -> Option<(SharedWriter, FlowId)> {
        let mut routes = self.topic_routes.lock();
        if self.closed.load(Ordering::Acquire) || routes.routes[slot].is_some() {
            return None;
        }
        let flow_id = routes.resumable[slot]?;
        let stream = match self.try_open_uni() {
            Ok(OpenAttempt::Opened(stream)) => stream,
            Ok(OpenAttempt::Blocked) => return None,
            Err(e) => {
                warn!(slot, flow_id = ?flow_id, error = %e, "Topic route flow not reopened");
                return None;
            }
        };
        let writer = Arc::new(UnifiedWriter::quic_opened(
            stream,
            self.recovery_header(flow_id),
        ));
        routes.resumable[slot] = None;
        routes.routes[slot] = Some(TopicRoute::Stream(Arc::clone(&writer), flow_id));
        Some((writer, flow_id))
    }

    /// # Errors
    /// Returns an error if the QUIC connection fails to open a stream.
    #[instrument(skip(self), level = "debug")]
    pub async fn open_data_stream(&self) -> Result<quinn::SendStream> {
        self.connection
            .open_uni()
            .await
            .map_err(|e| MqttError::ConnectionError(format!("Failed to open QUIC stream: {e}")))
    }

    /// # Errors
    /// Returns an error if the stream cannot be opened or the flow header write fails.
    #[instrument(skip(self), fields(strategy = ?self.strategy), level = "debug")]
    pub async fn open_data_stream_with_flow(&self) -> Result<(quinn::SendStream, FlowId)> {
        let mut send = self.open_data_stream().await?;
        let flow_id = self.next_flow_id();
        if let Some(header) = self.flow_header(flow_id) {
            send.write_all(&header).await.map_err(|e| {
                MqttError::ConnectionError(format!("Failed to write flow header: {e}"))
            })?;
            debug!(flow_id = ?flow_id, "Wrote client data flow header on new stream");
        }
        Ok((send, flow_id))
    }

    /// # Errors
    /// Returns an error if the stream cannot be opened or the recovery header write fails.
    pub async fn open_recovery_stream(
        &self,
        flow_id: FlowId,
        recovery_flags: FlowFlags,
    ) -> Result<quinn::SendStream> {
        let mut send = self.open_data_stream().await?;

        if self.enable_flow_headers {
            let mut buf = BytesMut::with_capacity(32);
            let header = DataFlowHeader::client(flow_id, self.flow_expire_interval, recovery_flags);
            header.encode(&mut buf);

            send.write_all(&buf).await.map_err(|e| {
                MqttError::ConnectionError(format!("Failed to write recovery flow header: {e}"))
            })?;

            debug!(
                flow_id = ?flow_id,
                ?recovery_flags,
                "Wrote recovery flow header on stream"
            );
        }

        Ok(send)
    }

    pub fn set_recovery_mode(&mut self, enable: bool) {
        self.flow_flags.clean = u8::from(!enable);
    }

    #[must_use]
    pub fn current_flow_flags(&self) -> FlowFlags {
        self.flow_flags
    }

    fn next_flow_id(&self) -> FlowId {
        if self.enable_flow_headers {
            self.flow_id_generator.lock().next_client()
        } else {
            FlowId::client(0)
        }
    }

    fn flow_header(&self, flow_id: FlowId) -> Option<BytesMut> {
        self.header_with_flags(flow_id, self.flow_flags)
    }

    fn recovery_header(&self, flow_id: FlowId) -> Option<BytesMut> {
        self.header_with_flags(
            flow_id,
            FlowFlags {
                clean: 0,
                ..self.flow_flags
            },
        )
    }

    fn header_with_flags(&self, flow_id: FlowId, flags: FlowFlags) -> Option<BytesMut> {
        self.enable_flow_headers.then(|| {
            let mut buf = BytesMut::with_capacity(32);
            DataFlowHeader::client(flow_id, self.flow_expire_interval, flags).encode(&mut buf);
            buf
        })
    }

    fn route_flow(&self, resumed: Option<FlowId>) -> (FlowId, Option<BytesMut>) {
        resumed.map_or_else(
            || {
                let flow_id = self.next_flow_id();
                (flow_id, self.flow_header(flow_id))
            },
            |flow_id| (flow_id, self.recovery_header(flow_id)),
        )
    }

    fn unopened_stream(&self) -> (SharedWriter, FlowId) {
        let flow_id = self.next_flow_id();
        let writer = Arc::new(UnifiedWriter::quic_unopened(
            Arc::clone(&self.connection),
            self.flow_header(flow_id),
        ));
        (writer, flow_id)
    }

    /// Sends a packet on a dedicated QUIC stream.
    ///
    /// # Errors
    /// Returns an error if the stream operation or packet encoding fails.
    #[instrument(skip(self, packet), level = "debug")]
    pub async fn send_packet_on_stream(&self, packet: Packet) -> Result<()> {
        self.prepare(&DataStream::Dedicated, packet_size(&packet), None)
            .await?
            .commit_then(&packet, || ())?
            .send()
            .await
    }

    #[must_use]
    pub fn strategy(&self) -> StreamStrategy {
        self.strategy
    }

    #[must_use]
    pub fn flow_headers_enabled(&self) -> bool {
        self.enable_flow_headers
    }

    pub(crate) async fn prepare(
        &self,
        target: &DataStream,
        size: usize,
        control: Option<&Arc<UnifiedWriter>>,
    ) -> Result<PreparedStream> {
        match target {
            DataStream::Topic(topic) => {
                match (self.topic_route(topic, control.is_some())?, control) {
                    (TopicRoute::Stream(stream, flow_id), _) => {
                        let room = stream.reserve_room(size).await;
                        Ok(PreparedStream::Topic(room, flow_id))
                    }
                    (TopicRoute::Control, Some(writer)) => {
                        Ok(PreparedStream::Control(writer.reserve_room(size).await))
                    }
                    (TopicRoute::Control, None) => Err(MqttError::InvalidState(format!(
                        "topic {topic} is sent on the control stream, which is not available here"
                    ))),
                }
            }
            DataStream::Dedicated => {
                let slot = Arc::clone(&self.dedicated_slots)
                    .acquire_owned()
                    .await
                    .map_err(|_| MqttError::NotConnected)?;
                let (writer, flow_id) = self.unopened_stream();
                writer.hold_slot(slot);
                let room = writer.reserve_room(size).await;
                Ok(PreparedStream::Dedicated(room, flow_id))
            }
        }
    }

    fn topic_route(&self, topic: &str, control_available: bool) -> Result<TopicRoute> {
        let mut routes = self.topic_routes.lock();
        if self.closed.load(Ordering::Acquire) {
            return Err(MqttError::NotConnected);
        }
        let slot = routes.slot(topic);
        if let Some(route) = routes.routes[slot].as_ref().filter(|route| route.is_open()) {
            return Ok(route.clone());
        }
        let route = self.open_route(slot, control_available, routes.resumable[slot])?;
        if let TopicRoute::Stream(..) = route {
            routes.resumable[slot] = None;
        }
        routes.routes[slot] = Some(route.clone());
        Ok(route)
    }

    fn open_route(
        &self,
        slot: usize,
        control_available: bool,
        resumed: Option<FlowId>,
    ) -> Result<TopicRoute> {
        if !control_available {
            let (flow_id, header) = self.route_flow(resumed);
            let stream = Arc::new(UnifiedWriter::quic_unopened(
                Arc::clone(&self.connection),
                header,
            ));
            debug!(slot, flow_id = ?flow_id, "Opening new stream for topic route");
            return Ok(TopicRoute::Stream(stream, flow_id));
        }
        match self.try_open_uni()? {
            OpenAttempt::Opened(stream) => {
                let (flow_id, header) = self.route_flow(resumed);
                debug!(slot, flow_id = ?flow_id, "Opened new stream for topic route");
                let writer = UnifiedWriter::quic_opened(stream, header);
                Ok(TopicRoute::Stream(Arc::new(writer), flow_id))
            }
            OpenAttempt::Blocked => {
                debug!(
                    slot,
                    "Peer stream limit reached; topic route uses the control stream"
                );
                Ok(TopicRoute::Control)
            }
        }
    }

    fn try_open_uni(&self) -> Result<OpenAttempt> {
        let opening = std::pin::pin!(self.connection.open_uni());
        match opening.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(Ok(stream)) => Ok(OpenAttempt::Opened(stream)),
            Poll::Ready(Err(e)) => Err(MqttError::ConnectionError(format!(
                "Failed to open QUIC stream: {e}"
            ))),
            Poll::Pending => Ok(OpenAttempt::Blocked),
        }
    }

    /// Sends a packet on a topic-specific stream.
    ///
    /// # Errors
    /// Returns an error if the stream operation or packet encoding fails.
    pub async fn send_on_topic_stream(&self, topic: String, packet: Packet) -> Result<()> {
        self.prepare(&DataStream::Topic(topic), packet_size(&packet), None)
            .await?
            .commit_then(&packet, || ())?
            .send()
            .await
    }

    pub fn get_flow_id_for_topic(&self, topic: &str) -> Option<FlowId> {
        let routes = self.topic_routes.lock();
        let slot = *routes.owners.get(topic)?;
        routes.flow_id(slot)
    }

    pub fn claim_topic_route(&self, topic: &str) -> bool {
        self.topic_routes.lock().claim(topic)
    }

    #[instrument(skip(self, stream), level = "debug")]
    pub async fn register_flow_stream(&self, flow_id: FlowId, stream: SendStream) {
        self.flow_streams.lock().insert(
            flow_id,
            FlowStreamInfo {
                stream: Arc::new(UnifiedWriter::quic(stream)),
                last_used: Instant::now(),
            },
        );
        debug!(flow_id = ?flow_id, "Registered flow stream");
    }

    /// Sends a packet on an existing flow stream.
    ///
    /// # Errors
    /// Returns an error if the flow stream is not found or the write operation fails.
    #[instrument(skip(self, packet), level = "debug")]
    pub async fn send_on_flow(&self, flow_id: FlowId, packet: Packet) -> Result<()> {
        let registered = self.flow_streams.lock().get_mut(&flow_id).map(|info| {
            info.last_used = Instant::now();
            Arc::clone(&info.stream)
        });
        let (stream, end) = if let Some(stream) = registered {
            let end = stream
                .reserve_room(packet_size(&packet))
                .await
                .commit_then(&packet, || ())?;
            (stream, end)
        } else {
            let (stream, new_flow_id) = self.unopened_stream();
            let end = stream.commit(&packet)?;
            self.flow_streams.lock().insert(
                new_flow_id,
                FlowStreamInfo {
                    stream: Arc::clone(&stream),
                    last_used: Instant::now(),
                },
            );
            debug!(
                requested_flow_id = ?flow_id,
                actual_flow_id = ?new_flow_id,
                "Flow not found, opened new stream"
            );
            (stream, end)
        };
        Flush::new(&stream, end).wait().await?;
        debug!(flow_id = ?flow_id, "Sent packet on flow stream");
        Ok(())
    }

    pub fn has_flow_stream(&self, flow_id: FlowId) -> bool {
        self.flow_streams.lock().contains_key(&flow_id)
    }

    pub async fn remove_flow_stream(&self, flow_id: FlowId) -> bool {
        let removed = self.flow_streams.lock().remove(&flow_id);
        if let Some(info) = removed {
            if let Err(e) = info.stream.finish_or_reset().await {
                debug!("QUIC data stream not finished: {e}");
            }
            debug!(flow_id = ?flow_id, "Removed flow stream");
            true
        } else {
            false
        }
    }

    /// # Errors
    /// Returns an error if flow headers are not enabled, the bi stream cannot be opened,
    /// or the peer does not respond within 2 seconds.
    #[instrument(skip(self), level = "debug")]
    pub async fn discard_flow(&self, flow_id: FlowId) -> Result<()> {
        if !self.enable_flow_headers {
            return Err(MqttError::ProtocolError(
                "flow headers not enabled, cannot discard flow".into(),
            ));
        }

        let (mut send, mut recv) = self.connection.open_bi().await.map_err(|e| {
            MqttError::ConnectionError(format!("failed to open bi stream for discard: {e}"))
        })?;

        let discard_flags = FlowFlags::discard();
        let header = DataFlowHeader::client(flow_id, 0, discard_flags);
        let mut buf = BytesMut::with_capacity(32);
        header.encode(&mut buf);

        send.write_all(&buf).await.map_err(|e| {
            MqttError::ConnectionError(format!("failed to write discard flow header: {e}"))
        })?;

        send.finish().map_err(|e| {
            MqttError::ConnectionError(format!("failed to finish discard send stream: {e}"))
        })?;

        let read_result = tokio::time::timeout(Duration::from_secs(2), recv.read_to_end(64)).await;

        match read_result {
            Ok(Ok(data)) => {
                if !data.is_empty() {
                    warn!(
                        flow_id = ?flow_id,
                        len = data.len(),
                        "peer returned non-empty data on discard response"
                    );
                }
            }
            Ok(Err(e)) => {
                return Err(MqttError::ConnectionError(format!(
                    "failed to read discard response: {e}"
                )));
            }
            Err(_) => {
                return Err(MqttError::Timeout);
            }
        }

        self.flow_streams.lock().remove(&flow_id);
        let mut routes = self.topic_routes.lock();
        for route in &mut routes.routes {
            if route.as_ref().and_then(TopicRoute::flow_id) == Some(flow_id) {
                *route = None;
            }
        }
        for resumable in &mut routes.resumable {
            if *resumable == Some(flow_id) {
                *resumable = None;
            }
        }
        drop(routes);

        debug!(flow_id = ?flow_id, "discarded flow at peer and cleaned up local state");

        Ok(())
    }

    pub fn close_all_streams(&self) {
        let routes = {
            let mut routes = self.topic_routes.lock();
            self.closed.store(true, Ordering::Release);
            std::mem::replace(&mut *routes, TopicRoutes::new())
        };
        for route in routes.routes.into_iter().flatten() {
            if let TopicRoute::Stream(stream, flow_id) = route {
                stream.abandon();
                trace!(flow_id = ?flow_id, "Closed topic stream");
            }
        }

        let flows: Vec<(FlowId, FlowStreamInfo)> = self.flow_streams.lock().drain().collect();
        for (flow_id, info) in flows {
            info.stream.abandon();
            trace!(flow_id = ?flow_id, "Closed flow stream");
        }
    }
}

#[derive(Clone)]
pub(crate) enum DataStream {
    Topic(String),
    Dedicated,
}

pub(crate) enum PreparedStream {
    Topic(RoomReservation, FlowId),
    Control(RoomReservation),
    Dedicated(RoomReservation, FlowId),
}

impl PreparedStream {
    pub(crate) fn flow_id(&self) -> Option<FlowId> {
        match self {
            Self::Topic(_, flow_id) | Self::Dedicated(_, flow_id) => Some(*flow_id),
            Self::Control(_) => None,
        }
    }

    pub(crate) fn commit_then(
        self,
        packet: &Packet,
        committed: impl FnOnce(),
    ) -> Result<CommittedPacket> {
        let (room, finish) = match self {
            Self::Topic(room, flow_id) => {
                trace!(flow_id = ?flow_id, "Committing packet to topic-specific stream");
                (room, false)
            }
            Self::Control(room) => {
                trace!("Committing topic packet to the control stream");
                (room, false)
            }
            Self::Dedicated(room, flow_id) => {
                trace!(flow_id = ?flow_id, "Committing packet to dedicated QUIC stream");
                (room, true)
            }
        };
        let writer = Arc::clone(room.writer());
        let end = room.commit_then(packet, committed)?;
        Ok(CommittedPacket {
            flush: Flush::new(&writer, end),
            finish: finish.then_some(writer),
        })
    }
}

pub(crate) struct CommittedPacket {
    flush: Flush,
    finish: Option<SharedWriter>,
}

impl CommittedPacket {
    pub(crate) async fn send(self) -> Result<()> {
        self.flush.wait().await?;
        if let Some(writer) = self.finish {
            writer.finish().await?;
            tokio::task::yield_now().await;
        }
        Ok(())
    }
}

pub(crate) fn packet_size(packet: &Packet) -> usize {
    match packet {
        Packet::Publish(publish) => publish.body_encoded_size() + 5,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stream_manager_creation() {
        let strategy = StreamStrategy::ControlOnly;
        assert_eq!(strategy, StreamStrategy::default());
    }

    #[test]
    fn test_stream_strategy_variants() {
        assert_eq!(StreamStrategy::ControlOnly, StreamStrategy::default());
        assert_ne!(StreamStrategy::DataPerPublish, StreamStrategy::ControlOnly);
        assert_ne!(StreamStrategy::DataPerTopic, StreamStrategy::ControlOnly);
    }

    #[test]
    fn test_flow_flags_config() {
        let flags = FlowFlags {
            clean: 1,
            abort_if_no_state: 0,
            err_tolerance: 1,
            persistent_qos: 1,
            persistent_topic_alias: 0,
            persistent_subscriptions: 1,
            optional_headers: 0,
        };

        assert_eq!(flags.clean, 1);
        assert_eq!(flags.abort_if_no_state, 0);
        assert_eq!(flags.err_tolerance, 1);
        assert_eq!(flags.persistent_qos, 1);
        assert_eq!(flags.persistent_topic_alias, 0);
        assert_eq!(flags.persistent_subscriptions, 1);
        assert_eq!(flags.optional_headers, 0);
    }

    #[test]
    fn test_default_flow_expire_interval() {
        assert_eq!(DEFAULT_FLOW_EXPIRE_INTERVAL, 300);
    }

    #[test]
    fn test_flow_id_generator_sequence() {
        let mut gen = FlowIdGenerator::new();
        let id1 = gen.next_client();
        let id2 = gen.next_client();
        let id3 = gen.next_client();

        assert!(id1.is_client_initiated());
        assert!(id2.is_client_initiated());
        assert!(id3.is_client_initiated());

        assert_eq!(id1.sequence(), 1);
        assert_eq!(id2.sequence(), 2);
        assert_eq!(id3.sequence(), 3);
    }
}
