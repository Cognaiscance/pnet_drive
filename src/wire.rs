//! Version 2 of the drive protocol.
//!
//! A client sends one notice and retries it until the server answers with a
//! decision. The node accepting a datagram is not that answer. A listing tells
//! the server what a disk currently has. It does not change the map. File bytes
//! move only in answer to an ask or a want. If the asked file is gone, the
//! client says so. The server then drops that unfinished file, or keeps the
//! previous stored bytes when the ask was for a change.
//!
//! The first time a client starts, and it has no saved snapshot, it adopts the
//! server's tree. After that it saves the accepted snapshot and the next
//! difference, including a delete made while the program was stopped, is one
//! notice.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::actions::{Body, Decision, Drive, Effect, Item, Kind, Notice, Pull, Reject, SupplyFail};
use crate::node;
use crate::store::{self, Store};

const VER: u8 = 2;
const CHUNK: usize = 2048;
const MAX_FILE: u64 = 32 * 1024 * 1024;
const LIST_BUDGET: usize = 3000;
const PACKET_LIMIT: usize = 3500;

const T_LIST: u8 = 1;
const T_NOTICE: u8 = 2;
const T_DECISION: u8 = 3;
const T_ASK: u8 = 4;
const T_SUPPLY: u8 = 5;
const T_EFFECT: u8 = 6;
const T_WANT: u8 = 7;
const T_GIVE: u8 = 8;
const T_GEN: u8 = 9;
const T_DONE: u8 = 10;
const T_MISS: u8 = 11;
/// A notice for one contact's shared map. The user's own map ignores it.
const T_SHARE: u8 = 12;

const N_FILE_ADDED: u8 = 1;
const N_FILE_CHANGED: u8 = 2;
const N_FILE_REMOVED: u8 = 3;
const N_FOLDER_ADDED: u8 = 4;
const N_FOLDER_REMOVED: u8 = 5;
const N_MOVED: u8 = 6;
const N_RESTORED: u8 = 7;

const E_FOLDER: u8 = 1;
const E_FILE: u8 = 2;
const E_DELETE: u8 = 3;
const E_MOVE: u8 = 4;

const SNAPSHOT_MAGIC: &[u8] = b"DRVA1";

/// The server's map and the packets it answers with.
pub struct Server {
    drive: Drive,
    lists: HashMap<[u8; 16], Listing>,
    incoming: HashMap<([u8; 16], String), Assembly>,
}

struct Listing {
    gen: u64,
    total: u16,
    parts: BTreeMap<u16, Vec<(String, Item)>>,
    done: bool,
}

impl Server {
    /// Build the map from the store so a restart does not look like an empty drive.
    pub fn open(store: &Store) -> Self {
        Self {
            drive: Drive::from_store(store),
            lists: HashMap::new(),
            incoming: HashMap::new(),
        }
    }

    pub fn drive(&self) -> &Drive {
        &self.drive
    }

    pub fn drive_mut(&mut self) -> &mut Drive {
        &mut self.drive
    }

    /// Reply packets for `device`. `device` is the authenticated sender.
    /// A notice's own device field is replaced with it, so a client cannot
    /// claim that some other machine holds the bytes.
    pub fn handle(&mut self, store: &mut Store, device: [u8; 16], packet: &[u8]) -> Vec<Vec<u8>> {
        if packet.len() < 2 || packet[0] != VER {
            return Vec::new();
        }
        match packet[1] {
            T_LIST => self.on_list(device, packet),
            T_NOTICE => self.on_notice(store, device, packet),
            T_SUPPLY => self.on_supply(store, device, packet),
            T_WANT => self.on_want(store, packet),
            T_MISS => self.on_miss(store, device, packet),
            _ => Vec::new(),
        }
    }

    fn on_list(&mut self, device: [u8; 16], packet: &[u8]) -> Vec<Vec<u8>> {
        let Some((gen, have)) = self.take_list(device, packet) else {
            return Vec::new();
        };
        let effects = self.drive.instructions(&have);
        for effect in &effects {
            if let Effect::Delete(path) = effect {
                log::info!("[drive-server] tell client to delete {path}");
            }
        }
        let touched = touched(&effects);
        let mut out = effect_packets(&self.drive, &effects);
        for path in have.keys() {
            if touched.contains(path) {
                continue;
            }
            if let Some(node) = self.drive.get(path) {
                out.push(encode_gen(path, node.gen));
            }
        }
        out.extend(self.asks_for(device));
        out.push(encode_done(gen));
        out
    }

    fn take_list(
        &mut self,
        device: [u8; 16],
        packet: &[u8],
    ) -> Option<(u64, BTreeMap<String, Item>)> {
        let ListPacket {
            gen,
            index,
            total,
            entries,
        } = decode_list(packet)?;
        if total == 0 || index >= total {
            return None;
        }
        let listing = self.lists.entry(device).or_insert_with(|| Listing {
            gen,
            total,
            parts: BTreeMap::new(),
            done: false,
        });
        if listing.gen != gen {
            *listing = Listing {
                gen,
                total,
                parts: BTreeMap::new(),
                done: false,
            };
        }
        if listing.done {
            return None;
        }
        if listing.total != total {
            listing.parts.clear();
            listing.total = total;
        }
        listing.parts.insert(index, entries);
        if listing.parts.len() != total as usize {
            return None;
        }
        let mut have = BTreeMap::new();
        for part in 0..total {
            let entries = listing.parts.get(&part)?;
            for (path, item) in entries {
                have.insert(path.clone(), item.clone());
            }
        }
        listing.done = true;
        listing.parts.clear();
        Some((gen, have))
    }

    fn on_notice(&mut self, store: &mut Store, device: [u8; 16], packet: &[u8]) -> Vec<Vec<u8>> {
        let Some(notice) = decode_notice(packet) else {
            return Vec::new();
        };
        let client_id = notice.id();
        let notice = stamp(notice, device, scope_id(&device, client_id));
        let label = notice_label(&notice);
        match self.drive.submit(store, notice) {
            Ok(decision) => {
                match &decision {
                    Decision::Applied { .. } => log::info!("[drive-server] accepted {label}"),
                    Decision::Rejected(reason) => {
                        log::info!("[drive-server] rejected {label}: {}", reason_text(*reason))
                    }
                }
                let mut out = vec![encode_decision(client_id, &decision)];
                if matches!(decision, Decision::Applied { .. }) {
                    out.extend(self.asks_for(device));
                }
                out
            }
            Err(err) => {
                log::error!("[drive-server] {label}: {err}");
                Vec::new()
            }
        }
    }

    fn asks_for(&self, device: [u8; 16]) -> Vec<Vec<u8>> {
        self.drive
            .pulls()
            .iter()
            .filter(|pull| pull.device == device)
            .map(|pull| {
                log::info!("[drive-server] ask for {}", pull.path);
                encode_ask(pull)
            })
            .collect()
    }

    fn on_supply(&mut self, store: &mut Store, device: [u8; 16], packet: &[u8]) -> Vec<Vec<u8>> {
        let Some((path, offset, bytes)) = decode_chunk(packet) else {
            return Vec::new();
        };
        let Some(pull) = self
            .drive
            .pulls()
            .iter()
            .find(|pull| pull.path == path && pull.device == device)
            .cloned()
        else {
            return Vec::new();
        };
        if pull.size > MAX_FILE {
            return Vec::new();
        }
        let ready = {
            let asm = self
                .incoming
                .entry((device, path.clone()))
                .or_insert_with(|| Assembly::new(pull.hash, pull.size));
            if asm.hash != pull.hash || asm.size != pull.size {
                *asm = Assembly::new(pull.hash, pull.size);
            }
            asm.push(offset, bytes)
        };
        let Some(buf) = ready else {
            return Vec::new();
        };
        match self.drive.supply(store, device, &path, &buf) {
            Ok(()) => {
                self.incoming.remove(&(device, path.clone()));
                log::info!("[drive-server] stored {path}");
                Vec::new()
            }
            Err(SupplyFail::Hash) => {
                self.incoming.remove(&(device, path.clone()));
                log::info!("[drive-server] rejected bytes for {path}");
                vec![encode_ask(&pull)]
            }
            Err(err) => {
                self.incoming.remove(&(device, path.clone()));
                if let SupplyFail::Store(text) = err {
                    log::error!("[drive-server] store {path}: {text}");
                }
                Vec::new()
            }
        }
    }

