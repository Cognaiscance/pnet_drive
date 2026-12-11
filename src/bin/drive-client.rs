//! Registers as drive-client, watches its folder, and reports changes to the holder.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pnet_drive::directory::{self, Peer};
use pnet_drive::local;
use pnet_drive::node::{self, NodeClient};
use pnet_drive::sync::{self, Downloader, Report, Watch};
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

    let watch = Arc::new(Mutex::new(Watch::new()));
    {
        let mut watch = watch.lock().unwrap_or_else(|err| err.into_inner());
        if let Err(err) = watch.poll(&folder) {
            log::error!("[drive-client] folder {}: {err}", folder.display());
            std::process::exit(1);
        }
    }
    let pull_watch = Arc::clone(&watch);
    let pull_folder = folder.clone();
    thread::spawn(move || pull_loop(push, pull_folder, pull_watch));
    let mut index_gen: u64 = 1;
    let mut report: Option<Report> = None;

    loop {
        let busy = report.as_ref().is_some_and(|item| !item.is_done());
        thread::sleep(if busy {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(2)
        });
        if !busy {
            let changes = {
                let mut watch = watch.lock().unwrap_or_else(|err| err.into_inner());
                match watch.poll(&folder) {
                    Ok(changes) => changes,
                    Err(err) => {
                        log::error!("[drive-client] folder {}: {err}", folder.display());
                        continue;
                    }
                }
            };
            if changes.is_empty() {
                watch.lock().unwrap_or_else(|err| err.into_inner()).commit();
                if let Some(peer) = holder(&node, &token) {
                    send_index(&node, &token, &peer, &folder, &mut index_gen);
                }
            } else {
                let next = Report::new(changes);
                watch
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .commit_pending(&next.waiting_paths());
                report = Some(next);
            }
        }
        let Some(peer) = holder(&node, &token) else {
            continue;
        };
        let Some(current) = report.as_mut().filter(|item| !item.is_done()) else {
            continue;
        };
        let mut sent = 0;
        while sent < sync::SENDS_PER_TICK {
            let Some(packet) = current.current().map(|item| item.to_vec()) else {
                break;
            };
            match node.send(&token, &peer.device, &peer.app, &packet) {
                Ok(()) => {
                    if let Some(done) = current.accepted() {
                        if done.delete {
                            log::info!("[drive-client] reported delete {}", done.path);
                        } else {
                            log::info!("[drive-client] reported {}", done.path);
                        }
                    }
                    sent += 1;
                }
                Err(err) if err.is_rate_limited() => {
                    log::warn!(
                        "[drive-client] local node rate limit; the rest waits for the next tick"
                    );
                    break;
                }
                Err(err) => {
                    log::error!("[drive-client] send: {err}");
                    break;
                }
            }
        }
        if report.as_ref().is_some_and(|item| item.is_done()) {
            report = None;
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

fn send_index(
    node: &NodeClient,
    token: &[u8; 16],
    peer: &Peer,
    folder: &Path,
    index_gen: &mut u64,
) {
    let paths = match local::list(folder) {
        Ok(entries) => entries.into_iter().map(|entry| entry.path).collect::<Vec<_>>(),
        Err(err) => {
            log::error!("[drive-client] folder {}: {err}", folder.display());
            return;
        }
    };
    for packet in sync::index_packets(&paths, *index_gen) {
        if let Err(err) = node.send(token, &peer.device, &peer.app, &packet) {
            log::error!("[drive-client] index: {err}");
            return;
        }
    }
    *index_gen = index_gen.wrapping_add(1);
}

fn pull_loop(socket: std::net::UdpSocket, folder: std::path::PathBuf, watch: Arc<Mutex<Watch>>) {
    let mut down = Downloader::new();
    let mut buf = [0u8; 8192];
    loop {
        match socket.recv(&mut buf) {
            Ok(n) => {
                let Some(push) = node::parse_push(&buf[..n]) else {
                    continue;
                };
                let mut watch = watch.lock().unwrap_or_else(|err| err.into_inner());
                if let Some((path, hash)) = sync::parse_stored(&push.payload) {
                    watch.stored(&path, hash);
                    log::info!("[drive-client] server stored {path}");
                    continue;
                }
                match down.apply(&folder, &push.payload) {
                    Ok(paths) => {
                        for path in paths {
                            watch.quiet(&path);
                            log::info!("[drive-client] wrote {path}");
                        }
                    }
                    Err(err) => log::error!("[drive-client] download: {err}"),
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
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
