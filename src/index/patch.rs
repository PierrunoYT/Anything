//! Live updates: applies the changes the drive watcher reports (`crate::watch`) to a
//! [`VolumeIndex`] in place, so it stays current between scans without being rebuilt.
//!
//! A change only names a path. Each one is reconciled with what the disk holds at that path now,
//! so changes may arrive late, twice or out of order, including those made while the scan that
//! built the index was running: applying them again does nothing.
//!
//! Paths are resolved one component at a time by binary search in the name order, which lists
//! equal names by folder, so a lookup costs the same however many items share a name.
//!
//! Entries keep their ids. New entries get new slots, removed ones leave unused slots (parent
//! [`NONE`]) and their names stay in the arenas until the index is compacted. The four sort orders
//! are updated by taking the changed entries out and merging them back in, which costs a pass
//! over each order instead of a full sort.
//!
//! The tables this takes can be as large as the index, so they are allocated fallibly. Without
//! the memory for one the patch ends with [`OutOfMemory`] and leaves the index half-changed: the
//! caller drops it and applies the changes to another copy later.

use super::{
    ATTR_DIRECTORY, ATTR_REPARSE_POINT, Entry, NONE, NoRoom, VolumeBuilder, VolumeIndex, ancestors, by_name_order, directory_ranks,
    lower_key, par_sort_by, store_name, valid_name,
};
use crate::memory::{OutOfMemory, try_filled, try_push, try_room};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

/// What the file system reports about one item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    /// Windows file attributes (`FILE_ATTRIBUTE_*`).
    pub attrs: u32,
    /// File size (ignored for folders).
    pub size: u64,
    /// Last write time as a Windows FILETIME.
    pub mtime: i64,
}

impl Meta {
    fn is_dir(&self) -> bool {
        self.attrs & ATTR_DIRECTORY != 0
    }
}

/// What the disk holds at a path now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stat {
    Found(Meta),
    Missing,
    /// It could not be checked (no access, for example): the index is left as it is.
    Unknown,
}

/// The file system the changes happened on. Paths are relative to the drive root, with `\`
/// between components (`Users\me\notes.txt`); the empty path is the root.
pub trait Disk {
    fn stat(&self, path: &str) -> Stat;
    /// The items in folder `path` that can be read, with their names. `None` when the folder
    /// cannot be listed (no access, for example), which says nothing about what is in it.
    fn list(&self, path: &str) -> Result<Option<Vec<(String, Meta)>>, OutOfMemory>;
}

/// One reported change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Something at this path was deleted or modified.
    Path(String),
    /// Something new stands at this path: it was created, or moved in from another folder. A
    /// folder moved in is reported alone, without its contents.
    Added(String),
    /// An item moved from one path to another on the same drive. Its contents moved with it.
    Renamed { from: String, to: String },
}

/// What [`VolumeIndex::apply`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// The index changed.
    pub changed: bool,
    /// Some change could not be stored (the drive ran out of entry ids or name space), or a change
    /// held back in [`Deferred`] was never resolved: only a new scan brings the index up to date.
    pub rescan: bool,
}

/// Changes whose folder was gone from the disk when they were checked. The folder was moved (its
/// rename, which may come in a later batch, checks them again at the new place) or deleted (its
/// own change removes them). They are kept from one [`VolumeIndex::apply`] to the next while the
/// index still has the folder; one still waiting after [`DEFERRED_BATCHES`] more batches asks for
/// a rescan.
#[derive(Clone, Debug, Default)]
pub struct Deferred {
    /// How each path waits. Keyed by the lowercase path, then the path as
    /// reported, so the changes below a renamed folder are one range of the map: looking through
    /// all of them for every rename took minutes when thousands of both came in one batch.
    paths: BTreeMap<(String, String), Waiting>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Waiting {
    /// Batches it has waited.
    batches: u8,
    /// It was reported as [`Change::Added`].
    added: bool,
}

impl Deferred {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// Batches a deferred change may wait for its folder's rename or deletion.
const DEFERRED_BATCHES: u8 = 2;

/// More changed entries than this re-sort the path order instead of merging into it.
const PATH_MERGE_LIMIT: usize = 10_000;
/// Unused slots and dead name bytes are reclaimed (the index rebuilt) once they make up half of
/// the index and are more than these.
const COMPACT_MIN_SLOTS: usize = if cfg!(test) { 8 } else { 1 << 16 };
const COMPACT_MIN_BYTES: usize = if cfg!(test) { 64 } else { 16 << 20 };

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split('\\').filter(|c| !c.is_empty())
}

/// The folder part and the last component of `path`; `None` for the root.
fn split_last(path: &str) -> Option<(String, &str)> {
    let parts: Vec<&str> = components(path).collect();
    let (name, parent) = parts.split_last()?;
    Some((parent.join("\\"), name))
}

fn walked_dir(attrs: u32) -> bool {
    attrs & ATTR_DIRECTORY != 0 && attrs & ATTR_REPARSE_POINT == 0
}

/// Whether `name` looks like the 8.3 name Windows makes for a long one (`LONGNA~1.TXT`).
fn is_short_name(name: &str) -> bool {
    let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let number = base.rsplit_once('~').filter(|(start, _)| !start.is_empty()).map_or("", |(_, n)| n);
    base.chars().count() <= 8 && ext.chars().count() <= 3 && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
}

/// Folders and files are different kinds; so are folders whose contents are indexed below them
/// and links (junctions, mount points), whose contents are not.
fn kind(attrs: u32) -> (bool, bool) {
    (attrs & ATTR_DIRECTORY != 0, walked_dir(attrs))
}

/// Ids of entries a patch named (or moved) that the name order does not list under their current
/// name and parent yet, and the name and folder that changed entries are still listed under there.
#[derive(Default)]
struct Lookup {
    fresh: HashMap<(u32, String), Vec<u32>>,
    listed_as: HashMap<u32, (String, u32)>,
}

impl Lookup {
    /// The child of folder `parent` called `name`: exactly, or else as the index compares names.
    /// A case-sensitive folder can hold `Makefile` and `makefile`; see [`Patcher::find_item`].
    fn child(&self, v: &VolumeIndex, parent: u32, name: &str) -> Option<u32> {
        let key = lower_key(name);
        let key = key.as_ref();
        let is_it = |id: u32| v.entries[id as usize].parent == parent && v.lower_name(id) == key;
        let mut similar = None;
        for &id in self.fresh.get(&(parent, key.to_owned())).into_iter().flatten().filter(|&&id| is_it(id)) {
            if v.name(id) == name {
                return Some(id);
            }
            similar.get_or_insert(id);
        }
        // Where the name order lists an entry: equal names are ordered by folder.
        let listed = |id: u32| match self.listed_as.get(&id) {
            Some((name, parent)) => (name.as_str(), *parent),
            None => (v.lower_name(id), v.entries[id as usize].parent),
        };
        let start = v.by_name.partition_point(|&id| listed(id) < (key, parent));
        for id in v.by_name[start..].iter().copied().take_while(|&id| listed(id) == (key, parent)).filter(|&id| is_it(id)) {
            if v.name(id) == name {
                return Some(id);
            }
            similar.get_or_insert(id);
        }
        similar
    }

    /// Remembers that `id` now is the child of `parent` with this lowercase name.
    fn add(&mut self, parent: u32, lower: String, id: u32) -> Result<(), OutOfMemory> {
        self.fresh.try_reserve(1)?;
        try_push(self.fresh.entry((parent, lower)).or_default(), id)
    }

    fn find(&self, v: &VolumeIndex, path: &str) -> Option<u32> {
        components(path).try_fold(0, |dir, name| self.child(v, dir, name))
    }

    /// Remembers where the name order lists `id`, before its name or folder changes.
    fn unlist(&mut self, v: &VolumeIndex, id: u32) -> Result<(), OutOfMemory> {
        self.listed_as.try_reserve(1)?;
        self.listed_as.entry(id).or_insert_with(|| (v.lower_name(id).to_owned(), v.entries[id as usize].parent));
        Ok(())
    }
}

impl VolumeIndex {
    /// A copy, or an error instead of aborting when the memory for it is not available. All of it
    /// is asked for before anything is copied, so failing costs little.
    pub fn try_clone(&self) -> Result<VolumeIndex, OutOfMemory> {
        let room = |order: &Vec<u32>| try_room(order.len());
        let mut copy = VolumeIndex {
            names: String::new(),
            lower: String::new(),
            entries: try_room(self.entries.len())?,
            by_name: room(&self.by_name)?,
            by_path: room(&self.by_path)?,
            by_size: room(&self.by_size)?,
            by_date: room(&self.by_date)?,
            ..*self
        };
        copy.names.try_reserve_exact(self.names.len())?;
        copy.lower.try_reserve_exact(self.lower.len())?;
        copy.names.push_str(&self.names);
        copy.lower.push_str(&self.lower);
        copy.entries.extend_from_slice(&self.entries);
        copy.by_name.extend_from_slice(&self.by_name);
        copy.by_path.extend_from_slice(&self.by_path);
        copy.by_size.extend_from_slice(&self.by_size);
        copy.by_date.extend_from_slice(&self.by_date);
        Ok(copy)
    }