    fn on_want(&mut self, store: &Store, packet: &[u8]) -> Vec<Vec<u8>> {
        let Some((path, hash)) = decode_want(packet) else {
            return Vec::new();
        };
        let Some(node) = self.drive.get(&path) else {
            return Vec::new();
        };
        let Kind::File {
            hash: have,
            size,
            body: Body::Present,
        } = node.kind
        else {
            return Vec::new();
        };
        if have != hash || size > MAX_FILE {
            return Vec::new();
        }
        let Some(bytes) = store.read_blob(&have) else {
            return Vec::new();
        };
        if bytes.len() as u64 != size {
            return Vec::new();
        }
        chunk_packets(T_GIVE, &path, &bytes)
    }

    fn on_miss(&mut self, store: &mut Store, device: [u8; 16], packet: &[u8]) -> Vec<Vec<u8>> {
        let Some((path, size, hash)) = decode_miss(packet) else {
            return Vec::new();
        };
        let matched = self.drive.pulls().iter().any(|pull| {
            pull.path == path && pull.device == device && pull.size == size && pull.hash == hash
        });
        if let Err(err) = self.drive.unavailable(store, device, &path, size, hash) {
            log::error!("[drive-server] miss {path}: {err}");
            return Vec::new();
        }
        if matched {
            log::info!("[drive-server] {path} is no longer available");
        }
        Vec::new()
    }
}

