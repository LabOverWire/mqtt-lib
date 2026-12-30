use anyhow::{Context, Result};
use bebytes::BeBytes;
use clap::{Args, ValueEnum};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use mqtt5::time::Duration;
use mqtt5::{ConnectOptions, MqttClient, PublishOptions, PublishOutcome, QoS};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::time::Instant;

use super::client_args::uses_tls;
use super::parsers::{parse_duration_secs, parse_stream_strategy};

mod stream_sub;

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum BenchMode {
    #[default]
    Throughput,
    Latency,
    Connections,
    HolBlocking,
}

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum PayloadFormat {
    #[default]
    Raw,
    Json,
    Bebytes,
    CompressedJson,
}

const MAX_BENCH_SECS: u64 = 365 * 24 * 60 * 60;

#[derive(Args)]
pub struct BenchCommand {
    #[arg(long, value_enum, default_value = "throughput")]
    pub mode: BenchMode,

    #[arg(long, default_value = "10", value_parser = clap::value_parser!(u64).range(..=MAX_BENCH_SECS))]
    pub duration: u64,

    #[arg(long, default_value = "2", value_parser = clap::value_parser!(u64).range(..=MAX_BENCH_SECS))]
    pub warmup: u64,

    #[arg(long, default_value = "64")]
    pub payload_size: usize,

    #[arg(long, short, default_value = "bench/test")]
    pub topic: String,

    #[arg(
        long,
        short = 'f',
        help = "Topic filter for subscriptions (defaults to topic)"
    )]
    pub filter: Option<String>,

    #[arg(long, short, default_value = "0", value_parser = parse_qos)]
    pub qos: QoS,

    /// Full broker URL for TLS/WebSocket/QUIC (e.g., <mqtts://host:8883>, <wss://host/mqtt>)
    #[arg(long, short = 'U', conflicts_with_all = &["host", "port"])]
    pub url: Option<String>,

    /// Broker hostname (builds mqtt:// URL, use --url for TLS/WebSocket/QUIC)
    #[arg(long, short = 'H', default_value = "localhost")]
    pub host: String,

    /// Broker port (used with --host)
    #[arg(long, short, default_value = "1883")]
    pub port: u16,

    #[arg(long, short)]
    pub client_id: Option<String>,

    #[arg(long, default_value = "1")]
    pub publishers: usize,

    #[arg(long, default_value = "1")]
    pub subscribers: usize,

    #[arg(long, default_value = "10")]
    pub concurrency: usize,

    #[arg(long)]
    pub insecure: bool,

    #[arg(long)]
    pub ca_cert: Option<PathBuf>,

    #[arg(long)]
    pub cert: Option<PathBuf>,

    #[arg(long)]
    pub key: Option<PathBuf>,

    #[command(flatten)]
    pub quic: QuicArgs,

    #[arg(
        long,
        help = "HOL mode: each subscriber connection makes one subscription to bench/hol/# instead of one per topic; the topic index is taken from the received topic name. With --sub-connections N every message is received N times"
    )]
    pub hol_wildcard: bool,

    #[arg(
        long,
        help = "HOL mode over quic:// or quics:// only: subscribers are a minimal QUIC client that opens one bidirectional stream per subscription, sends that QoS 0 SUBSCRIBE on it and reads the SUBACK and the deliveries from it; the trace stream_id is the QUIC stream ID. A refused SUBACK, a stream that takes over 10s to subscribe or a stream that ends early fails the run"
    )]
    pub hol_subscription_streams: bool,

    #[arg(
        long,
        help = "Separate URL for publishers in HOL mode (e.g., mqtt://host:1883)"
    )]
    pub pub_url: Option<String>,

    #[arg(
        long,
        help = "Number of distinct topics. Throughput mode: topics are distributed round-robin across --publishers connections (unset = one topic per publisher connection, the original behaviour); --publishers 1 --topics N puts N topics on a single connection. HOL mode: number of topics distributed across --pub-connections (unset = 4)"
    )]
    pub topics: Option<usize>,

    #[arg(
        long,
        default_value = "1",
        help = "HOL mode: number of publisher connections; topics are distributed round-robin across them (1 = single-connection baseline, topics == pub-connections = one connection per topic)"
    )]
    pub pub_connections: usize,

    #[arg(
        long,
        default_value = "1",
        help = "HOL mode: number of subscriber connections; topics are distributed round-robin across them"
    )]
    pub sub_connections: usize,

    #[arg(
        long,
        default_value = "0",
        help = "Target offered rate in msg/s. Throughput mode: 0 saturates (offer as fast as the window allows); a positive value paces the publishers to that aggregate rate on an absolute-deadline schedule, which is how you measure a steady state without building a broker backlog. Latency/HOL modes: per-pump send rate"
    )]
    pub rate: u64,

    #[arg(
        long,
        default_value = "32",
        help = "Throughput/HOL mode: concurrent in-flight publishes per publisher connection. For QoS1/2 this is the pipelining depth (raise toward the broker's Receive Maximum). For QoS0 it does NOT pipeline (one writer per connection) — scale --publishers instead. To measure broker capacity, raise concurrency until delivered rate plateaus while the load host keeps CPU headroom"
    )]
    pub inflight: usize,

    #[arg(
        long,
        default_value = "0.1",
        help = "Throughput mode: fraction of per-second samples dropped from each end (ramp-up/tail) before computing steady-state throughput"
    )]
    pub steady_trim: f64,

    #[arg(long, value_enum, default_value = "raw")]
    pub payload_format: PayloadFormat,

    #[arg(long)]
    pub trace_dir: Option<PathBuf>,
}

#[derive(Args, Clone, Copy)]
pub struct QuicArgs {
    #[arg(
        id = "quic_stream_strategy",
        long = "quic-stream-strategy",
        value_name = "QUIC_STREAM_STRATEGY",
        value_parser = parse_stream_strategy
    )]
    pub stream_strategy: Option<mqtt5::transport::StreamStrategy>,

    #[arg(id = "quic_flow_headers", long = "quic-flow-headers")]
    pub flow_headers: bool,

    #[arg(
        id = "quic_flow_expire",
        long = "quic-flow-expire",
        value_name = "QUIC_FLOW_EXPIRE",
        default_value = "300",
        value_parser = parse_duration_secs
    )]
    pub flow_expire: u64,

    #[arg(
        id = "quic_max_streams",
        long = "quic-max-streams",
        value_name = "QUIC_MAX_STREAMS"
    )]
    pub max_streams: Option<usize>,

    #[arg(id = "quic_datagrams", long = "quic-datagrams")]
    pub datagrams: bool,

    #[arg(
        id = "quic_connect_timeout",
        long = "quic-connect-timeout",
        value_name = "QUIC_CONNECT_TIMEOUT",
        default_value = "30",
        value_parser = parse_duration_secs
    )]
    pub connect_timeout: u64,

    #[arg(id = "quic_early_data", long = "quic-early-data")]
    pub early_data: bool,
}

impl QuicArgs {
    async fn apply(&self, client: &MqttClient) {
        if let Some(strategy) = self.stream_strategy {
            client.set_quic_stream_strategy(strategy).await;
        }
        if self.flow_headers {
            client.set_quic_flow_headers(true).await;
        }
        client
            .set_quic_flow_expire(std::time::Duration::from_secs(self.flow_expire))
            .await;
        if let Some(max) = self.max_streams {
            client.set_quic_max_streams(Some(max)).await;
        }
        if self.datagrams {
            client.set_quic_datagrams(true).await;
        }
        client
            .set_quic_connect_timeout(Duration::from_secs(self.connect_timeout))
            .await;
        if self.early_data {
            client.set_quic_early_data(true).await;
        }
    }
}

fn parse_qos(s: &str) -> Result<QoS, String> {
    match s {
        "0" => Ok(QoS::AtMostOnce),
        "1" => Ok(QoS::AtLeastOnce),
        "2" => Ok(QoS::ExactlyOnce),
        _ => Err(format!("QoS must be 0, 1, or 2, got: {s}")),
    }
}

fn format_name(fmt: PayloadFormat) -> String {
    match fmt {
        PayloadFormat::Raw => "raw",
        PayloadFormat::Json => "json",
        PayloadFormat::Bebytes => "bebytes",
        PayloadFormat::CompressedJson => "compressed-json",
    }
    .to_string()
}

#[derive(Serialize, Deserialize)]
struct JsonPayload {
    ts: u64,
    seq: u32,
    dev: u32,
    readings: Vec<f64>,
}

#[derive(BeBytes)]
struct BebytesHeader {
    timestamp_ns: u64,
    sequence: u32,
    device_id: u32,
}

const BEBYTES_HEADER_SIZE: usize = 16;

fn readings_count(payload_size: usize) -> usize {
    payload_size.saturating_sub(BEBYTES_HEADER_SIZE) / 8
}

fn encode_payload(format: PayloadFormat, payload_size: usize, sequence: u32) -> Vec<u8> {
    encode_payload_at(format, payload_size, sequence, nanos_as_u64())
}

fn encode_payload_at(
    format: PayloadFormat,
    payload_size: usize,
    sequence: u32,
    ts: u64,
) -> Vec<u8> {
    match format {
        PayloadFormat::Raw => {
            let size = payload_size.max(12);
            let mut buf = vec![0u8; size];
            buf[0..8].copy_from_slice(&ts.to_be_bytes());
            buf[8..12].copy_from_slice(&sequence.to_be_bytes());
            buf
        }
        PayloadFormat::Json => {
            let count = readings_count(payload_size);
            let readings = vec![0.0f64; count];
            let payload = JsonPayload {
                ts,
                seq: sequence,
                dev: 1,
                readings,
            };
            serde_json::to_vec(&payload).unwrap_or_default()
        }
        PayloadFormat::Bebytes => {
            let header = BebytesHeader {
                timestamp_ns: ts,
                sequence,
                device_id: 1,
            };
            let mut buf = header.to_be_bytes();
            let count = readings_count(payload_size);
            for _ in 0..count {
                buf.extend_from_slice(&0.0f64.to_be_bytes());
            }
            buf
        }
        PayloadFormat::CompressedJson => {
            let count = readings_count(payload_size);
            let readings = vec![0.0f64; count];
            let payload = JsonPayload {
                ts,
                seq: sequence,
                dev: 1,
                readings,
            };
            let json_bytes = serde_json::to_vec(&payload).unwrap_or_default();
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(&json_bytes).ok();
            encoder.finish().unwrap_or_default()
        }
    }
}