    /// Brings the index in line with the disk at every path in `changes`. `deferred` carries the
    /// changes that wait for their folder's rename from one batch to the next. After an error
    /// neither the index nor `deferred` can be used any more.
    pub fn apply(&mut self, changes: &[Change], deferred: &mut Deferred, disk: &dyn Disk) -> Result<Applied, OutOfMemory> {
        let mut p = Patcher {
            first_new: self.entries.len() as u32,
            v: self,
            disk,
            lookup: Lookup::default(),
            removed: Vec::new(),
            removed_dir: false,
            named: Vec::new(),
            sized: Vec::new(),
            dated: Vec::new(),
            dir_moved: false,
            deferred: std::mem::take(&mut deferred.paths),
            compared: HashSet::new(),
            out_of_room: false,
            changed: false,
        };
        for change in changes {
            match change {
                Change::Path(path) => p.refresh(path, false)?,
                Change::Added(path) => p.refresh(path, true)?,
                Change::Renamed { from, to } => p.rename(from, to)?,
            }
        }
        let mut applied = Applied { changed: p.changed, rescan: p.out_of_room };
        let mut waiting = std::mem::take(&mut p.deferred);
        if p.changed {
            p.finish()?;
        }
        // Resolved once the index no longer has the folder there: it was moved (a rename of a
        // folder the index did not have adds it with its contents) or removed with its contents.
        let lookup = Lookup::default();
        waiting.retain(|(_, path), w| {
            if split_last(path).is_none_or(|(parent, _)| lookup.find(self, &parent).is_none()) {
                return false;
            }
            w.batches += 1;
            if w.batches > DEFERRED_BATCHES {
                // The folder's change never came (it was lost): only a scan finds out.
                applied.rescan = true;
                return false;
            }
            true
        });
        deferred.paths = waiting;
        Ok(applied)
    }
}

struct Patcher<'a> {
    v: &'a mut VolumeIndex,
    /// Entries from this id on were added by this patch, so read from the disk after every change
    /// in it happened.
    first_new: u32,
    disk: &'a dyn Disk,
    lookup: Lookup,
    /// Entries this patch removed: their slots are unused now.
    removed: Vec<u32>,
    removed_dir: bool,
    /// Entries whose name or folder changed (new ones included): the name and path orders.
    named: Vec<u32>,
    /// Entries whose size changed: the size order.
    sized: Vec<u32>,
    /// Entries whose modification time changed: the date order.
    dated: Vec<u32>,
    /// A folder got another name or parent, so its whole subtree moves in the path order.
    dir_moved: bool,
    /// Paths whose folder was gone when they were checked (see [`Deferred::paths`]).
    deferred: BTreeMap<(String, String), Waiting>,
    /// Folders compared with the disk because of a short name (see [`Patcher::compare_folder`]).
    compared: HashSet<String>,
    out_of_room: bool,
    changed: bool,
}

