//! WebSocket server support for the MQTT broker
//!
//! This module provides WebSocket transport for MQTT connections,
//! allowing browsers and other WebSocket clients to connect to the broker.

use crate::error::{MqttError, Result};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite::{
    accept_hdr_async, tungstenite::protocol::WebSocketConfig, WebSocketStream,
};
use tracing::{debug, error};

const MAX_REQUEST_HEAD: usize = 8 * 1024;
const REQUEST_HEAD_CHUNK: usize = 512;
const HEALTH_RESPONSE_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n";
const HEALTH_RESPONSE_BODY: &[u8] = b"OK";

/// WebSocket server configuration
#[derive(Debug, Clone)]
pub struct WebSocketServerConfig {
    /// Path for WebSocket connections (e.g., "/mqtt")
    pub path: String,
    /// Subprotocol to use (e.g., "mqtt", "mqttv5.0")
    pub subprotocol: String,
    /// Maximum frame size
    pub max_frame_size: Option<usize>,
    /// Maximum message size
    pub max_message_size: Option<usize>,
    /// Allowed Origin headers (None = allow all, Some = whitelist)
    pub allowed_origins: Option<Vec<String>>,
    /// Path answered with a plain `200 OK` to HTTP GET and HEAD requests
    /// that carry no WebSocket upgrade (None = every request goes to the
    /// WebSocket handshake)
    pub health_path: Option<String>,
}

impl Default for WebSocketServerConfig {
    fn default() -> Self {
        Self {
            path: "/mqtt".to_string(),
            subprotocol: "mqtt".to_string(),
            max_frame_size: Some(16 * 1024 * 1024),
            max_message_size: Some(64 * 1024 * 1024),
            allowed_origins: None,
            health_path: None,
        }
    }
}

impl WebSocketServerConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the WebSocket path
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Sets the subprotocol
    #[must_use]
    pub fn with_subprotocol(mut self, subprotocol: impl Into<String>) -> Self {
        self.subprotocol = subprotocol.into();
        self
    }

    #[must_use]
    pub fn with_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.allowed_origins = Some(origins);
        self
    }

    /// Sets the path answered as an HTTP health check
    #[must_use]
    pub fn with_health_path(mut self, health_path: impl Into<String>) -> Self {
        self.health_path = Some(health_path.into());
        self
    }

    #[must_use]
    pub fn build_ws_config(&self) -> Option<WebSocketConfig> {
        None
    }
}

/// Wrapper for WebSocket streams that implements AsyncRead/AsyncWrite
pub struct WebSocketStreamWrapper<S = TcpStream>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    inner: WebSocketStream<S>,
    read_buffer: Vec<u8>,
    read_pos: usize,
}

impl<S> WebSocketStreamWrapper<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    /// Creates a new WebSocket stream wrapper
    pub fn new(stream: WebSocketStream<S>) -> Self {
        Self {
            inner: stream,
            read_buffer: Vec::new(),
            read_pos: 0,
        }
    }

    /// Gets the peer address (only works for `TcpStream`).
    ///
    /// # Errors
    /// Returns an error if the peer address cannot be retrieved.
    pub fn peer_addr(&self) -> Result<SocketAddr>
    where
        S: std::ops::Deref<Target = TcpStream>,
    {
        self.inner
            .get_ref()
            .peer_addr()
            .map_err(|e| MqttError::Io(format!("Failed to get peer address: {e}")))
    }
}

/// Accepts a WebSocket connection with the given configuration
///
/// # Errors
///
/// Returns an error if the WebSocket handshake fails
pub async fn accept_websocket_connection<S>(
    stream: S,
    config: &WebSocketServerConfig,
    peer_addr: SocketAddr,
) -> Result<WebSocketStreamWrapper<S>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    debug!("Starting WebSocket handshake with {}", peer_addr);

    let callback = HandshakeCheck {
        subprotocol: config.subprotocol.clone(),
        path: config.path.clone(),
        allowed_origins: config.allowed_origins.clone(),
    };

    match accept_hdr_async(stream, callback).await {
        Ok(ws_stream) => {
            debug!("WebSocket handshake completed with {}", peer_addr);
            Ok(WebSocketStreamWrapper::new(ws_stream))
        }
        Err(e) => {
            error!("WebSocket handshake failed with {}: {}", peer_addr, e);
            Err(MqttError::ConnectionError(format!(
                "WebSocket handshake failed: {e}"
            )))
        }
    }
}

