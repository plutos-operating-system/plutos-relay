use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use plutos_relay::{Config, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const ROOM: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210";

async fn start(config: Config) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(serve(l, config, std::future::pending()));
    addr
}

async fn join(addr: SocketAddr, room: &str) -> Result<Ws, WsError> {
    connect_async(format!("ws://{addr}/r/{room}"))
        .await
        .map(|(w, _)| w)
}

async fn next(ws: &mut Ws) -> Message {
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out")
        .expect("stream ended")
        .expect("ws error")
}

/// The next non-hint, non-ping message.
async fn next_data(ws: &mut Ws) -> Message {
    loop {
        match next(ws).await {
            Message::Text(t) if t.starts_with("peer-") => {}
            Message::Ping(_) | Message::Pong(_) => {}
            m => return m,
        }
    }
}

async fn expect_close(ws: &mut Ws, code: CloseCode) {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out")
        {
            Some(Ok(Message::Close(Some(f)))) => {
                assert_eq!(f.code, code);
                return;
            }
            Some(Ok(Message::Close(None))) | None => panic!("closed without code {code:?}"),
            Some(Ok(_)) => {}
            Some(Err(e)) => panic!("error instead of close: {e}"),
        }
    }
}

fn status(e: WsError) -> u16 {
    match e {
        WsError::Http(r) => r.status().as_u16(),
        other => panic!("not an HTTP refusal: {other}"),
    }
}

#[tokio::test]
async fn two_peers_exchange_bytes_both_ways() {
    let a = start(Config::default()).await;
    let mut x = join(a, ROOM).await.unwrap();
    let mut y = join(a, ROOM).await.unwrap();
    let blob: Vec<u8> = (0..=255).collect();
    x.send(Message::binary(blob.clone())).await.unwrap();
    assert_eq!(next_data(&mut y).await, Message::binary(blob.clone()));
    y.send(Message::binary(vec![9, 8, 7])).await.unwrap();
    assert_eq!(next_data(&mut x).await, Message::binary(vec![9, 8, 7]));
}

#[tokio::test]
async fn a_third_peer_is_refused_with_409() {
    let a = start(Config::default()).await;
    let _x = join(a, ROOM).await.unwrap();
    let _y = join(a, ROOM).await.unwrap();
    assert_eq!(status(join(a, ROOM).await.unwrap_err()), 409);
}

#[tokio::test]
async fn bad_ids_and_paths_are_404() {
    let a = start(Config::default()).await;
    for bad in [
        "short",
        &ROOM.to_uppercase(),
        "0123456789abcdef0123456789abcdeg",
    ] {
        assert_eq!(status(join(a, bad).await.unwrap_err()), 404, "{bad}");
    }
    let e = connect_async(format!("ws://{a}/elsewhere"))
        .await
        .unwrap_err();
    assert_eq!(status(e), 404);
}

#[tokio::test]
async fn healthz_says_ok() {
    let a = start(Config::default()).await;
    let mut s = TcpStream::connect(a).await.unwrap();
    s.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n\r\n")
        .await
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200"));
    assert!(out.ends_with("ok"));
}

#[tokio::test]
async fn text_from_a_client_closes_it() {
    let a = start(Config::default()).await;
    let mut x = join(a, ROOM).await.unwrap();
    x.send(Message::text("hello")).await.unwrap();
    expect_close(&mut x, CloseCode::Unsupported).await;
}

#[tokio::test]
async fn an_oversized_message_closes_the_sender() {
    let a = start(Config {
        max_message_bytes: 1000,
        ..Config::default()
    })
    .await;
    let mut x = join(a, ROOM).await.unwrap();
    let mut y = join(a, ROOM).await.unwrap();
    x.send(Message::binary(vec![0u8; 5000])).await.unwrap();
    expect_close(&mut x, CloseCode::Size).await;
    // The other peer got nothing but the hint that it left.
    loop {
        match next(&mut y).await {
            Message::Text(t) if t == "peer-left" => break,
            Message::Binary(_) => panic!("oversized bytes were copied"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn a_flooder_is_closed() {
    let a = start(Config {
        msg_burst: 5.0,
        msgs_per_sec: 1.0,
        ..Config::default()
    })
    .await;
    let mut x = join(a, ROOM).await.unwrap();
    let _y = join(a, ROOM).await.unwrap();
    for _ in 0..50 {
        if x.send(Message::binary(vec![1u8; 10])).await.is_err() {
            break;
        }
    }
    expect_close(&mut x, CloseCode::Policy).await;
}

#[tokio::test]
async fn the_byte_budget_is_enforced_too() {
    let a = start(Config {
        byte_burst: 1000.0,
        bytes_per_sec: 1.0,
        ..Config::default()
    })
    .await;
    let mut x = join(a, ROOM).await.unwrap();
    let _y = join(a, ROOM).await.unwrap();
    for _ in 0..5 {
        let _ = x.send(Message::binary(vec![1u8; 400])).await;
    }
    expect_close(&mut x, CloseCode::Policy).await;
}

#[tokio::test]
async fn a_room_is_freed_after_both_leave() {
    let a = start(Config {
        max_rooms: 1,
        ..Config::default()
    })
    .await;
    let x = join(a, ROOM).await.unwrap();
    let y = join(a, ROOM).await.unwrap();
    // A second room does not fit while the first exists.
    assert_eq!(status(join(a, OTHER).await.unwrap_err()), 503);
    drop(x);
    drop(y);
    let mut ok = None;
    for _ in 0..50 {
        if let Ok(w) = join(a, OTHER).await {
            ok = Some(w);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut p = ok.expect("room was not freed");
    let mut q = join(a, OTHER).await.unwrap();
    p.send(Message::binary(vec![1])).await.unwrap();
    assert_eq!(next_data(&mut q).await, Message::binary(vec![1]));
}

#[tokio::test]
async fn peers_get_joined_and_left_hints() {
    let a = start(Config::default()).await;
    let mut x = join(a, ROOM).await.unwrap();
    let y = join(a, ROOM).await.unwrap();
    assert_eq!(next(&mut x).await, Message::text("peer-joined"));
    drop(y);
    assert_eq!(next(&mut x).await, Message::text("peer-left"));
}

#[tokio::test]
async fn bytes_do_not_cross_rooms() {
    let a = start(Config::default()).await;
    let mut x = join(a, ROOM).await.unwrap();
    let mut y = join(a, ROOM).await.unwrap();
    let mut z = join(a, OTHER).await.unwrap();
    x.send(Message::binary(vec![5])).await.unwrap();
    assert_eq!(next_data(&mut y).await, Message::binary(vec![5]));
    let nothing = tokio::time::timeout(Duration::from_millis(300), z.next()).await;
    assert!(nothing.is_err(), "a stranger's room got bytes");
}
