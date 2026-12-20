//! Files this user shares, and files contacts share with this user.
//!
//! Both live on the server. The user's own map is unchanged, so a client
//! never copies a shared file into its folder.
//!
//! An outbound grant names a path and a contact. A folder grant covers every
//! file stored under it. The owner's server sends one notice at a time, the
//! same notices a client sends, and retries that notice until the contact's
//! server answers. The contact's server keeps a separate map and asks for
//! bytes it does not already have.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::actions::{plan_notices, Body, Decision, Drive, Effect, Item, Kind, Notice, Reject};
use crate::store::{self, Store};
use crate::wire;

const RECORD: &str = "SHARE1";

/// A contact the page can offer in the share control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub id: [u8; 16],
    pub alias: String,
}

/// Where to send this contact's share notices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub contact: [u8; 16],
    pub device: [u8; 16],
    pub app: [u8; 16],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub device: [u8; 16],
    pub app: [u8; 16],
    pub packet: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct SharedFile {
    pub path: String,
    pub folder: bool,
    pub size: u64,
    pub waiting: bool,
}

#[derive(Clone, Debug)]
pub struct SharedFolder {
    pub contact: [u8; 16],
    pub alias: String,
    pub files: Vec<SharedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Grant {
    contact: [u8; 16],
    path: String,
}

#[derive(Clone, Debug, Default)]
struct Told {
    items: BTreeMap<String, Item>,
    gens: BTreeMap<String, u64>,
}

struct Incoming {
    alias: String,
    drive: Drive,
    store: Store,
    /// Where to ask again for bytes this map is still waiting on.
    reply_device: [u8; 16],
    reply_app: [u8; 16],
    /// Give chunks still arriving for one wanted path.
    give: HashMap<String, PartialGive>,
}

struct PartialGive {
    hash: [u8; 32],
    size: u64,
    buf: Vec<u8>,
    spans: Vec<(u64, u64)>,
}

#[derive(Default)]
struct Lane {
    pending: VecDeque<Notice>,
    inflight: Option<Notice>,
    sent_at: Option<Instant>,
}

/// Outbound grants and one inbound map per contact.
pub struct ShareBook {
    dir: Option<PathBuf>,
    grants: Vec<Grant>,
    told: BTreeMap<[u8; 16], Told>,
    incoming: BTreeMap<[u8; 16], Incoming>,
    lanes: BTreeMap<[u8; 16], Lane>,
    routes: BTreeMap<[u8; 16], Route>,
    aliases: BTreeMap<[u8; 16], String>,
    next_id: u64,
    rev: u64,
    want_at: Option<Instant>,
}

impl ShareBook {
    pub fn memory() -> Self {
        Self::blank(None)
    }

