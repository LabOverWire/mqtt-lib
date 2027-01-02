//! Drives a client under test that runs in its own process.
//!
//! An adapter is a program that wraps one MQTT client library and speaks a
//! line protocol on its standard input and output: one JSON object per line.
//! The suite starts one adapter process for every client a test creates and
//! closes its standard input when the test drops the client; the adapter then
//! disconnects its client and exits. Anything the adapter logs goes to
//! standard error.
//!
//! The adapter's first line is a [`AdapterOutput::Hello`] with its name and the
//! labels of the client requirements it supports, such as
//! `client.automatic_reconnect`. Every line the suite sends is a [`Request`]:
//! an `id` and an `op` with the operation's fields. The first request is
//! always `create`, with the [`ConnectSpec`] of the client. The adapter answers
//! each request with an [`AdapterOutput::Reply`] carrying the same `id`, in any
//! order, and reports every application message its client receives with an
//! [`AdapterOutput::Message`]. A message received on a deferred subscription
//! carries a `deferred` id, which a later `settle` request names.
//!
//! See the `mqtt5-conformance-cli` README for the full protocol with examples.

use crate::client_sut::{
    ClientCapabilities, ClientError, ClientFuture, ClientRequirement, ClientSut, ClientSutHandle,
    ClientUnderTest, ConnectOutcome, ConnectSpec, ConnectionState, PublishOutcome, PublishSpec,
    ReceivedMessage, Settle,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};

const LINE_CAPACITY: usize = 1024;
const HELLO_TIMEOUT: Duration = Duration::from_secs(120);
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Operation {
    Create {
        spec: ConnectSpec,
    },
    Connect {
        url: String,
    },
    Publish {
        topic: String,
        payload: Vec<u8>,
        spec: PublishSpec,
    },
    Subscribe {
        filter: String,
        qos: u8,
    },
    SubscribeDeferred {
        filter: String,
        qos: u8,
    },
    Settle {
        ids: Vec<u64>,
        settle: Settle,
    },
    Unsubscribe {
        filter: String,
    },
    Disconnect,
    Reauthenticate,
    IsConnected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub operation: Operation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(serde_json::Value),
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AdapterOutput {
    Hello {
        name: String,
        capabilities: Vec<String>,
    },
    Reply {
        id: u64,
        result: Outcome,
    },
    Message {
        topic: String,
        payload: Vec<u8>,
        deferred: Option<u64>,
    },
}

fn encode_line<T: Serialize>(value: &T) -> Result<String, ClientError> {
    serde_json::to_string(value)
        .map_err(|error| ClientError(format!("cannot encode adapter line: {error}")))
}

fn spawn_adapter(program: &PathBuf) -> Result<(Child, ChildStdin, ChildStdout), ClientError> {
    let mut child = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            ClientError(format!(
                "cannot start adapter {}: {error}",
                program.display()
            ))
        })?;
    match (child.stdin.take(), child.stdout.take()) {
        (Some(stdin), Some(stdout)) => Ok((child, stdin, stdout)),
        _ => Err(ClientError(format!(
            "adapter {} has no pipes",
            program.display()
        ))),
    }
}

async fn stop_adapter(mut child: Child, stdin: ChildStdin) {
    drop(stdin);
    match tokio::time::timeout(EXIT_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => tracing::debug!(%status, "adapter exited"),
        Ok(Err(error)) => tracing::warn!(%error, "cannot wait for the adapter"),
        Err(_) => {
            tracing::warn!("adapter did not exit after its input closed, killing it");
            if let Err(error) = child.kill().await {
                tracing::warn!(%error, "cannot kill the adapter");
            }
        }
    }
}

/// A client SUT whose clients are adapter processes started from `program`.
pub struct ExternalClientSut {
    program: PathBuf,
    name: String,
    capabilities: ClientCapabilities,
}

