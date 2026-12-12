//! The server's map of the drive, and the actions that make the store match it.
//!
//! A client notice is one filesystem action. The server accepts it into the
//! map or rejects it. Stored files then follow the map. File bytes are pulled
//! only when this server asks the device that has them. If that device no
//! longer has the file, the unfinished file leaves the map, or the previous
//! stored bytes stay when the ask was for a change.

use std::collections::{BTreeMap, HashMap};

use crate::store::{self, Store, StoreError};

const MAX_FILE: u64 = 32 * 1024 * 1024;

/// One action a client observed in its folder, or a restore from the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    FileAdded {
        id: u64,
        path: String,
        size: u64,
        hash: [u8; 32],
        device: [u8; 16],
    },
    FileChanged {
        id: u64,
        path: String,
        size: u64,
        hash: [u8; 32],
        device: [u8; 16],
        base: u64,
    },
    FileRemoved {
        id: u64,
        path: String,
        base: u64,
    },
    FolderAdded {
        id: u64,
        path: String,
        device: [u8; 16],
    },
    FolderRemoved {
        id: u64,
        path: String,
        base: u64,
    },
    Moved {
        id: u64,
        from: String,
        to: String,
        base: u64,
    },
    Restored {
        id: u64,
        path: String,
    },
}

impl Notice {
    pub fn id(&self) -> u64 {
        match self {
            Notice::FileAdded { id, .. }
            | Notice::FileChanged { id, .. }
            | Notice::FileRemoved { id, .. }
            | Notice::FolderAdded { id, .. }
            | Notice::FolderRemoved { id, .. }
            | Notice::Moved { id, .. }
            | Notice::Restored { id, .. } => *id,
        }
    }
}

/// The map accepted the notice, or it did not and stayed unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Applied { rev: u64, gen: u64 },
    Rejected(Reject),
}

/// Why a notice did not change the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    BadPath,
    Stale,
    Missing,
    MissingParent,
    Taken,
    IsAFolder,
    NotAFolder,
    Hash,
    TooBig,
    IntoSelf,
}

/// A store failure while applying a notice or a delivery. The map is unchanged
/// when `submit` returns this.
#[derive(Debug)]
pub enum DriveError {
    Store(String),
}

impl DriveError {
    fn store(err: StoreError) -> Self {
        DriveError::Store(err.to_string())
    }
}

impl std::fmt::Display for DriveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriveError::Store(text) => f.write_str(text),
        }
    }
}

/// Why delivered bytes were not stored.
#[derive(Debug)]
pub enum SupplyFail {
    Missing,
    Hash,
    Store(String),
}

/// What a client has at a path, or what the map says should be there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Folder,
    File { size: u64, hash: [u8; 32] },
}

/// What another client should do to catch up. File effects name the hash.
/// They do not carry the bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Folder(String),
    File {
        path: String,
        hash: [u8; 32],
        size: u64,
    },
    Delete(String),
    Move {
        from: String,
        to: String,
    },
}

/// One step the server took while accepting a notice or a delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    MakeFolder(String),
    Store {
        path: String,
        hash: [u8; 32],
    },
    Ask {
        path: String,
        hash: [u8; 32],
        device: [u8; 16],
    },
    CancelAsk(String),
    Trash(String),
    DropFolder(String),
    MoveFile {
        from: String,
        to: String,
    },
    Retarget {
        from: String,
        to: String,
    },
    Restore(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub gen: u64,
    pub device: [u8; 16],
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File {
        hash: [u8; 32],
        size: u64,
        body: Body,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    Present,
    Wanted,
}

impl Node {
    fn folder(gen: u64, device: [u8; 16]) -> Self {
        Self {
            gen,
            device,
            kind: Kind::Folder,
        }
    }

    fn is_folder(&self) -> bool {
        matches!(self.kind, Kind::Folder)
    }

    fn item(&self) -> Item {
        match self.kind {
            Kind::Folder => Item::Folder,
            Kind::File { size, hash, .. } => Item::File { size, hash },
        }
    }

    fn wants(&self, hash: &[u8; 32]) -> bool {
        matches!(
            self.kind,
            Kind::File {
                hash: have,
                body: Body::Wanted,
                ..
            } if have == *hash
        )
    }
}

/// An outstanding request for bytes. The server asked `device` for `hash`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pull {
    pub path: String,
    pub hash: [u8; 32],
    pub size: u64,
    pub device: [u8; 16],
}

struct Op {
    rev: u64,
    effects: Vec<Effect>,
}

/// The desired tree and the asks still waiting for bytes.
pub struct Drive {
    nodes: BTreeMap<String, Node>,
    pulls: Vec<Pull>,
    log: Vec<Op>,
    next_rev: u64,
    seen: HashMap<u64, (Notice, Decision)>,
    steps: Vec<Step>,
}