    pub fn open(dir: &Path) -> io::Result<Self> {
        let mut book = Self::blank(Some(dir.to_path_buf()));
        let path = dir.join("shares");
        if let Ok(text) = fs::read_to_string(&path) {
            book.parse(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        }
        book.load_incoming()?;
        Ok(book)
    }

    fn blank(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            grants: Vec::new(),
            told: BTreeMap::new(),
            incoming: BTreeMap::new(),
            lanes: BTreeMap::new(),
            routes: BTreeMap::new(),
            aliases: BTreeMap::new(),
            next_id: 1,
            rev: 0,
            want_at: None,
        }
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    pub fn set_routes(&mut self, routes: &[Route]) {
        self.routes.clear();
        for route in routes {
            self.routes.insert(route.contact, route.clone());
        }
    }

    pub fn set_alias(&mut self, contact: [u8; 16], alias: &str) {
        if alias.is_empty() {
            return;
        }
        self.aliases.insert(contact, alias.to_string());
        if let Some(incoming) = self.incoming.get_mut(&contact) {
            incoming.alias = alias.to_string();
            let _ = self.write_alias(contact, alias);
        }
    }

    /// Contacts who are granted this exact path, not only a parent folder.
    pub fn granted_to(&self, path: &str) -> Vec<[u8; 16]> {
        self.grants
            .iter()
            .filter(|grant| grant.path == path)
            .map(|grant| grant.contact)
            .collect()
    }

    /// Contacts who can see this path, including through a shared parent folder.
    pub fn audience(&self, path: &str) -> Vec<[u8; 16]> {
        let mut ids = BTreeSet::new();
        for grant in &self.grants {
            if grant.path == path || under(&grant.path, path) {
                ids.insert(grant.contact);
            }
        }
        ids.into_iter().collect()
    }

    pub fn alias_of(&self, contact: &[u8; 16]) -> String {
        self.aliases
            .get(contact)
            .cloned()
            .or_else(|| {
                self.incoming
                    .get(contact)
                    .map(|incoming| incoming.alias.clone())
            })
            .unwrap_or_else(|| hex(contact))
    }

    pub fn shared_folders(&self) -> Vec<SharedFolder> {
        let mut folders = Vec::new();
        for (contact, incoming) in &self.incoming {
            if incoming.drive.nodes().is_empty() {
                continue;
            }
            let mut files = Vec::new();
            for (path, node) in incoming.drive.nodes() {
                let (folder, size, waiting) = match node.kind {
                    Kind::Folder => (true, 0, false),
                    Kind::File { size, body, .. } => (false, size, body == Body::Wanted),
                };
                files.push(SharedFile {
                    path: path.clone(),
                    folder,
                    size,
                    waiting,
                });
            }
            folders.push(SharedFolder {
                contact: *contact,
                alias: self.alias_of(contact),
                files,
            });
        }
        folders.sort_by(|a, b| a.alias.cmp(&b.alias));
        folders
    }

    pub fn read_shared(&self, contact: [u8; 16], path: &str) -> Option<Vec<u8>> {
        let incoming = self.incoming.get(&contact)?;
        let node = incoming.drive.get(path)?;
        let Kind::File {
            body: Body::Present,
            ..
        } = node.kind
        else {
            return None;
        };
        incoming.store.read_file(path).ok()
    }

    pub fn shared_waiting(&self, contact: [u8; 16], path: &str) -> bool {
        self.incoming.get(&contact).is_some_and(|incoming| {
            matches!(
                incoming.drive.get(path).map(|node| &node.kind),
                Some(Kind::File {
                    body: Body::Wanted,
                    ..
                })
            )
        })
    }

    /// Share `path` with `contact`. The path has to be in the user's map.
    pub fn grant(
        &mut self,
        drive: &Drive,
        contact: [u8; 16],
        path: &str,
    ) -> Result<(), store::StoreError> {
        let path = store::check_path(path)?;
        if drive.get(&path).is_none() {
            return Err(store::StoreError::Missing);
        }
        if self.audience(&path).contains(&contact) {
            return Ok(());
        }
        self.grants
            .retain(|grant| !(grant.contact == contact && under(&path, &grant.path)));
        self.grants.push(Grant { contact, path });
        self.grants.sort_by(|a, b| {
            a.contact
                .cmp(&b.contact)
                .then_with(|| a.path.cmp(&b.path))
        });
        self.rev = self.rev.wrapping_add(1);
        self.sync(drive);
        Ok(())
    }

    pub fn revoke(&mut self, drive: &Drive, contact: [u8; 16], path: &str) {
        let before = self.grants.len();
        self.grants
            .retain(|grant| !(grant.contact == contact && grant.path == path));
        if self.grants.len() != before {
            self.rev = self.rev.wrapping_add(1);
            self.sync(drive);
        }
    }

    /// Follow a move in the user's map, then queue whatever the grants now describe.
    pub fn observe(&mut self, drive: &Drive, effects: &[Effect]) {
        for effect in effects {
            if let Effect::Move { from, to } = effect {
                self.retarget(from, to);
            }
        }
        self.sync(drive);
    }

    pub fn protect(&self, user: &mut Store) {
        let mut hashes = Vec::new();
        for incoming in self.incoming.values() {
            hashes.extend(incoming.store.blob_hashes());
        }
        user.retain(hashes);
    }

    /// Packets to send now. One inflight notice is repeated until its decision.
    pub fn outgoing(&mut self, drive: &Drive) -> Vec<Outgoing> {
        self.sync(drive);
        let mut out = Vec::new();
        let contacts: Vec<[u8; 16]> = self.lanes.keys().copied().collect();
        for contact in contacts {
            let Some(route) = self.routes.get(&contact).cloned() else {
                continue;
            };
            let Some(lane) = self.lanes.get_mut(&contact) else {
                continue;
            };
            if lane.inflight.is_none() {
                lane.inflight = lane.pending.pop_front();
                lane.sent_at = None;
            }
            let Some(notice) = lane.inflight.clone() else {
                continue;
            };
            let due = match lane.sent_at {
                None => true,
                Some(at) => at.elapsed() >= Duration::from_secs(1),
            };
            if !due {
                continue;
            }
            lane.sent_at = Some(Instant::now());
            out.push(Outgoing {
                device: route.device,
                app: route.app,
                packet: wire::encode_share(&notice),
            });
        }
        self.queue_wants(&mut out);
        out
    }

    /// A packet from a contact's drive-server.
    pub fn incoming(
        &mut self,
        user: &mut Store,
        drive: &Drive,
        contact: [u8; 16],
        device: [u8; 16],
        app: [u8; 16],
        packet: &[u8],
    ) -> Vec<Vec<u8>> {
        if packet.len() < 2 || packet[0] != 2 {
            return Vec::new();
        }
        let out = match packet[1] {
            12 => self.on_share(user, contact, device, packet),
            3 => self.on_decision(contact, packet),
            7 => self.on_want(user, drive, contact, packet),
            8 => self.on_give(user, contact, device, packet),
            _ => Vec::new(),
        };
        if app != [0u8; 16] {
            self.note_reply(contact, device, app);
        }
        out
    }

    fn on_share(
        &mut self,
        user: &mut Store,
        contact: [u8; 16],
        device: [u8; 16],
        packet: &[u8],
    ) -> Vec<Vec<u8>> {
        let Some(notice) = wire::decode_share(packet) else {
            return Vec::new();
        };
        let client_id = notice.id();
        let notice = stamp_device(notice, device);
        self.ensure_incoming(user, contact);
        let Some(incoming) = self.incoming.get_mut(&contact) else {
            return Vec::new();
        };
        incoming.store.retain(user.blob_hashes());
        let decision = match incoming.drive.submit(&mut incoming.store, notice) {
            Ok(decision) => decision,
            Err(err) => {
                log::error!("[drive-server] share from {}: {err}", hex(&contact));
                return Vec::new();
            }
        };
        let mut out = vec![wire::decision_packet(client_id, &decision)];
        if matches!(decision, Decision::Applied { .. }) {
            self.rev = self.rev.wrapping_add(1);
            let wants: Vec<(String, [u8; 32])> = incoming
                .drive
                .pulls()
                .iter()
                .filter(|pull| pull.device == device)
                .map(|pull| (pull.path.clone(), pull.hash))
                .collect();
            for (path, hash) in wants {
                out.push(wire::want_packet(&path, &hash));
            }
            self.save_waiting(contact);
        }
        out
    }

    fn on_decision(&mut self, contact: [u8; 16], packet: &[u8]) -> Vec<Vec<u8>> {
        let Some((id, decision)) = wire::read_decision(packet) else {
            return Vec::new();
        };
        let Some(lane) = self.lanes.get_mut(&contact) else {
            return Vec::new();
        };
        let Some(notice) = lane.inflight.clone() else {
            return Vec::new();
        };
        if notice.id() != id {
            return Vec::new();
        }
        lane.inflight = None;
        lane.sent_at = None;
        match decision {
            Decision::Applied { gen, .. } => {
                log::info!(
                    "[drive-server] {} accepted {}",
                    hex(&contact),
                    notice_path(&notice)
                );
                remember(&mut self.told, contact, &notice, gen);
            }
            Decision::Rejected(Reject::Taken) => {
                if let Some((path, item)) = added_item(&notice) {
                    remember_item(&mut self.told, contact, &path, item, 1);
                }
            }
            Decision::Rejected(Reject::Missing) => {
                if let Some(path) = removed_path(&notice) {
                    forget(&mut self.told, contact, &path);
                }
            }
            Decision::Rejected(reason) => {
                log::info!(
                    "[drive-server] {} rejected {}: {reason:?}",
                    hex(&contact),
                    notice_path(&notice)
                );
            }
        }
        self.save();
        Vec::new()
    }

    fn on_want(
        &mut self,
        user: &Store,
        drive: &Drive,
        contact: [u8; 16],
        packet: &[u8],
    ) -> Vec<Vec<u8>> {
        let Some((path, hash)) = wire::read_want(packet) else {
            return Vec::new();
        };
        let desired = desired_map(drive, &self.grants, contact);
        let Some(Item::File {
            hash: shared,
            size,
        }) = desired.get(&path)
        else {
            return Vec::new();
        };
        if *shared != hash {
            return Vec::new();
        }
        let Some(bytes) = user.read_blob(shared) else {
            return Vec::new();
        };
        if bytes.len() as u64 != *size {
            return Vec::new();
        }
        wire::give_packets(&path, &bytes)
    }

    fn on_give(
        &mut self,
        user: &mut Store,
        contact: [u8; 16],
        device: [u8; 16],
        packet: &[u8],
    ) -> Vec<Vec<u8>> {
        let Some((path, offset, bytes)) = wire::read_give(packet) else {
            return Vec::new();
        };
        let Some(incoming) = self.incoming.get_mut(&contact) else {
            return Vec::new();
        };
        let Some(pull) = incoming
            .drive
            .pulls()
            .iter()
            .find(|pull| pull.path == path && pull.device == device)
            .cloned()
        else {
            return Vec::new();
        };
        let ready = {
            let partial = incoming
                .give
                .entry(path.clone())
                .or_insert_with(|| PartialGive::new(pull.hash, pull.size));
            if partial.hash != pull.hash || partial.size != pull.size {
                *partial = PartialGive::new(pull.hash, pull.size);
            }
            partial.push(offset, bytes)
        };
        let Some(buf) = ready else {
            return Vec::new();
        };
        incoming.store.retain(user.blob_hashes());
        match incoming.drive.supply(&mut incoming.store, device, &path, &buf) {
            Ok(()) => {
                incoming.give.remove(&path);
                self.rev = self.rev.wrapping_add(1);
                log::info!("[drive-server] stored shared {path} from {}", hex(&contact));
            }
            Err(_) => {
                incoming.give.remove(&path);
            }
        }
        self.save_waiting(contact);
        Vec::new()
    }

    fn queue_wants(&mut self, out: &mut Vec<Outgoing>) {
        if self
            .want_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        let contacts: Vec<[u8; 16]> = self.incoming.keys().copied().collect();
        let mut any = false;
        for contact in contacts {
            let Some(incoming) = self.incoming.get(&contact) else {
                continue;
            };
            if incoming.reply_app == [0u8; 16] {
                continue;
            }
            let device = incoming.reply_device;
            let app = incoming.reply_app;
            for pull in incoming.drive.pulls() {
                if pull.device != device {
                    continue;
                }
                out.push(Outgoing {
                    device,
                    app,
                    packet: wire::want_packet(&pull.path, &pull.hash),
                });
                any = true;
            }
        }
        if any {
            self.want_at = Some(Instant::now());
        }
    }

    fn ensure_incoming(&mut self, user: &Store, contact: [u8; 16]) {
        if self.incoming.contains_key(&contact) {
            return;
        }
        let Some(root) = self.dir.clone() else {
            return;
        };
        let dir = root.join("incoming").join(hex(&contact));
        let Ok(store) = Store::open_with_blobs(&dir, user.blob_dir()) else {
            return;
        };
        let drive = Drive::from_store(&store);
        let alias = self.alias_of(&contact);
        let _ = self.write_alias(contact, &alias);
        self.incoming.insert(
            contact,
            Incoming {
                alias,
                drive,
                store,
                reply_device: [0u8; 16],
                reply_app: [0u8; 16],
                give: HashMap::new(),
            },
        );
    }

    fn note_reply(&mut self, contact: [u8; 16], device: [u8; 16], app: [u8; 16]) {
        let Some(incoming) = self.incoming.get_mut(&contact) else {
            return;
        };
        if incoming.reply_device == device && incoming.reply_app == app {
            return;
        }
        incoming.reply_device = device;
        incoming.reply_app = app;
        let Some(root) = &self.dir else {
            return;
        };
        let path = root.join("incoming").join(hex(&contact)).join("peer");
        let line = format!("{}\t{}\n", hex(&device), hex(&app));
        let _ = fs::write(path, line);
    }

    fn save_waiting(&self, contact: [u8; 16]) {
        let Some(root) = &self.dir else {
            return;
        };
        let Some(incoming) = self.incoming.get(&contact) else {
            return;
        };
        let mut body = String::new();
        for pull in incoming.drive.pulls() {
            body.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                pull.path,
                pull.size,
                hex(&pull.hash),
                hex(&pull.device)
            ));
        }
        let path = root.join("incoming").join(hex(&contact)).join("waiting");
        let _ = fs::write(path, body);
    }

