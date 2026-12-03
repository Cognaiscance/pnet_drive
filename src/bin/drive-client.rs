//! Registers as drive-client, watches its folder, and reports changes to the holder.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pnet_drive::directory;
use pnet_drive::local;
use pnet_drive::node::{self, NodeClient};
use pnet_drive::sync::{self, Change, Downloader, Watch};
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

    loop {
        thread::sleep(Duration::from_secs(2));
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
        let holder = match node.get_data(&token).and_then(|reply| {
            directory::parse_get_data(&reply).map_err(|_| pnet_drive::node::NodeError::Unexpected)
        }) {
            Ok(dir) => dir,
            Err(err) => {
                log::error!("[drive-client] directory: {err}");
                continue;
            }
        };
        let Some(peer) = directory::report_server(&holder) else {
            log::error!("[drive-client] no drive server is approved yet");
            continue;
        };
        let mut waiting = HashSet::new();
        let mut failed = false;
        for change in &changes {
            for packet in sync::encode(change, false) {
                if let Err(err) = node.send(&token, &peer.device, &peer.app, &packet) {
                    log::error!("[drive-client] send: {err}");
                    failed = true;
                }
            }
            match change {
                Change::File { path, .. } | Change::Mkdir(path) => {
                    waiting.insert(path.clone());
                    log::info!("[drive-client] reported {path}");
                }
                Change::Delete(path) => log::info!("[drive-client] reported delete {path}"),
            }
        }
        {
            let mut watch = watch.lock().unwrap_or_else(|err| err.into_inner());
            if changes.is_empty() {
                watch.commit();
            } else {
                watch.commit_pending(&waiting);
            }
        }
        if failed {
            continue;
        }
        let paths = match local::list(&folder) {
            Ok(entries) => entries.into_iter().map(|entry| entry.path).collect::<Vec<_>>(),
            Err(err) => {
                log::error!("[drive-client] folder {}: {err}", folder.display());
                continue;
            }
        };
        for packet in sync::index_packets(&paths, index_gen) {
            if let Err(err) = node.send(&token, &peer.device, &peer.app, &packet) {
                log::error!("[drive-client] index: {err}");
                break;
            }
        }
        index_gen = index_gen.wrapping_add(1);
    }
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
