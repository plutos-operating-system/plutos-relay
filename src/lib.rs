//! A dumb relay: rooms named by random 128-bit ids, bytes copied between
//! exactly two peers, nothing stored.
//!
//! Wire: `GET /r/<32 lowercase hex>` upgrades to a WebSocket (plain `ws`;
//! TLS is terminated by whatever fronts the relay). Binary messages from one
//! peer are copied unchanged to the other. The relay sends the other peer a
//! Text message `peer-joined` or `peer-left` as a hint; clients must never
//! trust it. A client that sends Text is closed (1003). `GET /healthz`
//! answers `ok`.
//!
//! The relay sees only the room id, sizes and times. It keeps no disk,
//! database or log of ids, payloads or addresses. A room exists only while
//! a peer is connected.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// Limits and timings. Every field has a safe default.
#[derive(Debug, Clone)]
pub struct Config {
    /// Largest message a peer may send, in bytes (over: close 1009).
    pub max_message_bytes: usize,
    /// Messages per second a room may carry (both peers together).
    pub msgs_per_sec: f64,
    /// How many messages a room may send at once.
    pub msg_burst: f64,
    /// Bytes per second a room may carry.
    pub bytes_per_sec: f64,
    /// Bytes a room may send at once.
    pub byte_burst: f64,
    /// Most rooms at once (beyond: HTTP 503).
    pub max_rooms: usize,
    /// A WebSocket ping goes out this often.
    pub ping_interval: Duration,
    /// A peer silent for this long is dropped.
    pub pong_timeout: Duration,
    /// Messages queued for one peer before it is dropped as too slow.
    pub queue_len: usize,
    /// How long a connection may take to finish its handshake.
    pub handshake_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_message_bytes: 262_144,
            msgs_per_sec: 40.0,
            msg_burst: 80.0,
            bytes_per_sec: 512.0 * 1024.0,
            byte_burst: 2.0 * 1024.0 * 1024.0,
            max_rooms: 100_000,
            ping_interval: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(60),
            queue_len: 64,
            handshake_timeout: Duration::from_secs(10),
        }
    }
}

struct Bucket {
    tokens: f64,
    rate: f64,
    cap: f64,
    last: Instant,
}

impl Bucket {
    fn new(rate: f64, cap: f64) -> Self {
        Bucket {
            tokens: cap,
            rate,
            cap,
            last: Instant::now(),
        }
    }
    fn take(&mut self, n: f64) -> bool {
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.cap);
        if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }
}

struct PeerSlot {
    id: u64,
    tx: mpsc::Sender<Message>,
    kill: Arc<Notify>,
}

struct Room {
    peers: Vec<PeerSlot>,
    msgs: Bucket,
    bytes: Bucket,
}

struct State {
    config: Config,
    rooms: Mutex<HashMap<String, Room>>,
    next_peer: AtomicU64,
}