impl Patcher<'_> {
    /// The entry of the item at `path`. An entry whose name differs in case is that item too,
    /// unless the folder is case-sensitive and the disk has (or had) both: the entry is another
    /// item then, and the index does not have this one. The same goes for every folder on the
    /// way. Only such a difference costs a listing.
    fn find_item(&self, path: &str) -> Result<Option<u32>, OutOfMemory> {
        let mut found = 0;
        for (depth, name) in components(path).enumerate() {
            let Some(id) = self.lookup.child(self.v, found, name) else { return Ok(None) };
            let indexed = self.v.name(id);
            if indexed != name {
                let above: Vec<&str> = components(path).take(depth + 1).collect();
                if let Some(names) = self.disk.list(&above[..depth].join("\\"))? {
                    let has = |name: &str| names.iter().any(|(n, _)| n == name);
                    if has(indexed) && (has(name) || self.disk.stat(&above.join("\\")) == Stat::Missing) {
                        return Ok(None);
                    }
                }
            }
            found = id;
        }
        Ok(Some(found))
    }

    fn entry(&self, id: u32) -> Entry {
        self.v.entries[id as usize]
    }

    /// Makes the index agree with the disk at `path`. `added`: something new was reported there.
    fn refresh(&mut self, path: &str, added: bool) -> Result<(), OutOfMemory> {
        let found = self.find_item(path)?;
        if found == Some(0) {
            return Ok(());
        }
        let stat = self.disk.stat(path);
        if stat == Stat::Missing
            && let Some((parent, _)) = split_last(path)
            && self.disk.stat(&parent) == Stat::Missing
        {
            // Its folder is gone too: it was moved along with it (a rename reported later), or
            // deleted with it. That folder's own change handles both; see `Patcher::rename`.
            // A folder that cannot be checked (no access) is still there: no change of its own
            // would ever come, and the wait would end in a rescan of the whole drive.
            self.defer(path, added);
            return Ok(());
        }
        match (found, stat) {
            (_, Stat::Unknown) => Ok(()),
            (None, Stat::Missing) => self.compare_folder(path),
            (Some(id), Stat::Missing) => self.remove(id),
            (Some(id), Stat::Found(m)) => {
                // A new folder where the index has one may be another folder (`dist` deleted, and
                // another one moved to its place): only its own path is reported, so what the
                // index has below it is replaced by what the disk holds, if that can be read.
                let another = added && walked_dir(m.attrs) && id < self.first_new && self.disk.list(path)?.is_some();
                if kind(self.entry(id).attrs) == kind(m.attrs) && !another {
                    let name = split_last(path).map_or("", |(_, n)| n);
                    self.update(id, name, m)
                } else {
                    self.remove(id)?;
                    self.add(path, m)
                }
            }
            (None, Stat::Found(m)) => self.add(path, m),
        }
    }

    /// Something the index does not know is gone from `path`. Windows may report an item by its
    /// short name, and once it is gone nothing tells its long one, under which the index has it:
    /// what the index has in that folder and the disk does not is removed.
    fn compare_folder(&mut self, path: &str) -> Result<(), OutOfMemory> {
        let Some((parent, name)) = split_last(path) else { return Ok(()) };
        // Once per batch: the disk is as it is now for all of its changes.
        if !is_short_name(name) || !self.compared.insert(parent.to_lowercase()) {
            return Ok(());
        }
        let Some(dir) = self.find_item(&parent)? else { return Ok(()) };
        let Some(items) = self.disk.list(&parent)? else { return Ok(()) };
        let there: HashSet<&str> = items.iter().map(|(name, _)| name.as_str()).collect();
        let mut gone = Vec::new();
        for (i, e) in self.v.entries.iter().enumerate().skip(1) {
            if e.parent == dir && !there.contains(self.v.name(i as u32)) {
                try_push(&mut gone, self.v.name(i as u32).to_owned())?;
            }
        }
        for name in gone {
            let path = if parent.is_empty() { name } else { format!("{parent}\\{name}") };
            self.refresh(&path, false)?;
        }
        Ok(())
    }

    /// Holds the change at `path` back until its folder's rename or removal (see [`Deferred`]).
    fn defer(&mut self, path: &str, added: bool) {
        self.deferred.entry((path.to_lowercase(), path.to_owned())).or_default().added |= added;
    }

    /// The folder at `path`, added (with its contents) when the index does not have it yet.
    fn folder(&mut self, path: &str) -> Result<Option<u32>, OutOfMemory> {
        if let Some(id) = self.find_item(path)? {
            return Ok(Some(id));
        }
        if matches!(self.disk.stat(path), Stat::Found(m) if m.is_dir()) {
            self.refresh(path, false)?;
        }
        self.find_item(path)
    }

    /// Adds the item at `path`, which the index does not have, with everything below it.
    fn add(&mut self, path: &str, m: Meta) -> Result<(), OutOfMemory> {
        let Some((parent_path, name)) = split_last(path) else { return Ok(()) };
        if !valid_name(name) {
            return Ok(());
        }
        let known = self.find_item(&parent_path)?;
        let parent = if known.is_some() { known } else { self.folder(&parent_path)? };
        let Some(parent) = parent else { return Ok(()) };
        if known.is_none() && self.find_item(path)?.is_some() {
            // Adding its folder listed it.
            return Ok(());
        }
        // The contents of links are not indexed below them (as the scans do).
        if !walked_dir(self.entry(parent).attrs) {
            return Ok(());
        }
        let Some(id) = self.attach(parent, name, m)? else { return Ok(()) };
        if !walked_dir(m.attrs) {
            return Ok(());
        }
        let mut stack = vec![(id, path.to_owned())];
        while let Some((dir, dir_path)) = stack.pop() {
            for (child, cm) in self.disk.list(&dir_path)?.unwrap_or_default() {
                if !valid_name(&child) {
                    continue;
                }
                let Some(cid) = self.attach(dir, &child, cm)? else { return Ok(()) };
                if walked_dir(cm.attrs) {
                    try_push(&mut stack, (cid, format!("{dir_path}\\{child}")))?;
                }
            }
        }
        Ok(())
    }

    /// Stores `name` in the name arenas; `None` (and a new scan) when they are full.
    fn store(&mut self, name: &str) -> Result<Option<super::StoredName>, OutOfMemory> {
        match store_name(&mut self.v.names, &mut self.v.lower, u32::MAX as usize, name) {
            Ok(n) => Ok(Some(n)),
            Err(NoRoom::Memory) => Err(OutOfMemory),
            Err(NoRoom::Names) => {
                self.out_of_room = true;
                Ok(None)
            }
        }
    }

    /// Stores a new entry in folder `parent`; `None` when the index has no room for more.
    fn attach(&mut self, parent: u32, name: &str, m: Meta) -> Result<Option<u32>, OutOfMemory> {
        let id = self.v.entries.len();
        if id >= NONE as usize {
            self.out_of_room = true;
            return Ok(None);
        }
        let Some(n) = self.store(name)? else { return Ok(None) };
        let size = if m.is_dir() { 0 } else { m.size };
        let entry = Entry {
            name_off: n.name_off,
            lower_off: n.lower_off,
            parent,
            name_len: n.name_len,
            lower_len: n.lower_len,
            attrs: m.attrs,
            size,
            mtime: m.mtime,
        };
        try_push(&mut self.v.entries, entry)?;
        let id = id as u32;
        self.lookup.add(parent, self.v.lower_name(id).to_owned(), id)?;
        try_push(&mut self.named, id)?;
        try_push(&mut self.sized, id)?;
        try_push(&mut self.dated, id)?;
        self.grow(parent, size)?;
        self.changed = true;
        Ok(Some(id))
    }

    /// Removes an entry and (when it is a folder, in [`Patcher::finish`]) everything below it.
    fn remove(&mut self, id: u32) -> Result<(), OutOfMemory> {
        let e = self.entry(id);
        if id == 0 || e.parent == NONE {
            return Ok(());
        }
        self.lookup.unlist(self.v, id)?;
        self.shrink(e.parent, e.size)?;
        self.removed_dir |= e.is_dir();
        self.v.dead_name_bytes += e.name_len as usize + e.lower_len as usize;
        self.v.entries[id as usize].parent = NONE;
        self.changed = true;
        try_push(&mut self.removed, id)
    }

    /// Takes `m` and the name `name` (which can differ in case or be a long form) for entry `id`.
    fn update(&mut self, id: u32, name: &str, m: Meta) -> Result<(), OutOfMemory> {
        if name != self.v.name(id) && valid_name(name) {
            self.set_name(id, name)?;
        }
        let e = self.entry(id);
        if e.attrs != m.attrs {
            self.v.entries[id as usize].attrs = m.attrs;
            self.changed = true;
        }
        if !e.is_dir() && e.size != m.size {
            if m.size > e.size {
                self.grow(e.parent, m.size - e.size)?;
            } else {
                self.shrink(e.parent, e.size - m.size)?;
            }
            self.v.entries[id as usize].size = m.size;
            try_push(&mut self.sized, id)?;
            self.changed = true;
        }
        if e.mtime != m.mtime {
            self.v.entries[id as usize].mtime = m.mtime;
            try_push(&mut self.dated, id)?;
            self.changed = true;
        }
        Ok(())
    }

    fn set_name(&mut self, id: u32, name: &str) -> Result<(), OutOfMemory> {
        let old = self.v.lower_name(id).to_owned();
        let Some(n) = self.store(name)? else { return Ok(()) };
        self.lookup.unlist(self.v, id)?;
        let e = &mut self.v.entries[id as usize];
        self.v.dead_name_bytes += e.name_len as usize + e.lower_len as usize;
        (e.name_off, e.name_len, e.lower_off, e.lower_len) = (n.name_off, n.name_len, n.lower_off, n.lower_len);
        let (parent, is_dir) = (e.parent, e.is_dir());
        let new = self.v.lower_name(id).to_owned();
        if new != old {
            self.dir_moved |= is_dir;
            try_push(&mut self.named, id)?;
        }
        self.changed = true;
        self.lookup.add(parent, new, id)
    }

    /// Handles an item that moved from `from` to `to`, keeping its entry (and subtree) when the
    /// index has it.
    fn rename(&mut self, from: &str, to: &str) -> Result<(), OutOfMemory> {
        if !self.try_move(from, to)? {
            // Something stands at the old path again (the item moved on before this was applied,
            // A → B → C, and a new A was made): what the index has below it belongs to the moved
            // folder, not to the new one, so the new one is read from the disk.
            if let Some(id) = self.find_item(from)?.filter(|&id| id != 0)
                && walked_dir(self.entry(id).attrs)
                && let Stat::Found(m) = self.disk.stat(from)
                && walked_dir(m.attrs)
            {
                self.remove(id)?;
                self.add(from, m)?;
            } else {
                self.refresh(from, false)?;
            }
            self.refresh(to, true)?;
        } else if from.to_lowercase() != to.to_lowercase() {
            // A new item may have taken the old name since (unless only the case changed).
            self.refresh(from, false)?;
            // A folder made with the old name since: a change below the old path checked after
            // it was made (earlier in this batch, or in an earlier one) found that folder, not
            // the moved one, and may have dropped an item that moved along. The moved folder is
            // read again.
            if matches!(self.disk.stat(from), Stat::Found(_))
                && let Some(id) = self.find_item(to)?
                && walked_dir(self.entry(id).attrs)
                && let Stat::Found(m) = self.disk.stat(to)
                && self.disk.list(to)?.is_some()
            {
                self.remove(id)?;
                self.add(to, m)?;
            }
        }
        // Changes reported below the old path before the move happened below the new one.
        let below_from = (format!("{}\\", from.to_lowercase()), String::new());
        let depth = components(from).count();
        let mut moved = Vec::new();
        for (key, w) in self.deferred.range(&below_from..).take_while(|((lower, _), _)| lower.starts_with(&below_from.0)) {
            try_push(&mut moved, (key.clone(), w.added))?;
        }
        for (key, _) in &moved {
            self.deferred.remove(key);
        }
        for ((_, d), added) in &moved {
            let below: Vec<&str> = components(d).skip(depth).collect();
            self.refresh(&format!("{to}\\{}", below.join("\\")), *added)?;
        }
        Ok(())
    }

    fn try_move(&mut self, from: &str, to: &str) -> Result<bool, OutOfMemory> {
        let Some(id) = self.find_item(from)?.filter(|&id| id != 0) else { return Ok(false) };
        let Stat::Found(m) = self.disk.stat(to) else { return Ok(false) };
        let Some((parent_path, name)) = split_last(to) else { return Ok(false) };
        if !valid_name(name) || kind(self.entry(id).attrs) != kind(m.attrs) {
            return Ok(false);
        }
        // The destination folder first: when the index does not have it yet, adding it lists its
        // contents, which already hold the moved item (replaced below).
        let Some(parent) = self.folder(&parent_path)? else { return Ok(false) };
        // A folder cannot move into itself; nor can anything go below a link.
        if !walked_dir(self.entry(parent).attrs) || ancestors(&self.v.entries, parent).any(|a| a == id) || self.find_item(from)? != Some(id) {
            return Ok(false);
        }
        // Moving onto an existing item (saving through a temporary file) replaces it, as it
        // replaces the copy listed with a destination folder added just now.
        if let Some(old) = self.find_item(to)?
            && old != id
        {
            self.remove(old)?;
        }
        let e = self.entry(id);
        if e.parent != parent {
            self.lookup.unlist(self.v, id)?;
            self.shrink(e.parent, e.size)?;
            self.v.entries[id as usize].parent = parent;
            self.grow(parent, e.size)?;
            self.lookup.add(parent, self.v.lower_name(id).to_owned(), id)?;
            try_push(&mut self.named, id)?;
            self.dir_moved |= e.is_dir();
            self.changed = true;
        }
        self.update(id, name, m)?;
        Ok(true)
    }

    /// Adds `amount` to the sizes of `dir` and the folders above it.
    fn grow(&mut self, dir: u32, amount: u64) -> Result<(), OutOfMemory> {
        self.resize(dir, |s| s.saturating_add(amount), amount)
    }

    fn shrink(&mut self, dir: u32, amount: u64) -> Result<(), OutOfMemory> {
        self.resize(dir, |s| s.saturating_sub(amount), amount)
    }

    fn resize(&mut self, dir: u32, f: impl Fn(u64) -> u64, amount: u64) -> Result<(), OutOfMemory> {
        if amount == 0 {
            return Ok(());
        }
        let mut cur = dir;
        for _ in 0..self.v.entries.len() {
            if cur == NONE {
                break;
            }
            let e = &mut self.v.entries[cur as usize];
            e.size = f(e.size);
            if cur != 0 {
                try_push(&mut self.sized, cur)?;
            }
            cur = e.parent;
        }
        Ok(())
    }

    /// Removes what was below removed folders and brings the sort orders up to date.
    fn finish(mut self) -> Result<(), OutOfMemory> {
        if self.removed_dir {
            self.detach_orphans()?;
        }
        let v = &mut *self.v;
        let entries = &v.entries;
        let live = |ids: &mut Vec<u32>| {
            ids.retain(|&i| i != 0 && entries[i as usize].parent != NONE);
            ids.sort_unstable();
            ids.dedup();
        };
        live(&mut self.named);
        live(&mut self.sized);
        live(&mut self.dated);
        let any_removed = !self.removed.is_empty();

        let mut mark = try_filled(entries.len(), false)?;
        let lower = &v.lower;
        let lower_of = |i: u32| {
            let e = &entries[i as usize];
            lower.get(e.lower_off as usize..e.lower_off as usize + e.lower_len as usize).unwrap_or("")
        };
        let by_lower = |a: u32, b: u32| lower_of(a).cmp(lower_of(b)).then(a.cmp(&b));
        let by_size = |a: u32, b: u32| entries[a as usize].size.cmp(&entries[b as usize].size).then(a.cmp(&b));
        let by_date = |a: u32, b: u32| entries[a as usize].mtime.cmp(&entries[b as usize].mtime).then(a.cmp(&b));

        reorder(&mut v.by_name, &self.named, any_removed, entries, &mut mark, &|a, b| by_name_order(entries, &lower_of, a, b))?;
        reorder(&mut v.by_size, &self.sized, any_removed, entries, &mut mark, &by_size)?;
        reorder(&mut v.by_date, &self.dated, any_removed, entries, &mut mark, &by_date)?;

        if self.dir_moved || self.named.len() > PATH_MERGE_LIMIT {
            // Folders changed place, so whole subtrees move: sort again, as a scan does.
            v.by_path.clear();
            v.by_path.try_reserve_exact(v.by_name.len())?;
            v.by_path.extend_from_slice(&v.by_name);
            let rank = directory_ranks(entries, &lower_of).map_err(|_| OutOfMemory)?;
            par_sort_by(&mut v.by_path, |&a, &b| {
                let (pa, pb) = (entries[a as usize].parent, entries[b as usize].parent);
                rank[pa as usize].cmp(&rank[pb as usize]).then_with(|| by_lower(a, b))
            });
        } else if !self.named.is_empty() || any_removed {
            // The folders kept their relative order, so comparing the chains of folder names
            // above two entries orders them as the folders' ranks would, without computing those.
            let chain = |dir: u32| -> Vec<u32> {
                let mut c: Vec<u32> = ancestors(entries, dir).collect();
                c.reverse();
                c
            };
            let by_chain = |ca: &[u32], cb: &[u32]| {
                ca.iter()
                    .zip(cb)
                    .find(|(x, y)| x != y)
                    .map_or_else(|| ca.len().cmp(&cb.len()), |(&x, &y)| by_lower(x, y))
            };
            let mut chains: HashMap<u32, Vec<u32>> = HashMap::new();
            chains.try_reserve(self.named.len())?;
            chains.extend(self.named.iter().map(|&i| (i, chain(entries[i as usize].parent))));
            let mut added = try_room(self.named.len())?;
            added.extend_from_slice(&self.named);
            added.sort_unstable_by(|&a, &b| by_chain(&chains[&a], &chains[&b]).then_with(|| by_lower(a, b)));
            for &i in &self.named {
                mark[i as usize] = true;
            }
            let mut by_path = std::mem::take(&mut v.by_path);
            by_path.retain(|&i| !mark[i as usize] && entries[i as usize].parent != NONE);
            let mut out = try_room(by_path.len() + added.len())?;
            let mut start = 0;
            for &a in &added {
                let ca = &chains[&a];
                let pos = start
                    + by_path[start..].partition_point(|&b| {
                        let cb = chain(entries[b as usize].parent);
                        by_chain(&cb, ca).then_with(|| by_lower(b, a)) == Ordering::Less
                    });
                out.extend_from_slice(&by_path[start..pos]);
                out.push(a);
                start = pos;
            }
            out.extend_from_slice(&by_path[start..]);
            v.by_path = out;
        }

        let live_count = v.by_name.len();
        let dead_slots = v.entries.len() - 1 - live_count;
        let arena = v.names.len() + v.lower.len();
        if (dead_slots > COMPACT_MIN_SLOTS && dead_slots > live_count / 2) || (v.dead_name_bytes > COMPACT_MIN_BYTES && v.dead_name_bytes > arena / 2) {
            compact(v);
        }
        Ok(())
    }

    /// Removes the entries below removed folders (they stay linked to the unused slots).
    fn detach_orphans(&mut self) -> Result<(), OutOfMemory> {
        const UNKNOWN: u8 = 0;
        const ROOTED: u8 = 1;
        const DETACHED: u8 = 2;
        let entries = &mut self.v.entries;
        let n = entries.len();
        let mut state = try_filled(n, UNKNOWN)?;
        state[0] = ROOTED;
        let mut chain = Vec::new();
        for start in 1..n {
            let mut cur = start;
            while state[cur] == UNKNOWN && chain.len() <= n {
                let parent = entries[cur].parent;
                if parent == NONE {
                    state[cur] = DETACHED;
                    break;
                }
                try_push(&mut chain, cur)?;
                cur = parent as usize;
            }
            let end = if state[cur] == UNKNOWN { DETACHED } else { state[cur] };
            for id in chain.drain(..) {
                state[id] = end;
            }
        }
        for (i, e) in entries.iter_mut().enumerate().skip(1) {
            if state[i] == DETACHED && e.parent != NONE {
                e.parent = NONE;
                self.v.dead_name_bytes += e.name_len as usize + e.lower_len as usize;
                try_push(&mut self.removed, i as u32)?;
            }
        }
        Ok(())
    }
}

