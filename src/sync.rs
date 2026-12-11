//! Local changes the client reports to the holder.
//!
//! The client polls its folder. A path it just wrote itself is quiet for one
//! poll and is not reported. File bytes move in chunks of at most 2048.
//! Chunks may arrive in any order. A file or new folder stays dirty until
//! the server confirms it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::store::{self, Store, StoreError};

pub const VER: u8 = 1;
pub const CHUNK: usize = 2048;
const T_MKDIR: u8 = 1;
const T_DELETE: u8 = 2;
const T_LINK: u8 = 3;
const T_START: u8 = 4;
const T_CHUNK: u8 = 5;
const T_HAVE: u8 = 6;
const T_END: u8 = 7;
const T_STORED: u8 = 8;
const T_INDEX: u8 = 9;

/// A stored folder is confirmed with an all-zero hash. Empty files use the
/// SHA-256 of no bytes, which is not zero.
const FOLDER_ACK: [u8; 32] = [0u8; 32];
const MAX_FILE: u64 = 32 * 1024 * 1024;
const INDEX_BUDGET: usize = 3500;

/// Packets one tick may hand to the local node.
///
/// The node accepts a burst of 200 sends and then refills 100 per second.
/// That bucket is shared by every app on this host. One tick stays under the
/// refill so a large folder does not crowd the others out, and so the node
/// does not answer `ERR_RATE_LIMITED` for the rest of the file.
pub const SENDS_PER_TICK: usize = 80;

/// One report of local changes, sent a few packets at a time.
///
/// The node drops sends past its rate limit. A later tick continues at the
/// next unsent packet. Rebuilding the report and starting again at the first
/// file would repeat the same accepted prefix and never store a file larger
/// than the burst.
pub struct Report {
    changes: Vec<Change>,
    change_i: usize,
    packets: Vec<Vec<u8>>,
    packet_i: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Meta {
    folder: bool,
    size: u64,
    hash: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Mkdir(String),
    File { path: String, bytes: Vec<u8> },
    Delete(String),
}

pub struct Watch {
    prev: BTreeMap<String, Meta>,
    quiet: HashSet<String>,
    pending: Option<BTreeMap<String, Meta>>,
    /// Hash the server has confirmed for a path. Folders use [`FOLDER_ACK`].
    held: HashMap<String, [u8; 32]>,
}

impl Watch {
    pub fn new() -> Self {
        Self {
            prev: BTreeMap::new(),
            quiet: HashSet::new(),
            pending: None,
            held: HashMap::new(),
        }
    }

    /// Keep the snapshot from the last poll. Call this after the report is sent.
    pub fn commit(&mut self) {
        self.commit_pending(&HashSet::new());
    }

    /// Like [`Watch::commit`], but paths still waiting for a server confirm
    /// stay dirty so the next poll reports them again.
    pub fn commit_pending(&mut self, waiting: &HashSet<String>) {
        let Some(mut next) = self.pending.take() else {
            return;
        };
        for path in waiting {
            self.quiet.remove(path);
            let confirmed = next.get(path).is_some_and(|meta| self.held_matches(meta, path));
            if confirmed {
                continue;
            }
            match self.prev.get(path) {
                Some(old) => {
                    next.insert(path.clone(), old.clone());
                }
                None => {
                    next.remove(path);
                }
            }
        }
        self.quiet.retain(|path| !next.contains_key(path));
        self.prev = next;
    }

    /// The server has this folder, or these exact file bytes.
    pub fn stored(&mut self, path: &str, hash: [u8; 32]) {
        self.held.insert(path.to_string(), hash);
    }

    fn held_matches(&self, meta: &Meta, path: &str) -> bool {
        match self.held.get(path) {
            Some(hash) if meta.folder => *hash == FOLDER_ACK,
            Some(hash) => hash == &meta.hash,
            None => false,
        }
    }

    /// The next poll will not report this path. Used for a file this client just wrote.
    pub fn quiet(&mut self, path: &str) {
        self.quiet.insert(path.to_string());
    }

    pub fn poll(&mut self, root: &Path) -> io::Result<Vec<Change>> {
        let next = snapshot(root)?;
        let mut changes = Vec::new();
        for (path, meta) in &next {
            if self.quiet.contains(path) {
                continue;
            }
            if self.held_matches(meta, path) {
                continue;
            }
            match self.prev.get(path) {
                None if meta.folder => changes.push(Change::Mkdir(path.clone())),
                None => {
                    let bytes = fs::read(root.join(path))?;
                    changes.push(Change::File {
                        path: path.clone(),
                        bytes,
                    });
                }
                Some(old) if !meta.folder && old.hash != meta.hash => {
                    let bytes = fs::read(root.join(path))?;
                    changes.push(Change::File {
                        path: path.clone(),
                        bytes,
                    });
                }
                _ => {}
            }
        }
        let mut deleted: Vec<String> = self
            .prev
            .keys()
            .filter(|path| !next.contains_key(*path) && !self.quiet.contains(*path))
            .cloned()
            .collect();
        deleted.sort_by(|a, b| b.len().cmp(&a.len()).then(b.cmp(a)));
        for path in deleted {
            changes.push(Change::Delete(path));
        }
        self.pending = Some(next);
        changes.sort_by_key(|change| match change {
            Change::Mkdir(path) => (0, path.clone()),
            Change::File { path, .. } => (1, path.clone()),
            Change::Delete(path) => (2, path.clone()),
        });
        Ok(changes)
    }
}

impl Default for Watch {
    fn default() -> Self {
        Self::new()
    }
}

impl Report {
    pub fn new(changes: Vec<Change>) -> Self {
        let mut report = Self {
            changes,
            change_i: 0,
            packets: Vec::new(),
            packet_i: 0,
        };
        report.load();
        report
    }