    fn sync(&mut self, drive: &Drive) {
        let mut dirty = false;
        let before = self.grants.len();
        self.grants.retain(|grant| drive.get(&grant.path).is_some());
        if self.grants.len() != before {
            dirty = true;
        }
        let mut contacts = BTreeSet::new();
        for grant in &self.grants {
            contacts.insert(grant.contact);
        }
        for contact in self.told.keys() {
            contacts.insert(*contact);
        }
        for contact in contacts {
            let busy = self
                .lanes
                .get(&contact)
                .is_some_and(|lane| lane.inflight.is_some() || !lane.pending.is_empty());
            if busy {
                continue;
            }
            let desired = desired_map(drive, &self.grants, contact);
            let told = self.told.entry(contact).or_default();
            let notices = plan_notices(&told.items, &desired, &told.gens, [0u8; 16], self.next_id);
            if notices.is_empty() {
                continue;
            }
            self.next_id = self.next_id.saturating_add(notices.len() as u64);
            self.lanes.entry(contact).or_default().pending = notices.into();
            dirty = true;
        }
        if dirty {
            self.save();
        }
    }

    fn retarget(&mut self, from: &str, to: &str) {
        for grant in &mut self.grants {
            if grant.path == from {
                grant.path = to.to_string();
            } else if let Some(rest) = grant.path.strip_prefix(&format!("{from}/")) {
                grant.path = format!("{to}/{rest}");
            }
        }
    }

