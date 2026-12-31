use mqtt5::{AuthHandler, AuthResponse, ConnectOptions, MqttClient};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Instant};

const CONNECT: u8 = 1;
const SUBSCRIBE: u8 = 8;
const PINGREQ: u8 = 12;
const AUTH: u8 = 15;

const PROP_AUTH_METHOD: u8 = 0x15;

#[derive(Debug, Clone)]
struct Pkt {
    kind: u8,
    body: Vec<u8>,
}

enum Read {
    Packet(Pkt),
    Closed,
    TimedOut,
}

fn varint(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = u8::try_from(n % 128).unwrap_or(0);
        n /= 128;
        if n > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            return out;
        }
    }
}

fn frame(first: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![first];
    out.extend(varint(body.len()));
    out.extend_from_slice(body);
    out
}

fn mqtt_str(s: &[u8]) -> Vec<u8> {
    let len = u16::try_from(s.len()).unwrap_or(u16::MAX);
    let mut out = len.to_be_bytes().to_vec();
    out.extend_from_slice(s);
    out
}

fn prop_str(id: u8, s: &str) -> Vec<u8> {
    let mut out = vec![id];
    out.extend(mqtt_str(s.as_bytes()));
    out
}

fn with_props(fixed: &[u8], props: &[u8]) -> Vec<u8> {
    let mut body = fixed.to_vec();
    body.extend(varint(props.len()));
    body.extend_from_slice(props);
    body
}

fn connack(session_present: bool, reason: u8, props: &[u8]) -> Vec<u8> {
    frame(
        0x20,
        &with_props(&[u8::from(session_present), reason], props),
    )
}

fn auth(reason: u8, props: &[u8]) -> Vec<u8> {
    frame(0xF0, &with_props(&[reason], props))
}

fn suback(pid: u16, count: usize) -> Vec<u8> {
    let mut body = pid.to_be_bytes().to_vec();
    body.push(0);
    body.extend(std::iter::repeat_n(0u8, count));
    frame(0x90, &body)
}

fn take_varint(b: &[u8], pos: &mut usize) -> Option<usize> {
    let mut value = 0usize;
    let mut mult = 1usize;
    loop {
        let byte = *b.get(*pos)?;
        *pos += 1;
        value += usize::from(byte & 0x7f) * mult;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        mult *= 128;
        if mult > 128 * 128 * 128 {
            return None;
        }
    }
}

fn take_str(b: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len = usize::from(u16::from_be_bytes([*b.get(*pos)?, *b.get(*pos + 1)?]));
    let start = *pos + 2;
    let out = b.get(start..start + len)?.to_vec();
    *pos = start + len;
    Some(out)
}

fn take_u16(b: &[u8], pos: &mut usize) -> Option<u16> {
    let v = u16::from_be_bytes([*b.get(*pos)?, *b.get(*pos + 1)?]);
    *pos += 2;
    Some(v)
}

fn parse_props(b: &[u8], pos: &mut usize) -> Option<Vec<(u8, Vec<u8>)>> {
    let len = take_varint(b, pos)?;
    let end = *pos + len;
    let mut out = Vec::new();
    while *pos < end {
        let id = *b.get(*pos)?;
        *pos += 1;
        let value = match id {
            0x01 | 0x17 | 0x19 | 0x24 | 0x25 | 0x28 | 0x29 | 0x2A => {
                let v = vec![*b.get(*pos)?];
                *pos += 1;
                v
            }
            0x13 | 0x21 | 0x22 | 0x23 => {
                let v = b.get(*pos..*pos + 2)?.to_vec();
                *pos += 2;
                v
            }
            0x02 | 0x11 | 0x18 | 0x27 => {
                let v = b.get(*pos..*pos + 4)?.to_vec();
                *pos += 4;
                v
            }
            0x0B => {
                let v = take_varint(b, pos)?;
                v.to_be_bytes().to_vec()
            }
            0x03 | 0x08 | 0x12 | 0x15 | 0x1A | 0x1C | 0x1F | 0x09 | 0x16 => take_str(b, pos)?,
            0x26 => {
                let mut k = take_str(b, pos)?;
                k.push(b'=');
                k.extend(take_str(b, pos)?);
                k
            }
            _ => return None,
        };
        out.push((id, value));
    }
    Some(out)
}

fn connect_auth_method(p: &Pkt) -> Option<String> {
    let b = &p.body;
    let mut pos = 0;
    take_str(b, &mut pos)?;
    pos += 2;
    take_u16(b, &mut pos)?;
    parse_props(b, &mut pos)?
        .into_iter()
        .find(|(id, _)| *id == PROP_AUTH_METHOD)
        .map(|(_, v)| String::from_utf8_lossy(&v).into_owned())
}

