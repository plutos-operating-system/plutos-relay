//! The push service binary. Settings come from the environment (or
//! `--bind ADDR`).
//!
//! It holds no keys yet, so every request answers `off`. The Apple and
//! Google senders come next; until then this binary only checks requests
//! and enforces limits.

use plutos_push::{Config, Senders, serve};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let mut bind = std::env::var("PLUTOS_PUSH_BIND").unwrap_or_else(|_| "127.0.0.1:8081".into());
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
                eprintln!("usage: plutos-push [--bind ADDR]");
                return std::process::ExitCode::from(2);
            }
        }
    }
    let c = Config {
        // Behind the proxy, the caller's address is the last X-Forwarded-For entry.
        trust_forwarded_for: std::env::var("PLUTOS_PUSH_TRUST_FORWARDED_FOR").as_deref() == Ok("1"),
        ..Config::default()
    };
    let senders = Senders::none();
    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("plutos-push: cannot listen: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    eprintln!("plutos-push: listening (apns: off, fcm: off)");
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    match serve(listener, c, senders, stop).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("plutos-push: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