    pub fn is_done(&self) -> bool {
        self.change_i >= self.changes.len()
    }

    /// Paths still waiting for the server to confirm them.
    pub fn waiting_paths(&self) -> HashSet<String> {
        self.changes
            .iter()
            .filter_map(|change| match change {
                Change::File { path, .. } | Change::Mkdir(path) => Some(path.clone()),
                Change::Delete(_) => None,
            })
            .collect()
    }

    /// The next packet to send. It stays current until [`Report::accepted`].
    pub fn current(&self) -> Option<&[u8]> {
        self.packets.get(self.packet_i).map(Vec::as_slice)
    }

    /// The node accepted [`Report::current`]. Returns the path when that was
    /// the last packet of one change.
    pub fn accepted(&mut self) -> Option<Finished> {
        if self.is_done() {
            return None;
        }
        self.packet_i += 1;
        if self.packet_i < self.packets.len() {
            return None;
        }
        let delete = matches!(self.changes[self.change_i], Change::Delete(_));
        let path = change_path(&self.changes[self.change_i]).to_string();
        self.change_i += 1;
        self.load();
        Some(Finished { path, delete })
    }

    fn load(&mut self) {
        self.packets.clear();
        self.packet_i = 0;
        if let Some(change) = self.changes.get(self.change_i) {
            self.packets = encode(change, false);
        }
    }

    /// Start `changes` only when nothing is already going out.
    ///
    /// A client index arrives every couple of seconds. Replacing an unfinished
    /// report would send the first packets of the file again and never the rest.
    pub fn offer(slot: &mut Option<Self>, changes: Vec<Change>) {
        if changes.is_empty() {
            return;
        }
        if slot.as_ref().is_some_and(|report| !report.is_done()) {
            return;
        }
        *slot = Some(Self::new(changes));
    }
}

fn change_path(change: &Change) -> &str {
    match change {
        Change::Mkdir(path) | Change::Delete(path) | Change::File { path, .. } => path,
    }
}

/// One local path whose packets have all been accepted by the node.
pub struct Finished {
    pub path: String,
    pub delete: bool,
}

pub fn encode(change: &Change, have_hash: bool) -> Vec<Vec<u8>> {
    match change {
        Change::Mkdir(path) => vec![packet(T_MKDIR, &path_body(path))],
        Change::Delete(path) => vec![packet(T_DELETE, &path_body(path))],
        Change::File { path, bytes } => {
            let hash = sha256(bytes);
            if have_hash {
                let mut body = path_body(path);
                body.extend_from_slice(&hash);
                body.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
                vec![packet(T_LINK, &body)]
            } else {
                let mut packets = Vec::new();
                let mut body = path_body(path);
                body.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
                body.extend_from_slice(&hash);
                packets.push(packet(T_START, &body));
                for (index, chunk) in bytes.chunks(CHUNK).enumerate() {
                    let mut body = path_body(path);
                    body.extend_from_slice(&((index * CHUNK) as u64).to_be_bytes());
                    body.extend_from_slice(chunk);
                    packets.push(packet(T_CHUNK, &body));
                }
                if bytes.is_empty() {
                    let mut body = path_body(path);
                    body.extend_from_slice(&0u64.to_be_bytes());
                    packets.push(packet(T_CHUNK, &body));
                }
                packets
            }
        }
    }
}

struct Partial {
    size: u64,
    hash: [u8; 32],
    buf: Vec<u8>,
    /// Covered ranges, merged, as half-open offsets.
    spans: Vec<(u64, u64)>,
}

/// One file transfer. Chunks may arrive before the start packet and in any order.
struct Transfer {
    partial: HashMap<String, Partial>,
    early: HashMap<String, Vec<(u64, Vec<u8>)>>,
}

impl Transfer {
    fn new() -> Self {
        Self {
            partial: HashMap::new(),
            early: HashMap::new(),
        }
    }

    fn start(&mut self, path: String, size: u64, hash: [u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
        if size > MAX_FILE {
            return Err(StoreError::BadPath);
        }
        let same = self
            .partial
            .get(&path)
            .is_some_and(|part| part.size == size && part.hash == hash);
        if !same {
            self.partial.insert(
                path.clone(),
                Partial {
                    size,
                    hash,
                    buf: vec![0; size as usize],
                    spans: Vec::new(),
                },
            );
        }
        let early = self.early.remove(&path).unwrap_or_default();
        let mut done = None;
        for (offset, data) in early {
            if done.is_some() {
                break;
            }
            if let Some(bytes) = self.chunk(&path, offset, &data)? {
                done = Some(bytes);
            }
        }
        Ok(done)
    }

    /// Bytes when this chunk finishes the file and the hash matches.
    fn chunk(&mut self, path: &str, offset: u64, data: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(part) = self.partial.get_mut(path) else {
            let queued = self.early.entry(path.to_string()).or_default();
            let used: usize = queued.iter().map(|(_, data)| data.len()).sum();
            if used + data.len() > MAX_FILE as usize {
                return Err(StoreError::BadPath);
            }
            queued.push((offset, data.to_vec()));
            return Ok(None);
        };
        let end = offset.saturating_add(data.len() as u64);
        if end > part.size || (data.is_empty() && part.size != 0) {
            return Err(StoreError::BadPath);
        }
        if part.size == 0 {
            let matches = sha256(&[]) == part.hash;
            self.partial.remove(path);
            if matches {
                return Ok(Some(Vec::new()));
            }
            return Err(StoreError::BadPath);
        }
        part.buf[offset as usize..end as usize].copy_from_slice(data);
        add_span(&mut part.spans, offset, end);
        if !covered(&part.spans, part.size) {
            return Ok(None);
        }
        if sha256(&part.buf) != part.hash {
            self.partial.remove(path);
            return Err(StoreError::BadPath);
        }
        let bytes = part.buf.clone();
        self.partial.remove(path);
        Ok(Some(bytes))
    }
}

pub struct Inbox {
    transfer: Transfer,
    have: HashSet<String>,
    index_gen: u64,
    index_total: u16,
    index_parts: BTreeMap<u16, Vec<String>>,
    stored: Vec<(String, [u8; 32])>,
}

impl Inbox {
    pub fn new() -> Self {
        Self {
            transfer: Transfer::new(),
            have: HashSet::new(),
            index_gen: 0,
            index_total: 0,
            index_parts: BTreeMap::new(),
            stored: Vec::new(),
        }
    }