impl Drive {
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::new(),
            pulls: Vec::new(),
            log: Vec::new(),
            next_rev: 0,
            seen: HashMap::new(),
            steps: Vec::new(),
        }
    }

    /// Seed the map from a store that is already on disk.
    ///
    /// A restart must not treat that store as an empty drive. Each stored path
    /// is present at generation 1. Trash stays in the store and out of the map.
    pub fn from_store(store: &Store) -> Self {
        let mut drive = Self::new();
        for entry in store.entries() {
            let node = match entry.kind {
                store::Kind::Folder => Node::folder(1, entry.writer),
                store::Kind::File { hash, size } => {
                    file_node(1, entry.writer, hash, size, Body::Present)
                }
            };
            drive.nodes.insert(entry.path.clone(), node);
        }
        drive
    }

    pub fn get(&self, path: &str) -> Option<&Node> {
        self.nodes.get(path)
    }

    /// Every path in the map, in path order. A wanted file is included.
    pub fn nodes(&self) -> &BTreeMap<String, Node> {
        &self.nodes
    }

    /// Revision of the latest accepted change. The page watches this.
    pub fn rev(&self) -> u64 {
        self.next_rev
    }

    /// Steps taken by the latest `submit` or `supply`. A rejected notice and a
    /// replay of an accepted one leave this empty.
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub fn pulls(&self) -> &[Pull] {
        &self.pulls
    }

    /// Effects accepted after `rev`, in the order the map accepted them.
    pub fn since(&self, rev: u64) -> Vec<Effect> {
        self.log
            .iter()
            .filter(|op| op.rev > rev)
            .flat_map(|op| op.effects.clone())
            .collect()
    }

    /// What a client that lists `have` should do. This does not change the map.
    /// A path the client still has is not treated as a new file.
    pub fn instructions(&self, have: &BTreeMap<String, Item>) -> Vec<Effect> {
        let want = self.items();
        let mut have_rest = BTreeMap::new();
        let mut want_rest = BTreeMap::new();
        let mut updates = Vec::new();
        let mut replace_deletes = Vec::new();
        let mut replace_creates = Vec::new();
        let paths: Vec<String> = have
            .keys()
            .chain(want.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for path in paths {
            match (have.get(&path), want.get(&path)) {
                (Some(Item::Folder), Some(Item::Folder)) => {}
                (
                    Some(Item::File {
                        hash: have_hash, ..
                    }),
                    Some(Item::File { hash, size }),
                ) if have_hash == hash => {}
                (Some(Item::File { .. }), Some(Item::File { hash, size })) => {
                    updates.push(Effect::File {
                        path,
                        hash: *hash,
                        size: *size,
                    });
                }
                (Some(_), Some(item)) => {
                    replace_deletes.push(Effect::Delete(path.clone()));
                    replace_creates.push(effect_of(&path, item));
                }
                (Some(item), None) => {
                    have_rest.insert(path, item.clone());
                }
                (None, Some(item)) => {
                    want_rest.insert(path, item.clone());
                }
                (None, None) => {}
            }
        }
        let paired = pair_trees(have_rest, want_rest);
        let mut effects = updates;
        for (from, to) in paired.moves {
            effects.push(Effect::Move { from, to });
        }
        effects.extend(replace_deletes);
        effects.extend(collapse_deletes(&paired.source));
        effects.extend(replace_creates);
        effects.extend(creates_of(&paired.dest));
        effects
    }

    pub fn submit(&mut self, store: &mut Store, notice: Notice) -> Result<Decision, DriveError> {
        self.steps.clear();
        if let Some(decision) = self.replay(&notice) {
            return Ok(decision);
        }
        match &notice {
            Notice::FileAdded { .. } => self.file_added(store, notice),
            Notice::FileChanged { .. } => self.file_changed(store, notice),
            Notice::FileRemoved { .. } => self.file_removed(store, notice),
            Notice::FolderAdded { .. } => self.folder_added(store, notice),
            Notice::FolderRemoved { .. } => self.folder_removed(store, notice),
            Notice::Moved { .. } => self.moved(store, notice),
            Notice::Restored { .. } => self.restored(store, notice),
        }
    }

    /// Store bytes a device sent because this server asked for them.
    pub fn supply(
        &mut self,
        store: &mut Store,
        device: [u8; 16],
        path: &str,
        bytes: &[u8],
    ) -> Result<(), SupplyFail> {
        self.steps.clear();
        let Some(index) = self
            .pulls
            .iter()
            .position(|pull| pull.path == path && pull.device == device)
        else {
            return Err(SupplyFail::Missing);
        };
        let pull = self.pulls[index].clone();
        if digest(bytes) != pull.hash || bytes.len() as u64 != pull.size {
            return Err(SupplyFail::Hash);
        }
        if !self
            .nodes
            .get(path)
            .is_some_and(|node| node.wants(&pull.hash))
        {
            self.pulls.remove(index);
            return Err(SupplyFail::Missing);
        }
        self.ensure_parent_folders(store, path)
            .map_err(|err| SupplyFail::Store(err.to_string()))?;
        store
            .put_file(path, bytes, &device)
            .map_err(|err| SupplyFail::Store(err.to_string()))?;
        if let Some(node) = self.nodes.get_mut(path) {
            if let Kind::File { body, .. } = &mut node.kind {
                *body = Body::Present;
            }
        }
        self.pulls.remove(index);
        self.steps.push(Step::Store {
            path: path.to_string(),
            hash: pull.hash,
        });
        Ok(())
    }

    /// The device that was asked no longer has this file.
    ///
    /// A pull that does not match the device, path, size, and hash is left
    /// alone, so a late answer for an older hash does not cancel a newer ask.
    /// A file that was never stored leaves the map. A change whose new bytes
    /// never arrived keeps the file already in the store, at the same
    /// generation, so a following removal still matches and trashes those bytes.
    pub fn unavailable(
        &mut self,
        store: &Store,
        device: [u8; 16],
        path: &str,
        size: u64,
        hash: [u8; 32],
    ) -> Result<(), DriveError> {
        self.steps.clear();
        let Some(index) = self.pulls.iter().position(|pull| {
            pull.path == path && pull.device == device && pull.size == size && pull.hash == hash
        }) else {
            return Ok(());
        };
        let stored = store.get(path).map_err(DriveError::store)?.cloned();
        self.pulls.remove(index);
        self.steps.push(Step::CancelAsk(path.to_string()));
        let Some(node) = self.nodes.get(path).cloned() else {
            self.revise(Vec::new());
            return Ok(());
        };
        if !node.wants(&hash) {
            self.revise(Vec::new());
            return Ok(());
        }
        match stored.as_ref().map(|entry| &entry.kind) {
            Some(store::Kind::File {
                hash: stored_hash,
                size: stored_size,
            }) => {
                let stored_hash = *stored_hash;
                let stored_size = *stored_size;
                self.nodes.insert(
                    path.to_string(),
                    file_node(
                        node.gen,
                        node.device,
                        stored_hash,
                        stored_size,
                        Body::Present,
                    ),
                );
                self.revise(vec![file_effect(path, stored_hash, stored_size)]);
            }
            _ => {
                self.nodes.remove(path);
                self.revise(vec![Effect::Delete(path.to_string())]);
            }
        }
        Ok(())
    }

    fn replay(&self, notice: &Notice) -> Option<Decision> {
        let (prev, decision) = self.seen.get(&notice.id())?;
        if prev == notice {
            Some(decision.clone())
        } else {
            Some(Decision::Rejected(Reject::Taken))
        }
    }

    fn file_added(&mut self, store: &mut Store, notice: Notice) -> Result<Decision, DriveError> {
        let Notice::FileAdded {
            path,
            size,
            hash,
            device,
            ..
        } = notice.clone()
        else {
            unreachable!()
        };
        let path = match check(&path) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        if size > MAX_FILE {
            return Ok(Decision::Rejected(Reject::TooBig));
        }
        if size == 0 && hash != empty_hash() {
            return Ok(Decision::Rejected(Reject::Hash));
        }
        if let Err(reason) = self.require_parent(&path) {
            return Ok(Decision::Rejected(reason));
        }
        if let Some(node) = self.nodes.get(&path) {
            return Ok(Decision::Rejected(if node.is_folder() {
                Reject::IsAFolder
            } else {
                Reject::Taken
            }));
        }
        let known = match store.read_blob(&hash) {
            Some(bytes) if bytes.len() as u64 == size => Some(bytes),
            Some(_) => return Ok(Decision::Rejected(Reject::Hash)),
            None if size == 0 => Some(Vec::new()),
            None => None,
        };
        if let Some(bytes) = known {
            self.ensure_parent_folders(store, &path)?;
            store
                .put_file(&path, &bytes, &device)
                .map_err(DriveError::store)?;
            self.nodes.insert(
                path.clone(),
                file_node(1, device, hash, size, Body::Present),
            );
            self.steps.push(Step::Store {
                path: path.clone(),
                hash,
            });
        } else {
            self.nodes
                .insert(path.clone(), file_node(1, device, hash, size, Body::Wanted));
            self.ask(path.clone(), hash, size, device);
        }
        Ok(self.ack(notice, 1, vec![file_effect(&path, hash, size)]))
    }

    fn file_changed(&mut self, store: &mut Store, notice: Notice) -> Result<Decision, DriveError> {
        let Notice::FileChanged {
            path,
            size,
            hash,
            device,
            base,
            ..
        } = notice.clone()
        else {
            unreachable!()
        };
        let path = match check(&path) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        if size > MAX_FILE {
            return Ok(Decision::Rejected(Reject::TooBig));
        }
        if size == 0 && hash != empty_hash() {
            return Ok(Decision::Rejected(Reject::Hash));
        }
        let Some(node) = self.nodes.get(&path) else {
            return Ok(Decision::Rejected(Reject::Missing));
        };
        if node.is_folder() {
            return Ok(Decision::Rejected(Reject::IsAFolder));
        }
        if node.gen != base {
            return Ok(Decision::Rejected(Reject::Stale));
        }
        let Kind::File {
            hash: old_hash,
            size: old_size,
            ..
        } = node.kind
        else {
            unreachable!()
        };
        if old_hash == hash && old_size == size {
            let gen = node.gen;
            return Ok(self.ack(notice, gen, Vec::new()));
        }
        let known = match store.read_blob(&hash) {
            Some(bytes) if bytes.len() as u64 == size => Some(bytes),
            Some(_) => return Ok(Decision::Rejected(Reject::Hash)),
            None if size == 0 => Some(Vec::new()),
            None => None,
        };
        let gen = base + 1;
        if let Some(bytes) = known {
            store
                .put_file(&path, &bytes, &device)
                .map_err(DriveError::store)?;
            self.cancel_ask(&path);
            self.nodes.insert(
                path.clone(),
                file_node(gen, device, hash, size, Body::Present),
            );
            self.steps.push(Step::Store {
                path: path.clone(),
                hash,
            });
        } else {
            self.cancel_ask(&path);
            self.nodes.insert(
                path.clone(),
                file_node(gen, device, hash, size, Body::Wanted),
            );
            self.ask(path.clone(), hash, size, device);
        }
        Ok(self.ack(notice, gen, vec![file_effect(&path, hash, size)]))
    }

    fn file_removed(&mut self, store: &mut Store, notice: Notice) -> Result<Decision, DriveError> {
        let Notice::FileRemoved { path, base, .. } = notice.clone() else {
            unreachable!()
        };
        let path = match check(&path) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        let Some(node) = self.nodes.get(&path).cloned() else {
            return Ok(Decision::Rejected(Reject::Missing));
        };
        if node.is_folder() {
            return Ok(Decision::Rejected(Reject::IsAFolder));
        }
        if node.gen != base {
            return Ok(Decision::Rejected(Reject::Stale));
        }
        let Kind::File { body, .. } = node.kind else {
            unreachable!()
        };
        if body == Body::Present {
            trash_file(store, &path)?;
            self.steps.push(Step::Trash(path.clone()));
        } else {
            self.cancel_ask(&path);
        }
        self.nodes.remove(&path);
        Ok(self.ack(notice, 0, vec![Effect::Delete(path)]))
    }

    fn folder_added(&mut self, store: &mut Store, notice: Notice) -> Result<Decision, DriveError> {
        let Notice::FolderAdded { path, device, .. } = notice.clone() else {
            unreachable!()
        };
        let path = match check(&path) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        if let Err(reason) = self.require_parent(&path) {
            return Ok(Decision::Rejected(reason));
        }
        if let Some(node) = self.nodes.get(&path).cloned() {
            if !node.is_folder() {
                return Ok(Decision::Rejected(Reject::NotAFolder));
            }
            if store.get(&path).map_err(DriveError::store)?.is_none() {
                store.mkdir(&path, &device).map_err(DriveError::store)?;
                self.steps.push(Step::MakeFolder(path));
            }
            return Ok(self.ack(notice, node.gen, Vec::new()));
        }
        store.mkdir(&path, &device).map_err(DriveError::store)?;
        self.nodes.insert(path.clone(), Node::folder(1, device));
        self.steps.push(Step::MakeFolder(path.clone()));
        Ok(self.ack(notice, 1, vec![Effect::Folder(path)]))
    }

    fn folder_removed(
        &mut self,
        store: &mut Store,
        notice: Notice,
    ) -> Result<Decision, DriveError> {
        let Notice::FolderRemoved { path, base, .. } = notice.clone() else {
            unreachable!()
        };
        let path = match check(&path) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        let Some(node) = self.nodes.get(&path) else {
            return Ok(Decision::Rejected(Reject::Missing));
        };
        if !node.is_folder() {
            return Ok(Decision::Rejected(Reject::NotAFolder));
        }
        if node.gen != base {
            return Ok(Decision::Rejected(Reject::Stale));
        }
        let mut doomed: Vec<(String, Node)> = self
            .nodes
            .iter()
            .filter(|(key, _)| within(key, &path))
            .map(|(key, node)| (key.clone(), node.clone()))
            .collect();
        doomed.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
        let mut done = Vec::new();
        for (key, node) in &doomed {
            match node.kind {
                Kind::File {
                    body: Body::Present,
                    ..
                } => {
                    trash_file(store, key)?;
                    done.push(Step::Trash(key.clone()));
                }
                Kind::File {
                    body: Body::Wanted, ..
                } => {
                    if self.pulls.iter().any(|pull| pull.path == *key) {
                        done.push(Step::CancelAsk(key.clone()));
                    }
                }
                Kind::Folder => {
                    match store.remove_folder(key) {
                        Ok(()) | Err(StoreError::Missing) => {}
                        Err(err) => return Err(DriveError::store(err)),
                    }
                    done.push(Step::DropFolder(key.clone()));
                }
            }
        }
        self.steps = done;
        self.pulls.retain(|pull| !within(&pull.path, &path));
        self.nodes.retain(|key, _| !within(key, &path));
        Ok(self.ack(notice, 0, vec![Effect::Delete(path)]))
    }

    fn moved(&mut self, store: &mut Store, notice: Notice) -> Result<Decision, DriveError> {
        let Notice::Moved { from, to, base, .. } = notice.clone() else {
            unreachable!()
        };
        let from = match check(&from) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        let to = match check(&to) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        let Some(source) = self.nodes.get(&from) else {
            return Ok(Decision::Rejected(Reject::Missing));
        };
        if source.gen != base {
            return Ok(Decision::Rejected(Reject::Stale));
        }
        if within(&to, &from) {
            return Ok(Decision::Rejected(Reject::IntoSelf));
        }
        if self.nodes.keys().any(|path| within(path, &to)) {
            return Ok(Decision::Rejected(Reject::Taken));
        }
        if let Err(reason) = self.require_parent(&to) {
            return Ok(Decision::Rejected(reason));
        }
        let moving: Vec<(String, Node)> = self
            .nodes
            .iter()
            .filter(|(path, _)| within(path, &from))
            .map(|(path, node)| (path.clone(), node.clone()))
            .collect();
        let mut folders: Vec<(String, [u8; 16])> = Vec::new();
        let mut files: Vec<(String, Vec<u8>, [u8; 16])> = Vec::new();
        for (path, node) in &moving {
            let dest = relocate_path(path, &from, &to).expect("path is under from");
            match &node.kind {
                Kind::Folder => folders.push((dest, node.device)),
                Kind::File {
                    body: Body::Present,
                    ..
                } => {
                    let bytes = store.read_file(path).map_err(DriveError::store)?;
                    files.push((dest, bytes, node.device));
                }
                Kind::File {
                    body: Body::Wanted, ..
                } => {}
            }
        }
        folders.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then(a.0.cmp(&b.0)));
        self.ensure_parent_folders(store, &to)?;
        for (dest, device) in &folders {
            store.mkdir(dest, device).map_err(DriveError::store)?;
            self.steps.push(Step::MakeFolder(dest.clone()));
        }
        for (path, node) in &moving {
            let Kind::File {
                body: Body::Present,
                ..
            } = node.kind
            else {
                continue;
            };
            let dest = relocate_path(path, &from, &to).expect("path is under from");
            let bytes = files
                .iter()
                .find(|(got, _, _)| got == &dest)
                .map(|(_, bytes, _)| bytes.clone())
                .expect("present file was read");
            let device = node.device;
            store
                .put_file(&dest, &bytes, &device)
                .map_err(DriveError::store)?;
            store.remove_file(path).map_err(DriveError::store)?;
            self.steps.push(Step::MoveFile {
                from: path.clone(),
                to: dest,
            });
        }
        let mut old_folders: Vec<String> = moving
            .iter()
            .filter(|(_, node)| node.is_folder())
            .map(|(path, _)| path.clone())
            .collect();
        old_folders.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        for folder in &old_folders {
            match store.remove_folder(folder) {
                Ok(()) | Err(StoreError::Missing) => {}
                Err(err) => return Err(DriveError::store(err)),
            }
            self.steps.push(Step::DropFolder(folder.clone()));
        }
        for (path, mut node) in moving {
            self.nodes.remove(&path);
            if path == from {
                node.gen += 1;
            }
            let dest = relocate_path(&path, &from, &to).expect("path is under from");
            self.nodes.insert(dest, node);
        }
        for pull in &mut self.pulls {
            if let Some(dest) = relocate_path(&pull.path, &from, &to) {
                let old = pull.path.clone();
                pull.path = dest.clone();
                self.steps.push(Step::Retarget {
                    from: old,
                    to: dest,
                });
            }
        }
        let gen = self.nodes.get(&to).map(|node| node.gen).unwrap_or(base + 1);
        Ok(self.ack(notice, gen, vec![Effect::Move { from, to }]))
    }

    fn restored(&mut self, store: &mut Store, notice: Notice) -> Result<Decision, DriveError> {
        let Notice::Restored { path, .. } = notice.clone() else {
            unreachable!()
        };
        let path = match check(&path) {
            Ok(path) => path,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        if self.nodes.contains_key(&path) || store.get(&path).map_err(DriveError::store)?.is_some()
        {
            return Ok(Decision::Rejected(Reject::Taken));
        }
        let item = store
            .trash()
            .iter()
            .rev()
            .find(|item| item.path == path)
            .cloned();
        let Some(item) = item else {
            return Ok(Decision::Rejected(Reject::Missing));
        };
        let created = match self.missing_parents(&path) {
            Ok(created) => created,
            Err(reason) => return Ok(Decision::Rejected(reason)),
        };
        store.restore(&path).map_err(DriveError::store)?;
        for parent in &created {
            self.nodes
                .insert(parent.clone(), Node::folder(1, item.writer));
            self.steps.push(Step::MakeFolder(parent.clone()));
        }
        self.nodes.insert(
            path.clone(),
            file_node(1, item.writer, item.hash, item.size, Body::Present),
        );
        self.steps.push(Step::Restore(path.clone()));
        let mut effects: Vec<Effect> = created.into_iter().map(Effect::Folder).collect();
        effects.push(file_effect(&path, item.hash, item.size));
        Ok(self.ack(notice, 1, effects))
    }

    /// Parent folders that are not in the map yet, shortest first.
    /// A parent that is a file is `NotAFolder`.
    fn missing_parents(&self, path: &str) -> Result<Vec<String>, Reject> {
        let mut parents = Vec::new();
        let mut rest = path;
        while let Some((parent, _)) = rest.rsplit_once('/') {
            parents.push(parent.to_string());
            rest = parent;
        }
        parents.reverse();
        let mut created = Vec::new();
        for parent in parents {
            match self.nodes.get(&parent) {
                Some(node) if node.is_folder() => {}
                Some(_) => return Err(Reject::NotAFolder),
                None => created.push(parent),
            }
        }
        Ok(created)
    }

    fn require_parent(&self, path: &str) -> Result<(), Reject> {
        let Some((parent, _)) = path.rsplit_once('/') else {
            return Ok(());
        };
        match self.nodes.get(parent) {
            Some(node) if node.is_folder() => Ok(()),
            Some(_) => Err(Reject::NotAFolder),
            None => Err(Reject::MissingParent),
        }
    }

    fn ask(&mut self, path: String, hash: [u8; 32], size: u64, device: [u8; 16]) {
        self.steps.push(Step::Ask {
            path: path.clone(),
            hash,
            device,
        });
        self.pulls.push(Pull {
            path,
            hash,
            size,
            device,
        });
    }

    fn cancel_ask(&mut self, path: &str) {
        if self.pulls.iter().any(|pull| pull.path == path) {
            self.steps.push(Step::CancelAsk(path.to_string()));
        }
        self.pulls.retain(|pull| pull.path != path);
    }

    fn ensure_parent_folders(&mut self, store: &mut Store, path: &str) -> Result<(), DriveError> {
        let Some((parent, _)) = path.rsplit_once('/') else {
            return Ok(());
        };
        self.ensure_parent_folders(store, parent)?;
        let Some(node) = self.nodes.get(parent) else {
            return Ok(());
        };
        if !node.is_folder() {
            return Ok(());
        }
        if store.get(parent).map_err(DriveError::store)?.is_some() {
            return Ok(());
        }
        let device = node.device;
        store.mkdir(parent, &device).map_err(DriveError::store)?;
        self.steps.push(Step::MakeFolder(parent.to_string()));
        Ok(())
    }

    fn items(&self) -> BTreeMap<String, Item> {
        self.nodes
            .iter()
            .map(|(path, node)| (path.clone(), node.item()))
            .collect()
    }

    fn revise(&mut self, effects: Vec<Effect>) {
        self.next_rev += 1;
        let rev = self.next_rev;
        if !effects.is_empty() {
            self.log.push(Op { rev, effects });
        }
    }

    fn ack(&mut self, notice: Notice, gen: u64, effects: Vec<Effect>) -> Decision {
        self.revise(effects);
        let decision = Decision::Applied {
            rev: self.next_rev,
            gen,
        };
        self.seen.insert(notice.id(), (notice, decision.clone()));
        decision
    }
}