fn parse_filters(p: &Pkt) -> Option<(u16, Vec<String>)> {
    let b = &p.body;
    let mut pos = 0;
    let pid = take_u16(b, &mut pos)?;
    parse_props(b, &mut pos)?;
    let mut filters = Vec::new();
    while pos < b.len() {
        filters.push(String::from_utf8_lossy(&take_str(b, &mut pos)?).into_owned());
        pos += 1;
    }
    Some((pid, filters))
}

fn try_split_packet(buf: &mut Vec<u8>) -> Option<Pkt> {
    let first = *buf.first()?;
    let mut pos = 1;
    let len = take_varint(buf, &mut pos)?;
    if buf.len() < pos + len {
        return None;
    }
    let body = buf[pos..pos + len].to_vec();
    buf.drain(..pos + len);
    Some(Pkt {
        kind: first >> 4,
        body,
    })
}

struct Peer {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Peer {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    async fn read(&mut self, wait: Duration) -> Read {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(p) = try_split_packet(&mut self.buf) {
                return Read::Packet(p);
            }
            let mut chunk = [0u8; 4096];
            match tokio::time::timeout_at(deadline, self.stream.read(&mut chunk)).await {
                Err(_) => return Read::TimedOut,
                Ok(Ok(0) | Err(_)) => return Read::Closed,
                Ok(Ok(n)) => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) {
        let _ = self.stream.write_all(bytes).await;
        let _ = self.stream.flush().await;
    }
}

async fn listener() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let a = l.local_addr().expect("addr");
    (l, a)
}

async fn accept_connect(l: &TcpListener, wait: Duration) -> Option<(Peer, Pkt)> {
    let (stream, _) = timeout(wait, l.accept()).await.ok()?.ok()?;
    let mut peer = Peer::new(stream);
    match peer.read(wait).await {
        Read::Packet(p) if p.kind == CONNECT => Some((peer, p)),
        Read::Packet(_) | Read::Closed | Read::TimedOut => None,
    }
}

fn opts(id: &str) -> ConnectOptions {
    ConnectOptions::new(id).with_automatic_reconnect(false)
}

const W: Duration = Duration::from_secs(3);

async fn recorder_server() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let (l, addr) = listener().await;
    let subscribed = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&subscribed);
    tokio::spawn(async move {
        let Some((mut peer, _)) = accept_connect(&l, Duration::from_secs(10)).await else {
            return;
        };
        peer.send(&connack(false, 0, &[])).await;
        while let Read::Packet(p) = peer.read(Duration::from_secs(60)).await {
            match p.kind {
                SUBSCRIBE => {
                    if let Some((pid, filters)) = parse_filters(&p) {
                        let n = filters.len();
                        recorded.lock().expect("lock").extend(filters);
                        peer.send(&suback(pid, n)).await;
                    }
                }
                PINGREQ => peer.send(&[0xD0, 0x00]).await,
                _ => {}
            }
        }
    });
    (addr, subscribed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn valid_topic_filters_are_not_refused() {
    let (addr, subscribed) = recorder_server().await;
    let client = MqttClient::with_options(opts("d-47valid"));
    client
        .connect(&format!("mqtt://{addr}"))
        .await
        .expect("connect to recorder");
    let valid = [
        "$shared/x",
        "$sharex",
        "$share/g/a/+",
        "$share/g/#",
        "/",
        "+/+",
        "a/+/b/#",
        "+",
        "#",
        "$SYS/#",
        "a//b",
    ];
    let mut outcomes = Vec::new();
    for f in valid {
        let r = timeout(W, client.subscribe(f, |_| {})).await;
        outcomes.push((f, matches!(r, Ok(Ok(_)))));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let subscribed = subscribed.lock().expect("lock");
    let rejected: Vec<_> = outcomes
        .iter()
        .filter(|(f, ok)| !ok || !subscribed.iter().any(|s| s == f))
        .map(|(f, _)| *f)
        .collect();
    assert!(
        rejected.is_empty(),
        "client refused valid Topic Filters: {rejected:?}"
    );
}

struct ScriptedAuth;

impl AuthHandler for ScriptedAuth {
    fn handle_challenge<'a>(
        &'a self,
        auth_method: &'a str,
        challenge_data: Option<&'a [u8]>,
    ) -> Pin<Box<dyn Future<Output = mqtt5::Result<AuthResponse>> + Send + 'a>> {
        tracing::debug!(auth_method, ?challenge_data, "scripted challenge");
        Box::pin(async move { Ok(AuthResponse::Continue(b"resp".to_vec())) })
    }

    fn initial_response<'a>(
        &'a self,
        auth_method: &'a str,
    ) -> Pin<Box<dyn Future<Output = mqtt5::Result<Option<Vec<u8>>>> + Send + 'a>> {
        tracing::debug!(auth_method, "scripted initial response");
        Box::pin(async move { Ok(Some(b"init".to_vec())) })
    }
}