impl State {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Room>> {
        self.rooms.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A peer's place in a room. Dropping it leaves the room.
struct Membership {
    state: Arc<State>,
    room: String,
    id: u64,
}

impl Drop for Membership {
    fn drop(&mut self) {
        let mut rooms = self.state.lock();
        let Some(room) = rooms.get_mut(&self.room) else {
            return;
        };
        room.peers.retain(|p| p.id != self.id);
        if room.peers.is_empty() {
            rooms.remove(&self.room);
        } else {
            for p in &room.peers {
                let _ = p.tx.try_send(Message::text("peer-left"));
            }
        }
    }
}

enum Join {
    Full,
    TooMany,
    Joined(Membership, mpsc::Receiver<Message>, Arc<Notify>),
}

fn join(state: &Arc<State>, room_id: &str) -> Join {
    let mut rooms = state.lock();
    if !rooms.contains_key(room_id) && rooms.len() >= state.config.max_rooms {
        return Join::TooMany;
    }
    let c = &state.config;
    let room = rooms.entry(room_id.to_string()).or_insert_with(|| Room {
        peers: Vec::new(),
        msgs: Bucket::new(c.msgs_per_sec, c.msg_burst),
        bytes: Bucket::new(c.bytes_per_sec, c.byte_burst),
    });
    if room.peers.len() >= 2 {
        return Join::Full;
    }
    let id = state.next_peer.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel(c.queue_len.max(2));
    let kill = Arc::new(Notify::new());
    for p in &room.peers {
        let _ = p.tx.try_send(Message::text("peer-joined"));
    }
    room.peers.push(PeerSlot {
        id,
        tx,
        kill: kill.clone(),
    });
    Join::Joined(
        Membership {
            state: state.clone(),
            room: room_id.to_string(),
            id,
        },
        rx,
        kill,
    )
}

/// What a message from `me` does: copy it on, or the reason to close.
fn forward(state: &State, room_id: &str, me: u64, data: Vec<u8>) -> Result<(), CloseCode> {
    let mut rooms = state.lock();
    let Some(room) = rooms.get_mut(room_id) else {
        return Ok(());
    };
    if !room.msgs.take(1.0) || !room.bytes.take(data.len() as f64) {
        return Err(CloseCode::Policy);
    }
    if let Some(other) = room.peers.iter().find(|p| p.id != me)
        && other.tx.try_send(Message::binary(data)).is_err()
    {
        // Too slow, or gone: drop it rather than buffer without bound.
        other.kill.notify_one();
    }
    Ok(())
}

fn room_of(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/r/")?;
    (id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(id)
}

fn reject(status: StatusCode) -> ErrorResponse {
    let mut r = ErrorResponse::new(None);
    *r.status_mut() = status;
    r
}

/// Answers a plain `GET /healthz` without a WebSocket. True if it was one.
async fn health(stream: &mut TcpStream) -> bool {
    let mut buf = [0u8; 16];
    for _ in 0..50 {
        let Ok(n) = stream.peek(&mut buf).await else {
            return false;
        };
        let head = &buf[..n];
        const WANT: &[u8] = b"GET /healthz";
        if head.len() >= WANT.len() {
            if head.starts_with(WANT) {
                // Read the whole request first, or closing would reset the connection.
                let mut seen = Vec::new();
                let mut chunk = [0u8; 512];
                while !seen.ends_with(b"\r\n\r\n") && seen.len() < 4096 {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = stream.shutdown().await;
                return true;
            }
            return false;
        }
        if !WANT.starts_with(head) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn handle(state: Arc<State>, mut stream: TcpStream, mut stop: watch::Receiver<bool>) {
    let cfg = &state.config;
    let handshake = async {
        if health(&mut stream).await {
            return None;
        }
        let mut joined = None;
        let mut room_id = String::new();
        let st = state.clone();
        let ws_cfg = WebSocketConfig::default()
            .max_message_size(Some(cfg.max_message_bytes + 1))
            .max_frame_size(Some(cfg.max_message_bytes + 1));
        let callback = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            let Some(id) = room_of(req.uri().path()) else {
                return Err(reject(StatusCode::NOT_FOUND));
            };
            match join(&st, id) {
                Join::Full => Err(reject(StatusCode::CONFLICT)),
                Join::TooMany => Err(reject(StatusCode::SERVICE_UNAVAILABLE)),
                Join::Joined(m, rx, kill) => {
                    room_id = id.to_string();
                    joined = Some((m, rx, kill));
                    Ok(resp)
                }
            }
        };
        let ws = tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(ws_cfg))
            .await
            .ok()?;
        let (m, rx, kill) = joined?;
        Some((ws, m, rx, kill, room_id))
    };
    let Ok(Some((mut ws, member, mut rx, kill, room_id))) =
        tokio::time::timeout(cfg.handshake_timeout, handshake).await
    else {
        return;
    };
    let max = cfg.max_message_bytes;
    let mut ping = tokio::time::interval(cfg.ping_interval);
    ping.tick().await;
    let mut last_seen = Instant::now();
    let close = |code: CloseCode| {
        Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        }))
    };
    loop {
        tokio::select! {
            incoming = ws.next() => {
                let Some(Ok(msg)) = incoming else {
                    if let Some(Err(tokio_tungstenite::tungstenite::Error::Capacity(_))) = incoming {
                        let _ = ws.send(close(CloseCode::Size)).await;
                    }
                    break;
                };
                last_seen = Instant::now();
                match msg {
                    Message::Binary(b) => {
                        if b.len() > max {
                            let _ = ws.send(close(CloseCode::Size)).await;
                            break;
                        }
                        if let Err(code) = forward(&state, &room_id, member.id, b.to_vec()) {
                            let _ = ws.send(close(code)).await;
                            break;
                        }
                    }
                    Message::Text(_) | Message::Frame(_) => {
                        let _ = ws.send(close(CloseCode::Unsupported)).await;
                        break;
                    }
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
            out = rx.recv() => {
                let Some(out) = out else { break };
                if ws.send(out).await.is_err() { break; }
            }
            _ = kill.notified() => {
                let _ = ws.send(close(CloseCode::Policy)).await;
                break;
            }
            _ = ping.tick() => {
                if last_seen.elapsed() > cfg.pong_timeout { break; }
                if ws.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
            }
            _ = stop.changed() => {
                let _ = ws.send(close(CloseCode::Away)).await;
                break;
            }
        }
    }
    drop(member);
    let _ = ws.close(None).await;
}

/// Serves until `shutdown` completes, then closes every peer.
pub async fn serve(
    listener: TcpListener,
    config: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let state = Arc::new(State {
        config,
        rooms: Mutex::new(HashMap::new()),
        next_peer: AtomicU64::new(1),
    });
    let (stop_tx, stop_rx) = watch::channel(false);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                tokio::spawn(handle(state.clone(), stream, stop_rx.clone()));
            }
        }
    }
    let _ = stop_tx.send(true);
    // Give peers a moment to send their close frames.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}