pub(crate) async fn accept_websocket_or_health_check<S>(
    mut stream: S,
    config: &WebSocketServerConfig,
    peer_addr: SocketAddr,
) -> Result<Option<WebSocketStreamWrapper<RequestHeadStream<S>>>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let head = match config.health_path.as_deref() {
        Some(health_path) => {
            let head = read_request_head(&mut stream, health_path).await?;
            if let Some(request) = health_check_request(&head, health_path) {
                answer_health_check(&mut stream, request).await?;
                debug!(%peer_addr, "answered HTTP health check on the WebSocket listener");
                return Ok(None);
            }
            head
        }
        None => Box::default(),
    };
    accept_websocket_connection(
        RequestHeadStream {
            head,
            consumed: 0,
            inner: stream,
        },
        config,
        peer_addr,
    )
    .await
    .map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthCheckRequest {
    Get,
    Head,
}

async fn read_request_head<S>(stream: &mut S, health_path: &str) -> Result<Box<[u8]>>
where
    S: AsyncRead + Unpin,
{
    let mut head = Vec::with_capacity(REQUEST_HEAD_CHUNK);
    let mut chunk = [0u8; REQUEST_HEAD_CHUNK];
    while head.len() < MAX_REQUEST_HEAD && head_end(&head).is_none() {
        if let Some(line_end) = head.iter().position(|&byte| byte == b'\n') {
            let candidate = std::str::from_utf8(&head[..line_end])
                .ok()
                .and_then(|line| health_request_line(line.trim_end_matches('\r'), health_path));
            if candidate.is_none() {
                break;
            }
        }
        let room = (MAX_REQUEST_HEAD - head.len()).min(REQUEST_HEAD_CHUNK);
        let read = stream.read(&mut chunk[..room]).await?;
        if read == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..read]);
    }
    Ok(head.into_boxed_slice())
}

fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .iter()
        .enumerate()
        .filter(|(_, &byte)| byte == b'\n')
        .find_map(|(index, _)| match bytes.get(index + 1..) {
            Some([b'\n', ..]) => Some(index + 2),
            Some([b'\r', b'\n', ..]) => Some(index + 3),
            _ => None,
        })
}

fn health_request_line(line: &str, health_path: &str) -> Option<HealthCheckRequest> {
    let mut parts = line.split(' ');
    let request = match parts.next()? {
        "GET" => HealthCheckRequest::Get,
        "HEAD" => HealthCheckRequest::Head,
        _ => return None,
    };
    let target = parts.next()?;
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    let origin_form = match target.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |index| &rest[index..]),
        None => target,
    };
    let path = origin_form.split('?').next()?;
    (path == health_path).then_some(request)
}

fn health_check_request(head: &[u8], health_path: &str) -> Option<HealthCheckRequest> {
    let end = head_end(head)?;
    let text = std::str::from_utf8(&head[..end]).ok()?;
    let mut lines = text.lines();
    let request = health_request_line(lines.next()?, health_path)?;
    let requests_upgrade = lines.take_while(|line| !line.is_empty()).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("upgrade")
                && value.to_ascii_lowercase().contains("websocket")
        })
    });
    (!requests_upgrade).then_some(request)
}

async fn answer_health_check<S>(stream: &mut S, request: HealthCheckRequest) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    stream.write_all(HEALTH_RESPONSE_HEAD).await?;
    if request == HealthCheckRequest::Get {
        stream.write_all(HEALTH_RESPONSE_BODY).await?;
    }
    stream.flush().await?;
    stream.shutdown().await?;
    Ok(())
}

pub(crate) struct RequestHeadStream<S> {
    head: Box<[u8]>,
    consumed: usize,
    inner: S,
}