fn decode_timestamp(format: PayloadFormat, payload: &[u8]) -> u64 {
    match format {
        PayloadFormat::Raw => payload
            .first_chunk::<8>()
            .map_or(0, |bytes| u64::from_be_bytes(*bytes)),
        PayloadFormat::Json => serde_json::from_slice::<JsonPayload>(payload).map_or(0, |p| p.ts),
        PayloadFormat::Bebytes => {
            if payload.len() >= BEBYTES_HEADER_SIZE {
                BebytesHeader::try_from_be_bytes(payload).map_or(0, |(h, _)| h.timestamp_ns)
            } else {
                0
            }
        }
        PayloadFormat::CompressedJson => {
            let mut decoder = GzDecoder::new(payload);
            let mut json_bytes = Vec::new();
            if decoder.read_to_end(&mut json_bytes).is_ok() {
                serde_json::from_slice::<JsonPayload>(&json_bytes).map_or(0, |p| p.ts)
            } else {
                0
            }
        }
    }
}

fn decode_sequence(format: PayloadFormat, payload: &[u8]) -> u32 {
    match format {
        PayloadFormat::Raw => payload
            .get(8..)
            .and_then(<[u8]>::first_chunk::<4>)
            .map_or(0, |bytes| u32::from_be_bytes(*bytes)),
        PayloadFormat::Json => serde_json::from_slice::<JsonPayload>(payload).map_or(0, |p| p.seq),
        PayloadFormat::Bebytes => {
            if payload.len() >= BEBYTES_HEADER_SIZE {
                BebytesHeader::try_from_be_bytes(payload).map_or(0, |(h, _)| h.sequence)
            } else {
                0
            }
        }
        PayloadFormat::CompressedJson => {
            let mut decoder = GzDecoder::new(payload);
            let mut json_bytes = Vec::new();
            if decoder.read_to_end(&mut json_bytes).is_ok() {
                serde_json::from_slice::<JsonPayload>(&json_bytes).map_or(0, |p| p.seq)
            } else {
                0
            }
        }
    }
}

#[derive(Serialize)]
struct BenchConfig {
    duration_secs: u64,
    warmup_secs: u64,
    payload_size: usize,
    qos: u8,
    topic: String,
    filter: String,
    publishers: usize,
    subscribers: usize,
    topics: usize,
    transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    quic_stream_strategy: Option<String>,
    quic_datagrams: bool,
    quic_flow_headers: bool,
    rate: u64,
    inflight: usize,
    steady_trim: f64,
    #[serde(flatten)]
    hol: HolConfig,
    payload_format: String,
    actual_payload_bytes: usize,
}

#[derive(Serialize)]
struct HolConfig {
    #[serde(rename = "hol_pub_connections")]
    pub_connections: usize,
    #[serde(rename = "hol_sub_connections")]
    sub_connections: usize,
    #[serde(rename = "hol_wildcard", skip_serializing_if = "std::ops::Not::not")]
    wildcard: bool,
    #[serde(
        rename = "hol_subscription_streams",
        skip_serializing_if = "std::ops::Not::not"
    )]
    subscription_streams: bool,
}

#[derive(Serialize)]
struct ThroughputResults {
    published: u64,
    received: u64,
    elapsed_secs: f64,
    offered_rate: f64,
    throughput_avg: f64,
    throughput_steady: f64,
    delivered_ratio: f64,
    samples: Vec<u64>,
    offered_samples: Vec<u64>,
}

#[derive(Serialize)]
struct LatencyResults {
    messages: u64,
    min_us: u64,
    max_us: u64,
    avg_us: f64,
    p50_us: u64,
    p95_us: u64,
    p99_us: u64,
    samples: Vec<u64>,
}

#[derive(Serialize)]
struct ConnectionResults {
    total_connections: u64,
    successful: u64,
    failed: u64,
    elapsed_secs: f64,
    connections_per_sec: f64,
    avg_connect_us: f64,
    p50_connect_us: u64,
    p95_connect_us: u64,
    p99_connect_us: u64,
    samples: Vec<u64>,
}

#[derive(Clone)]
struct TimestampedSample {
    received_at_us: u64,
    latency_us: u64,
    conn_idx: u16,
}

#[derive(Serialize)]
struct TopicLatencyResult {
    topic: String,
    messages: u64,
    rate: f64,
    p50_us: u64,
    p95_us: u64,
    p99_us: u64,
}

#[derive(Serialize)]
struct HolBlockingResults {
    topics: Vec<TopicLatencyResult>,
    windowed_correlation: f64,
    detrended_correlation: f64,
    raw_correlation: f64,
    inter_topic_spread_mean_us: f64,
    inter_topic_spread_p95_us: f64,
    inter_topic_spread_max_us: f64,
    window_size_ms: u64,
    window_count: usize,
    total_messages: u64,
    measured_rate: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    inter_arrival_cluster_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spike_isolation_ratio: Option<f64>,
}

struct TraceRecord {
    topic_idx: u16,
    seq: u32,
    publish_ns: u64,
    receive_ns: u64,
    latency_us: u64,
    stream_id: u64,
    conn_idx: u16,
}

struct StatsRecord {
    timestamp_ns: u64,
    rtt_us: u64,
    cwnd: u64,
    lost_packets: u64,
    congestion_events: u64,
    sent_packets: u64,
    stream_data_blocked: u64,
    data_blocked: u64,
}

#[derive(Serialize)]
#[serde(untagged)]
enum BenchResults {
    Throughput(ThroughputResults),
    Latency(LatencyResults),
    Connections(ConnectionResults),
    HolBlocking(HolBlockingResults),
}

#[derive(Serialize)]
struct BenchOutput {
    mode: String,
    config: BenchConfig,
    results: BenchResults,
}

pub async fn execute(cmd: BenchCommand, verbose: bool, debug: bool) -> Result<()> {
    crate::init_basic_tracing(verbose, debug);

    if cmd.hol_subscription_streams && !matches!(cmd.mode, BenchMode::HolBlocking) {
        anyhow::bail!("--hol-subscription-streams needs --mode hol-blocking");
    }
    if cmd.hol_subscription_streams {
        stream_sub::quic_url(&broker_url(&cmd))?;
        if cmd.qos != QoS::AtMostOnce {
            anyhow::bail!(
                "--hol-subscription-streams subscribes at QoS 0 only; use --qos 0 with it"
            );
        }
    }
    match cmd.mode {
        BenchMode::Throughput => run_throughput(cmd).await,
        BenchMode::Latency => run_latency(cmd).await,
        BenchMode::Connections => run_connections(cmd).await,
        BenchMode::HolBlocking => run_hol_blocking(cmd).await,
    }
}

fn broker_url(cmd: &BenchCommand) -> String {
    cmd.url
        .clone()
        .unwrap_or_else(|| format!("mqtt://{}:{}", cmd.host, cmd.port))
}

fn transport_from_url(url: &str) -> String {
    url.split("://").next().unwrap_or("tcp").to_string()
}

fn strategy_display(s: mqtt5::transport::StreamStrategy) -> String {
    match s {
        mqtt5::transport::StreamStrategy::ControlOnly => "control-only".to_string(),
        mqtt5::transport::StreamStrategy::DataPerPublish => "per-publish".to_string(),
        _ => "per-topic".to_string(),
    }
}

fn resolved_topics(cmd: &BenchCommand) -> usize {
    match cmd.mode {
        BenchMode::HolBlocking => cmd.topics.unwrap_or(4),
        _ => cmd.topics.unwrap_or(cmd.publishers),
    }
}

fn bench_config(cmd: &BenchCommand, url: &str) -> BenchConfig {
    let filter = cmd.filter.clone().unwrap_or_else(|| cmd.topic.clone());
    let sample = encode_payload(cmd.payload_format, cmd.payload_size, 0);
    BenchConfig {
        duration_secs: cmd.duration,
        warmup_secs: cmd.warmup,
        payload_size: cmd.payload_size,
        qos: cmd.qos as u8,
        topic: cmd.topic.clone(),
        filter,
        publishers: cmd.publishers,
        subscribers: cmd.subscribers,
        topics: resolved_topics(cmd),
        transport: transport_from_url(url),
        quic_stream_strategy: cmd.quic.stream_strategy.map(strategy_display),
        quic_datagrams: cmd.quic.datagrams,
        quic_flow_headers: cmd.quic.flow_headers,
        rate: cmd.rate,
        inflight: cmd.inflight,
        steady_trim: cmd.steady_trim,
        hol: HolConfig {
            pub_connections: cmd.pub_connections,
            sub_connections: cmd.sub_connections,
            wildcard: cmd.hol_wildcard,
            subscription_streams: cmd.hol_subscription_streams,
        },
        payload_format: format_name(cmd.payload_format),
        actual_payload_bytes: sample.len(),
    }
}

fn base_client_id(cmd: &BenchCommand, prefix: &str) -> String {
    cmd.client_id
        .clone()
        .unwrap_or_else(|| format!("mqttv5-{prefix}-{}", rand::rng().random::<u32>()))
}

async fn configure_transport(client: &MqttClient, cmd: &BenchCommand, url: &str) -> Result<()> {
    if cmd.insecure {
        client.set_insecure_tls(true).await;
    }
    cmd.quic.apply(client).await;
    let is_secure = uses_tls(url);
    let has_certs = cmd.cert.is_some() || cmd.key.is_some() || cmd.ca_cert.is_some();
    if is_secure && has_certs {
        let cert_pem = if let Some(p) = &cmd.cert {
            Some(
                std::fs::read(p)
                    .with_context(|| format!("failed to read cert: {}", p.display()))?,
            )
        } else {
            None
        };
        let key_pem = if let Some(p) = &cmd.key {
            Some(std::fs::read(p).with_context(|| format!("failed to read key: {}", p.display()))?)
        } else {
            None
        };
        let ca_pem = if let Some(p) = &cmd.ca_cert {
            Some(
                std::fs::read(p)
                    .with_context(|| format!("failed to read CA cert: {}", p.display()))?,
            )
        } else {
            None
        };
        client
            .set_tls_config(cert_pem, key_pem, ca_pem)
            .await
            .context("Failed to load TLS certificates")?;
    }
    Ok(())
}

async fn connect_client(client_id: String, url: &str, cmd: &BenchCommand) -> Result<MqttClient> {
    let client = MqttClient::new(&client_id);
    configure_transport(&client, cmd, url).await?;
    let options = ConnectOptions::new(client_id)
        .with_clean_start(true)
        .with_keep_alive(Duration::from_secs(30));
    client
        .connect_with_options(url, options)
        .await
        .context("failed to connect")?;
    Ok(client)
}

fn lock_or_recover<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const TWO_POW_32: f64 = 4_294_967_296.0;