/// Where the client's saved snapshot lives, next to its token.
pub fn aligned_path() -> PathBuf {
    let token = node::token_path("drive-client");
    match token.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("aligned"),
        _ => PathBuf::from("drive-client-aligned"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Diff the saved snapshot and send those notices before any listing.
    Announce,
    /// Send a listing and wait until the server finishes its answer.
    List,
    /// Watch the folder, then list when nothing local is waiting.
    Watch,
}

#[derive(Clone)]
struct Want {
    path: String,
    hash: [u8; 32],
    size: u64,
    queued: bool,
}

/// The folder watcher. It plans notices, waits for each decision, and writes
/// bytes only when the server asked it to or it asked the server.
pub struct Client {
    root: PathBuf,
    save_path: PathBuf,
    before: BTreeMap<String, Item>,
    gens: BTreeMap<String, u64>,
    next_id: u64,
    phase: Phase,
    announced: bool,
    pending: Vec<Notice>,
    notice_held: bool,
    inflight_notice: bool,
    queue: VecDeque<Vec<u8>>,
    wants: Vec<Want>,
    gives: HashMap<String, Assembly>,
    sent_list: BTreeMap<String, Item>,
    list_gen: u64,
    awaiting: bool,
    await_ticks: u32,
    plan_hold: bool,
}

impl Client {
    pub fn open(root: PathBuf, save_path: PathBuf) -> io::Result<Self> {
        let (before, gens, next_id, phase) = match load_snapshot(&save_path)? {
            Some(saved) => (
                saved.items,
                saved.gens,
                saved.next_id.max(1),
                Phase::Announce,
            ),
            None => (BTreeMap::new(), BTreeMap::new(), 1, Phase::List),
        };
        Ok(Self {
            root,
            save_path,
            before,
            gens,
            next_id,
            phase,
            announced: false,
            pending: Vec::new(),
            notice_held: false,
            inflight_notice: false,
            queue: VecDeque::new(),
            wants: Vec::new(),
            gives: HashMap::new(),
            sent_list: BTreeMap::new(),
            list_gen: 0,
            awaiting: false,
            await_ticks: 0,
            plan_hold: false,
        })
    }

    pub fn is_busy(&self) -> bool {
        !self.pending.is_empty()
            || !self.queue.is_empty()
            || self.awaiting
            || self.wants.iter().any(|want| !want.queued)
    }

    /// Fill the outbound queue from the folder and from anything still owed.
    pub fn prepare(&mut self) -> io::Result<()> {
        self.notice_held = false;
        if !self.pending.is_empty() || !self.queue.is_empty() {
            return Ok(());
        }
        if self.awaiting {
            self.await_ticks += 1;
            if self.await_ticks < 5 {
                self.enqueue_wants();
                return Ok(());
            }
            self.awaiting = false;
            self.await_ticks = 0;
        }
        let disk = self.raw_disk()?;
        if self.phase == Phase::Announce && !self.announced {
            self.announced = true;
            self.queue_notices(&disk);
            if self.pending.is_empty() {
                self.phase = Phase::List;
            }
        } else if self.phase == Phase::Watch && !self.plan_hold {
            self.queue_notices(&disk);
        }
        if !self.pending.is_empty() {
            return Ok(());
        }
        self.enqueue_wants();
        if !self.queue.is_empty() || self.phase == Phase::Announce {
            return Ok(());
        }
        self.enqueue_list(&disk);
        Ok(())
    }

    /// The next packet to send. A notice stays queued until its decision.
    pub fn take_next(&mut self) -> Option<Vec<u8>> {
        if let Some(packet) = self.queue.pop_front() {
            self.inflight_notice = false;
            return Some(packet);
        }
        if self.notice_held {
            return None;
        }
        let notice = self.pending.first()?;
        self.inflight_notice = true;
        Some(encode_notice(notice))
    }

    pub fn sent(&mut self) {
        if self.inflight_notice {
            self.inflight_notice = false;
            if !self.pending.is_empty() {
                self.notice_held = true;
            }
        }
    }

    /// Put a data packet back after the node refused it. A notice stays pending.
    pub fn unsent(&mut self, packet: Vec<u8>) {
        if self.inflight_notice {
            self.inflight_notice = false;
            return;
        }
        self.queue.push_front(packet);
    }

    pub fn receive(&mut self, packet: &[u8]) -> io::Result<()> {
        if packet.len() < 2 || packet[0] != VER {
            return Ok(());
        }
        match packet[1] {
            T_DECISION => self.on_decision(packet),
            T_EFFECT => self.on_effect(packet)?,
            T_ASK => self.on_ask(packet)?,
            T_GIVE => self.on_give(packet)?,
            T_GEN => self.on_gen(packet),
            T_DONE => self.on_done(packet),
            _ => {}
        }
        Ok(())
    }

    fn queue_notices(&mut self, disk: &BTreeMap<String, Item>) {
        let mut after = disk.clone();
        for want in &self.wants {
            after.insert(
                want.path.clone(),
                Item::File {
                    size: want.size,
                    hash: want.hash,
                },
            );
        }
        let notices =
            crate::actions::plan_notices(&self.before, &after, &self.gens, [0u8; 16], self.next_id);
        if notices.is_empty() {
            return;
        }
        for notice in &notices {
            log::info!("[drive-client] {}", notice_label(notice));
        }
        self.pending = notices;
    }

    fn enqueue_wants(&mut self) {
        for index in 0..self.wants.len() {
            if self.wants[index].queued {
                continue;
            }
            let packet = encode_want(&self.wants[index].path, &self.wants[index].hash);
            self.queue.push_back(packet);
            self.wants[index].queued = true;
        }
    }

    fn enqueue_list(&mut self, disk: &BTreeMap<String, Item>) {
        self.list_gen = self.list_gen.wrapping_add(1).max(1);
        self.sent_list = disk.clone();
        self.queue.extend(list_packets(self.list_gen, disk));
        self.awaiting = true;
        self.await_ticks = 0;
    }

    fn on_decision(&mut self, packet: &[u8]) {
        let Some((id, decision)) = decode_decision(packet) else {
            return;
        };
        let Some(pos) = self.pending.iter().position(|notice| notice.id() == id) else {
            return;
        };
        let notice = self.pending.remove(pos);
        self.notice_held = false;
        match decision {
            Decision::Applied { gen, .. } => {
                log::info!("[drive-client] server accepted {}", notice_label(&notice));
                self.next_id = self.next_id.max(id.saturating_add(1));
                self.accept_notice(notice, gen);
                if self.phase == Phase::Announce && self.pending.is_empty() {
                    self.phase = Phase::List;
                }
                self.persist();
            }
            Decision::Rejected(reason) => {
                log::info!(
                    "[drive-client] server rejected {}: {}",
                    notice_label(&notice),
                    reason_text(reason)
                );
                if reason == Reject::Taken {
                    self.next_id = self.next_id.max(id.saturating_add(1));
                }
                if reason == Reject::Missing {
                    if let Some(path) = removed_path(&notice) {
                        self.forget(path);
                        log::info!("[drive-client] {path} is already gone");
                        self.persist();
                        if self.phase == Phase::Announce && self.pending.is_empty() {
                            self.phase = Phase::List;
                        }
                        return;
                    }
                }
                self.realign();
            }
        }
    }

    fn accept_notice(&mut self, notice: Notice, gen: u64) {
        match notice {
            Notice::FolderAdded { path, .. } => {
                self.before.insert(path.clone(), Item::Folder);
                self.gens.insert(path, gen);
            }
            Notice::FileAdded {
                path, size, hash, ..
            }
            | Notice::FileChanged {
                path, size, hash, ..
            } => {
                self.before.insert(path.clone(), Item::File { size, hash });
                self.gens.insert(path, gen);
            }
            Notice::FileRemoved { path, .. } | Notice::FolderRemoved { path, .. } => {
                self.forget(&path);
            }
            Notice::Moved { from, to, .. } => {
                self.relocate_state(&from, &to);
                self.gens.insert(to, gen);
            }
            Notice::Restored { .. } => {}
        }
    }

    fn realign(&mut self) {
        self.pending.clear();
        self.notice_held = false;
        self.inflight_notice = false;
        self.queue.clear();
        self.awaiting = false;
        self.await_ticks = 0;
        self.phase = Phase::List;
        self.plan_hold = true;
    }

    fn on_effect(&mut self, packet: &[u8]) -> io::Result<()> {
        let Some((effect, gen)) = decode_effect(packet) else {
            return Ok(());
        };
        match effect {
            Effect::Folder(path) => self.make_folder(&path, gen),
            Effect::File { path, hash, size } => self.want_file(path, hash, size, gen)?,
            Effect::Delete(path) => self.remove_path(&path)?,
            Effect::Move { from, to } => self.move_path(&from, &to, gen)?,
        }
        Ok(())
    }

    fn make_folder(&mut self, path: &str, gen: u64) {
        if let Err(err) = fs::create_dir_all(self.root.join(path)) {
            log::error!("[drive-client] folder {path}: {err}");
            self.plan_hold = true;
            return;
        }
        self.before.insert(path.to_string(), Item::Folder);
        self.gens.insert(path.to_string(), gen);
    }

    fn want_file(&mut self, path: String, hash: [u8; 32], size: u64, gen: u64) -> io::Result<()> {
        self.gens.insert(path.clone(), gen);
        self.before.insert(path.clone(), Item::File { size, hash });
        if self.local_matches(&path, hash, size)? {
            self.wants.retain(|want| want.path != path);
            return Ok(());
        }
        if !self
            .wants
            .iter()
            .any(|want| want.path == path && want.hash == hash)
        {
            self.wants.push(Want {
                path,
                hash,
                size,
                queued: false,
            });
        }
        Ok(())
    }

    fn remove_path(&mut self, path: &str) -> io::Result<()> {
        if let Err(err) = remove_disk(&self.root, path) {
            log::error!("[drive-client] remove {path}: {err}");
            self.plan_hold = true;
            return Ok(());
        }
        self.forget(path);
        log::info!("[drive-client] removed {path}");
        Ok(())
    }

    fn move_path(&mut self, from: &str, to: &str, gen: u64) -> io::Result<()> {
        if !self.before.contains_key(from) && self.before.contains_key(to) {
            self.gens.insert(to.to_string(), gen);
            return Ok(());
        }
        if let Err(err) = rename_disk(&self.root, from, to) {
            log::error!("[drive-client] move {from} to {to}: {err}");
            self.plan_hold = true;
            return Ok(());
        }
        self.relocate_state(from, to);
        self.gens.insert(to.to_string(), gen);
        log::info!("[drive-client] moved {from} to {to}");
        Ok(())
    }

    fn on_ask(&mut self, packet: &[u8]) -> io::Result<()> {
        let Some((path, size, hash)) = decode_ask(packet) else {
            return Ok(());
        };
        match fs::read(self.root.join(&path)) {
            Ok(bytes) if bytes.len() as u64 == size && digest(&bytes) == hash => {
                for chunk in chunk_packets(T_SUPPLY, &path, &bytes).into_iter().rev() {
                    self.queue.push_front(chunk);
                }
            }
            Ok(_) => {}
            Err(err) => {
                log::info!("[drive-client] {path} is not available: {err}");
                self.queue.push_back(encode_miss(&path, size, hash));
            }
        }
        Ok(())
    }

    fn on_give(&mut self, packet: &[u8]) -> io::Result<()> {
        let Some((path, offset, bytes)) = decode_chunk(packet) else {
            return Ok(());
        };
        let Some(want) = self.wants.iter().find(|want| want.path == path).cloned() else {
            return Ok(());
        };
        if want.size > MAX_FILE {
            return Ok(());
        }
        let ready = {
            let asm = self
                .gives
                .entry(path.clone())
                .or_insert_with(|| Assembly::new(want.hash, want.size));
            if asm.hash != want.hash || asm.size != want.size {
                *asm = Assembly::new(want.hash, want.size);
            }
            asm.push(offset, bytes)
        };
        let Some(buf) = ready else {
            return Ok(());
        };
        if digest(&buf) != want.hash || buf.len() as u64 != want.size {
            self.gives.remove(&path);
            if let Some(want) = self.wants.iter_mut().find(|want| want.path == path) {
                want.queued = false;
            }
            return Ok(());
        }
        if let Err(err) = write_file(&self.root, &path, &buf) {
            log::error!("[drive-client] write {path}: {err}");
            self.plan_hold = true;
            return Ok(());
        }
        self.wants.retain(|want| want.path != path);
        self.gives.remove(&path);
        self.before.insert(
            path.clone(),
            Item::File {
                size: want.size,
                hash: want.hash,
            },
        );
        log::info!("[drive-client] wrote {path}");
        self.persist();
        Ok(())
    }

    fn on_gen(&mut self, packet: &[u8]) {
        let Some((path, gen)) = decode_gen(packet) else {
            return;
        };
        let Some(item) = self.sent_list.get(&path).cloned() else {
            return;
        };
        self.before.insert(path.clone(), item);
        self.gens.insert(path, gen);
    }

    fn on_done(&mut self, packet: &[u8]) {
        let Some(gen) = decode_done(packet) else {
            return;
        };
        if gen != self.list_gen {
            return;
        }
        self.awaiting = false;
        self.await_ticks = 0;
        self.plan_hold = false;
        for want in &mut self.wants {
            want.queued = false;
        }
        if self.phase != Phase::Announce {
            self.phase = Phase::Watch;
        }
        self.persist();
    }

    fn local_matches(&self, path: &str, hash: [u8; 32], size: u64) -> io::Result<bool> {
        match fs::read(self.root.join(path)) {
            Ok(bytes) => Ok(bytes.len() as u64 == size && digest(&bytes) == hash),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn forget(&mut self, root: &str) {
        self.before.retain(|path, _| !under(path, root));
        self.gens.retain(|path, _| !under(path, root));
        self.wants.retain(|want| !under(&want.path, root));
        self.gives.retain(|path, _| !under(path, root));
    }

    fn relocate_state(&mut self, from: &str, to: &str) {
        relocate_map(&mut self.before, from, to);
        relocate_map(&mut self.gens, from, to);
        for want in &mut self.wants {
            if let Some(dest) = relocate(&want.path, from, to) {
                want.path = dest;
            }
        }
        let keys: Vec<String> = self
            .gives
            .keys()
            .filter(|path| under(path, from))
            .cloned()
            .collect();
        for key in keys {
            let Some(value) = self.gives.remove(&key) else {
                continue;
            };
            let Some(dest) = relocate(&key, from, to) else {
                continue;
            };
            self.gives.insert(dest, value);
        }
    }

    fn raw_disk(&self) -> io::Result<BTreeMap<String, Item>> {
        let mut items = BTreeMap::new();
        for entry in crate::local::list(&self.root)? {
            if entry.folder {
                items.insert(entry.path, Item::Folder);
                continue;
            }
            if entry.size > MAX_FILE {
                if let Some(kept) = self.before.get(&entry.path) {
                    items.insert(entry.path, kept.clone());
                }
                continue;
            }
            let bytes = fs::read(self.root.join(&entry.path))?;
            items.insert(
                entry.path,
                Item::File {
                    size: bytes.len() as u64,
                    hash: digest(&bytes),
                },
            );
        }
        Ok(items)
    }

    fn persist(&self) {
        if let Err(err) = save_snapshot(&self.save_path, self.next_id, &self.before, &self.gens) {
            log::error!("[drive-client] snapshot: {err}");
        }
    }

    #[cfg(test)]
    fn contains(&self, path: &str) -> bool {
        self.before.contains_key(path)
    }
}

struct Saved {
    next_id: u64,
    items: BTreeMap<String, Item>,
    gens: BTreeMap<String, u64>,
}

fn load_snapshot(path: &Path) -> io::Result<Option<Saved>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match parse_snapshot(&bytes) {
        Some(saved) => Ok(Some(saved)),
        None => {
            log::error!(
                "[drive-client] ignoring unreadable snapshot {}",
                path.display()
            );
            Ok(None)
        }
    }
}

fn parse_snapshot(bytes: &[u8]) -> Option<Saved> {
    if bytes.len() < SNAPSHOT_MAGIC.len() + 8 + 4 || !bytes.starts_with(SNAPSHOT_MAGIC) {
        return None;
    }
    let mut cur = Cur::new(&bytes[SNAPSHOT_MAGIC.len()..]);
    let next_id = cur.u64()?;
    let count = cur.u32()? as usize;
    let mut items = BTreeMap::new();
    let mut gens = BTreeMap::new();
    for _ in 0..count {
        let kind = cur.u8()?;
        let gen = cur.u64()?;
        let path = cur.path()?;
        let item = match kind {
            0 => Item::Folder,
            1 => {
                let size = cur.u64()?;
                let hash = cur.hash()?;
                Item::File { size, hash }
            }
            _ => return None,
        };
        gens.insert(path.clone(), gen);
        items.insert(path, item);
    }
    if !cur.done() {
        return None;
    }
    Some(Saved {
        next_id,
        items,
        gens,
    })
}

fn save_snapshot(
    path: &Path,
    next_id: u64,
    items: &BTreeMap<String, Item>,
    gens: &BTreeMap<String, u64>,
) -> io::Result<()> {
    let mut body = Vec::from(SNAPSHOT_MAGIC);
    push_u64(&mut body, next_id);
    push_u32(&mut body, items.len() as u32);
    for (path, item) in items {
        let gen = gens.get(path).copied().unwrap_or(1);
        match item {
            Item::Folder => {
                body.push(0);
                push_u64(&mut body, gen);
                push_path(&mut body, path);
            }
            Item::File { size, hash } => {
                body.push(1);
                push_u64(&mut body, gen);
                push_path(&mut body, path);
                push_u64(&mut body, *size);
                body.extend_from_slice(hash);
            }
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = path.with_extension("tmp");
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

struct Assembly {
    hash: [u8; 32],
    size: u64,
    buf: Vec<u8>,
    spans: Vec<(u64, u64)>,
}

impl Assembly {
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
        if end > self.size {
            return None;
        }
        let start = offset as usize;
        self.buf[start..start + bytes.len()].copy_from_slice(bytes);
        cover(&mut self.spans, offset, end);
        if covered(&self.spans, self.size) {
            Some(self.buf.clone())
        } else {
            None
        }
    }
}

fn cover(spans: &mut Vec<(u64, u64)>, mut start: u64, mut end: u64) {
    if start >= end {
        return;
    }
    let mut merged = Vec::new();
    let mut placed = false;
    for (span_start, span_end) in spans.drain(..) {
        if span_end < start {
            merged.push((span_start, span_end));
        } else if end < span_start {
            if !placed {
                merged.push((start, end));
                placed = true;
            }
            merged.push((span_start, span_end));
        } else {
            start = start.min(span_start);
            end = end.max(span_end);
        }
    }
    if !placed {
        merged.push((start, end));
    }
    *spans = merged;
}

fn covered(spans: &[(u64, u64)], size: u64) -> bool {
    spans == [(0, size)]
}

struct Cur<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Cur<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, at: 0 }
    }

    fn done(&self) -> bool {
        self.at >= self.buf.len()
    }

    fn u8(&mut self) -> Option<u8> {
        let byte = *self.buf.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let slice = self.buf.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    fn u16(&mut self) -> Option<u16> {
        let bytes = self.bytes(2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes = self.bytes(4)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        let bytes = self.bytes(8)?;
        Some(u64::from_be_bytes(bytes.try_into().ok()?))
    }

    fn hash(&mut self) -> Option<[u8; 32]> {
        let bytes = self.bytes(32)?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(bytes);
        Some(hash)
    }

    fn path(&mut self) -> Option<String> {
        let len = self.u16()? as usize;
        let bytes = self.bytes(len)?;
        let text = std::str::from_utf8(bytes).ok()?;
        store::check_path(text).ok()
    }
}

fn packet(typ: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + body.len());
    out.push(VER);
    out.push(typ);
    out.extend_from_slice(body);
    out
}

fn body(packet: &[u8], typ: u8) -> Option<&[u8]> {
    if packet.len() < 2 || packet[0] != VER || packet[1] != typ {
        None
    } else {
        Some(&packet[2..])
    }
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn push_path(out: &mut Vec<u8>, path: &str) {
    let bytes = path.as_bytes();
    push_u16(out, bytes.len() as u16);
    out.extend_from_slice(bytes);
}

fn list_packets(gen: u64, items: &BTreeMap<String, Item>) -> Vec<Vec<u8>> {
    let mut groups: Vec<Vec<(&str, &Item)>> = vec![Vec::new()];
    let mut size = 12usize;
    for (path, item) in items {
        let piece = match item {
            Item::Folder => 1 + 2 + path.len(),
            Item::File { .. } => 1 + 2 + path.len() + 8 + 32,
        };
        if size + piece > LIST_BUDGET && !groups.last().unwrap().is_empty() {
            groups.push(Vec::new());
            size = 12;
        }
        groups.last_mut().unwrap().push((path.as_str(), item));
        size += piece;
    }
    let total = groups.len() as u16;
    groups
        .into_iter()
        .enumerate()
        .map(|(index, group)| {
            let mut body = Vec::new();
            push_u64(&mut body, gen);
            push_u16(&mut body, index as u16);
            push_u16(&mut body, total);
            for (path, item) in group {
                match item {
                    Item::Folder => {
                        body.push(0);
                        push_path(&mut body, path);
                    }
                    Item::File { size, hash } => {
                        body.push(1);
                        push_path(&mut body, path);
                        push_u64(&mut body, *size);
                        body.extend_from_slice(hash);
                    }
                }
            }
            packet(T_LIST, &body)
        })
        .collect()
}

struct ListPacket {
    gen: u64,
    index: u16,
    total: u16,
    entries: Vec<(String, Item)>,
}

fn decode_list(packet: &[u8]) -> Option<ListPacket> {
    let mut cur = Cur::new(body(packet, T_LIST)?);
    let gen = cur.u64()?;
    let index = cur.u16()?;
    let total = cur.u16()?;
    let mut entries = Vec::new();
    while !cur.done() {
        let kind = cur.u8()?;
        let path = cur.path()?;
        let item = match kind {
            0 => Item::Folder,
            1 => Item::File {
                size: cur.u64()?,
                hash: cur.hash()?,
            },
            _ => return None,
        };
        entries.push((path, item));
    }
    Some(ListPacket {
        gen,
        index,
        total,
        entries,
    })
}

pub(crate) fn encode_share(notice: &Notice) -> Vec<u8> {
    let mut packet = encode_notice(notice);
    packet[1] = T_SHARE;
    packet
}

pub(crate) fn decode_share(packet: &[u8]) -> Option<Notice> {
    if packet.len() < 2 || packet[0] != VER || packet[1] != T_SHARE {
        return None;
    }
    let mut as_notice = packet.to_vec();
    as_notice[1] = T_NOTICE;
    decode_notice(&as_notice)
}

pub(crate) fn decision_packet(id: u64, decision: &Decision) -> Vec<u8> {
    encode_decision(id, decision)
}

pub(crate) fn read_decision(packet: &[u8]) -> Option<(u64, Decision)> {
    decode_decision(packet)
}

pub(crate) fn want_packet(path: &str, hash: &[u8; 32]) -> Vec<u8> {
    encode_want(path, hash)
}

pub(crate) fn read_want(packet: &[u8]) -> Option<(String, [u8; 32])> {
    decode_want(packet)
}

pub(crate) fn give_packets(path: &str, bytes: &[u8]) -> Vec<Vec<u8>> {
    chunk_packets(T_GIVE, path, bytes)
}

pub(crate) fn read_give(packet: &[u8]) -> Option<(String, u64, &[u8])> {
    if packet.len() < 2 || packet[1] != T_GIVE {
        return None;
    }
    decode_chunk(packet)
}

fn encode_notice(notice: &Notice) -> Vec<u8> {
    let mut body = Vec::new();
    match notice {
        Notice::FileAdded {
            id,
            path,
            size,
            hash,
            ..
        } => {
            body.push(N_FILE_ADDED);
            push_u64(&mut body, *id);
            push_path(&mut body, path);
            push_u64(&mut body, *size);
            body.extend_from_slice(hash);
        }
        Notice::FileChanged {
            id,
            path,
            size,
            hash,
            base,
            ..
        } => {
            body.push(N_FILE_CHANGED);
            push_u64(&mut body, *id);
            push_path(&mut body, path);
            push_u64(&mut body, *size);
            body.extend_from_slice(hash);
            push_u64(&mut body, *base);
        }
        Notice::FileRemoved { id, path, base } => {
            body.push(N_FILE_REMOVED);
            push_u64(&mut body, *id);
            push_path(&mut body, path);
            push_u64(&mut body, *base);
        }
        Notice::FolderAdded { id, path, .. } => {
            body.push(N_FOLDER_ADDED);
            push_u64(&mut body, *id);
            push_path(&mut body, path);
        }
        Notice::FolderRemoved { id, path, base } => {
            body.push(N_FOLDER_REMOVED);
            push_u64(&mut body, *id);
            push_path(&mut body, path);
            push_u64(&mut body, *base);
        }
        Notice::Moved { id, from, to, base } => {
            body.push(N_MOVED);
            push_u64(&mut body, *id);
            push_path(&mut body, from);
            push_path(&mut body, to);
            push_u64(&mut body, *base);
        }
        Notice::Restored { id, path } => {
            body.push(N_RESTORED);
            push_u64(&mut body, *id);
            push_path(&mut body, path);
        }
    }
    packet(T_NOTICE, &body)
}

fn decode_notice(packet: &[u8]) -> Option<Notice> {
    let mut cur = Cur::new(body(packet, T_NOTICE)?);
    let kind = cur.u8()?;
    let id = cur.u64()?;
    let notice = match kind {
        N_FILE_ADDED => Notice::FileAdded {
            id,
            path: cur.path()?,
            size: cur.u64()?,
            hash: cur.hash()?,
            device: [0u8; 16],
        },
        N_FILE_CHANGED => Notice::FileChanged {
            id,
            path: cur.path()?,
            size: cur.u64()?,
            hash: cur.hash()?,
            device: [0u8; 16],
            base: cur.u64()?,
        },
        N_FILE_REMOVED => Notice::FileRemoved {
            id,
            path: cur.path()?,
            base: cur.u64()?,
        },
        N_FOLDER_ADDED => Notice::FolderAdded {
            id,
            path: cur.path()?,
            device: [0u8; 16],
        },
        N_FOLDER_REMOVED => Notice::FolderRemoved {
            id,
            path: cur.path()?,
            base: cur.u64()?,
        },
        N_MOVED => Notice::Moved {
            id,
            from: cur.path()?,
            to: cur.path()?,
            base: cur.u64()?,
        },
        N_RESTORED => Notice::Restored {
            id,
            path: cur.path()?,
        },
        _ => return None,
    };
    if !cur.done() {
        return None;
    }
    Some(notice)
}

fn encode_decision(id: u64, decision: &Decision) -> Vec<u8> {
    let mut body = Vec::new();
    push_u64(&mut body, id);
    match decision {
        Decision::Applied { rev, gen } => {
            body.push(0);
            push_u64(&mut body, *rev);
            push_u64(&mut body, *gen);
        }
        Decision::Rejected(reason) => {
            body.push(1);
            body.push(reject_code(*reason));
        }
    }
    packet(T_DECISION, &body)
}

fn decode_decision(packet: &[u8]) -> Option<(u64, Decision)> {
    let mut cur = Cur::new(body(packet, T_DECISION)?);
    let id = cur.u64()?;
    let decision = match cur.u8()? {
        0 => Decision::Applied {
            rev: cur.u64()?,
            gen: cur.u64()?,
        },
        1 => Decision::Rejected(decode_reject(cur.u8()?)?),
        _ => return None,
    };
    if !cur.done() {
        return None;
    }
    Some((id, decision))
}

fn encode_ask(pull: &Pull) -> Vec<u8> {
    let mut body = Vec::new();
    push_path(&mut body, &pull.path);
    push_u64(&mut body, pull.size);
    body.extend_from_slice(&pull.hash);
    packet(T_ASK, &body)
}

fn decode_ask(packet: &[u8]) -> Option<(String, u64, [u8; 32])> {
    decode_path_file(packet, T_ASK)
}

fn encode_miss(path: &str, size: u64, hash: [u8; 32]) -> Vec<u8> {
    let mut body = Vec::new();
    push_path(&mut body, path);
    push_u64(&mut body, size);
    body.extend_from_slice(&hash);
    packet(T_MISS, &body)
}

fn decode_miss(packet: &[u8]) -> Option<(String, u64, [u8; 32])> {
    decode_path_file(packet, T_MISS)
}

fn decode_path_file(packet: &[u8], typ: u8) -> Option<(String, u64, [u8; 32])> {
    let mut cur = Cur::new(body(packet, typ)?);
    let path = cur.path()?;
    let size = cur.u64()?;
    let hash = cur.hash()?;
    if !cur.done() {
        return None;
    }
    Some((path, size, hash))
}

fn encode_want(path: &str, hash: &[u8; 32]) -> Vec<u8> {
    let mut body = Vec::new();
    push_path(&mut body, path);
    body.extend_from_slice(hash);
    packet(T_WANT, &body)
}

fn decode_want(packet: &[u8]) -> Option<(String, [u8; 32])> {
    let mut cur = Cur::new(body(packet, T_WANT)?);
    let path = cur.path()?;
    let hash = cur.hash()?;
    if !cur.done() {
        return None;
    }
    Some((path, hash))
}

fn encode_gen(path: &str, gen: u64) -> Vec<u8> {
    let mut body = Vec::new();
    push_path(&mut body, path);
    push_u64(&mut body, gen);
    packet(T_GEN, &body)
}

fn decode_gen(packet: &[u8]) -> Option<(String, u64)> {
    let mut cur = Cur::new(body(packet, T_GEN)?);
    let path = cur.path()?;
    let gen = cur.u64()?;
    if !cur.done() {
        return None;
    }
    Some((path, gen))
}

fn encode_done(gen: u64) -> Vec<u8> {
    let mut body = Vec::new();
    push_u64(&mut body, gen);
    packet(T_DONE, &body)
}

fn decode_done(packet: &[u8]) -> Option<u64> {
    let mut cur = Cur::new(body(packet, T_DONE)?);
    let gen = cur.u64()?;
    if !cur.done() {
        return None;
    }
    Some(gen)
}

fn encode_effect(effect: &Effect, gen: u64) -> Vec<u8> {
    let mut body = Vec::new();
    match effect {
        Effect::Folder(path) => {
            body.push(E_FOLDER);
            push_u64(&mut body, gen);
            push_path(&mut body, path);
        }
        Effect::File { path, hash, size } => {
            body.push(E_FILE);
            push_u64(&mut body, gen);
            push_path(&mut body, path);
            push_u64(&mut body, *size);
            body.extend_from_slice(hash);
        }
        Effect::Delete(path) => {
            body.push(E_DELETE);
            push_u64(&mut body, gen);
            push_path(&mut body, path);
        }
        Effect::Move { from, to } => {
            body.push(E_MOVE);
            push_u64(&mut body, gen);
            push_path(&mut body, from);
            push_path(&mut body, to);
        }
    }
    packet(T_EFFECT, &body)
}

fn decode_effect(packet: &[u8]) -> Option<(Effect, u64)> {
    let mut cur = Cur::new(body(packet, T_EFFECT)?);
    let kind = cur.u8()?;
    let gen = cur.u64()?;
    let effect = match kind {
        E_FOLDER => Effect::Folder(cur.path()?),
        E_FILE => Effect::File {
            path: cur.path()?,
            size: cur.u64()?,
            hash: cur.hash()?,
        },
        E_DELETE => Effect::Delete(cur.path()?),
        E_MOVE => Effect::Move {
            from: cur.path()?,
            to: cur.path()?,
        },
        _ => return None,
    };
    if !cur.done() {
        return None;
    }
    Some((effect, gen))
}

fn effect_packets(drive: &Drive, effects: &[Effect]) -> Vec<Vec<u8>> {
    effects
        .iter()
        .map(|effect| encode_effect(effect, effect_gen(drive, effect)))
        .collect()
}

fn effect_gen(drive: &Drive, effect: &Effect) -> u64 {
    match effect {
        Effect::Delete(_) => 0,
        Effect::Folder(path) => drive.get(path).map(|node| node.gen).unwrap_or(1),
        Effect::File { path, .. } => drive.get(path).map(|node| node.gen).unwrap_or(1),
        Effect::Move { to, .. } => drive.get(to).map(|node| node.gen).unwrap_or(1),
    }
}

fn touched(effects: &[Effect]) -> HashSet<String> {
    let mut paths = HashSet::new();
    for effect in effects {
        match effect {
            Effect::Folder(path) | Effect::Delete(path) => {
                paths.insert(path.clone());
            }
            Effect::File { path, .. } => {
                paths.insert(path.clone());
            }
            Effect::Move { from, to } => {
                paths.insert(from.clone());
                paths.insert(to.clone());
            }
        }
    }
    paths
}

fn chunk_packets(typ: u8, path: &str, bytes: &[u8]) -> Vec<Vec<u8>> {
    let budget = chunk_budget(path);
    if bytes.is_empty() {
        return vec![encode_chunk(typ, path, 0, &[])];
    }
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + budget).min(bytes.len());
        out.push(encode_chunk(typ, path, offset as u64, &bytes[offset..end]));
        offset = end;
    }
    out
}

fn chunk_budget(path: &str) -> usize {
    let overhead = 2 + 2 + path.len() + 8;
    PACKET_LIMIT.saturating_sub(overhead).clamp(1, CHUNK)
}

fn encode_chunk(typ: u8, path: &str, offset: u64, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    push_path(&mut body, path);
    push_u64(&mut body, offset);
    body.extend_from_slice(bytes);
    packet(typ, &body)
}

fn decode_chunk(packet: &[u8]) -> Option<(String, u64, &[u8])> {
    if packet.len() < 2 || packet[0] != VER || (packet[1] != T_SUPPLY && packet[1] != T_GIVE) {
        return None;
    }
    let mut cur = Cur::new(&packet[2..]);
    let path = cur.path()?;
    let offset = cur.u64()?;
    let bytes = &cur.buf[cur.at..];
    Some((path, offset, bytes))
}

fn stamp(notice: Notice, device: [u8; 16], id: u64) -> Notice {
    match notice {
        Notice::FileAdded {
            path, size, hash, ..
        } => Notice::FileAdded {
            id,
            path,
            size,
            hash,
            device,
        },
        Notice::FileChanged {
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
        Notice::FileRemoved { path, base, .. } => Notice::FileRemoved { id, path, base },
        Notice::FolderAdded { path, .. } => Notice::FolderAdded { id, path, device },
        Notice::FolderRemoved { path, base, .. } => Notice::FolderRemoved { id, path, base },
        Notice::Moved { from, to, base, .. } => Notice::Moved { id, from, to, base },
        Notice::Restored { path, .. } => Notice::Restored { id, path },
    }
}

fn scope_id(device: &[u8; 16], id: u64) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(device);
    hasher.update(id.to_be_bytes());
    let dig = hasher.finalize();
    u64::from_be_bytes(dig[..8].try_into().unwrap())
}

fn reject_code(reason: Reject) -> u8 {
    match reason {
        Reject::BadPath => 1,
        Reject::Stale => 2,
        Reject::Missing => 3,
        Reject::MissingParent => 4,
        Reject::Taken => 5,
        Reject::IsAFolder => 6,
        Reject::NotAFolder => 7,
        Reject::Hash => 8,
        Reject::TooBig => 9,
        Reject::IntoSelf => 10,
    }
}

fn decode_reject(code: u8) -> Option<Reject> {
    Some(match code {
        1 => Reject::BadPath,
        2 => Reject::Stale,
        3 => Reject::Missing,
        4 => Reject::MissingParent,
        5 => Reject::Taken,
        6 => Reject::IsAFolder,
        7 => Reject::NotAFolder,
        8 => Reject::Hash,
        9 => Reject::TooBig,
        10 => Reject::IntoSelf,
        _ => return None,
    })
}

fn removed_path(notice: &Notice) -> Option<&str> {
    match notice {
        Notice::FileRemoved { path, .. } | Notice::FolderRemoved { path, .. } => Some(path),
        _ => None,
    }
}

fn reason_text(reason: Reject) -> &'static str {
    match reason {
        Reject::BadPath => "bad path",
        Reject::Stale => "stale generation",
        Reject::Missing => "missing",
        Reject::MissingParent => "missing parent",
        Reject::Taken => "taken",
        Reject::IsAFolder => "is a folder",
        Reject::NotAFolder => "not a folder",
        Reject::Hash => "hash",
        Reject::TooBig => "too big",
        Reject::IntoSelf => "into itself",
    }
}

