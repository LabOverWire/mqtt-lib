//! Direct async client implementation
//!
//! This module implements the MQTT client using direct async calls.

pub(crate) mod ack;
mod handlers;
mod keepalive;
mod outbound;
mod reader;
mod replay;
mod tracking;
mod unified;

pub use ack::AckToken;
pub(crate) use ack::{AckCallbackManager, AckDispatcher};

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Duration;

use crate::callback::{CallbackId, CallbackManager, PublishCallback};
use crate::client::auth_handler::{AuthHandler, AuthResponse};
use crate::client::connection::DisconnectReason;
use crate::client::publish_outcome::{
    Delivery, IndeterminateReason, PublishHandle, PublishOutcome, PublishRejection, PublishResult,
};
use crate::error::{MqttError, Result};
use crate::packet::auth::AuthPacket;
use crate::packet::connect::ConnectPacket;
use crate::packet::publish::PublishPacket;
use crate::packet::suback::{SubAckPacket, SubAckReasonCode};
use crate::packet::subscribe::{SubscribePacket, SubscriptionOptions, TopicFilter};
use crate::packet::unsuback::UnsubAckPacket;
use crate::packet::unsubscribe::UnsubscribePacket;
use crate::packet::{MqttPacket, Packet};
use crate::packet_id::PacketIdGenerator;
use crate::protocol::v5::properties::{Properties, PropertyId, PropertyValue};
use crate::protocol::v5::reason_codes::ReasonCode;
use crate::session::flow_control::FlowControlManager;
use crate::session::state::OutboundReplay;
use crate::session::subscription::Subscription;
use crate::session::{SessionState, TopicAliasManager};
use crate::transport::{PacketIo, TransportType};
use crate::types::{ConnectOptions, ConnectResult, PublishOptions};
use crate::QoS;

#[cfg(feature = "opentelemetry")]
use crate::telemetry::propagation;
#[cfg(feature = "transport-quic")]
use crate::transport::flow::{FlowFlags, FlowId};
#[cfg(feature = "transport-quic")]
use crate::transport::quic_stream_manager::{
    packet_size, CommittedPacket, DataStream, PreparedStream, ResumableRoutes,
};
#[cfg(feature = "transport-quic")]
use crate::transport::QuicStreamManager;
#[cfg(feature = "transport-quic")]
use crate::transport::StreamStrategy;
#[cfg(feature = "transport-quic")]
use quinn::{Connection, Endpoint};

pub(crate) use unified::{Flush, RoomReservation};
pub use unified::{UnifiedReader, UnifiedWriter};

const SIZE_PROBE_PACKET_ID: u16 = 1;

#[cfg(feature = "transport-quic")]
use keepalive::flow_expiration_task;
use keepalive::{keepalive_task_with_writer, KeepaliveState};
#[cfg(feature = "transport-quic")]
use reader::quic_stream_acceptor_task;
use reader::{packet_reader_task_with_responses, PacketReaderContext};
use replay::{ConnectionLink, OfflineQueue, PublishPolicy, QueuedPublish, SessionReplay};
use tracking::{Completion, IdReservation, OutboundIds, OutcomeTracker, SharedIds, SharedOutcomes};

const DEFAULT_CONNECT_PACKET_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONNECT_AUTH_STEPS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomaticReconnectLifecycle {
    Armed,
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SubscriptionPersistence {
    Persist,
    PersistAck,
    Skip,
}

pub(crate) type StoredSubscription = (String, SubscriptionOptions, Option<u32>, CallbackId);
pub(crate) type StoredSubscriptions = Arc<Mutex<Vec<StoredSubscription>>>;
#[cfg(feature = "transport-quic")]
type SubscriptionFlows = Arc<Mutex<SubscriptionFlowRecords>>;

#[cfg(feature = "transport-quic")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SubscriptionFlowRecord {
    flow_id: Option<FlowId>,
    write: u64,
}

#[cfg(feature = "transport-quic")]
#[derive(Debug)]
struct RecordedSubscriptionFlows {
    write: u64,
    previous: Vec<(String, Option<SubscriptionFlowRecord>)>,
}

#[cfg(feature = "transport-quic")]
#[derive(Debug, Default)]
struct SubscriptionFlowRecords {
    writes: u64,
    records: HashMap<String, SubscriptionFlowRecord>,
}

#[cfg(feature = "transport-quic")]
impl SubscriptionFlowRecords {
    fn get(&self, filter: &str) -> Option<SubscriptionFlowRecord> {
        self.records.get(filter).copied()
    }

    fn record(
        &mut self,
        filters: &[TopicFilter],
        flow_id: Option<FlowId>,
    ) -> RecordedSubscriptionFlows {
        self.writes += 1;
        let record = SubscriptionFlowRecord {
            flow_id,
            write: self.writes,
        };
        RecordedSubscriptionFlows {
            write: self.writes,
            previous: filters
                .iter()
                .map(|filter| {
                    let previous = self.records.insert(filter.filter.clone(), record);
                    (filter.filter.clone(), previous)
                })
                .collect(),
        }
    }

    fn restore_refused(
        &mut self,
        recorded: &RecordedSubscriptionFlows,
        reason_codes: &[SubAckReasonCode],
    ) {
        let refused = |name: &str| {
            let mut codes = recorded
                .previous
                .iter()
                .zip(reason_codes)
                .filter(|((filter, _), _)| filter == name)
                .map(|(_, reason_code)| reason_code)
                .peekable();
            codes.peek().is_some() && codes.all(|reason_code| reason_code.granted_qos().is_none())
        };
        for (filter, previous) in &recorded.previous {
            let still_recorded = self
                .records
                .get(filter)
                .is_some_and(|record| record.write == recorded.write);
            if !still_recorded || !refused(filter) {
                continue;
            }
            match previous {
                Some(previous) => self.records.insert(filter.clone(), *previous),
                None => self.records.remove(filter),
            };
        }
    }
}

pub(crate) struct PendingSubAck {
    sender: oneshot::Sender<SubAckPacket>,
    #[cfg(feature = "transport-quic")]
    flows: Option<(SubscriptionFlows, RecordedSubscriptionFlows)>,
}

impl PendingSubAck {
    fn new(sender: oneshot::Sender<SubAckPacket>) -> Self {
        Self {
            sender,
            #[cfg(feature = "transport-quic")]
            flows: None,
        }
    }

    pub(crate) fn acknowledge(self, suback: SubAckPacket) {
        #[cfg(feature = "transport-quic")]
        if let Some((flows, recorded)) = &self.flows {
            flows.lock().restore_refused(recorded, &suback.reason_codes);
        }
        if self.sender.send(suback).is_err() {
            tracing::debug!("SUBACK arrived after its SUBSCRIBE was dropped");
        }
    }
}
pub(crate) type ConnectionEpoch = Arc<AtomicU64>;
const ACKNOWLEDGEMENT_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct ReadyPublish {
    request: PublishPacket,
    packet: PublishPacket,
    reservation: Option<IdReservation>,
    epoch: u64,
}

impl ReadyPublish {
    pub(crate) fn packet_id(&self) -> Option<u16> {
        self.packet.packet_id
    }
}

#[derive(Debug)]
pub(crate) enum StagedPublish {
    Queued(PublishHandle),
    Ready(Box<ReadyPublish>),
}

pub(crate) struct QuotaClaim {
    flow: Arc<tokio::sync::RwLock<FlowControlManager>>,
    packet_id: u16,
    generation: u64,
    settled: bool,
}

impl QuotaClaim {
    pub(crate) async fn acquire(
        flow: Arc<tokio::sync::RwLock<FlowControlManager>>,
        packet_id: u16,
    ) -> Result<Self> {
        let generation = FlowControlManager::acquire_shared_send_quota(&flow, packet_id).await?;
        Ok(Self {
            flow,
            packet_id,
            generation,
            settled: false,
        })
    }

    fn for_generation(self, generation: u64) -> Option<Self> {
        if self.generation == generation {
            Some(self)
        } else {
            self.hand_over();
            None
        }
    }

    fn hand_over(mut self) {
        self.settled = true;
    }

    async fn release(mut self) {
        self.settled = true;
        DirectClientInner::release_send_quota(&self.flow, self.packet_id).await;
    }
}

impl Drop for QuotaClaim {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let flow = Arc::clone(&self.flow);
        let packet_id = self.packet_id;
        let generation = self.generation;
        runtime.spawn(async move {
            if flow.read().await.quota_generation() == generation {
                DirectClientInner::release_send_quota(&flow, packet_id).await;
            }
        });
    }
}

pub(crate) enum Transmitted {
    Written(Written),
    Restaged(Box<ReadyPublish>),
    Flushing(PendingFlush, Delivery),
}

pub(crate) type PendingFlush =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

pub(crate) enum SubscriptionCallback {
    Restored(CallbackId),
    Plain(Arc<CallbackManager>, PublishCallback),
    Ack(Arc<AckCallbackManager>, ack::AckPublishCallback),
}

enum RegisteredCallback {
    Restored,
    Plain(Arc<CallbackManager>),
    Ack(Arc<AckCallbackManager>),
}

struct SubscribeUndo {
    callback: RegisteredCallback,
    callback_id: CallbackId,
    stored: Option<(StoredSubscriptions, Vec<String>)>,
    armed: bool,
}

impl SubscribeUndo {
    fn register(callback: SubscriptionCallback, topic_filter: &str) -> Self {
        let (callback, callback_id) = match callback {
            SubscriptionCallback::Restored(callback_id) => {
                (RegisteredCallback::Restored, callback_id)
            }
            SubscriptionCallback::Plain(callbacks, callback) => {
                let callback_id = callbacks.add(topic_filter, callback);
                (RegisteredCallback::Plain(callbacks), callback_id)
            }
            SubscriptionCallback::Ack(callbacks, callback) => {
                let callback_id = callbacks.push(topic_filter, callback);
                (RegisteredCallback::Ack(callbacks), callback_id)
            }
        };
        Self {
            callback,
            callback_id,
            stored: None,
            armed: true,
        }
    }

    fn keep(mut self) {
        self.armed = false;
        if let RegisteredCallback::Ack(callbacks) = &self.callback {
            callbacks.settle(self.callback_id);
        }
    }
}

impl Drop for SubscribeUndo {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match &self.callback {
            RegisteredCallback::Restored => {}
            RegisteredCallback::Plain(callbacks) => callbacks.unregister_callback(self.callback_id),
            RegisteredCallback::Ack(callbacks) => callbacks.unregister_callback(self.callback_id),
        }
        if let Some((stored, filters)) = &self.stored {
            stored.lock().retain(|(topic, _, _, callback_id)| {
                *callback_id != self.callback_id || !filters.contains(topic)
            });
        }
    }
}

pub(crate) struct SubscribeSent {
    written: PendingFlush,
    suback: oneshot::Receiver<SubAckPacket>,
    packet: SubscribePacket,
    undo: SubscribeUndo,
    session: Arc<tokio::sync::RwLock<SessionState>>,
}

impl SubscribeSent {
    pub(crate) fn callback_id(&self) -> CallbackId {
        self.undo.callback_id
    }

    pub(crate) async fn acknowledged(self) -> Result<Vec<(u16, QoS)>> {
        let Self {
            written,
            mut suback,
            packet,
            undo,
            session,
        } = self;
        let suback = acknowledgement(written, &mut suback).await?;
        if suback.reason_codes.is_empty() {
            return Err(MqttError::ProtocolError(
                "No results returned for subscription".to_string(),
            ));
        }

        for (filter, reason_code) in packet.filters.iter().zip(suback.reason_codes.iter()) {
            if let Some(subscription) =
                DirectClientInner::create_subscription_from_filter(filter, *reason_code)
            {
                let recorded = session
                    .write()
                    .await
                    .add_subscription(filter.filter.clone(), subscription)
                    .await;
                if let Err(e) = recorded {
                    tracing::warn!(filter = %filter.filter, error = %e, "subscription not recorded in session");
                }
            }
        }

        let granted = suback
            .reason_codes
            .iter()
            .map(|reason_code| {
                reason_code
                    .granted_qos()
                    .map(|qos| (packet.packet_id, qos))
                    .ok_or(MqttError::SubscriptionDenied(*reason_code))
            })
            .collect::<Result<Vec<_>>>()?;
        undo.keep();
        Ok(granted)
    }
}

pub(crate) struct UnsubscribeSent {
    written: PendingFlush,
    unsuback: oneshot::Receiver<UnsubAckPacket>,
    packet: UnsubscribePacket,
    session: Arc<tokio::sync::RwLock<SessionState>>,
}

impl UnsubscribeSent {
    pub(crate) async fn acknowledged(self) -> Result<()> {
        let packet_id = self.packet.packet_id;
        let mut unsuback = self.unsuback;
        let acknowledged = acknowledgement(self.written, &mut unsuback).await;

        for filter in &self.packet.filters {
            let removed = self.session.write().await.remove_subscription(filter).await;
            if let Err(e) = removed {
                tracing::warn!(filter = %filter, error = %e, "subscription not removed from session");
            }
        }

        let unsuback = acknowledged?;
        if unsuback.packet_id == packet_id {
            Ok(())
        } else {
            Err(MqttError::ProtocolError(format!(
                "UNSUBACK packet ID mismatch: expected {packet_id}, got {}",
                unsuback.packet_id
            )))
        }
    }
}

async fn acknowledgement<T>(written: PendingFlush, ack: &mut oneshot::Receiver<T>) -> Result<T> {
    if written.await.is_err() {
        return Err(MqttError::OutcomeUnknown);
    }
    match tokio::time::timeout(ACKNOWLEDGEMENT_WAIT, ack).await {
        Ok(Ok(ack)) => Ok(ack),
        Ok(Err(_)) => Err(MqttError::OutcomeUnknown),
        Err(_) => Err(MqttError::Timeout),
    }
}

enum PublishTarget {
    #[cfg(feature = "transport-quic")]
    Datagram(RoomReservation, Arc<quinn::Connection>),
    #[cfg(feature = "transport-quic")]
    Data(PreparedStream),
    Control(RoomReservation),
}

enum CommitTarget {
    #[cfg(feature = "transport-quic")]
    Data(PreparedStream),
    Control(RoomReservation),
}

impl CommitTarget {
    #[cfg(feature = "transport-quic")]
    fn flow_id(&self) -> Option<FlowId> {
        match self {
            Self::Data(prepared) => prepared.flow_id(),
            Self::Control(_) => None,
        }
    }

    fn commit_then(self, packet: &Packet, committed: impl FnOnce()) -> Result<PendingFlush> {
        match self {
            #[cfg(feature = "transport-quic")]
            Self::Data(prepared) => prepared
                .commit_then(packet, committed)
                .map(|committed| -> PendingFlush { Box::pin(committed.send()) }),
            Self::Control(room) => {
                let writer = Arc::clone(room.writer());
                let end = room.commit_then(packet, committed)?;
                Ok(Box::pin(Flush::new(&writer, end).wait()))
            }
        }
    }
}

enum CommittedPublish {
    #[cfg(feature = "transport-quic")]
    Sent,
    #[cfg(feature = "transport-quic")]
    Data(CommittedPacket),
    Control(Flush),
}

impl CommittedPublish {
    async fn flushed(self) -> Result<()> {
        match self {
            #[cfg(feature = "transport-quic")]
            Self::Sent => Ok(()),
            #[cfg(feature = "transport-quic")]
            Self::Data(committed) => committed.send().await,
            Self::Control(flush) => flush.wait().await,
        }
    }
}

pub(crate) enum Written {
    Sent(Delivery),
    InFlight(InFlight),
    Detached(PublishHandle),
}

impl Written {
    pub(crate) async fn settle(self) -> Result<PublishResult> {
        match self {
            Self::Sent(delivery) => Ok(PublishResult::Sent(delivery)),
            Self::InFlight(in_flight) => in_flight.settle().await,
            Self::Detached(handle) => Ok(PublishResult::Queued(handle)),
        }
    }

    pub(crate) fn into_handle(self) -> PublishHandle {
        match self {
            Self::Sent(delivery) => PublishHandle::resolved(PublishOutcome::Delivered(delivery)),
            Self::InFlight(in_flight) => in_flight.handle,
            Self::Detached(handle) => handle,
        }
    }
}

pub(crate) struct InFlight {
    handle: PublishHandle,
    link: watch::Receiver<bool>,
}

impl InFlight {
    pub(crate) async fn settle(self) -> Result<PublishResult> {
        let Self { handle, mut link } = self;
        let outcome = handle.clone().outcome();
        tokio::select! {
            biased;
            outcome = outcome => match outcome {
                PublishOutcome::Delivered(delivery) => Ok(PublishResult::Sent(delivery)),
                PublishOutcome::Rejected(PublishRejection::Refused(reason_code)) => {
                    Err(MqttError::PublishFailed(reason_code))
                }
                PublishOutcome::Rejected(_) | PublishOutcome::Indeterminate(_) => {
                    Ok(PublishResult::Queued(handle))
                }
            },
            _ = link.wait_for(|alive| !*alive) => {
                tracing::debug!("Connection ended before the acknowledgement; publish stays in flight");
                Ok(PublishResult::Queued(handle))
            }
            () = tokio::time::sleep(ACKNOWLEDGEMENT_WAIT) => {
                tracing::debug!("Acknowledgement not received in time; publish stays in flight");
                Ok(PublishResult::Queued(handle))
            }
        }
    }
}

pub struct SessionStateOwner {
    client_id: String,
    pub resumed: bool,
}