fn as_f64_lossy(value: u64) -> f64 {
    let [h0, h1, h2, h3, l0, l1, l2, l3] = value.to_be_bytes();
    let high = u32::from_be_bytes([h0, h1, h2, h3]);
    let low = u32::from_be_bytes([l0, l1, l2, l3]);
    f64::from(high) * TWO_POW_32 + f64::from(low)
}

fn usize_as_f64_lossy(value: usize) -> f64 {
    as_f64_lossy(value as u64)
}

fn nanos_as_u64() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |since_epoch| {
            u64::try_from(since_epoch.as_nanos()).unwrap_or(u64::MAX)
        })
}

fn micros_as_u64(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn percentile_stats(sorted: &[u64]) -> (f64, u64, u64, u64) {
    if sorted.is_empty() {
        return (0.0, 0, 0, 0);
    }
    let avg = as_f64_lossy(sorted.iter().sum::<u64>()) / usize_as_f64_lossy(sorted.len());
    let p50 = sorted[sorted.len() * 50 / 100];
    let p95 = sorted[sorted.len() * 95 / 100];
    let p99 = sorted[sorted.len() * 99 / 100];
    (avg, p50, p95, p99)
}

struct LoadConfig {
    num_topics: usize,
    format: PayloadFormat,
    payload_size: usize,
    qos: QoS,
    inflight: usize,
    rate: u64,
}

fn spawn_load(
    pub_clients: &[MqttClient],
    topic_base: &str,
    cfg: &LoadConfig,
    running: &Arc<std::sync::atomic::AtomicBool>,
    offered: &Arc<AtomicU64>,
    completed: &Arc<AtomicU64>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let num_conns = pub_clients.len();
    if num_conns == 0 || cfg.num_topics == 0 {
        return Vec::new();
    }
    let workers_per_conn = cfg.inflight.max(1);
    let active_conns = cfg.num_topics.min(num_conns).max(1);
    let total_workers = active_conns.saturating_mul(workers_per_conn).max(1);
    let worker_count = u64::try_from(total_workers).unwrap_or(u64::MAX).max(1);
    let worker_interval_ns = 1_000_000_000u64
        .saturating_mul(worker_count)
        .checked_div(cfg.rate);
    let mut handles = Vec::with_capacity(num_conns * workers_per_conn);
    for (conn_idx, client) in pub_clients.iter().enumerate() {
        let conn_topics: Vec<String> = (0..cfg.num_topics)
            .filter(|t| t % num_conns == conn_idx)
            .map(|t| format!("{topic_base}/{t}"))
            .collect();
        if conn_topics.is_empty() {
            continue;
        }
        for worker_idx in 0..workers_per_conn {
            let client = client.clone();
            let topics = conn_topics.clone();
            let running = Arc::clone(running);
            let offered = Arc::clone(offered);
            let completed = Arc::clone(completed);
            let format = cfg.format;
            let payload_size = cfg.payload_size;
            let qos = cfg.qos;
            let stride = u32::try_from(workers_per_conn).unwrap_or(1).max(1);
            let global_worker = conn_idx.saturating_mul(workers_per_conn) + worker_idx;
            handles.push(tokio::spawn(async move {
                let mut seq = u32::try_from(worker_idx).unwrap_or(0);
                let mut cursor = worker_idx % topics.len();
                let schedule_start = worker_interval_ns.map(|interval_ns| {
                    let idx = u64::try_from(global_worker).unwrap_or(0);
                    let stagger_ns = (interval_ns / worker_count).saturating_mul(idx);
                    (
                        Instant::now() + Duration::from_nanos(stagger_ns),
                        interval_ns,
                    )
                });
                let mut tick: u64 = 0;
                while running.load(Ordering::Relaxed) {
                    if let Some((start, interval_ns)) = schedule_start {
                        let target = start + Duration::from_nanos(interval_ns.saturating_mul(tick));
                        tick = tick.saturating_add(1);
                        let now = Instant::now();
                        if target > now {
                            tokio::time::sleep(target - now).await;
                        }
                    }
                    let topic = &topics[cursor % topics.len()];
                    cursor = cursor.wrapping_add(1);
                    let payload = encode_payload(format, payload_size, seq);
                    seq = seq.wrapping_add(stride);
                    offered.fetch_add(1, Ordering::Relaxed);
                    if publish_message(&client, topic, payload, qos).await.is_ok() {
                        completed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }
    }
    handles
}

async fn connect_counting_subscribers(
    cmd: &BenchCommand,
    base_id: &str,
    url: &str,
    filter: &str,
    received: &Arc<AtomicU64>,
) -> Result<Vec<MqttClient>> {
    let mut sub_clients = Vec::with_capacity(cmd.subscribers);
    for i in 0..cmd.subscribers {
        let sub_client = connect_client(format!("{base_id}-sub-{i}"), url, cmd).await?;
        let received_clone = Arc::clone(received);
        sub_client
            .subscribe_with_options(
                filter,
                mqtt5::SubscribeOptions {
                    qos: cmd.qos,
                    ..Default::default()
                },
                move |_msg| {
                    received_clone.fetch_add(1, Ordering::Relaxed);
                },
            )
            .await
            .context("failed to subscribe")?;
        sub_clients.push(sub_client);
    }
    Ok(sub_clients)
}

fn validate_throughput_args(cmd: &BenchCommand) -> Result<usize> {
    if cmd.duration == 0 {
        anyhow::bail!("--duration must be greater than 0");
    }
    if cmd.inflight == 0 {
        anyhow::bail!("--inflight must be greater than 0");
    }
    if cmd.publishers == 0 && cmd.subscribers == 0 {
        anyhow::bail!("--publishers and --subscribers cannot both be 0");
    }
    let num_topics = resolved_topics(cmd);
    if cmd.publishers > 0 && num_topics == 0 {
        anyhow::bail!("--topics must be greater than 0 when publishing");
    }
    let active_pub_conns = num_topics.min(cmd.publishers);
    if cmd.qos == QoS::AtMostOnce && cmd.publishers > 0 && active_pub_conns < 2 {
        eprintln!(
            "warning: QoS0 with a single active publisher connection is serialized by the client writer; \
             delivered rate reflects one connection, not broker capacity. Use --publishers N (and --topics >= N) to measure capacity."
        );
    }
    if cmd.subscribers == 1 {
        eprintln!(
            "warning: a single subscriber connection receives all delivered traffic through one read loop and one dispatch worker; \
             the reported delivered rate can reflect the subscriber, not broker capacity. Use --subscribers N to measure capacity."
        );
    }
    Ok(num_topics)
}

async fn run_throughput(cmd: BenchCommand) -> Result<()> {
    let num_topics = validate_throughput_args(&cmd)?;
    let url = broker_url(&cmd);
    let base_id = base_client_id(&cmd, "bench");

    let active_pub_conns = num_topics.min(cmd.publishers);
    eprintln!(
        "connecting {} publisher(s) and {} subscriber(s) to {url} ({num_topics} topics round-robin across {active_pub_conns} publisher connection(s))...",
        cmd.publishers, cmd.subscribers
    );

    let mut pub_clients = Vec::with_capacity(cmd.publishers);
    for i in 0..cmd.publishers {
        pub_clients.push(connect_client(format!("{base_id}-pub-{i}"), &url, &cmd).await?);
    }

    let received = Arc::new(AtomicU64::new(0));
    let topic = cmd.topic.clone();
    let filter = cmd.filter.clone().unwrap_or_else(|| format!("{topic}/#"));
    let sub_clients =
        connect_counting_subscribers(&cmd, &base_id, &url, &filter, &received).await?;
    eprintln!("subscribed {} client(s) to {filter}", cmd.subscribers);

    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let offered = Arc::new(AtomicU64::new(0));
    let completed = Arc::new(AtomicU64::new(0));

    eprintln!(
        "warming up for {}s ({} in-flight per connection)...",
        cmd.warmup, cmd.inflight
    );
    let load_cfg = LoadConfig {
        num_topics,
        format: cmd.payload_format,
        payload_size: cmd.payload_size,
        qos: cmd.qos,
        inflight: cmd.inflight,
        rate: cmd.rate,
    };
    let handles = spawn_load(
        &pub_clients,
        &topic,
        &load_cfg,
        &running,
        &offered,
        &completed,
    );

    tokio::time::sleep(Duration::from_secs(cmd.warmup)).await;
    offered.store(0, Ordering::SeqCst);
    completed.store(0, Ordering::SeqCst);
    received.store(0, Ordering::SeqCst);

    eprintln!("measuring for {}s...", cmd.duration);
    let measure_start = Instant::now();
    let (offered_samples, delivered_samples) = sample_rates_per_second(
        measure_start,
        Duration::from_secs(cmd.duration),
        &offered,
        &received,
    )
    .await;
    let elapsed = measure_start.elapsed().as_secs_f64();

    running.store(false, Ordering::SeqCst);
    for handle in handles {
        handle.await.ok();
    }

    let total_completed = completed.load(Ordering::Relaxed);
    let total_received = drain_until_stable(&received).await;
    let offered_rate = steady_state_mean(&offered_samples, cmd.steady_trim);
    let throughput_avg = steady_state_mean(&delivered_samples, cmd.steady_trim);
    let throughput_steady = throughput_avg;
    let expected = as_f64_lossy(total_completed) * usize_as_f64_lossy(cmd.subscribers);
    let delivered_ratio = if expected == 0.0 {
        0.0
    } else {
        as_f64_lossy(total_received) / expected
    };

    let output = BenchOutput {
        mode: "throughput".to_string(),
        config: bench_config(&cmd, &url),
        results: BenchResults::Throughput(ThroughputResults {
            published: total_completed,
            received: total_received,
            elapsed_secs: elapsed,
            offered_rate,
            throughput_avg,
            throughput_steady,
            delivered_ratio,
            samples: delivered_samples,
            offered_samples,
        }),
    };

    println!("{}", serde_json::to_string_pretty(&output)?);

    for pub_client in &pub_clients {
        pub_client.disconnect().await.ok();
    }
    for sub_client in sub_clients {
        sub_client.disconnect().await.ok();
    }
    Ok(())
}

async fn sample_rates_per_second(
    start: Instant,
    duration: Duration,
    offered: &AtomicU64,
    delivered: &AtomicU64,
) -> (Vec<u64>, Vec<u64>) {
    let end = start + duration;
    let mut next_sample = start + Duration::from_secs(1);
    let mut last_offered = 0u64;
    let mut last_delivered = 0u64;
    let mut offered_samples = Vec::new();
    let mut delivered_samples = Vec::new();

    while Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if Instant::now() >= next_sample {
            let cur_offered = offered.load(Ordering::Relaxed);
            let cur_delivered = delivered.load(Ordering::Relaxed);
            let d_offered = cur_offered - last_offered;
            let d_delivered = cur_delivered - last_delivered;
            offered_samples.push(d_offered);
            delivered_samples.push(d_delivered);
            eprintln!("  offered {d_offered} msg/s | delivered {d_delivered} msg/s");
            last_offered = cur_offered;
            last_delivered = cur_delivered;
            next_sample += Duration::from_secs(1);
        }
    }
    (offered_samples, delivered_samples)
}

async fn drain_until_stable(counter: &AtomicU64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut last = counter.load(Ordering::Relaxed);
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let current = counter.load(Ordering::Relaxed);
        if current == last || Instant::now() >= deadline {
            return current;
        }
        last = current;
    }
}

fn rate_mean(samples: &[u64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    as_f64_lossy(samples.iter().sum::<u64>()) / usize_as_f64_lossy(samples.len())
}

fn steady_state_mean(samples: &[u64], trim_frac: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let n = usize_as_f64_lossy(samples.len());
    let trim = trim_frac.clamp(0.0, 0.49);
    let mut drop = (n * trim).floor();
    if trim > 0.0 && drop < 1.0 && n >= 3.0 {
        drop = 1.0;
    }
    let hi = n - drop;
    let kept: Vec<u64> = samples
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            let idx = usize_as_f64_lossy(*i);
            idx >= drop && idx < hi
        })
        .map(|(_, &v)| v)
        .collect();
    if kept.is_empty() {
        rate_mean(samples)
    } else {
        rate_mean(&kept)
    }
}

async fn sample_counter_per_second(
    start: Instant,
    duration: Duration,
    counter: &AtomicU64,
) -> Vec<u64> {
    let end = start + duration;
    let mut next_sample = start + Duration::from_secs(1);
    let mut last_count = 0u64;
    let mut samples = Vec::new();

    while Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if Instant::now() >= next_sample {
            let current = counter.load(Ordering::Relaxed);
            let delta = current - last_count;
            samples.push(delta);
            eprintln!("  {delta} msg/s");
            last_count = current;
            next_sample += Duration::from_secs(1);
        }
    }
    samples
}

async fn publish_message(
    client: &MqttClient,
    topic: &str,
    payload: Vec<u8>,
    qos: QoS,
) -> Result<()> {
    let result = match qos {
        QoS::AtMostOnce => client.publish(topic, payload).await?,
        QoS::AtLeastOnce => client.publish_qos1(topic, payload).await?,
        QoS::ExactlyOnce => client.publish_qos2(topic, payload).await?,
    };
    super::pub_cmd::require_sent(&result)
}

struct PayloadSpec {
    format: PayloadFormat,
    payload_size: usize,
    qos: QoS,
}

const TIMER_SLACK: Duration = Duration::from_millis(2);

async fn sleep_until_precise(deadline: Instant) {
    if let Some(coarse) = deadline.checked_sub(TIMER_SLACK) {
        if coarse > Instant::now() {
            tokio::time::sleep_until(coarse).await;
        }
    }
    while Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
}

async fn paced_latency_pump(
    client: &MqttClient,
    topic: &str,
    spec: &PayloadSpec,
    duration: Duration,
    interval_us: u64,
    inflight: usize,
    seq_start: u32,
) -> u32 {
    let permits = u32::try_from(inflight.max(1)).unwrap_or(u32::MAX);
    let sem = Arc::new(tokio::sync::Semaphore::new(inflight.max(1)));
    let topic: Arc<str> = Arc::from(topic);
    let epoch_wall = nanos_as_u64();
    let start = Instant::now();
    let mut next = start;
    let mut seq = seq_start;
    while start.elapsed() < duration {
        next += Duration::from_micros(interval_us);
        sleep_until_precise(next).await;
        let intended_wall =
            epoch_wall + u64::try_from((next - start).as_nanos()).unwrap_or(u64::MAX);
        let payload = encode_payload_at(spec.format, spec.payload_size, seq, intended_wall);
        seq = seq.wrapping_add(1);
        let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
            break;
        };
        let client = client.clone();
        let topic = Arc::clone(&topic);
        let qos = spec.qos;
        tokio::spawn(async move {
            let _ = publish_message(&client, &topic, payload, qos).await;
            drop(permit);
        });
    }
    let _ = sem.acquire_many(permits).await;
    seq
}

async fn run_latency(cmd: BenchCommand) -> Result<()> {
    use std::sync::Mutex;

    let url = broker_url(&cmd);
    let base_id = base_client_id(&cmd, "lat");

    eprintln!("connecting to {url} for latency test...");

    let pub_client = connect_client(format!("{base_id}-pub"), &url, &cmd).await?;
    let sub_client = connect_client(format!("{base_id}-sub"), &url, &cmd).await?;

    let latencies = Arc::new(Mutex::new(Vec::with_capacity(10000)));
    let latencies_clone = Arc::clone(&latencies);
    let topic = cmd.topic.clone();
    let filter = cmd.filter.clone().unwrap_or_else(|| topic.clone());
    let format = cmd.payload_format;

    sub_client
        .subscribe_with_options(
            &filter,
            mqtt5::SubscribeOptions {
                qos: cmd.qos,
                ..Default::default()
            },
            move |msg| {
                let sent_nanos = decode_timestamp(format, &msg.payload);
                if sent_nanos > 0 {
                    let now_nanos = nanos_as_u64();
                    let latency_us = (now_nanos.saturating_sub(sent_nanos)) / 1000;
                    lock_or_recover(&latencies_clone).push(latency_us);
                }
            },
        )
        .await
        .context("failed to subscribe")?;

    let message_rate = if cmd.rate == 0 { 1000 } else { cmd.rate };
    let interval_us = (1_000_000 / message_rate).max(1);

    let spec = PayloadSpec {
        format,
        payload_size: cmd.payload_size,
        qos: cmd.qos,
    };

    eprintln!("warming up for {}s at {message_rate} msg/s...", cmd.warmup);
    let seq = paced_latency_pump(
        &pub_client,
        &topic,
        &spec,
        Duration::from_secs(cmd.warmup),
        interval_us,
        cmd.inflight,
        0,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    lock_or_recover(&latencies).clear();

    eprintln!("measuring for {}s at {message_rate} msg/s...", cmd.duration);
    paced_latency_pump(
        &pub_client,
        &topic,
        &spec,
        Duration::from_secs(cmd.duration),
        interval_us,
        cmd.inflight,
        seq,
    )
    .await;

    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut samples = lock_or_recover(&latencies).clone();
    samples.sort_unstable();

    let (min_us, max_us) = if samples.is_empty() {
        (0, 0)
    } else {
        (samples[0], samples[samples.len() - 1])
    };
    let (avg_us, p50_us, p95_us, p99_us) = percentile_stats(&samples);

    eprintln!(
        "  p50: {p50_us}us, p95: {p95_us}us, p99: {p99_us}us, min: {min_us}us, max: {max_us}us"
    );

    let output = BenchOutput {
        mode: "latency".to_string(),
        config: bench_config(&cmd, &url),
        results: BenchResults::Latency(LatencyResults {
            messages: samples.len() as u64,
            min_us,
            max_us,
            avg_us,
            p50_us,
            p95_us,
            p99_us,
            samples: downsample(&samples, 100),
        }),
    };

    println!("{}", serde_json::to_string_pretty(&output)?);

    pub_client.disconnect().await.ok();
    sub_client.disconnect().await.ok();
    Ok(())
}

fn downsample(sorted: &[u64], target: usize) -> Vec<u64> {
    if sorted.len() <= target {
        return sorted.to_vec();
    }
    sorted
        .iter()
        .step_by(sorted.len() / target)
        .copied()
        .collect()
}

fn load_tls_certs(cmd: &BenchCommand) -> Result<TlsCerts> {
    let cert_pem = cmd
        .cert
        .as_ref()
        .map(std::fs::read)
        .transpose()
        .context("failed to read cert")?
        .map(Arc::new);
    let key_pem = cmd
        .key
        .as_ref()
        .map(std::fs::read)
        .transpose()
        .context("failed to read key")?
        .map(Arc::new);
    let ca_pem = cmd
        .ca_cert
        .as_ref()
        .map(std::fs::read)
        .transpose()
        .context("failed to read CA cert")?
        .map(Arc::new);
    Ok(TlsCerts {
        cert: cert_pem,
        key: key_pem,
        ca: ca_pem,
    })
}

struct TlsCerts {
    cert: Option<Arc<Vec<u8>>>,
    key: Option<Arc<Vec<u8>>>,
    ca: Option<Arc<Vec<u8>>>,
}

async fn run_connections(cmd: BenchCommand) -> Result<()> {
    use std::sync::Mutex;

    let original_url = broker_url(&cmd);
    let resolved_url = resolve_broker_url(&original_url).await?;
    let base_id = base_client_id(&cmd, "conn");

    eprintln!(
        "benchmarking connection rate to {original_url} with {} concurrent workers for {}s...",
        cmd.concurrency, cmd.duration
    );
    eprintln!("  (resolved to {resolved_url})");

    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let successful = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicU64::new(0));
    let connect_times = Arc::new(Mutex::new(Vec::with_capacity(10000)));
    let counter = Arc::new(AtomicU64::new(0));

    let measure_start = Instant::now();
    let measure_duration = Duration::from_secs(cmd.duration);

    let tls = load_tls_certs(&cmd)?;
    if uses_tls(&resolved_url) && (tls.cert.is_some() || tls.key.is_some() || tls.ca.is_some()) {
        MqttClient::new("tls-check")
            .set_tls_config(
                tls.cert.as_deref().cloned(),
                tls.key.as_deref().cloned(),
                tls.ca.as_deref().cloned(),
            )
            .await
            .context("Failed to load TLS certificates")?;
    }
    let state = ConnectionBenchState {
        broker_url: resolved_url,
        base_client_id: base_id,
        insecure: cmd.insecure,
        quic: cmd.quic,
        cert_pem: tls.cert,
        key_pem: tls.key,
        ca_pem: tls.ca,
        running: Arc::clone(&running),
        successful: Arc::clone(&successful),
        failed: Arc::clone(&failed),
        connect_times: Arc::clone(&connect_times),
        counter: Arc::clone(&counter),
    };
    let handles = spawn_connection_workers(cmd.concurrency, &state);

    let samples = sample_counter_per_second(measure_start, measure_duration, &successful).await;

    running.store(false, Ordering::SeqCst);
    for handle in handles {
        handle.await.ok();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let total_successful = successful.load(Ordering::Relaxed);
    let total_failed = failed.load(Ordering::Relaxed);
    let elapsed = measure_start.elapsed().as_secs_f64();
    let connections_per_sec = as_f64_lossy(total_successful) / elapsed;

    let mut times = lock_or_recover(&connect_times).clone();
    times.sort_unstable();

    let (avg_connect_us, p50_connect_us, p95_connect_us, p99_connect_us) = percentile_stats(&times);

    eprintln!("\n  total: {total_successful} successful, {total_failed} failed");
    eprintln!("  avg: {avg_connect_us:.0}us, p50: {p50_connect_us}us, p95: {p95_connect_us}us, p99: {p99_connect_us}us");

    let output = BenchOutput {
        mode: "connections".to_string(),
        config: {
            let mut cfg = bench_config(&cmd, &original_url);
            cfg.warmup_secs = 0;
            cfg.payload_size = 0;
            cfg.qos = 0;
            cfg.topic = String::new();
            cfg.filter = String::new();
            cfg.publishers = 0;
            cfg.subscribers = 0;
            cfg
        },
        results: BenchResults::Connections(ConnectionResults {
            total_connections: total_successful + total_failed,
            successful: total_successful,
            failed: total_failed,
            elapsed_secs: elapsed,
            connections_per_sec,
            avg_connect_us,
            p50_connect_us,
            p95_connect_us,
            p99_connect_us,
            samples,
        }),
    };

    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

async fn resolve_broker_url(original_url: &str) -> Result<String> {
    if let Some(rest) = original_url.strip_prefix("mqtt://") {
        let addr_str = rest.split('/').next().unwrap_or(rest);
        let resolved: std::net::SocketAddr = tokio::net::lookup_host(addr_str)
            .await
            .context("failed to resolve broker address")?
            .next()
            .context("no addresses resolved")?;
        Ok(format!("mqtt://{resolved}"))
    } else {
        Ok(original_url.to_string())
    }
}

struct ConnectionBenchState {
    broker_url: String,
    base_client_id: String,
    insecure: bool,
    quic: QuicArgs,
    cert_pem: Option<Arc<Vec<u8>>>,
    key_pem: Option<Arc<Vec<u8>>>,
    ca_pem: Option<Arc<Vec<u8>>>,
    running: Arc<std::sync::atomic::AtomicBool>,
    successful: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
    connect_times: Arc<std::sync::Mutex<Vec<u64>>>,
    counter: Arc<AtomicU64>,
}

fn spawn_connection_workers(
    concurrency: usize,
    state: &ConnectionBenchState,
) -> Vec<tokio::task::JoinHandle<()>> {
    let is_secure = uses_tls(&state.broker_url);
    let has_certs = state.cert_pem.is_some() || state.key_pem.is_some() || state.ca_pem.is_some();

    let mut handles = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let broker_url = state.broker_url.clone();
        let base_client_id = state.base_client_id.clone();
        let insecure = state.insecure;
        let quic = state.quic;
        let cert_pem = state.cert_pem.clone();
        let key_pem = state.key_pem.clone();
        let ca_pem = state.ca_pem.clone();
        let configure_tls = is_secure && has_certs;
        let running = Arc::clone(&state.running);
        let successful = Arc::clone(&state.successful);
        let failed = Arc::clone(&state.failed);
        let connect_times = Arc::clone(&state.connect_times);
        let counter = Arc::clone(&state.counter);

        handles.push(tokio::spawn(async move {
            while running.load(Ordering::Relaxed) {
                let id = counter.fetch_add(1, Ordering::Relaxed);
                let client_id = format!("{base_client_id}-{id}");
                let client = MqttClient::new(&client_id);

                if insecure {
                    client.set_insecure_tls(true).await;
                }
                if configure_tls
                    && client
                        .set_tls_config(
                            cert_pem.as_deref().cloned(),
                            key_pem.as_deref().cloned(),
                            ca_pem.as_deref().cloned(),
                        )
                        .await
                        .is_err()
                {
                    failed.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                quic.apply(&client).await;
                let options = ConnectOptions::new(client_id)
                    .with_clean_start(true)
                    .with_keep_alive(Duration::from_secs(30));

                let start = Instant::now();
                match client.connect_with_options(&broker_url, options).await {
                    Ok(_) => {
                        let elapsed_us = micros_as_u64(start.elapsed());
                        successful.fetch_add(1, Ordering::Relaxed);
                        lock_or_recover(&connect_times).push(elapsed_us);
                        client.disconnect().await.ok();
                    }
                    Err(_) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    handles
}

const HOL_TOPIC_PREFIX: &str = "bench/hol/";
const HOL_WILDCARD_FILTER: &str = "bench/hol/#";

struct HolRecorder {
    format: PayloadFormat,
    topic_samples: Vec<Arc<std::sync::Mutex<Vec<TimestampedSample>>>>,
    measure_start_nanos: Arc<AtomicU64>,
    trace_records: Option<Arc<std::sync::Mutex<Vec<TraceRecord>>>>,
}

impl HolRecorder {
    fn record(&self, topic_idx: usize, conn_idx: u16, payload: &[u8], stream_id: Option<u64>) {
        let Some(samples) = self.topic_samples.get(topic_idx) else {
            return;
        };
        let sent_nanos = decode_timestamp(self.format, payload);
        if sent_nanos == 0 {
            return;
        }
        let now_nanos = nanos_as_u64();
        let latency_us = now_nanos.saturating_sub(sent_nanos) / 1000;
        let base = self.measure_start_nanos.load(Ordering::Relaxed);
        let received_at_us = if base > 0 {
            now_nanos.saturating_sub(base) / 1000
        } else {
            0
        };
        lock_or_recover(samples).push(TimestampedSample {
            received_at_us,
            latency_us,
            conn_idx,
        });
        if let Some(traces) = &self.trace_records {
            lock_or_recover(traces).push(TraceRecord {
                topic_idx: u16::try_from(topic_idx).unwrap_or(u16::MAX),
                seq: decode_sequence(self.format, payload),
                publish_ns: sent_nanos,
                receive_ns: now_nanos,
                latency_us,
                stream_id: stream_id.unwrap_or(0),
                conn_idx,
            });
        }
    }
}

fn hol_topic_index(topic: &str) -> Option<usize> {
    let suffix = topic.strip_prefix(HOL_TOPIC_PREFIX)?;
    let index: usize = suffix.parse().ok()?;
    (index.to_string() == suffix).then_some(index)
}

async fn subscribe_hol_topics(
    sub_clients: &[MqttClient],
    qos: QoS,
    wildcard: bool,
    recorder: &Arc<HolRecorder>,
) -> Result<()> {
    let options = mqtt5::SubscribeOptions {
        qos,
        ..Default::default()
    };
    if wildcard {
        for (conn, sub_client) in sub_clients.iter().enumerate() {
            let recorder = Arc::clone(recorder);
            let conn_idx = u16::try_from(conn).unwrap_or(u16::MAX);
            sub_client
                .subscribe_with_options(HOL_WILDCARD_FILTER, options.clone(), move |msg| {
                    if let Some(topic_idx) = hol_topic_index(&msg.topic) {
                        recorder.record(topic_idx, conn_idx, &msg.payload, msg.stream_id);
                    }
                })
                .await
                .context("failed to subscribe")?;
        }
        eprintln!(
            "subscribed to {HOL_WILDCARD_FILTER} on {} connection(s)",
            sub_clients.len()
        );
        return Ok(());
    }
    let num_topics = recorder.topic_samples.len();
    for topic_idx in 0..num_topics {
        let conn = topic_idx % sub_clients.len();
        let recorder = Arc::clone(recorder);
        let conn_idx = u16::try_from(conn).unwrap_or(u16::MAX);
        sub_clients[conn]
            .subscribe_with_options(
                format!("{HOL_TOPIC_PREFIX}{topic_idx}"),
                options.clone(),
                move |msg| recorder.record(topic_idx, conn_idx, &msg.payload, msg.stream_id),
            )
            .await
            .context("failed to subscribe")?;
    }
    eprintln!("subscribed to {num_topics} topics");
    Ok(())
}

fn spawn_quinn_stats_sampler(
    conn: Arc<quinn::Connection>,
    records: SharedStatsRecords,
    running: Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        while running.load(Ordering::Relaxed) {
            interval.tick().await;
            let stats = conn.stats();
            let rtt = conn.rtt();
            lock_or_recover(&records).push(StatsRecord {
                timestamp_ns: nanos_as_u64(),
                rtt_us: micros_as_u64(rtt),
                cwnd: stats.path.cwnd,
                lost_packets: stats.path.lost_packets,
                congestion_events: stats.path.congestion_events,
                sent_packets: stats.path.sent_packets,
                stream_data_blocked: stats.frame_rx.stream_data_blocked,
                data_blocked: stats.frame_rx.data_blocked,
            });
        }
    })
}

fn write_trace_csv(dir: &std::path::Path, records: &[TraceRecord]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("messages.csv");
    let mut out = std::io::BufWriter::new(std::fs::File::create(&path)?);
    writeln!(
        out,
        "topic_idx,seq,publish_ns,receive_ns,latency_us,stream_id,conn_idx"
    )?;
    for r in records {
        writeln!(
            out,
            "{},{},{},{},{},{},{}",
            r.topic_idx, r.seq, r.publish_ns, r.receive_ns, r.latency_us, r.stream_id, r.conn_idx
        )?;
    }
    eprintln!(
        "wrote {} trace records to {}",
        records.len(),
        path.display()
    );
    Ok(())
}

fn write_stats_csv(dir: &std::path::Path, records: &[StatsRecord]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("quinn_stats.csv");
    let mut out = std::io::BufWriter::new(std::fs::File::create(&path)?);
    writeln!(out, "timestamp_ns,rtt_us,cwnd,lost_packets,congestion_events,sent_packets,stream_data_blocked,data_blocked")?;
    for r in records {
        writeln!(
            out,
            "{},{},{},{},{},{},{},{}",
            r.timestamp_ns,
            r.rtt_us,
            r.cwnd,
            r.lost_packets,
            r.congestion_events,
            r.sent_packets,
            r.stream_data_blocked,
            r.data_blocked
        )?;
    }
    eprintln!(
        "wrote {} stats records to {}",
        records.len(),
        path.display()
    );
    Ok(())
}

fn compute_inter_arrival_cluster_ratio(records: &[TraceRecord]) -> f64 {
    if records.len() < 2 {
        return 0.0;
    }
    let mut sorted: Vec<&TraceRecord> = records.iter().collect();
    sorted.sort_by_key(|r| r.receive_ns);

    let threshold_ns: u64 = 100_000;
    let mut clustered: u64 = 0;
    let mut cross_topic_pairs: u64 = 0;

    for i in 0..sorted.len() {
        for j in (i + 1)..sorted.len() {
            let delta = sorted[j].receive_ns.saturating_sub(sorted[i].receive_ns);
            if delta > threshold_ns {
                break;
            }
            if sorted[i].topic_idx != sorted[j].topic_idx {
                cross_topic_pairs += 1;
                clustered += 1;
            }
        }
    }

    if cross_topic_pairs == 0 {
        return 0.0;
    }

    let total_cross = total_cross_topic_adjacent_pairs(&sorted, threshold_ns);
    if total_cross == 0 {
        return 0.0;
    }
    as_f64_lossy(clustered) / as_f64_lossy(total_cross)
}

fn total_cross_topic_adjacent_pairs(sorted: &[&TraceRecord], window_ns: u64) -> u64 {
    let mut count: u64 = 0;
    for i in 0..sorted.len() {
        for j in (i + 1)..sorted.len() {
            let delta = sorted[j].receive_ns.saturating_sub(sorted[i].receive_ns);
            if delta > window_ns {
                break;
            }
            if sorted[i].topic_idx != sorted[j].topic_idx {
                count += 1;
            }
        }
    }
    count
}

struct SpikeEvent {
    topic: usize,
    receive_ns: u64,
}

fn compute_spike_isolation_ratio(records: &[TraceRecord], num_topics: usize) -> f64 {
    let mut per_topic: Vec<Vec<(u64, u64)>> = vec![Vec::new(); num_topics];
    for r in records {
        if (r.topic_idx as usize) < per_topic.len() {
            per_topic[r.topic_idx as usize].push((r.receive_ns, r.latency_us));
        }
    }

    for topic_data in &mut per_topic {
        topic_data.sort_by_key(|(ns, _)| *ns);
    }

    let spike_window: usize = 50;
    let spike_threshold: f64 = 2.0;
    let co_occur_window_ns: u64 = 10_000_000;

    let mut all_spikes: Vec<SpikeEvent> = Vec::new();

    for (topic_idx, topic_data) in per_topic.iter().enumerate() {
        if topic_data.len() < spike_window {
            continue;
        }
        let latencies: Vec<f64> = topic_data.iter().map(|(_, l)| as_f64_lossy(*l)).collect();

        for i in spike_window..latencies.len() {
            let window = &latencies[i.saturating_sub(spike_window)..i];
            let mut window_sorted: Vec<f64> = window.to_vec();
            window_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let median = window_sorted[window_sorted.len() / 2];

            if median > 0.0 && latencies[i] > median * spike_threshold {
                all_spikes.push(SpikeEvent {
                    topic: topic_idx,
                    receive_ns: topic_data[i].0,
                });
            }
        }
    }

    if all_spikes.is_empty() {
        return 0.0;
    }

    all_spikes.sort_by_key(|s| s.receive_ns);

    let mut co_occurring: u64 = 0;
    let total_spikes = all_spikes.len() as u64;

    for i in 0..all_spikes.len() {
        let spike = &all_spikes[i];
        let has_co_spike = all_spikes.iter().any(|other| {
            other.topic != spike.topic
                && other.receive_ns.abs_diff(spike.receive_ns) <= co_occur_window_ns
        });
        if has_co_spike {
            co_occurring += 1;
        }
    }

    as_f64_lossy(co_occurring) / as_f64_lossy(total_spikes)
}

fn finalize_hol_traces(
    results: &mut HolBlockingResults,
    num_topics: usize,
    trace_records: Option<&Arc<std::sync::Mutex<Vec<TraceRecord>>>>,
    stats_records: Option<&SharedStatsRecords>,
    trace_dir: Option<&std::path::PathBuf>,
) -> Result<()> {
    if let Some(traces) = trace_records {
        let records = lock_or_recover(traces);
        results.inter_arrival_cluster_ratio = Some(compute_inter_arrival_cluster_ratio(&records));
        results.spike_isolation_ratio = Some(compute_spike_isolation_ratio(&records, num_topics));
        eprintln!(
            "  inter_arrival_cluster_ratio: {:.4}, spike_isolation_ratio: {:.4}",
            results.inter_arrival_cluster_ratio.unwrap_or(0.0),
            results.spike_isolation_ratio.unwrap_or(0.0),
        );
    }

    if let Some(dir) = trace_dir {
        if let Some(traces) = trace_records {
            write_trace_csv(dir, &lock_or_recover(traces))?;
        }
        if let Some(stats) = stats_records {
            write_stats_csv(dir, &lock_or_recover(stats))?;
        }
    }
    Ok(())
}

async fn connect_hol_clients(
    cmd: &BenchCommand,
    base_id: &str,
    pub_url: &str,
    url: &str,
    pub_conns: usize,
    sub_conns: usize,
) -> Result<(Vec<MqttClient>, Vec<MqttClient>)> {
    let mut pub_clients = Vec::with_capacity(pub_conns);
    for i in 0..pub_conns {
        pub_clients.push(connect_client(format!("{base_id}-pub-{i}"), pub_url, cmd).await?);
    }
    let mut sub_clients = Vec::with_capacity(sub_conns);
    for i in 0..sub_conns {
        sub_clients.push(connect_client(format!("{base_id}-sub-{i}"), url, cmd).await?);
    }
    Ok((pub_clients, sub_clients))
}

async fn start_hol_subscribers(
    cmd: &BenchCommand,
    base_id: &str,
    url: &str,
    sub_clients: &[MqttClient],
    recorder: &Arc<HolRecorder>,
) -> Result<(
    Vec<stream_sub::StreamSubscriber>,
    Option<Arc<quinn::Connection>>,
)> {
    if cmd.hol_subscription_streams {
        let subscribers =
            stream_sub::connect_all(cmd, base_id, url, cmd.sub_connections.max(1), recorder)
                .await?;
        let stats_connection = subscribers
            .first()
            .map(stream_sub::StreamSubscriber::connection);
        return Ok((subscribers, stats_connection));
    }
    subscribe_hol_topics(sub_clients, cmd.qos, cmd.hol_wildcard, recorder).await?;
    let stats_connection = match sub_clients.first() {
        Some(client) => client.quic_connection().await,
        None => None,
    };
    Ok((Vec::new(), stats_connection))
}

async fn run_hol_blocking(cmd: BenchCommand) -> Result<()> {
    use std::sync::Mutex;

    let url = broker_url(&cmd);
    let pub_url = cmd.pub_url.clone().unwrap_or_else(|| url.clone());
    let base_id = base_client_id(&cmd, "hol");
    let num_topics = resolved_topics(&cmd);
    let payload_size = cmd.payload_size.max(12);
    let trace_dir = cmd.trace_dir.clone();
    let pub_conns = cmd.pub_connections.max(1);
    let sub_conns = cmd.sub_connections.max(1);

    eprintln!(
        "connecting {pub_conns} pub / {sub_conns} sub connection(s) (pub -> {pub_url}, sub -> {url}) for HOL blocking test with {num_topics} topics...",
    );
    let client_sub_conns = sub_conns * usize::from(!cmd.hol_subscription_streams);
    let (pub_clients, sub_clients) =
        connect_hol_clients(&cmd, &base_id, &pub_url, &url, pub_conns, client_sub_conns).await?;

    let topic_samples: Vec<Arc<Mutex<Vec<TimestampedSample>>>> = (0..num_topics)
        .map(|_| Arc::new(Mutex::new(Vec::with_capacity(100_000))))
        .collect();
    let trace_records: Option<Arc<Mutex<Vec<TraceRecord>>>> = trace_dir
        .as_ref()
        .map(|_| Arc::new(Mutex::new(Vec::with_capacity(200_000))));

    let format = cmd.payload_format;
    let measure_start_nanos = Arc::new(AtomicU64::new(0));
    let recorder = Arc::new(HolRecorder {
        format,
        topic_samples: topic_samples.clone(),
        measure_start_nanos: Arc::clone(&measure_start_nanos),
        trace_records: trace_records.clone(),
    });
    let (mut stream_subscribers, stats_connection) =
        start_hol_subscribers(&cmd, &base_id, &url, &sub_clients, &recorder).await?;

    let per_topic_interval_us = (1_000_000u64 * (num_topics as u64)).checked_div(cmd.rate);
    let rate_label = if cmd.rate > 0 {
        format!("{} msg/s", cmd.rate)
    } else {
        "unlimited".to_string()
    };

    let publisher_state = HolPublisherState {
        running: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        published: Arc::new(AtomicU64::new(0)),
    };
    let pub_cfg = HolPublishConfig {
        num_topics,
        format,
        payload_size,
        per_topic_interval_us,
        qos: cmd.qos,
        inflight: cmd.inflight,
    };

    eprintln!("warming up for {}s at {rate_label}...", cmd.warmup);
    run_hol_warmup(
        &pub_clients,
        &pub_cfg,
        &publisher_state,
        &topic_samples,
        trace_records.as_ref(),
        cmd.warmup,
    )
    .await;

    let stats_records: Option<SharedStatsRecords> = trace_dir.as_ref().map(|_| {
        let cap =
            usize::try_from(cmd.duration.saturating_mul(10).saturating_add(10)).unwrap_or_default();
        Arc::new(Mutex::new(Vec::with_capacity(cap)))
    });

    let (elapsed, total_published) = run_hol_measure_phase(
        stats_records.as_ref().zip(stats_connection),
        &pub_clients,
        &pub_cfg,
        &publisher_state,
        &measure_start_nanos,
        &rate_label,
        cmd.duration,
    )
    .await;

    stream_sub::check_all(&mut stream_subscribers, &recorder, cmd.hol_wildcard).await?;

    let results = finalize_and_report_hol(
        &topic_samples,
        elapsed,
        total_published,
        num_topics,
        trace_records.as_ref(),
        stats_records.as_ref(),
        trace_dir.as_ref(),
    )?;

    let output = BenchOutput {
        mode: "hol-blocking".to_string(),
        config: bench_config(&cmd, &url),
        results: BenchResults::HolBlocking(results),
    };
    println!("{}", serde_json::to_string_pretty(&output)?);

    close_hol_connections(&pub_clients, &sub_clients, stream_subscribers).await;
    Ok(())
}

async fn close_hol_connections(
    pub_clients: &[MqttClient],
    sub_clients: &[MqttClient],
    stream_subscribers: Vec<stream_sub::StreamSubscriber>,
) {
    for client in pub_clients.iter().chain(sub_clients) {
        client.disconnect().await.ok();
    }
    for subscriber in stream_subscribers {
        subscriber.close();
    }
}

fn finalize_and_report_hol(
    topic_samples: &[Arc<std::sync::Mutex<Vec<TimestampedSample>>>],
    elapsed: f64,
    total_published: u64,
    num_topics: usize,
    trace_records: Option<&Arc<std::sync::Mutex<Vec<TraceRecord>>>>,
    stats_records: Option<&SharedStatsRecords>,
    trace_dir: Option<&PathBuf>,
) -> Result<HolBlockingResults> {
    let mut results = gather_hol_results(topic_samples, elapsed);
    finalize_hol_traces(
        &mut results,
        num_topics,
        trace_records,
        stats_records,
        trace_dir,
    )?;

    eprintln!(
        "  published: {total_published}, received: {}, rate: {:.0} msg/s",
        results.total_messages, results.measured_rate
    );
    eprintln!(
        "  raw_correlation: {:.4}, windowed_correlation: {:.4} ({} windows of {}ms)",
        results.raw_correlation,
        results.windowed_correlation,
        results.window_count,
        results.window_size_ms
    );
    eprintln!(
        "  detrended_correlation: {:.4}, inter_topic_spread: mean={:.1}us p95={:.1}us max={:.1}us",
        results.detrended_correlation,
        results.inter_topic_spread_mean_us,
        results.inter_topic_spread_p95_us,
        results.inter_topic_spread_max_us,
    );

    Ok(results)
}

type SharedStatsRecords = Arc<std::sync::Mutex<Vec<StatsRecord>>>;

struct HolPublisherState {
    running: Arc<std::sync::atomic::AtomicBool>,
    published: Arc<AtomicU64>,
}

async fn run_hol_measure_phase(
    stats_sampling: Option<(&SharedStatsRecords, Arc<quinn::Connection>)>,
    pub_clients: &[MqttClient],
    pub_cfg: &HolPublishConfig,
    publisher_state: &HolPublisherState,
    measure_start_nanos: &Arc<AtomicU64>,
    rate_label: &str,
    duration: u64,
) -> (f64, u64) {
    let HolPublisherState { running, published } = publisher_state;
    running.store(true, Ordering::SeqCst);
    let stats_handle = stats_sampling.map(|(stats, conn)| {
        eprintln!("  quinn stats sampler active (100ms interval)");
        spawn_quinn_stats_sampler(conn, Arc::clone(stats), Arc::clone(running))
    });

    eprintln!("measuring for {duration}s at {rate_label}...");
    measure_start_nanos.store(nanos_as_u64(), Ordering::SeqCst);
    let measure_wall = Instant::now();
    let measure_handles = spawn_hol_publishers(pub_clients, pub_cfg, publisher_state);
    tokio::time::sleep(Duration::from_secs(duration)).await;
    running.store(false, Ordering::SeqCst);
    for handle in measure_handles {
        handle.await.ok();
    }
    if let Some(handle) = stats_handle {
        handle.await.ok();
    }

    let elapsed = measure_wall.elapsed().as_secs_f64();
    let total_published = published.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(500)).await;
    (elapsed, total_published)
}

async fn run_hol_warmup(
    pub_clients: &[MqttClient],
    pub_cfg: &HolPublishConfig,
    publisher_state: &HolPublisherState,
    topic_samples: &[Arc<std::sync::Mutex<Vec<TimestampedSample>>>],
    trace_records: Option<&Arc<std::sync::Mutex<Vec<TraceRecord>>>>,
    warmup_secs: u64,
) {
    let warmup_handles = spawn_hol_publishers(pub_clients, pub_cfg, publisher_state);
    tokio::time::sleep(Duration::from_secs(warmup_secs)).await;
    publisher_state.running.store(false, Ordering::SeqCst);
    for handle in warmup_handles {
        handle.await.ok();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    for sv in topic_samples {
        lock_or_recover(sv).clear();
    }
    if let Some(traces) = trace_records {
        lock_or_recover(traces).clear();
    }
    publisher_state.published.store(0, Ordering::SeqCst);
}

struct HolPublishConfig {
    num_topics: usize,
    format: PayloadFormat,
    payload_size: usize,
    per_topic_interval_us: Option<u64>,
    qos: QoS,
    inflight: usize,
}

async fn stamp_when_ready(
    qos: QoS,
    sem: &Arc<tokio::sync::Semaphore>,
    stamp: impl FnOnce() -> u64,
) -> Option<(Option<tokio::sync::OwnedSemaphorePermit>, u64)> {
    let permit = if qos == QoS::AtMostOnce {
        None
    } else {
        Some(Arc::clone(sem).acquire_owned().await.ok()?)
    };
    Some((permit, stamp()))
}

fn spawn_hol_publishers(
    pub_clients: &[MqttClient],
    cfg: &HolPublishConfig,
    publisher_state: &HolPublisherState,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::with_capacity(cfg.num_topics);
    let permits = u32::try_from(cfg.inflight.max(1)).unwrap_or(u32::MAX);
    for topic_idx in 0..cfg.num_topics {
        let client = pub_clients[topic_idx % pub_clients.len()].clone();
        let running = Arc::clone(&publisher_state.running);
        let published = Arc::clone(&publisher_state.published);
        let format = cfg.format;
        let payload_size = cfg.payload_size;
        let per_topic_interval_us = cfg.per_topic_interval_us;
        let qos = cfg.qos;
        let sem = Arc::new(tokio::sync::Semaphore::new(cfg.inflight.max(1)));

        handles.push(tokio::spawn(async move {
            let topic: Arc<str> = Arc::from(format!("bench/hol/{topic_idx}"));
            let mut seq = 0u32;
            let epoch_wall = nanos_as_u64();
            let start = Instant::now();
            let mut next = start;
            while running.load(Ordering::Relaxed) {
                if let Some(interval) = per_topic_interval_us {
                    next += Duration::from_micros(interval);
                    sleep_until_precise(next).await;
                }
                let stamp = || {
                    if per_topic_interval_us.is_some() {
                        epoch_wall + u64::try_from((next - start).as_nanos()).unwrap_or(u64::MAX)
                    } else {
                        nanos_as_u64()
                    }
                };
                let Some((permit, intended_wall)) = stamp_when_ready(qos, &sem, stamp).await else {
                    break;
                };
                let payload = encode_payload_at(format, payload_size, seq, intended_wall);
                seq = seq.wrapping_add(1);
                let Some(permit) = permit else {
                    if publish_message(&client, &topic, payload, qos).await.is_ok() {
                        published.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                };
                let options = PublishOptions {
                    qos,
                    ..Default::default()
                };
                let Ok(handle) = client.begin_publish(topic.as_ref(), payload, options).await
                else {
                    continue;
                };
                let published = Arc::clone(&published);
                tokio::spawn(async move {
                    if matches!(handle.outcome().await, PublishOutcome::Delivered(_)) {
                        published.fetch_add(1, Ordering::Relaxed);
                    }
                    drop(permit);
                });
            }
            let _ = sem.acquire_many(permits).await;
        }));
    }
    handles
}

fn gather_hol_results(
    topic_samples: &[Arc<std::sync::Mutex<Vec<TimestampedSample>>>],
    elapsed_secs: f64,
) -> HolBlockingResults {
    let mut topic_results = Vec::with_capacity(topic_samples.len());
    let mut raw_latency_vecs: Vec<Vec<u64>> = Vec::with_capacity(topic_samples.len());
    let mut all_samples: Vec<Vec<TimestampedSample>> = Vec::with_capacity(topic_samples.len());
    let mut total_messages: u64 = 0;

    for (i, sv) in topic_samples.iter().enumerate() {
        let samples = lock_or_recover(sv).clone();
        let mut sorted_latencies: Vec<u64> = samples.iter().map(|s| s.latency_us).collect();
        let raw_latencies: Vec<u64> = sorted_latencies.clone();
        sorted_latencies.sort_unstable();

        let (_, p50, p95, p99) = percentile_stats(&sorted_latencies);
        let msg_count = samples.len() as u64;
        let topic_rate = as_f64_lossy(msg_count) / elapsed_secs;

        eprintln!(
            "  topic bench/hol/{i}: {msg_count} msgs, {topic_rate:.0} msg/s, p50={p50}us, p95={p95}us, p99={p99}us",
        );
        topic_results.push(TopicLatencyResult {
            topic: format!("bench/hol/{i}"),
            messages: msg_count,
            rate: topic_rate,
            p50_us: p50,
            p95_us: p95,
            p99_us: p99,
        });

        total_messages += msg_count;
        raw_latency_vecs.push(raw_latencies);
        all_samples.push(samples);
    }

    let raw_correlation = pearson_correlation(&raw_latency_vecs);
    let window_size_ms = 500;
    let (windowed_corr, window_count) = windowed_correlation(&all_samples, window_size_ms);
    let detrended_corr = detrended_correlation(&all_samples, window_size_ms);
    let (spread_mean, spread_p95, spread_max) = inter_topic_spread(&all_samples, 100);
    let measured_rate = as_f64_lossy(total_messages) / elapsed_secs;

    HolBlockingResults {
        topics: topic_results,
        windowed_correlation: windowed_corr,
        detrended_correlation: detrended_corr,
        raw_correlation,
        inter_topic_spread_mean_us: spread_mean,
        inter_topic_spread_p95_us: spread_p95,
        inter_topic_spread_max_us: spread_max,
        window_size_ms,
        window_count,
        total_messages,
        measured_rate,
        inter_arrival_cluster_ratio: None,
        spike_isolation_ratio: None,
    }
}

fn pearson_correlation(topic_latencies: &[Vec<u64>]) -> f64 {
    if topic_latencies.len() < 2 {
        return 0.0;
    }

    let min_len = topic_latencies.iter().map(Vec::len).min().unwrap_or(0);
    if min_len < 2 {
        return 0.0;
    }

    let mut total_r = 0.0;
    let mut pair_count: u64 = 0;

    for i in 0..topic_latencies.len() {
        for j in (i + 1)..topic_latencies.len() {
            let r = pearson_pair(
                &topic_latencies[i][..min_len],
                &topic_latencies[j][..min_len],
            );
            if r.is_finite() {
                total_r += r;
                pair_count += 1;
            }
        }
    }

    if pair_count == 0 {
        return 0.0;
    }
    total_r / as_f64_lossy(pair_count)
}

fn pearson_pair(xs: &[u64], ys: &[u64]) -> f64 {
    let xf: Vec<f64> = xs.iter().map(|&v| as_f64_lossy(v)).collect();
    let yf: Vec<f64> = ys.iter().map(|&v| as_f64_lossy(v)).collect();
    pearson_pair_f64(&xf, &yf)
}

fn pearson_pair_f64(xs: &[f64], ys: &[f64]) -> f64 {
    let n = usize_as_f64_lossy(xs.len());
    let sum_first: f64 = xs.iter().sum();
    let sum_second: f64 = ys.iter().sum();
    let sum_product: f64 = xs.iter().zip(ys.iter()).map(|(x, y)| x * y).sum();
    let sum_first_sq: f64 = xs.iter().map(|v| v.powi(2)).sum();
    let sum_second_sq: f64 = ys.iter().map(|v| v.powi(2)).sum();

    let numerator = n.mul_add(sum_product, -(sum_first * sum_second));
    let denominator = (n.mul_add(sum_first_sq, -sum_first.powi(2))
        * n.mul_add(sum_second_sq, -sum_second.powi(2)))
    .sqrt();

    if denominator == 0.0 {
        return 0.0;
    }
    numerator / denominator
}

fn compute_windowed_means(
    topic_samples: &[Vec<TimestampedSample>],
    window_ms: u64,
) -> (Vec<Vec<f64>>, usize) {
    let max_time_us = topic_samples
        .iter()
        .flat_map(|s| s.iter().map(|ts| ts.received_at_us))
        .max()
        .unwrap_or(0);

    let bucket_us = window_ms * 1000;
    if bucket_us == 0 || max_time_us == 0 {
        return (vec![Vec::new(); topic_samples.len()], 0);
    }

    let num_windows = usize::try_from(max_time_us.div_ceil(bucket_us)).unwrap_or_default();

    let mut per_topic_means: Vec<Vec<f64>> =
        vec![Vec::with_capacity(num_windows); topic_samples.len()];

    let mut valid_windows = 0usize;
    for w in 0..num_windows {
        let window_start = w as u64 * bucket_us;
        let window_end = window_start + bucket_us;

        let mut all_have_data = true;
        let mut window_means = Vec::with_capacity(topic_samples.len());
        for samples in topic_samples {
            let (sum, count) = samples
                .iter()
                .filter(|s| s.received_at_us >= window_start && s.received_at_us < window_end)
                .fold((0.0f64, 0u64), |(s, c), ts| {
                    (s + as_f64_lossy(ts.latency_us), c + 1)
                });
            if count == 0 {
                all_have_data = false;
                break;
            }
            window_means.push(sum / as_f64_lossy(count));
        }

        if all_have_data {
            for (i, mean) in window_means.into_iter().enumerate() {
                per_topic_means[i].push(mean);
            }
            valid_windows += 1;
        }
    }

    (per_topic_means, valid_windows)
}

fn mean_pairwise_correlation(per_topic_series: &[Vec<f64>]) -> f64 {
    let mut total_r = 0.0;
    let mut pair_count = 0u64;
    for i in 0..per_topic_series.len() {
        for j in (i + 1)..per_topic_series.len() {
            let r = pearson_pair_f64(&per_topic_series[i], &per_topic_series[j]);
            if r.is_finite() {
                total_r += r;
                pair_count += 1;
            }
        }
    }
    if pair_count == 0 {
        return 0.0;
    }
    total_r / as_f64_lossy(pair_count)
}

fn windowed_correlation(topic_samples: &[Vec<TimestampedSample>], window_ms: u64) -> (f64, usize) {
    if topic_samples.len() < 2 {
        return (0.0, 0);
    }

    let (per_topic_means, valid_windows) = compute_windowed_means(topic_samples, window_ms);
    if valid_windows < 2 {
        return (0.0, valid_windows);
    }

    (mean_pairwise_correlation(&per_topic_means), valid_windows)
}

fn detrended_correlation(topic_samples: &[Vec<TimestampedSample>], window_ms: u64) -> f64 {
    if topic_samples.len() < 2 {
        return 0.0;
    }

    let (per_topic_means, valid_windows) = compute_windowed_means(topic_samples, window_ms);
    if valid_windows < 3 {
        return 0.0;
    }

    let diffs: Vec<Vec<f64>> = per_topic_means
        .iter()
        .map(|means| means.windows(2).map(|w| w[1] - w[0]).collect())
        .collect();

    mean_pairwise_correlation(&diffs)
}

fn inter_topic_spread(topic_samples: &[Vec<TimestampedSample>], window_ms: u64) -> (f64, f64, f64) {
    if topic_samples.len() < 2 {
        return (0.0, 0.0, 0.0);
    }

    let (per_topic_means, valid_windows) = compute_windowed_means(topic_samples, window_ms);
    if valid_windows == 0 {
        return (0.0, 0.0, 0.0);
    }

    let num_topics = per_topic_means.len();
    let mut spreads = Vec::with_capacity(valid_windows);

    for w in 0..valid_windows {
        let mut min_mean = f64::MAX;
        let mut max_mean = f64::MIN;
        for topic_means in &per_topic_means[..num_topics] {
            let mean = topic_means[w];
            if mean < min_mean {
                min_mean = mean;
            }
            if mean > max_mean {
                max_mean = mean;
            }
        }
        spreads.push(max_mean - min_mean);
    }

    spreads.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let sum: f64 = spreads.iter().sum();
    let mean = sum / usize_as_f64_lossy(spreads.len());
    let p95_idx = (spreads.len() * 95) / 100;
    let p95 = spreads[p95_idx.min(spreads.len() - 1)];
    let max = spreads.last().copied().unwrap_or(0.0);

    (mean, p95, max)
}

#[cfg(test)]
mod tests {
    use super::{
        as_f64_lossy, decode_sequence, decode_timestamp, hol_topic_index, nanos_as_u64,
        sleep_until_precise, stamp_when_ready, steady_state_mean, BenchCommand, PayloadFormat,
        MAX_BENCH_SECS,
    };
    use clap::Parser;
    use mqtt5::QoS;
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    #[derive(Parser)]
    struct BenchCli {
        #[command(flatten)]
        bench: BenchCommand,
    }

    #[test]
    fn bench_durations_above_one_year_are_rejected() {
        let longest = MAX_BENCH_SECS.to_string();
        let too_long = (MAX_BENCH_SECS + 1).to_string();
        for flag in ["--duration", "--warmup"] {
            assert!(BenchCli::try_parse_from(["bench", flag, longest.as_str()]).is_ok());
            assert!(BenchCli::try_parse_from(["bench", flag, too_long.as_str()]).is_err());
            assert!(BenchCli::try_parse_from(["bench", flag, "18446744073709551615"]).is_err());
        }
    }

    #[test]
    fn as_f64_lossy_rounds_like_a_float_conversion() {
        let cases: [(u64, f64); 6] = [
            (0, 0.0),
            (4_294_967_296, 4_294_967_296.0),
            (9_007_199_254_740_992, 9_007_199_254_740_992.0),
            (9_007_199_254_740_993, 9_007_199_254_740_992.0),
            (9_007_199_254_740_995, 9_007_199_254_740_996.0),
            (u64::MAX, 18_446_744_073_709_551_616.0),
        ];
        for (value, expected) in cases {
            assert_eq!(as_f64_lossy(value).to_bits(), expected.to_bits(), "{value}");
        }
    }

    #[test]
    fn raw_payload_decoding_returns_zero_for_short_payloads() {
        let mut payload = 1_234_567_890_123_u64.to_be_bytes().to_vec();
        payload.extend_from_slice(&42_u32.to_be_bytes());
        for len in 0..payload.len() {
            let short = &payload[..len];
            let expected_timestamp = if len >= 8 { 1_234_567_890_123 } else { 0 };
            assert_eq!(
                decode_timestamp(PayloadFormat::Raw, short),
                expected_timestamp
            );
            assert_eq!(decode_sequence(PayloadFormat::Raw, short), 0);
        }
        assert_eq!(
            decode_timestamp(PayloadFormat::Raw, &payload),
            1_234_567_890_123
        );
        assert_eq!(decode_sequence(PayloadFormat::Raw, &payload), 42);
    }

    #[test]
    fn hol_topic_index_accepts_only_the_exact_bench_topic_names() {
        assert_eq!(hol_topic_index("bench/hol/0"), Some(0));
        assert_eq!(hol_topic_index("bench/hol/12"), Some(12));
        for topic in [
            "bench/hol/01",
            "bench/hol/+1",
            "bench/hol/",
            "bench/hol/1/x",
            "other/1",
        ] {
            assert_eq!(hol_topic_index(topic), None, "{topic}");
        }
    }

    #[tokio::test]
    async fn qos1_stamp_is_taken_after_the_inflight_slot_frees() {
        let sem = Arc::new(Semaphore::new(1));
        let held = Arc::clone(&sem).acquire_owned().await.unwrap();
        let waiter = tokio::spawn({
            let sem = Arc::clone(&sem);
            async move { stamp_when_ready(QoS::AtLeastOnce, &sem, nanos_as_u64).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let released_at = nanos_as_u64();
        drop(held);
        let (permit, stamped) = waiter.await.unwrap().unwrap();
        assert!(permit.is_some());
        assert!(
            stamped >= released_at,
            "stamped {stamped} before the slot freed at {released_at}"
        );
    }

    #[tokio::test]
    async fn qos0_stamp_takes_no_inflight_slot() {
        let sem = Arc::new(Semaphore::new(0));
        let ready = tokio::time::timeout(
            Duration::from_secs(1),
            stamp_when_ready(QoS::AtMostOnce, &sem, nanos_as_u64),
        )
        .await
        .unwrap();
        assert!(matches!(ready, Some((None, _))));
    }

    use mqtt5::time::Duration;
    use tokio::time::Instant;

    #[tokio::test]
    async fn paced_sleep_wakes_within_a_fraction_of_a_millisecond() {
        let mut lateness_us: Vec<u128> = Vec::with_capacity(40);
        let mut deadline = Instant::now();
        for _ in 0..40 {
            deadline += Duration::from_micros(2500);
            sleep_until_precise(deadline).await;
            lateness_us.push(Instant::now().duration_since(deadline).as_micros());
        }
        lateness_us.sort_unstable();
        let median = lateness_us[lateness_us.len() / 2];
        assert!(
            median < 300,
            "paced sleep woke a median {median} us after its deadline: {lateness_us:?}"
        );
    }

    #[test]
    fn no_trim_is_plain_mean() {
        assert!((steady_state_mean(&[10, 20, 30], 0.0) - 20.0).abs() < f64::EPSILON);
    }

    #[test]
    fn trim_drops_at_least_one_each_end_when_requested() {
        assert!((steady_state_mean(&[100, 10, 100], 0.1) - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn trim_leaves_at_least_one_sample_for_tiny_input() {
        assert!((steady_state_mean(&[100, 10], 0.1) - 55.0).abs() < f64::EPSILON);
    }

    #[test]
    fn large_input_trims_the_documented_fraction() {
        let mut samples = vec![0u64; 59];
        for (i, s) in samples.iter_mut().enumerate() {
            *s = if (5..54).contains(&i) { 100 } else { 1 };
        }
        assert!((steady_state_mean(&samples, 0.1) - 100.0).abs() < f64::EPSILON);
    }
}
