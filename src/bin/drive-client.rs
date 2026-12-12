//! Registers as drive-client, watches its folder, and sends one notice per action.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pnet_drive::directory::{self, Peer};
use pnet_drive::local;
use pnet_drive::node::{self, NodeClient};
use pnet_drive::sync;
use pnet_drive::wire::{self, Client};
use pnet_drive::{CLIENT_ALIAS, DEFAULT_CLIENT_PUSH};

fn main() {
    pnet_drive::log_setup::init("drive-client");
    let addr = env_or("PNET_ADDR", "127.0.0.1:7777");
    let addr: SocketAddr = addr.parse().unwrap_or_else(|_| {
        log::error!("[drive-client] PNET_ADDR is not host:port");
        std::process::exit(1);
    });
    let push_port = env_or("DRIVE_PUSH_PORT", &DEFAULT_CLIENT_PUSH.to_string())
        .parse()
        .unwrap_or(DEFAULT_CLIENT_PUSH);

    let push = node::bind_push(push_port).unwrap_or_else(|err| {
        log::error!("[drive-client] bind 127.0.0.1:{push_port}: {err}");
        std::process::exit(1);
    });
    let node = NodeClient::connect(addr).unwrap_or_else(|err| {
        log::error!("[drive-client] local node {addr}: {err}");
        std::process::exit(1);
    });
    let token_path = node::token_path("drive-client");
    let token = match node.register(CLIENT_ALIAS, push_port) {
        Ok(token) => {
            if let Err(err) = node::save_token(&token_path, &token) {
                log::error!("[drive-client] token file: {err}");
            }
            log::info!("[drive-client] registered as {CLIENT_ALIAS}");
            token
        }
        Err(err) => {
            log::error!("[drive-client] register failed: {err}");
            std::process::exit(1);
        }
    };

    let folder = local::folder_dir();
    if let Err(err) = local::ensure(&folder) {
        log::error!("[drive-client] folder {}: {err}", folder.display());
        std::process::exit(1);
    }
    match local::list(&folder) {
        Ok(entries) => {
            log::info!(
                "[drive-client] folder {} ({} entries)",
                folder.display(),
                entries.len()
            );
        }
        Err(err) => {
            log::error!("[drive-client] folder {}: {err}", folder.display());
            std::process::exit(1);
        }
    }

    let client = match Client::open(folder, wire::aligned_path()) {
        Ok(client) => Arc::new(Mutex::new(client)),
        Err(err) => {
            log::error!("[drive-client] snapshot: {err}");
            std::process::exit(1);
        }
    };
    let pull_client = Arc::clone(&client);
    thread::spawn(move || pull_loop(push, pull_client));

    loop {
        let busy = client
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_busy();
        thread::sleep(if busy {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(2)
        });
        {
            let mut client = client.lock().unwrap_or_else(|err| err.into_inner());
            if let Err(err) = client.prepare() {
                log::error!("[drive-client] folder: {err}");
                continue;
            }
        }
        let Some(peer) = holder(&node, &token) else {
            continue;
        };
        let mut sent = 0;
        while sent < sync::SENDS_PER_TICK {
            let packet = client
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take_next();
            let Some(packet) = packet else {
                break;
            };
            match node.send(&token, &peer.device, &peer.app, &packet) {
                Ok(()) => {
                    client.lock().unwrap_or_else(|err| err.into_inner()).sent();
                    sent += 1;
                }
                Err(err) if err.is_rate_limited() => {
                    client
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .unsent(packet);
                    log::warn!(
                        "[drive-client] local node rate limit; the rest waits for the next tick"
                    );
                    break;
                }
                Err(err) => {
                    client
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .unsent(packet);
                    log::error!("[drive-client] send: {err}");
                    break;
                }
            }
        }
    }
}

fn holder(node: &NodeClient, token: &[u8; 16]) -> Option<Peer> {
    match node.get_data(token).and_then(|reply| {
        directory::parse_get_data(&reply).map_err(|_| node::NodeError::Unexpected)
    }) {
        Ok(dir) => match directory::report_server(&dir) {
            Some(peer) => Some(peer),
            None => {
                log::error!("[drive-client] no drive server is approved yet");
                None
            }
        },
        Err(err) => {
            log::error!("[drive-client] directory: {err}");
            None
        }
    }
}

fn pull_loop(socket: std::net::UdpSocket, client: Arc<Mutex<Client>>) {
    let mut buf = [0u8; 8192];
    loop {
        match socket.recv(&mut buf) {
            Ok(n) => {
                let Some(push) = node::parse_push(&buf[..n]) else {
                    continue;
                };
                let mut client = client.lock().unwrap_or_else(|err| err.into_inner());
                if let Err(err) = client.receive(&push.payload) {
                    log::error!("[drive-client] download: {err}");
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut => {}
            Err(err) => {
                log::error!("[drive-client] push: {err}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}