impl Default for Drive {
    fn default() -> Self {
        Self::new()
    }
}

/// Notices for the difference between two snapshots the watcher actually took.
///
/// `before` is the previous snapshot, not an empty tree from process start.
/// `gen` is the generation the client last saw accepted for each path.
pub fn plan_notices(
    before: &BTreeMap<String, Item>,
    after: &BTreeMap<String, Item>,
    gen: &BTreeMap<String, u64>,
    device: [u8; 16],
    mut next_id: u64,
) -> Vec<Notice> {
    let diff = split_diff(before, after);
    let paired = pair_trees(diff.removed, diff.added);
    let mut planned = Vec::new();
    for (from, to) in paired.moves {
        planned.push(Planned::Moved {
            from: from.clone(),
            to,
            base: generation(gen, &from),
        });
    }
    for (path, item) in &paired.dest {
        match item {
            Item::Folder => planned.push(Planned::FolderAdded(path.clone())),
            Item::File { size, hash } => planned.push(Planned::FileAdded {
                path: path.clone(),
                size: *size,
                hash: *hash,
            }),
        }
    }
    for (path, size, hash) in diff.changed {
        let base = generation(gen, &path);
        planned.push(Planned::FileChanged {
            path,
            size,
            hash,
            base,
        });
    }
    let mut removed_folders = Vec::new();
    let mut removed_files = Vec::new();
    for (path, item) in &paired.source {
        match item {
            Item::Folder => removed_folders.push(path.clone()),
            Item::File { .. } => removed_files.push(path.clone()),
        }
    }
    for path in &removed_folders {
        if parent_key(&paired.source, path).is_some() {
            continue;
        }
        planned.push(Planned::FolderRemoved {
            path: path.clone(),
            base: generation(gen, path),
        });
    }
    for path in &removed_files {
        if parent_key(&paired.source, path).is_some_and(|parent| paired.source.contains_key(parent))
        {
            continue;
        }
        planned.push(Planned::FileRemoved {
            path: path.clone(),
            base: generation(gen, path),
        });
    }
    let mut shadow = before.clone();
    let mut left = planned;
    let mut ordered = Vec::new();
    while !left.is_empty() {
        let Some(index) = next_ready(&left, &shadow) else {
            break;
        };
        let op = left.remove(index);
        apply_planned(&mut shadow, &op);
        ordered.push(op);
    }
    ordered
        .into_iter()
        .map(|op| {
            let id = next_id;
            next_id += 1;
            op.notice(id, device)
        })
        .collect()
}