    fn load_incoming(&mut self) -> io::Result<()> {
        let Some(root) = self.dir.clone() else {
            return Ok(());
        };
        let incoming = root.join("incoming");
        let Ok(read) = fs::read_dir(&incoming) else {
            return Ok(());
        };
        for entry in read.flatten() {
            let name = entry.file_name();
            let Some(text) = name.to_str() else {
                continue;
            };
            let Some(contact) = parse_hex(text) else {
                continue;
            };
            let blobs = root.join("blobs");
            let mut store = Store::open_with_blobs(&entry.path(), &blobs)?;
            let mut drive = Drive::from_store(&store);
            let (reply_device, reply_app) = read_peer(&entry.path().join("peer"));
            if let Ok(text) = fs::read_to_string(entry.path().join("waiting")) {
                for line in text.lines() {
                    let mut parts = line.split('\t');
                    let Some(path) = parts.next() else { continue };
                    if drive.get(path).is_some() {
                        continue;
                    }
                    let Some(size) = parts.next().and_then(|text| text.parse().ok()) else {
                        continue;
                    };
                    let Some(hash) = parts.next().and_then(parse_hex) else {
                        continue;
                    };
                    let Some(device) = parts.next().and_then(parse_hex) else {
                        continue;
                    };
                    let _ = drive.submit(
                        &mut store,
                        Notice::FileAdded {
                            id: self.next_id,
                            path: path.to_string(),
                            size,
                            hash,
                            device,
                        },
                    );
                    self.next_id = self.next_id.saturating_add(1);
                }
            }
            let alias = fs::read_to_string(entry.path().join("name"))
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| hex(&contact));
            self.aliases.entry(contact).or_insert_with(|| alias.clone());
            self.incoming.insert(
                contact,
                Incoming {
                    alias,
                    drive,
                    store,
                    reply_device,
                    reply_app,
                    give: HashMap::new(),
                },
            );
        }
        Ok(())
    }

    fn write_alias(&self, contact: [u8; 16], alias: &str) -> io::Result<()> {
        let Some(root) = &self.dir else {
            return Ok(());
        };
        let dir = root.join("incoming").join(hex(&contact));
        fs::create_dir_all(&dir)?;
        let mut file = File::create(dir.join("name"))?;
        file.write_all(alias.as_bytes())?;
        Ok(())
    }

    fn save(&self) {
        let Some(root) = &self.dir else {
            return;
        };
        let mut body = String::from(RECORD);
        body.push('\n');
        body.push_str(&format!("id\t{}\n", self.next_id));
        for grant in &self.grants {
            body.push_str(&format!("g\t{}\t{}\n", hex(&grant.contact), grant.path));
        }
        for (contact, told) in &self.told {
            for (path, item) in &told.items {
                let gen = told.gens.get(path).copied().unwrap_or(1);
                match item {
                    Item::Folder => {
                        body.push_str(&format!("t\t{}\t{gen}\td\t{path}\n", hex(contact)));
                    }
                    Item::File { size, hash } => {
                        body.push_str(&format!(
                            "t\t{}\t{gen}\tf\t{path}\t{}\t{size}\n",
                            hex(contact),
                            hex(hash)
                        ));
                    }
                }
            }
        }
        let path = root.join("shares");
        let tmp = root.join("shares.tmp");
        if let Ok(mut file) = File::create(&tmp) {
            if file.write_all(body.as_bytes()).is_ok() && file.sync_all().is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
    }

    fn parse(&mut self, text: &str) -> Result<(), String> {
        let mut lines = text.lines();
        if lines.next() != Some(RECORD) {
            return Err("shares record is not SHARE1".into());
        }
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split('\t');
            match parts.next() {
                Some("id") => {
                    self.next_id = parts
                        .next()
                        .and_then(|text| text.parse().ok())
                        .ok_or("bad share id")?;
                }
                Some("g") => {
                    let contact = parse_hex(parts.next().ok_or("bad grant")?).ok_or("bad grant")?;
                    let path = parts.next().ok_or("bad grant")?.to_string();
                    self.grants.push(Grant { contact, path });
                }
                Some("t") => {
                    let contact = parse_hex(parts.next().ok_or("bad told")?).ok_or("bad told")?;
                    let gen: u64 = parts
                        .next()
                        .and_then(|text| text.parse().ok())
                        .ok_or("bad told")?;
                    let kind = parts.next().ok_or("bad told")?;
                    let path = parts.next().ok_or("bad told")?.to_string();
                    let item = match kind {
                        "d" => Item::Folder,
                        "f" => {
                            let hash = parse_hex(parts.next().ok_or("bad told")?).ok_or("bad told")?;
                            let size = parts
                                .next()
                                .and_then(|text| text.parse().ok())
                                .ok_or("bad told")?;
                            Item::File { size, hash }
                        }
                        _ => return Err("bad told".into()),
                    };
                    let told = self.told.entry(contact).or_default();
                    told.gens.insert(path.clone(), gen);
                    told.items.insert(path, item);
                }
                _ => return Err("bad shares line".into()),
            }
        }
        Ok(())
    }
}