fn notice_label(notice: &Notice) -> String {
    match notice {
        Notice::FileAdded { path, .. } => format!("file added {path}"),
        Notice::FileChanged { path, .. } => format!("file changed {path}"),
        Notice::FileRemoved { path, .. } => format!("file removed {path}"),
        Notice::FolderAdded { path, .. } => format!("folder added {path}"),
        Notice::FolderRemoved { path, .. } => format!("folder removed {path}"),
        Notice::Moved { from, to, .. } => format!("moved {from} to {to}"),
        Notice::Restored { path, .. } => format!("restored {path}"),
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    let hashed = Sha256::digest(bytes);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&hashed);
    hash
}

fn under(path: &str, root: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

fn relocate(path: &str, from: &str, to: &str) -> Option<String> {
    if path == from {
        return Some(to.to_string());
    }
    let prefix = format!("{from}/");
    path.strip_prefix(&prefix)
        .map(|rest| format!("{to}/{rest}"))
}

fn relocate_map<T>(map: &mut BTreeMap<String, T>, from: &str, to: &str) {
    let keys: Vec<String> = map
        .keys()
        .filter(|path| under(path, from))
        .cloned()
        .collect();
    for key in keys {
        let Some(value) = map.remove(&key) else {
            continue;
        };
        let Some(dest) = relocate(&key, from, to) else {
            continue;
        };
        map.insert(dest, value);
    }
}

fn remove_disk(root: &Path, path: &str) -> io::Result<()> {
    let full = root.join(path);
    let meta = match fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(full)
    } else {
        fs::remove_file(full)
    }
}