fn generation(gen: &BTreeMap<String, u64>, path: &str) -> u64 {
    gen.get(path).copied().unwrap_or(0)
}

enum Planned {
    FolderAdded(String),
    FileAdded {
        path: String,
        size: u64,
        hash: [u8; 32],
    },
    FileChanged {
        path: String,
        size: u64,
        hash: [u8; 32],
        base: u64,
    },
    FileRemoved {
        path: String,
        base: u64,
    },
    FolderRemoved {
        path: String,
        base: u64,
    },
    Moved {
        from: String,
        to: String,
        base: u64,
    },
}

impl Planned {
    fn notice(self, id: u64, device: [u8; 16]) -> Notice {
        match self {
            Planned::FolderAdded(path) => Notice::FolderAdded { id, path, device },
            Planned::FileAdded { path, size, hash } => Notice::FileAdded {
                id,
                path,
                size,
                hash,
                device,
            },
            Planned::FileChanged {
                path,
                size,
                hash,
                base,
            } => Notice::FileChanged {
                id,
                path,
                size,
                hash,
                device,
                base,
            },
            Planned::FileRemoved { path, base } => Notice::FileRemoved { id, path, base },
            Planned::FolderRemoved { path, base } => Notice::FolderRemoved { id, path, base },
            Planned::Moved { from, to, base } => Notice::Moved { id, from, to, base },
        }
    }

    fn rank(&self) -> (u8, String) {
        match self {
            Planned::FolderAdded(path) => (0, path.clone()),
            Planned::FileAdded { path, .. } => (1, path.clone()),
            Planned::Moved { from, to, .. } => (2, format!("{from}\0{to}")),
            Planned::FileChanged { path, .. } => (3, path.clone()),
            Planned::FileRemoved { path, .. } => (4, path.clone()),
            Planned::FolderRemoved { path, .. } => (5, path.clone()),
        }
    }
}

fn next_ready(ops: &[Planned], shadow: &BTreeMap<String, Item>) -> Option<usize> {
    let mut best: Option<(usize, (u8, String))> = None;
    for (index, op) in ops.iter().enumerate() {
        if !planned_ready(op, shadow) {
            continue;
        }
        let rank = op.rank();
        if best.as_ref().is_none_or(|(_, other)| rank < *other) {
            best = Some((index, rank));
        }
    }
    best.map(|(index, _)| index)
}

fn planned_ready(op: &Planned, tree: &BTreeMap<String, Item>) -> bool {
    match op {
        Planned::FolderAdded(path) => !tree.contains_key(path) && parent_is_folder(tree, path),
        Planned::FileAdded { path, .. } => !tree.contains_key(path) && parent_is_folder(tree, path),
        Planned::FileChanged { path, .. } => matches!(tree.get(path), Some(Item::File { .. })),
        Planned::FileRemoved { path, .. } => matches!(tree.get(path), Some(Item::File { .. })),
        Planned::FolderRemoved { path, .. } => matches!(tree.get(path), Some(Item::Folder)),
        Planned::Moved { from, to, .. } => move_ready(tree, from, to),
    }
}

fn move_ready(tree: &BTreeMap<String, Item>, from: &str, to: &str) -> bool {
    if !tree.contains_key(from) || within(to, from) || !parent_is_folder(tree, to) {
        return false;
    }
    tree.keys()
        .filter(|path| within(path, from))
        .all(|path| relocate_path(path, from, to).is_some_and(|dest| !tree.contains_key(&dest)))
}