impl PartialGive {
    fn new(hash: [u8; 32], size: u64) -> Self {
        Self {
            hash,
            size,
            buf: vec![0; size as usize],
            spans: Vec::new(),
        }
    }

    fn push(&mut self, offset: u64, bytes: &[u8]) -> Option<Vec<u8>> {
        if self.size == 0 {
            return Some(Vec::new());
        }
        let end = offset.saturating_add(bytes.len() as u64);
        if end > self.size || self.buf.len() != self.size as usize {
            return None;
        }
        let start = offset as usize;
        self.buf[start..start + bytes.len()].copy_from_slice(bytes);
        self.spans.push((offset, end));
        self.spans.sort_by_key(|span| span.0);
        let mut merged = Vec::new();
        for span in self.spans.drain(..) {
            if let Some((_, last)) = merged.last_mut() {
                if span.0 <= *last {
                    *last = (*last).max(span.1);
                    continue;
                }
            }
            merged.push(span);
        }
        self.spans = merged;
        if self.spans.len() == 1 && self.spans[0] == (0, self.size) {
            Some(self.buf.clone())
        } else {
            None
        }
    }
}

fn desired_map(drive: &Drive, grants: &[Grant], contact: [u8; 16]) -> BTreeMap<String, Item> {
    let mut out = BTreeMap::new();
    for grant in grants.iter().filter(|grant| grant.contact == contact) {
        add_present(drive, &grant.path, &mut out);
    }
    out
}