impl ExternalClientSut {
    /// Starts `program` once to read its name and capabilities.
    ///
    /// # Errors
    /// Returns an error if the adapter cannot be started, does not send a
    /// hello line within 120 seconds, or names a capability the suite does not
    /// know.
    pub async fn start(program: impl Into<PathBuf>) -> Result<ClientSutHandle, ClientError> {
        let program = program.into();
        let (child, stdin, stdout) = spawn_adapter(&program)?;
        let mut lines = BufReader::new(stdout).lines();
        let first = tokio::time::timeout(HELLO_TIMEOUT, lines.next_line()).await;
        stop_adapter(child, stdin).await;
        let line = match first {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => {
                return Err(ClientError("adapter closed its output before hello".into()))
            }
            Ok(Err(error)) => {
                return Err(ClientError(format!("cannot read adapter hello: {error}")))
            }
            Err(_) => {
                return Err(ClientError(
                    "adapter sent no hello within 120 seconds".into(),
                ))
            }
        };
        let (name, labels) = match serde_json::from_str(&line) {
            Ok(AdapterOutput::Hello { name, capabilities }) => (name, capabilities),
            Ok(other) => {
                return Err(ClientError(format!(
                    "adapter's first line is not hello: {other:?}"
                )))
            }
            Err(error) => return Err(ClientError(format!("adapter hello {line:?}: {error}"))),
        };
        let supported = labels
            .iter()
            .map(|label| {
                ClientRequirement::from_label(label).ok_or_else(|| {
                    ClientError(format!("adapter names unknown capability {label:?}"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Arc::new(Self {
            program,
            name,
            capabilities: ClientCapabilities { supported },
        }))
    }
}

impl ClientSut for ExternalClientSut {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> ClientCapabilities {
        self.capabilities.clone()
    }

    fn create(&self, spec: ConnectSpec) -> Arc<dyn ClientUnderTest> {
        Arc::new(AdapterClient::start(&self.program, spec))
    }
}

struct Waiters {
    open: bool,
    fault: Option<ClientError>,
    replies: HashMap<u64, oneshot::Sender<Outcome>>,
}

fn fail_waiters(waiters: &Mutex<Waiters>, fault: ClientError) {
    let mut waiters = waiters.lock().unwrap_or_else(PoisonError::into_inner);
    for (_, waiter) in waiters.replies.drain() {
        if waiter.send(Outcome::Error(fault.0.clone())).is_err() {
            tracing::debug!("nobody waits for a request of a failed adapter");
        }
    }
    waiters.fault.get_or_insert(fault);
}

#[derive(Default)]
struct Inbox {
    received: Vec<ReceivedMessage>,
    deferred: Vec<u64>,
}

struct Link {
    lines: mpsc::Sender<String>,
    waiters: Arc<Mutex<Waiters>>,
    next_id: AtomicU64,
}

struct PendingReply {
    id: u64,
    receiver: oneshot::Receiver<Outcome>,
    waiters: Arc<Mutex<Waiters>>,
}

impl PendingReply {
    async fn outcome(self) -> Result<Outcome, ClientError> {
        match tokio::time::timeout(REPLY_TIMEOUT, self.receiver).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(_)) => Err(ClientError("adapter closed before replying".into())),
            Err(_) => {
                self.waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .replies
                    .remove(&self.id);
                Err(ClientError(format!(
                    "adapter did not reply to request {} within 60 seconds",
                    self.id
                )))
            }
        }
    }
}

impl Link {
    fn send(&self, operation: Operation) -> Result<PendingReply, ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let line = encode_line(&Request { id, operation })?;
        let (reply, receiver) = oneshot::channel();
        {
            let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(fault) = &waiters.fault {
                return Err(fault.clone());
            }
            if !waiters.open {
                return Err(ClientError("adapter closed its output".into()));
            }
            waiters.replies.insert(id, reply);
        }
        self.lines.try_send(line).map_err(|error| {
            self.waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .replies
                .remove(&id);
            ClientError(format!("cannot send to adapter: {error}"))
        })?;
        Ok(PendingReply {
            id,
            receiver,
            waiters: Arc::clone(&self.waiters),
        })
    }
}

type Creation = Option<Result<(), ClientError>>;

struct AdapterClient {
    link: Result<Link, ClientError>,
    inbox: Arc<Mutex<Inbox>>,
    created: watch::Receiver<Creation>,
}

impl AdapterClient {
    fn start(program: &PathBuf, spec: ConnectSpec) -> Self {
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let link = spawn_adapter(program).map(|(child, stdin, stdout)| {
            let waiters = Arc::new(Mutex::new(Waiters {
                open: true,
                fault: None,
                replies: HashMap::new(),
            }));
            let (lines, outgoing) = mpsc::channel(LINE_CAPACITY);
            tokio::spawn(write_lines(child, stdin, outgoing));
            tokio::spawn(read_lines(stdout, Arc::clone(&waiters), Arc::clone(&inbox)));
            Link {
                lines,
                waiters,
                next_id: AtomicU64::new(1),
            }
        });
        let (creation, created) = watch::channel(None);
        let client = Self {
            link,
            inbox,
            created,
        };
        let reply = client.send(Operation::Create { spec });
        let waiters = client
            .link
            .as_ref()
            .ok()
            .map(|link| Arc::clone(&link.waiters));
        tokio::spawn(async move {
            let outcome = match reply {
                Ok(reply) => reply.outcome().await,
                Err(error) => Err(error),
            };
            let result = match outcome {
                Ok(Outcome::Ok(_)) => Ok(()),
                Ok(Outcome::Error(error)) => Err(ClientError(format!(
                    "adapter refused to create the client: {error}"
                ))),
                Err(error) => Err(error),
            };
            if let (Err(fault), Some(waiters)) = (&result, waiters) {
                fail_waiters(&waiters, fault.clone());
            }
            creation.send_replace(Some(result));
        });
        client
    }

    fn send(&self, operation: Operation) -> Result<PendingReply, ClientError> {
        match &self.link {
            Ok(link) => link.send(operation),
            Err(error) => Err(error.clone()),
        }
    }

    fn call(&self, operation: Operation) -> ClientFuture<Result<serde_json::Value, ClientError>> {
        let reply = self.send(operation);
        let mut created = self.created.clone();
        Box::pin(async move {
            let reply = reply?;
            let creation = created
                .wait_for(Option::is_some)
                .await
                .map(|state| state.clone())
                .map_err(|_| ClientError("adapter client setup ended without a result".into()))?;
            if let Some(Err(error)) = creation {
                return Err(error);
            }
            match reply.outcome().await? {
                Outcome::Ok(value) => Ok(value),
                Outcome::Error(error) => Err(ClientError(error)),
            }
        })
    }

    fn call_as<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        operation: Operation,
    ) -> ClientFuture<Result<T, ClientError>> {
        let call = self.call(operation);
        Box::pin(async move {
            let value = call.await?;
            serde_json::from_value(value.clone())
                .map_err(|error| ClientError(format!("unexpected adapter result {value}: {error}")))
        })
    }
}

async fn write_lines(child: Child, mut stdin: ChildStdin, mut outgoing: mpsc::Receiver<String>) {
    while let Some(line) = outgoing.recv().await {
        let written = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await
        };
        if let Err(error) = written.await {
            tracing::warn!(%error, "cannot write to the adapter");
            break;
        }
    }
    stop_adapter(child, stdin).await;
}