fn apply_planned(tree: &mut BTreeMap<String, Item>, op: &Planned) {
    match op {
        Planned::FolderAdded(path) => {
            tree.insert(path.clone(), Item::Folder);
        }
        Planned::FileAdded { path, size, hash } => {
            tree.insert(
                path.clone(),
                Item::File {
                    size: *size,
                    hash: *hash,
                },
            );
        }
        Planned::FileChanged {
            path, size, hash, ..
        } => {
            tree.insert(
                path.clone(),
                Item::File {
                    size: *size,
                    hash: *hash,
                },
            );
        }
        Planned::FileRemoved { path, .. } | Planned::FolderRemoved { path, .. } => {
            drop_tree(tree, path);
        }
        Planned::Moved { from, to, .. } => relocate_tree(tree, from, to),
    }
}

struct Diff {
    removed: BTreeMap<String, Item>,
    added: BTreeMap<String, Item>,
    changed: Vec<(String, u64, [u8; 32])>,
}

fn split_diff(before: &BTreeMap<String, Item>, after: &BTreeMap<String, Item>) -> Diff {
    let mut removed = BTreeMap::new();
    let mut added = BTreeMap::new();
    let mut changed = Vec::new();
    for (path, item) in before {
        match after.get(path) {
            Some(other) if other == item => {}
            Some(Item::File { size, hash }) if matches!(item, Item::File { .. }) => {
                changed.push((path.clone(), *size, *hash));
            }
            Some(_) => {
                removed.insert(path.clone(), item.clone());
                if let Some(other) = after.get(path) {
                    added.insert(path.clone(), other.clone());
                }
            }
            None => {
                removed.insert(path.clone(), item.clone());
            }
        }
    }
    for (path, item) in after {
        if !before.contains_key(path) {
            added.insert(path.clone(), item.clone());
        }
    }
    Diff {
        removed,
        added,
        changed,
    }
}

struct Paired {
    moves: Vec<(String, String)>,
    source: BTreeMap<String, Item>,
    dest: BTreeMap<String, Item>,
}

fn pair_trees(mut source: BTreeMap<String, Item>, mut dest: BTreeMap<String, Item>) -> Paired {
    let mut moves = Vec::new();
    let tops: Vec<String> = source
        .iter()
        .filter(|(path, item)| matches!(item, Item::Folder) && parent_key(&source, path).is_none())
        .map(|(path, _)| path.clone())
        .collect();
    let folders: Vec<String> = dest
        .iter()
        .filter(|(_, item)| matches!(item, Item::Folder))
        .map(|(path, _)| path.clone())
        .collect();
    let mut pairs = Vec::new();
    for from in &tops {
        let hits: Vec<String> = folders
            .iter()
            .filter(|to| tree_eq(&source, &dest, from, to))
            .cloned()
            .collect();
        if hits.len() == 1 {
            pairs.push((from.clone(), hits[0].clone()));
        }
    }
    let mut used = HashMap::<String, usize>::new();
    for (_, to) in &pairs {
        *used.entry(to.clone()).or_insert(0) += 1;
    }
    pairs.retain(|(_, to)| used.get(to).copied() == Some(1));
    for (from, to) in pairs {
        drop_tree(&mut source, &from);
        drop_tree(&mut dest, &to);
        moves.push((from, to));
    }
    let file_moves = unique_file_moves(&source, &dest);
    for (from, to) in file_moves {
        source.remove(&from);
        dest.remove(&to);
        moves.push((from, to));
    }
    Paired {
        moves,
        source,
        dest,
    }
}

fn unique_file_moves(
    source: &BTreeMap<String, Item>,
    dest: &BTreeMap<String, Item>,
) -> Vec<(String, String)> {
    let mut from_hash: HashMap<([u8; 32], u64), Vec<String>> = HashMap::new();
    let mut to_hash: HashMap<([u8; 32], u64), Vec<String>> = HashMap::new();
    for (path, item) in source {
        if let Item::File { hash, size } = item {
            from_hash
                .entry((*hash, *size))
                .or_default()
                .push(path.clone());
        }
    }
    for (path, item) in dest {
        if let Item::File { hash, size } = item {
            to_hash
                .entry((*hash, *size))
                .or_default()
                .push(path.clone());
        }
    }
    let mut moves = Vec::new();
    for (key, froms) in &from_hash {
        let Some(tos) = to_hash.get(key) else {
            continue;
        };
        if froms.len() == 1 && tos.len() == 1 {
            moves.push((froms[0].clone(), tos[0].clone()));
        }
    }
    moves.sort();
    moves
}

fn tree_eq(
    source: &BTreeMap<String, Item>,
    dest: &BTreeMap<String, Item>,
    from: &str,
    to: &str,
) -> bool {
    descendants(source, from) == descendants(dest, to)
}

fn descendants(tree: &BTreeMap<String, Item>, root: &str) -> BTreeMap<String, Item> {
    let prefix = format!("{root}/");
    tree.iter()
        .filter_map(|(path, item)| {
            path.strip_prefix(&prefix)
                .map(|rest| (rest.to_string(), item.clone()))
        })
        .collect()
}

fn collapse_deletes(tree: &BTreeMap<String, Item>) -> Vec<Effect> {
    let mut paths: Vec<String> = tree.keys().cloned().collect();
    paths.retain(|path| {
        !tree
            .keys()
            .any(|other| path != other && within(path, other))
    });
    paths.sort();
    paths.into_iter().map(Effect::Delete).collect()
}

fn creates_of(tree: &BTreeMap<String, Item>) -> Vec<Effect> {
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for (path, item) in tree {
        match item {
            Item::Folder => folders.push(Effect::Folder(path.clone())),
            Item::File { hash, size } => files.push(Effect::File {
                path: path.clone(),
                hash: *hash,
                size: *size,
            }),
        }
    }
    folders.extend(files);
    folders
}

fn effect_of(path: &str, item: &Item) -> Effect {
    match item {
        Item::Folder => Effect::Folder(path.to_string()),
        Item::File { hash, size } => Effect::File {
            path: path.to_string(),
            hash: *hash,
            size: *size,
        },
    }
}

fn file_effect(path: &str, hash: [u8; 32], size: u64) -> Effect {
    Effect::File {
        path: path.to_string(),
        hash,
        size,
    }
}

fn file_node(gen: u64, device: [u8; 16], hash: [u8; 32], size: u64, body: Body) -> Node {
    Node {
        gen,
        device,
        kind: Kind::File { hash, size, body },
    }
}

fn parent_is_folder(tree: &BTreeMap<String, Item>, path: &str) -> bool {
    match path.rsplit_once('/') {
        None => true,
        Some((parent, _)) => matches!(tree.get(parent), Some(Item::Folder)),
    }
}

fn parent_key<'a>(tree: &'a BTreeMap<String, Item>, path: &'a str) -> Option<&'a str> {
    let (parent, _) = path.rsplit_once('/')?;
    tree.contains_key(parent).then_some(parent)
}