fn add_present(drive: &Drive, path: &str, out: &mut BTreeMap<String, Item>) {
    let Some(node) = drive.get(path) else {
        return;
    };
    match &node.kind {
        Kind::Folder => {
            out.insert(path.to_string(), Item::Folder);
            for child in drive.nodes().keys() {
                if under(path, child) {
                    add_present(drive, child, out);
                }
            }
        }
        Kind::File {
            hash,
            size,
            body: Body::Present,
        } => {
            out.insert(
                path.to_string(),
                Item::File {
                    size: *size,
                    hash: *hash,
                },
            );
        }
        Kind::File {
            body: Body::Wanted, ..
        } => {}
    }
}

fn remember(told: &mut BTreeMap<[u8; 16], Told>, contact: [u8; 16], notice: &Notice, gen: u64) {
    match notice {
        Notice::FileAdded {
            path, size, hash, ..
        }
        | Notice::FileChanged {
            path, size, hash, ..
        } => {
            remember_item(
                told,
                contact,
                path,
                Item::File {
                    size: *size,
                    hash: *hash,
                },
                gen,
            );
        }
        Notice::FolderAdded { path, .. } => {
            remember_item(told, contact, path, Item::Folder, gen);
        }
        Notice::FileRemoved { path, .. } => forget(told, contact, path),
        Notice::FolderRemoved { path, .. } => forget_tree(told, contact, path),
        Notice::Moved { from, to, .. } => move_told(told, contact, from, to, gen),
        Notice::Restored { .. } => {}
    }
}

fn remember_item(
    told: &mut BTreeMap<[u8; 16], Told>,
    contact: [u8; 16],
    path: &str,
    item: Item,
    gen: u64,
) {
    let told = told.entry(contact).or_default();
    told.items.insert(path.to_string(), item);
    told.gens.insert(path.to_string(), gen);
}

fn forget(told: &mut BTreeMap<[u8; 16], Told>, contact: [u8; 16], path: &str) {
    if let Some(told) = told.get_mut(&contact) {
        told.items.remove(path);
        told.gens.remove(path);
    }
}

fn forget_tree(told: &mut BTreeMap<[u8; 16], Told>, contact: [u8; 16], path: &str) {
    let Some(told) = told.get_mut(&contact) else {
        return;
    };
    let prefix = format!("{path}/");
    told.items
        .retain(|key, _| key != path && !key.starts_with(&prefix));
    told.gens
        .retain(|key, _| key != path && !key.starts_with(&prefix));
}

fn move_told(
    told: &mut BTreeMap<[u8; 16], Told>,
    contact: [u8; 16],
    from: &str,
    to: &str,
    gen: u64,
) {
    let Some(told) = told.get_mut(&contact) else {
        return;
    };
    if let Some(item) = told.items.remove(from) {
        told.items.insert(to.to_string(), item);
    }
    told.gens.remove(from);
    told.gens.insert(to.to_string(), gen);
    let prefix = format!("{from}/");
    let kids: Vec<String> = told
        .items
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    for kid in kids {
        let rest = &kid[from.len()..];
        if let Some(item) = told.items.remove(&kid) {
            told.items.insert(format!("{to}{rest}"), item);
        }
        if let Some(child_gen) = told.gens.remove(&kid) {
            told.gens.insert(format!("{to}{rest}"), child_gen);
        }
    }
}