/// Takes `touched` (and every removed entry) out of `order` and merges `touched` back in at the
/// places `cmp` gives them. `touched` holds distinct live ids.
fn reorder(
    order: &mut Vec<u32>,
    touched: &[u32],
    any_removed: bool,
    entries: &[Entry],
    mark: &mut [bool],
    cmp: &dyn Fn(u32, u32) -> Ordering,
) -> Result<(), OutOfMemory> {
    if touched.is_empty() && !any_removed {
        return Ok(());
    }
    for &i in touched {
        mark[i as usize] = true;
    }
    let mut base = std::mem::take(order);
    base.retain(|&i| !mark[i as usize] && entries[i as usize].parent != NONE);
    for &i in touched {
        mark[i as usize] = false;
    }
    let mut added = try_room(touched.len())?;
    added.extend_from_slice(touched);
    added.sort_unstable_by(|&a, &b| cmp(a, b));
    let mut out = try_room(base.len() + added.len())?;
    let mut start = 0;
    for &a in &added {
        let pos = start + base[start..].partition_point(|&b| cmp(b, a) == Ordering::Less);
        out.extend_from_slice(&base[start..pos]);
        out.push(a);
        start = pos;
    }
    out.extend_from_slice(&base[start..]);
    *order = out;
    Ok(())
}