fn within(path: &str, root: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

fn relocate_path(path: &str, from: &str, to: &str) -> Option<String> {
    if path == from {
        return Some(to.to_string());
    }
    let prefix = format!("{from}/");
    path.strip_prefix(&prefix)
        .map(|rest| format!("{to}/{rest}"))
}

fn drop_tree(tree: &mut BTreeMap<String, Item>, root: &str) {
    tree.retain(|path, _| !within(path, root));
}

fn relocate_tree(tree: &mut BTreeMap<String, Item>, from: &str, to: &str) {
    let keys: Vec<String> = tree
        .keys()
        .filter(|path| within(path, from))
        .cloned()
        .collect();
    let mut moving = Vec::new();
    for key in keys {
        let Some(item) = tree.remove(&key) else {
            continue;
        };
        let Some(dest) = relocate_path(&key, from, to) else {
            continue;
        };
        moving.push((dest, item));
    }
    for (dest, item) in moving {
        tree.insert(dest, item);
    }
}

fn check(path: &str) -> Result<String, Reject> {
    store::check_path(path).map_err(|_| Reject::BadPath)
}

fn trash_file(store: &mut Store, path: &str) -> Result<(), DriveError> {
    match store.trash_file(path, store::now_ms()) {
        Ok(()) | Err(StoreError::Missing) => Ok(()),
        Err(err) => Err(DriveError::store(err)),
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let hashed = Sha256::digest(bytes);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&hashed);
    hash
}

fn empty_hash() -> [u8; 32] {
    digest(b"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const DEV: [u8; 16] = [4u8; 16];
    const OTHER: [u8; 16] = [9u8; 16];

    fn scratch() -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pnet-drive-actions-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn open() -> (std::path::PathBuf, Store, Drive) {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        (dir, store, Drive::new())
    }

    fn accept(drive: &mut Drive, store: &mut Store, notice: Notice) -> (u64, u64) {
        match drive.submit(store, notice).unwrap() {
            Decision::Applied { rev, gen } => (rev, gen),
            Decision::Rejected(reason) => panic!("rejected {reason:?}"),
        }
    }

    fn summary(notice: &Notice) -> String {
        match notice {
            Notice::FileAdded { path, .. } => format!("add {path}"),
            Notice::FileChanged { path, .. } => format!("edit {path}"),
            Notice::FileRemoved { path, .. } => format!("rm {path}"),
            Notice::FolderAdded { path, .. } => format!("mkdir {path}"),
            Notice::FolderRemoved { path, .. } => format!("rmdir {path}"),
            Notice::Moved { from, to, .. } => format!("mv {from} {to}"),
            Notice::Restored { path, .. } => format!("restore {path}"),
        }
    }

    fn watch(before: &[(&str, Item)], after: &[(&str, Item)]) -> Vec<String> {
        let before = listing(before);
        let after = listing(after);
        let gen = before.keys().map(|path| (path.clone(), 1u64)).collect();
        plan_notices(&before, &after, &gen, DEV, 1)
            .iter()
            .map(summary)
            .collect()
    }

    fn listing(entries: &[(&str, Item)]) -> BTreeMap<String, Item> {
        entries
            .iter()
            .map(|(path, item)| ((*path).to_string(), item.clone()))
            .collect()
    }

    fn file(bytes: &[u8]) -> Item {
        Item::File {
            size: bytes.len() as u64,
            hash: digest(bytes),
        }
    }

    #[test]
    fn file_added_asks_the_origin_unless_the_bytes_are_already_stored() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        let hash = digest(b"hello");
        let added = Notice::FileAdded {
            id: 2,
            path: "notes/a.txt".into(),
            size: 5,
            hash,
            device: DEV,
        };
        let (rev, gen) = accept(&mut drive, &mut store, added.clone());
        assert_eq!((rev, gen), (2, 1));
        assert!(matches!(
            drive.get("notes/a.txt").unwrap().kind,
            Kind::File { body: Body::Wanted, hash: got, .. } if got == hash
        ));
        assert!(store.get("notes/a.txt").unwrap().is_none());
        assert_eq!(
            drive.steps(),
            &[Step::Ask {
                path: "notes/a.txt".into(),
                hash,
                device: DEV,
            }]
        );
        assert_eq!(drive.pulls().len(), 1);
        accept(&mut drive, &mut store, added);
        assert_eq!(drive.pulls().len(), 1);
        assert!(drive.steps().is_empty());
        drive
            .supply(&mut store, DEV, "notes/a.txt", b"hello")
            .unwrap();
        assert_eq!(store.read_file("notes/a.txt").unwrap(), b"hello");
        assert!(drive.pulls().is_empty());
        assert!(matches!(
            drive.get("notes/a.txt").unwrap().kind,
            Kind::File {
                body: Body::Present,
                ..
            }
        ));

        let copy = Notice::FileAdded {
            id: 3,
            path: "notes/b.txt".into(),
            size: 5,
            hash,
            device: DEV,
        };
        accept(&mut drive, &mut store, copy);
        assert!(drive.pulls().is_empty());
        assert_eq!(
            drive.steps(),
            &[Step::Store {
                path: "notes/b.txt".into(),
                hash,
            }]
        );
        assert_eq!(store.read_file("notes/b.txt").unwrap(), b"hello");
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileAdded {
                        id: 4,
                        path: "../x".into(),
                        size: 1,
                        hash,
                        device: DEV,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::BadPath)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileAdded {
                        id: 5,
                        path: "notes/c.txt".into(),
                        size: MAX_FILE + 1,
                        hash,
                        device: DEV,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::TooBig)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_changed_replaces_the_hash_and_does_not_trash_the_old_one() {
        let (dir, mut store, mut drive) = open();
        let old = digest(b"one");
        let new = digest(b"two");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 1,
                path: "a.txt".into(),
                size: 3,
                hash: old,
                device: DEV,
            },
        );
        drive.supply(&mut store, DEV, "a.txt", b"one").unwrap();
        accept(
            &mut drive,
            &mut store,
            Notice::FileChanged {
                id: 2,
                path: "a.txt".into(),
                size: 3,
                hash: new,
                device: DEV,
                base: 1,
            },
        );
        assert_eq!(store.read_file("a.txt").unwrap(), b"one");
        assert!(store.trash().is_empty());
        assert_eq!(
            drive.steps(),
            &[Step::Ask {
                path: "a.txt".into(),
                hash: new,
                device: DEV,
            }]
        );
        assert_eq!(drive.get("a.txt").unwrap().gen, 2);
        let mut have = BTreeMap::new();
        have.insert("a.txt".into(), Item::File { size: 3, hash: old });
        assert_eq!(
            drive.instructions(&have),
            vec![Effect::File {
                path: "a.txt".into(),
                hash: new,
                size: 3,
            }]
        );
        drive.supply(&mut store, DEV, "a.txt", b"two").unwrap();
        assert_eq!(store.read_file("a.txt").unwrap(), b"two");
        assert!(store.trash().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_drops_a_missing_file_and_keeps_bytes_a_change_did_not_replace() {
        let (dir, mut store, mut drive) = open();
        let missing = digest(b"gone");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 1,
                path: "new.txt".into(),
                size: 4,
                hash: missing,
                device: DEV,
            },
        );
        let rev = drive.rev();
        drive
            .unavailable(&store, OTHER, "new.txt", 4, missing)
            .unwrap();
        assert_eq!(drive.rev(), rev);
        assert_eq!(drive.pulls().len(), 1);
        drive
            .unavailable(&store, DEV, "new.txt", 4, digest(b"other"))
            .unwrap();
        assert_eq!(drive.rev(), rev);
        assert!(drive.get("new.txt").is_some());
        drive
            .unavailable(&store, DEV, "new.txt", 4, missing)
            .unwrap();
        assert!(drive.get("new.txt").is_none());
        assert!(drive.pulls().is_empty());
        assert!(store.get("new.txt").unwrap().is_none());
        assert_eq!(drive.since(rev), vec![Effect::Delete("new.txt".into())]);
        let again = drive.rev();
        drive
            .unavailable(&store, DEV, "new.txt", 4, missing)
            .unwrap();
        assert_eq!(drive.rev(), again);

        let old = digest(b"one");
        let new = digest(b"two");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 2,
                path: "a.txt".into(),
                size: 3,
                hash: old,
                device: DEV,
            },
        );
        drive.supply(&mut store, DEV, "a.txt", b"one").unwrap();
        let (_, gen) = accept(
            &mut drive,
            &mut store,
            Notice::FileChanged {
                id: 3,
                path: "a.txt".into(),
                size: 3,
                hash: new,
                device: DEV,
                base: 1,
            },
        );
        assert_eq!(gen, 2);
        let during = drive.rev();
        drive.unavailable(&store, DEV, "a.txt", 3, old).unwrap();
        assert_eq!(drive.rev(), during);
        assert_eq!(drive.pulls().len(), 1);
        assert!(matches!(
            drive.get("a.txt").unwrap().kind,
            Kind::File {
                hash,
                body: Body::Wanted,
                ..
            } if hash == new
        ));
        drive.unavailable(&store, DEV, "a.txt", 3, new).unwrap();
        assert!(drive.pulls().is_empty());
        assert_eq!(drive.get("a.txt").unwrap().gen, 2);
        assert!(matches!(
            drive.get("a.txt").unwrap().kind,
            Kind::File {
                hash,
                size: 3,
                body: Body::Present,
            } if hash == old
        ));
        assert_eq!(store.read_file("a.txt").unwrap(), b"one");
        accept(
            &mut drive,
            &mut store,
            Notice::FileRemoved {
                id: 4,
                path: "a.txt".into(),
                base: 2,
            },
        );
        assert!(drive.get("a.txt").is_none());
        assert_eq!(store.trash()[0].path, "a.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_removed_trashes_a_stored_file_and_cancels_a_pull() {
        let (dir, mut store, mut drive) = open();
        let hash = digest(b"keep");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 1,
                path: "a.txt".into(),
                size: 4,
                hash,
                device: DEV,
            },
        );
        drive.supply(&mut store, DEV, "a.txt", b"keep").unwrap();
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 2,
                path: "b.txt".into(),
                size: 4,
                hash: digest(b"wait"),
                device: DEV,
            },
        );
        assert_eq!(drive.pulls().len(), 1);
        accept(
            &mut drive,
            &mut store,
            Notice::FileRemoved {
                id: 3,
                path: "a.txt".into(),
                base: 1,
            },
        );
        assert_eq!(drive.steps(), &[Step::Trash("a.txt".into())]);
        assert!(store.get("a.txt").unwrap().is_none());
        assert_eq!(store.trash().len(), 1);
        assert_eq!(store.trash()[0].path, "a.txt");
        accept(
            &mut drive,
            &mut store,
            Notice::FileRemoved {
                id: 4,
                path: "b.txt".into(),
                base: 1,
            },
        );
        assert_eq!(drive.steps(), &[Step::CancelAsk("b.txt".into())]);
        assert!(drive.pulls().is_empty());
        assert_eq!(store.trash().len(), 1);
        assert!(drive.get("b.txt").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_added_is_a_folder_with_no_bytes() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        assert_eq!(drive.steps(), &[Step::MakeFolder("notes".into())]);
        assert!(drive.pulls().is_empty());
        assert!(matches!(
            store.get("notes").unwrap().unwrap().kind,
            store::Kind::Folder
        ));
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 2,
                path: "notes".into(),
                device: DEV,
            },
        );
        assert!(drive.steps().is_empty());
        assert_eq!(drive.since(0), vec![Effect::Folder("notes".into())]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_removed_drops_the_tree_and_a_listing_cannot_bring_it_back() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 2,
                path: "notes/sub".into(),
                device: DEV,
            },
        );
        let hello = digest(b"hello");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 3,
                path: "notes/a.txt".into(),
                size: 5,
                hash: hello,
                device: DEV,
            },
        );
        drive
            .supply(&mut store, DEV, "notes/a.txt", b"hello")
            .unwrap();
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 4,
                path: "notes/sub/b.txt".into(),
                size: 3,
                hash: digest(b"xyz"),
                device: DEV,
            },
        );
        let before = listing(&[
            ("notes", Item::Folder),
            ("notes/sub", Item::Folder),
            ("notes/a.txt", file(b"hello")),
            ("notes/sub/b.txt", file(b"xyz")),
        ]);
        let gen = before.keys().map(|path| (path.clone(), 1u64)).collect();
        let notices = plan_notices(&before, &BTreeMap::new(), &gen, DEV, 10);
        assert_eq!(
            notices.iter().map(summary).collect::<Vec<_>>(),
            vec!["rmdir notes".to_string()]
        );
        accept(&mut drive, &mut store, notices[0].clone());
        assert_eq!(
            drive.steps(),
            &[
                Step::CancelAsk("notes/sub/b.txt".into()),
                Step::Trash("notes/a.txt".into()),
                Step::DropFolder("notes/sub".into()),
                Step::DropFolder("notes".into()),
            ]
        );
        assert!(drive.get("notes").is_none());
        assert!(drive.get("notes/a.txt").is_none());
        assert!(drive.get("notes/sub/b.txt").is_none());
        assert!(drive.pulls().is_empty());
        assert!(store.get("notes").unwrap().is_none());
        assert!(store.get("notes/a.txt").unwrap().is_none());
        assert_eq!(store.trash().len(), 1);
        assert_eq!(store.trash()[0].path, "notes/a.txt");
        let mut have = before.clone();
        assert_eq!(
            drive.instructions(&have),
            vec![Effect::Delete("notes".into())]
        );
        have.insert("notes/a.txt".into(), file(b"hello"));
        assert!(drive.get("notes").is_none());
        assert_eq!(store.trash().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moved_file_keeps_the_bytes_and_bumps_the_generation() {
        let (dir, mut store, mut drive) = open();
        let hash = digest(b"hello");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 1,
                path: "a.txt".into(),
                size: 5,
                hash,
                device: DEV,
            },
        );
        drive.supply(&mut store, DEV, "a.txt", b"hello").unwrap();
        let (rev, gen) = accept(
            &mut drive,
            &mut store,
            Notice::Moved {
                id: 2,
                from: "a.txt".into(),
                to: "b.txt".into(),
                base: 1,
            },
        );
        assert_eq!(gen, 2);
        assert!(drive.pulls().is_empty());
        assert!(store.trash().is_empty());
        assert!(store.get("a.txt").unwrap().is_none());
        assert_eq!(store.read_file("b.txt").unwrap(), b"hello");
        assert!(drive.get("a.txt").is_none());
        assert_eq!(drive.get("b.txt").unwrap().gen, 2);
        assert!(drive.steps().iter().any(|step| matches!(
            step,
            Step::MoveFile { from, to } if from == "a.txt" && to == "b.txt"
        )));
        assert_eq!(
            drive.since(rev - 1),
            vec![Effect::Move {
                from: "a.txt".into(),
                to: "b.txt".into(),
            }]
        );
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileChanged {
                        id: 3,
                        path: "a.txt".into(),
                        size: 3,
                        hash: digest(b"new"),
                        device: DEV,
                        base: 1,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Missing)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileChanged {
                        id: 4,
                        path: "b.txt".into(),
                        size: 3,
                        hash: digest(b"new"),
                        device: DEV,
                        base: 1,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Stale)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moved_folder_rewrites_the_tree_and_the_pull_follows() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 2,
                path: "notes/sub".into(),
                device: DEV,
            },
        );
        let hello = digest(b"hello");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 3,
                path: "notes/a.txt".into(),
                size: 5,
                hash: hello,
                device: DEV,
            },
        );
        drive
            .supply(&mut store, DEV, "notes/a.txt", b"hello")
            .unwrap();
        let waiting = digest(b"xyz");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 4,
                path: "notes/sub/b.txt".into(),
                size: 3,
                hash: waiting,
                device: DEV,
            },
        );
        accept(
            &mut drive,
            &mut store,
            Notice::Moved {
                id: 5,
                from: "notes".into(),
                to: "box".into(),
                base: 1,
            },
        );
        assert_eq!(drive.pulls().len(), 1);
        assert_eq!(drive.pulls()[0].path, "box/sub/b.txt");
        assert_eq!(drive.pulls()[0].hash, waiting);
        assert!(store.trash().is_empty());
        assert_eq!(store.read_file("box/a.txt").unwrap(), b"hello");
        assert!(store.get("notes").unwrap().is_none());
        assert!(drive.get("notes").is_none());
        assert_eq!(drive.get("box").unwrap().gen, 2);
        assert_eq!(drive.get("box/a.txt").unwrap().gen, 1);
        assert!(drive.steps().iter().any(|step| matches!(
            step,
            Step::Retarget { from, to } if from == "notes/sub/b.txt" && to == "box/sub/b.txt"
        )));
        let have = listing(&[
            ("notes", Item::Folder),
            ("notes/sub", Item::Folder),
            ("notes/a.txt", file(b"hello")),
            ("notes/sub/b.txt", file(b"xyz")),
        ]);
        assert_eq!(
            drive.instructions(&have),
            vec![Effect::Move {
                from: "notes".into(),
                to: "box".into(),
            }]
        );
        drive
            .supply(&mut store, OTHER, "box/sub/b.txt", b"xyz")
            .unwrap_err();
        drive
            .supply(&mut store, DEV, "box/sub/b.txt", b"xyz")
            .unwrap();
        assert_eq!(store.read_file("box/sub/b.txt").unwrap(), b"xyz");
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileChanged {
                        id: 6,
                        path: "box/a.txt".into(),
                        size: 1,
                        hash: digest(b"z"),
                        device: DEV,
                        base: 0,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Stale)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_move_onto_a_taken_path_or_into_itself_is_rejected() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 2,
                path: "other".into(),
                device: DEV,
            },
        );
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::Moved {
                        id: 3,
                        from: "notes".into(),
                        to: "other".into(),
                        base: 1,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Taken)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::Moved {
                        id: 4,
                        from: "notes".into(),
                        to: "notes/sub".into(),
                        base: 1,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::IntoSelf)
        ));
        assert!(drive.get("notes").is_some());
        assert!(store.get("notes").unwrap().is_some());
        assert!(drive.steps().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_notice_is_rejected() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        let hash = digest(b"hello");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 2,
                path: "notes/a.txt".into(),
                size: 5,
                hash,
                device: DEV,
            },
        );
        drive
            .supply(&mut store, DEV, "notes/a.txt", b"hello")
            .unwrap();
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileChanged {
                        id: 3,
                        path: "notes/a.txt".into(),
                        size: 1,
                        hash: digest(b"x"),
                        device: DEV,
                        base: 4,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Stale)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileRemoved {
                        id: 4,
                        path: "notes/a.txt".into(),
                        base: 4,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Stale)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FolderRemoved {
                        id: 5,
                        path: "notes".into(),
                        base: 4,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Stale)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::Moved {
                        id: 6,
                        from: "notes".into(),
                        to: "box".into(),
                        base: 4,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Stale)
        ));
        assert_eq!(store.read_file("notes/a.txt").unwrap(), b"hello");
        assert!(drive.get("notes").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restored_file_comes_back_from_trash_without_a_pull() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        let hash = digest(b"one");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 2,
                path: "notes/a.txt".into(),
                size: 3,
                hash,
                device: DEV,
            },
        );
        drive
            .supply(&mut store, DEV, "notes/a.txt", b"one")
            .unwrap();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderRemoved {
                id: 3,
                path: "notes".into(),
                base: 1,
            },
        );
        assert!(drive.pulls().is_empty());
        accept(
            &mut drive,
            &mut store,
            Notice::Restored {
                id: 4,
                path: "notes/a.txt".into(),
            },
        );
        assert!(drive.pulls().is_empty());
        assert!(drive
            .steps()
            .iter()
            .any(|step| matches!(step, Step::Restore(path) if path == "notes/a.txt")));
        assert_eq!(store.read_file("notes/a.txt").unwrap(), b"one");
        assert!(store.trash().is_empty());
        assert!(drive.get("notes").unwrap().is_folder());
        accept(
            &mut drive,
            &mut store,
            Notice::FileRemoved {
                id: 5,
                path: "notes/a.txt".into(),
                base: 1,
            },
        );
        let again = digest(b"two!");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 6,
                path: "notes/a.txt".into(),
                size: 4,
                hash: again,
                device: DEV,
            },
        );
        drive
            .supply(&mut store, DEV, "notes/a.txt", b"two!")
            .unwrap();
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::Restored {
                        id: 7,
                        path: "notes/a.txt".into(),
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Taken)
        ));
        assert_eq!(store.read_file("notes/a.txt").unwrap(), b"two!");
        assert!(store
            .trash()
            .iter()
            .any(|item| item.path == "notes/a.txt" && item.hash == hash));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_needs_its_parent_folder() {
        let (dir, mut store, mut drive) = open();
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileAdded {
                        id: 1,
                        path: "notes/a.txt".into(),
                        size: 1,
                        hash: digest(b"a"),
                        device: DEV,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::MissingParent)
        ));
        assert!(drive.get("notes/a.txt").is_none());
        assert!(drive.pulls().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_and_a_folder_cannot_share_a_path() {
        let (dir, mut store, mut drive) = open();
        accept(
            &mut drive,
            &mut store,
            Notice::FolderAdded {
                id: 1,
                path: "notes".into(),
                device: DEV,
            },
        );
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileAdded {
                        id: 2,
                        path: "notes".into(),
                        size: 1,
                        hash: digest(b"a"),
                        device: DEV,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::IsAFolder)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileRemoved {
                        id: 3,
                        path: "notes".into(),
                        base: 1,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::IsAFolder)
        ));
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 4,
                path: "a.txt".into(),
                size: 1,
                hash: digest(b"a"),
                device: DEV,
            },
        );
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FolderAdded {
                        id: 5,
                        path: "a.txt".into(),
                        device: DEV,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::NotAFolder)
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FolderRemoved {
                        id: 6,
                        path: "a.txt".into(),
                        base: 1,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::NotAFolder)
        ));
        assert!(drive.get("notes").unwrap().is_folder());
        assert!(!drive.get("a.txt").unwrap().is_folder());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_file_is_stored_without_asking() {
        let (dir, mut store, mut drive) = open();
        let hash = empty_hash();
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 1,
                path: "empty.txt".into(),
                size: 0,
                hash,
                device: DEV,
            },
        );
        assert!(drive.pulls().is_empty());
        assert_eq!(store.read_file("empty.txt").unwrap(), b"");
        assert!(matches!(
            drive.get("empty.txt").unwrap().kind,
            Kind::File {
                body: Body::Present,
                ..
            }
        ));
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileAdded {
                        id: 2,
                        path: "nope.txt".into(),
                        size: 0,
                        hash: [1u8; 32],
                        device: DEV,
                    }
                )
                .unwrap(),
            Decision::Rejected(Reject::Hash)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_server_stores_bytes_only_when_it_asked_for_them() {
        let (dir, mut store, mut drive) = open();
        let hash = digest(b"hello");
        accept(
            &mut drive,
            &mut store,
            Notice::FileAdded {
                id: 1,
                path: "a.txt".into(),
                size: 5,
                hash,
                device: DEV,
            },
        );
        assert!(matches!(
            drive.supply(&mut store, OTHER, "a.txt", b"hello"),
            Err(SupplyFail::Missing)
        ));
        assert!(matches!(
            drive.supply(&mut store, DEV, "other.txt", b"hello"),
            Err(SupplyFail::Missing)
        ));
        assert!(matches!(
            drive.supply(&mut store, DEV, "a.txt", b"nope!"),
            Err(SupplyFail::Hash)
        ));
        assert_eq!(drive.pulls().len(), 1);
        assert!(store.get("a.txt").unwrap().is_none());
        accept(
            &mut drive,
            &mut store,
            Notice::FileRemoved {
                id: 2,
                path: "a.txt".into(),
                base: 1,
            },
        );
        assert!(matches!(
            drive.supply(&mut store, DEV, "a.txt", b"hello"),
            Err(SupplyFail::Missing)
        ));
        assert!(store.get("a.txt").unwrap().is_none());
        assert!(store.trash().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_notices_turns_a_watched_diff_into_one_notice_per_action() {
        assert_eq!(
            watch(
                &[("notes", Item::Folder)],
                &[("notes", Item::Folder), ("notes/a.txt", file(b"hi"))]
            ),
            vec!["add notes/a.txt".to_string()],
            "a new file"
        );
        assert_eq!(
            watch(
                &[],
                &[("notes", Item::Folder), ("notes/a.txt", file(b"hi"))]
            ),
            vec!["mkdir notes".to_string(), "add notes/a.txt".to_string()],
            "a new folder and file"
        );
        assert_eq!(
            watch(&[("a.txt", file(b"one"))], &[("a.txt", file(b"two"))]),
            vec!["edit a.txt".to_string()],
            "an edit"
        );
        assert_eq!(
            watch(
                &[("notes", Item::Folder), ("notes/a.txt", file(b"hi"))],
                &[("notes", Item::Folder)]
            ),
            vec!["rm notes/a.txt".to_string()],
            "a deleted file"
        );
        assert_eq!(
            watch(
                &[
                    ("notes", Item::Folder),
                    ("notes/sub", Item::Folder),
                    ("notes/a.txt", file(b"hi"))
                ],
                &[]
            ),
            vec!["rmdir notes".to_string()],
            "a deleted folder"
        );
        assert_eq!(
            watch(&[("a.txt", file(b"hi"))], &[("b.txt", file(b"hi"))]),
            vec!["mv a.txt b.txt".to_string()],
            "a renamed file"
        );
        assert_eq!(
            watch(
                &[("notes", Item::Folder), ("notes/a.txt", file(b"hi"))],
                &[("box", Item::Folder), ("box/a.txt", file(b"hi"))]
            ),
            vec!["mv notes box".to_string()],
            "a renamed folder"
        );
        assert_eq!(
            watch(
                &[("notes", Item::Folder), ("notes/a.txt", file(b"hi"))],
                &[
                    ("archive", Item::Folder),
                    ("archive/notes", Item::Folder),
                    ("archive/notes/a.txt", file(b"hi")),
                ]
            ),
            vec![
                "mkdir archive".to_string(),
                "mv notes archive/notes".to_string()
            ],
            "a folder moved into a new parent"
        );
        assert_eq!(
            watch(
                &[("a.txt", file(b"hi"))],
                &[("a.txt", file(b"hi")), ("b.txt", file(b"hi"))]
            ),
            vec!["add b.txt".to_string()],
            "a copy keeps the original"
        );
        assert_eq!(
            watch(
                &[("a.txt", file(b"hi")), ("b.txt", file(b"hi"))],
                &[("c.txt", file(b"hi"))]
            ),
            vec![
                "add c.txt".to_string(),
                "rm a.txt".to_string(),
                "rm b.txt".to_string(),
            ],
            "two files with one hash are not a move"
        );
    }
}