async fn read_lines(stdout: ChildStdout, waiters: Arc<Mutex<Waiters>>, inbox: Arc<Mutex<Inbox>>) {
    let mut lines = BufReader::new(stdout).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(%error, "cannot read from the adapter");
                break;
            }
        };
        match serde_json::from_str::<AdapterOutput>(&line) {
            Ok(AdapterOutput::Hello { .. }) => {}
            Ok(AdapterOutput::Reply { id, result }) => {
                let waiter = waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .replies
                    .remove(&id);
                if let Some(waiter) = waiter {
                    if waiter.send(result).is_err() {
                        tracing::debug!(id, "nobody waits for this adapter reply");
                    }
                } else {
                    tracing::warn!(id, "adapter replied to an unknown request");
                }
            }
            Ok(AdapterOutput::Message {
                topic,
                payload,
                deferred,
            }) => {
                let mut inbox = inbox.lock().unwrap_or_else(PoisonError::into_inner);
                inbox.received.push(ReceivedMessage { topic, payload });
                inbox.deferred.extend(deferred);
            }
            Err(error) => fail_waiters(
                &waiters,
                ClientError(format!("adapter sent an unreadable line {line:?}: {error}")),
            ),
        }
    }
    let mut waiters = waiters.lock().unwrap_or_else(PoisonError::into_inner);
    waiters.open = false;
    for (_, waiter) in waiters.replies.drain() {
        if waiter
            .send(Outcome::Error("adapter closed its output".into()))
            .is_err()
        {
            tracing::debug!("nobody waits for a request the adapter left unanswered");
        }
    }
}

impl ClientUnderTest for AdapterClient {
    fn connect(&self, url: &str) -> ClientFuture<Result<ConnectOutcome, ClientError>> {
        self.call_as(Operation::Connect {
            url: url.to_owned(),
        })
    }

    fn publish(
        &self,
        topic: &str,
        payload: &[u8],
        spec: PublishSpec,
    ) -> ClientFuture<Result<PublishOutcome, ClientError>> {
        self.call_as(Operation::Publish {
            topic: topic.to_owned(),
            payload: payload.to_vec(),
            spec,
        })
    }

    fn subscribe(&self, filter: &str, qos: u8) -> ClientFuture<Result<(), ClientError>> {
        self.call_as(Operation::Subscribe {
            filter: filter.to_owned(),
            qos,
        })
    }