/// Rebuilds the index without its unused slots and dead names. Ids change. Without the memory
/// for a second copy, the index stays as it is.
fn compact(v: &mut VolumeIndex) {
    let n = v.entries.len();
    let Ok(mut ids) = try_filled(n, NONE) else { return };
    ids[0] = 0;
    let mut next = 1u32;
    let mut name_bytes = 0;
    for (i, id) in ids.iter_mut().enumerate().skip(1) {
        let e = &v.entries[i];
        if e.parent != NONE {
            *id = next;
            next += 1;
            name_bytes += e.name_len.max(e.lower_len) as usize;
        }
    }
    let mut b = VolumeBuilder::new(v.letter);
    if b.reserve(next as usize, name_bytes).is_err() {
        return;
    }
    for i in 1..n {
        if ids[i] == NONE {
            continue;
        }
        let e = v.entries[i];
        b.set(ids[i], v.name(i as u32), ids[e.parent as usize], e.attrs, if e.is_dir() { 0 } else { e.size }, e.mtime);
    }
    if b.check_capacity().is_err() {
        return;
    }
    let Ok(mut fresh) = b.finish(v.source, v.build_time) else { return };
    fresh.built_at = v.built_at;
    fresh.volume_id = v.volume_id;
    *v = fresh;
}

#[cfg(test)]
mod tests {
    use super::super::{Source, check_orders, check_tree, compute_folder_sizes};
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    /// An in-memory drive. Paths compare without case, like on Windows, unless it is
    /// `case_sensitive` (as single folders can be there).
    #[derive(Default)]
    struct FakeDisk {
        items: BTreeMap<String, (String, Meta)>,
        denied: BTreeSet<String>,
        /// Folders that can be checked but not listed.
        unlistable: BTreeSet<String>,
        case_sensitive: bool,
    }

    fn file(size: u64, mtime: i64) -> Meta {
        Meta { attrs: 0x20, size, mtime }
    }

    fn dir() -> Meta {
        Meta { attrs: ATTR_DIRECTORY, size: 0, mtime: 1 }
    }

    impl FakeDisk {
        fn key(&self, path: &str) -> String {
            if self.case_sensitive { path.to_owned() } else { path.to_lowercase() }
        }

        fn put(&mut self, path: &str, m: Meta) {
            self.items.insert(self.key(path), (path.to_owned(), m));
        }

        fn delete(&mut self, path: &str) {
            let key = self.key(path);
            let below = format!("{key}\\");
            self.items.retain(|k, _| *k != key && !k.starts_with(&below));
        }

        /// Moves `from` (with everything below it) to `to`.
        fn rename(&mut self, from: &str, to: &str) {
            let key = self.key(from);
            let below = format!("{key}\\");
            let moved: Vec<(String, Meta)> = self
                .items
                .iter()
                .filter(|(k, _)| **k == key || k.starts_with(&below))
                .map(|(_, (p, m))| (format!("{to}{}", &p[from.len()..]), *m))
                .collect();
            self.delete(to);
            self.delete(from);
            for (p, m) in moved {
                self.put(&p, m);
            }
        }

        /// The index a scan of this drive builds.
        fn scan(&self) -> VolumeIndex {
            let mut b = VolumeBuilder::new('T');
            let mut ids: HashMap<String, u32> = HashMap::from([(String::new(), 0)]);
            // Parents sort before their children.
            for (key, (path, m)) in &self.items {
                let (parent, name) = split_last(path).unwrap();
                let id = b.push(name, ids[&self.key(&parent)], m.attrs, m.size, m.mtime);
                ids.insert(key.clone(), id);
            }
            b.finish(Source::Walk, Duration::ZERO).unwrap()
        }
    }

    impl Disk for FakeDisk {
        fn stat(&self, path: &str) -> Stat {
            if self.denied.contains(&path.to_lowercase()) {
                return Stat::Unknown;
            }
            if path.is_empty() {
                return Stat::Found(dir());
            }
            self.items.get(&self.key(path)).map_or(Stat::Missing, |(_, m)| Stat::Found(*m))
        }

        fn list(&self, path: &str) -> Result<Option<Vec<(String, Meta)>>, OutOfMemory> {
            if [&self.denied, &self.unlistable].iter().any(|set| set.contains(&path.to_lowercase())) {
                return Ok(None);
            }
            let key = self.key(path);
            let below = self.items.iter().filter_map(|(k, (p, m))| {
                let (parent, name) = split_last(p)?;
                (self.key(&parent) == key && *k != key).then(|| (name.to_owned(), *m))
            });
            Ok(Some(below.collect()))
        }
    }

    fn sample_disk() -> FakeDisk {
        let mut d = FakeDisk::default();
        d.put("docs", dir());
        d.put(r"docs\readme.md", file(100, 10));
        d.put(r"docs\old", dir());
        d.put(r"docs\old\a.txt", file(5, 11));
        d.put("src", dir());
        d.put(r"src\main.rs", file(300, 12));
        d.put("big.bin", file(1000, 5));
        d
    }

    /// Every path with what the index says about it.
    fn contents(v: &VolumeIndex) -> Vec<(String, u32, u64, i64)> {
        let mut all: Vec<_> = v.by_name.iter().map(|&i| (v.full_path(i), v.entry(i).attrs, v.entry(i).size, v.entry(i).mtime)).collect();
        all.sort();
        all
    }

    /// The patched index is valid (it would load from the cache) and holds what a new scan of
    /// the disk would.
    fn assert_matches(v: &VolumeIndex, disk: &FakeDisk) {
        check_tree(&v.entries).unwrap();
        check_orders(&v.entries, &v.lower, &v.by_name, &v.by_path, &v.by_size, &v.by_date).unwrap();
        let live = v.entries.iter().skip(1).filter(|e| e.parent != NONE).count();
        for order in [&v.by_name, &v.by_path, &v.by_size, &v.by_date] {
            assert_eq!(order.len(), live);
        }
        let mut sizes = v.entries.clone();
        compute_folder_sizes(&mut sizes).unwrap();
        let in_use = |(i, e): &(usize, &Entry)| *i == 0 || e.parent != NONE;
        assert!(
            sizes.iter().enumerate().filter(in_use).all(|(i, e)| e.size == v.entries[i].size),
            "folder sizes are off"
        );
        assert_eq!(contents(v), contents(&disk.scan()));
    }

    fn apply(v: &mut VolumeIndex, disk: &FakeDisk, changes: &[Change]) -> Applied {
        apply_after(v, disk, changes, &mut Deferred::default())
    }

    /// Applies one batch of several, carrying `deferred` from the batches before.
    fn apply_after(v: &mut VolumeIndex, disk: &FakeDisk, changes: &[Change], deferred: &mut Deferred) -> Applied {
        let applied = v.apply(changes, deferred, disk).unwrap();
        assert_matches(v, disk);
        applied
    }

    /// Applies a batch that leaves the index behind the disk.
    fn apply_unchecked(v: &mut VolumeIndex, disk: &FakeDisk, changes: &[Change]) {
        v.apply(changes, &mut Deferred::default(), disk).unwrap();
    }

    fn path(p: &str) -> Change {
        Change::Path(p.to_owned())
    }

    fn renamed(from: &str, to: &str) -> Change {
        Change::Renamed { from: from.to_owned(), to: to.to_owned() }
    }

    #[test]
    fn files_are_added_changed_and_removed() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put(r"src\lib.rs", file(40, 20));
        assert!(apply(&mut v, &disk, &[path(r"src\lib.rs")]).changed);

        disk.put(r"docs\readme.md", file(250, 21));
        assert!(apply(&mut v, &disk, &[path(r"docs\readme.md")]).changed);
        assert!(!apply(&mut v, &disk, &[path(r"docs\readme.md")]).changed);