    /// Confirms collected since the last call. Each one is a path and its hash.
    pub fn take_stored(&mut self) -> Vec<(String, [u8; 32])> {
        std::mem::take(&mut self.stored)
    }

    /// Applies one report. A finished index returns the files and folders the client does not have.
    pub fn apply(
        &mut self,
        store: &mut Store,
        packet: &[u8],
        now_ms: u64,
    ) -> Result<Vec<Change>, StoreError> {
        if packet.len() < 10 || packet[0] != VER {
            return Err(StoreError::BadPath);
        }
        let body = &packet[10..];
        match packet[1] {
            T_MKDIR => {
                let path = take_path(body)?.0;
                store.mkdir(&path, &[0u8; 16])?;
                self.stored.push((path, FOLDER_ACK));
                Ok(Vec::new())
            }
            T_DELETE => {
                let path = take_path(body)?.0;
                match store.trash_file(&path, now_ms) {
                    Ok(()) => Ok(Vec::new()),
                    Err(StoreError::IsAFolder) => store.remove_folder(&path).map(|()| Vec::new()),
                    Err(err) => Err(err),
                }
            }
            T_HAVE => {
                let path = take_path(body)?.0;
                self.have.insert(path);
                Ok(Vec::new())
            }
            T_END => {
                let have = std::mem::take(&mut self.have);
                missing(store, &have)
            }
            T_INDEX => self.apply_index(store, packet, body),
            T_LINK => {
                let (path, rest) = take_path(body)?;
                if rest.len() != 32 + 8 {
                    return Err(StoreError::BadPath);
                }
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&rest[..32]);
                let Some(bytes) = store.read_blob(&hash) else {
                    return Err(StoreError::Missing);
                };
                store.put_file(&path, &bytes, &[0u8; 16])?;
                self.stored.push((path, hash));
                Ok(Vec::new())
            }
            T_START => {
                let (path, rest) = take_path(body)?;
                if rest.len() != 8 + 32 {
                    return Err(StoreError::BadPath);
                }
                let size = u64::from_be_bytes(rest[..8].try_into().unwrap());
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&rest[8..40]);
                if let Some(bytes) = self.transfer.start(path.clone(), size, hash)? {
                    store.put_file(&path, &bytes, &[0u8; 16])?;
                    self.stored.push((path, hash));
                }
                Ok(Vec::new())
            }
            T_CHUNK => {
                let (path, rest) = take_path(body)?;
                if rest.len() < 8 {
                    return Err(StoreError::BadPath);
                }
                let offset = u64::from_be_bytes(rest[..8].try_into().unwrap());
                let data = &rest[8..];
                if let Some(bytes) = self.transfer.chunk(&path, offset, data)? {
                    let hash = sha256(&bytes);
                    store.put_file(&path, &bytes, &[0u8; 16])?;
                    self.stored.push((path, hash));
                }
                Ok(Vec::new())
            }
            _ => Err(StoreError::BadPath),
        }
    }

    fn apply_index(
        &mut self,
        store: &Store,
        packet: &[u8],
        body: &[u8],
    ) -> Result<Vec<Change>, StoreError> {
        if body.len() < 4 || packet.len() < 10 {
            return Err(StoreError::BadPath);
        }
        let part = u16::from_be_bytes([body[0], body[1]]);
        let total = u16::from_be_bytes([body[2], body[3]]);
        if total == 0 || part >= total {
            return Err(StoreError::BadPath);
        }
        let gen = u64::from_be_bytes(packet[2..10].try_into().unwrap());
        let mut paths = Vec::new();
        let mut rest = &body[4..];
        while !rest.is_empty() {
            let (path, next) = take_path(rest)?;
            paths.push(path);
            rest = next;
        }
        if gen != self.index_gen || total != self.index_total {
            self.index_gen = gen;
            self.index_total = total;
            self.index_parts.clear();
        }
        self.index_parts.insert(part, paths);
        if self.index_parts.len() != self.index_total as usize {
            return Ok(Vec::new());
        }
        let mut have = HashSet::new();
        for index in 0..self.index_total {
            let Some(paths) = self.index_parts.get(&index) else {
                return Ok(Vec::new());
            };
            have.extend(paths.iter().cloned());
        }
        self.index_parts.clear();
        missing(store, &have)
    }
}