pub struct DirectClientInner {
    pub writer: Option<Arc<UnifiedWriter>>,
    #[cfg(feature = "transport-quic")]
    pub quic_connection: Option<Arc<Connection>>,
    #[cfg(feature = "transport-quic")]
    pub quic_endpoint: Option<Endpoint>,
    #[cfg(feature = "transport-quic")]
    pub stream_strategy: Option<StreamStrategy>,
    #[cfg(feature = "transport-quic")]
    pub quic_datagrams_enabled: bool,
    #[cfg(feature = "transport-quic")]
    pub quic_stream_manager: Option<Arc<QuicStreamManager>>,
    #[cfg(feature = "transport-quic")]
    quic_resumable_routes: Option<ResumableRoutes>,
    #[cfg(feature = "transport-quic")]
    quic_subscription_flows: SubscriptionFlows,
    pub session: Arc<tokio::sync::RwLock<SessionState>>,
    pub session_state_owner: SessionStateOwner,
    pub connected: Arc<AtomicBool>,
    last_disconnect_reason: Arc<Mutex<Option<DisconnectReason>>>,
    pub connection_event_callbacks:
        Arc<tokio::sync::RwLock<Vec<crate::client::ConnectionEventCallback>>>,
    pub connection_epoch: ConnectionEpoch,
    pub callback_manager: Arc<CallbackManager>,
    /// Registry of `subscribe_with_ack` callbacks (single-owner, token-bearing).
    pub ack_callbacks: Arc<AckCallbackManager>,
    /// Connection-stable writer of deferred acknowledgements. Outlives reconnects.
    pub ack_dispatcher: Arc<AckDispatcher>,
    pub packet_reader_handle: Option<JoinHandle<()>>,
    pub keepalive_handle: Option<JoinHandle<()>>,
    #[cfg(feature = "transport-quic")]
    pub quic_stream_acceptor_handle: Option<JoinHandle<()>>,
    #[cfg(feature = "transport-quic")]
    pub flow_expiration_handle: Option<JoinHandle<()>>,
    pub options: ConnectOptions,
    pub packet_id_generator: PacketIdGenerator,
    pub pending_subacks: Arc<Mutex<HashMap<u16, PendingSubAck>>>,
    pub pending_unsubacks: Arc<Mutex<HashMap<u16, oneshot::Sender<UnsubAckPacket>>>>,
    pub reconnect_attempt: u32,
    pub(crate) reconnection: Option<crate::client::state::Reconnection>,
    /// Raised by each connect: a reconnection started for an earlier one stops
    pub(crate) connects: u64,
    pub automatic_reconnect_lifecycle: AutomaticReconnectLifecycle,
    pub server_redirect: Option<String>,
    pub queued_messages: Arc<Mutex<OfflineQueue>>,
    outbound_ids: SharedIds,
    publish_outcomes: SharedOutcomes,
    outbound_transfer: Arc<tokio::sync::Mutex<()>>,
    connection_alive: Option<Arc<watch::Sender<bool>>>,
    send_flow: Arc<tokio::sync::RwLock<FlowControlManager>>,
    pub stored_subscriptions: StoredSubscriptions,
    pub stored_ack_subscriptions: StoredSubscriptions,
    pub queue_on_disconnect: bool,
    pub server_max_qos: Arc<Mutex<Option<u8>>>,
    pub server_retain_available: Arc<AtomicBool>,
    pub auth_handler: Option<Arc<dyn AuthHandler>>,
    pub auth_method: Option<String>,
    pub keepalive_state: Arc<Mutex<KeepaliveState>>,
    pub negotiated_keep_alive_secs: AtomicU64,
    server_capabilities: outbound::ServerCapabilities,
    #[cfg(feature = "transport-quic")]
    pub cached_quic_client_config: Option<quinn::ClientConfig>,
    #[cfg(feature = "transport-quic")]
    pub zero_rtt_accepted: bool,
    pub(crate) disconnect_requests: Arc<DisconnectRequests>,
}