        disk.delete("big.bin");
        apply(&mut v, &disk, &[path("big.bin")]);
        assert_eq!(v.entry(0).size, 250 + 5 + 300 + 40);
    }

    #[test]
    fn changes_that_change_nothing_are_ignored() {
        let disk = sample_disk();
        let mut v = disk.scan();
        let changes = [path(r"docs\readme.md"), path("never-existed.txt"), path(r"no\such\folder"), path("")];
        assert!(!apply(&mut v, &disk, &changes).changed);
    }

    #[test]
    fn items_that_cannot_be_checked_are_left_alone() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.denied.insert("src".into());
        assert!(!v.apply(&[path("src")], &mut Deferred::default(), &disk).unwrap().changed);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\src\main.rs"));
    }

    /// A folder that could be checked but not listed counted as empty when it was reported as
    /// new, and lost everything the NTFS reader had found in it.
    #[test]
    fn folders_that_cannot_be_listed_keep_their_contents() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.unlistable.insert(r"docs\old".into());
        assert!(!apply(&mut v, &disk, &[Change::Added(r"docs\old".into())]).changed);
    }

    /// Windows may report a deleted or renamed file by its short name, which the index does not
    /// know: the file stayed in the results.
    #[test]
    fn items_reported_gone_by_their_short_name_are_removed() {
        let mut disk = sample_disk();
        disk.put(r"docs\Long Report.txt", file(7, 1));
        disk.put(r"docs\Long Report 2.txt", file(8, 1));
        disk.put("A long folder", dir());
        disk.put(r"A long folder\x", file(1, 1));
        let mut v = disk.scan();
        disk.delete(r"docs\Long Report.txt");
        assert!(apply(&mut v, &disk, &[path(r"docs\LONGRE~1.TXT")]).changed);
        disk.rename(r"docs\Long Report 2.txt", r"docs\b.txt");
        apply(&mut v, &disk, &[renamed(r"docs\LONGRE~2.TXT", r"docs\b.txt")]);
        disk.delete("A long folder");
        apply(&mut v, &disk, &[path("ALONGF~1")]);

        for (name, short) in [("LONGRE~1.TXT", true), ("A~12", true), ("~$report.doc", false), ("a.txt~", false), ("~1.tmp", false), ("x~RF1.TMP", false)] {
            assert_eq!(is_short_name(name), short, "{name}");
        }
    }

    /// A file deleted in a folder without access: the folder counted as gone, so the change waited
    /// for a rename that never came and then asked for a rescan of the drive, over and over.
    #[test]
    fn deletions_in_folders_without_access_need_no_rescan() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.denied.insert(r"docs\old".into());
        disk.delete(r"docs\old\a.txt");
        let mut deferred = Deferred::default();
        // One the index has, and one created and deleted before it was looked at.
        let applied = apply_after(&mut v, &disk, &[path(r"docs\old\a.txt"), path(r"docs\old\tmp")], &mut deferred);
        assert!(applied.changed && !applied.rescan && deferred.is_empty());
    }

    /// A folder scan lists a folder's name first and reads it later: renamed in between, it was
    /// indexed empty, and the rename moved the empty folder. The job adds an [`Change::Added`].
    #[test]
    fn a_folder_renamed_before_it_was_scanned_is_read() {
        let mut disk = sample_disk();
        let mut unread = sample_disk();
        unread.delete(r"docs\old\a.txt");
        let mut v = unread.scan();
        disk.rename(r"docs\old", r"docs\new");
        let added = |p: &str| Change::Added(p.to_owned());
        apply(&mut v, &disk, &[renamed(r"docs\old", r"docs\new"), added(r"docs\new")]);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\docs\new\a.txt"));

        // Renamed twice.
        let mut v = unread.scan();
        disk.rename(r"docs\new", r"docs\last");
        let changes =
            [renamed(r"docs\old", r"docs\new"), added(r"docs\new"), renamed(r"docs\new", r"docs\last"), added(r"docs\last")];
        apply(&mut v, &disk, &changes);
    }

    /// A folder copied or extracted in may be reported as one change: its contents are listed.
    #[test]
    fn new_folders_are_added_with_their_contents() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put("new", dir());
        disk.put(r"new\deep", dir());
        disk.put(r"new\deep\x.txt", file(7, 1));
        disk.put(r"new\y.txt", file(8, 1));
        apply(&mut v, &disk, &[path("new")]);
        // Reported again, one by one, as they usually are: nothing changes.
        assert!(!apply(&mut v, &disk, &[path(r"new\deep"), path(r"new\deep\x.txt"), path(r"new\y.txt")]).changed);
    }

    /// A change inside a folder the index does not have yet (its own change comes later).
    #[test]
    fn changes_below_unknown_folders_add_the_folders() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put("a", dir());
        disk.put(r"a\b", dir());
        disk.put(r"a\b\c.txt", file(3, 1));
        disk.put(r"a\other.txt", file(4, 1));
        apply(&mut v, &disk, &[path(r"a\b\c.txt"), path("a")]);
    }

    /// A folder deleted and another one moved to its place: only the folder's own path is
    /// reported, and the index kept showing what the old one held.
    #[test]
    fn a_folder_moved_to_the_place_of_a_deleted_one_is_read() {
        let added = |p: &str| Change::Added(p.to_owned());
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.delete(r"docs\old");
        disk.rename("src", r"docs\old");
        apply(&mut v, &disk, &[path(r"docs\old\a.txt"), path(r"docs\old"), path("src"), added(r"docs\old")]);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\docs\old\main.rs"));

        // Renamed twice on the way there.
        disk.put("next", dir());
        disk.put(r"next\b.txt", file(2, 2));
        apply(&mut v, &disk, &[added("next")]);
        disk.delete(r"docs\old");
        disk.rename("next", r"docs\old");
        apply(&mut v, &disk, &[path(r"docs\old"), renamed("next", "tmp"), renamed("tmp", r"docs\old")]);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\docs\old\b.txt"));

        // The folder above it is renamed before the batch is applied.
        disk.put("last", dir());
        disk.put(r"last\c.txt", file(3, 3));
        apply(&mut v, &disk, &[added("last")]);
        disk.delete(r"docs\old");
        disk.rename("last", r"docs\old");
        disk.rename("docs", "papers");
        apply(&mut v, &disk, &[path(r"docs\old"), path("last"), added(r"docs\old"), renamed("docs", "papers")]);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\papers\old\c.txt"));
    }

    #[test]
    fn removed_folders_take_their_contents_along() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.delete("docs");
        apply(&mut v, &disk, &[path("docs")]);
        assert_eq!(v.len(), 3);
    }

    #[test]
    fn renamed_folders_keep_their_contents() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        let old = v.by_name.iter().copied().find(|&i| v.name(i) == "a.txt").unwrap();
        disk.rename(r"docs\old", "archive");
        apply(&mut v, &disk, &[renamed(r"docs\old", "archive")]);
        // Moved, not listed again: the same entry.
        assert_eq!(v.full_path(old), r"T:\archive\a.txt");

        disk.rename("src", "Code");
        apply(&mut v, &disk, &[renamed("src", "Code")]);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\Code\main.rs"));
    }

    #[test]
    fn case_only_renames_keep_the_new_case() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.rename("big.bin", "BIG.bin");
        apply(&mut v, &disk, &[renamed("big.bin", "BIG.bin")]);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\BIG.bin"));
    }

    /// `makefile` next to `Makefile`, as in folders WSL made case-sensitive: a change to one used
    /// to overwrite, rename or remove the entry of the other.
    #[test]
    fn items_that_differ_only_in_case_are_told_apart() {
        let mut disk = FakeDisk { case_sensitive: true, ..FakeDisk::default() };
        disk.put("Makefile", file(1, 1));
        disk.put("makefile", file(2, 2));
        let mut v = disk.scan();
        disk.put("makefile", file(44, 3));
        apply(&mut v, &disk, &[path("makefile")]);
        disk.delete("makefile");
        apply(&mut v, &disk, &[path("makefile")]);

        // Two new ones in one batch, one of them changed again.
        disk.put("makefile", file(5, 5));
        disk.put("MAKEFILE", file(6, 6));
        apply(&mut v, &disk, &[Change::Added("makefile".into()), Change::Added("MAKEFILE".into()), path("makefile")]);
        disk.rename("makefile", "other");
        apply(&mut v, &disk, &[renamed("makefile", "other")]);
        disk.rename("other", "makefile");
        apply(&mut v, &disk, &[renamed("other", "makefile")]);

        disk.put("Src", dir());
        disk.put(r"Src\a", file(1, 1));
        disk.put("src", dir());
        disk.put(r"src\b", file(1, 1));
        apply(&mut v, &disk, &[Change::Added("Src".into()), Change::Added("src".into()), path(r"src\b")]);
        disk.delete("src");
        apply(&mut v, &disk, &[path(r"src\b"), path("src")]);
    }

    /// Only the last name of a path was told apart by case: a change in a new `src` was taken for
    /// one in the `Src` next to it, and changed, removed or added files there.
    #[test]
    fn folders_that_differ_only_in_case_are_told_apart() {
        let mut disk = FakeDisk { case_sensitive: true, ..FakeDisk::default() };
        disk.put("Src", dir());
        disk.put(r"Src\a", file(1, 1));
        disk.put(r"Src\sub", dir());
        let before = disk.scan();
        disk.put("src", dir());
        disk.put(r"src\a", file(2, 2));
        disk.put(r"src\sub", dir());
        disk.put(r"src\sub\b", file(3, 3));
        // The change below the new folder comes before the folder's own.
        for first in [r"src\a", r"src\sub\b", r"src\gone"] {
            let mut v = before.clone();
            apply_unchecked(&mut v, &disk, &[path(first)]);
            assert!(contents(&v).iter().any(|c| c.0 == r"T:\Src\a" && c.2 == 1), "{first}");
            assert!(!contents(&v).iter().any(|c| c.0 == r"T:\Src\sub\b"), "{first}");
            apply(&mut v, &disk, &[Change::Added("src".into())]);
        }
        let mut v = before.clone();
        disk.delete(r"src\a");
        apply(&mut v, &disk, &[path(r"src\a"), Change::Added("src".into())]);
    }

    /// Editors save by writing a temporary file and renaming it over the original.
    #[test]
    fn renaming_over_a_file_replaces_it() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put(r"docs\readme.md~tmp", file(120, 30));
        apply(&mut v, &disk, &[path(r"docs\readme.md~tmp")]);
        disk.rename(r"docs\readme.md~tmp", r"docs\readme.md");
        apply(&mut v, &disk, &[renamed(r"docs\readme.md~tmp", r"docs\readme.md")]);
        assert_eq!(v.len(), 7);
    }

    /// A rename whose old path the index does not have, or that is reported in halves.
    #[test]
    fn renames_of_unknown_items_are_reconciled() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put(r"src\gen", dir());
        disk.put(r"src\gen\out.rs", file(9, 2));
        apply(&mut v, &disk, &[renamed(r"tmp\xyz", r"src\gen")]);
        disk.rename(r"src\gen", "gen2");
        apply(&mut v, &disk, &[path(r"src\gen"), path("gen2")]);
    }

    /// A file changed just before its folder was renamed is reported at its old path, where it
    /// no longer is. It used to be removed there; it is checked again at the folder's new place.
    #[test]
    fn changes_before_a_folder_rename_follow_the_folder() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        let a = v.by_name.iter().copied().find(|&i| v.name(i) == "a.txt").unwrap();
        disk.put(r"docs\old\a.txt", file(55, 40));
        disk.put(r"docs\old\b.txt", file(6, 41));
        disk.rename(r"docs\old\b.txt", r"docs\old\c.txt");
        disk.rename(r"docs\old", "older");
        apply(
            &mut v,
            &disk,
            &[path(r"docs\old\a.txt"), path(r"docs\old\b.txt"), renamed(r"docs\old\b.txt", r"docs\old\c.txt"), renamed(r"docs\old", "older")],
        );
        assert_eq!(v.full_path(a), r"T:\older\a.txt");
        assert_eq!(v.entry(a).size, 55);
    }

    /// The folder's rename can come in a later batch than the change below it: the change waits
    /// for it instead of being dropped.
    #[test]
    fn changes_before_a_folder_rename_wait_for_a_later_batch() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        let a = v.by_name.iter().copied().find(|&i| v.name(i) == "a.txt").unwrap();
        disk.put(r"docs\old\a.txt", file(55, 40));
        disk.put(r"docs\old\new.txt", file(6, 41));
        disk.rename(r"docs\old", "older");
        let mut deferred = Deferred::default();
        let first = v.apply(&[path(r"docs\old\a.txt"), path(r"docs\old\new.txt")], &mut deferred, &disk).unwrap();
        assert!(!first.rescan && !deferred.is_empty());
        let second = apply_after(&mut v, &disk, &[renamed(r"docs\old", "older")], &mut deferred);
        assert!(!second.rescan && deferred.is_empty());
        assert_eq!(v.full_path(a), r"T:\older\a.txt");
        assert_eq!(v.entry(a).size, 55);
    }

    /// The same for a folder that was deleted: its own change removes what was below it.
    #[test]
    fn changes_before_a_folder_delete_go_with_it() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.delete(r"docs\old");
        apply(&mut v, &disk, &[path(r"docs\old\a.txt"), path(r"docs\old")]);
        // The folder's change in the next batch resolves the waiting one.
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.delete(r"docs\old");
        let mut deferred = Deferred::default();
        v.apply(&[path(r"docs\old\a.txt")], &mut deferred, &disk).unwrap();
        let applied = apply_after(&mut v, &disk, &[path(r"docs\old")], &mut deferred);
        assert!(!applied.rescan && deferred.is_empty());
    }

    /// Without the folder's change (it was lost), the file stays until the next scan, which the
    /// waiting change asks for once it has waited long enough.
    #[test]
    fn a_waiting_change_whose_folder_change_is_lost_asks_for_a_rescan() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.delete(r"docs\old");
        let mut deferred = Deferred::default();
        let mut rescan = false;
        for batch in 0..=DEFERRED_BATCHES {
            let changes = if batch == 0 { vec![path(r"docs\old\a.txt")] } else { Vec::new() };
            rescan = v.apply(&changes, &mut deferred, &disk).unwrap().rescan;
            assert!(contents(&v).iter().any(|c| c.0 == r"T:\docs\old\a.txt"));
            assert_eq!(rescan, batch == DEFERRED_BATCHES);
        }
        assert!(rescan && deferred.is_empty());
    }

    /// A move into a folder the index does not have yet: adding that folder lists its contents,
    /// which already hold the moved item. The entry used to be moved next to that copy, which
    /// doubled it (and a moved folder's whole subtree) and the folder sizes.
    #[test]
    fn moving_into_a_new_folder_does_not_duplicate_a_file() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        let big = v.by_name.iter().copied().find(|&i| v.name(i) == "big.bin").unwrap();
        disk.put("new", dir());
        disk.put(r"new\deeper", dir());
        disk.rename("big.bin", r"new\deeper\big.bin");
        apply(&mut v, &disk, &[renamed("big.bin", r"new\deeper\big.bin")]);
        assert_eq!(v.full_path(big), r"T:\new\deeper\big.bin");
        assert_eq!(contents(&v).iter().filter(|c| c.0.ends_with("big.bin")).count(), 1);
        assert_eq!(v.entry(0).size, 100 + 5 + 300 + 1000);
    }

    #[test]
    fn moving_a_folder_into_a_new_folder_does_not_duplicate_it() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        let a = v.by_name.iter().copied().find(|&i| v.name(i) == "a.txt").unwrap();
        disk.put("new", dir());
        disk.rename(r"docs\old", r"new\old");
        apply(&mut v, &disk, &[renamed(r"docs\old", r"new\old")]);
        assert_eq!(v.full_path(a), r"T:\new\old\a.txt");
        assert_eq!(contents(&v).iter().filter(|c| c.0.ends_with("a.txt")).count(), 1);
        let new = v.by_name.iter().copied().find(|&i| v.name(i) == "new").unwrap();
        assert_eq!(v.entry(new).size, 5);
        assert_eq!(v.entry(0).size, 100 + 5 + 300 + 1000);
    }

    /// Many items with the same name in different folders (`index.js`, `.git`): each is found in
    /// its own folder.
    #[test]
    fn items_sharing_a_name_are_told_apart_by_folder() {
        let mut disk = FakeDisk::default();
        for d in 0..50 {
            disk.put(&format!("d{d}"), dir());
            disk.put(&format!(r"d{d}\index.js"), file(d, 1));
        }
        let mut v = disk.scan();
        let mut changes = Vec::new();
        for d in (0..50).step_by(7) {
            disk.put(&format!(r"d{d}\index.js"), file(1000 + d, 2));
            changes.push(path(&format!(r"d{d}\index.js")));
        }
        disk.rename(r"d1\index.js", r"d2\INDEX.js");
        changes.push(renamed(r"d1\index.js", r"d2\INDEX.js"));
        disk.delete(r"d3\index.js");
        changes.push(path(r"d3\index.js"));
        apply(&mut v, &disk, &changes);
        assert!(!apply(&mut v, &disk, &changes).changed);
    }

    #[test]
    fn folders_cannot_move_into_themselves() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        // Not a real rename (the disk did not do it), so it is reconciled instead.
        apply(&mut v, &disk, &[renamed("docs", r"docs\old\docs")]);
        disk.rename("docs", r"src\docs");
        apply(&mut v, &disk, &[renamed("docs", r"src\docs")]);
    }

    #[test]
    fn files_and_folders_can_swap_kinds() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.delete("src");
        disk.put("src", file(1, 1));
        apply(&mut v, &disk, &[path("src")]);
        disk.delete("big.bin");
        disk.put("big.bin", dir());
        disk.put(r"big.bin\in.txt", file(2, 2));
        apply(&mut v, &disk, &[path("big.bin")]);
    }

    /// Many changes in one batch, some depending on each other, in an unhelpful order.
    #[test]
    fn mixed_batches_end_up_like_a_scan() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put("x", dir());
        disk.put(r"x\1.txt", file(1, 1));
        disk.rename(r"docs\readme.md", r"x\readme.md");
        disk.delete(r"docs\old");
        disk.put(r"src\main.rs", file(301, 99));
        disk.rename("x", "y");
        let changes = [
            path(r"x\1.txt"),
            renamed(r"docs\readme.md", r"x\readme.md"),
            path(r"docs\old\a.txt"),
            path(r"docs\old"),
            path(r"src\main.rs"),
            renamed("x", "y"),
            path("x"),
        ];
        apply(&mut v, &disk, &changes);
    }

    #[test]
    fn churn_is_compacted_and_still_caches() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        v.volume_id = 0x1234_5678;
        for round in 0..20 {
            let name = format!(r"src\tmp{round}.txt");
            disk.put(&name, file(round, round as i64));
            apply(&mut v, &disk, &[path(&name)]);
            disk.delete(&name);
            apply(&mut v, &disk, &[path(&name)]);
        }
        assert!(v.slots() < 20, "unused slots were not reclaimed: {}", v.slots());
        // A compacted index whose volume id was dropped was saved as another volume's cache.
        assert_eq!(v.volume_id, 0x1234_5678);

        let dir = std::env::temp_dir().join(format!("anything-test-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file_path = dir.join("T.idx");
        disk.put(r"docs\new.txt", file(1, 1));
        disk.delete(r"docs\old");
        apply(&mut v, &disk, &[path(r"docs\new.txt"), path(r"docs\old")]);
        v.save(&file_path).unwrap();
        let loaded = VolumeIndex::load(&file_path, 'T').unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(contents(&loaded), contents(&v));
        assert_eq!(loaded.volume_id, 0x1234_5678);
    }

    /// The same when the change came in the batch before the move: it was checked when the new
    /// folder already stood at the old path, which removed the file.
    #[test]
    fn a_moved_folder_whose_old_name_is_taken_again_is_read_again() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put(r"docs\old\a.txt", file(55, 40));
        disk.rename(r"docs\old", "older");
        disk.put(r"docs\old", dir());
        let mut deferred = Deferred::default();
        v.apply(&[path(r"docs\old\a.txt")], &mut deferred, &disk).unwrap();
        apply_after(&mut v, &disk, &[renamed(r"docs\old", "older"), path(r"docs\old")], &mut deferred);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\older\a.txt" && c.2 == 55));
    }

    /// A → B, B → C, and a new A, all before the batch is applied: the first rename cannot be
    /// followed (B is gone), and the new A kept the moved folder's contents in the index.
    #[test]
    fn a_folder_renamed_twice_whose_old_name_is_taken_again_loses_its_old_contents() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.rename(r"docs\old", "b");
        disk.rename("b", "c");
        disk.put(r"docs\old", dir());
        apply(&mut v, &disk, &[renamed(r"docs\old", "b"), renamed("b", "c"), path(r"docs\old")]);
        assert!(!contents(&v).iter().any(|c| c.0 == r"T:\docs\old\a.txt"));
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\c\a.txt"));
    }

    /// A change reported many times while it waits is kept once.
    #[test]
    fn a_waiting_change_is_kept_once() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.rename(r"docs\old", "older");
        let mut deferred = Deferred::default();
        let changes = vec![path(r"docs\old\a.txt"); 1000];
        v.apply(&changes, &mut deferred, &disk).unwrap();
        v.apply(&changes, &mut deferred, &disk).unwrap();
        assert_eq!(deferred.paths.len(), 1);
        apply_after(&mut v, &disk, &[renamed(r"docs\old", "older")], &mut deferred);
        assert!(deferred.is_empty());
    }

    /// A file changed, then its folder moved, and a new folder made with the old name, all
    /// before the batch is applied: the change used to be checked at the old path, where the new
    /// folder has no such file, so the file was removed and the moved folder lacked it.
    #[test]
    fn changes_follow_a_moved_folder_whose_old_name_is_taken_again() {
        let mut disk = sample_disk();
        let mut v = disk.scan();
        disk.put(r"docs\old\a.txt", file(55, 40));
        disk.rename(r"docs\old", "older");
        disk.put(r"docs\old", dir());
        apply(&mut v, &disk, &[path(r"docs\old\a.txt"), renamed(r"docs\old", "older"), path(r"docs\old")]);
        assert!(contents(&v).iter().any(|c| c.0 == r"T:\older\a.txt" && c.2 == 55));
    }

    /// A drive big enough that patching its index takes large tables. The index
    /// ([`BigDisk::index`]) lacks `new`, still has `gone`, and has `renamed` as `f7`.
    struct BigDisk;

    impl BigDisk {
        const OLD: usize = 110_000;
        const NEW: usize = 30_000;

        fn index() -> VolumeIndex {
            let mut b = VolumeBuilder::new('T');
            let old = b.push("old", 0, ATTR_DIRECTORY, 0, 1);
            for i in 0..Self::OLD {
                b.push(&format!("f{i}"), old, 0x20, 1, 1);
            }
            let gone = b.push("gone", 0, ATTR_DIRECTORY, 0, 1);
            b.push("below.txt", gone, 0x20, 1, 1);
            b.finish(Source::Walk, Duration::ZERO).unwrap()
        }
    }

    impl Disk for BigDisk {
        fn stat(&self, path: &str) -> Stat {
            match path {
                "" | "old" | "new" => Stat::Found(dir()),
                r"old\renamed" => Stat::Found(file(2, 2)),
                _ => Stat::Missing,
            }
        }

        fn list(&self, path: &str) -> Result<Option<Vec<(String, Meta)>>, OutOfMemory> {
            let mut out = Vec::new();
            for i in 0..if path == "new" { Self::NEW } else { 0 } {
                try_push(&mut out, (format!("g{i}"), file(3, 3)))?;
            }
            Ok(Some(out))
        }
    }

    /// Running out of memory while followed changes were applied, or while the index was copied
    /// for that, ended the process. Each large allocation is refused in turn: the patch says so,
    /// or does without it.
    #[test]
    fn running_out_of_memory_while_patching_is_an_error() {
        use crate::index::tests::refusing;
        let index = BigDisk::index();
        let batches = [
            (vec![Change::Added("new".into()), path("gone")], BigDisk::OLD + 1 + BigDisk::NEW + 1),
            (vec![renamed(r"old\f7", r"old\renamed")], BigDisk::OLD + 3),
        ];
        for (changes, expected) in batches {
            let mut failed = 0;
            for refuse in 1.. {
                let (result, refused) = refusing(refuse, || {
                    let mut v = index.try_clone()?;
                    v.apply(&changes, &mut Deferred::default(), &BigDisk)?;
                    Ok::<_, OutOfMemory>(v)
                });
                match result {
                    Ok(v) => {
                        check_tree(&v.entries).unwrap();
                        check_orders(&v.entries, &v.lower, &v.by_name, &v.by_path, &v.by_size, &v.by_date).unwrap();
                        assert_eq!(v.len(), expected);
                    }
                    Err(OutOfMemory) => failed += 1,
                }
                if !refused {
                    break;
                }
            }
            // The seven tables of the copy, the marks and the four orders at least.
            assert!(failed >= 12, "only {failed} allocations were refused");
        }
    }

    /// Path order merges are checked against a full sort on a wider tree.
    #[test]
    fn path_order_merges_match_a_full_sort() {
        let mut disk = FakeDisk::default();
        for d in ["a", "a b", "a-b", "ab", "b"] {
            disk.put(d, dir());
            disk.put(&format!(r"{d}\z"), dir());
            disk.put(&format!(r"{d}\z\f1"), file(1, 1));
        }
        let mut v = disk.scan();
        let mut changes = Vec::new();
        for d in ["a", "a b", "ab"] {
            for name in ["0", "m", "zz", "Z"] {
                let p = format!(r"{d}\z\{name}");
                disk.put(&p, file(2, 2));
                changes.push(path(&p));
            }
            let p = format!(r"{d}\new");
            disk.put(&p, dir());
            changes.push(path(&p));
        }
        apply(&mut v, &disk, &changes);
    }
}