/// Brings a client in line with the live tree.
///
/// Paths the store has and the client does not are created. A path the client
/// still has that is in trash is deleted. A local file the server has never stored is left alone.
pub fn missing(store: &Store, have: &HashSet<String>) -> Result<Vec<Change>, StoreError> {
    let live: HashSet<&str> = store.entries().iter().map(|entry| entry.path.as_str()).collect();
    let trashed: HashSet<&str> = store.trash().iter().map(|item| item.path.as_str()).collect();
    let mut changes = Vec::new();
    for entry in store.entries() {
        if have.contains(&entry.path) {
            continue;
        }
        match entry.kind {
            store::Kind::Folder => changes.push(Change::Mkdir(entry.path.clone())),
            store::Kind::File { .. } => {
                let bytes = store.read_file(&entry.path)?;
                changes.push(Change::File {
                    path: entry.path.clone(),
                    bytes,
                });
            }
        }
    }
    let mut removed: Vec<String> = have
        .iter()
        .filter(|path| trashed.contains(path.as_str()) && !live.contains(path.as_str()))
        .cloned()
        .collect();
    removed.sort_by(|a, b| b.len().cmp(&a.len()).then(b.cmp(a)));
    for path in removed {
        changes.push(Change::Delete(path));
    }
    changes.sort_by(|a, b| {
        let key = |change: &Change| match change {
            Change::Mkdir(path) => (0, path.len(), path.clone()),
            Change::File { path, .. } => (1, path.len(), path.clone()),
            Change::Delete(path) => (2, usize::MAX - path.len(), path.clone()),
        };
        key(a).cmp(&key(b))
    });
    Ok(changes)
}

/// One index generation. Parts of one generation share `gen` and are not a
/// full listing until every part has arrived, so a reordered part cannot
/// make the server send files the client already has.
pub fn index_packets(paths: &[String], gen: u64) -> Vec<Vec<u8>> {
    let mut groups: Vec<Vec<&String>> = vec![Vec::new()];
    let mut size = 4;
    for path in paths {
        let piece = 2 + path.len();
        if size + piece > INDEX_BUDGET && !groups.last().unwrap().is_empty() {
            groups.push(Vec::new());
            size = 4;
        }
        groups.last_mut().unwrap().push(path);
        size += piece;
    }
    let total = groups.len() as u16;
    groups
        .into_iter()
        .enumerate()
        .map(|(index, group)| {
            let mut body = Vec::new();
            body.extend_from_slice(&(index as u16).to_be_bytes());
            body.extend_from_slice(&total.to_be_bytes());
            for path in group {
                body.extend_from_slice(&path_body(path));
            }
            packet_gen(T_INDEX, gen, &body)
        })
        .collect()
}

pub fn stored_packet(path: &str, hash: &[u8; 32]) -> Vec<u8> {
    let mut body = path_body(path);
    body.extend_from_slice(hash);
    packet(T_STORED, &body)
}

pub fn parse_stored(packet: &[u8]) -> Option<(String, [u8; 32])> {
    if packet.len() < 10 || packet[0] != VER || packet[1] != T_STORED {
        return None;
    }
    let (path, rest) = take_path(&packet[10..]).ok()?;
    if rest.len() != 32 {
        return None;
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(rest);
    Some((path, hash))
}

pub fn write_local(root: &Path, change: &Change) -> io::Result<()> {
    match change {
        Change::Mkdir(path) => fs::create_dir_all(root.join(path)),
        Change::File { path, bytes } => {
            let full = root.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(full, bytes)
        }
        Change::Delete(path) => {
            let full = root.join(path);
            if full.is_dir() {
                fs::remove_dir_all(full)
            } else {
                match fs::remove_file(full) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                    other => other,
                }
            }
        }
    }
}

/// Writes server chunks into the local folder.
pub struct Downloader {
    transfer: Transfer,
}

impl Downloader {
    pub fn new() -> Self {
        Self {
            transfer: Transfer::new(),
        }
    }

    /// Paths written by this packet. The caller marks them quiet.
    pub fn apply(&mut self, root: &Path, packet: &[u8]) -> io::Result<Vec<String>> {
        if packet.len() < 10 || packet[0] != VER {
            return Ok(Vec::new());
        }
        let body = &packet[10..];
        match packet[1] {
            T_MKDIR => {
                let path = take_path(body).map_err(store_io)?.0;
                write_local(root, &Change::Mkdir(path.clone()))?;
                Ok(vec![path])
            }
            T_DELETE => {
                let path = take_path(body).map_err(store_io)?.0;
                write_local(root, &Change::Delete(path.clone()))?;
                Ok(vec![path])
            }
            T_START => {
                let (path, rest) = take_path(body).map_err(store_io)?;
                if rest.len() != 8 + 32 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "short start"));
                }
                let size = u64::from_be_bytes(rest[..8].try_into().unwrap());
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&rest[8..40]);
                let bytes = self.transfer.start(path.clone(), size, hash).map_err(store_io)?;
                if let Some(bytes) = bytes {
                    write_local(root, &Change::File { path: path.clone(), bytes })?;
                    Ok(vec![path])
                } else {
                    Ok(Vec::new())
                }
            }
            T_CHUNK => {
                let (path, rest) = take_path(body).map_err(store_io)?;
                if rest.len() < 8 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "short chunk"));
                }
                let offset = u64::from_be_bytes(rest[..8].try_into().unwrap());
                let bytes = self
                    .transfer
                    .chunk(&path, offset, &rest[8..])
                    .map_err(store_io)?;
                if let Some(bytes) = bytes {
                    write_local(root, &Change::File { path: path.clone(), bytes })?;
                    Ok(vec![path])
                } else {
                    Ok(Vec::new())
                }
            }
            _ => Ok(Vec::new()),
        }
    }
}

impl Default for Downloader {
    fn default() -> Self {
        Self::new()
    }
}

fn store_io(err: StoreError) -> io::Error {
    io::Error::other(err.to_string())
}

impl Default for Inbox {
    fn default() -> Self {
        Self::new()
    }
}

fn snapshot(root: &Path) -> io::Result<BTreeMap<String, Meta>> {
    let mut map = BTreeMap::new();
    for entry in crate::local::list(root)? {
        if entry.folder {
            map.insert(
                entry.path,
                Meta {
                    folder: true,
                    size: 0,
                    hash: [0u8; 32],
                },
            );
        } else {
            let bytes = fs::read(root.join(&entry.path))?;
            map.insert(
                entry.path,
                Meta {
                    folder: false,
                    size: bytes.len() as u64,
                    hash: sha256(&bytes),
                },
            );
        }
    }
    Ok(map)
}

