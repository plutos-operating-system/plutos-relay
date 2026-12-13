//! The relay binary. Settings come from the environment (or `--bind ADDR`).

use std::str::FromStr;

use plutos_relay::{Config, serve};

fn env<T: FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let mut bind = std::env::var("PLUTOS_RELAY_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--bind" => match args.next() {
                Some(v) => bind = v,
                None => {
                    eprintln!("--bind needs an address");
                    return std::process::ExitCode::from(2);
                }
            },
            _ => {
                eprintln!("usage: plutos-relay [--bind ADDR]");
                return std::process::ExitCode::from(2);
            }
        }
    }
    let mut c = Config::default();
    if let Some(v) = env("PLUTOS_RELAY_MAX_MESSAGE") {
        c.max_message_bytes = v;
    }
    if let Some(v) = env("PLUTOS_RELAY_MSGS_PER_SEC") {
        c.msgs_per_sec = v;
    }
    if let Some(v) = env("PLUTOS_RELAY_MSG_BURST") {
        c.msg_burst = v;
    }
    if let Some(v) = env("PLUTOS_RELAY_BYTES_PER_SEC") {
        c.bytes_per_sec = v;
    }
    if let Some(v) = env("PLUTOS_RELAY_BYTE_BURST") {
        c.byte_burst = v;
    }
    if let Some(v) = env("PLUTOS_RELAY_MAX_ROOMS") {
        c.max_rooms = v;
    }
    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("plutos-relay: cannot listen: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    eprintln!("plutos-relay: listening");
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    match serve(listener, c, stop).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("plutos-relay: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