#[derive(Clone, Copy, Default)]
struct PendingDisconnects {
    all: usize,
    graceful: usize,
    carried_out: DisconnectsCarriedOut,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DisconnectsCarriedOut {
    all: u64,
    graceful: u64,
}

impl DisconnectsCarriedOut {
    fn ending_since(self, earlier: Self) -> Option<CancelledConnectEnding> {
        if self.graceful > earlier.graceful {
            Some(CancelledConnectEnding::SayGoodbye)
        } else if self.all > earlier.all {
            Some(CancelledConnectEnding::Close)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelledConnectEnding {
    SayGoodbye,
    Close,
    Abandon,
}

pub(crate) struct DisconnectRequests {
    waiting: watch::Sender<PendingDisconnects>,
    stopped_connect: std::sync::atomic::AtomicBool,
}

impl DisconnectRequests {
    fn new() -> Self {
        Self {
            waiting: watch::channel(PendingDisconnects::default()).0,
            stopped_connect: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn stopped_the_last_connect(&self) -> bool {
        self.stopped_connect
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn record_connect_outcome(&self, stopped: bool) {
        self.stopped_connect
            .store(stopped, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn begin(self: &Arc<Self>) -> DisconnectRequest {
        self.start(true)
    }

    pub(crate) fn begin_abnormal(self: &Arc<Self>) -> DisconnectRequest {
        self.start(false)
    }

    fn start(self: &Arc<Self>, graceful: bool) -> DisconnectRequest {
        self.waiting.send_modify(|pending| {
            pending.all += 1;
            pending.graceful += usize::from(graceful);
        });
        DisconnectRequest {
            requests: Arc::clone(self),
            graceful,
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.waiting.borrow().all > 0
    }

    fn carried_out(&self) -> DisconnectsCarriedOut {
        self.waiting.borrow().carried_out
    }

    async fn requested(&self) {
        self.requested_graceful().await;
    }

    async fn requested_graceful(&self) -> bool {
        let mut waiting = self.waiting.subscribe();
        loop {
            let pending = *waiting.borrow_and_update();
            if pending.all > 0 {
                return pending.graceful > 0;
            }
            if waiting.changed().await.is_err() {
                return true;
            }
        }
    }
}

pub(crate) struct DisconnectRequest {
    requests: Arc<DisconnectRequests>,
    graceful: bool,
}

impl DisconnectRequest {
    pub(crate) fn carry_out(self) {
        self.requests.waiting.send_modify(|pending| {
            pending.carried_out.all += 1;
            pending.carried_out.graceful += u64::from(self.graceful);
        });
    }
}

impl Drop for DisconnectRequest {
    fn drop(&mut self) {
        self.requests.waiting.send_modify(|pending| {
            pending.all -= 1;
            pending.graceful -= usize::from(self.graceful);
        });
    }
}

impl DirectClientInner {
    pub fn new(options: ConnectOptions) -> Self {
        let session_state = SessionState::new(
            options.client_id.clone(),
            options.session_config.clone(),
            options.clean_start,
        );
        let send_flow = Arc::clone(session_state.flow_control());
        let session_state_client_id = options.client_id.clone();
        let session = Arc::new(tokio::sync::RwLock::new(session_state));

        let queue_on_disconnect = !options.clean_start;
        let auth_method = options.properties.authentication_method.clone();
        let initial_keep_alive_secs = options.keep_alive.as_secs();
        let ack_dispatcher = Arc::new(AckDispatcher::new(Arc::clone(&session)));
        let ack_callbacks = Arc::new(AckCallbackManager::new());

        Self {
            writer: None,
            #[cfg(feature = "transport-quic")]
            quic_connection: None,
            #[cfg(feature = "transport-quic")]
            quic_endpoint: None,
            #[cfg(feature = "transport-quic")]
            stream_strategy: None,
            #[cfg(feature = "transport-quic")]
            quic_datagrams_enabled: false,
            #[cfg(feature = "transport-quic")]
            quic_stream_manager: None,
            #[cfg(feature = "transport-quic")]
            quic_resumable_routes: None,
            #[cfg(feature = "transport-quic")]
            quic_subscription_flows: Arc::new(Mutex::new(SubscriptionFlowRecords::default())),
            session,
            session_state_owner: SessionStateOwner {
                client_id: session_state_client_id,
                resumed: false,
            },
            connected: Arc::new(AtomicBool::new(false)),
            last_disconnect_reason: Arc::new(Mutex::new(None)),
            connection_event_callbacks: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            connection_epoch: Arc::new(AtomicU64::new(0)),
            callback_manager: Arc::new(CallbackManager::new()),
            ack_callbacks,
            ack_dispatcher,
            packet_reader_handle: None,
            keepalive_handle: None,
            #[cfg(feature = "transport-quic")]
            quic_stream_acceptor_handle: None,
            #[cfg(feature = "transport-quic")]
            flow_expiration_handle: None,
            options,
            packet_id_generator: PacketIdGenerator::new(),
            pending_subacks: Arc::new(Mutex::new(HashMap::new())),
            pending_unsubacks: Arc::new(Mutex::new(HashMap::new())),
            reconnect_attempt: 0,
            reconnection: None,
            connects: 0,
            automatic_reconnect_lifecycle: AutomaticReconnectLifecycle::Armed,
            server_redirect: None,
            queued_messages: Arc::new(Mutex::new(OfflineQueue::default())),
            outbound_ids: Arc::new(Mutex::new(OutboundIds::default())),
            publish_outcomes: Arc::new(Mutex::new(OutcomeTracker::default())),
            outbound_transfer: Arc::new(tokio::sync::Mutex::new(())),
            connection_alive: None,
            send_flow,
            stored_subscriptions: Arc::new(Mutex::new(Vec::new())),
            stored_ack_subscriptions: Arc::new(Mutex::new(Vec::new())),
            queue_on_disconnect,
            server_max_qos: Arc::new(Mutex::new(None)),
            server_retain_available: Arc::new(AtomicBool::new(true)),
            auth_handler: None,
            auth_method,
            keepalive_state: Arc::new(Mutex::new(KeepaliveState::default())),
            negotiated_keep_alive_secs: AtomicU64::new(initial_keep_alive_secs),
            server_capabilities: outbound::ServerCapabilities::default(),
            #[cfg(feature = "transport-quic")]
            cached_quic_client_config: None,
            #[cfg(feature = "transport-quic")]
            zero_rtt_accepted: false,
            disconnect_requests: Arc::new(DisconnectRequests::new()),
        }
    }

    async fn unless_disconnecting<T>(
        &self,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::select! {
            biased;
            result = operation => result,
            () = self.disconnect_requests.requested() => Err(MqttError::NotConnected),
        }
    }

    pub fn set_auth_handler(&mut self, handler: impl AuthHandler + 'static) {
        self.auth_handler = Some(Arc::new(handler));
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub(crate) fn forget_disconnect_reason(&self) -> Option<DisconnectReason> {
        self.last_disconnect_reason.lock().take()
    }

    pub(crate) fn restore_disconnect_reason(&self, reason: Option<DisconnectReason>) {
        *self.last_disconnect_reason.lock() = reason;
    }

    pub(crate) fn ended_by_server_disconnect(&self) -> Option<MqttError> {
        match *self.last_disconnect_reason.lock() {
            Some(DisconnectReason::ServerDisconnect(reason_code)) => {
                Some(MqttError::ServerDisconnect(reason_code))
            }
            _ => None,
        }
    }

    #[cfg(feature = "broker")]
    pub(crate) fn subscription_identifiers_available(&self) -> bool {
        self.server_capabilities.subscription_identifiers()
    }

    #[cfg(feature = "broker")]
    pub(crate) async fn pubrels_awaiting_pubcomp(&self) -> Vec<u16> {
        self.session.read().await.get_unacked_pubrels()
    }

    pub fn negotiated_keep_alive(&self) -> Duration {
        Duration::from_secs(self.negotiated_keep_alive_secs.load(Ordering::Relaxed))
    }

    fn configured_keep_alive_u16(&self) -> u16 {
        let requested = self.options.keep_alive.as_secs();
        u16::try_from(requested).unwrap_or_else(|_| {
            tracing::warn!(
                "Configured keep-alive {}s exceeds the u16 wire range; clamping to {}s",
                requested,
                u16::MAX,
            );
            u16::MAX
        })
    }

    fn apply_negotiated_keep_alive(&self, server_value: Option<u16>) {
        let effective = server_value.map_or_else(
            || self.configured_keep_alive_u16(),
            |v| {
                tracing::debug!(
                    "Server overrode keep-alive: requested={}s, negotiated={}s",
                    self.options.keep_alive.as_secs(),
                    v,
                );
                v
            },
        );
        self.negotiated_keep_alive_secs
            .store(u64::from(effective), Ordering::Relaxed);
    }

    pub fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::SeqCst);
    }

    pub(crate) fn advance_connection_epoch(&self) -> u64 {
        self.connection_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    async fn reset_connection_runtime(&mut self, reason: &[u8]) {
        tracing::debug!(
            reason = %String::from_utf8_lossy(reason),
            "resetting connection runtime"
        );
        self.set_connected(false);
        if let Some(alive) = self.connection_alive.take() {
            alive.send_replace(false);
        }
        drop(self.outbound_transfer.lock().await);
        self.stop_background_tasks().await;
        self.keepalive_state.lock().reset();
        self.pending_subacks.lock().clear();
        self.pending_unsubacks.lock().clear();

        #[cfg(feature = "transport-quic")]
        if let Some(manager) = self.quic_stream_manager.take() {
            self.quic_resumable_routes = Some(manager.resumable_routes());
            manager.close_all_streams();
        }

        if let Some(writer) = self.writer.take() {
            writer.discard();
        }
        self.ack_dispatcher.clear_writer().await;

        #[cfg(feature = "transport-quic")]
        if let Some(conn) = self.quic_connection.take() {
            conn.close(
                quinn::VarInt::from_u32(mqtt5_protocol::QuicConnectionCode::NoError.code()),
                reason,
            );
        }
        #[cfg(feature = "transport-quic")]
        if let Some(endpoint) = self.quic_endpoint.take() {
            tokio::spawn(async move {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(2), endpoint.wait_idle())
                        .await;
            });
        }
        #[cfg(feature = "transport-quic")]
        {
            self.stream_strategy = None;
            self.quic_datagrams_enabled = false;
        }
    }

    pub fn is_queue_on_disconnect(&self) -> bool {
        self.queue_on_disconnect
    }

    pub fn set_queue_on_disconnect(&mut self, enabled: bool) {
        self.queue_on_disconnect = enabled;
    }
}

impl DirectClientInner {
    async fn handle_connect_auth(
        &self,
        auth: AuthPacket,
        transport: &mut TransportType,
        between_packets: &mut bool,
    ) -> Result<()> {
        tracing::debug!("CLIENT: Got AUTH with reason code: {:?}", auth.reason_code);

        match auth.reason_code {
            ReasonCode::ContinueAuthentication => {
                let method = reader::server_auth_method(&auth, self.auth_method.as_deref())?;
                let handler = self
                    .auth_handler
                    .as_ref()
                    .ok_or(MqttError::AuthenticationFailed)?;
                let auth_data = auth.authentication_data();

                let response = handler.handle_challenge(&method, auth_data).await?;

                match response {
                    AuthResponse::Continue(data) => {
                        let auth_packet = AuthPacket::continue_authentication(method, Some(data))?;
                        *between_packets = false;
                        self.within_packet_limit(transport.write_packet(Packet::Auth(auth_packet)))
                            .await?;
                        *between_packets = true;
                    }
                    AuthResponse::Success => {
                        tracing::debug!(
                            "CLIENT: Auth handler indicated success, waiting for server response"
                        );
                    }
                    AuthResponse::Abort(reason) => {
                        tracing::warn!("CLIENT: Auth aborted: {}", reason);
                        return Err(MqttError::AuthenticationFailed);
                    }
                }
            }
            ReasonCode::ReAuthenticate => {
                return Err(MqttError::ProtocolError(
                    "server sent AUTH with reason code Re-authenticate (0x19)".to_string(),
                ));
            }
            ReasonCode::Success => {
                reader::server_auth_method(&auth, self.auth_method.as_deref())?;
                tracing::debug!("CLIENT: AUTH success, waiting for CONNACK");
            }
            _ => {
                tracing::warn!(
                    "CLIENT: AUTH failed with reason code: {:?}",
                    auth.reason_code
                );
                return Err(MqttError::AuthenticationFailed);
            }
        }
        Ok(())
    }

    async fn within_packet_limit<T>(
        &self,
        step: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let limit = self
            .options
            .connect_packet_timeout
            .unwrap_or(DEFAULT_CONNECT_PACKET_TIMEOUT);
        tokio::time::timeout(limit, step)
            .await
            .map_err(|_| MqttError::Timeout)?
    }

    async fn verify_connack_authentication(
        &self,
        connack: &crate::packet::connack::ConnAckPacket,
    ) -> Result<()> {
        let (Some(method), Some(handler)) = (self.auth_method.as_ref(), self.auth_handler.as_ref())
        else {
            return Ok(());
        };
        let response = handler
            .complete_authentication(method, connack.properties.get_authentication_data())
            .await?;
        match response {
            AuthResponse::Abort(reason) => {
                tracing::warn!("CLIENT: Authentication not completed by server: {}", reason);
                Err(MqttError::AuthenticationFailed)
            }
            AuthResponse::Continue(_) => Err(MqttError::ProtocolError(
                "auth handler asked to continue after CONNACK".to_string(),
            )),
            AuthResponse::Success => Ok(()),
        }
    }

    async fn wait_for_connack(
        &self,
        transport: &mut TransportType,
        between_packets: &mut bool,
    ) -> Result<crate::packet::connack::ConnAckPacket> {
        let mut auth_steps = 0;
        loop {
            let packet = self
                .within_packet_limit(transport.read_packet(self.options.protocol_version.as_u8()))
                .await?;

            match packet {
                Packet::Auth(auth) => {
                    if auth_steps == MAX_CONNECT_AUTH_STEPS {
                        return Err(MqttError::ProtocolError(
                            "Too many AUTH packets before CONNACK".to_string(),
                        ));
                    }
                    auth_steps += 1;
                    self.handle_connect_auth(auth, transport, between_packets)
                        .await?;
                }
                Packet::ConnAck(connack) => {
                    tracing::debug!(
                        "CLIENT: Got CONNACK with reason code: {:?}",
                        connack.reason_code
                    );
                    if connack.reason_code == ReasonCode::Success {
                        self.verify_connack_authentication(&connack).await?;
                    }
                    return Ok(connack);
                }
                _ => {
                    return Err(MqttError::ProtocolError(
                        "Expected CONNACK or AUTH".to_string(),
                    ));
                }
            }
        }
    }

    async fn exchange_connect(
        &self,
        transport: &mut TransportType,
        between_packets: &mut bool,
    ) -> Result<crate::packet::connack::ConnAckPacket> {
        let connect_packet = self.sendable_connect_packet().await?;

        self.within_packet_limit(transport.write_packet(connect_packet))
            .await?;
        *between_packets = true;

        tracing::debug!("CLIENT: Waiting for CONNACK or AUTH");

        self.wait_for_connack(transport, between_packets).await
    }

    async fn exchange_connect_unless_disconnected(
        &self,
        mut transport: TransportType,
    ) -> std::result::Result<
        Result<(crate::packet::connack::ConnAckPacket, TransportType)>,
        MqttError,
    > {
        let mut between_packets = false;
        let exchanged = tokio::select! {
            connack = self.exchange_connect(&mut transport, &mut between_packets) => Ok(connack),
            graceful = self.disconnect_requests.requested_graceful() => Err(graceful),
        };
        match exchanged {
            Ok(connack) => Ok(connack.map(|connack| (connack, transport))),
            Err(graceful) => {
                let ending = match (between_packets, graceful) {
                    (false, _) => CancelledConnectEnding::Abandon,
                    (true, true) => CancelledConnectEnding::SayGoodbye,
                    (true, false) => CancelledConnectEnding::Close,
                };
                Err(self.close_cancelled_connect(transport, ending).await)
            }
        }
    }

    async fn close_cancelled_connect(
        &self,
        transport: TransportType,
        ending: CancelledConnectEnding,
    ) -> MqttError {
        tracing::debug!(
            ?ending,
            "CLIENT: Disconnect requested while waiting for CONNACK"
        );
        let farewell = (ending == CancelledConnectEnding::SayGoodbye).then(|| {
            Packet::Disconnect(crate::packet::disconnect::DisconnectPacket::new(
                ReasonCode::Success,
            ))
        });
        match transport {
            #[cfg(feature = "transport-quic")]
            TransportType::Quic(quic) => match (*quic).into_split() {
                Ok(split) => {
                    if ending == CancelledConnectEnding::Abandon {
                        split
                            .connection
                            .close(0u32.into(), b"connect cancelled mid-packet");
                    } else {
                        let writer =
                            UnifiedWriter::quic_control(split.send, Arc::new(split.connection));
                        if let Err(e) = self.within_packet_limit(writer.close(farewell)).await {
                            tracing::debug!("Failed to close a cancelled QUIC connect: {e}");
                        }
                    }
                    let endpoint = split.endpoint;
                    tokio::spawn(async move {
                        if tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            endpoint.wait_idle(),
                        )
                        .await
                        .is_err()
                        {
                            tracing::debug!("QUIC endpoint of a cancelled connect not idle in 2 s");
                        }
                    });
                }
                Err(e) => tracing::debug!("Failed to split a cancelled QUIC connect: {e}"),
            },
            other if ending == CancelledConnectEnding::Abandon => drop(other),
            mut other => {
                if let Some(disconnect) = farewell {
                    if let Err(e) = self
                        .within_packet_limit(other.write_packet(disconnect))
                        .await
                    {
                        tracing::debug!("Failed to send DISCONNECT for a cancelled connect: {e}");
                    }
                }
                if let Err(e) = self
                    .within_packet_limit(crate::Transport::close(&mut other))
                    .await
                {
                    tracing::debug!("Failed to close a cancelled connect: {e}");
                }
            }
        }
        MqttError::ConnectionError(
            "disconnect was called while the connection was being opened".to_string(),
        )
    }

    #[cfg(test)]
    async fn connect(&mut self, transport: TransportType) -> Result<ConnectResult> {
        let carried_out = self.prepare_connect().await;
        let exchanged = self.exchange_connect_unless_disconnected(transport).await;
        self.finish_connect(exchanged, carried_out).await
    }

    pub(crate) async fn connect_readable(
        mut state: tokio::sync::OwnedRwLockWriteGuard<Self>,
        transport: TransportType,
    ) -> (
        tokio::sync::OwnedRwLockWriteGuard<Self>,
        Result<ConnectResult>,
    ) {
        let carried_out = state.prepare_connect().await;
        let lock = Arc::clone(tokio::sync::OwnedRwLockWriteGuard::rwlock(&state));
        let waiting = state.downgrade();
        let exchanged = waiting
            .exchange_connect_unless_disconnected(transport)
            .await;
        drop(waiting);
        let mut state = lock.write_owned().await;
        let connected = state.finish_connect(exchanged, carried_out).await;
        (state, connected)
    }

    async fn prepare_connect(&mut self) -> DisconnectsCarriedOut {
        self.reset_connection_runtime(b"reconnect").await;
        self.disconnect_requests.record_connect_outcome(false);
        self.disconnect_requests.carried_out()
    }

    async fn finish_connect(
        &mut self,
        exchanged: std::result::Result<
            Result<(crate::packet::connack::ConnAckPacket, TransportType)>,
            MqttError,
        >,
        carried_out_before: DisconnectsCarriedOut,
    ) -> Result<ConnectResult> {
        let (connack, mut transport) = match exchanged {
            Ok(exchanged) => exchanged?,
            Err(stopped) => {
                self.disconnect_requests.record_connect_outcome(true);
                return Err(stopped);
            }
        };

        if connack.reason_code == ReasonCode::UseAnotherServer
            || connack.reason_code == ReasonCode::ServerMoved
        {
            self.server_redirect = connack.properties.get_server_reference().map(String::from);
            return Err(MqttError::ConnectionRefused(connack.reason_code));
        }

        if connack.reason_code != ReasonCode::Success {
            return Err(MqttError::ConnectionRefused(connack.reason_code));
        }

        if let Some(ending) = self
            .disconnect_requests
            .carried_out()
            .ending_since(carried_out_before)
        {
            self.disconnect_requests.record_connect_outcome(true);
            return Err(self.close_cancelled_connect(transport, ending).await);
        }

        if connack.session_present && !self.holds_session_state() {
            return Err(self.reject_unexpected_session_present(&mut transport).await);
        }

        let receive_maximum = self.apply_server_capabilities(&connack).await?;
        self.apply_negotiated_capabilities(&connack).await;
        let replay_items = self.session.read().await.outbound_replay();
        let replay_slots = self.reset_send_quota(receive_maximum, &replay_items).await;

        let (reader, writer) = self.split_connected_transport(transport)?;

        let reader = reader.with_maximum_packet_size(self.options.properties.maximum_packet_size);
        let connection_epoch = self.advance_connection_epoch();
        let writer_arc = Arc::new(writer);
        self.ack_dispatcher
            .set_writer(Arc::clone(&writer_arc))
            .await;
        let replay_writer = Arc::downgrade(&writer_arc);
        self.writer = Some(writer_arc);
        self.connection_alive = Some(Arc::new(watch::channel(true).0));
        self.restore_disconnect_reason(None);
        self.set_connected(true);

        tracing::debug!("Starting background tasks (packet reader and keepalive)");
        self.start_background_tasks(reader, connection_epoch)?;
        tracing::debug!("Background tasks started successfully");

        if let Some(slots) = replay_slots {
            tokio::spawn(
                self.session_replay(replay_items, slots, replay_writer, connection_epoch)
                    .run(),
            );
        }

        Ok(ConnectResult {
            session_present: connack.session_present,
        })
    }

    fn split_connected_transport(
        &mut self,
        transport: TransportType,
    ) -> Result<(UnifiedReader, UnifiedWriter)> {
        let protocol_version = self.options.protocol_version.as_u8();
        let split = match transport {
            TransportType::Tcp(tcp) => {
                let (r, w) = tcp.into_split()?;
                (
                    UnifiedReader::tcp(r, protocol_version),
                    UnifiedWriter::tcp(w),
                )
            }
            TransportType::Tls(tls) => {
                let (r, w) = (*tls).into_split()?;
                (
                    UnifiedReader::tls(r, protocol_version),
                    UnifiedWriter::tls(w),
                )
            }
            #[cfg(feature = "transport-websocket")]
            TransportType::WebSocket(ws) => {
                let (r, w) = (*ws).into_split()?;
                (
                    UnifiedReader::websocket(r, protocol_version),
                    UnifiedWriter::websocket(w),
                )
            }
            #[cfg(feature = "transport-quic")]
            TransportType::Quic(quic) => {
                let split = (*quic).into_split()?;
                let conn_arc = Arc::new(split.connection);
                self.quic_connection = Some(conn_arc.clone());
                self.quic_endpoint = Some(split.endpoint);
                self.stream_strategy = Some(split.strategy);
                self.quic_datagrams_enabled = split.datagrams_enabled;
                self.zero_rtt_accepted = split.zero_rtt_accepted;
                self.cached_quic_client_config = split.client_config;
                let effective_flow_headers =
                    split.flow_headers_enabled && split.negotiated_mqtt_next;
                let manager = QuicStreamManager::new(Arc::clone(&conn_arc), split.strategy)
                    .with_flow_headers(effective_flow_headers)
                    .with_flow_expire_interval(split.flow_expire_interval)
                    .with_flow_flags(split.flow_flags)
                    .with_resumable_routes(self.quic_resumable_routes.take());
                let control = UnifiedWriter::quic_control(split.send, conn_arc);
                self.quic_stream_manager = Some(Arc::new(manager));
                (UnifiedReader::quic(split.recv, protocol_version), control)
            }
        };
        Ok(split)
    }

    fn session_replay(
        &self,
        items: Vec<OutboundReplay>,
        slots: Arc<tokio::sync::Semaphore>,
        writer: std::sync::Weak<UnifiedWriter>,
        epoch: u64,
    ) -> SessionReplay {
        SessionReplay {
            items,
            slots,
            session: Arc::clone(&self.session),
            writer,
            queued: Arc::clone(&self.queued_messages),
            policy: self.publish_policy(),
            outcomes: Arc::clone(&self.publish_outcomes),
            ids: Arc::clone(&self.outbound_ids),
            link: ConnectionLink {
                epoch,
                current_epoch: Arc::clone(&self.connection_epoch),
                connected: Arc::clone(&self.connected),
                transfer: Arc::clone(&self.outbound_transfer),
                alive: self
                    .connection_alive
                    .as_ref()
                    .map_or_else(|| watch::channel(false).1, |alive| alive.subscribe()),
            },
        }
    }

    fn holds_session_state(&self) -> bool {
        !self.options.clean_start
            && (self.connection_epoch.load(Ordering::SeqCst) > 0
                || self.options.resume_existing_session)
    }

    async fn apply_server_capabilities(
        &mut self,
        connack: &crate::packet::connack::ConnAckPacket,
    ) -> Result<u16> {
        let sent_client_id = self.session.read().await.client_id().to_string();
        self.session_state_owner.resumed =
            connack.session_present && sent_client_id == self.session_state_owner.client_id;
        if !self.session_state_owner.resumed {
            self.discard_session_state().await;
            #[cfg(feature = "transport-quic")]
            self.forget_quic_subscription_flows();
        }
        self.adopt_assigned_client_identifier(connack).await;
        self.session_state_owner.client_id = self.session.read().await.client_id().to_string();

        if let Some(max_qos) = connack.properties.get_maximum_qos() {
            *self.server_max_qos.lock() = Some(max_qos);
            tracing::debug!("Server maximum QoS: {}", max_qos);
        } else {
            *self.server_max_qos.lock() = None;
        }
        self.server_retain_available.store(
            !matches!(
                connack.properties.get(PropertyId::RetainAvailable),
                Some(PropertyValue::Byte(0))
            ),
            Ordering::SeqCst,
        );

        self.apply_negotiated_keep_alive(connack.properties.get_server_keep_alive());

        self.apply_negotiated_packet_sizes(connack).await
    }

    async fn reject_unexpected_session_present(&self, transport: &mut TransportType) -> MqttError {
        tracing::warn!(
            "CONNACK reported Session Present=1 but the client holds no session state; closing the connection"
        );
        let disconnect = crate::packet::disconnect::DisconnectPacket {
            reason_code: ReasonCode::ProtocolError,
            properties: Properties::default(),
        };
        if let Err(e) = self
            .within_packet_limit(transport.write_packet(Packet::Disconnect(disconnect)))
            .await
        {
            tracing::debug!("Failed to send DISCONNECT for unexpected Session Present: {e}");
        }
        MqttError::ProtocolError(
            "CONNACK Session Present=1 but the client holds no session state".to_string(),
        )
    }

    async fn discard_session_state(&self) {
        let session = self.session.write().await;
        self.ack_dispatcher.discard_pending();
        let unacknowledged = session.outbound_replay();
        session.discard_outbound_state();
        self.requeue_lost_session(unacknowledged);
        session.flow_control().read().await.clear_inbound().await;
        if session.clear_all_inbound_state().await {
            if self.options.deferred_ack {
                tracing::warn!(
                    "Reconnected with session_present=0; cleared stale inbound QoS 2 \
                     de-duplication state. Any outstanding AckTokens are now stale because the \
                     broker no longer holds the session that delivered their messages."
                );
            } else {
                tracing::debug!(
                    "Reconnected with session_present=0; cleared stale inbound QoS 2 de-duplication state"
                );
            }
        }
    }

    fn requeue_lost_session(&self, unacknowledged: Vec<OutboundReplay>) {
        self.outbound_ids.lock().release_quarantine();
        let resume_requested = !self.options.clean_start;
        let lost = if resume_requested {
            IndeterminateReason::SessionLost
        } else {
            IndeterminateReason::SessionDiscarded
        };
        let mut outcomes = self.publish_outcomes.lock();
        let mut resend = Vec::new();
        for item in unacknowledged {
            let (packet_id, requeue) = match item {
                OutboundReplay::Publish(publish) => {
                    let requeue = publish.qos == QoS::AtLeastOnce && resume_requested;
                    (publish.packet_id, requeue.then_some(publish))
                }
                OutboundReplay::PubRel(packet_id) => {
                    if let Some(completion) = outcomes.take(packet_id) {
                        tracing::debug!(
                            packet_id,
                            "Session not resumed after PUBREC; the server owns the message"
                        );
                        completion.delivered(Delivery::ExactlyOnce { packet_id });
                    }
                    continue;
                }
            };
            let Some(packet_id) = packet_id else {
                continue;
            };
            let completion = outcomes.take(packet_id);
            let reservation = requeue
                .as_ref()
                .and_then(|_| IdReservation::claim(&self.outbound_ids, packet_id));
            if let (Some(publish), Some(reservation)) = (requeue, reservation) {
                tracing::debug!(
                    packet_id,
                    "Session not resumed; unacknowledged QoS 1 PUBLISH re-queued"
                );
                let completion = completion.map(|mut completion| {
                    completion.mark_resent();
                    completion
                });
                resend.push(QueuedPublish::new(
                    PublishPacket {
                        dup: false,
                        ..publish
                    },
                    reservation,
                    completion,
                ));
            } else if let Some(completion) = completion {
                tracing::warn!(
                    packet_id,
                    ?lost,
                    "Session not resumed; unacknowledged outbound exchange dropped"
                );
                completion.indeterminate(lost);
            }
        }
        outcomes.abandon_all(lost);
        drop(outcomes);
        self.queued_messages.lock().push_front_in_order(resend);
    }

    async fn adopt_assigned_client_identifier(
        &mut self,
        connack: &crate::packet::connack::ConnAckPacket,
    ) {
        if let Some(PropertyValue::Utf8String(assigned)) =
            connack.properties.get(PropertyId::AssignedClientIdentifier)
        {
            tracing::debug!(client_id = %assigned, "Adopting server assigned client identifier");
            self.session.write().await.set_client_id(assigned.clone());
            self.options.client_id.clone_from(assigned);
        }
    }

    async fn reset_send_quota(
        &self,
        receive_maximum: u16,
        replay_items: &[OutboundReplay],
    ) -> Option<Arc<tokio::sync::Semaphore>> {
        let retained_in_flight: Vec<u16> = replay_items
            .iter()
            .filter_map(|item| match item {
                OutboundReplay::PubRel(packet_id) => Some(*packet_id),
                OutboundReplay::Publish(_) => None,
            })
            .collect();
        let replay = !replay_items.is_empty() || !self.queued_messages.lock().is_empty();
        let flow = Arc::clone(self.session.read().await.flow_control());
        let mut flow = flow.write().await;
        flow.reset_for_connection(receive_maximum, &retained_in_flight, replay)
    }

    fn publish_policy(&self) -> PublishPolicy {
        PublishPolicy {
            maximum_qos: *self.server_max_qos.lock(),
            retain_available: self.server_retain_available.load(Ordering::SeqCst),
        }
    }

    async fn apply_negotiated_packet_sizes(
        &self,
        connack: &crate::packet::connack::ConnAckPacket,
    ) -> Result<u16> {
        let session = self.session.write().await;

        let receive_maximum = match connack.properties.get_receive_maximum() {
            Some(0) => {
                return Err(MqttError::ProtocolError(
                    "server advertised a Receive Maximum of 0".to_string(),
                ));
            }
            Some(server_receive_maximum) => {
                tracing::debug!("Server Receive Maximum: {}", server_receive_maximum);
                server_receive_maximum
            }
            None => 65535,
        };

        if let Some(receive_maximum) = self.options.properties.receive_maximum {
            session.set_inbound_receive_maximum(receive_maximum).await;
        }

        if let Some(max_packet_size) = self.options.properties.maximum_packet_size {
            session
                .set_client_maximum_packet_size(max_packet_size)
                .await;
        }

        match connack.properties.get_maximum_packet_size() {
            Some(server_max_packet_size) => {
                session
                    .set_server_maximum_packet_size(server_max_packet_size)
                    .await;
                tracing::debug!("Server maximum packet size: {}", server_max_packet_size);
            }
            None => session.reset_server_maximum_packet_size().await,
        }

        Ok(receive_maximum)
    }

    async fn apply_negotiated_capabilities(
        &mut self,
        connack: &crate::packet::connack::ConnAckPacket,
    ) {
        self.server_capabilities = outbound::ServerCapabilities::from_connack(connack);
        self.session
            .read()
            .await
            .set_topic_alias_maximum_out(connack.topic_alias_maximum().unwrap_or(0))
            .await;
    }

    /// # Errors
    ///
    /// Returns an error if the client is not connected, no auth handler is set,
    /// or no authentication method was used during initial connection
    pub(crate) async fn send_reauthenticate(&self) -> Result<PendingFlush> {
        self.unless_disconnecting(self.commit_reauthenticate())
            .await
    }

    async fn commit_reauthenticate(&self) -> Result<PendingFlush> {
        if !self.is_connected() {
            return Err(MqttError::NotConnected);
        }

        let handler = self
            .auth_handler
            .as_ref()
            .ok_or(MqttError::AuthenticationFailed)?;
        let method = self
            .auth_method
            .as_ref()
            .ok_or(MqttError::AuthenticationFailed)?;

        let initial_data = handler.initial_response(method).await?;
        let auth_packet = AuthPacket::re_authenticate(method.clone(), initial_data)?;

        let writer = self.writer.as_ref().ok_or(MqttError::NotConnected)?;
        let written = Self::commit_on(writer, &Packet::Auth(auth_packet))?;

        tracing::debug!(
            "CLIENT: Initiated re-authentication with method: {}",
            method
        );
        Ok(written)
    }

    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn disconnect(&mut self) -> Result<()> {
        self.disconnect_with_packet(true).await
    }

    /// # Errors
    ///
    /// Returns an error if the operation fails
    pub async fn disconnect_with_packet(&mut self, send_disconnect: bool) -> Result<()> {
        if !self.is_connected() {
            self.reset_connection_runtime(b"disconnect").await;
            self.session
                .read()
                .await
                .flow_control()
                .read()
                .await
                .close_send_quota();
            return Err(MqttError::NotConnected);
        }

        self.set_connected(false);
        if let Some(ref writer) = self.writer {
            let disconnect = send_disconnect.then(|| {
                Packet::Disconnect(crate::packet::disconnect::DisconnectPacket::new(
                    ReasonCode::Success,
                ))
            });
            if let Err(e) = writer.close(disconnect).await {
                tracing::debug!("Closing network connection on disconnect: {e}");
            }
        }

        self.reset_connection_runtime(b"disconnect").await;
        self.session
            .read()
            .await
            .flow_control()
            .read()
            .await
            .close_send_quota();

        Ok(())
    }

    /// # Errors
    ///
    /// Returns `RetainNotSupported` or `PacketTooLarge` when the message already
    /// violates the last known Retain Available or negotiated maximum packet size, so
    /// the publish is rejected at enqueue time instead of being accepted and then
    /// rejected when the queue is flushed on reconnect. A packet identifier is
    /// allocated only after these checks pass.
    async fn queue_publish_message(&self, request: PublishPacket) -> Result<PublishHandle> {
        if request.retain && !self.server_retain_available.load(Ordering::SeqCst) {
            return Err(MqttError::RetainNotSupported);
        }

        let mut publish = self
            .with_aliased_topic(PublishPacket {
                packet_id: Some(SIZE_PROBE_PACKET_ID),
                ..request
            })
            .await?;

        self.check_publish_size(&publish).await?;

        let reservation = self.allocate_packet_id().await?;
        publish.packet_id = Some(reservation.packet_id());
        let (completion, handle) = Completion::new();
        let limits = &self.options.session_config;
        self.queued_messages.lock().push_back_within(
            QueuedPublish::new(publish, reservation, Some(completion)),
            limits.max_queued_messages,
            limits.max_queued_size,
        )?;
        Ok(handle)
    }

    async fn with_aliased_topic(&self, mut publish: PublishPacket) -> Result<PublishPacket> {
        if let Some(alias) = publish
            .topic_alias()
            .filter(|_| publish.topic_name.is_empty())
        {
            let session = self.session.read().await;
            let aliases = session.topic_alias_out().read().await;
            publish.topic_name = aliases
                .get_topic(alias)
                .map(str::to_string)
                .ok_or(MqttError::TopicAliasInvalid(alias))?;
        }
        Ok(publish)
    }

    #[cfg(feature = "transport-quic")]
    async fn with_wire_topic(&self, publish: PublishPacket) -> Result<PublishPacket> {
        if self.publishes_leave_control_stream() {
            self.with_aliased_topic(publish)
                .await
                .map(replay::without_topic_alias)
        } else {
            Ok(publish)
        }
    }

    #[cfg(feature = "transport-quic")]
    fn publishes_leave_control_stream(&self) -> bool {
        self.datagrams_available()
            || self
                .quic_stream_manager
                .as_ref()
                .is_some_and(|manager| manager.strategy() != StreamStrategy::ControlOnly)
    }

    async fn allocate_packet_id(&self) -> Result<IdReservation> {
        for _ in 0..u16::MAX {
            let packet_id = self
                .session
                .read()
                .await
                .allocate_packet_id(&self.packet_id_generator, |packet_id| {
                    self.pending_subacks.lock().contains_key(&packet_id)
                        || self.pending_unsubacks.lock().contains_key(&packet_id)
                        || self.outbound_ids.lock().holds(packet_id)
                })
                .ok_or(MqttError::PacketIdExhausted)?;
            if let Some(reservation) = IdReservation::claim(&self.outbound_ids, packet_id) {
                return Ok(reservation);
            }
        }
        Err(MqttError::PacketIdExhausted)
    }

    /// # Errors
    ///
    /// Returns `PacketTooLarge` if the encoded packet exceeds the negotiated
    /// maximum packet size for the current connection.
    pub(crate) async fn check_publish_size(&self, publish: &PublishPacket) -> Result<()> {
        let mut buf = bytes::BytesMut::new();
        publish.encode(&mut buf)?;
        self.session.read().await.check_packet_size(buf.len()).await
    }

    async fn encoded_size_within_limit(&self, packet: &impl MqttPacket) -> Result<usize> {
        let mut buf = bytes::BytesMut::new();
        packet.encode(&mut buf)?;
        self.session
            .read()
            .await
            .check_packet_size(buf.len())
            .await?;
        Ok(buf.len())
    }

    pub(super) async fn release_outbound_quota(
        session: &Arc<tokio::sync::RwLock<SessionState>>,
        packet_id: Option<u16>,
    ) {
        if let Some(pid) = packet_id {
            let session = session.read().await;
            session.complete_outbound(pid).await;
            let flow = Arc::clone(session.flow_control());
            drop(session);
            Self::release_send_quota(&flow, pid).await;
        }
    }

    async fn release_send_quota(
        flow: &Arc<tokio::sync::RwLock<FlowControlManager>>,
        packet_id: u16,
    ) {
        if let Err(e) = flow.read().await.acknowledge(packet_id) {
            tracing::trace!(packet_id, "No send quota held: {e}");
        }
    }

    pub(crate) async fn stage_publish(
        &self,
        topic: String,
        payload: Vec<u8>,
        options: PublishOptions,
    ) -> Result<StagedPublish> {
        let protocol_version = self.options.protocol_version.as_u8();
        outbound::check_publish(&topic, &options, protocol_version)?;

        #[cfg(feature = "opentelemetry")]
        let options = {
            let mut opts = options;
            propagation::inject_trace_context(&mut opts.properties.user_properties);
            opts
        };

        let queue = self.queue_on_disconnect && options.qos != QoS::AtMostOnce;
        if !self.is_connected() && !queue {
            return Err(MqttError::NotConnected);
        }

        let (final_payload, properties) = self.encode_payload(payload, &options)?;
        let request = PublishPacket {
            topic_name: topic,
            payload: final_payload,
            qos: options.qos,
            retain: options.retain,
            dup: false,
            packet_id: None,
            properties: if protocol_version == 5 {
                properties
            } else {
                Properties::default()
            },
            protocol_version,
            stream_id: None,
        };
        if !self.is_connected() {
            return self
                .queue_publish_message(request)
                .await
                .map(StagedPublish::Queued);
        }
        self.conform_to_connection(request)
            .await
            .map(StagedPublish::Ready)
    }

    async fn conform_to_connection(&self, request: PublishPacket) -> Result<Box<ReadyPublish>> {
        if !self.is_connected() {
            return Err(MqttError::NotConnected);
        }

        if let Some(alias) = request.topic_alias() {
            let session = self.session.read().await;
            let aliases = session.topic_alias_out().read().await;
            outbound::check_topic_alias(&aliases, &request.topic_name, alias)?;
        }

        let packet = self.publish_policy().conform(PublishPacket {
            packet_id: (request.qos != QoS::AtMostOnce).then_some(SIZE_PROBE_PACKET_ID),
            ..request.clone()
        })?;
        #[cfg(feature = "transport-quic")]
        let packet = self.with_wire_topic(packet).await?;
        let mut packet = packet;

        self.check_publish_size(&packet).await?;

        let reservation = if packet.qos == QoS::AtMostOnce {
            None
        } else {
            let reservation = self.allocate_packet_id().await?;
            packet.packet_id = Some(reservation.packet_id());
            Some(reservation)
        };

        Ok(Box::new(ReadyPublish {
            request,
            packet,
            reservation,
            epoch: self.connection_epoch.load(Ordering::SeqCst),
        }))
    }

    pub(crate) async fn transmit_publish(
        &self,
        ready: Box<ReadyPublish>,
        claim: Option<QuotaClaim>,
    ) -> Result<Transmitted> {
        let packet_id = ready.packet_id();
        let flow = Arc::clone(self.session.read().await.flow_control());
        let quota_generation = flow.read().await.quota_generation();
        let mut claim = claim.and_then(|claim| claim.for_generation(quota_generation));

        if !self.is_connected() {
            Self::release_unsent_quota(&flow, claim, None).await;
            return Err(MqttError::NotConnected);
        }

        if ready.epoch != self.connection_epoch.load(Ordering::SeqCst) {
            Self::release_unsent_quota(&flow, claim, None).await;
            tracing::debug!(
                packet_id = ?packet_id,
                "Connection changed before publish was sent; conforming it to the current connection"
            );
            return self
                .conform_to_connection(ready.request)
                .await
                .map(Transmitted::Restaged);
        }

        let ReadyPublish {
            request,
            packet: publish,
            reservation,
            ..
        } = *ready;
        let qos = publish.qos;

        let target = match self.prepare_publish(&publish).await {
            Ok(target) => target,
            Err(e) => {
                Self::release_unsent_quota(
                    &flow,
                    claim,
                    packet_id.filter(|_| qos != QoS::AtMostOnce),
                )
                .await;
                return Err(e);
            }
        };
        let mut aliases = self.outbound_aliases(&request).await;

        let in_flight = match packet_id {
            Some(pid) if qos != QoS::AtMostOnce => {
                let stored = self.store_for_resend(&publish, aliases.as_deref()).await;
                if let Err(e) = stored {
                    Self::release_unsent_quota(&flow, claim, Some(pid)).await;
                    return Err(e);
                }
                if let Some(claim) = claim.take() {
                    claim.hand_over();
                }
                let (completion, handle) = Completion::new();
                self.publish_outcomes.lock().track(pid, qos, completion);
                Some(handle)
            }
            _ => None,
        };
        drop(reservation);

        if publish.payload.len() > 10000 {
            tracing::debug!(
                topic = %publish.topic_name,
                payload_len = publish.payload.len(),
                packet_id = ?packet_id,
                qos = ?qos,
                "Sending large PUBLISH packet"
            );
        }

        let alias_definition = request
            .topic_alias()
            .filter(|_| !request.topic_name.is_empty())
            .map(|alias| (alias, request.topic_name));
        let link = self
            .connection_alive
            .as_ref()
            .map_or_else(|| watch::channel(false).1, |alive| alive.subscribe());
        let committed =
            Self::commit_publish(publish, target, alias_definition, aliases.as_deref_mut());
        drop(aliases);
        self.finish_transmit(committed, in_flight, link, Delivery::of(qos, packet_id))
            .await
    }

    async fn finish_transmit(
        &self,
        committed: Result<CommittedPublish>,
        in_flight: Option<PublishHandle>,
        link: watch::Receiver<bool>,
        delivery: Delivery,
    ) -> Result<Transmitted> {
        let mut flushing: PendingFlush = match committed {
            Ok(committed) => Box::pin(committed.flushed()),
            Err(e) => Box::pin(std::future::ready(Err(e))),
        };
        let written = tokio::select! {
            biased;
            written = &mut flushing => written,
            () = self.disconnect_requests.requested() => match in_flight {
                None => return Ok(Transmitted::Flushing(flushing, delivery)),
                Some(_) => Err(MqttError::NotConnected),
            },
        };
        match (written, in_flight) {
            (Ok(()), None) => Ok(Transmitted::Written(Written::Sent(delivery))),
            (Ok(()), Some(handle)) => Ok(Transmitted::Written(Written::InFlight(InFlight {
                handle,
                link,
            }))),
            (Err(e), None) => Err(e),
            (Err(e), Some(handle)) => {
                tracing::debug!(
                    ?delivery,
                    error = %e,
                    "Stored PUBLISH could not be written; it is re-sent with the session"
                );
                Ok(Transmitted::Written(Written::Detached(handle)))
            }
        }
    }

    fn encode_payload(
        &self,
        payload: Vec<u8>,
        options: &PublishOptions,
    ) -> Result<(bytes::Bytes, Properties)> {
        let (final_payload, codec_content_type) = if options.skip_codec {
            (payload.into(), None)
        } else if let Some(ref registry) = self.options.codec_registry {
            registry.encode_with_default(&payload)?
        } else {
            (payload.into(), None)
        };

        let mut properties: Properties = options.properties.clone().into();
        if let Some(ct) = codec_content_type.filter(|_| properties.get_content_type().is_none()) {
            properties.set_content_type(ct);
        }
        Ok((final_payload, properties))
    }

    async fn release_unsent_quota(
        flow: &Arc<tokio::sync::RwLock<FlowControlManager>>,
        claim: Option<QuotaClaim>,
        packet_id: Option<u16>,
    ) {
        match (claim, packet_id) {
            (Some(claim), _) => claim.release().await,
            (None, Some(pid)) => Self::release_send_quota(flow, pid).await,
            (None, None) => {}
        }
    }

    async fn outbound_aliases(
        &self,
        request: &PublishPacket,
    ) -> Option<tokio::sync::OwnedRwLockWriteGuard<TopicAliasManager>> {
        request.topic_alias()?;
        let table = Arc::clone(self.session.read().await.topic_alias_out());
        Some(table.write_owned().await)
    }

    async fn store_for_resend(
        &self,
        publish: &PublishPacket,
        aliases: Option<&TopicAliasManager>,
    ) -> Result<()> {
        let stored = outbound::resolve_topic_alias(publish.clone(), aliases)?;
        self.session
            .read()
            .await
            .store_unacked_publish(stored)
            .await
    }

    async fn prepare_publish(&self, publish: &PublishPacket) -> Result<PublishTarget> {
        self.unless_disconnecting(self.publish_target(publish))
            .await
    }

    async fn publish_target(&self, publish: &PublishPacket) -> Result<PublishTarget> {
        #[cfg(feature = "transport-quic")]
        let datagram = self.fits_datagram(publish);
        #[cfg(feature = "transport-quic")]
        if !datagram {
            if let Some(manager) = &self.quic_stream_manager {
                let target = match manager.strategy() {
                    StreamStrategy::ControlOnly => None,
                    StreamStrategy::DataPerPublish => Some(DataStream::Dedicated),
                    _ => Some(DataStream::Topic(publish.topic_name.clone())),
                };
                if let Some(target) = target {
                    return manager
                        .prepare(
                            &target,
                            packet_size(&Packet::Publish(publish.clone())),
                            self.writer.as_ref(),
                        )
                        .await
                        .map(PublishTarget::Data);
                }
            }
        }
        let writer = Arc::clone(self.writer.as_ref().ok_or(MqttError::NotConnected)?);
        let room = writer.reserve_room(publish.body_encoded_size() + 5).await;
        #[cfg(feature = "transport-quic")]
        if let (true, Some(connection)) = (datagram, self.quic_connection.as_ref()) {
            return Ok(PublishTarget::Datagram(room, Arc::clone(connection)));
        }
        Ok(PublishTarget::Control(room))
    }

    #[cfg(feature = "transport-quic")]
    fn fits_datagram(&self, publish: &PublishPacket) -> bool {
        publish.qos == QoS::AtMostOnce
            && self.datagrams_available()
            && self.max_datagram_size().is_some_and(|max_size| {
                publish.payload.len() + 5 + publish.topic_name.len() <= max_size
            })
    }

    fn commit_publish(
        publish: PublishPacket,
        target: PublishTarget,
        definition: Option<(u16, String)>,
        aliases: Option<&mut TopicAliasManager>,
    ) -> Result<CommittedPublish> {
        let record_alias = move || {
            if let (Some((alias, topic)), Some(aliases)) = (definition, aliases) {
                if let Err(e) = aliases.register_alias(alias, &topic) {
                    tracing::warn!(alias, topic, error = %e, "outbound Topic Alias not recorded");
                }
            }
        };
        match target {
            #[cfg(feature = "transport-quic")]
            PublishTarget::Datagram(room, connection) => {
                let mut buf = bytes::BytesMut::new();
                crate::transport::packet_io::encode_packet_to_buffer(
                    &Packet::Publish(publish.clone()),
                    &mut buf,
                )?;
                let fits = connection
                    .max_datagram_size()
                    .is_some_and(|max_size| buf.len() <= max_size);
                if fits && connection.send_datagram(buf.freeze()).is_ok() {
                    record_alias();
                    tracing::debug!(
                        topic = %publish.topic_name,
                        payload_len = publish.payload.len(),
                        "Sent QoS 0 PUBLISH via QUIC datagram"
                    );
                    return Ok(CommittedPublish::Sent);
                }
                let writer = Arc::clone(room.writer());
                let end = room.commit_then(&Packet::Publish(publish), record_alias)?;
                Ok(CommittedPublish::Control(Flush::new(&writer, end)))
            }
            #[cfg(feature = "transport-quic")]
            PublishTarget::Data(prepared) => {
                tracing::debug!(topic = %publish.topic_name, "Using a QUIC data stream for PUBLISH");
                prepared
                    .commit_then(&Packet::Publish(publish), record_alias)
                    .map(CommittedPublish::Data)
            }
            PublishTarget::Control(room) => {
                let writer = Arc::clone(room.writer());
                let end = room.commit_then(&Packet::Publish(publish), record_alias)?;
                Ok(CommittedPublish::Control(Flush::new(&writer, end)))
            }
        }
    }

    #[cfg(feature = "transport-quic")]
    fn topic_stream_manager(&self) -> Option<&Arc<QuicStreamManager>> {
        self.quic_stream_manager.as_ref().filter(|manager| {
            !matches!(
                manager.strategy(),
                StreamStrategy::ControlOnly | StreamStrategy::DataPerPublish
            )
        })
    }

    #[cfg(feature = "transport-quic")]
    fn unsubscribe_data_flow_manager(
        &self,
        packet: &UnsubscribePacket,
    ) -> Option<&Arc<QuicStreamManager>> {
        let [filter] = packet.filters.as_slice() else {
            return None;
        };
        self.flow_bound_manager(filter)
    }

    #[cfg(feature = "transport-quic")]
    fn flow_bound_manager(&self, topic: &str) -> Option<&Arc<QuicStreamManager>> {
        let subscribed_on = self.quic_subscription_flows.lock().get(topic)?.flow_id?;
        self.quic_stream_manager
            .as_ref()
            .filter(|manager| manager.get_flow_id_for_topic(topic) == Some(subscribed_on))
    }

    #[cfg(feature = "transport-quic")]
    fn forget_quic_subscription_flows(&mut self) {
        self.quic_subscription_flows.lock().records.clear();
        self.quic_resumable_routes = None;
        if let Some(manager) = &self.quic_stream_manager {
            manager.forget_carried_routes();
        }
    }

    #[cfg(feature = "transport-quic")]
    fn subscribe_data_flow_manager(
        &self,
        packet: &SubscribePacket,
    ) -> Option<&Arc<QuicStreamManager>> {
        let [filter] = packet.filters.as_slice() else {
            return None;
        };
        let recorded = self.quic_subscription_flows.lock().get(&filter.filter);
        match recorded {
            Some(SubscriptionFlowRecord { flow_id: None, .. }) => None,
            _ => self.flow_bound_manager(&filter.filter).or_else(|| {
                self.topic_stream_manager()
                    .filter(|manager| manager.claim_topic_route(&filter.filter))
            }),
        }
    }

    #[cfg(feature = "transport-quic")]
    fn datagrams_available(&self) -> bool {
        self.quic_datagrams_enabled
            && self
                .quic_connection
                .as_ref()
                .and_then(|c| c.max_datagram_size())
                .is_some()
    }

    #[cfg(feature = "transport-quic")]
    fn max_datagram_size(&self) -> Option<usize> {
        if !self.quic_datagrams_enabled {
            return None;
        }
        self.quic_connection
            .as_ref()
            .and_then(|c| c.max_datagram_size())
    }

    fn create_subscription_from_filter(
        filter: &TopicFilter,
        reason_code: SubAckReasonCode,
    ) -> Option<Subscription> {
        match &reason_code {
            SubAckReasonCode::GrantedQoS0 => Some(Subscription {
                topic_filter: filter.filter.clone(),
                options: SubscriptionOptions {
                    qos: QoS::AtMostOnce,
                    no_local: filter.options.no_local,
                    retain_as_published: filter.options.retain_as_published,
                    retain_handling: filter.options.retain_handling,
                },
            }),
            SubAckReasonCode::GrantedQoS1 => Some(Subscription {
                topic_filter: filter.filter.clone(),
                options: SubscriptionOptions {
                    qos: QoS::AtLeastOnce,
                    no_local: filter.options.no_local,
                    retain_as_published: filter.options.retain_as_published,
                    retain_handling: filter.options.retain_handling,
                },
            }),
            SubAckReasonCode::GrantedQoS2 => Some(Subscription {
                topic_filter: filter.filter.clone(),
                options: SubscriptionOptions {
                    qos: QoS::ExactlyOnce,
                    no_local: filter.options.no_local,
                    retain_as_published: filter.options.retain_as_published,
                    retain_handling: filter.options.retain_handling,
                },
            }),
            _ => None,
        }
    }

    pub(crate) async fn send_subscribe(
        &self,
        packet: SubscribePacket,
        callback: SubscriptionCallback,
        persistence: SubscriptionPersistence,
    ) -> Result<SubscribeSent> {
        self.unless_disconnecting(self.commit_subscribe(packet, callback, persistence))
            .await
    }

    async fn commit_subscribe(
        &self,
        packet: SubscribePacket,
        callback: SubscriptionCallback,
        persistence: SubscriptionPersistence,
    ) -> Result<SubscribeSent> {
        if !self.is_connected() {
            return Err(MqttError::NotConnected);
        }

        self.server_capabilities.check_subscribe(&packet)?;
        let size = self.encoded_size_within_limit(&packet).await?;

        let writer = self.writer.as_ref().ok_or(MqttError::NotConnected)?;

        #[cfg(feature = "transport-quic")]
        let target = match self.subscribe_data_flow_manager(&packet) {
            Some(manager) => CommitTarget::Data(
                manager
                    .prepare(
                        &DataStream::Topic(packet.filters[0].filter.clone()),
                        size,
                        Some(writer),
                    )
                    .await?,
            ),
            None => CommitTarget::Control(writer.reserve_room(size).await),
        };
        #[cfg(not(feature = "transport-quic"))]
        let target = CommitTarget::Control(writer.reserve_room(size).await);
        #[cfg(feature = "transport-quic")]
        let subscribed_on = target.flow_id().filter(|_| {
            self.quic_stream_manager
                .as_ref()
                .is_some_and(|manager| manager.flow_headers_enabled())
        });

        let reservation = self.allocate_packet_id().await?;
        let mut packet = packet;
        packet.packet_id = reservation.packet_id();

        let topic_filter = packet
            .filters
            .first()
            .ok_or_else(|| {
                MqttError::ProtocolError("SUBSCRIBE without a topic filter".to_string())
            })?
            .filter
            .clone();
        let (tx, rx) = oneshot::channel();
        self.pending_subacks
            .lock()
            .insert(packet.packet_id, PendingSubAck::new(tx));
        drop(reservation);

        let stored_subscriptions = if persistence == SubscriptionPersistence::PersistAck {
            &self.stored_ack_subscriptions
        } else {
            &self.stored_subscriptions
        };
        let mut registered = None;
        let committed = target.commit_then(&Packet::Subscribe(packet.clone()), || {
            let mut undo = SubscribeUndo::register(callback, &topic_filter);
            #[cfg(feature = "transport-quic")]
            self.record_subscription_flows(&packet, subscribed_on);
            maybe_store_subscriptions(
                stored_subscriptions,
                &packet.filters,
                packet.properties.get_subscription_identifier(),
                undo.callback_id,
                persistence,
            );
            if persistence != SubscriptionPersistence::Skip {
                undo.stored = Some((
                    Arc::clone(stored_subscriptions),
                    packet
                        .filters
                        .iter()
                        .map(|filter| filter.filter.clone())
                        .collect(),
                ));
            }
            registered = Some(undo);
        });
        let (written, undo) = match (committed, registered) {
            (Ok(written), Some(undo)) => (written, undo),
            (Ok(_), None) => {
                self.pending_subacks.lock().remove(&packet.packet_id);
                return Err(MqttError::InvalidState(
                    "SUBSCRIBE committed without registering its callback".to_string(),
                ));
            }
            (Err(e), _) => {
                self.pending_subacks.lock().remove(&packet.packet_id);
                return Err(e);
            }
        };

        Ok(SubscribeSent {
            written,
            suback: rx,
            packet,
            undo,
            session: Arc::clone(&self.session),
        })
    }

    #[cfg(feature = "transport-quic")]
    fn record_subscription_flows(&self, packet: &SubscribePacket, subscribed_on: Option<FlowId>) {
        let recorded = self
            .quic_subscription_flows
            .lock()
            .record(&packet.filters, subscribed_on);
        if let Some(pending) = self.pending_subacks.lock().get_mut(&packet.packet_id) {
            pending.flows = Some((Arc::clone(&self.quic_subscription_flows), recorded));
        }
    }

    fn commit_on(writer: &Arc<UnifiedWriter>, packet: &Packet) -> Result<PendingFlush> {
        let end = writer.commit(packet)?;
        Ok(Box::pin(Flush::new(writer, end).wait()))
    }

    pub(crate) async fn send_unsubscribe(
        &self,
        packet: UnsubscribePacket,
    ) -> Result<UnsubscribeSent> {
        self.unless_disconnecting(self.commit_unsubscribe(packet))
            .await
    }

    async fn commit_unsubscribe(&self, packet: UnsubscribePacket) -> Result<UnsubscribeSent> {
        if !self.is_connected() {
            return Err(MqttError::NotConnected);
        }

        outbound::check_unsubscribe(&packet)?;
        let size = self.encoded_size_within_limit(&packet).await?;

        let writer = self.writer.as_ref().ok_or(MqttError::NotConnected)?;

        #[cfg(feature = "transport-quic")]
        let target = match self.unsubscribe_data_flow_manager(&packet) {
            Some(manager) => CommitTarget::Data(
                manager
                    .prepare(
                        &DataStream::Topic(packet.filters[0].clone()),
                        size,
                        Some(writer),
                    )
                    .await?,
            ),
            None => CommitTarget::Control(writer.reserve_room(size).await),
        };
        #[cfg(not(feature = "transport-quic"))]
        let target = CommitTarget::Control(writer.reserve_room(size).await);

        let reservation = self.allocate_packet_id().await?;
        let mut packet = packet;
        packet.packet_id = reservation.packet_id();

        let (tx, rx) = oneshot::channel();
        self.pending_unsubacks.lock().insert(packet.packet_id, tx);
        drop(reservation);

        let committed = target.commit_then(&Packet::Unsubscribe(packet.clone()), || {
            #[cfg(feature = "transport-quic")]
            {
                let mut flows = self.quic_subscription_flows.lock();
                for topic in &packet.filters {
                    flows.records.remove(topic);
                }
            }
            for topic in &packet.filters {
                self.stored_subscriptions
                    .lock()
                    .retain(|(stored_topic, _, _, _)| stored_topic != topic);
                self.stored_ack_subscriptions
                    .lock()
                    .retain(|(stored_topic, _, _, _)| stored_topic != topic);
                let _ = self.callback_manager.unregister(topic);
                let _ = self.ack_callbacks.unregister(topic);
            }
        });
        let written = match committed {
            Ok(written) => written,
            Err(e) => {
                self.pending_unsubacks.lock().remove(&packet.packet_id);
                return Err(e);
            }
        };

        Ok(UnsubscribeSent {
            written,
            unsuback: rx,
            packet,
            session: Arc::clone(&self.session),
        })
    }

    /// The CONNECT for this attempt, refused before it is sent if it can't be encoded: for good
    /// when the options alone can't be, and as a failure of this attempt only when what the auth
    /// handler answered this time is what can't be
    async fn sendable_connect_packet(&self) -> Result<Packet> {
        let encodes = |packet: &Packet| {
            crate::transport::packet_io::encode_packet_to_buffer(
                packet,
                &mut bytes::BytesMut::new(),
            )
        };
        let connect_packet = Packet::Connect(Box::new(self.build_connect_packet().await));
        let Err(e) = encodes(&connect_packet) else {
            return Ok(connect_packet);
        };
        let from_options = Packet::Connect(Box::new(
            self.connect_packet_with(self.options.properties.authentication_data.clone())
                .await,
        ));
        Err(if encodes(&from_options).is_ok() {
            MqttError::ProtocolError(format!(
                "the auth handler's initial response can't be sent in a CONNECT: {e}"
            ))
        } else {
            MqttError::Configuration(format!("the options can't be sent in a CONNECT: {e}"))
        })
    }

    pub(crate) async fn build_connect_packet(&self) -> ConnectPacket {
        let auth_data = match (
            &self.options.properties.authentication_method,
            &self.auth_handler,
        ) {
            (Some(method), Some(handler)) => match handler.initial_response(method).await {
                Ok(data) => data,
                Err(e) => {
                    tracing::warn!("Auth handler initial_response failed: {e}");
                    self.options.properties.authentication_data.clone()
                }
            },
            _ => self.options.properties.authentication_data.clone(),
        };
        self.connect_packet_with(auth_data).await
    }

    async fn connect_packet_with(&self, auth_data: Option<Vec<u8>>) -> ConnectPacket {
        let session = self.session.read().await;

        let mut properties = Properties::default();

        if let Some(val) = self.options.properties.session_expiry_interval {
            properties.set_session_expiry_interval(val);
        }
        if let Some(val) = self.options.properties.receive_maximum {
            properties.set_receive_maximum(val);
        }
        if let Some(val) = self.options.properties.maximum_packet_size {
            properties.set_maximum_packet_size(val);
        }
        if let Some(val) = self.options.properties.topic_alias_maximum {
            properties.set_topic_alias_maximum(val);
        }
        if let Some(val) = self.options.properties.request_response_information {
            properties.set_request_response_information(val);
        }
        if let Some(val) = self.options.properties.request_problem_information {
            properties.set_request_problem_information(val);
        }
        for (key, value) in &self.options.properties.user_properties {
            properties.add_user_property(key.clone(), value.clone());
        }
        if let Some(ref method) = self.options.properties.authentication_method {
            properties.set_authentication_method(method.clone());

            if let Some(data) = auth_data {
                properties.set_authentication_data(bytes::Bytes::from(data));
            }
        }

        let will_properties = Self::build_will_properties(self.options.will.as_ref());

        ConnectPacket {
            protocol_version: self.options.protocol_version.as_u8(),
            clean_start: self.options.clean_start,
            keep_alive: self.configured_keep_alive_u16(),
            client_id: session.client_id().to_string(),
            will: self.options.will.clone(),
            username: self.options.username.clone(),
            password: self.options.password.clone(),
            properties,
            will_properties,
        }
    }

    fn build_will_properties(will: Option<&crate::types::WillMessage>) -> Properties {
        will.map_or_else(Properties::default, |w| w.properties.clone().into())
    }

    fn connection_lifecycle(
        &self,
        connection_epoch: u64,
        reader_task: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    ) -> Result<keepalive::ConnectionLifecycle> {
        Ok(keepalive::ConnectionLifecycle {
            connected: self.connected.clone(),
            last_disconnect_reason: Arc::clone(&self.last_disconnect_reason),
            connection_epoch,
            current_connection_epoch: self.connection_epoch.clone(),
            callbacks: Arc::clone(&self.connection_event_callbacks),
            closing: Arc::new(AtomicBool::new(false)),
            alive: self
                .connection_alive
                .clone()
                .ok_or(MqttError::NotConnected)?,
            flow: Arc::clone(&self.send_flow),
            reader_task,
        })
    }

    fn start_background_tasks(
        &mut self,
        reader: UnifiedReader,
        connection_epoch: u64,
    ) -> Result<()> {
        let reader_session = self.session.clone();
        let reader_callbacks = self.callback_manager.clone();
        let suback_channels = self.pending_subacks.clone();
        let unsuback_channels = self.pending_unsubacks.clone();
        let publish_outcomes = Arc::clone(&self.publish_outcomes);
        let reader_task = Arc::new(Mutex::new(None));
        let writer_for_keepalive = self.writer.as_ref().ok_or(MqttError::NotConnected)?.clone();
        let lifecycle = self.connection_lifecycle(connection_epoch, Arc::clone(&reader_task))?;

        let writer_for_reader = writer_for_keepalive.clone();
        let keepalive_state = self.keepalive_state.clone();

        let ctx = PacketReaderContext {
            session: reader_session,
            callback_manager: reader_callbacks,
            suback_channels,
            unsuback_channels,
            publish_outcomes,
            writer: writer_for_reader,
            lifecycle: lifecycle.clone(),
            #[cfg(feature = "transport-quic")]
            protocol_version: self.options.protocol_version.as_u8(),
            #[cfg(feature = "transport-quic")]
            maximum_packet_size: self
                .options
                .properties
                .maximum_packet_size
                .and_then(|size| usize::try_from(size).ok())
                .unwrap_or(usize::MAX),
            auth_handler: self.auth_handler.clone(),
            auth_method: self.auth_method.clone(),
            keepalive_state: keepalive_state.clone(),
            codec_registry: self.options.codec_registry.clone(),
            deferred_ack: self.options.deferred_ack,
            ack_callbacks: Arc::clone(&self.ack_callbacks),
            ack_dispatcher: Arc::clone(&self.ack_dispatcher),
            topic_aliases: Arc::new(Mutex::new(crate::session::TopicAliasManager::new(
                self.options.properties.topic_alias_maximum.unwrap_or(0),
            ))),
            request_problem_information: self
                .options
                .properties
                .request_problem_information
                .unwrap_or(true),
        };

        let ctx_for_packet_reader = ctx.clone();
        let packet_reader = tokio::spawn(async move {
            tracing::debug!("📦 PACKET READER - Task starting");
            packet_reader_task_with_responses(reader, ctx_for_packet_reader).await;
            tracing::debug!("📦 PACKET READER - Task exited");
        });
        *reader_task.lock() = Some(packet_reader.abort_handle());
        self.packet_reader_handle = Some(packet_reader);

        let keepalive_interval = self.negotiated_keep_alive();
        if keepalive_interval.is_zero() {
            tracing::debug!("💓 KEEPALIVE - Disabled (interval is zero)");
        } else {
            let keepalive_writer = writer_for_keepalive;
            let keepalive_config = self.options.keepalive_config;
            self.keepalive_handle = Some(tokio::spawn(async move {
                tracing::debug!("💓 KEEPALIVE - Task starting");
                keepalive_task_with_writer(
                    keepalive_writer,
                    keepalive_interval,
                    keepalive_state,
                    lifecycle,
                    keepalive_config,
                )
                .await;
                tracing::debug!("💓 KEEPALIVE - Task exited");
            }));
        }

        #[cfg(feature = "transport-quic")]
        if let Some(conn) = &self.quic_connection {
            let connection = conn.clone();
            let ctx_for_streams = ctx.clone();
            self.quic_stream_acceptor_handle = Some(tokio::spawn(async move {
                tracing::debug!("🔀 QUIC STREAM ACCEPTOR - Task starting");
                quic_stream_acceptor_task(connection, ctx_for_streams).await;
                tracing::debug!("🔀 QUIC STREAM ACCEPTOR - Task exited");
            }));
            tracing::debug!("🔀 QUIC STREAM ACCEPTOR - Started (always runs to accept server-initiated streams)");

            let session_for_expiration = self.session.clone();
            self.flow_expiration_handle = Some(tokio::spawn(async move {
                tracing::debug!("⏰ FLOW EXPIRATION - Task starting");
                flow_expiration_task(session_for_expiration).await;
                tracing::debug!("⏰ FLOW EXPIRATION - Task exited");
            }));
            tracing::debug!("⏰ FLOW EXPIRATION - Started");
        }

        Ok(())
    }

    #[cfg(feature = "transport-quic")]
    async fn get_recoverable_flows(&self) -> Vec<(FlowId, FlowFlags)> {
        self.session.read().await.get_recoverable_flows().await
    }

    #[cfg(feature = "transport-quic")]
    pub(crate) async fn recover_flows(&self, session_resumed: bool) -> Result<usize> {
        let Some(manager) = &self.quic_stream_manager else {
            return Ok(0);
        };

        let subscribed = manager.slots_on_flows(
            self.quic_subscription_flows
                .lock()
                .records
                .iter()
                .filter_map(|(topic, record)| {
                    record.flow_id.map(|flow_id| (topic.as_str(), flow_id))
                }),
        );
        let flows = self.get_recoverable_flows().await;
        let mut recovered = if session_resumed {
            manager.recover_topic_routes(subscribed).await
        } else {
            0
        };

        for (flow_id, flags) in flows {
            let recovery_flags = FlowFlags { clean: 0, ..flags };

            match manager.open_recovery_stream(flow_id, recovery_flags).await {
                Ok(send) => {
                    manager.register_flow_stream(flow_id, send).await;
                    tracing::debug!(
                        flow_id = ?flow_id,
                        "Opened and registered recovery stream for flow"
                    );
                    recovered += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        flow_id = ?flow_id,
                        error = %e,
                        "Failed to open recovery stream"
                    );
                }
            }
        }

        tracing::info!(recovered = recovered, "Flow recovery completed");

        Ok(recovered)
    }

    #[cfg(feature = "transport-quic")]
    pub async fn discard_flow(&self, flow_id: FlowId) -> Result<()> {
        if !self.is_connected() {
            return Err(MqttError::NotConnected);
        }
        let manager = self.quic_stream_manager.as_ref().ok_or_else(|| {
            MqttError::ConnectionError("discard_flow only supported for QUIC connections".into())
        })?;
        manager.discard_flow(flow_id).await
    }

    #[cfg(feature = "transport-quic")]
    pub fn migrate(&self) -> Result<()> {
        if !self.is_connected() {
            return Err(MqttError::NotConnected);
        }
        let endpoint = self.quic_endpoint.as_ref().ok_or_else(|| {
            MqttError::ConnectionError("migration only supported for QUIC connections".into())
        })?;
        let socket = std::net::UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| MqttError::ConnectionError(format!("failed to bind new socket: {e}")))?;
        endpoint
            .rebind(socket)
            .map_err(|e| MqttError::ConnectionError(format!("failed to rebind endpoint: {e}")))?;
        tracing::info!(
            local_addr = ?endpoint.local_addr(),
            "QUIC endpoint rebound to new socket"
        );
        Ok(())
    }

    async fn stop_background_tasks(&mut self) {
        if let Some(handle) = self.packet_reader_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(handle) = self.keepalive_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        #[cfg(feature = "transport-quic")]
        if let Some(handle) = self.quic_stream_acceptor_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        #[cfg(feature = "transport-quic")]
        if let Some(handle) = self.flow_expiration_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

fn maybe_store_subscriptions(
    stored_subscriptions: &StoredSubscriptions,
    filters: &[TopicFilter],
    subscription_identifier: Option<u32>,
    callback_id: CallbackId,
    persistence: SubscriptionPersistence,
) {
    if persistence == SubscriptionPersistence::Skip {
        return;
    }

    let mut stored = stored_subscriptions.lock();
    for filter in filters {
        stored.push((
            filter.filter.clone(),
            filter.options,
            subscription_identifier,
            callback_id,
        ));
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::protocol::v5::reason_codes::ReasonCode;

    fn create_test_client() -> DirectClientInner {
        let options = ConnectOptions::new("test-client")
            .with_clean_start(true)
            .with_keep_alive(Duration::from_secs(60));
        DirectClientInner::new(options)
    }

    #[cfg(feature = "transport-quic")]
    fn filters(names: &[&str]) -> Vec<TopicFilter> {
        names
            .iter()
            .map(|name| TopicFilter::new(*name, QoS::AtLeastOnce))
            .collect()
    }

    #[cfg(feature = "transport-quic")]
    fn pending_subscribe(
        flows: &SubscriptionFlows,
        names: &[&str],
        flow_id: Option<FlowId>,
    ) -> PendingSubAck {
        let recorded = flows.lock().record(&filters(names), flow_id);
        let (sender, receiver) = oneshot::channel();
        drop(receiver);
        let mut pending = PendingSubAck::new(sender);
        pending.flows = Some((Arc::clone(flows), recorded));
        pending
    }

    #[cfg(feature = "transport-quic")]
    fn suback(reason_codes: &[SubAckReasonCode]) -> SubAckPacket {
        reason_codes
            .iter()
            .fold(SubAckPacket::new(1), |suback, reason_code| {
                suback.add_reason_code(*reason_code)
            })
    }

    #[cfg(feature = "transport-quic")]
    fn flows_with_a_and_b_on(flow_id: Option<FlowId>) -> SubscriptionFlows {
        let flows: SubscriptionFlows = Arc::new(Mutex::new(SubscriptionFlowRecords::default()));
        flows.lock().record(&filters(&["a", "b"]), flow_id);
        flows
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_repeated_filter_granted_then_refused_keeps_the_granted_flow() {
        let flows = flows_with_a_and_b_on(None);
        pending_subscribe(&flows, &["a", "a"], Some(FlowId::client(9))).acknowledge(suback(&[
            SubAckReasonCode::GrantedQoS1,
            SubAckReasonCode::QuotaExceeded,
        ]));
        assert_eq!(
            flows.lock().get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_repeated_filter_refused_then_granted_keeps_the_granted_flow() {
        let flows = flows_with_a_and_b_on(None);
        pending_subscribe(&flows, &["a", "a"], Some(FlowId::client(9))).acknowledge(suback(&[
            SubAckReasonCode::QuotaExceeded,
            SubAckReasonCode::GrantedQoS1,
        ]));
        assert_eq!(
            flows.lock().get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_repeated_filter_refused_every_time_gets_its_previous_flow_back() {
        let flows = flows_with_a_and_b_on(Some(FlowId::client(3)));
        pending_subscribe(&flows, &["a", "a"], Some(FlowId::client(9))).acknowledge(suback(&[
            SubAckReasonCode::QuotaExceeded,
            SubAckReasonCode::QuotaExceeded,
        ]));
        assert_eq!(
            flows.lock().get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(3)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_short_suback_restores_only_the_filters_it_refuses() {
        let flows = flows_with_a_and_b_on(Some(FlowId::client(3)));
        pending_subscribe(&flows, &["a", "b"], Some(FlowId::client(9)))
            .acknowledge(suback(&[SubAckReasonCode::QuotaExceeded]));
        let flows = flows.lock();
        assert_eq!(
            flows.get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(3)))
        );
        assert_eq!(
            flows.get("b").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_long_suback_ignores_its_extra_reason_codes() {
        let flows = flows_with_a_and_b_on(Some(FlowId::client(3)));
        pending_subscribe(&flows, &["a"], Some(FlowId::client(9))).acknowledge(suback(&[
            SubAckReasonCode::GrantedQoS1,
            SubAckReasonCode::QuotaExceeded,
        ]));
        assert_eq!(
            flows.lock().get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn an_empty_suback_keeps_the_new_records() {
        let flows = flows_with_a_and_b_on(Some(FlowId::client(3)));
        pending_subscribe(&flows, &["a"], Some(FlowId::client(9))).acknowledge(suback(&[]));
        assert_eq!(
            flows.lock().get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_refused_filter_gets_its_previous_subscription_flow_back() {
        let flows = flows_with_a_and_b_on(None);
        pending_subscribe(&flows, &["a", "b"], Some(FlowId::client(9))).acknowledge(suback(&[
            SubAckReasonCode::QuotaExceeded,
            SubAckReasonCode::GrantedQoS1,
        ]));
        let flows = flows.lock();
        assert_eq!(flows.get("a").map(|record| record.flow_id), Some(None));
        assert_eq!(
            flows.get("b").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_subscribe_without_a_suback_keeps_its_subscription_flows() {
        let flows = flows_with_a_and_b_on(Some(FlowId::client(3)));
        drop(pending_subscribe(
            &flows,
            &["a", "c"],
            Some(FlowId::client(9)),
        ));
        let flows = flows.lock();
        assert_eq!(
            flows.get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
        assert_eq!(
            flows.get("c").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_granted_subscribe_keeps_its_subscription_flows() {
        let flows = flows_with_a_and_b_on(None);
        pending_subscribe(&flows, &["a"], Some(FlowId::client(9)))
            .acknowledge(suback(&[SubAckReasonCode::GrantedQoS1]));
        assert_eq!(
            flows.lock().get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(9)))
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_refused_subscribe_leaves_a_later_subscribe_of_the_same_filter_and_flow() {
        let flows = flows_with_a_and_b_on(Some(FlowId::client(3)));
        let earlier = pending_subscribe(&flows, &["a"], None);
        pending_subscribe(&flows, &["a"], None)
            .acknowledge(suback(&[SubAckReasonCode::GrantedQoS1]));
        earlier.acknowledge(suback(&[SubAckReasonCode::QuotaExceeded]));
        assert_eq!(
            flows.lock().get("a").map(|record| record.flow_id),
            Some(None)
        );
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn a_refused_subscribe_from_a_forgotten_session_leaves_the_new_records() {
        let flows = flows_with_a_and_b_on(None);
        let earlier = pending_subscribe(&flows, &["a"], Some(FlowId::client(1)));
        flows.lock().records.clear();
        pending_subscribe(&flows, &["a"], Some(FlowId::client(1)))
            .acknowledge(suback(&[SubAckReasonCode::GrantedQoS1]));
        earlier.acknowledge(suback(&[SubAckReasonCode::QuotaExceeded]));
        let flows = flows.lock();
        assert_eq!(
            flows.get("a").map(|record| record.flow_id),
            Some(Some(FlowId::client(1)))
        );
        assert_eq!(flows.get("b").map(|record| record.flow_id), None);
    }

    #[tokio::test]
    pub async fn test_client_creation() {
        let client = create_test_client();
        assert!(!client.is_connected());
        assert!(client.writer.is_none());
        assert!(client.packet_reader_handle.is_none());
        assert!(client.keepalive_handle.is_none());
    }

    #[tokio::test]
    async fn test_build_connect_packet_uses_client_options() {
        let client = create_test_client();
        assert!(!client.is_connected());

        let connect_packet = client.build_connect_packet().await;
        assert_eq!(connect_packet.client_id, "test-client");
        assert_eq!(connect_packet.keep_alive, 60);
        assert!(connect_packet.clean_start);
    }

    #[tokio::test]
    async fn test_publish_not_connected() {
        let client = create_test_client();

        let result = client
            .stage_publish(
                "test/topic".to_string(),
                b"test payload".to_vec(),
                PublishOptions::default(),
            )
            .await;

        assert!(matches!(result, Err(MqttError::NotConnected)));
    }

    #[tokio::test]
    async fn test_check_publish_size_enforces_negotiated_limit() {
        let client = create_test_client();
        client
            .session
            .write()
            .await
            .set_server_maximum_packet_size(1024)
            .await;

        let template = PublishPacket {
            topic_name: "test/flush".to_string(),
            payload: Vec::new().into(),
            qos: QoS::AtLeastOnce,
            retain: false,
            dup: true,
            packet_id: Some(SIZE_PROBE_PACKET_ID),
            properties: Properties::default(),
            protocol_version: 5,
            stream_id: None,
        };

        let within_limit = PublishPacket {
            payload: vec![0u8; 64].into(),
            ..template.clone()
        };
        assert!(client.check_publish_size(&within_limit).await.is_ok());

        let oversized = PublishPacket {
            payload: vec![0u8; 4096].into(),
            ..template
        };
        assert!(matches!(
            client.check_publish_size(&oversized).await,
            Err(MqttError::PacketTooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn test_oversized_publish_rejected_at_enqueue_while_disconnected() {
        let mut client = create_test_client();
        client.set_queue_on_disconnect(true);
        client
            .session
            .write()
            .await
            .set_server_maximum_packet_size(1024)
            .await;
        assert!(!client.is_connected());

        let oversized = client
            .stage_publish(
                "test/flush".to_string(),
                vec![0u8; 4096],
                PublishOptions {
                    qos: QoS::AtLeastOnce,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(oversized, Err(MqttError::PacketTooLarge { .. })),
            "oversized publish must be rejected at enqueue time, not silently queued: {oversized:?}"
        );
        assert!(
            client.queued_messages.lock().is_empty(),
            "a rejected publish must not be queued"
        );

        let within = client
            .stage_publish(
                "test/flush".to_string(),
                vec![0u8; 64],
                PublishOptions {
                    qos: QoS::AtLeastOnce,
                    ..Default::default()
                },
            )
            .await;
        let Ok(StagedPublish::Queued(handle)) = within else {
            panic!("within-limit publish must queue: {within:?}");
        };
        assert!(
            !client.queued_messages.lock().is_empty(),
            "within-limit publish must be queued"
        );
        assert_eq!(
            handle.try_outcome(),
            None,
            "a queued publish must not report an outcome before it is flushed"
        );
    }

    #[tokio::test]
    async fn test_subscribe_not_connected() {
        let client = create_test_client();

        let packet = SubscribePacket {
            packet_id: 0,
            properties: Properties::default(),
            filters: vec![crate::packet::subscribe::TopicFilter {
                filter: "test/+".to_string(),
                options: SubscriptionOptions {
                    qos: QoS::AtLeastOnce,
                    no_local: false,
                    retain_as_published: false,
                    retain_handling: crate::packet::subscribe::RetainHandling::SendAtSubscribe,
                },
            }],
            protocol_version: 5,
        };

        let result = client
            .send_subscribe(
                packet,
                SubscriptionCallback::Restored(0),
                SubscriptionPersistence::Persist,
            )
            .await;
        assert!(matches!(result, Err(MqttError::NotConnected)));
    }

    #[test]
    fn test_subscribe_internal_can_skip_persisting_stored_subscriptions() {
        let stored = Arc::new(Mutex::new(Vec::new()));
        let filters = vec![TopicFilter {
            filter: "test/topic".to_string(),
            options: SubscriptionOptions {
                qos: QoS::AtLeastOnce,
                no_local: false,
                retain_as_published: false,
                retain_handling: crate::packet::subscribe::RetainHandling::SendAtSubscribe,
            },
        }];

        maybe_store_subscriptions(&stored, &filters, None, 7, SubscriptionPersistence::Skip);
        assert!(stored.lock().is_empty());

        maybe_store_subscriptions(&stored, &filters, None, 7, SubscriptionPersistence::Persist);
        let stored = stored.lock();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].0, "test/topic");
        assert_eq!(stored[0].3, 7);
    }

    #[tokio::test]
    async fn test_unsubscribe_not_connected() {
        let client = create_test_client();

        let packet = UnsubscribePacket {
            packet_id: 0,
            properties: Properties::default(),
            filters: vec!["test/+".to_string()],
            protocol_version: 5,
        };

        let result = client.send_unsubscribe(packet).await;
        assert!(matches!(result, Err(MqttError::NotConnected)));
    }

    #[tokio::test]
    async fn test_disconnect_not_connected() {
        let mut client = create_test_client();
        let result = client.disconnect().await;
        assert!(matches!(result, Err(MqttError::NotConnected)));
    }

    #[tokio::test]
    async fn test_packet_id_generation() {
        let client = create_test_client();

        let id1 = client.packet_id_generator.next();
        let id2 = client.packet_id_generator.next();
        let id3 = client.packet_id_generator.next();

        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(id3, 3);
    }

    #[tokio::test]
    async fn test_connect_packet_with_will() {
        let will = crate::types::WillMessage::new("test/will", b"offline")
            .with_qos(QoS::AtLeastOnce)
            .with_retain(true);

        let options = ConnectOptions::new("test-client")
            .with_clean_start(true)
            .with_keep_alive(Duration::from_secs(60))
            .with_will(will);

        let client = DirectClientInner::new(options);
        let connect_packet = client.build_connect_packet().await;

        assert!(connect_packet.will.is_some());
        let will = connect_packet.will.unwrap();
        assert_eq!(will.topic, "test/will");
        assert_eq!(&will.payload[..], b"offline");
        assert_eq!(will.qos, QoS::AtLeastOnce);
        assert!(will.retain);
    }

    #[tokio::test]
    async fn test_connect_packet_with_auth() {
        let options = ConnectOptions::new("test-client")
            .with_clean_start(true)
            .with_keep_alive(Duration::from_secs(60))
            .with_credentials("user123", b"pass123");

        let client = DirectClientInner::new(options);
        let connect_packet = client.build_connect_packet().await;

        assert_eq!(connect_packet.username, Some("user123".to_string()));
        assert_eq!(connect_packet.password, Some(b"pass123".to_vec()));
    }

    #[tokio::test]
    async fn test_session_state_sharing() {
        let client = create_test_client();

        let session = client.session.read().await;
        assert_eq!(session.client_id(), "test-client");
        drop(session);

        let session = client.session.write().await;
        assert_eq!(session.client_id(), "test-client");
    }

    type SeenFrames = Arc<Mutex<Vec<(usize, u8)>>>;

    async fn read_frame(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let mut first = [0u8; 1];
        stream.read_exact(&mut first).await.ok()?;
        let mut len = 0usize;
        let mut shift = 0;
        loop {
            let mut b = [0u8; 1];
            stream.read_exact(&mut b).await.ok()?;
            len |= usize::from(b[0] & 0x7f) << shift;
            shift += 7;
            if b[0] & 0x80 == 0 {
                break;
            }
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await.ok()?;
        let mut out = vec![first[0]];
        out.extend(body);
        Some(out)
    }

    async fn silent_broker(connacks: Vec<Vec<u8>>) -> (std::net::SocketAddr, SeenFrames) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: SeenFrames = Arc::new(Mutex::new(Vec::new()));
        let seen_broker = Arc::clone(&seen);
        tokio::spawn(async move {
            for (conn, connack) in connacks.into_iter().enumerate() {
                let (mut s, _) = listener.accept().await.unwrap();
                read_frame(&mut s).await.unwrap();
                s.write_all(&connack).await.unwrap();
                let seen_conn = Arc::clone(&seen_broker);
                tokio::spawn(async move {
                    while let Some(f) = read_frame(&mut s).await {
                        seen_conn.lock().push((conn, f[0]));
                    }
                });
            }
        });
        (addr, seen)
    }

    async fn connect_to(client: &mut DirectClientInner, addr: std::net::SocketAddr) -> bool {
        use mqtt5_protocol::Transport;
        let mut transport = crate::transport::tcp::TcpTransport::from_addr(addr);
        transport.connect().await.unwrap();
        client
            .connect(TransportType::Tcp(transport))
            .await
            .unwrap()
            .session_present
    }

    fn publishes_on(seen: &SeenFrames, conn: usize) -> Vec<u8> {
        seen.lock()
            .iter()
            .filter(|(c, first)| *c == conn && first >> 4 == 3)
            .map(|(_, first)| *first)
            .collect()
    }

    fn qos(level: QoS) -> PublishOptions {
        PublishOptions {
            qos: level,
            ..Default::default()
        }
    }

    async fn claim_quota(client: &DirectClientInner, ready: &ReadyPublish) -> Option<QuotaClaim> {
        let flow = Arc::clone(client.session.read().await.flow_control());
        match ready.packet_id() {
            Some(packet_id) => Some(QuotaClaim::acquire(flow, packet_id).await.unwrap()),
            None => None,
        }
    }

    async fn send_with_claim(
        client: &DirectClientInner,
        mut ready: Box<ReadyPublish>,
        mut claim: Option<QuotaClaim>,
    ) -> usize {
        let mut restages = 0;
        loop {
            match client.transmit_publish(ready, claim).await.unwrap() {
                Transmitted::Written(_) | Transmitted::Flushing(..) => return restages,
                Transmitted::Restaged(next) => {
                    restages += 1;
                    claim = claim_quota(client, &next).await;
                    ready = next;
                }
            }
        }
    }

    #[tokio::test]
    async fn stale_quota_claim_does_not_exceed_receive_maximum_after_reconnect() {
        let receive_maximum_one =
            |session_present: u8| vec![0x20, 0x06, session_present, 0x00, 0x03, 0x21, 0x00, 0x01];
        let (addr, seen) =
            silent_broker(vec![receive_maximum_one(0), receive_maximum_one(1)]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("stale-quota").with_clean_start(false));
        connect_to(&mut client, addr).await;

        let Ok(StagedPublish::Ready(b)) = client
            .stage_publish("t/b".into(), b"b".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("publish b must stage while connected");
        };
        let flow = Arc::clone(client.session.read().await.flow_control());
        let stale_claim = claim_quota(&client, &b).await;

        assert!(connect_to(&mut client, addr).await);

        assert_eq!(send_with_claim(&client, b, stale_claim).await, 1);
        assert_eq!(flow.read().await.in_flight_count(), 1);

        let Ok(StagedPublish::Ready(c)) = client
            .stage_publish("t/c".into(), b"c".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("publish c must stage while connected");
        };
        let c_quota = tokio::time::timeout(
            Duration::from_millis(500),
            QuotaClaim::acquire(Arc::clone(&flow), c.packet_id().unwrap()),
        )
        .await;
        if let Ok(Ok(claim)) = c_quota {
            send_with_claim(&client, c, Some(claim)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let conn2 = publishes_on(&seen, 1);
        assert!(
            conn2.len() <= 1,
            "client exceeded server Receive Maximum 1 on the new connection: {conn2:x?}"
        );
    }

    #[tokio::test]
    async fn publish_waiting_across_reconnect_conforms_to_new_connection() {
        let first = vec![0x20, 0x06, 0x00, 0x00, 0x03, 0x21, 0x00, 0x01];
        let maximum_qos_one = vec![0x20, 0x05, 0x01, 0x00, 0x02, 0x24, 0x01];
        let (addr, seen) = silent_broker(vec![first, maximum_qos_one]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("reconform").with_clean_start(false));
        connect_to(&mut client, addr).await;
        let flow = Arc::clone(client.session.read().await.flow_control());

        let Ok(StagedPublish::Ready(a)) = client
            .stage_publish("t/a".into(), b"a".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("publish a must stage while connected");
        };
        let a_claim = claim_quota(&client, &a).await;
        assert_eq!(send_with_claim(&client, a, a_claim).await, 0);

        let Ok(StagedPublish::Ready(b)) = client
            .stage_publish("t/b".into(), b"b".to_vec(), qos(QoS::ExactlyOnce))
            .await
        else {
            panic!("publish b must stage while connected");
        };
        let b_id = b.packet_id().unwrap();
        let waiting_flow = Arc::clone(&flow);
        let waiting = tokio::spawn(async move { QuotaClaim::acquire(waiting_flow, b_id).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "b must wait for Receive Maximum 1");

        assert!(connect_to(&mut client, addr).await);
        let b_claim = waiting.await.unwrap().unwrap();
        assert_eq!(send_with_claim(&client, b, Some(b_claim)).await, 1);

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            publishes_on(&seen, 1),
            vec![0x3A, 0x32],
            "the replayed QoS 1 publish goes first, then b downgraded to the new Maximum QoS 1"
        );
    }

    async fn unacked_packet_ids(client: &DirectClientInner) -> Vec<u16> {
        client
            .session
            .read()
            .await
            .get_unacked_publishes()
            .iter()
            .filter_map(|publish| publish.packet_id)
            .collect()
    }

    #[tokio::test]
    async fn stale_flush_task_does_not_write_after_reconnect() {
        let resume_receive_maximum_one = vec![0x20, 0x06, 0x01, 0x00, 0x03, 0x21, 0x00, 0x01];
        let resume = vec![0x20, 0x03, 0x01, 0x00, 0x00];
        let (addr, seen) = silent_broker(vec![
            vec![0x20, 0x03, 0x00, 0x00, 0x00],
            resume_receive_maximum_one,
            resume,
        ])
        .await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("stale-flush").with_clean_start(false));
        connect_to(&mut client, addr).await;
        client.set_connected(false);
        for topic in ["t/a", "t/b"] {
            let queued = client
                .stage_publish(topic.into(), b"x".to_vec(), qos(QoS::AtLeastOnce))
                .await;
            assert!(matches!(queued, Ok(StagedPublish::Queued(_))));
        }

        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            publishes_on(&seen, 1).len(),
            1,
            "setup: a flushed, b waits for quota"
        );
        let stale_writer = Arc::clone(client.writer.as_ref().unwrap());
        let held = stale_writer.hold_transport().await;
        let flow = Arc::clone(client.session.read().await.flow_control());
        let a = unacked_packet_ids(&client).await[0];
        flow.read().await.acknowledge(a).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(connect_to(&mut client, addr).await);
        drop(held);
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            publishes_on(&seen, 1).len(),
            1,
            "the flush task of the replaced connection wrote after the reconnect"
        );
    }

    #[tokio::test]
    async fn abandoned_qos2_replay_id_is_quarantined_until_session_is_lost() {
        let first = vec![0x20, 0x03, 0x00, 0x00, 0x00];
        let resume = vec![0x20, 0x03, 0x01, 0x00, 0x00];
        let resume_maximum_qos_one = vec![0x20, 0x05, 0x01, 0x00, 0x02, 0x24, 0x01];
        let lost = vec![0x20, 0x03, 0x00, 0x00, 0x00];
        let (addr, seen) = silent_broker(vec![first, resume, resume_maximum_qos_one, lost]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("quarantine").with_clean_start(false));
        connect_to(&mut client, addr).await;
        client.set_connected(false);
        let queued = client
            .stage_publish("t/two".into(), b"x".to_vec(), qos(QoS::ExactlyOnce))
            .await;
        assert!(matches!(queued, Ok(StagedPublish::Queued(_))));

        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let abandoned = unacked_packet_ids(&client).await[0];
        assert_eq!(publishes_on(&seen, 1), vec![0x34]);

        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            publishes_on(&seen, 2).is_empty(),
            "QoS 2 replay after Maximum QoS 1"
        );
        assert!(unacked_packet_ids(&client).await.is_empty());

        let mut handed_out = false;
        for _ in 0..u16::MAX {
            let reservation = client.allocate_packet_id().await.unwrap();
            handed_out |= reservation.packet_id() == abandoned;
        }
        assert!(
            !handed_out,
            "a quarantined QoS 2 identifier was reallocated"
        );

        assert!(!connect_to(&mut client, addr).await);
        let mut released = false;
        for _ in 0..u16::MAX {
            let reservation = client.allocate_packet_id().await.unwrap();
            released |= reservation.packet_id() == abandoned;
        }
        assert!(released, "Session Present 0 must release the quarantine");
    }

    #[derive(Clone, Copy)]
    enum AckScript {
        Acknowledged,
        ReceiptRefused,
        Completed,
    }

    async fn ack_processed_while_disconnecting(script: AckScript) -> Option<PublishOutcome> {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (pid_tx, mut pid_rx) = tokio::sync::mpsc::unbounded_channel::<u16>();
        let (ack_tx, ack_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut s0, _) = listener.accept().await.unwrap();
            read_frame(&mut s0).await.unwrap();
            s0.write_all(&[0x20, 0x03, 0x00, 0x00, 0x00]).await.unwrap();
            tokio::spawn(async move { while read_frame(&mut s0).await.is_some() {} });
            let (mut s1, _) = listener.accept().await.unwrap();
            read_frame(&mut s1).await.unwrap();
            s1.write_all(&[0x20, 0x03, 0x01, 0x00, 0x00]).await.unwrap();
            let pid = loop {
                let f = read_frame(&mut s1).await.unwrap();
                if f[0] >> 4 == 3 {
                    let tlen = usize::from(u16::from_be_bytes([f[1], f[2]]));
                    break u16::from_be_bytes([f[3 + tlen], f[4 + tlen]]);
                }
            };
            let [hi, lo] = pid.to_be_bytes();
            if matches!(script, AckScript::Completed) {
                s1.write_all(&[0x50, 0x02, hi, lo]).await.unwrap();
                while read_frame(&mut s1).await.unwrap()[0] != 0x62 {}
            }
            pid_tx.send(pid).unwrap();
            ack_rx.await.unwrap();
            let ack: &[u8] = match script {
                AckScript::Acknowledged => &[0x40, 0x02, hi, lo],
                AckScript::ReceiptRefused => &[0x50, 0x03, hi, lo, 0x80],
                AckScript::Completed => &[0x70, 0x02, hi, lo],
            };
            s1.write_all(ack).await.unwrap();
            tokio::spawn(async move { while read_frame(&mut s1).await.is_some() {} });
            let (mut s2, _) = listener.accept().await.unwrap();
            read_frame(&mut s2).await.unwrap();
            s2.write_all(&[0x20, 0x03, 0x01, 0x00, 0x00]).await.unwrap();
            while read_frame(&mut s2).await.is_some() {}
        });

        let level = match script {
            AckScript::Acknowledged => QoS::AtLeastOnce,
            AckScript::ReceiptRefused | AckScript::Completed => QoS::ExactlyOnce,
        };
        let mut client =
            DirectClientInner::new(ConnectOptions::new("ack-abort").with_clean_start(false));
        connect_to(&mut client, addr).await;
        client.set_connected(false);
        let Ok(StagedPublish::Queued(handle)) = client
            .stage_publish("t/a".into(), b"a".to_vec(), qos(level))
            .await
        else {
            panic!("setup: offline publish must queue");
        };
        assert!(connect_to(&mut client, addr).await);
        pid_rx.recv().await.unwrap();

        let flow = Arc::clone(client.session.read().await.flow_control());
        let guard = Arc::clone(&flow).write_owned().await;
        ack_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(guard);
        });
        client.disconnect().await.unwrap();

        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.try_outcome()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn puback_processed_while_disconnecting_settles_the_handle() {
        assert!(matches!(
            ack_processed_while_disconnecting(AckScript::Acknowledged).await,
            Some(PublishOutcome::Delivered(Delivery::AtLeastOnce { .. }))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn refused_pubrec_processed_while_disconnecting_settles_the_handle() {
        assert_eq!(
            ack_processed_while_disconnecting(AckScript::ReceiptRefused).await,
            Some(PublishOutcome::Rejected(PublishRejection::Refused(
                ReasonCode::UnspecifiedError
            )))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pubcomp_processed_while_disconnecting_settles_the_handle() {
        assert!(matches!(
            ack_processed_while_disconnecting(AckScript::Completed).await,
            Some(PublishOutcome::Delivered(Delivery::ExactlyOnce { .. }))
        ));
    }

    #[tokio::test]
    async fn publish_staged_before_reconnect_is_restaged_even_with_a_current_quota_claim() {
        let first = vec![0x20, 0x03, 0x00, 0x00, 0x00];
        let maximum_qos_one = vec![0x20, 0x05, 0x01, 0x00, 0x02, 0x24, 0x01];
        let (addr, seen) = silent_broker(vec![first, maximum_qos_one]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("epoch-only").with_clean_start(false));
        connect_to(&mut client, addr).await;
        let Ok(StagedPublish::Ready(staged)) = client
            .stage_publish("t/e".into(), b"e".to_vec(), qos(QoS::ExactlyOnce))
            .await
        else {
            panic!("publish must stage while connected");
        };

        assert!(connect_to(&mut client, addr).await);
        let current_claim = claim_quota(&client, &staged).await;
        assert_eq!(send_with_claim(&client, staged, current_claim).await, 1);

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            publishes_on(&seen, 1),
            vec![0x32],
            "a publish staged on the previous connection must be conformed to the new Maximum QoS 1"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn abandoned_qos2_id_is_quarantined_before_it_leaves_the_session_store() {
        let first = vec![0x20, 0x03, 0x00, 0x00, 0x00];
        let resume = vec![0x20, 0x03, 0x01, 0x00, 0x00];
        let resume_maximum_qos_one = vec![0x20, 0x05, 0x01, 0x00, 0x02, 0x24, 0x01];
        let (addr, _seen) = silent_broker(vec![first, resume, resume_maximum_qos_one]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("quarantine-order").with_clean_start(false));
        connect_to(&mut client, addr).await;
        client.set_connected(false);
        let queued = client
            .stage_publish("t/two".into(), b"x".to_vec(), qos(QoS::ExactlyOnce))
            .await;
        assert!(matches!(queued, Ok(StagedPublish::Queued(_))));
        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let abandoned = unacked_packet_ids(&client).await[0];

        let ids = Arc::clone(&client.outbound_ids);
        let (locked_tx, locked_rx) = oneshot::channel::<()>();
        let (inspect_tx, inspect_rx) = std::sync::mpsc::channel::<()>();
        let (state_tx, state_rx) = oneshot::channel::<bool>();
        let holder = std::thread::spawn(move || {
            let held = ids.lock();
            let _ = locked_tx.send(());
            let _ = inspect_rx.recv();
            let _ = state_tx.send(held.holds(abandoned));
        });
        locked_rx.await.unwrap();
        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let in_store = unacked_packet_ids(&client).await.contains(&abandoned);
        inspect_tx.send(()).unwrap();
        let quarantined = state_rx.await.unwrap();
        holder.join().unwrap();

        assert!(
            in_store || quarantined,
            "packet id {abandoned} left the session store before it was quarantined; an allocation in that window could reuse it"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(client.outbound_ids.lock().holds(abandoned));
    }

    #[tokio::test]
    async fn downgraded_message_is_requeued_when_the_connection_ends_before_it_is_written() {
        let first = vec![0x20, 0x03, 0x00, 0x00, 0x00];
        let resume_maximum_qos_zero = vec![0x20, 0x05, 0x01, 0x00, 0x02, 0x24, 0x00];
        let resume = vec![0x20, 0x03, 0x01, 0x00, 0x00];
        let (addr, seen) = silent_broker(vec![first, resume_maximum_qos_zero, resume]).await;
        let mut client = DirectClientInner::new(
            ConnectOptions::new("downgrade-requeue").with_clean_start(false),
        );
        connect_to(&mut client, addr).await;
        client.set_connected(false);
        let Ok(StagedPublish::Queued(handle)) = client
            .stage_publish("t/one".into(), b"x".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("setup: offline publish must queue");
        };

        assert!(connect_to(&mut client, addr).await);
        let replaced_writer = Arc::clone(client.writer.as_ref().unwrap());
        let held = replaced_writer.hold_transport().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(connect_to(&mut client, addr).await);
        drop(held);
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(
            publishes_on(&seen, 1).is_empty(),
            "nothing reaches the replaced connection"
        );
        assert_eq!(
            publishes_on(&seen, 2),
            vec![0x32],
            "the message that never reached the wire is re-queued and sent on the next connection"
        );
        assert_eq!(handle.try_outcome(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stuck_replay_on_replaced_connection_does_not_starve_the_new_one() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: SeenFrames = Arc::new(Mutex::new(Vec::new()));
        let seen_broker = Arc::clone(&seen);
        let (hold_tx, mut hold_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let connacks = [
                vec![0x20, 0x03, 0x00, 0x00, 0x00],
                vec![0x20, 0x03, 0x01, 0x00, 0x00],
                vec![0x20, 0x03, 0x01, 0x00, 0x00],
            ];
            for (conn, connack) in connacks.into_iter().enumerate() {
                let (mut s, _) = listener.accept().await.unwrap();
                read_frame(&mut s).await.unwrap();
                s.write_all(&connack).await.unwrap();
                if conn == 1 {
                    let _ = hold_tx.send(s);
                    continue;
                }
                let seen_conn = Arc::clone(&seen_broker);
                tokio::spawn(async move {
                    while let Some(f) = read_frame(&mut s).await {
                        seen_conn.lock().push((conn, f[0]));
                    }
                });
            }
        });
        let mut client =
            DirectClientInner::new(ConnectOptions::new("stuck-replay").with_clean_start(false));
        connect_to(&mut client, addr).await;
        client.set_connected(false);
        for i in 0..64 {
            let queued = client
                .stage_publish(
                    format!("t/{i}"),
                    vec![0u8; 256 * 1024],
                    qos(QoS::AtLeastOnce),
                )
                .await;
            assert!(matches!(queued, Ok(StagedPublish::Queued(_))));
        }
        assert!(connect_to(&mut client, addr).await);
        let _held = hold_rx.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let on_new = publishes_on(&seen, 2).len();
        let Ok(StagedPublish::Ready(live)) = client
            .stage_publish("t/live".into(), b"x".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("live publish must stage");
        };
        let flow = Arc::clone(client.session.read().await.flow_control());
        let quota = tokio::time::timeout(
            Duration::from_secs(3),
            FlowControlManager::acquire_shared_send_quota(&flow, live.packet_id().unwrap()),
        )
        .await;
        assert!(
            on_new > 0 && quota.is_ok(),
            "new healthy connection is starved by a replay stuck on the replaced connection: resent on new={on_new}, live quota={quota:?}"
        );
    }

    struct ReverseCodec;

    impl crate::codec::PayloadCodec for ReverseCodec {
        fn name(&self) -> &'static str {
            "reverse"
        }

        fn content_type(&self) -> &'static str {
            "application/x-reverse"
        }

        fn encode(&self, payload: &[u8]) -> Result<bytes::Bytes> {
            Ok(payload.iter().rev().copied().collect::<Vec<u8>>().into())
        }

        fn decode(&self, payload: &[u8]) -> Result<bytes::Bytes> {
            self.encode(payload)
        }

        fn min_size_threshold(&self) -> usize {
            0
        }
    }

    fn queued_front(client: &DirectClientInner) -> PublishPacket {
        client.queued_messages.lock().front().unwrap().1
    }

    #[tokio::test]
    async fn queued_publish_is_encoded_with_the_codec() {
        let registry = Arc::new(crate::codec::CodecRegistry::new());
        registry.register(ReverseCodec);
        registry.set_default("application/x-reverse").unwrap();
        let client = DirectClientInner::new(
            ConnectOptions::new("queued-codec")
                .with_clean_start(false)
                .with_codec_registry(registry),
        );
        let Ok(StagedPublish::Queued(_)) = client
            .stage_publish("t/q".into(), b"abc".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("an offline QoS 1 publish must be queued");
        };
        let queued = queued_front(&client);
        assert_eq!(queued.payload.as_ref(), b"cba");
        assert_eq!(
            queued.properties.get_content_type().as_deref(),
            Some("application/x-reverse")
        );
    }

    fn bounded_offline_client(max_messages: usize, max_bytes: usize) -> DirectClientInner {
        let mut options = ConnectOptions::new("bounded-queue").with_clean_start(false);
        options.session_config.max_queued_messages = max_messages;
        options.session_config.max_queued_size = max_bytes;
        DirectClientInner::new(options)
    }

    async fn stage_offline(client: &DirectClientInner, payload: usize) -> Result<StagedPublish> {
        client
            .stage_publish("t/q".into(), vec![0u8; payload], qos(QoS::AtLeastOnce))
            .await
    }

    #[tokio::test]
    async fn offline_queue_refuses_a_publish_over_its_message_limit() {
        let client = bounded_offline_client(2, usize::MAX);
        for _ in 0..2 {
            assert!(matches!(
                stage_offline(&client, 1).await,
                Ok(StagedPublish::Queued(_))
            ));
        }
        let third = stage_offline(&client, 1).await;
        assert!(
            matches!(
                third,
                Err(MqttError::OfflineQueueFull {
                    max_messages: 2,
                    ..
                })
            ),
            "{third:?}"
        );
        assert_eq!(client.queued_messages.lock().len(), 2);
    }

    #[tokio::test]
    async fn offline_queue_refuses_a_publish_over_its_byte_limit() {
        let client = bounded_offline_client(usize::MAX, 300);
        assert!(matches!(
            stage_offline(&client, 200).await,
            Ok(StagedPublish::Queued(_))
        ));
        assert!(matches!(
            stage_offline(&client, 200).await,
            Err(MqttError::OfflineQueueFull { max_bytes: 300, .. })
        ));
        assert!(matches!(
            stage_offline(&client, 10).await,
            Ok(StagedPublish::Queued(_))
        ));
        assert_eq!(client.queued_messages.lock().len(), 2);
    }

    #[cfg(feature = "opentelemetry")]
    #[tokio::test]
    async fn queued_publish_carries_the_trace_context() {
        use opentelemetry::context::FutureExt;
        use opentelemetry::trace::{
            SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
        };
        let client =
            DirectClientInner::new(ConnectOptions::new("queued-trace").with_clean_start(false));
        let span = SpanContext::new(
            TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").unwrap(),
            SpanId::from_hex("b7ad6b7169203331").unwrap(),
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        );
        let context = opentelemetry::Context::new().with_remote_span_context(span);
        let Ok(StagedPublish::Queued(_)) = client
            .stage_publish("t/q".into(), b"abc".to_vec(), qos(QoS::AtLeastOnce))
            .with_context(context)
            .await
        else {
            panic!("an offline QoS 1 publish must be queued");
        };
        let queued = queued_front(&client);
        assert_eq!(
            queued.properties.get_user_property_value("traceparent"),
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
        );
    }

    #[tokio::test]
    async fn cancelled_transmit_before_store_releases_its_quota() {
        let (addr, _seen) =
            silent_broker(vec![vec![0x20, 0x06, 0x00, 0x00, 0x03, 0x21, 0x00, 0x01]]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("cancel-quota").with_clean_start(false));
        connect_to(&mut client, addr).await;
        let Ok(StagedPublish::Ready(ready)) = client
            .stage_publish("t/c".into(), b"c".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("publish must stage while connected");
        };
        let claim = claim_quota(&client, &ready).await;
        let session = Arc::clone(&client.session);
        let held = session.write().await;
        let transmit = client.transmit_publish(ready, claim);
        assert!(tokio::time::timeout(Duration::from_millis(50), transmit)
            .await
            .is_err());
        drop(held);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let flow = Arc::clone(client.session.read().await.flow_control());
        assert_eq!(flow.read().await.in_flight_count(), 0);
        assert_eq!(flow.read().await.available_permits(), 1);
    }

    #[tokio::test]
    async fn stored_publish_whose_write_fails_is_returned_detached() {
        let (addr, _seen) = silent_broker(vec![vec![0x20, 0x03, 0x00, 0x00, 0x00]]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("detached").with_clean_start(false));
        connect_to(&mut client, addr).await;
        let Ok(StagedPublish::Ready(ready)) = client
            .stage_publish("t/d".into(), b"d".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("publish must stage while connected");
        };
        let packet_id = ready.packet_id().unwrap();
        let claim = claim_quota(&client, &ready).await;
        client.writer.as_ref().unwrap().close(None).await.unwrap();

        let transmitted = client.transmit_publish(ready, claim).await;
        let Ok(Transmitted::Written(Written::Detached(handle))) = transmitted else {
            panic!("a stored publish whose write failed must come back as a pending handle");
        };
        assert_eq!(handle.try_outcome(), None);
        assert_eq!(unacked_packet_ids(&client).await, vec![packet_id]);
    }

    #[tokio::test]
    async fn disconnect_while_already_disconnected_closes_send_quota() {
        let receive_maximum_one = vec![0x20, 0x06, 0x00, 0x00, 0x03, 0x21, 0x00, 0x01];
        let (addr, _seen) = silent_broker(vec![receive_maximum_one]).await;
        let mut client =
            DirectClientInner::new(ConnectOptions::new("disconnect-quota").with_clean_start(false));
        connect_to(&mut client, addr).await;
        let Ok(StagedPublish::Ready(first)) = client
            .stage_publish("t/1".into(), b"1".to_vec(), qos(QoS::AtLeastOnce))
            .await
        else {
            panic!("publish must stage while connected");
        };
        let claim = claim_quota(&client, &first).await;
        send_with_claim(&client, first, claim).await;
        let flow = Arc::clone(client.session.read().await.flow_control());
        let waiting = tokio::spawn(async move {
            FlowControlManager::acquire_shared_send_quota(&flow, 4242).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "setup: the send quota is exhausted");

        client.set_connected(false);
        assert!(matches!(
            client.disconnect().await,
            Err(MqttError::NotConnected)
        ));
        let waited = tokio::time::timeout(Duration::from_secs(2), waiting).await;
        assert!(
            matches!(waited, Ok(Ok(Err(MqttError::NotConnected)))),
            "disconnect must release publishes waiting for send quota: {waited:?}"
        );
    }

    async fn mismatched_acknowledgement(level: QoS, ack_type: u8) -> (Vec<u8>, bool) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (frames_tx, frames_rx) = oneshot::channel::<Vec<Vec<u8>>>();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            read_frame(&mut s).await.unwrap();
            s.write_all(&[0x20, 0x03, 0x00, 0x00, 0x00]).await.unwrap();
            let pid = loop {
                let f = read_frame(&mut s).await.unwrap();
                if f[0] >> 4 == 3 {
                    let tlen = usize::from(u16::from_be_bytes([f[1], f[2]]));
                    break u16::from_be_bytes([f[3 + tlen], f[4 + tlen]]);
                }
            };
            let [hi, lo] = pid.to_be_bytes();
            s.write_all(&[ack_type, 0x02, hi, lo]).await.unwrap();
            let mut after = Vec::new();
            while let Ok(Some(f)) =
                tokio::time::timeout(Duration::from_millis(500), read_frame(&mut s)).await
            {
                after.push(f);
            }
            let _ = frames_tx.send(after);
        });
        let mut client =
            DirectClientInner::new(ConnectOptions::new("ack-mismatch").with_clean_start(false));
        connect_to(&mut client, addr).await;
        let Ok(StagedPublish::Ready(ready)) = client
            .stage_publish("t/m".into(), b"m".to_vec(), qos(level))
            .await
        else {
            panic!("publish must stage while connected");
        };
        let packet_id = ready.packet_id().unwrap();
        let claim = claim_quota(&client, &ready).await;
        send_with_claim(&client, ready, claim).await;
        let after = frames_rx.await.unwrap();
        let disconnect = after
            .into_iter()
            .find(|f| f[0] == 0xE0)
            .map(|f| f[1..].to_vec())
            .unwrap_or_default();
        let still_held = unacked_packet_ids(&client).await.contains(&packet_id);
        (disconnect, still_held)
    }

    #[tokio::test]
    async fn puback_for_qos2_publish_is_a_protocol_error() {
        let (disconnect, still_held) = mismatched_acknowledgement(QoS::ExactlyOnce, 0x40).await;
        assert_eq!(disconnect.first(), Some(&0x82));
        assert!(
            still_held,
            "a mismatched PUBACK must not release the QoS 2 state"
        );
    }

    #[tokio::test]
    async fn pubcomp_for_qos1_publish_is_a_protocol_error() {
        let (disconnect, still_held) = mismatched_acknowledgement(QoS::AtLeastOnce, 0x70).await;
        assert_eq!(disconnect.first(), Some(&0x82));
        assert!(
            still_held,
            "a mismatched PUBCOMP must not release the QoS 1 state"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn refused_pubrec_aborted_before_removal_keeps_the_publish_unsettled() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (pid_tx, mut pid_rx) = tokio::sync::mpsc::unbounded_channel::<u16>();
        let (ack_tx, ack_rx) = oneshot::channel::<()>();
        let later: SeenFrames = Arc::new(Mutex::new(Vec::new()));
        let later_broker = Arc::clone(&later);
        tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            read_frame(&mut s1).await.unwrap();
            s1.write_all(&[0x20, 0x03, 0x00, 0x00, 0x00]).await.unwrap();
            let pid = loop {
                let f = read_frame(&mut s1).await.unwrap();
                if f[0] >> 4 == 3 {
                    let tlen = usize::from(u16::from_be_bytes([f[1], f[2]]));
                    break u16::from_be_bytes([f[3 + tlen], f[4 + tlen]]);
                }
            };
            let [hi, lo] = pid.to_be_bytes();
            pid_tx.send(pid).unwrap();
            ack_rx.await.unwrap();
            s1.write_all(&[0x50, 0x03, hi, lo, 0x80]).await.unwrap();
            tokio::spawn(async move { while read_frame(&mut s1).await.is_some() {} });
            let (mut s2, _) = listener.accept().await.unwrap();
            read_frame(&mut s2).await.unwrap();
            s2.write_all(&[0x20, 0x03, 0x01, 0x00, 0x00]).await.unwrap();
            while let Some(f) = read_frame(&mut s2).await {
                later_broker.lock().push((1, f[0]));
            }
        });
        let mut client =
            DirectClientInner::new(ConnectOptions::new("pubrec-abort").with_clean_start(false));
        connect_to(&mut client, addr).await;
        let Ok(StagedPublish::Ready(ready)) = client
            .stage_publish("t/a".into(), b"a".to_vec(), qos(QoS::ExactlyOnce))
            .await
        else {
            panic!("publish must stage");
        };
        let claim = claim_quota(&client, &ready).await;
        let Ok(Transmitted::Written(Written::InFlight(in_flight))) =
            client.transmit_publish(ready, claim).await
        else {
            panic!("live publish must be in flight");
        };
        let handle = in_flight.handle.clone();
        pid_rx.recv().await.unwrap();
        let session = Arc::clone(&client.session);
        let guard = session.read_owned().await;
        ack_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let outcome_at_abort = handle.try_outcome();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(guard);
        });
        client.disconnect().await.unwrap();
        assert!(connect_to(&mut client, addr).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let resent = publishes_on(&later, 1);
        assert_eq!(
            outcome_at_abort, None,
            "a PUBREC refusal that was not applied to the session must not settle the publish"
        );
        assert!(
            !resent.is_empty(),
            "the still-stored PUBLISH is replayed on resume"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stuck_downgraded_write_does_not_block_reconnect() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: SeenFrames = Arc::new(Mutex::new(Vec::new()));
        let seen_broker = Arc::clone(&seen);
        let (hold_tx, mut hold_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let connacks = [
                vec![0x20, 0x03, 0x00, 0x00, 0x00],
                vec![0x20, 0x05, 0x01, 0x00, 0x02, 0x24, 0x00],
                vec![0x20, 0x03, 0x01, 0x00, 0x00],
            ];
            for (conn, connack) in connacks.into_iter().enumerate() {
                let (mut s, _) = listener.accept().await.unwrap();
                read_frame(&mut s).await.unwrap();
                s.write_all(&connack).await.unwrap();
                if conn == 1 {
                    let _ = hold_tx.send(s);
                    continue;
                }
                let seen_conn = Arc::clone(&seen_broker);
                tokio::spawn(async move {
                    while let Some(f) = read_frame(&mut s).await {
                        seen_conn.lock().push((conn, f[0]));
                    }
                });
            }
        });
        let mut client =
            DirectClientInner::new(ConnectOptions::new("stuck-downgrade").with_clean_start(false));
        connect_to(&mut client, addr).await;
        client.set_connected(false);
        let mut handles = Vec::new();
        for i in 0..64 {
            let Ok(StagedPublish::Queued(h)) = client
                .stage_publish(
                    format!("t/{i}"),
                    vec![0u8; 256 * 1024],
                    qos(QoS::AtLeastOnce),
                )
                .await
            else {
                panic!("queue");
            };
            handles.push(h);
        }
        assert!(connect_to(&mut client, addr).await);
        let _held = hold_rx.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let reconnected =
            tokio::time::timeout(Duration::from_secs(3), connect_to(&mut client, addr)).await;
        assert!(
            reconnected.is_ok(),
            "reconnect blocked behind a stuck downgraded write"
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let on_new = publishes_on(&seen, 2).len();
        assert!(
            on_new > 0,
            "remaining queued messages flushed on the new connection"
        );
    }

    #[tokio::test]
    async fn refused_pubrec_after_pubrel_is_a_protocol_error() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (frames_tx, frames_rx) = oneshot::channel::<Vec<Vec<u8>>>();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            read_frame(&mut s).await.unwrap();
            s.write_all(&[0x20, 0x03, 0x00, 0x00, 0x00]).await.unwrap();
            let pid = loop {
                let f = read_frame(&mut s).await.unwrap();
                if f[0] >> 4 == 3 {
                    let tlen = usize::from(u16::from_be_bytes([f[1], f[2]]));
                    break u16::from_be_bytes([f[3 + tlen], f[4 + tlen]]);
                }
            };
            let [hi, lo] = pid.to_be_bytes();
            s.write_all(&[0x50, 0x02, hi, lo]).await.unwrap();
            while read_frame(&mut s).await.unwrap()[0] != 0x62 {}
            s.write_all(&[0x50, 0x03, hi, lo, 0x80]).await.unwrap();
            let mut after = Vec::new();
            while let Ok(Some(f)) =
                tokio::time::timeout(Duration::from_millis(500), read_frame(&mut s)).await
            {
                after.push(f);
            }
            let _ = frames_tx.send(after);
        });
        let mut client = DirectClientInner::new(
            ConnectOptions::new("pubrec-after-pubrel").with_clean_start(false),
        );
        connect_to(&mut client, addr).await;
        let Ok(StagedPublish::Ready(ready)) = client
            .stage_publish("t/r".into(), b"r".to_vec(), qos(QoS::ExactlyOnce))
            .await
        else {
            panic!("publish must stage while connected");
        };
        let packet_id = ready.packet_id().unwrap();
        let claim = claim_quota(&client, &ready).await;
        send_with_claim(&client, ready, claim).await;
        let after = frames_rx.await.unwrap();
        let disconnect = after.into_iter().find(|f| f[0] == 0xE0);
        assert_eq!(
            disconnect.and_then(|f| f.get(1).copied()),
            Some(0x82),
            "an error PUBREC for an identifier already released with PUBREL is a protocol error"
        );
        assert_eq!(
            client.session.read().await.outbound_stage(packet_id),
            Some(crate::session::state::OutboundStage::AwaitingPubComp),
            "the PUBREL state must be left untouched"
        );
    }

    #[tokio::test]
    async fn acknowledgement_settled_before_loss_is_reported_as_sent() {
        let (completion, handle) = Completion::new();
        completion.delivered(Delivery::AtLeastOnce { packet_id: 9 });
        let (alive, link) = watch::channel(false);
        drop(alive);
        let settled = InFlight { handle, link }.settle().await;
        assert!(
            matches!(
                settled,
                Ok(PublishResult::Sent(Delivery::AtLeastOnce { packet_id: 9 }))
            ),
            "an acknowledgement that settled before the connection ended must win: {settled:?}"
        );
    }

    #[tokio::test]
    async fn packet_id_allocation_does_not_scan_the_offline_queue() {
        let client = DirectClientInner::new(ConnectOptions::new("offline").with_clean_start(false));
        let mut held: Vec<IdReservation> = (1..u16::MAX)
            .filter_map(|packet_id| IdReservation::claim(&client.outbound_ids, packet_id))
            .collect();
        assert_eq!(held.len(), usize::from(u16::MAX - 1));

        let start = std::time::Instant::now();
        let last = client.allocate_packet_id().await;
        let exhausted = client.allocate_packet_id().await;
        let elapsed = start.elapsed();

        assert_eq!(
            last.as_ref().ok().map(IdReservation::packet_id),
            Some(u16::MAX)
        );
        assert!(matches!(exhausted, Err(MqttError::PacketIdExhausted)));
        assert!(
            elapsed < Duration::from_secs(1),
            "allocating against a full set of reserved ids took {elapsed:?}"
        );

        held.remove(0);
        assert_eq!(
            client
                .allocate_packet_id()
                .await
                .ok()
                .map(|r| r.packet_id()),
            Some(1)
        );
    }

    async fn connect_with_a_disconnect_after_the_connack(
        client_id: &str,
        disconnect: Option<fn(&Arc<DisconnectRequests>) -> DisconnectRequest>,
        carried_out: bool,
    ) -> (Result<ConnectResult>, bool, Vec<u8>) {
        use mqtt5_protocol::Transport;
        let (addr, seen) = silent_broker(vec![vec![0x20, 0x03, 0x00, 0x00, 0x00]]).await;
        let mut client = DirectClientInner::new(ConnectOptions::new(client_id));
        let mut transport = crate::transport::tcp::TcpTransport::from_addr(addr);
        transport.connect().await.unwrap();
        let before = client.prepare_connect().await;
        let exchanged = client
            .exchange_connect_unless_disconnected(TransportType::Tcp(transport))
            .await;
        if let Some(begin) = disconnect {
            let request = begin(&client.disconnect_requests);
            if carried_out {
                request.carry_out();
            }
        }
        let result = client.finish_connect(exchanged, before).await;
        let connected = client.is_connected();
        if connected {
            client.disconnect_with_packet(false).await.ok();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let frames = seen.lock().iter().map(|(_, first)| *first).collect();
        (result, connected, frames)
    }

    #[tokio::test]
    async fn a_disconnect_carried_out_after_the_connack_stops_the_connect_with_a_disconnect() {
        let (result, connected, frames) = connect_with_a_disconnect_after_the_connack(
            "gap-graceful",
            Some(DisconnectRequests::begin),
            true,
        )
        .await;
        assert!(
            matches!(result, Err(MqttError::ConnectionError(_))),
            "{result:?}"
        );
        assert!(!connected);
        assert_eq!(frames, vec![0xE0]);
    }

    #[tokio::test]
    async fn an_abnormal_disconnect_carried_out_after_the_connack_stops_the_connect_silently() {
        let (result, connected, frames) = connect_with_a_disconnect_after_the_connack(
            "gap-abnormal",
            Some(DisconnectRequests::begin_abnormal),
            true,
        )
        .await;
        assert!(
            matches!(result, Err(MqttError::ConnectionError(_))),
            "{result:?}"
        );
        assert!(!connected);
        assert!(frames.is_empty(), "{frames:?}");
    }

    #[tokio::test]
    async fn a_disconnect_withdrawn_after_the_connack_leaves_the_connect_to_finish() {
        let (result, connected, _) = connect_with_a_disconnect_after_the_connack(
            "gap-withdrawn",
            Some(DisconnectRequests::begin),
            false,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(connected);
    }

    #[tokio::test]
    async fn control_a_connect_without_a_disconnect_finishes() {
        let (result, connected, _) =
            connect_with_a_disconnect_after_the_connack("gap-none", None, false).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(connected);
    }
}