fn packet(typ: u8, body: &[u8]) -> Vec<u8> {
    packet_gen(typ, 0, body)
}

fn packet_gen(typ: u8, gen: u64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + body.len());
    out.push(VER);
    out.push(typ);
    out.extend_from_slice(&gen.to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn add_span(spans: &mut Vec<(u64, u64)>, mut start: u64, mut end: u64) {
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

fn path_body(path: &str) -> Vec<u8> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(2 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn take_path(body: &[u8]) -> Result<(String, &[u8]), StoreError> {
    if body.len() < 2 {
        return Err(StoreError::BadPath);
    }
    let len = u16::from_be_bytes([body[0], body[1]]) as usize;
    if body.len() < 2 + len {
        return Err(StoreError::BadPath);
    }
    let path = std::str::from_utf8(&body[2..2 + len]).map_err(|_| StoreError::BadPath)?;
    let path = store::check_path(path)?;
    Ok((path, &body[2 + len..]))
}

pub fn content_hash(bytes: &[u8]) -> [u8; 32] {
    sha256(bytes)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local;

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pnet-drive-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn deliver(store: &mut Store, changes: &[Change]) {
        let mut inbox = Inbox::new();
        for change in changes {
            let have = match change {
                Change::File { bytes, .. } => store.read_blob(&sha256(bytes)).is_some(),
                _ => false,
            };
            for packet in encode(change, have) {
                inbox.apply(store, &packet, 50).unwrap();
            }
        }
    }

    #[test]
    fn reports_new_changed_folder_and_delete_but_not_a_quiet_write() {
        let root = scratch();
        local::ensure(&root).unwrap();
        let mut watch = Watch::new();
        assert!(watch.poll(&root).unwrap().is_empty());
        watch.commit();

        fs::create_dir(root.join("notes")).unwrap();
        fs::write(root.join("notes/a.txt"), b"hello").unwrap();
        let first = watch.poll(&root).unwrap();
        watch.commit();
        assert!(matches!(&first[0], Change::Mkdir(path) if path == "notes"));
        assert!(matches!(&first[1], Change::File { path, bytes } if path == "notes/a.txt" && bytes == b"hello"));

        let store_dir = scratch();
        let mut store = Store::open(&store_dir).unwrap();
        deliver(&mut store, &first);
        assert!(store.get("notes").unwrap().is_some());
        assert_eq!(store.read_file("notes/a.txt").unwrap(), b"hello");

        fs::write(root.join("notes/a.txt"), b"hello!").unwrap();
        let changed = watch.poll(&root).unwrap();
        watch.commit();
        assert!(changed.iter().any(|change| matches!(change, Change::File { path, bytes } if path == "notes/a.txt" && bytes == b"hello!")));
        deliver(&mut store, &changed);
        assert_eq!(store.read_file("notes/a.txt").unwrap(), b"hello!");

        fs::create_dir(root.join("notes/2026")).unwrap();
        fs::remove_file(root.join("notes/a.txt")).unwrap();
        fs::write(root.join("notes/b.txt"), b"new").unwrap();
        watch.quiet("notes/b.txt");
        let second = watch.poll(&root).unwrap();
        watch.commit();
        assert!(second.iter().any(|change| matches!(change, Change::Mkdir(path) if path == "notes/2026")));
        assert!(second.iter().any(|change| matches!(change, Change::Delete(path) if path == "notes/a.txt")));
        assert!(!second.iter().any(|change| matches!(change, Change::File { path, .. } if path == "notes/b.txt")));
        deliver(&mut store, &second);
        assert!(store.get("notes/a.txt").unwrap().is_none());
        assert!(matches!(
            store.get("notes/2026").unwrap().unwrap().kind,
            crate::store::Kind::Folder
        ));
        assert_eq!(store.trash()[0].path, "notes/a.txt");

        let third = watch.poll(&root).unwrap();
        watch.commit();
        assert!(!third.iter().any(|change| matches!(change, Change::File { path, .. } if path == "notes/b.txt")));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&store_dir);
    }

    #[test]
    fn same_hash_is_not_sent_as_chunks() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        store.mkdir("notes", &[0u8; 16]).unwrap();
        store.put_file("notes/a.txt", b"hello", &[0u8; 16]).unwrap();
        let change = Change::File {
            path: "notes/copy.txt".into(),
            bytes: b"hello".to_vec(),
        };
        let packets = encode(&change, store.read_blob(&sha256(b"hello")).is_some());
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][1], T_LINK);
        Inbox::new().apply(&mut store, &packets[0], 1).unwrap();
        assert_eq!(store.read_file("notes/copy.txt").unwrap(), b"hello");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloads_a_server_file_without_reporting_it() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        store.mkdir("notes", &[0u8; 16]).unwrap();
        store.mkdir("notes/2026", &[0u8; 16]).unwrap();
        store.put_file("notes/a.txt", b"hello", &[0u8; 16]).unwrap();
        store.put_file("notes/2026/plan.txt", b"later", &[0u8; 16]).unwrap();

        let root = scratch();
        local::ensure(&root).unwrap();
        fs::write(root.join("keep.txt"), b"mine").unwrap();
        let have: HashSet<String> = ["keep.txt".to_string()].into_iter().collect();
        let changes = missing(&store, &have).unwrap();
        assert_eq!(changes.len(), 4);

        let mut down = Downloader::new();
        let mut watch = Watch::new();
        watch.poll(&root).unwrap();
        watch.commit();
        for change in &changes {
            for packet in encode(change, false) {
                let written = down.apply(&root, &packet).unwrap();
                for path in written {
                    watch.quiet(&path);
                }
            }
        }
        assert_eq!(fs::read(root.join("notes/a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(root.join("notes/2026/plan.txt")).unwrap(), b"later");
        assert!(root.join("notes/2026").is_dir());
        let reported = watch.poll(&root).unwrap();
        assert!(reported.is_empty());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn two_clients_follow_add_delete_and_restore() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let root_a = scratch();
        let root_b = scratch();
        local::ensure(&root_a).unwrap();
        local::ensure(&root_b).unwrap();
        let mut watch_a = Watch::new();
        let mut watch_b = Watch::new();
        watch_a.poll(&root_a).unwrap();
        watch_a.commit();
        watch_b.poll(&root_b).unwrap();
        watch_b.commit();
        let mut down_b = Downloader::new();

        fs::create_dir(root_a.join("notes")).unwrap();
        fs::write(root_a.join("notes/a.txt"), b"hello").unwrap();
        let added = watch_a.poll(&root_a).unwrap();
        watch_a.commit();
        deliver(&mut store, &added);
        pull(&store, &root_b, &mut watch_b, &mut down_b);
        assert_eq!(fs::read(root_b.join("notes/a.txt")).unwrap(), b"hello");
        assert!(watch_b.poll(&root_b).unwrap().is_empty());
        watch_b.commit();

        fs::remove_file(root_a.join("notes/a.txt")).unwrap();
        let deleted = watch_a.poll(&root_a).unwrap();
        watch_a.commit();
        deliver(&mut store, &deleted);
        assert_eq!(store.trash()[0].path, "notes/a.txt");
        pull(&store, &root_b, &mut watch_b, &mut down_b);
        assert!(!root_b.join("notes/a.txt").exists());
        assert!(watch_b.poll(&root_b).unwrap().is_empty());
        watch_b.commit();

        store.restore("notes/a.txt").unwrap();
        let mut down_a = Downloader::new();
        pull(&store, &root_a, &mut watch_a, &mut down_a);
        pull(&store, &root_b, &mut watch_b, &mut down_b);
        assert_eq!(fs::read(root_a.join("notes/a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(root_b.join("notes/a.txt")).unwrap(), b"hello");
        assert!(watch_a.poll(&root_a).unwrap().is_empty());
        assert!(watch_b.poll(&root_b).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    #[test]
    fn out_of_order_chunks_store_the_file_and_confirm_it() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let bytes = vec![7u8; CHUNK * 2 + 10];
        let packets = encode(
            &Change::File {
                path: "broad".into(),
                bytes: bytes.clone(),
            },
            false,
        );
        let mut inbox = Inbox::new();
        let start = packets[0].clone();
        let mut chunks = packets[1..].to_vec();
        chunks.reverse();
        inbox.apply(&mut store, &chunks[0], 1).unwrap();
        inbox.apply(&mut store, &start, 1).unwrap();
        assert!(store.get("broad").unwrap().is_none());
        for chunk in &chunks[1..] {
            inbox.apply(&mut store, chunk, 1).unwrap();
        }
        assert_eq!(store.read_file("broad").unwrap(), bytes);
        let stored = inbox.take_stored();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].0, "broad");
        assert_eq!(stored[0].1, sha256(&bytes));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_chunk_is_filled_by_the_retry() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let bytes = vec![9u8; CHUNK * 2 + 3];
        let mut packets = encode(
            &Change::File {
                path: "broad".into(),
                bytes: bytes.clone(),
            },
            false,
        );
        let dropped = packets.remove(2);
        let mut inbox = Inbox::new();
        for packet in &packets {
            inbox.apply(&mut store, packet, 1).unwrap();
        }
        assert!(store.get("broad").unwrap().is_none());
        assert!(inbox.take_stored().is_empty());
        inbox.apply(&mut store, &packets[0], 1).unwrap();
        inbox.apply(&mut store, &dropped, 1).unwrap();
        assert_eq!(store.read_file("broad").unwrap(), bytes);
        assert_eq!(inbox.take_stored().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unconfirmed_upload_is_reported_again() {
        let root = scratch();
        local::ensure(&root).unwrap();
        let mut watch = Watch::new();
        watch.poll(&root).unwrap();
        watch.commit();
        fs::write(root.join("broad"), b"sword").unwrap();
        let first = watch.poll(&root).unwrap();
        assert!(matches!(&first[0], Change::File { path, .. } if path == "broad"));
        let mut waiting = HashSet::new();
        waiting.insert("broad".to_string());
        watch.commit_pending(&waiting);
        let again = watch.poll(&root).unwrap();
        assert!(matches!(&again[0], Change::File { path, .. } if path == "broad"));
        watch.stored("broad", sha256(b"sword"));
        watch.commit_pending(&waiting);
        assert!(watch.poll(&root).unwrap().is_empty());
        watch.commit();
        assert!(watch.poll(&root).unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_partial_index_does_not_push_files_the_client_has() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        store.put_file("server-only.txt", b"x", &[0u8; 16]).unwrap();
        store.put_file("shared.txt", b"y", &[0u8; 16]).unwrap();
        let paths = vec!["a".repeat(2000), "b".repeat(2000), "shared.txt".into()];
        let packets = index_packets(&paths, 4);
        assert!(packets.len() >= 2);
        let mut inbox = Inbox::new();
        let early = inbox.apply(&mut store, &packets[1], 1).unwrap();
        assert!(early.is_empty());
        let done = inbox.apply(&mut store, &packets[0], 1).unwrap();
        assert!(done.iter().any(|change| matches!(change, Change::File { path, .. } if path == "server-only.txt")));
        assert!(!done.iter().any(|change| matches!(change, Change::File { path, .. } if path == "shared.txt")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloads_chunks_that_arrive_backwards() {
        let root = scratch();
        local::ensure(&root).unwrap();
        let bytes = vec![3u8; CHUNK + 20];
        let mut packets = encode(
            &Change::File {
                path: "notes.txt".into(),
                bytes: bytes.clone(),
            },
            false,
        );
        packets[1..].reverse();
        let mut down = Downloader::new();
        let mut written = Vec::new();
        for packet in &packets {
            written.extend(down.apply(&root, packet).unwrap());
        }
        assert_eq!(written, vec!["notes.txt".to_string()]);
        assert_eq!(fs::read(root.join("notes.txt")).unwrap(), bytes);
        let _ = fs::remove_dir_all(&root);
    }

    /// The local node allows a burst of 200 sends, then 100 per second.
    struct SendBucket {
        tokens: f64,
        last: f64,
    }

    impl SendBucket {
        fn new() -> Self {
            Self {
                tokens: 200.0,
                last: 0.0,
            }
        }

        fn try_take(&mut self, now: f64) -> bool {
            let elapsed = now - self.last;
            self.tokens = (self.tokens + elapsed * 100.0).min(200.0);
            self.last = now;
            if self.tokens >= 1.0 {
                self.tokens -= 1.0;
                true
            } else {
                false
            }
        }
    }

    /// One client tick: at most [`SENDS_PER_TICK`] packets, and only while the
    /// node bucket still has a token.
    fn tick(
        report: &mut Report,
        store: &mut Store,
        inbox: &mut Inbox,
        bucket: &mut SendBucket,
        now: f64,
    ) -> usize {
        let mut sent = 0;
        while sent < SENDS_PER_TICK {
            if !bucket.try_take(now) {
                break;
            }
            let Some(packet) = report.current().map(|packet| packet.to_vec()) else {
                break;
            };
            inbox.apply(store, &packet, 1).unwrap();
            report.accepted();
            sent += 1;
        }
        sent
    }

    #[test]
    fn file_chunks_fit_in_one_app_payload() {
        let path = format!("{}blade.sc", "solidcraft/".repeat(20));
        let packets = encode(
            &Change::File {
                path,
                bytes: vec![1u8; CHUNK],
            },
            false,
        );
        assert!(packets.len() > 1);
        assert!(packets.iter().all(|packet| packet.len() <= 4096));
    }

    #[test]
    fn one_tick_stays_under_the_node_send_refill() {
        assert!(SENDS_PER_TICK < 100);
        assert!(SENDS_PER_TICK <= 200);
    }

    #[test]
    fn a_nested_tree_stores_the_files_as_well_as_the_folders() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let note = b"hello".to_vec();
        let blade = vec![9u8; CHUNK * 90];
        let mut report = Report::new(vec![
            Change::Mkdir("solidcraft".into()),
            Change::Mkdir("solidcraft/bas".into()),
            Change::File {
                path: "solidcraft/bas/blade.bin".into(),
                bytes: blade.clone(),
            },
            Change::File {
                path: "solidcraft/bas/note.txt".into(),
                bytes: note.clone(),
            },
        ]);
        let mut inbox = Inbox::new();
        let mut bucket = SendBucket::new();
        let sent = tick(&mut report, &mut store, &mut inbox, &mut bucket, 0.0);
        assert_eq!(sent, SENDS_PER_TICK);
        assert!(matches!(
            store.get("solidcraft").unwrap().map(|entry| &entry.kind),
            Some(store::Kind::Folder)
        ));
        assert!(matches!(
            store.get("solidcraft/bas").unwrap().map(|entry| &entry.kind),
            Some(store::Kind::Folder)
        ));
        assert!(store.get("solidcraft/bas/blade.bin").unwrap().is_none());
        assert!(store.get("solidcraft/bas/note.txt").unwrap().is_none());

        let sent = tick(&mut report, &mut store, &mut inbox, &mut bucket, 1.0);
        assert!(sent < SENDS_PER_TICK);
        assert!(report.is_done());
        assert_eq!(store.read_file("solidcraft/bas/blade.bin").unwrap(), blade);
        assert_eq!(store.read_file("solidcraft/bas/note.txt").unwrap(), note);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_bigger_than_the_send_burst_finishes_on_later_ticks() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let bytes = vec![4u8; CHUNK * 220];
        let packets = encode(
            &Change::File {
                path: "nightblood.sc".into(),
                bytes: bytes.clone(),
            },
            false,
        );
        assert!(packets.len() > 200, "the file has to be larger than one burst");
        let mut report = Report::new(vec![Change::File {
            path: "nightblood.sc".into(),
            bytes: bytes.clone(),
        }]);
        let mut inbox = Inbox::new();
        let mut bucket = SendBucket::new();
        let mut now = 0.0;
        for _ in 0..4 {
            tick(&mut report, &mut store, &mut inbox, &mut bucket, now);
            now += 1.0;
        }
        assert!(report.is_done());
        assert_eq!(store.read_file("nightblood.sc").unwrap(), bytes);

        let restart_dir = scratch();
        let mut restart = Store::open(&restart_dir).unwrap();
        let mut restart_inbox = Inbox::new();
        let mut restart_bucket = SendBucket::new();
        now = 0.0;
        for _ in 0..6 {
            let mut index = 0;
            while index < packets.len() && restart_bucket.try_take(now) {
                restart_inbox
                    .apply(&mut restart, &packets[index], 1)
                    .unwrap();
                index += 1;
            }
            now += 1.0;
        }
        assert!(restart.get("nightblood.sc").unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&restart_dir);
    }

    /// One server tick of a download: at most [`SENDS_PER_TICK`] packets, and
    /// only while the node bucket still has a token. Finished paths are the
    /// ones the client would mark quiet.
    fn tick_down(
        report: &mut Report,
        root: &Path,
        down: &mut Downloader,
        bucket: &mut SendBucket,
        now: f64,
    ) -> (usize, Vec<String>) {
        let mut sent = 0;
        let mut written = Vec::new();
        while sent < SENDS_PER_TICK {
            if !bucket.try_take(now) {
                break;
            }
            let Some(packet) = report.current().map(|packet| packet.to_vec()) else {
                break;
            };
            written.extend(down.apply(root, &packet).unwrap());
            report.accepted();
            sent += 1;
        }
        (sent, written)
    }

    /// The client lists its folder and the server answers with what that
    /// folder does not have. A fresh inbox matches one index generation.
    fn server_reply(store: &mut Store, have: &[String]) -> Vec<Change> {
        let mut inbox = Inbox::new();
        let mut changes = Vec::new();
        for packet in index_packets(have, 1) {
            changes.extend(inbox.apply(store, &packet, 1).unwrap());
        }
        changes
    }

    #[test]
    fn the_server_sends_a_missing_tree_and_the_client_does_not_upload_it() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let note = b"hello".to_vec();
        let blade = vec![9u8; CHUNK * 90];
        store.mkdir("solidcraft", &[0u8; 16]).unwrap();
        store.mkdir("solidcraft/bas", &[0u8; 16]).unwrap();
        store
            .put_file("solidcraft/bas/note.txt", &note, &[0u8; 16])
            .unwrap();
        store
            .put_file("solidcraft/bas/blade.bin", &blade, &[0u8; 16])
            .unwrap();

        let root = scratch();
        local::ensure(&root).unwrap();
        let mut watch = Watch::new();
        watch.poll(&root).unwrap();
        watch.commit();
        let changes = server_reply(&mut store, &[]);
        assert!(changes.iter().any(|change| matches!(change, Change::File { path, .. } if path == "solidcraft/bas/blade.bin")));
        assert!(changes.iter().any(|change| matches!(change, Change::Mkdir(path) if path == "solidcraft")));

        let mut report = Report::new(changes);
        let mut down = Downloader::new();
        let mut bucket = SendBucket::new();
        let (sent, written) = tick_down(&mut report, &root, &mut down, &mut bucket, 0.0);
        assert_eq!(sent, SENDS_PER_TICK);
        for path in &written {
            watch.quiet(path);
        }
        assert!(root.join("solidcraft").is_dir());
        assert!(root.join("solidcraft/bas").is_dir());
        assert_eq!(fs::read(root.join("solidcraft/bas/note.txt")).unwrap(), note);
        assert!(!root.join("solidcraft/bas/blade.bin").exists());

        let (sent, written) = tick_down(&mut report, &root, &mut down, &mut bucket, 1.0);
        assert!(sent < SENDS_PER_TICK);
        assert!(report.is_done());
        for path in &written {
            watch.quiet(path);
        }
        assert_eq!(fs::read(root.join("solidcraft/bas/blade.bin")).unwrap(), blade);
        assert!(watch.poll(&root).unwrap().is_empty());

        let have = local::list(&root)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect::<Vec<_>>();
        assert!(server_reply(&mut store, &have).is_empty());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_download_bigger_than_the_burst_finishes_on_later_ticks() {
        let dir = scratch();
        let mut store = Store::open(&dir).unwrap();
        let bytes = vec![4u8; CHUNK * 220];
        store.put_file("nightblood.sc", &bytes, &[0u8; 16]).unwrap();
        let changes = server_reply(&mut store, &[]);
        let packets = encode(&changes[0], false);
        assert!(packets.len() > 200, "the file has to be larger than one burst");

        let root = scratch();
        local::ensure(&root).unwrap();
        let mut report = Report::new(changes);
        let mut down = Downloader::new();
        let mut bucket = SendBucket::new();
        let mut now = 0.0;
        for _ in 0..4 {
            tick_down(&mut report, &root, &mut down, &mut bucket, now);
            now += 1.0;
        }
        assert!(report.is_done());
        assert_eq!(fs::read(root.join("nightblood.sc")).unwrap(), bytes);

        let restart_root = scratch();
        local::ensure(&restart_root).unwrap();
        let mut restart_down = Downloader::new();
        let mut restart_bucket = SendBucket::new();
        now = 0.0;
        for _ in 0..6 {
            let mut index = 0;
            while index < packets.len() && restart_bucket.try_take(now) {
                restart_down
                    .apply(&restart_root, &packets[index])
                    .unwrap();
                index += 1;
            }
            now += 1.0;
        }
        assert!(!restart_root.join("nightblood.sc").exists());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&restart_root);
    }

    #[test]
    fn the_next_index_does_not_restart_an_unfinished_download() {
        let bytes = vec![4u8; CHUNK * 220];
        let mut slot = None;
        Report::offer(
            &mut slot,
            vec![Change::File {
                path: "nightblood.sc".into(),
                bytes: bytes.clone(),
            }],
        );
        let first = slot.as_ref().unwrap().current().unwrap().to_vec();
        assert!(slot.as_mut().unwrap().accepted().is_none());
        let continued = slot.as_ref().unwrap().current().unwrap().to_vec();
        assert_ne!(first, continued);
        Report::offer(
            &mut slot,
            vec![Change::File {
                path: "nightblood.sc".into(),
                bytes,
            }],
        );
        assert_eq!(slot.as_ref().unwrap().current().unwrap(), continued.as_slice());
        Report::offer(&mut slot, Vec::new());
        assert_eq!(slot.as_ref().unwrap().current().unwrap(), continued.as_slice());
    }

    fn pull(store: &Store, root: &Path, watch: &mut Watch, down: &mut Downloader) {
        let have = local::list(root)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        for change in missing(store, &have).unwrap() {
            for packet in encode(&change, false) {
                for path in down.apply(root, &packet).unwrap() {
                    watch.quiet(&path);
                }
            }
        }
    }
}