fn rename_disk(root: &Path, from: &str, to: &str) -> io::Result<()> {
    let src = root.join(from);
    let dest = root.join(to);
    if !src.exists() {
        if dest.exists() {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "move source is missing",
        ));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if dest.exists() {
        remove_disk(root, to)?;
    }
    fs::rename(src, dest)
}

fn write_file(root: &Path, path: &str, bytes: &[u8]) -> io::Result<()> {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(full, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pnet-drive-wire-{}-{}-{n}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn applied(replies: &[Vec<u8>], id: u64) -> bool {
        replies.iter().any(|packet| {
            matches!(
                decode_decision(packet),
                Some((got, Decision::Applied { .. })) if got == id
            )
        })
    }

    fn is_delete(packet: &[u8], path: &str) -> bool {
        matches!(decode_effect(packet), Some((Effect::Delete(got), _)) if got == path)
    }

    fn folder_added(id: u64, path: &str) -> Vec<u8> {
        encode_notice(&Notice::FolderAdded {
            id,
            path: path.to_string(),
            device: [9u8; 16],
        })
    }

    #[test]
    fn a_deleted_folder_stays_deleted_when_another_client_lists_it() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let mut server = Server::open(&store);
        let client = [1u8; 16];
        let other = [2u8; 16];
        let added = server.handle(&mut store, client, &folder_added(1, "notes"));
        assert!(applied(&added, 1));
        assert!(store.get("notes").unwrap().is_some());

        let removed = server.handle(
            &mut store,
            client,
            &encode_notice(&Notice::FolderRemoved {
                id: 2,
                path: "notes".into(),
                base: 1,
            }),
        );
        assert!(applied(&removed, 2));
        assert!(server.drive().get("notes").is_none());
        assert!(store.get("notes").unwrap().is_none());

        let mut have = BTreeMap::new();
        have.insert("notes".into(), Item::Folder);
        let listed = list_packets(1, &have);
        let replies = server.handle(&mut store, other, &listed[0]);
        assert!(replies.iter().any(|packet| is_delete(packet, "notes")));
        assert!(server.drive().get("notes").is_none());
        assert!(store.entries().is_empty());

        let again = list_packets(2, &have);
        let replies = server.handle(&mut store, other, &again[0]);
        assert!(replies.iter().any(|packet| is_delete(packet, "notes")));
        assert!(server.drive().get("notes").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_listing_does_not_add_a_folder() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let mut server = Server::open(&store);
        let mut have = BTreeMap::new();
        have.insert("ghost".into(), Item::Folder);
        let listed = list_packets(1, &have);
        let replies = server.handle(&mut store, [1u8; 16], &listed[0]);
        assert!(replies.iter().any(|packet| is_delete(packet, "ghost")));
        assert!(replies.iter().all(|packet| {
            !matches!(decode_effect(packet), Some((Effect::Folder(path), _)) if path == "ghost")
        }));
        assert!(server.drive().get("ghost").is_none());
        assert!(store.entries().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_is_stored_only_when_the_server_asked_for_it() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let mut server = Server::open(&store);
        let origin = [1u8; 16];
        let other = [2u8; 16];
        assert!(applied(
            &server.handle(&mut store, origin, &folder_added(1, "notes")),
            1
        ));
        let bytes = vec![7u8; CHUNK + 20];
        let hash = digest(&bytes);
        let added = server.handle(
            &mut store,
            origin,
            &encode_notice(&Notice::FileAdded {
                id: 2,
                path: "notes/a.txt".into(),
                size: bytes.len() as u64,
                hash,
                device: [9u8; 16],
            }),
        );
        assert!(applied(&added, 2));
        assert!(added.iter().any(|packet| packet[1] == T_ASK));
        assert!(store.get("notes/a.txt").unwrap().is_none());

        for chunk in chunk_packets(T_SUPPLY, "notes/a.txt", &bytes) {
            server.handle(&mut store, other, &chunk);
        }
        assert!(store.get("notes/a.txt").unwrap().is_none());

        let mut chunks = chunk_packets(T_SUPPLY, "notes/a.txt", &bytes);
        let first = chunks.remove(0);
        server.handle(&mut store, origin, &chunks[0]);
        assert!(store.get("notes/a.txt").unwrap().is_none());
        server.handle(&mut store, origin, &first);
        assert_eq!(store.read_file("notes/a.txt").unwrap(), bytes);
        assert!(server.drive().pulls().is_empty());

        server.handle(&mut store, origin, &first);
        assert_eq!(store.read_file("notes/a.txt").unwrap(), bytes);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_seeds_the_map_from_the_store() {
        let dir = scratch();
        {
            let mut store = Store::open(&dir).unwrap();
            store.mkdir("notes", &[0u8; 16]).unwrap();
            store.put_file("notes/a.txt", b"hello", &[0u8; 16]).unwrap();
        }
        let mut store = Store::open(&dir).unwrap();
        let mut server = Server::open(&store);
        assert!(matches!(
            server.drive().get("notes").map(|node| &node.kind),
            Some(Kind::Folder)
        ));
        assert!(matches!(
            server.drive().get("notes/a.txt").map(|node| &node.kind),
            Some(Kind::File {
                body: Body::Present,
                ..
            })
        ));
        let replies = server.handle(&mut store, [3u8; 16], &list_packets(1, &BTreeMap::new())[0]);
        assert!(replies.iter().any(|packet| {
            matches!(decode_effect(packet), Some((Effect::Folder(path), _)) if path == "notes")
        }));
        assert!(replies.iter().any(|packet| {
            matches!(decode_effect(packet), Some((Effect::File { path, .. }, _)) if path == "notes/a.txt")
        }));
        assert!(server.drive().get("notes/a.txt").is_some());
        assert_eq!(store.read_file("notes/a.txt").unwrap(), b"hello");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_run_adopts_the_server_and_does_not_upload() {
        let root = scratch();
        let drive = root.join("drive");
        fs::create_dir_all(drive.join("notes")).unwrap();
        let mut store = Store::open(&root.join("store")).unwrap();
        let mut server = Server::open(&store);
        let mut client = Client::open(drive.clone(), root.join("aligned")).unwrap();
        client.prepare().unwrap();
        let list = client.take_next().unwrap();
        assert_eq!(list[1], T_LIST);
        client.sent();
        let replies = server.handle(&mut store, [1u8; 16], &list);
        for reply in &replies {
            client.receive(reply).unwrap();
        }
        assert!(!drive.join("notes").exists());
        assert!(server.drive().get("notes").is_none());
        assert!(store.entries().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_offline_delete_is_a_notice_and_a_listing_cannot_restore_it() {
        let root = scratch();
        let drive = root.join("drive");
        fs::create_dir_all(drive.join("notes")).unwrap();
        let save = root.join("aligned");
        let mut store = Store::open(&root.join("store")).unwrap();
        let mut server = Server::open(&store);
        let device = [1u8; 16];
        assert!(applied(
            &server.handle(&mut store, device, &folder_added(7, "notes")),
            7
        ));

        let mut client = Client::open(drive.clone(), save.clone()).unwrap();
        client.prepare().unwrap();
        let list = client.take_next().unwrap();
        client.sent();
        let replies = server.handle(&mut store, device, &list);
        assert!(replies.iter().any(|packet| packet[1] == T_DONE));
        for reply in &replies {
            client.receive(reply).unwrap();
        }
        assert!(client.contains("notes"));
        assert!(drive.join("notes").is_dir());
        drop(client);

        fs::remove_dir_all(drive.join("notes")).unwrap();
        let mut client = Client::open(drive.clone(), save).unwrap();
        client.prepare().unwrap();
        let notice = client.take_next().expect("offline delete is a notice");
        let parsed = decode_notice(&notice).unwrap();
        assert!(matches!(
            &parsed,
            Notice::FolderRemoved { path, base: 1, .. } if path == "notes"
        ));
        client.sent();
        let replies = server.handle(&mut store, device, &notice);
        assert!(applied(&replies, parsed.id()));
        for reply in &replies {
            client.receive(reply).unwrap();
        }
        assert!(server.drive().get("notes").is_none());
        assert!(store.get("notes").unwrap().is_none());
        assert!(!drive.join("notes").exists());

        let mut have = BTreeMap::new();
        have.insert("notes".into(), Item::Folder);
        let replies = server.handle(&mut store, [2u8; 16], &list_packets(1, &have)[0]);
        assert!(replies.iter().any(|packet| is_delete(packet, "notes")));
        assert!(server.drive().get("notes").is_none());
        let replies = server.handle(&mut store, [2u8; 16], &list_packets(2, &have)[0]);
        assert!(replies.iter().any(|packet| is_delete(packet, "notes")));
        assert!(server.drive().get("notes").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_ask_for_a_missing_file_is_a_miss_and_a_different_file_is_not() {
        let root = scratch();
        let drive = root.join("drive");
        fs::create_dir_all(&drive).unwrap();
        let mut client = Client::open(drive.clone(), root.join("aligned")).unwrap();
        let hash = digest(b"gone");
        client
            .receive(&encode_ask(&Pull {
                path: "a.txt".into(),
                hash,
                size: 4,
                device: [1u8; 16],
            }))
            .unwrap();
        let packet = client.take_next().unwrap();
        assert_eq!(packet[1], T_MISS);
        assert_eq!(decode_miss(&packet), Some(("a.txt".into(), 4, hash)));

        fs::write(drive.join("a.txt"), b"other").unwrap();
        client
            .receive(&encode_ask(&Pull {
                path: "a.txt".into(),
                hash,
                size: 4,
                device: [1u8; 16],
            }))
            .unwrap();
        assert!(client.take_next().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_miss_drops_an_unstored_file_and_keeps_a_file_a_change_did_not_replace() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let mut server = Server::open(&store);
        let origin = [1u8; 16];
        let bytes = b"one";
        let old = digest(bytes);
        let new = digest(b"two");
        assert!(applied(
            &server.handle(
                &mut store,
                origin,
                &encode_notice(&Notice::FileAdded {
                    id: 1,
                    path: "new.txt".into(),
                    size: 4,
                    hash: digest(b"gone"),
                    device: [9u8; 16],
                }),
            ),
            1
        ));
        let ask = server
            .drive()
            .pulls()
            .iter()
            .find(|pull| pull.path == "new.txt")
            .cloned()
            .unwrap();
        server.handle(
            &mut store,
            origin,
            &encode_miss(&ask.path, ask.size, ask.hash),
        );
        assert!(server.drive().get("new.txt").is_none());
        assert!(server.drive().pulls().is_empty());
        assert!(store.get("new.txt").unwrap().is_none());

        assert!(applied(
            &server.handle(
                &mut store,
                origin,
                &encode_notice(&Notice::FileAdded {
                    id: 2,
                    path: "a.txt".into(),
                    size: bytes.len() as u64,
                    hash: old,
                    device: [9u8; 16],
                }),
            ),
            2
        ));
        for chunk in chunk_packets(T_SUPPLY, "a.txt", bytes) {
            server.handle(&mut store, origin, &chunk);
        }
        assert!(applied(
            &server.handle(
                &mut store,
                origin,
                &encode_notice(&Notice::FileChanged {
                    id: 3,
                    path: "a.txt".into(),
                    size: 3,
                    hash: new,
                    device: [9u8; 16],
                    base: 1,
                }),
            ),
            3
        ));
        let ask = server
            .drive()
            .pulls()
            .iter()
            .find(|pull| pull.path == "a.txt")
            .cloned()
            .unwrap();
        server.handle(
            &mut store,
            origin,
            &encode_miss(&ask.path, ask.size, ask.hash),
        );
        assert!(server.drive().pulls().is_empty());
        assert_eq!(store.read_file("a.txt").unwrap(), bytes);
        assert!(matches!(
            server.drive().get("a.txt").map(|node| &node.kind),
            Some(Kind::File {
                body: Body::Present,
                hash,
                ..
            }) if *hash == old
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_removal_the_map_does_not_have_is_forgotten() {
        let root = scratch();
        let drive = root.join("drive");
        fs::create_dir_all(&drive).unwrap();
        let save = root.join("aligned");
        let mut items = BTreeMap::new();
        items.insert("notes".into(), Item::Folder);
        let mut gens = BTreeMap::new();
        gens.insert("notes".into(), 1u64);
        save_snapshot(&save, 2, &items, &gens).unwrap();
        let mut store = Store::open(&root.join("store")).unwrap();
        let mut server = Server::open(&store);
        let mut client = Client::open(drive, save).unwrap();
        client.prepare().unwrap();
        let notice = client.take_next().unwrap();
        assert!(matches!(
            decode_notice(&notice),
            Some(Notice::FolderRemoved { ref path, .. }) if path == "notes"
        ));
        client.sent();
        let replies = server.handle(&mut store, [1u8; 16], &notice);
        assert!(replies.iter().any(|packet| {
            matches!(
                decode_decision(packet),
                Some((_, Decision::Rejected(Reject::Missing)))
            )
        }));
        for reply in &replies {
            client.receive(reply).unwrap();
        }
        assert!(!client.contains("notes"));
        client.prepare().unwrap();
        let next = client.take_next().unwrap();
        assert_eq!(next[1], T_LIST);
        assert!(!client.contains("notes"));
        let _ = fs::remove_dir_all(&root);
    }
}