impl<S> AsyncRead for RequestHeadStream<S>
where
    S: AsyncRead + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.consumed < self.head.len() {
            let remaining = &self.head[self.consumed..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.consumed += to_copy;
            if self.consumed == self.head.len() {
                self.head = Box::default();
                self.consumed = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S> AsyncWrite for RequestHeadStream<S>
where
    S: AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl<S> AsyncRead for WebSocketStreamWrapper<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        use tokio_tungstenite::tungstenite::Message;

        if self.read_pos < self.read_buffer.len() {
            let remaining = &self.read_buffer[self.read_pos..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.read_pos += to_copy;

            if self.read_pos >= self.read_buffer.len() {
                self.read_buffer.clear();
                self.read_pos = 0;
            }

            return Poll::Ready(Ok(()));
        }

        let mut inner = std::pin::Pin::new(&mut self.inner);
        match inner.poll_next_unpin(cx) {
            Poll::Ready(Some(Ok(Message::Binary(data)))) => {
                self.read_buffer = data.to_vec();
                self.read_pos = 0;

                let to_copy = self.read_buffer.len().min(buf.remaining());
                buf.put_slice(&self.read_buffer[..to_copy]);
                self.read_pos = to_copy;

                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Ok(Message::Close(_)))) => Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "WebSocket closed",
            ))),
            Poll::Ready(Some(Ok(Message::Text(_)))) => {
                error!("[MQTT-6.0.0-1] received text frame on MQTT WebSocket, closing");
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "MQTT control packets must use binary frames",
                )))
            }
            Poll::Ready(Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)))) => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Err(std::io::Error::other(e.to_string()))),
            Poll::Ready(None) => Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "WebSocket stream ended",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S> AsyncWrite for WebSocketStreamWrapper<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use std::task::Poll;
        use tokio_tungstenite::tungstenite::Message;

        let message = Message::Binary(buf.to_vec().into());
        let mut inner = std::pin::Pin::new(&mut self.inner);

        match inner.poll_ready_unpin(cx) {
            Poll::Ready(Ok(())) => match inner.start_send_unpin(message) {
                Ok(()) => Poll::Ready(Ok(buf.len())),
                Err(e) => Poll::Ready(Err(std::io::Error::other(e.to_string()))),
            },
            Poll::Ready(Err(e)) => Poll::Ready(Err(std::io::Error::other(e.to_string()))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut inner = std::pin::Pin::new(&mut self.inner);
        match inner.poll_flush_unpin(cx) {
            std::task::Poll::Ready(Ok(())) => std::task::Poll::Ready(Ok(())),
            std::task::Poll::Ready(Err(e)) => {
                std::task::Poll::Ready(Err(std::io::Error::other(e.to_string())))
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut inner = std::pin::Pin::new(&mut self.inner);
        match inner.poll_close_unpin(cx) {
            std::task::Poll::Ready(Ok(())) => std::task::Poll::Ready(Ok(())),
            std::task::Poll::Ready(Err(e)) => {
                std::task::Poll::Ready(Err(std::io::Error::other(e.to_string())))
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

struct HandshakeCheck {
    subprotocol: String,
    path: String,
    allowed_origins: Option<Vec<String>>,
}

impl Callback for HandshakeCheck {
    fn on_request(
        self,
        req: &Request,
        response: Response,
    ) -> std::result::Result<Response, ErrorResponse> {
        if req.uri().path() != self.path {
            debug!(
                "WebSocket path mismatch: {} != {}",
                req.uri().path(),
                self.path
            );
            return Err(rejection(http::StatusCode::NOT_FOUND));
        }

        if let Some(ref origins) = self.allowed_origins {
            let origin = req.headers().get("Origin").and_then(|v| v.to_str().ok());
            let allowed = origin.is_some_and(|o| origins.iter().any(|a| a.eq_ignore_ascii_case(o)));
            if !allowed {
                debug!("WebSocket origin rejected: {:?}", origin);
                return Err(rejection(http::StatusCode::FORBIDDEN));
            }
        }

        let has_mqtt_subprotocol = req
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|protocols| {
                protocols
                    .split(',')
                    .any(|p| p.trim() == self.subprotocol.as_str())
            });

        if has_mqtt_subprotocol {
            let mut response = response;
            response.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                http::HeaderValue::from_str(&self.subprotocol)
                    .unwrap_or_else(|_| http::HeaderValue::from_static("mqtt")),
            );
            Ok(response)
        } else {
            Ok(response)
        }
    }
}

fn rejection(status: http::StatusCode) -> ErrorResponse {
    let mut reject = ErrorResponse::new(None);
    *reject.status_mut() = status;
    reject
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_websocket_config_default() {
        let config = WebSocketServerConfig::default();
        assert_eq!(config.path, "/mqtt");
        assert_eq!(config.subprotocol, "mqtt");
        assert_eq!(config.max_frame_size, Some(16 * 1024 * 1024));
        assert_eq!(config.max_message_size, Some(64 * 1024 * 1024));
    }

    #[test]
    fn test_websocket_config_builder() {
        let config = WebSocketServerConfig::new()
            .with_path("/ws")
            .with_subprotocol("mqttv5.0");

        assert_eq!(config.path, "/ws");
        assert_eq!(config.subprotocol, "mqttv5.0");
    }

    #[test]
    fn health_check_request_matches_get_and_head_without_upgrade() {
        assert_eq!(
            health_check_request(b"GET /health HTTP/1.1\r\nHost: a\r\n\r\n", "/health"),
            Some(HealthCheckRequest::Get)
        );
        assert_eq!(
            health_check_request(b"HEAD /health HTTP/1.0\r\n\r\n", "/health"),
            Some(HealthCheckRequest::Head)
        );
        assert_eq!(
            health_check_request(b"GET /health HTTP/1.1\nHost: a\n\n", "/health"),
            Some(HealthCheckRequest::Get)
        );
        assert_eq!(
            health_check_request(b"GET http://a:80/health?x=1 HTTP/1.1\r\n\r\n", "/health"),
            Some(HealthCheckRequest::Get)
        );
    }

    #[test]
    fn health_check_request_rejects_everything_else() {
        let health = "/health";
        assert_eq!(
            health_check_request(b"GET /health HTTP/1.1\r\n", health),
            None
        );
        assert_eq!(
            health_check_request(b"POST /health HTTP/1.1\r\n\r\n", health),
            None
        );
        assert_eq!(
            health_check_request(b"get /health HTTP/1.1\r\n\r\n", health),
            None
        );
        assert_eq!(
            health_check_request(b"GET /healthz HTTP/1.1\r\n\r\n", health),
            None
        );
        assert_eq!(
            health_check_request(b"GET /health SPDY/3\r\n\r\n", health),
            None
        );
        assert_eq!(
            health_check_request(b"GET /health HTTP/1.1 extra\r\n\r\n", health),
            None
        );
        assert_eq!(
            health_check_request(
                b"GET /health HTTP/1.1\r\nconnection: upgrade\r\nupgrade: WebSocket\r\n\r\n",
                health
            ),
            None
        );
    }

    #[tokio::test]
    async fn request_head_stream_replays_the_head_before_the_inner_stream() {
        let inner: &[u8] = b" world";
        let mut stream = RequestHeadStream {
            head: b"hello".as_slice().into(),
            consumed: 0,
            inner: tokio::io::join(inner, tokio::io::sink()),
        };
        let mut read = String::new();
        stream.read_to_string(&mut read).await.unwrap();
        assert_eq!(read, "hello world");
    }

    #[tokio::test]
    async fn read_request_head_stops_at_the_size_bound() {
        let mut oversized = b"GET /health HTTP/1.1\r\nX: ".to_vec();
        oversized.resize(MAX_REQUEST_HEAD * 2, b'a');
        let mut source = oversized.as_slice();
        let head = read_request_head(&mut source, "/health").await.unwrap();
        assert_eq!(head.len(), MAX_REQUEST_HEAD);
        assert_eq!(source.len(), MAX_REQUEST_HEAD);
    }

    #[tokio::test]
    async fn read_request_head_stops_after_a_request_line_for_another_path() {
        let mut request = b"GET /mqtt HTTP/1.1\r\nX: ".to_vec();
        request.resize(MAX_REQUEST_HEAD * 2, b'a');
        let mut source = request.as_slice();
        let head = read_request_head(&mut source, "/health").await.unwrap();
        assert_eq!(head.len(), REQUEST_HEAD_CHUNK);
        assert_eq!(source.len(), MAX_REQUEST_HEAD * 2 - REQUEST_HEAD_CHUNK);
    }

    #[test]
    fn test_ws_config_build() {
        let config = WebSocketServerConfig::default();
        let ws_config = config.build_ws_config();

        assert!(ws_config.is_none());
    }
}