fn added_item(notice: &Notice) -> Option<(String, Item)> {
    match notice {
        Notice::FileAdded {
            path, size, hash, ..
        } => Some((
            path.clone(),
            Item::File {
                size: *size,
                hash: *hash,
            },
        )),
        Notice::FolderAdded { path, .. } => Some((path.clone(), Item::Folder)),
        _ => None,
    }
}

fn removed_path(notice: &Notice) -> Option<String> {
    match notice {
        Notice::FileRemoved { path, .. } | Notice::FolderRemoved { path, .. } => Some(path.clone()),
        _ => None,
    }
}

fn notice_path(notice: &Notice) -> String {
    match notice {
        Notice::FileAdded { path, .. }
        | Notice::FileChanged { path, .. }
        | Notice::FileRemoved { path, .. }
        | Notice::FolderAdded { path, .. }
        | Notice::FolderRemoved { path, .. }
        | Notice::Restored { path, .. } => path.clone(),
        Notice::Moved { from, to, .. } => format!("{from} -> {to}"),
    }
}

fn stamp_device(notice: Notice, device: [u8; 16]) -> Notice {
    match notice {
        Notice::FileAdded {
            id,
            path,
            size,
            hash,
            ..
        } => Notice::FileAdded {
            id,
            path,
            size,
            hash,
            device,
        },
        Notice::FileChanged {
            id,
            path,
            size,
            hash,
            base,
            ..
        } => Notice::FileChanged {
            id,
            path,
            size,
            hash,
            device,
            base,
        },
        Notice::FolderAdded { id, path, .. } => Notice::FolderAdded { id, path, device },
        other => other,
    }
}

fn read_peer(path: &Path) -> ([u8; 16], [u8; 16]) {
    let Ok(text) = fs::read_to_string(path) else {
        return ([0u8; 16], [0u8; 16]);
    };
    let mut parts = text.split_whitespace();
    let device = parts.next().and_then(parse_hex).unwrap_or([0u8; 16]);
    let app = parts.next().and_then(parse_hex).unwrap_or([0u8; 16]);
    (device, app)
}