    fn subscribe_deferred(&self, filter: &str, qos: u8) -> ClientFuture<Result<(), ClientError>> {
        self.call_as(Operation::SubscribeDeferred {
            filter: filter.to_owned(),
            qos,
        })
    }

    fn settle_deferred(&self, settle: Settle) -> ClientFuture<Result<usize, ClientError>> {
        let ids = std::mem::take(
            &mut self
                .inbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .deferred,
        );
        self.call_as(Operation::Settle { ids, settle })
    }

    fn settle_newest_deferred(&self, settle: Settle) -> ClientFuture<Result<usize, ClientError>> {
        let newest = self
            .inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deferred
            .pop();
        self.call_as(Operation::Settle {
            ids: newest.into_iter().collect(),
            settle,
        })
    }

    fn unsubscribe(&self, filter: &str) -> ClientFuture<Result<(), ClientError>> {
        self.call_as(Operation::Unsubscribe {
            filter: filter.to_owned(),
        })
    }

    fn disconnect(&self) -> ClientFuture<Result<(), ClientError>> {
        self.call_as(Operation::Disconnect)
    }

    fn reauthenticate(&self) -> ClientFuture<Result<(), ClientError>> {
        self.call_as(Operation::Reauthenticate)
    }

    fn connection_state(&self) -> ClientFuture<Result<ConnectionState, ClientError>> {
        let call = self.call_as::<bool>(Operation::IsConnected);
        Box::pin(async move { call.await.map(ConnectionState::from) })
    }

    fn received(&self) -> Result<Vec<ReceivedMessage>, ClientError> {
        let link = self.link.as_ref().map_err(Clone::clone)?;
        if let Some(fault) = &link
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fault
        {
            return Err(fault.clone());
        }
        Ok(self
            .inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .received
            .clone())
    }
}

#[cfg(feature = "inprocess-fixture")]
pub use serve::serve_mqtt5_adapter;

#[cfg(feature = "inprocess-fixture")]
mod serve {
    use super::{encode_line, AdapterOutput, Operation, Outcome, Request};
    use crate::client_sut::inprocess::{mqtt5_capabilities, settle_token, Inbox, Mqtt5Client};
    use crate::client_sut::{ReceivedMessage, Settle};
    use mqtt5::AckToken;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::sync::mpsc;
    use tokio::task::JoinSet;

    struct StreamInbox {
        lines: mpsc::UnboundedSender<String>,
        deferred: Mutex<Vec<(u64, AckToken)>>,
        next_deferred: AtomicU64,
    }

    impl StreamInbox {
        fn settle_ids(&self, ids: &[u64], settle: Settle) -> usize {
            let tokens: Vec<AckToken> = {
                let mut deferred = self.deferred.lock().unwrap_or_else(PoisonError::into_inner);
                let (chosen, kept) = deferred.drain(..).partition(|(id, _)| ids.contains(id));
                *deferred = kept;
                chosen
                    .into_iter()
                    .map(|(_, token)| token)
                    .collect::<Vec<_>>()
            };
            let settled = tokens.len();
            for token in tokens {
                settle_token(token, settle);
            }
            settled
        }
    }

    impl Inbox for StreamInbox {
        fn deliver(&self, message: ReceivedMessage, token: Option<AckToken>) {
            let deferred = token.map(|token| {
                let id = self.next_deferred.fetch_add(1, Ordering::Relaxed);
                self.deferred
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((id, token));
                id
            });
            let event = AdapterOutput::Message {
                topic: message.topic,
                payload: message.payload,
                deferred,
            };
            match encode_line(&event) {
                Ok(line) => {
                    if let Err(error) = self.lines.send(line) {
                        tracing::warn!(%error, "cannot report a received message");
                    }
                }
                Err(error) => tracing::warn!(error = %error.0, "cannot encode a received message"),
            }
        }
    }

    type Client = Arc<Mqtt5Client<StreamInbox>>;