fn start_connect(
    client: &MqttClient,
    addr: SocketAddr,
) -> tokio::task::JoinHandle<mqtt5::Result<()>> {
    let c = client.clone();
    tokio::spawn(async move { c.connect(&format!("mqtt://{addr}")).await })
}

async fn auth_count_until_close(peer: &mut Peer, wait: Duration) -> (usize, bool) {
    let deadline = Instant::now() + wait;
    let mut auths = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match peer.read(remaining).await {
            Read::Packet(p) if p.kind == AUTH => auths += 1,
            Read::Packet(_) => {}
            Read::Closed => return (auths, true),
            Read::TimedOut => return (auths, false),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unexpected_auth_during_connect_fails_connect_and_closes() {
    let (l, addr) = listener().await;
    let client = MqttClient::with_options(opts("d-auth-unexpected"));
    let connect = start_connect(&client, addr);
    let (mut peer, connect_packet) = accept_connect(&l, W).await.expect("CONNECT");
    assert!(connect_auth_method(&connect_packet).is_none());
    peer.send(&auth(0x18, &prop_str(PROP_AUTH_METHOD, "X")))
        .await;
    let (_, closed) = auth_count_until_close(&mut peer, W).await;
    let result = timeout(W, connect).await;
    assert!(
        closed && matches!(result, Ok(Ok(Err(_)))),
        "an AUTH answering a CONNECT without Authentication Method must fail the connect and close the connection; closed={closed} result={result:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reauthenticate_reason_during_connect_is_rejected() {
    let (l, addr) = listener().await;
    let client = MqttClient::with_options(opts("d-auth-0x19").with_authentication_method("M-1"));
    client.set_auth_handler(ScriptedAuth).await;
    let connect = start_connect(&client, addr);
    let (mut peer, _) = accept_connect(&l, W).await.expect("CONNECT");
    peer.send(&auth(0x19, &prop_str(PROP_AUTH_METHOD, "M-1")))
        .await;
    let (auths, closed) = auth_count_until_close(&mut peer, W).await;
    let result = timeout(W, connect).await;
    assert!(
        auths == 0 && closed && matches!(result, Ok(Ok(Err(_)))),
        "AUTH 0x19 during CONNECT must be rejected and the connection closed; client AUTHs={auths} closed={closed} result={result:?}"
    );
}

#[cfg(feature = "transport-websocket")]
mod websocket {
    use super::{
        connack, frame, mqtt_str, parse_filters, suback, try_split_packet, Pkt, CONNECT, SUBSCRIBE,
        W,
    };
    use futures_util::{SinkExt, StreamExt};
    use mqtt5::{ConnectOptions, MqttClient};
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{timeout, Instant};
    use tokio_tungstenite::tungstenite::handshake::server::{
        Callback, ErrorResponse, Request, Response,
    };
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::WebSocketStream;

    fn publish(topic: &str, payload: &[u8]) -> Vec<u8> {
        let mut body = mqtt_str(topic.as_bytes());
        body.push(0);
        body.extend_from_slice(payload);
        frame(0x30, &body)
    }

    struct WsPeer {
        ws: WebSocketStream<TcpStream>,
        buf: Vec<u8>,
        non_binary_from_client: Vec<String>,
    }

    enum WsRead {
        Packet(Pkt),
        Closed,
        TimedOut,
    }

    impl WsPeer {
        async fn read(&mut self, wait: Duration) -> WsRead {
            let deadline = Instant::now() + wait;
            loop {
                if let Some(p) = try_split_packet(&mut self.buf) {
                    return WsRead::Packet(p);
                }
                match tokio::time::timeout_at(deadline, self.ws.next()).await {
                    Err(_) => return WsRead::TimedOut,
                    Ok(None | Some(Err(_) | Ok(Message::Close(_)))) => return WsRead::Closed,
                    Ok(Some(Ok(Message::Binary(b)))) => self.buf.extend_from_slice(&b),
                    Ok(Some(Ok(other))) => self.non_binary_from_client.push(format!("{other:?}")),
                }
            }
        }

        async fn send_binary(&mut self, bytes: Vec<u8>) {
            let _ = self.ws.send(Message::Binary(bytes.into())).await;
        }

        async fn closed_within(&mut self, wait: Duration) -> (bool, Vec<u8>) {
            let deadline = Instant::now() + wait;
            let mut seen = Vec::new();
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match self.read(remaining).await {
                    WsRead::Packet(p) => seen.push(p.kind),
                    WsRead::Closed => return (true, seen),
                    WsRead::TimedOut => return (false, seen),
                }
            }
        }
    }

    async fn ws_listener() -> (TcpListener, SocketAddr) {
        let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let a = l.local_addr().expect("addr");
        (l, a)
    }

    async fn ws_accept(l: &TcpListener) -> (WsPeer, Option<String>) {
        let (stream, _) = timeout(W, l.accept())
            .await
            .expect("accept")
            .expect("accept");
        let offered = Arc::new(Mutex::new(None));
        let capture = OfferedProtocols {
            offered: Arc::clone(&offered),
        };
        let ws = tokio_tungstenite::accept_hdr_async(stream, capture)
            .await
            .expect("ws handshake");
        let value = offered.lock().expect("lock").clone();
        (
            WsPeer {
                ws,
                buf: Vec::new(),
                non_binary_from_client: Vec::new(),
            },
            value,
        )
    }

    struct OfferedProtocols {
        offered: Arc<Mutex<Option<String>>>,
    }

    impl Callback for OfferedProtocols {
        fn on_request(self, req: &Request, mut resp: Response) -> Result<Response, ErrorResponse> {
            let value = req
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            *self.offered.lock().expect("lock") = value;
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", "mqtt".parse().expect("header"));
            Ok(resp)
        }
    }

    fn ws_opts(id: &str) -> ConnectOptions {
        ConnectOptions::new(id).with_automatic_reconnect(false)
    }

    async fn ws_connected(id: &str) -> (MqttClient, WsPeer, Option<String>) {
        let (l, addr) = ws_listener().await;
        let client = MqttClient::with_options(ws_opts(id));
        let c = client.clone();
        let connect = tokio::spawn(async move { c.connect(&format!("ws://{addr}/mqtt")).await });
        let (mut peer, offered) = ws_accept(&l).await;
        match peer.read(W).await {
            WsRead::Packet(p) => assert_eq!(p.kind, CONNECT),
            _ => panic!("setup: expected CONNECT over WebSocket"),
        }
        peer.send_binary(connack(false, 0, &[])).await;
        connect.await.expect("join").expect("ws connect");
        (client, peer, offered)
    }

    async fn ws_subscribed(id: &str) -> (MqttClient, WsPeer, Arc<Mutex<Vec<Vec<u8>>>>) {
        let (client, mut peer, _) = ws_connected(id).await;
        let got = Arc::new(Mutex::new(Vec::new()));
        let got2 = Arc::clone(&got);
        let c = client.clone();
        let sub = tokio::spawn(async move {
            c.subscribe("ws/#", move |m| got2.lock().expect("lock").push(m.payload))
                .await
        });
        loop {
            match peer.read(W).await {
                WsRead::Packet(p) if p.kind == SUBSCRIBE => {
                    let (pid, f) = parse_filters(&p).expect("subscribe");
                    peer.send_binary(suback(pid, f.len())).await;
                    break;
                }
                WsRead::Packet(_) => {}
                _ => panic!("setup: expected SUBSCRIBE over WebSocket"),
            }
        }
        sub.await.expect("join").expect("subscribe");
        (client, peer, got)
    }

    async fn delivered(got: &Arc<Mutex<Vec<Vec<u8>>>>, want: usize) -> Vec<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && got.lock().expect("lock").len() < want {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        got.lock().expect("lock").clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mqtt_6_0_0_3_client_offers_mqtt_subprotocol() {
        let (_client, _peer, offered) = ws_connected("d-6003").await;
        let offered = offered.unwrap_or_default();
        assert!(
            offered.split(',').any(|p| p.trim() == "mqtt"),
            "MQTT-6.0.0-3 VIOLATION: offered Sec-WebSocket-Protocol={offered:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mqtt_6_0_0_1_client_sends_only_binary_frames() {
        let (client, mut peer, _) = ws_connected("d-6001a").await;
        let c = client.clone();
        let pubs = tokio::spawn(async move {
            let _ = c.publish("ws/a", b"x".to_vec()).await;
            let _ = c.disconnect().await;
        });
        let (_closed, _) = peer.closed_within(W).await;
        let _ = pubs.await;
        assert!(
            peer.non_binary_from_client.is_empty(),
            "MQTT-6.0.0-1 VIOLATION: client sent non-binary data frames: {:?}",
            peer.non_binary_from_client
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mqtt_6_0_0_1_text_frame_after_connect_closes_connection() {
        let (client, mut peer, _) = ws_connected("d-6001b").await;
        let _ = peer.ws.send(Message::Text("not mqtt".into())).await;
        let (closed, after) = peer.closed_within(Duration::from_secs(4)).await;
        let connected = client.is_connected().await;
        assert!(
            closed,
            "MQTT-6.0.0-1 VIOLATION: after a WebSocket text data frame the client did not close the Network Connection within 4s (is_connected={connected}); MQTT packets sent afterwards={after:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mqtt_6_0_0_1_text_frame_before_connack_closes_connection() {
        let (l, addr) = ws_listener().await;
        let client = MqttClient::with_options(ws_opts("d-6001c"));
        let c = client.clone();
        let connect = tokio::spawn(async move { c.connect(&format!("ws://{addr}/mqtt")).await });
        let (mut peer, _) = ws_accept(&l).await;
        let _ = peer.read(W).await;
        let _ = peer.ws.send(Message::Text("not mqtt".into())).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        peer.send_binary(connack(false, 0, &[])).await;
        let result = timeout(W, connect).await;
        let (closed, _) = peer.closed_within(Duration::from_millis(500)).await;
        assert!(
            closed && !matches!(result, Ok(Ok(Ok(())))),
            "MQTT-6.0.0-1 VIOLATION: text data frame before CONNACK was ignored; connect result={result:?}, connection closed={closed}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mqtt_6_0_0_2_multiple_packets_in_one_frame() {
        let (_client, mut peer, got) = ws_subscribed("d-6002a").await;
        let mut both = publish("ws/a", b"one");
        both.extend(publish("ws/b", b"two"));
        peer.send_binary(both).await;
        let msgs = delivered(&got, 2).await;
        assert_eq!(
            msgs,
            vec![b"one".to_vec(), b"two".to_vec()],
            "MQTT-6.0.0-2 VIOLATION: two PUBLISH packets in one WebSocket frame; delivered={msgs:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mqtt_6_0_0_2_packet_split_across_frames() {
        let (client, mut peer, got) = ws_subscribed("d-6002b").await;
        let bytes = publish("ws/split", b"payload-split");
        let (a, b) = bytes.split_at(5);
        peer.send_binary(a.to_vec()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        peer.send_binary(b.to_vec()).await;
        let msgs = delivered(&got, 1).await;
        let connected = client.is_connected().await;
        assert_eq!(
            msgs,
            vec![b"payload-split".to_vec()],
            "MQTT-6.0.0-2 VIOLATION: PUBLISH split across two WebSocket frames not reassembled; delivered={msgs:?} still_connected={connected}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mqtt_6_0_0_2_connack_split_across_frames() {
        let (l, addr) = ws_listener().await;
        let client = MqttClient::with_options(ws_opts("d-6002c"));
        let c = client.clone();
        let connect = tokio::spawn(async move { c.connect(&format!("ws://{addr}/mqtt")).await });
        let (mut peer, _) = ws_accept(&l).await;
        let _ = peer.read(W).await;
        let bytes = connack(false, 0, &[]);
        peer.send_binary(bytes[..2].to_vec()).await;
        peer.send_binary(bytes[2..].to_vec()).await;
        let result = timeout(W, connect).await;
        assert!(
            matches!(result, Ok(Ok(Ok(())))),
            "MQTT-6.0.0-2: CONNACK split across frames must be reassembled: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rfc6455_ping_control_frame_does_not_drop_mqtt_session() {
        let (client, mut peer, got) = ws_subscribed("d-6000ping").await;
        let _ = peer.ws.send(Message::Ping(b"hi".to_vec().into())).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        peer.send_binary(publish("ws/after-ping", b"after")).await;
        let msgs = delivered(&got, 1).await;
        let connected = client.is_connected().await;
        assert!(
            connected && msgs == vec![b"after".to_vec()],
            "WebSocket robustness (not an MQTT-6.0.0-1 data frame): a Ping control frame tore down the MQTT session; is_connected={connected} delivered={msgs:?}"
        );
    }
}