fn under(parent: &str, path: &str) -> bool {
    path.starts_with(&format!("{parent}/"))
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn parse_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    let bytes = text.as_bytes();
    for (index, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[index * 2])?;
        let lo = hex_nibble(bytes[index * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Notice;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pnet-drive-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn stored_file(dir: &Path, name: &str, bytes: &[u8]) -> (Store, Drive) {
        let mut store = Store::open(dir).unwrap();
        store.put_file(name, bytes, &[1u8; 16]).unwrap();
        let drive = Drive::from_store(&store);
        (store, drive)
    }

    #[test]
    fn a_stored_file_is_offered_and_kept_out_of_the_other_users_tree() {
        let owner_dir = temp_dir("share-owner");
        let (mut owner_store, owner_drive) = stored_file(&owner_dir, "notes.txt", b"hello");
        let ada = [2u8; 16];
        let ada_device = [3u8; 16];
        let mut owner = ShareBook::open(&owner_dir).unwrap();
        owner.set_alias(ada, "Ada");
        owner.set_routes(&[Route {
            contact: ada,
            device: ada_device,
            app: [4u8; 16],
        }]);
        owner.grant(&owner_drive, ada, "notes.txt").unwrap();
        let sent = owner.outgoing(&owner_drive);
        assert_eq!(sent.len(), 1);
        let notice = wire::decode_share(&sent[0].packet).unwrap();
        assert!(matches!(notice, Notice::FileAdded { ref path, .. } if path == "notes.txt"));

        let guest_dir = temp_dir("share-guest");
        let mut guest_store = Store::open(&guest_dir).unwrap();
        let guest_drive = Drive::new();
        let mut guest = ShareBook::open(&guest_dir).unwrap();
        let me = [8u8; 16];
        guest.set_alias(me, "William");
        let replies = guest.incoming(
            &mut guest_store,
            &guest_drive,
            me,
            ada_device,
            [4u8; 16],
            &sent[0].packet,
        );
        assert!(replies.iter().any(|packet| packet[1] == 3));
        assert!(replies.iter().any(|packet| packet[1] == 7));
        assert!(guest_store.entries().is_empty());
        let shared = guest.shared_folders();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].alias, "William");
        assert!(shared[0].files[0].waiting);

        let gives = owner.incoming(
            &mut owner_store,
            &owner_drive,
            ada,
            ada_device,
            [5u8; 16],
            replies.iter().find(|packet| packet[1] == 7).unwrap(),
        );
        assert!(!gives.is_empty());
        for give in &gives {
            guest.incoming(&mut guest_store, &guest_drive, me, ada_device, [4u8; 16], give);
        }
        assert!(guest_store.entries().is_empty());
        assert_eq!(
            guest.read_shared(me, "notes.txt").unwrap(),
            b"hello"
        );

        let decision = replies.iter().find(|packet| packet[1] == 3).unwrap();
        owner.incoming(&mut owner_store, &owner_drive, ada, ada_device, [5u8; 16], decision);
        owner.revoke(&owner_drive, ada, "notes.txt");
        let removal = owner.outgoing(&owner_drive);
        assert_eq!(removal.len(), 1);
        let gone = wire::decode_share(&removal[0].packet).unwrap();
        assert!(matches!(gone, Notice::FileRemoved { ref path, .. } if path == "notes.txt"));
        guest.incoming(
            &mut guest_store,
            &guest_drive,
            me,
            ada_device,
            [4u8; 16],
            &removal[0].packet,
        );
        assert!(guest.shared_folders().is_empty());

        let _ = fs::remove_dir_all(&owner_dir);
        let _ = fs::remove_dir_all(&guest_dir);
    }

    #[test]
    fn a_file_still_loading_is_not_sent_and_an_unshared_want_is_empty() {
        let dir = temp_dir("share-wait");
        let mut store = Store::open(&dir).unwrap();
        let mut drive = Drive::new();
        let hash = [9u8; 32];
        drive
            .submit(
                &mut store,
                Notice::FileAdded {
                    id: 1,
                    path: "big.bin".into(),
                    size: 4,
                    hash,
                    device: [1u8; 16],
                },
            )
            .unwrap();
        let ada = [2u8; 16];
        let mut book = ShareBook::open(&dir).unwrap();
        book.set_routes(&[Route {
            contact: ada,
            device: [3u8; 16],
            app: [4u8; 16],
        }]);
        book.grant(&drive, ada, "big.bin").unwrap();
        assert!(book.outgoing(&drive).is_empty());

        let want = wire::want_packet("notes.txt", &hash);
        assert!(book
            .incoming(&mut store, &drive, ada, [3u8; 16], [4u8; 16], &want)
            .is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_grant_is_still_there_after_reopen() {
        let dir = temp_dir("share-reopen");
        let (_store, drive) = stored_file(&dir, "a.txt", b"x");
        let ada = [2u8; 16];
        {
            let mut book = ShareBook::open(&dir).unwrap();
            book.grant(&drive, ada, "a.txt").unwrap();
        }
        let book = ShareBook::open(&dir).unwrap();
        assert_eq!(book.granted_to("a.txt"), vec![ada]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_the_users_copy_keeps_a_shared_blob() {
        let dir = temp_dir("share-blob");
        let (mut owner_store, owner_drive) = stored_file(&dir, "notes.txt", b"hello");
        let ada = [2u8; 16];
        let device = [3u8; 16];
        let mut owner = ShareBook::open(&dir).unwrap();
        owner.set_routes(&[Route {
            contact: ada,
            device,
            app: [4u8; 16],
        }]);
        owner.grant(&owner_drive, ada, "notes.txt").unwrap();
        let sent = owner.outgoing(&owner_drive);
        let guest_dir = temp_dir("share-blob-guest");
        let mut guest_store = Store::open(&guest_dir).unwrap();
        let guest_drive = Drive::new();
        let mut guest = ShareBook::open(&guest_dir).unwrap();
        let me = [8u8; 16];
        let replies = guest.incoming(
            &mut guest_store,
            &guest_drive,
            me,
            device,
            [4u8; 16],
            &sent[0].packet,
        );
        let gives = owner.incoming(
            &mut owner_store,
            &owner_drive,
            ada,
            device,
            [5u8; 16],
            replies.iter().find(|packet| packet[1] == 7).unwrap(),
        );
        for give in &gives {
            guest.incoming(&mut guest_store, &guest_drive, me, device, [4u8; 16], give);
        }
        guest.protect(&mut guest_store);
        owner_store.retain(guest_store.blob_hashes());
        // The guest copy is in another directory, so copy its hash into the
        // owner's incoming tree the way one server holds both.
        let hash = {
            let bytes = guest.read_shared(me, "notes.txt").unwrap();
            owner_store.keep_blob(&bytes).unwrap()
        };
        let mut local = ShareBook::open(&dir).unwrap();
        let packet = wire::encode_share(&Notice::FileAdded {
            id: 7,
            path: "notes.txt".into(),
            size: 5,
            hash,
            device,
        });
        local.incoming(&mut owner_store, &owner_drive, me, device, [4u8; 16], &packet);
        // The bytes are already in the owner's blob store, so the shared map
        // stores the path without asking.
        assert_eq!(local.read_shared(me, "notes.txt").unwrap(), b"hello");
        owner_store.remove_file("notes.txt").unwrap();
        assert_eq!(local.read_shared(me, "notes.txt").unwrap(), b"hello");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&guest_dir);
    }
}
