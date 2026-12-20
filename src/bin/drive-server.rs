//! Registers as drive-server, opens the file store, and lists folders on the portal.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pnet_drive::directory::{self, Directory};
use pnet_drive::node::{self, NodeClient};
use pnet_drive::page;
use pnet_drive::share::{Person, Route, ShareBook};
use pnet_drive::store::Store;
use pnet_drive::sync;
use pnet_drive::wire::Server;
use pnet_drive::{
    DEFAULT_HTTP_PORT, DEFAULT_SERVER_PUSH, SERVER_ALIAS, WEB_SLUG, WEB_TITLE,
};

struct Held {
    server: Server,
    store: Store,
    book: ShareBook,
    contacts: Vec<Person>,
}

fn main() {
    pnet_drive::log_setup::init("drive-server");
    let addr = env_or("PNET_ADDR", "127.0.0.1:7777");
    let addr: SocketAddr = addr.parse().unwrap_or_else(|_| {
        log::error!("[drive-server] PNET_ADDR is not host:port");
        std::process::exit(1);
    });
    let push_port = env_or("DRIVE_PUSH_PORT", &DEFAULT_SERVER_PUSH.to_string())
        .parse()
        .unwrap_or(DEFAULT_SERVER_PUSH);
    let http_port = env_or("DRIVE_HTTP_PORT", &DEFAULT_HTTP_PORT.to_string())
        .parse()
        .unwrap_or(DEFAULT_HTTP_PORT);
    let portal = env_or("PNET_PORTAL", "http://127.0.0.1:8777");

    let push = node::bind_push(push_port).unwrap_or_else(|err| {
        log::error!("[drive-server] bind 127.0.0.1:{push_port}: {err}");
        std::process::exit(1);
    });
    let node = NodeClient::connect(addr).unwrap_or_else(|err| {
        log::error!("[drive-server] local node {addr}: {err}");
        std::process::exit(1);
    });
    let token_path = node::token_path("drive-server");
    let token = match node.register(SERVER_ALIAS, push_port) {
        Ok(token) => {
            if let Err(err) = node::save_token(&token_path, &token) {
                log::error!("[drive-server] token file: {err}");
            }
            log::info!("[drive-server] registered as {SERVER_ALIAS}");
            token
        }
        Err(err) => {
            log::error!("[drive-server] register failed: {err}");
            std::process::exit(1);
        }
    };

    let dir = node::data_dir();
    let held = match Store::open(&dir) {
        Ok(store) => {
            let server = Server::open(&store);
            let book = match ShareBook::open(&dir) {
                Ok(book) => book,
                Err(err) => {
                    log::error!("[drive-server] shares: {err}");
                    std::process::exit(1);
                }
            };
            Arc::new(Mutex::new(Held {
                server,
                store,
                book,
                contacts: Vec::new(),
            }))
        }
        Err(err) => {
            log::error!("[drive-server] store {}: {err}", dir.display());
            std::process::exit(1);
        }
    };
    log::info!("[drive-server] store {}", dir.display());

    let listener = match TcpListener::bind(("127.0.0.1", http_port)) {
        Ok(listener) => listener,
        Err(err) => {
            log::error!("[drive-server] http 127.0.0.1:{http_port}: {err}");
            std::process::exit(1);
        }
    };
    listener.set_nonblocking(true).ok();
    let page_held = Arc::clone(&held);
    thread::spawn(move || http_loop(listener, page_held));
    let push_held = Arc::clone(&held);
    thread::spawn(move || push_loop(push, push_held, node, token));

    for attempt in 1..=5 {
        match portal_register(&portal, http_port) {
            Ok(()) => {
                log::info!("[drive-server] portal /apps/{WEB_SLUG}/ → 127.0.0.1:{http_port}");
                break;
            }
            Err(err) => {
                log::error!("[drive-server] portal register attempt {attempt}: {err}");
                if attempt == 5 {
                    log::error!("[drive-server] the page is on 127.0.0.1:{http_port} only");
                }
                thread::sleep(Duration::from_millis(400));
            }
        }
    }

    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

struct OutQueue {
    app: [u8; 16],
    packets: VecDeque<Vec<u8>>,
}

fn push_loop(
    socket: std::net::UdpSocket,
    held: Arc<Mutex<Held>>,
    node: NodeClient,
    token: [u8; 16],
) {
    let mut queues: HashMap<[u8; 16], OutQueue> = HashMap::new();
    let mut order: VecDeque<[u8; 16]> = VecDeque::new();
    let mut buf = [0u8; 8192];
    let mut seen: Option<Seen> = None;
    loop {
        match socket.recv(&mut buf) {
            Ok(n) => {
                if let Some(push) = node::parse_push(&buf[..n]) {
                    let fresh = refresh(&node, &token, &mut seen);
                    if let Some(fresh) = fresh {
                        apply_directory(&held, &fresh);
                    }
                    match sender(&seen, &push.sender_app) {
                        Some(Who::Client(device)) => {
                            let replies = {
                                let mut guard = held.lock().unwrap_or_else(|err| err.into_inner());
                                let Held {
                                    server,
                                    store,
                                    book,
                                    ..
                                } = &mut *guard;
                                let rev = server.drive().rev();
                                let replies = server.handle(store, device, &push.payload);
                                let effects = server.drive().since(rev);
                                book.observe(server.drive(), &effects);
                                book.protect(store);
                                replies
                            };
                            enqueue(&mut queues, &mut order, device, push.sender_app, replies);
                        }
                        Some(Who::Contact { user, device }) => {
                            let replies = {
                                let mut guard = held.lock().unwrap_or_else(|err| err.into_inner());
                                let Held {
                                    server,
                                    store,
                                    book,
                                    ..
                                } = &mut *guard;
                                book.incoming(
                                    store,
                                    server.drive(),
                                    user,
                                    device,
                                    push.sender_app,
                                    &push.payload,
                                )
                            };
                            enqueue(&mut queues, &mut order, device, push.sender_app, replies);
                        }
                        None => {
                            log::error!(
                                "[drive-server] the packet did not come from an approved drive client"
                            );
                        }
                    }
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut => {}
            Err(err) => {
                log::error!("[drive-server] push: {err}");
                thread::sleep(Duration::from_millis(200));
            }
        }
        let stale = match &seen {
            None => true,
            Some(seen) => seen.at.elapsed() >= Duration::from_secs(2),
        };
        if stale {
            if let Some(fresh) = refresh(&node, &token, &mut seen) {
                apply_directory(&held, &fresh);
            }
        }
        let share_packets = {
            let mut guard = held.lock().unwrap_or_else(|err| err.into_inner());
            let Held { server, book, .. } = &mut *guard;
            book.outgoing(server.drive())
        };
        for packet in share_packets {
            enqueue(
                &mut queues,
                &mut order,
                packet.device,
                packet.app,
                vec![packet.packet],
            );
        }
        send_outbox(&node, &token, &mut queues, &mut order);
    }
}

struct Seen {
    at: std::time::Instant,
    dir: Directory,
    contacts: Vec<Person>,
    routes: Vec<Route>,
}

enum Who {
    Client([u8; 16]),
    Contact { user: [u8; 16], device: [u8; 16] },
}

fn refresh(node: &NodeClient, token: &[u8; 16], seen: &mut Option<Seen>) -> Option<Seen> {
    let reply = node.get_data(token).ok()?;
    let dir = directory::parse_get_data(&reply).ok()?;
    let accepts = node
        .get_accepts(token)
        .ok()
        .and_then(|reply| directory::parse_accepts(&reply).ok())
        .unwrap_or_default();
    let contacts: Vec<Person> = accepts
        .iter()
        .map(|accepted| Person {
            id: accepted.id,
            alias: accepted.alias.clone(),
        })
        .collect();
    let mut routes = Vec::new();
    for person in &contacts {
        let Some(contact) = dir.contacts.iter().find(|contact| contact.id == person.id) else {
            continue;
        };
        let Some(peer) = directory::contact_holder(contact) else {
            continue;
        };
        routes.push(Route {
            contact: person.id,
            device: peer.device,
            app: peer.app,
        });
    }
    let fresh = Seen {
        at: std::time::Instant::now(),
        dir,
        contacts,
        routes,
    };
    *seen = Some(Seen {
        at: fresh.at,
        dir: fresh.dir.clone(),
        contacts: fresh.contacts.clone(),
        routes: fresh.routes.clone(),
    });
    Some(fresh)
}

fn apply_directory(held: &Mutex<Held>, seen: &Seen) {
    let mut guard = held.lock().unwrap_or_else(|err| err.into_inner());
    for contact in &seen.dir.contacts {
        guard.book.set_alias(contact.id, &contact.alias);
    }
    guard.book.set_routes(&seen.routes);
    guard.contacts = seen.contacts.clone();
}

fn sender(seen: &Option<Seen>, app: &[u8; 16]) -> Option<Who> {
    let seen = seen.as_ref()?;
    if let Some(device) = directory::client_device(&seen.dir, app) {
        return Some(Who::Client(device));
    }
    let (contact, device) = directory::contact_of_server(&seen.dir, app)?;
    Some(Who::Contact {
        user: contact.id,
        device: device.id,
    })
}

fn enqueue(
    queues: &mut HashMap<[u8; 16], OutQueue>,
    order: &mut VecDeque<[u8; 16]>,
    device: [u8; 16],
    app: [u8; 16],
    replies: Vec<Vec<u8>>,
) {
    if replies.is_empty() {
        return;
    }
    let queue = queues.entry(device).or_insert_with(|| OutQueue {
        app,
        packets: VecDeque::new(),
    });
    let idle = queue.packets.is_empty();
    queue.app = app;
    queue.packets.extend(replies);
    if idle {
        order.push_back(device);
    }
}

fn send_outbox(
    node: &NodeClient,
    token: &[u8; 16],
    queues: &mut HashMap<[u8; 16], OutQueue>,
    order: &mut VecDeque<[u8; 16]>,
) {
    let mut sent = 0;
    while sent < sync::SENDS_PER_TICK {
        let Some(device) = order.pop_front() else {
            break;
        };
        let (app, packet) = {
            let Some(queue) = queues.get_mut(&device) else {
                continue;
            };
            let Some(packet) = queue.packets.pop_front() else {
                continue;
            };
            (queue.app, packet)
        };
        match node.send(token, &device, &app, &packet) {
            Ok(()) => {
                sent += 1;
                if queues
                    .get(&device)
                    .is_some_and(|queue| !queue.packets.is_empty())
                {
                    order.push_back(device);
                }
            }
            Err(err) if err.is_rate_limited() => {
                if let Some(queue) = queues.get_mut(&device) {
                    queue.packets.push_front(packet);
                }
                order.push_front(device);
                log::warn!(
                    "[drive-server] local node rate limit; the rest waits for the next tick"
                );
                break;
            }
            Err(err) => {
                if let Some(queue) = queues.get_mut(&device) {
                    queue.packets.push_front(packet);
                }
                order.push_front(device);
                log::error!("[drive-server] send: {err}");
                break;
            }
        }
    }
}

fn http_loop(listener: TcpListener, held: Arc<Mutex<Held>>) {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let held = Arc::clone(&held);
                thread::spawn(move || {
                    if let Err(err) = serve_http(stream, &held) {
                        log::error!("[drive-server] http: {err}");
                    }
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                log::error!("[drive-server] accept: {err}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn serve_http(mut stream: TcpStream, held: &Mutex<Held>) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .ok();
    let raw = read_request(&mut stream)?;
    if raw.is_empty() {
        return Ok(());
    }
    let response = {
        let mut guard = held.lock().unwrap_or_else(|err| err.into_inner());
        let Held {
            server,
            store,
            book,
            contacts,
        } = &mut *guard;
        page::handle_with(server.drive_mut(), store, book, contacts, &raw)
    };
    stream.write_all(&response).map_err(|err| err.to_string())
}

fn read_request(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp).map_err(|err| err.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..split]);
            let len = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    if key.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            if len > 32 * 1024 * 1024 {
                return Err("upload is larger than 32 MiB".into());
            }
            if buf.len() >= split + 4 + len {
                break;
            }
        }
        if buf.len() > 32 * 1024 * 1024 + 8192 {
            return Err("upload is larger than 32 MiB".into());
        }
    }
    Ok(buf)
}

fn portal_register(portal: &str, port: u16) -> Result<(), String> {
    let body = format!("slug={WEB_SLUG}&port={port}&title={}", form_enc(WEB_TITLE));
    http_post(portal, "/api/app-web/register", &body)
}

fn http_post(base: &str, path: &str, body: &str) -> Result<(), String> {
    let base = base.trim_end_matches('/');
    let (host, port) = parse_http(base)?;
    let mut stream = TcpStream::connect((host.as_str(), port)).map_err(|err| err.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .ok();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|err| err.to_string())?;
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|err| err.to_string())?;
    if resp.starts_with("HTTP/1.1 200") || resp.starts_with("HTTP/1.0 200") {
        Ok(())
    } else {
        Err(resp.lines().next().unwrap_or("portal error").to_string())
    }
}

fn parse_http(url: &str) -> Result<(String, u16), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "portal URL must be http://".to_string())?;
    let hostport = rest.split('/').next().unwrap_or(rest);
    if let Some((host, port)) = hostport.rsplit_once(':') {
        let port = port.parse().map_err(|_| "bad portal port".to_string())?;
        Ok((host.to_string(), port))
    } else {
        Ok((hostport.to_string(), 80))
    }
}

fn form_enc(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}