    async fn perform(client: Client, operation: Operation) -> Outcome {
        let result = match operation {
            Operation::Connect { url } => client
                .connect(&url)
                .await
                .map(|outcome| serde_json::json!(outcome)),
            Operation::Publish {
                topic,
                payload,
                spec,
            } => client
                .publish(&topic, &payload, spec)
                .await
                .map(|outcome| serde_json::json!(outcome)),
            Operation::Subscribe { filter, qos } => client
                .subscribe(&filter, qos)
                .await
                .map(|()| serde_json::Value::Null),
            Operation::SubscribeDeferred { filter, qos } => client
                .subscribe_deferred(&filter, qos)
                .await
                .map(|()| serde_json::Value::Null),
            Operation::Unsubscribe { filter } => client
                .unsubscribe(&filter)
                .await
                .map(|()| serde_json::Value::Null),
            Operation::Disconnect => client.disconnect().await.map(|()| serde_json::Value::Null),
            Operation::Reauthenticate => client
                .reauthenticate()
                .await
                .map(|()| serde_json::Value::Null),
            Operation::IsConnected => Ok(serde_json::json!(client.is_connected().await)),
            Operation::Create { .. } | Operation::Settle { .. } => {
                return Outcome::Error("not an asynchronous operation".into())
            }
        };
        match result {
            Ok(value) => Outcome::Ok(value),
            Err(error) => Outcome::Error(error.0),
        }
    }

    fn request_id(line: &str) -> Option<u64> {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()?
            .get("id")?
            .as_u64()
    }

    fn reply(lines: &mpsc::UnboundedSender<String>, id: u64, result: Outcome) {
        match encode_line(&AdapterOutput::Reply { id, result }) {
            Ok(line) => {
                if lines.send(line).is_err() {
                    tracing::debug!(id, "output closed before the reply");
                }
            }
            Err(error) => tracing::warn!(error = %error.0, id, "cannot encode a reply"),
        }
    }

    async fn write_output<W: AsyncWrite + Unpin>(
        mut output: W,
        mut lines: mpsc::UnboundedReceiver<String>,
    ) -> std::io::Result<()> {
        while let Some(line) = lines.recv().await {
            output.write_all(line.as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
        }
        Ok(())
    }

    /// Serves the adapter protocol for the in-process mqtt5 client until
    /// `input` ends, then disconnects the client.
    ///
    /// # Errors
    /// Returns an error if reading `input` or writing `output` fails.
    pub async fn serve_mqtt5_adapter<R, W>(input: R, output: W) -> std::io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (lines, outgoing) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_output(output, outgoing));
        let hello = AdapterOutput::Hello {
            name: "mqtt5".to_owned(),
            capabilities: mqtt5_capabilities()
                .supported
                .iter()
                .map(|requirement| requirement.label().to_owned())
                .collect(),
        };
        let hello = encode_line(&hello).map_err(|error| std::io::Error::other(error.0))?;
        lines.send(hello).map_err(std::io::Error::other)?;

        let mut client: Option<(Client, Arc<StreamInbox>)> = None;
        let mut calls = JoinSet::new();
        let mut input = input.lines();
        while let Some(line) = input.next_line().await? {
            while calls.try_join_next().is_some() {}
            let Request { id, operation } = match serde_json::from_str(&line) {
                Ok(request) => request,
                Err(error) => {
                    tracing::warn!(%error, line, "unreadable request");
                    if let Some(id) = request_id(&line) {
                        reply(
                            &lines,
                            id,
                            Outcome::Error(format!("unreadable request: {error}")),
                        );
                    }
                    continue;
                }
            };
            match (operation, &client) {
                (Operation::Create { spec }, None) => {
                    let inbox = Arc::new(StreamInbox {
                        lines: lines.clone(),
                        deferred: Mutex::new(Vec::new()),
                        next_deferred: AtomicU64::new(1),
                    });
                    client = Some((Arc::new(Mqtt5Client::new(spec, Arc::clone(&inbox))), inbox));
                    reply(&lines, id, Outcome::Ok(serde_json::Value::Null));
                }
                (Operation::Create { .. }, Some(_)) => {
                    reply(&lines, id, Outcome::Error("client already created".into()));
                }
                (_, None) => {
                    reply(&lines, id, Outcome::Error("no client created".into()));
                }
                (Operation::Settle { ids, settle }, Some((_, inbox))) => {
                    let settled = inbox.settle_ids(&ids, settle);
                    reply(&lines, id, Outcome::Ok(serde_json::json!(settled)));
                }
                (operation, Some((mqtt5, _))) => {
                    let mqtt5 = Arc::clone(mqtt5);
                    let lines = lines.clone();
                    calls.spawn(async move {
                        let result = perform(mqtt5, operation).await;
                        reply(&lines, id, result);
                    });
                }
            }
        }
        calls.shutdown().await;
        if let Some((mqtt5, _)) = client.take() {
            if let Err(error) = mqtt5.disconnect().await {
                tracing::debug!(error = %error.0, "client was not connected at the end of input");
            }
        }
        drop(lines);
        writer.await.map_err(std::io::Error::other)?
    }
}
