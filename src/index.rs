//! In-memory file index: one [`VolumeIndex`] per drive, stored as compact arrays so that
//! millions of entries can be scanned per keystroke.

use crate::memory::{try_filled, try_room};
use crate::util::{SEP, volume_name};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::TryReserveError;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_normalization::{UnicodeNormalization, is_nfc};

/// Live updates follow the drive's changes on Windows only.
#[cfg(windows)]
pub mod patch;

/// Parent value of a volume's root entry.
pub const NONE: u32 = u32::MAX;

pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_REPARSE_POINT: u32 = 0x400;

/// Path depth that [`VolumeIndex::write_path`] handles without allocating.
const CHAIN_STACK: usize = 512;

/// `idx` and its ancestors up to, but not including, the root. A chain detached from the root
/// (it reaches an entry with no parent, such as a slot `VolumeBuilder::set` never filled) ends
/// at that entry, as it does in `write_path`'s first loop. The count bound only matters if the
/// links were corrupt; it stops a loop rather than truncating a valid path.
fn ancestors(entries: &[Entry], idx: u32) -> impl Iterator<Item = u32> + '_ {
    // `successors` computes the next item as it yields the current one, so the parent of every
    // yielded id is looked up, including `NONE`, which `get` turns into the end.
    std::iter::successors(Some(idx), |&i| entries.get(i as usize).map(|e| e.parent))
        .take_while(|&i| i != 0 && (i as usize) < entries.len())
        .take(entries.len())
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Entry {
    name_off: u32,
    lower_off: u32,
    pub parent: u32,
    name_len: u16,
    lower_len: u16,
    /// Windows file attributes (`FILE_ATTRIBUTE_*`).
    pub attrs: u32,
    /// File size, or the total size of everything below a directory.
    pub size: u64,
    /// Last write time as a Windows FILETIME (100 ns ticks since 1601), 0 when unknown.
    pub mtime: i64,
}

impl Entry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        self.attrs & ATTR_DIRECTORY != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    /// Read directly from the NTFS master file table.
    Mft,
    /// Built by walking the directory tree.
    Walk,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Mft => "NTFS MFT",
            Source::Walk => "folder scan",
        }
    }
}

#[derive(Clone)]
pub struct VolumeIndex {
    pub letter: char,
    /// Which volume the index was built from (its serial number; on Linux and macOS the root's
    /// device), 0 if unknown. A cache is only used for the volume it was built from, not for
    /// another one that now has the same letter.
    pub volume_id: u64,
    pub source: Source,
    /// When the scan this index comes from started; live updates (see [`patch`]) keep it.
    pub built_at: SystemTime,
    pub build_time: Duration,
    names: String,
    lower: String,
    entries: Vec<Entry>,
    /// Entry ids (root excluded) in ascending order of each sort key.
    pub by_name: Vec<u32>,
    pub by_path: Vec<u32>,
    pub by_size: Vec<u32>,
    pub by_date: Vec<u32>,
    /// Bytes of the name arenas that no entry uses any more (renamed or removed by live updates).
    #[cfg_attr(not(windows), allow(dead_code))]
    dead_name_bytes: usize,
}

impl VolumeIndex {
    /// Number of searchable entries (the root is not counted).
    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    /// Number of entry slots (ids run from 0 to this, exclusive), the root included.
    pub fn slots(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn entry(&self, idx: u32) -> &Entry {
        &self.entries[idx as usize]
    }

    #[inline]
    pub fn name(&self, idx: u32) -> &str {
        let e = &self.entries[idx as usize];
        arena_str(&self.names, e.name_off, e.name_len).unwrap_or("")
    }

    #[inline]
    pub fn lower_name(&self, idx: u32) -> &str {
        let e = &self.entries[idx as usize];
        arena_str(&self.lower, e.lower_off, e.lower_len).unwrap_or("")
    }

    /// Appends the full path of `idx` (e.g. `C:\Users\me\file.txt`) to `buf`, however deep.
    /// Parent links are acyclic and end at the root (checked when a cache is loaded); a chain
    /// detached from the root is written from its topmost entry, however deep.
    pub fn write_path(&self, idx: u32, buf: &mut String, lowercase: bool) {
        let mut stack = [0u32; CHAIN_STACK];
        let mut depth = 0;
        let mut cur = idx;
        while cur != 0 && cur != NONE && depth < CHAIN_STACK {
            stack[depth] = cur;
            depth += 1;
            cur = self.entries[cur as usize].parent;
        }
        // Deeper paths are rare: continue the chain on the heap instead of cutting it short.
        let mut heap = Vec::new();
        if cur != 0 && cur != NONE {
            heap.extend_from_slice(&stack);
            heap.extend(ancestors(&self.entries, cur));
        }
        let chain = if heap.is_empty() { &stack[..depth] } else { &heap[..] };
        if cfg!(windows) {
            buf.push(if lowercase { self.letter.to_ascii_lowercase() } else { self.letter });
            buf.push(':');
        }
        if chain.is_empty() {
            buf.push(SEP);
        }
        for &id in chain.iter().rev() {
            buf.push(SEP);
            buf.push_str(if lowercase { self.lower_name(id) } else { self.name(id) });
        }
    }

    pub fn full_path(&self, idx: u32) -> String {
        let mut s = String::with_capacity(96);
        self.write_path(idx, &mut s, false);
        s
    }

    /// Path of the folder containing `idx`.
    pub fn parent_path(&self, idx: u32) -> String {
        let parent = self.entries[idx as usize].parent;
        if parent == NONE {
            return String::new();
        }
        self.full_path(parent)
    }

    pub fn order(&self, key: SortKey) -> &[u32] {
        match key {
            SortKey::Name => &self.by_name,
            SortKey::Path => &self.by_path,
            SortKey::Size => &self.by_size,
            SortKey::Modified => &self.by_date,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Path,
    Size,
    Modified,
}

/// A consistent snapshot of every indexed volume, sorted by drive letter.
#[derive(Clone, Default)]
pub struct Index {
    pub volumes: Vec<Arc<VolumeIndex>>,
}

impl Index {
    pub fn total_entries(&self) -> usize {
        self.volumes.iter().map(|v| v.len()).sum()
    }

    pub fn volume(&self, vol: u8) -> &VolumeIndex {
        &self.volumes[vol as usize]
    }

    /// Returns a new snapshot with `volume` added or replacing the one for the same drive.
    pub fn with_volume(&self, volume: Arc<VolumeIndex>) -> Index {
        let mut volumes: Vec<_> = self
            .volumes
            .iter()
            .filter(|v| v.letter != volume.letter)
            .cloned()
            .collect();
        volumes.push(volume);
        volumes.sort_by_key(|v| v.letter);
        Index { volumes }
    }

    pub fn without_volume(&self, letter: char) -> Index {
        Index {
            volumes: self.volumes.iter().filter(|v| v.letter != letter).cloned().collect(),
        }
    }
}

// ─── Building ───────────────────────────────────────────────────────────────

pub struct VolumeBuilder {
    letter: char,
    names: String,
    lower: String,
    entries: Vec<Entry>,
    /// Largest size of each name arena: entries address names with `u32` offsets.
    arena_limit: usize,
    /// Why the first entry that could not be stored was not. Nothing is kept from then on; see
    /// [`VolumeBuilder::check_capacity`].
    failed: Option<NoRoom>,
}

/// Why an entry could not be stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoRoom {
    /// The name arenas are full: entries address names with `u32` offsets.
    Names,
    Memory,
}

impl From<TryReserveError> for NoRoom {
    fn from(_: TryReserveError) -> Self {
        NoRoom::Memory
    }
}

impl VolumeBuilder {
    /// Creates a builder whose entry 0 is the volume root.
    pub fn new(letter: char) -> Self {
        let mut b = Self {
            letter,
            names: String::new(),
            lower: String::new(),
            entries: Vec::new(),
            arena_limit: u32::MAX as usize,
            failed: None,
        };
        b.push(&volume_name(letter), NONE, ATTR_DIRECTORY, 0, 0);
        b
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Makes room for `entries` more entries with `name_bytes` bytes of names in all, or fails
    /// when the memory is not available, instead of aborting the process while pushing them.
    /// Only the NTFS reader and live updates know this up front, and they run on Windows only.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn reserve(&mut self, entries: usize, name_bytes: usize) -> Result<(), TryReserveError> {
        self.entries.try_reserve(entries)?;
        self.names.try_reserve(name_bytes)?;
        self.lower.try_reserve(name_bytes)
    }

    /// Fails when some entry could not be stored: its name did not fit the name arenas (more than
    /// 4 GiB of names), whose `u32` offsets would wrap onto other names (MIN-04), or the memory
    /// for it was not available.
    pub fn check_capacity(&self) -> io::Result<()> {
        match self.failed {
            None => Ok(()),
            Some(NoRoom::Names) => Err(io::Error::other("the drive has more than 4 GiB of file names")),
            Some(NoRoom::Memory) => Err(no_memory()),
        }
    }

    /// Remembers why an entry could not be stored, and frees the tables: they are of no use any
    /// more, and whoever reports the failure needs memory too.
    fn fail(&mut self, why: NoRoom) {
        self.failed = Some(why);
        self.names = String::new();
        self.lower = String::new();
        self.entries = Vec::new();
    }

    fn make_entry(&mut self, name: &str, parent: u32, attrs: u32, size: u64, mtime: i64) -> Result<Entry, NoRoom> {
        let n = store_name(&mut self.names, &mut self.lower, self.arena_limit, name)?;
        Ok(Entry {
            name_off: n.name_off,
            lower_off: n.lower_off,
            parent,
            name_len: n.name_len,
            lower_len: n.lower_len,
            attrs,
            size,
            mtime,
        })
    }

    /// Stores an entry and returns its id, which means nothing once [`VolumeBuilder::check_capacity`]
    /// fails.
    pub fn push(&mut self, name: &str, parent: u32, attrs: u32, size: u64, mtime: i64) -> u32 {
        let id = self.entries.len() as u32;
        self.store(id, name, parent, attrs, size, mtime);
        id
    }

    /// Stores an entry at a pre-assigned id, growing the table as needed. A name that is not one
    /// path component (see [`valid_name`]) is stored as `?`, as the NTFS reader does, so the
    /// saved cache stays loadable.
    pub fn set(&mut self, idx: u32, name: &str, parent: u32, attrs: u32, size: u64, mtime: i64) {
        let name = if valid_name(name) { name } else { "?" };
        self.store(idx, name, parent, attrs, size, mtime);
    }

    fn store(&mut self, idx: u32, name: &str, parent: u32, attrs: u32, size: u64, mtime: i64) {
        if self.failed.is_some() {
            return;
        }
        let idx = idx as usize;
        let missing = (idx + 1).saturating_sub(self.entries.len());
        let room = self.entries.try_reserve(missing).map_err(NoRoom::from);
        match room.and_then(|()| self.make_entry(name, parent, attrs, size, mtime)) {
            Ok(e) => {
                if missing > 0 {
                    self.entries.resize(idx + 1, Entry { parent: NONE, ..Entry::default() });
                }
                self.entries[idx] = e;
            }
            Err(why) => self.fail(why),
        }
    }

    /// Sums up the folder sizes and sorts the entries. Fails when the memory for that is not
    /// available, instead of aborting the process: the tables take hundreds of megabytes on a
    /// drive with millions of files.
    /// `build_time`: how long the scan took until now.
    pub fn finish(mut self, source: Source, build_time: Duration) -> io::Result<VolumeIndex> {
        // Changes since the scan started may be missing, so that is how old the index is.
        let now = SystemTime::now();
        let built_at = now.checked_sub(build_time).unwrap_or(now);
        self.check_capacity()?;
        compute_folder_sizes(&mut self.entries)?;

        let entries = &self.entries;
        let lower = &self.lower;
        let lower_of = |i: u32| -> &str {
            let e = &entries[i as usize];
            lower
                .get(e.lower_off as usize..e.lower_off as usize + e.lower_len as usize)
                .unwrap_or("")
        };

        // Entry 0 is the root; ids left unfilled by `set` have no parent.
        let ids = try_ids(|| (1..entries.len() as u32).filter(|&i| entries[i as usize].parent != NONE))?;
        let copy = || try_ids(|| ids.iter().copied());

        // One sort at a time: each already uses every core, and running them side by side
        // multiplied the threads and the merge buffers by four.
        // Equal names are ordered by folder, so live updates find a folder's child by binary
        // search however many items share its name.
        let mut by_name = copy()?;
        par_sort_by(&mut by_name, |&a, &b| by_name_order(entries, &lower_of, a, b));
        let mut by_path = copy()?;
        {
            let rank = directory_ranks(entries, &lower_of)?;
            par_sort_by(&mut by_path, |&a, &b| {
                let pa = rank[entries[a as usize].parent as usize];
                let pb = rank[entries[b as usize].parent as usize];
                pa.cmp(&pb).then_with(|| lower_of(a).cmp(lower_of(b))).then(a.cmp(&b))
            });
        }
        let mut by_size = copy()?;
        par_sort_by(&mut by_size, |&a, &b| entries[a as usize].size.cmp(&entries[b as usize].size).then(a.cmp(&b)));
        let mut by_date = ids;
        par_sort_by(&mut by_date, |&a, &b| entries[a as usize].mtime.cmp(&entries[b as usize].mtime).then(a.cmp(&b)));

        Ok(VolumeIndex {
            letter: self.letter,
            volume_id: 0,
            source,
            built_at,
            build_time,
            names: self.names,
            lower: self.lower,
            entries: self.entries,
            by_name,
            by_path,
            by_size,
            by_date,
            dead_name_bytes: 0,
        })
    }
}

fn no_memory() -> io::Error {
    io::Error::new(io::ErrorKind::OutOfMemory, "not enough memory for the index")
}

fn out_of_memory(_: TryReserveError) -> io::Error {
    no_memory()
}

/// The ids `make` lists, in a vector of exactly their number. They are listed twice, to count
/// them first.
fn try_ids<I: Iterator<Item = u32>>(make: impl Fn() -> I) -> io::Result<Vec<u32>> {
    let mut v = try_room(make().count()).map_err(out_of_memory)?;
    v.extend(make());
    Ok(v)
}

/// Whether `name` can be one component of a path: not empty, `.` or `..`, and without a separator,
/// `:` (on Windows) or NUL. The folder scan never lists anything else, and the NTFS reader
/// substitutes such names. A cache holding one would make a displayed name stand for a different
/// path (FC-17): `x:y` in a folder names the stream `y` of the sibling file `x`, even through a
/// `\\?\` path. Elsewhere `\` and `:` are ordinary characters of file names.
pub fn valid_name(name: &str) -> bool {
    let forbidden: &[char] = if cfg!(windows) { &['\\', '/', ':', '\0'] } else { &['/', '\0'] };
    !name.is_empty() && name != "." && name != ".." && !name.contains(forbidden)
}

/// The `len` bytes at `off` in a name arena, if they lie inside it on character boundaries.
#[inline]
fn arena_str(arena: &str, off: u32, len: u16) -> Option<&str> {
    let start = off as usize;
    arena.get(start..start.checked_add(len as usize)?)
}

/// Where [`store_name`] put a name and its lowercase form.
struct StoredName {
    name_off: u32,
    name_len: u16,
    lower_off: u32,
    lower_len: u16,
}

/// The name order: lowercase name, then parent folder, then id.
fn by_name_order<'a>(entries: &[Entry], lower_of: &impl Fn(u32) -> &'a str, a: u32, b: u32) -> Ordering {
    lower_of(a)
        .cmp(lower_of(b))
        .then(entries[a as usize].parent.cmp(&entries[b as usize].parent))
        .then(a.cmp(&b))
}

/// `text` with composed characters (Unicode NFC): `ü` rather than `u` and a combining `¨`. Names
/// made on a Mac are often stored decomposed, while keyboards type composed characters.
pub fn compose(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || is_nfc(text) { Cow::Borrowed(text) } else { Cow::Owned(text.nfc().collect()) }
}

/// The form of names and query text that is compared without case: lowercase, with `σ` for every
/// lowercase sigma, and composed (see [`compose`]). (`str::to_lowercase` turns a `Σ` at the end
/// of a word into `ς`, so whether it matched depended on what follows it in the name.) Names are
/// stored in this form, so a change to it needs a new [`CACHE_MAGIC`] version.
pub fn fold_case(text: &str) -> Cow<'_, str> {
    if !text.is_ascii() {
        let lower = text.chars().flat_map(char::to_lowercase);
        let lower: String = lower.map(|c| if c == 'ς' { 'σ' } else { c }).collect();
        Cow::Owned(if is_nfc(&lower) { lower } else { lower.nfc().collect() })
    } else if text.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(text.to_ascii_lowercase())
    } else {
        Cow::Borrowed(text)
    }
}

/// The lowercase form [`store_name`] stores for `name`, which live updates look names up by.
/// Cut to `u16::MAX` bytes on a character boundary.
#[cfg(windows)]
fn lower_key(name: &str) -> Cow<'_, str> {
    // Names outside ASCII may grow when lowercased.
    let lowered = fold_case(truncate_name(name));
    if lowered.len() <= u16::MAX as usize {
        return lowered;
    }
    let mut end = u16::MAX as usize;
    while !lowered.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(lowered[..end].to_owned())
}

/// Appends `name` (truncated) and its lowercase form to the arenas, or fails, leaving them as they
/// were, when either would grow past `limit` bytes or the memory is not available.
fn store_name(names: &mut String, lower: &mut String, limit: usize, name: &str) -> Result<StoredName, NoRoom> {
    let name = truncate_name(name);
    // ASCII names (nearly all) are lowercased in place, without allocating; others may change
    // length.
    let lowered = (!name.is_ascii()).then(|| fold_case(name));
    let lowered_len = lowered.as_ref().map_or(name.len(), |l| l.len());
    if names.len() + name.len() > limit || lower.len() + lowered_len > limit {
        return Err(NoRoom::Names);
    }
    names.try_reserve(name.len())?;
    lower.try_reserve(lowered_len)?;
    let name_off = names.len() as u32;
    names.push_str(name);
    let lower_off = lower.len() as u32;
    match &lowered {
        Some(l) => lower.push_str(l),
        None => lower.extend(name.bytes().map(|b| b.to_ascii_lowercase() as char)),
    }
    // Lowercasing can lengthen a name; cut on a character boundary so the range stays valid.
    let mut lower_end = lower.len().min(lower_off as usize + u16::MAX as usize);
    while !lower.is_char_boundary(lower_end) {
        lower_end -= 1;
    }
    Ok(StoredName { name_off, name_len: name.len() as u16, lower_off, lower_len: (lower_end - lower_off as usize) as u16 })
}

fn truncate_name(name: &str) -> &str {
    if name.len() <= u16::MAX as usize {
        return name;
    }
    let mut end = u16::MAX as usize;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Replaces directory sizes with the total size of the files below them.
fn compute_folder_sizes(entries: &mut [Entry]) -> io::Result<()> {
    let n = entries.len();
    // Each folder starts with the sizes of the files directly inside it.
    let mut total = try_filled(n, 0u64).map_err(out_of_memory)?;
    for e in entries.iter().filter(|e| !e.is_dir() && e.parent != NONE) {
        let p = e.parent as usize;
        total[p] = total[p].saturating_add(e.size);
    }

    // Link every folder to its children, then list the folders level by level from the roots.
    // A folder's descendants always come after it, so walking the list backwards adds each
    // folder's finished total into its parent once: linear time, however deep the tree.
    let mut head = try_filled(n, NONE).map_err(out_of_memory)?;
    let mut next = try_filled(n, NONE).map_err(out_of_memory)?;
    for (d, e) in entries.iter().enumerate() {
        if e.is_dir() && e.parent != NONE {
            next[d] = head[e.parent as usize];
            head[e.parent as usize] = d as u32;
        }
    }
    // Every folder is listed at most once: it has one parent.
    let mut order: Vec<u32> = try_room(entries.iter().filter(|e| e.is_dir()).count()).map_err(out_of_memory)?;
    order.extend((0..n as u32).filter(|&i| entries[i as usize].is_dir() && entries[i as usize].parent == NONE));
    let mut listed = 0;
    while let Some(&d) = order.get(listed) {
        listed += 1;
        let mut c = head[d as usize];
        while c != NONE {
            order.push(c);
            c = next[c as usize];
        }
    }
    for &d in order.iter().rev() {
        let p = entries[d as usize].parent;
        if p != NONE {
            total[p as usize] = total[p as usize].saturating_add(total[d as usize]);
        }
    }
    for (e, t) in entries.iter_mut().zip(total) {
        if e.is_dir() {
            e.size = t;
        }
    }
    Ok(())
}

/// Rank of every directory in full-path order (only directory slots are meaningful).
///
/// Folders are ordered by their chain of names from the root, compared name by name (a folder
/// before its subfolders, siblings by name). This is computed by a pre-order walk, so no paths are
/// built and the cost is O(n log n) however deep the tree (FC-12). It differs from sorting the
/// full path text only where one sibling's name is a prefix of another's (`a` and `a b`), where
/// the text order would interleave a folder's subfolders with its sibling's contents.
/// Folders not reachable from the root (only possible in corrupt data) are numbered last.
fn directory_ranks<'a>(entries: &[Entry], lower_of: &(impl Fn(u32) -> &'a str + Sync)) -> io::Result<Vec<u32>> {
    let n = entries.len();
    let mut kids = try_ids(|| (0..n as u32).filter(|&i| entries[i as usize].is_dir() && entries[i as usize].parent != NONE))?;
    kids.sort_unstable_by(|&a, &b| {
        entries[a as usize]
            .parent
            .cmp(&entries[b as usize].parent)
            .then_with(|| lower_of(a).cmp(lower_of(b)))
            .then(a.cmp(&b))
    });
    // The children of folder `p` are `kids[first[p]..first[p] + count[p]]`.
    let mut first = try_filled(n, 0u32).map_err(out_of_memory)?;
    let mut count = try_filled(n, 0u32).map_err(out_of_memory)?;
    for (pos, &d) in kids.iter().enumerate() {
        let p = entries[d as usize].parent as usize;
        if count[p] == 0 {
            first[p] = pos as u32;
        }
        count[p] += 1;
    }

    let mut rank = try_filled(n, 0u32).map_err(out_of_memory)?;
    let mut seen = try_filled(n, false).map_err(out_of_memory)?;
    let mut next_rank = 0u32;
    // The root, and every other folder at most once: it has one parent.
    let mut stack: Vec<u32> = try_room(kids.len() + 1).map_err(out_of_memory)?;
    stack.push(0);
    while let Some(d) = stack.pop() {
        let di = d as usize;
        if seen[di] {
            continue;
        }
        seen[di] = true;
        rank[di] = next_rank;
        next_rank += 1;
        let start = first[di] as usize;
        for &k in kids[start..start + count[di] as usize].iter().rev() {
            stack.push(k);
        }
    }
    for i in 0..n {
        if !seen[i] && entries[i].is_dir() {
            rank[i] = next_rank;
            next_rank += 1;
        }
    }
    Ok(rank)
}

pub fn thread_count() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 32)
}

/// Parallel sort: sorts chunks on separate threads, then merges runs pairwise in parallel. What
/// a thread that cannot be started should have done is done on this one: a panic here would end
/// the indexing job with the drive shown as indexing for good. Without the memory to merge, the
/// whole is sorted in place, on this thread.
pub fn par_sort_by<F>(v: &mut Vec<u32>, cmp: F)
where
    F: Fn(&u32, &u32) -> Ordering + Sync,
{
    let threads = thread_count();
    let merged = if v.len() < 100_000 || threads == 1 { None } else { try_filled(v.len(), 0u32).ok() };
    let Some(mut dst) = merged else {
        v.sort_unstable_by(&cmp);
        return;
    };
    let chunk = v.len().div_ceil(threads);
    let mut left = Vec::new();
    std::thread::scope(|s| {
        for (i, part) in v.chunks_mut(chunk).enumerate() {
            let cmp = &cmp;
            if std::thread::Builder::new().spawn_scoped(s, move || part.sort_unstable_by(cmp)).is_err() {
                left.push(i);
            }
        }
    });
    for i in left {
        v.chunks_mut(chunk).nth(i).expect("a chunk just counted").sort_unstable_by(&cmp);
    }

    let len = v.len();
    let mut runs: Vec<(usize, usize)> = (0..len).step_by(chunk).map(|s| (s, (s + chunk).min(len))).collect();
    let mut src = std::mem::take(v);
    while runs.len() > 1 {
        let mut next = Vec::with_capacity(runs.len().div_ceil(2));
        let mut left = Vec::new();
        std::thread::scope(|s| {
            let mut rest: &mut [u32] = &mut dst;
            for pair in runs.chunks(2) {
                let (start, end) = (pair[0].0, pair[pair.len() - 1].1);
                let (out, tail) = rest.split_at_mut(end - start);
                rest = tail;
                next.push((start, end));
                let src = &src;
                let cmp = &cmp;
                if let [a, b] = pair {
                    let (a, b) = (*a, *b);
                    let merge = move || merge_into(&src[a.0..a.1], &src[b.0..b.1], out, cmp);
                    if std::thread::Builder::new().spawn_scoped(s, merge).is_err() {
                        left.push((a, b));
                    }
                } else {
                    out.copy_from_slice(&src[start..end]);
                }
            }
        });
        for (a, b) in left {
            merge_into(&src[a.0..a.1], &src[b.0..b.1], &mut dst[a.0..b.1], &cmp);
        }
        std::mem::swap(&mut src, &mut dst);
        runs = next;
    }
    *v = src;
}

fn merge_into<F>(a: &[u32], b: &[u32], out: &mut [u32], cmp: &F)
where
    F: Fn(&u32, &u32) -> Ordering,
{
    let (mut i, mut j) = (0, 0);
    for slot in out.iter_mut() {
        if j >= b.len() || (i < a.len() && cmp(&a[i], &b[j]) != Ordering::Greater) {
            *slot = a[i];
            i += 1;
        } else {
            *slot = b[j];
            j += 1;
        }
    }
}

// ─── Disk cache ─────────────────────────────────────────────────────────────

/// Version 4 orders equal names by folder (see [`by_name_order`]), version 5 stores lowercase
/// names as [`fold_case`] makes them.
const CACHE_MAGIC: &[u8; 8] = b"FFSIDX\0\x05";
/// Largest cache file that is read: about 40 million entries at roughly 100 bytes each.
const MAX_CACHE_BYTES: u64 = 4 << 30;
/// Most entries a cache may hold, the NTFS reader's record limit. The file size alone allowed
/// over 100 million, whose parsed tables and checks need well over 12 GiB.
const MAX_CACHE_ENTRIES: usize = 64 << 20;
/// Serialized size of one [`Entry`].
const ENTRY_BYTES: usize = 36;

/// `%LOCALAPPDATA%\Anything` on Windows, `~/Library/Caches/Anything` on macOS, elsewhere
/// `$XDG_CACHE_HOME/anything`, by default `~/.cache/anything`, rather than the shared temporary
/// folder other users can write to.
pub fn data_dir() -> PathBuf {
    #[cfg(windows)]
    let (base, name) = (std::env::var_os("LOCALAPPDATA").map(PathBuf::from), "Anything");
    #[cfg(target_os = "macos")]
    let (base, name) = (
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library").join("Caches")),
        "Anything",
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    let (base, name) = (
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache"))),
        "anything",
    );
    base.unwrap_or_else(std::env::temp_dir).join(name)
}

/// Creates `dir` if needed and checks that neither it nor any of its ancestors inside
/// [`data_dir`] is a junction, symbolic link or other reparse point. The data folder is writable
/// by unelevated code of the same user, which could otherwise aim an elevated instance's cache
/// writes, staging cleanup and backups at a protected folder (FC-18).
pub fn ensure_own_dir(dir: &Path) -> io::Result<()> {
    ensure_own_dir_in(dir, &data_dir())
}

/// Deletes `dir` and everything in it, after the same checks as [`ensure_own_dir`] but without
/// creating anything: a junction on it or on a folder above it inside [`data_dir`] would
/// otherwise make the deletion empty the junction's target (FC-18). A missing folder is fine.
pub fn remove_own_dir(dir: &Path) -> io::Result<()> {
    remove_own_dir_in(dir, &data_dir())
}

fn remove_own_dir_in(dir: &Path, base: &Path) -> io::Result<()> {
    match check_own_dir_in(dir, base, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        checked => checked.and_then(|()| fs::remove_dir_all(dir)),
    }
}

/// [`ensure_own_dir`] with the data folder `base`.
fn ensure_own_dir_in(dir: &Path, base: &Path) -> io::Result<()> {
    check_own_dir_in(dir, base, true)
}

/// Checks `dir` and its ancestors inside `base` from the outermost down. With `create`, each
/// missing one is created only once its parent passed, so nothing is ever created through a link
/// (creating `dir` first made its missing folders inside the link's target); without, a missing
/// one is a `NotFound` error.
fn check_own_dir_in(dir: &Path, base: &Path, create: bool) -> io::Result<()> {
    let chain: Vec<&Path> = std::iter::once(dir).chain(dir.ancestors().skip(1).take_while(|d| d.starts_with(base))).collect();
    // The folders above the checked ones (such as `%LOCALAPPDATA%`) are not Anything's.
    if create && let Some(above) = chain.last().and_then(|d| d.parent()) {
        fs::create_dir_all(above)?;
    }
    for d in chain.into_iter().rev() {
        let meta = match fs::symlink_metadata(d) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                if let Err(e) = create_private_dir(d)
                    && e.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(e);
                }
                // Checked again: something else may have created it first.
                fs::symlink_metadata(d)?
            }
            meta => meta?,
        };
        if is_reparse_point(&meta) {
            return Err(io::Error::other(format!(
                "{} is a link or junction; Anything does not write through it",
                d.display()
            )));
        }
        if !meta.is_dir() {
            return Err(io::Error::other(format!("{} is not a folder", d.display())));
        }
    }
    Ok(())
}

/// Creates one of Anything's folders. On Linux and macOS only this user may enter it: it holds
/// copies of edited files and the names of every file. (On Windows it inherits the access of
/// `%LOCALAPPDATA%`, which is private already.)
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(dir)
    }
}

/// Makes the data folder of an earlier version private like a new one ([`create_private_dir`]):
/// 0.1.0 created it readable by every user. Nobody else can reach what is below it then.
#[cfg(unix)]
pub fn restrict_data_dir() -> io::Result<()> {
    restrict_dir(&data_dir())
}

/// Takes the access of other users to `dir` away. A missing folder is fine, and so is a link:
/// Anything does not use one ([`ensure_own_dir`]).
#[cfg(unix)]
fn restrict_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        meta => meta?,
    };
    if meta.is_dir() && meta.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & ATTR_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub fn cache_path(letter: char) -> PathBuf {
    let file = if cfg!(windows) { format!("{letter}.idx") } else { String::from("root.idx") };
    data_dir().join("index").join(file)
}

/// Serializes the check-then-rename step of saves in this process.
static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Staging files older than this are left over from a crash and are deleted.
const STALE_STAGING: Duration = Duration::from_secs(3600);

impl VolumeIndex {
    /// [`VolumeIndex::save_unless`] that is never superseded (tests and the benchmark).
    #[cfg(test)]
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.save_unless(path, &|| false).map(|_| ())
    }

    /// Writes the cache to `path` and returns whether it replaced it. The data goes to a staging
    /// file of its own (created exclusively, so concurrent saves never share or follow one) and
    /// is synced before it is renamed over `path`, so readers always see one whole snapshot.
    /// Nothing is replaced when `superseded` says a newer job owns this drive, or when `path`
    /// already holds a snapshot built later (by another instance): the newest snapshot wins.
    pub fn save_unless(&self, path: &Path, superseded: &dyn Fn() -> bool) -> io::Result<bool> {
        // Loading rejects such a cache, so writing it would only cost time and disk space.
        if self.entries.len() > MAX_CACHE_ENTRIES {
            return Err(io::Error::other("the drive has too many entries to cache (over 64 Mi)"));
        }
        // Long names can push a cache past the size loading accepts with fewer entries.
        if self.serialized_len() > MAX_CACHE_BYTES {
            return Err(io::Error::other("the drive's index is too large to cache (over 4 GiB)"));
        }
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        ensure_own_dir(dir)?;
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        remove_stale_staging(dir, &stem);
        let (tmp, file) = create_staging(dir, &stem)?;
        let result = self.write_to(file).and_then(|()| {
            let _one_at_a_time = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if superseded() || cached_build_secs(path, self.volume_id).is_some_and(|secs| secs > self.built_secs()) {
                return Ok(false);
            }
            fs::rename(&tmp, path).map(|()| true)
        });
        if !matches!(result, Ok(true)) {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn built_secs(&self) -> u64 {
        self.built_at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
    }

    fn write_to(&self, file: fs::File) -> io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, file);
        self.serialize(&mut w)?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()
    }

    /// How many bytes [`VolumeIndex::serialize`] writes, without writing them: the NTFS helper
    /// sends the length first and then streams the index, instead of holding a second copy.
    pub fn serialized_len(&self) -> u64 {
        let orders: u64 = [&self.by_name, &self.by_path, &self.by_size, &self.by_date].iter().map(|o| 8 + 4 * o.len() as u64).sum();
        CACHE_MAGIC.len() as u64
            + 4
            + 8
            + 1
            + 8
            + 8
            + 8
            + self.names.len() as u64
            + 8
            + self.lower.len() as u64
            + 8
            + self.entries.len() as u64 * ENTRY_BYTES as u64
            + orders
    }

    /// Writes the index in the cache format (also sent by the NTFS helper, see `mft_helper`).
    pub fn serialize(&self, w: &mut impl Write) -> io::Result<()> {
        {
            w.write_all(CACHE_MAGIC)?;
            w.write_all(&(self.letter as u32).to_le_bytes())?;
            w.write_all(&self.volume_id.to_le_bytes())?;
            w.write_all(&[matches!(self.source, Source::Mft) as u8])?;
            w.write_all(&self.built_secs().to_le_bytes())?;
            w.write_all(&(self.build_time.as_millis() as u64).to_le_bytes())?;
            for arena in [&self.names, &self.lower] {
                w.write_all(&(arena.len() as u64).to_le_bytes())?;
                w.write_all(arena.as_bytes())?;
            }
            w.write_all(&(self.entries.len() as u64).to_le_bytes())?;
            for e in &self.entries {
                w.write_all(&e.name_off.to_le_bytes())?;
                w.write_all(&e.lower_off.to_le_bytes())?;
                w.write_all(&e.parent.to_le_bytes())?;
                w.write_all(&e.name_len.to_le_bytes())?;
                w.write_all(&e.lower_len.to_le_bytes())?;
                w.write_all(&e.attrs.to_le_bytes())?;
                w.write_all(&e.size.to_le_bytes())?;
                w.write_all(&e.mtime.to_le_bytes())?;
            }
            for order in [&self.by_name, &self.by_path, &self.by_size, &self.by_date] {
                w.write_all(&(order.len() as u64).to_le_bytes())?;
                for id in order {
                    w.write_all(&id.to_le_bytes())?;
                }
            }
            Ok(())
        }
    }

    /// Reads the cache of drive `letter`. Anything malformed is an `InvalidData` error rather
    /// than a panic, so a corrupt or foreign cache is ignored and rebuilt. Without the memory for
    /// it, that is an error as well.
    pub fn load(path: &Path, letter: char) -> io::Result<VolumeIndex> {
        let data = read_with_budget(path, MAX_CACHE_BYTES)?;
        let index = Self::parse(&data, letter)?;
        // Free the file's bytes before the tree and order checks allocate their own tables.
        drop(data);
        index.check()?;
        Ok(index)
    }

    /// Parses an index in the cache format with every check [`VolumeIndex::load`] applies. Takes
    /// the bytes so it can free them before the tree and order checks, as `load` does.
    pub fn from_bytes(data: Vec<u8>, letter: char) -> io::Result<VolumeIndex> {
        let index = Self::parse(&data, letter)?;
        drop(data);
        index.check()?;
        Ok(index)
    }

    /// Parses the cache format, checking every range, id and length; [`VolumeIndex::check`]
    /// must still verify the tree and the sort orders.
    fn parse(data: &[u8], letter: char) -> io::Result<VolumeIndex> {
        if data.len() as u64 > MAX_CACHE_BYTES {
            return Err(invalid("index too large"));
        }
        let mut r = Reader { data, pos: 0 };
        if r.bytes(8)? != CACHE_MAGIC {
            return Err(invalid("unknown cache format"));
        }
        if char::from_u32(r.u32()?) != Some(letter) {
            return Err(invalid("cache belongs to another drive"));
        }
        let volume_id = r.u64()?;
        let source = match r.u8()? {
            0 => Source::Walk,
            1 => Source::Mft,
            _ => return Err(invalid("bad index source")),
        };
        let built_at = UNIX_EPOCH
            .checked_add(Duration::from_secs(r.u64()?))
            .ok_or_else(|| invalid("bad build timestamp"))?;
        let build_time = Duration::from_millis(r.u64()?);
        let names = r.string()?;
        let lower = r.string()?;

        let count = r.len()?;
        if count > MAX_CACHE_ENTRIES {
            return Err(invalid("too many entries in cache"));
        }
        if count == 0 || count.checked_mul(ENTRY_BYTES).is_none_or(|n| n > data.len()) {
            return Err(invalid("bad entry count"));
        }
        let mut entries = try_room(count).map_err(out_of_memory)?;
        for i in 0..count {
            let e = Entry {
                name_off: r.u32()?,
                lower_off: r.u32()?,
                parent: r.u32()?,
                name_len: r.u16()?,
                lower_len: r.u16()?,
                attrs: r.u32()?,
                size: r.u64()?,
                mtime: r.u64()? as i64,
            };
            if e.parent != NONE && e.parent as usize >= count {
                return Err(invalid("bad parent id"));
            }
            let (Some(name), Some(lower_name)) = (arena_str(&names, e.name_off, e.name_len), arena_str(&lower, e.lower_off, e.lower_len)) else {
                return Err(invalid("bad name range"));
            };
            // Every linked entry (all but the root and unfilled slots) is one path component, in
            // both arenas: the lowercased name is what path terms and the selection match on.
            if i != 0 && e.parent != NONE && !(valid_name(name) && valid_name(lower_name)) {
                return Err(invalid("bad name"));
            }
            entries.push(e);
        }
        if entries[0].parent != NONE || !entries[0].is_dir() {
            return Err(invalid("bad root entry"));
        }

        // Each order lists every entry that has a parent (so not the root) exactly once.
        let listed = entries.iter().skip(1).filter(|e| e.parent != NONE).count();
        let mut seen = try_filled(count, 0u8).map_err(out_of_memory)?;
        let mut orders = Vec::with_capacity(4);
        for pass in 1..=4u8 {
            if r.len()? != listed {
                return Err(invalid("bad order length"));
            }
            let raw = r.bytes(listed * 4)?;
            let mut order: Vec<u32> = try_room(listed).map_err(out_of_memory)?;
            order.extend(raw.as_chunks::<4>().0.iter().map(|&c| u32::from_le_bytes(c)));
            for &id in &order {
                let i = id as usize;
                if i == 0 || i >= count || entries[i].parent == NONE || seen[i] == pass {
                    return Err(invalid("bad order id"));
                }
                seen[i] = pass;
            }
            orders.push(order);
        }
        if r.pos != data.len() {
            return Err(invalid("trailing data in cache"));
        }
        let by_date = orders.pop().unwrap();
        let by_size = orders.pop().unwrap();
        let by_path = orders.pop().unwrap();
        let by_name = orders.pop().unwrap();
        Ok(VolumeIndex {
            letter,
            volume_id,
            source,
            built_at,
            build_time,
            names,
            lower,
            entries,
            by_name,
            by_path,
            by_size,
            by_date,
            dead_name_bytes: 0,
        })
    }

    /// The checks of a parsed cache that need tables of their own: every entry reaches the root,
    /// and the orders are sorted the way [`VolumeBuilder::finish`] sorts them.
    fn check(&self) -> io::Result<()> {
        check_tree(&self.entries)?;
        check_orders(&self.entries, &self.lower, &self.by_name, &self.by_path, &self.by_size, &self.by_date)
    }
}

/// Checks that a loaded cache's orders are sorted exactly the way [`VolumeBuilder::finish`]
/// sorts them (MIN-04): name, size and date in linear time; path after recomputing the folders'
/// ranks, which sorts the folders only.
fn check_orders(entries: &[Entry], lower: &str, by_name: &[u32], by_path: &[u32], by_size: &[u32], by_date: &[u32]) -> io::Result<()> {
    let lower_of = |i: u32| {
        let e = &entries[i as usize];
        arena_str(lower, e.lower_off, e.lower_len).unwrap_or("")
    };
    let by_lower = |a: u32, b: u32| lower_of(a).cmp(lower_of(b)).then(a.cmp(&b));
    let increasing = |order: &[u32], cmp: &dyn Fn(u32, u32) -> Ordering| order.windows(2).all(|w| cmp(w[0], w[1]) == Ordering::Less);

    let sorted = increasing(by_name, &|a, b| by_name_order(entries, &lower_of, a, b))
        && increasing(by_size, &|a, b| entries[a as usize].size.cmp(&entries[b as usize].size).then(a.cmp(&b)))
        && increasing(by_date, &|a, b| entries[a as usize].mtime.cmp(&entries[b as usize].mtime).then(a.cmp(&b)));
    if !sorted {
        return Err(invalid("sort order not sorted"));
    }

    // The same key `finish` sorts by. Ranking the folders sorts only the folders, a fraction of
    // the entries, so this stays cheap next to reading the cache.
    let rank = directory_ranks(entries, &lower_of)?;
    let by_parent_then_name = |a: u32, b: u32| {
        let (pa, pb) = (entries[a as usize].parent, entries[b as usize].parent);
        rank[pa as usize].cmp(&rank[pb as usize]).then_with(|| by_lower(a, b))
    };
    if !increasing(by_path, &by_parent_then_name) {
        return Err(invalid("path order not sorted"));
    }
    Ok(())
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Creates `<stem>.<pid>-<n>.tmp` in `dir`, failing rather than reusing (or following) a name
/// that already exists.
fn create_staging(dir: &Path, stem: &str) -> io::Result<(PathBuf, fs::File)> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!("{stem}.{}-{n}.tmp", std::process::id()));
        match fs::File::options().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Deletes staging files of `stem` that a crashed save left behind (including the old fixed
/// `<stem>.tmp` name). Recent ones may belong to a save in progress and are kept.
fn remove_stale_staging(dir: &Path, stem: &str) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > STALE_STAGING));
        if name.starts_with(&format!("{stem}.")) && name.ends_with(".tmp") && stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Build time (seconds since 1970) recorded in the cache at `path`, if it is an Anything cache.
/// A stamp further ahead of the clock than [`CLOCK_SKEW_SECS`] is not a newer snapshot (clock
/// skew or corruption), so it is reported as absent and cannot block the save (FC-11).
/// Only a cache of the same volume counts: one left by another volume that had this letter is
/// not a newer snapshot of this one.
fn cached_build_secs(path: &Path, volume_id: u64) -> Option<u64> {
    let mut header = [0u8; 29];
    fs::File::open(path).ok()?.read_exact(&mut header).ok()?;
    let same = &header[..8] == CACHE_MAGIC && u64::from_le_bytes(header[12..20].try_into().unwrap()) == volume_id;
    let secs = same.then(|| u64::from_le_bytes(header[21..29].try_into().unwrap()))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    (secs <= now.saturating_add(CLOCK_SKEW_SECS)).then_some(secs)
}

/// How far ahead of the local clock a cache build time may be before it is treated as bogus.
const CLOCK_SKEW_SECS: u64 = 300;

/// Reads a whole file, refusing one larger than `budget` bytes.
fn read_with_budget(path: &Path, budget: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len > budget {
        return Err(invalid("cache file too large"));
    }
    let mut data = try_room(usize::try_from(len).map_err(|_| invalid("cache file too large"))?).map_err(out_of_memory)?;
    // `take` keeps the budget even if the file grows while it is read.
    file.take(budget + 1).read_to_end(&mut data)?;
    if data.len() as u64 > budget {
        return Err(invalid("cache file too large"));
    }
    Ok(data)
}

/// Requires every entry with a parent to reach the root (entry 0) through its parent links:
/// no loops, and no ancestor that is an unused slot (no parent, but not the root). Paths can
/// then always be rebuilt in full rather than silently attached to the drive root.
fn check_tree(entries: &[Entry]) -> io::Result<()> {
    const UNCHECKED: u8 = 0;
    const ON_CHAIN: u8 = 1;
    const ROOTED: u8 = 2;
    const UNUSED: u8 = 3;
    let mut state = try_filled(entries.len(), UNCHECKED).map_err(out_of_memory)?;
    let mut chain = Vec::new();
    for start in 0..entries.len() as u32 {
        let mut cur = start;
        while state[cur as usize] == UNCHECKED {
            let parent = entries[cur as usize].parent;
            if parent == NONE {
                state[cur as usize] = if cur == 0 { ROOTED } else { UNUSED };
                break;
            }
            state[cur as usize] = ON_CHAIN;
            chain.try_reserve(1).map_err(out_of_memory)?;
            chain.push(cur);
            cur = parent;
        }
        match state[cur as usize] {
            ON_CHAIN => return Err(invalid("parent links form a loop")),
            UNUSED if !chain.is_empty() => return Err(invalid("entry is not attached to the root")),
            _ => {}
        }
        for id in chain.drain(..) {
            state[id as usize] = ROOTED;
        }
    }
    Ok(())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.data.len()).ok_or_else(|| invalid("truncated cache"))?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    /// A `u64` length or count that must also fit in `usize`.
    fn len(&mut self) -> io::Result<usize> {
        usize::try_from(self.u64()?).map_err(|_| invalid("length out of range"))
    }
    fn string(&mut self) -> io::Result<String> {
        let n = self.len()?;
        let text = std::str::from_utf8(self.bytes(n)?).map_err(|_| invalid("bad name table"))?;
        let mut s = String::new();
        s.try_reserve_exact(n).map_err(out_of_memory)?;
        s.push_str(text);
        Ok(s)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::util::native;

    /// C:\ with: docs\ (readme.md 100, Notes.TXT 50), src\main.rs 300, big.bin 1000
    pub fn sample() -> VolumeIndex {
        let mut b = VolumeBuilder::new('C');
        let docs = b.push("docs", 0, ATTR_DIRECTORY, 0, 30);
        b.push("readme.md", docs, 0, 100, 10);
        b.push("Notes.TXT", docs, ATTR_HIDDEN, 50, 20);
        let src = b.push("src", 0, ATTR_DIRECTORY, 0, 40);
        b.push("main.rs", src, 0, 300, 50);
        b.push("big.bin", 0, 0, 1000, 5);
        b.finish(Source::Walk, Duration::ZERO).unwrap()
    }

    fn names(v: &VolumeIndex, order: &[u32]) -> Vec<String> {
        order.iter().map(|&i| v.name(i).to_string()).collect()
    }

    #[test]
    fn builds_paths_sizes_and_orders() {
        let v = sample();
        assert_eq!(v.len(), 6);
        let main = v.by_name.iter().copied().find(|&i| v.name(i) == "main.rs").unwrap();
        assert_eq!(v.full_path(main), native(r"C:\src\main.rs"));
        assert_eq!(v.parent_path(main), native(r"C:\src"));
        assert_eq!(v.full_path(0), native(r"C:\"));

        let docs = v.by_name.iter().copied().find(|&i| v.name(i) == "docs").unwrap();
        assert_eq!(v.entry(docs).size, 150);

        assert_eq!(names(&v, &v.by_name), ["big.bin", "docs", "main.rs", "Notes.TXT", "readme.md", "src"]);
        assert_eq!(names(&v, &v.by_path), ["big.bin", "docs", "src", "Notes.TXT", "readme.md", "main.rs"]);
        assert_eq!(names(&v, &v.by_size)[5], "big.bin");
        assert_eq!(names(&v, &v.by_date)[0], "big.bin");
    }

    /// An index is as old as the start of its scan: what changed since then may be missing.
    #[test]
    fn an_index_is_dated_by_the_start_of_its_scan() {
        let hour = Duration::from_secs(3600);
        let v = VolumeBuilder::new('C').finish(Source::Walk, hour).unwrap();
        assert!(v.built_at.elapsed().unwrap() >= hour);
    }

    /// FC-19: folder sizes that add up past `u64::MAX` panicked in debug builds and wrapped in
    /// release builds. They must saturate.
    #[test]
    fn folder_sizes_saturate_instead_of_overflowing() {
        let mut b = VolumeBuilder::new('C');
        let dir = b.push("huge", 0, ATTR_DIRECTORY, 0, 0);
        b.push("a.bin", dir, 0, 1 << 63, 0);
        b.push("b.bin", dir, 0, 1 << 63, 0);
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();
        let huge = v.by_name.iter().copied().find(|&i| v.name(i) == "huge").unwrap();
        assert_eq!(v.entry(huge).size, u64::MAX);
    }

    /// MIN-04: names address the arenas with `u32` offsets, which used to wrap silently past
    /// 4 GiB. A builder that runs out of arena space now reports it instead.
    #[test]
    fn name_arena_overflow_is_reported() {
        let mut b = VolumeBuilder::new('C');
        b.arena_limit = b.names.len() + 9; // the root's name is already stored
        b.push("abcde", 0, 0, 1, 0);
        assert!(b.check_capacity().is_ok());
        b.push("fghij", 0, 0, 1, 0);
        assert!(b.check_capacity().is_err());
        assert!(b.names.len() <= b.arena_limit && b.lower.len() <= b.arena_limit);
        assert!(b.finish(Source::Walk, Duration::ZERO).is_err());
    }

    /// The system allocator, except that a test can have it refuse one of the large allocations
    /// of its own thread, as when the memory runs out.
    struct RefusingAlloc;

    #[global_allocator]
    static ALLOC: RefusingAlloc = RefusingAlloc;

    /// What [`RefusingAlloc`] counts as large.
    const LARGE: usize = 100_000;

    thread_local! {
        /// The large allocation that is refused, counted from 1; 0 refuses none.
        static REFUSE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    // SAFETY: everything is passed on to the system allocator, or refused with a null pointer.
    unsafe impl std::alloc::GlobalAlloc for RefusingAlloc {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            if layout.size() >= LARGE {
                let n = REFUSE.get();
                REFUSE.set(n.saturating_sub(1));
                if n == 1 {
                    return std::ptr::null_mut();
                }
            }
            // SAFETY: the caller keeps the contract of `alloc`.
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            // SAFETY: `ptr` came from the system allocator, with this layout.
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }
    }

    /// Runs `f` with the `refuse`-th large allocation of this thread refused. Returns what `f`
    /// did, and whether it came to that allocation.
    pub fn refusing<T>(refuse: usize, f: impl FnOnce() -> T) -> (T, bool) {
        REFUSE.set(refuse);
        let result = f();
        (result, REFUSE.replace(0) == 0)
    }

    /// Running out of memory while a scan's tables grew ended the process. The growth of each is
    /// refused in turn: entries stop being stored, and the builder says why.
    #[test]
    fn running_out_of_memory_while_collecting_is_an_error() {
        let mut failed = 0;
        for refuse in 1.. {
            let mut b = VolumeBuilder::new('C');
            let ((), refused) = refusing(refuse, || {
                for i in 0..50_000 {
                    b.set(i + 1, &format!("name {i}"), 0, 0, 1, 0);
                }
            });
            if !refused {
                assert!(b.check_capacity().is_ok());
                assert_eq!(b.finish(Source::Walk, Duration::ZERO).unwrap().len(), 50_000);
                break;
            }
            assert_eq!(b.check_capacity().unwrap_err().kind(), io::ErrorKind::OutOfMemory);
            assert_eq!(b.finish(Source::Walk, Duration::ZERO).err().unwrap().kind(), io::ErrorKind::OutOfMemory);
            failed += 1;
        }
        assert!(failed > 6, "only {failed} allocations were refused");
    }

    /// 130,000 entries, with enough folders that the tables of folders alone are large as well.
    fn big_builder() -> VolumeBuilder {
        let mut b = VolumeBuilder::new('C');
        for i in 0..130_000u32 {
            let (parent, attrs) = if i < 30_000 { (i / 2, ATTR_DIRECTORY) } else { (i % 30_000, 0) };
            b.push(&format!("n{}", i % 977), parent, attrs, u64::from(i % 89), i64::from(i % 7));
        }
        b
    }

    /// Running out of memory while a cache (or the NTFS helper's index) was loaded ended the
    /// process. Each table's allocation is refused in turn: loading fails.
    #[test]
    fn running_out_of_memory_while_loading_is_an_error() {
        let dir = cache_dir("memory");
        let path = dir.join("C.idx");
        big_builder().finish(Source::Walk, Duration::ZERO).unwrap().save(&path).unwrap();
        let mut failed = 0;
        loop {
            let (result, refused) = refusing(failed + 1, || VolumeIndex::load(&path, 'C'));
            if !refused {
                assert_eq!(result.unwrap().len(), 130_000);
                break;
            }
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::OutOfMemory);
            failed += 1;
        }
        let _ = fs::remove_dir_all(&dir);
        // The file, two arenas, the entries, the marks, four orders and the tables of the checks.
        assert!(failed > 10, "only {failed} allocations were refused");
    }

    /// Running out of memory while a finished scan was sorted ended the process. Each table's
    /// allocation is refused in turn: `finish` fails, or sorts without it.
    #[test]
    fn running_out_of_memory_while_sorting_is_an_error() {
        let (mut failed, mut sorted) = (0, 0);
        for refuse in 1.. {
            let b = big_builder();
            let (result, refused) = refusing(refuse, || b.finish(Source::Walk, Duration::ZERO));
            match result {
                Ok(v) => {
                    assert_eq!(v.len(), 130_000);
                    v.check().unwrap();
                    if !refused {
                        break;
                    }
                    sorted += 1;
                }
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
                    failed += 1;
                }
            }
        }
        // The merge buffers of the four sorts can be done without; one core does not use them.
        let merges = if thread_count() > 1 { 4 } else { 0 };
        assert_eq!((failed, sorted), (14, merges));
    }

    /// FC-12: folder sizes and path ranks used to cost O(depth) per entry (quadratic on a deep
    /// chain). A 20,000-level chain must now build quickly and still get its sizes right.
    #[test]
    fn deep_chain_builds_in_linear_time() {
        const DEPTH: u32 = 20_000;
        let mut b = VolumeBuilder::new('C');
        let mut parent = 0;
        for _ in 0..DEPTH {
            parent = b.push("d", parent, ATTR_DIRECTORY, 0, 0);
        }
        let deepest = parent;
        b.push("f.bin", deepest, 0, 7, 0);
        let start = std::time::Instant::now();
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();
        let took = start.elapsed();
        assert!(took < Duration::from_secs(20), "finish() took {took:?} for {DEPTH} levels");
        assert_eq!(v.entry(0).size, 7);
        assert_eq!(v.entry(deepest).size, 7);
        assert_eq!(v.len() as u32, DEPTH + 1);
    }

    /// FC-12: the path sort orders entries by their parent folder's chain of names (compared name
    /// by name), then by name. Checked against a direct sort of those chains, on siblings whose
    /// names are prefixes of each other (`a`, `a b`, `ab`) and on names below the separator.
    #[test]
    fn path_order_is_the_order_of_name_chains() {
        let mut b = VolumeBuilder::new('C');
        for name in ["a", "a b", "a-b", "ab", "a0", "b", "Ac"] {
            let d = b.push(name, 0, ATTR_DIRECTORY, 0, 0);
            let sub = b.push("z", d, ATTR_DIRECTORY, 0, 0);
            b.push("f1", sub, 0, 1, 0);
            b.push("f2", d, 0, 1, 0);
        }
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();
        let parent_chain = |i: u32| -> Vec<String> {
            let mut chain = Vec::new();
            let mut cur = v.entry(i).parent;
            while cur != 0 && cur != NONE {
                chain.push(v.name(cur).to_lowercase());
                cur = v.entry(cur).parent;
            }
            chain.reverse();
            chain
        };
        let mut expected = v.by_path.clone();
        expected.sort_by_key(|&i| (parent_chain(i), v.name(i).to_lowercase(), i));
        assert_eq!(v.by_path, expected);
    }

    #[test]
    fn par_sort_matches_std_sort() {
        let mut v: Vec<u32> = (0..250_000u32).map(|i| i.wrapping_mul(2_654_435_761) % 100_003).collect();
        let mut expected = v.clone();
        expected.sort_unstable();
        par_sort_by(&mut v, |a, b| a.cmp(b));
        assert_eq!(v, expected);
    }

    #[test]
    fn cache_round_trip() {
        let v = sample();
        let path = std::env::temp_dir().join(format!("anything-test-{}.idx", std::process::id()));
        v.save(&path).unwrap();
        let loaded = VolumeIndex::load(&path, 'C').unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(loaded.letter, 'C');
        assert_eq!(names(&loaded, &loaded.by_path), names(&v, &v.by_path));
        let main = loaded.by_name[2];
        assert_eq!(loaded.full_path(main), native(r"C:\src\main.rs"));
        assert_eq!(loaded.entry(main).size, 300);
    }

    #[test]
    fn serialized_len_matches_what_serialize_writes() {
        let v = sample();
        assert_eq!(v.serialized_len(), cache_bytes(&v).len() as u64);
    }

    fn cache_bytes(v: &VolumeIndex) -> Vec<u8> {
        // Tests run in parallel, so every call gets its own file.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("anything-test-bytes-{}-{n}.idx", std::process::id()));
        v.save(&path).unwrap();
        let bytes = fs::read(&path).unwrap();
        let _ = fs::remove_file(&path);
        bytes
    }

    /// Loads `bytes` as a cache of drive `letter` and returns the error it must produce.
    fn load_error(label: &str, bytes: &[u8], letter: char) -> io::Error {
        let path = std::env::temp_dir().join(format!("anything-test-{label}-{}.idx", std::process::id()));
        fs::write(&path, bytes).unwrap();
        let result = VolumeIndex::load(&path, letter);
        let _ = fs::remove_file(&path);
        let err = result.err().unwrap_or_else(|| panic!("{label}: malformed cache was accepted"));
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{label}: {err}");
        err
    }

    /// Makes `link` a directory junction to `target` (no privilege needed, unlike symlinks).
    #[cfg(windows)]
    pub fn junction(link: &Path, target: &Path) {
        let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(out.status.success(), "mklink failed: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// FC-18: a junction planted on the cache folder used to redirect cache writes (and the
    /// staging cleanup) of an elevated instance into whatever folder it pointed at.
    #[cfg(windows)]
    #[test]
    fn cache_saves_do_not_write_through_junctions() {
        let dir = cache_dir("junction");
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        let link = dir.join("link");
        junction(&link, &target);

        let err = sample().save(&link.join("C.idx")).unwrap_err();
        assert!(err.to_string().contains("link or junction"), "{err}");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// With the data folder itself a junction, its missing `index` subfolder was created inside
    /// the junction's target before the junction was found and the save refused.
    #[cfg(windows)]
    #[test]
    fn missing_folders_are_not_created_through_a_junction() {
        let dir = cache_dir("junction-base");
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        let base = dir.join("Anything");
        junction(&base, &target);

        let err = ensure_own_dir_in(&base.join("index"), &base).unwrap_err();
        assert!(err.to_string().contains("link or junction"), "{err}");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        fs::remove_dir(&base).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// "Delete cached indexes" removed `<data folder>\index` through a junction on the data
    /// folder, emptying the junction's target.
    #[cfg(windows)]
    #[test]
    fn cache_deletion_does_not_follow_a_junction() {
        let dir = cache_dir("junction-remove");
        let target = dir.join("target");
        fs::create_dir_all(target.join("index")).unwrap();
        fs::write(target.join("index").join("keep.txt"), b"x").unwrap();
        let base = dir.join("Anything");
        junction(&base, &target);

        let err = remove_own_dir_in(&base.join("index"), &base).unwrap_err();
        assert!(err.to_string().contains("link or junction"), "{err}");
        assert!(target.join("index").join("keep.txt").exists());
        fs::remove_dir(&base).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A real cache folder is deleted; a missing one is not an error and is not created.
    #[test]
    fn cache_deletion_removes_own_folder() {
        let dir = cache_dir("own-remove");
        let base = dir.join("Anything");
        fs::create_dir_all(base.join("index")).unwrap();
        fs::write(base.join("index").join("C.idx"), b"x").unwrap();
        remove_own_dir_in(&base.join("index"), &base).unwrap();
        assert!(!base.join("index").exists());
        fs::remove_dir_all(&base).unwrap();
        remove_own_dir_in(&base.join("index"), &base).unwrap();
        assert!(!base.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// 0.1.0 left the data folder open to every user; a link's target is not Anything's to change.
    #[cfg(unix)]
    #[test]
    fn an_open_data_folder_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = cache_dir("restrict");
        let (open, target, link) = (dir.join("open"), dir.join("target"), dir.join("link"));
        for d in [&open, &target] {
            fs::create_dir_all(d).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for d in [&open, &link, &dir.join("missing")] {
            restrict_dir(d).unwrap();
        }
        assert_eq!((mode(&open), mode(&target)), (0o700, 0o755));
        assert!(!dir.join("missing").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Missing folders of the chain are created, outermost first.
    #[test]
    fn missing_data_folders_are_created() {
        let dir = cache_dir("data-folders");
        let base = dir.join("Anything");
        ensure_own_dir_in(&base.join("index"), &base).unwrap();
        assert!(base.join("index").is_dir());
        ensure_own_dir_in(&base.join("index"), &base).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// FC-17: a cache entry whose name is a path (`..\..\Windows\win.ini`) or not a usable path
    /// component made a displayed name stand for a different file. Such caches are rejected.
    #[test]
    fn caches_with_path_like_names_are_rejected() {
        let mut bad_names = vec![("dotdot", ".."), ("dot", "."), ("empty", ""), ("slash", "a/b"), ("nul", "a\0b")];
        // Elsewhere `\` and `:` are ordinary characters of file names.
        if cfg!(windows) {
            bad_names.extend([("traversal", r"..\..\Windows\win.ini"), ("stream", "notes.txt:payload")]);
        }
        for (label, bad) in bad_names {
            let mut b = VolumeBuilder::new('C');
            let dir = b.push("Public", 0, ATTR_DIRECTORY, 0, 0);
            b.push(bad, dir, 0, 1, 0);
            load_error(&format!("name-{label}"), &cache_bytes(&b.finish(Source::Walk, Duration::ZERO).unwrap()), 'C');
        }
        // The lowercased copy is checked too: `ab` whose lowercase name was rewritten to `a/`.
        let mut b = VolumeBuilder::new('C');
        b.push("ab", 0, 0, 1, 0);
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();
        // The lower arena holds the root's name (`c:`, or `/`), then `ab`.
        let ab_at = HEADER + (8 + v.names.len()) + 8 + v.lower.len() - 2;
        let mut bytes = cache_bytes(&v);
        assert_eq!(&bytes[ab_at..ab_at + 2], b"ab");
        bytes[ab_at + 1] = b'/';
        load_error("lower-name", &bytes, 'C');
        // Names that are odd but valid on NTFS still load. The folder scan stores a name that is
        // not a path component as `?`, so its caches load too.
        let mut b = VolumeBuilder::new('C');
        b.push("...x", 0, 0, 1, 0);
        b.push("a\"b?", 0, 0, 1, 0);
        b.set(3, "notes.txt:payload", 0, 0, 1, 0);
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();
        let path = cache_dir("odd-names").join("C.idx");
        v.save(&path).unwrap();
        let loaded = VolumeIndex::load(&path, 'C').unwrap();
        assert_eq!(loaded.len(), 3);
        // On Windows `x:y` names a stream; elsewhere a name such as `10:30 notes` is kept as is.
        assert_eq!(loaded.name(3), if cfg!(windows) { "?" } else { "notes.txt:payload" });
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// MIN-04: the sort orders were only checked to list every entry once, not to be sorted, so
    /// a tampered cache showed results out of order. Swapping two ids in any order is rejected.
    #[test]
    fn unsorted_cache_orders_are_rejected() {
        let v = sample();
        let good = cache_bytes(&v);
        let entries_at = HEADER + (8 + v.names.len()) + (8 + v.lower.len()) + 8;
        let orders_at = entries_at + v.entries.len() * ENTRY_BYTES;
        let listed = v.len();
        for (k, label) in ["name", "path", "size", "date"].iter().enumerate() {
            let first = orders_at + k * (8 + listed * 4) + 8;
            let mut bytes = good.clone();
            let (a, b) = bytes[first..first + 8].split_at_mut(4);
            a.swap_with_slice(b);
            load_error(&format!("unsorted-{label}"), &bytes, 'C');
        }

        // Folder groups that are each contiguous and sorted, but in the wrong order: `src`'s
        // entries moved ahead of `docs`'. Only a check of the folders' own order catches this.
        let path_at = orders_at + (8 + listed * 4) + 8;
        let ids: Vec<u32> = good[path_at..path_at + listed * 4].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let names_of = |ids: &[u32]| ids.iter().map(|&i| v.name(i).to_string()).collect::<Vec<_>>();
        assert_eq!(names_of(&ids[3..]), ["Notes.TXT", "readme.md", "main.rs"]);
        let mut moved = ids.clone();
        moved[3..].rotate_right(1);
        let mut bytes = good.clone();
        for (k, id) in moved.iter().enumerate() {
            bytes[path_at + 4 * k..path_at + 4 * k + 4].copy_from_slice(&id.to_le_bytes());
        }
        load_error("folders-out-of-order", &bytes, 'C');
    }

    /// A cache's entry count was bounded only by its size: a 4 GiB file could declare over 100
    /// million entries, whose tables and checks need more than 12 GiB. Counts above the NTFS
    /// reader's record limit are rejected before anything is allocated for them.
    #[test]
    fn caches_with_too_many_entries_are_rejected() {
        let v = sample();
        let count_at = HEADER + (8 + v.names.len()) + (8 + v.lower.len());
        let mut bytes = cache_bytes(&v);
        assert_eq!(bytes[count_at..count_at + 8], (v.entries.len() as u64).to_le_bytes());
        bytes[count_at..count_at + 8].copy_from_slice(&(MAX_CACHE_ENTRIES as u64 + 1).to_le_bytes());
        let err = load_error("too-many-entries", &bytes, 'C');
        assert!(err.to_string().contains("too many entries"), "{err}");
    }

    /// FC-02: the audit's 21-byte cache with an overflowing timestamp used to panic (and abort).
    #[test]
    fn overflowing_timestamp_is_an_error_not_a_panic() {
        let mut bytes = CACHE_MAGIC.to_vec();
        bytes.extend_from_slice(&('C' as u32).to_le_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        load_error("overflow", &bytes, 'C');
    }

    /// Bytes before the name arenas: magic, letter, volume id, source, build time, build length.
    const HEADER: usize = 8 + 4 + 8 + 1 + 8 + 8;

    /// A disk replaced by another that got the same letter: its cache belongs to the old volume
    /// and must not block saving the new one's, which is newer only in that volume.
    #[test]
    fn caches_of_another_volume_do_not_count_as_newer() {
        let path = std::env::temp_dir().join(format!("anything-test-volume-id-{}.idx", std::process::id()));
        let mut old = sample();
        old.volume_id = 1;
        old.built_at = SystemTime::now();
        old.save(&path).unwrap();
        let mut new = sample();
        new.volume_id = 2;
        new.built_at = SystemTime::now() - Duration::from_secs(60);
        assert!(new.save_unless(&path, &|| false).unwrap(), "the other volume's cache blocked the save");
        assert_eq!(VolumeIndex::load(&path, 'C').unwrap().volume_id, 2);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn malformed_caches_are_rejected() {
        let v = sample();
        let good = cache_bytes(&v);
        let entries_at = HEADER + (8 + v.names.len()) + (8 + v.lower.len()) + 8;
        let entry = |i: usize| entries_at + i * ENTRY_BYTES;
        let orders_at = entry(v.entries.len());
        let patch = |at: usize, value: u32| {
            let mut bytes = good.clone();
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
            bytes
        };

        load_error("other-drive", &good, 'D');
        load_error("truncated", &good[..good.len() - 1], 'C');
        load_error("trailing", &[good.as_slice(), &[0]].concat(), 'C');
        load_error("bad-source", &[&good[..20], &[7], &good[21..]].concat(), 'C');
        load_error("name-range", &patch(entry(1), u32::MAX), 'C');
        load_error("parent-loop", &patch(entry(1) + 8, 1), 'C');
        load_error("root-parent", &patch(entry(0) + 8, 1), 'C');
        let second_id = u32::from_le_bytes(good[orders_at + 12..orders_at + 16].try_into().unwrap());
        load_error("duplicate-order-id", &patch(orders_at + 8, second_id), 'C');
        load_error("order-lists-root", &patch(orders_at + 8, 0), 'C');
    }

    /// FC-06: a path deeper than 512 levels used to lose its top folders and hang off the root.
    #[test]
    fn deep_paths_are_rebuilt_in_full() {
        let mut b = VolumeBuilder::new('C');
        let mut parent = 0;
        for _ in 0..513 {
            parent = b.push("d", parent, ATTR_DIRECTORY, 0, 0);
        }
        let file = b.push("victim.txt", parent, 0, 7, 0);
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();

        let expected = native(&format!(r"C:{}\victim.txt", r"\d".repeat(513)));
        assert_eq!(v.full_path(file), expected);
        assert_eq!(v.parent_path(file), native(&format!("C:{}", r"\d".repeat(513))));
        assert_eq!(v.entry(0).size, 7, "folder sizes reach the root");
        assert_eq!(v.by_path, (1..=file).collect::<Vec<_>>());

        let path = std::env::temp_dir().join(format!("anything-test-deep-{}.idx", std::process::id()));
        v.save(&path).unwrap();
        let loaded = VolumeIndex::load(&path, 'C');
        let _ = fs::remove_file(&path);
        assert_eq!(loaded.unwrap().full_path(file), expected);
    }

    /// A path deeper than 512 levels whose top folder hangs off a slot that was never filled
    /// panicked (`entries[u32::MAX]`) instead of being written from its topmost entry like a
    /// shallow one.
    #[test]
    fn deep_detached_paths_do_not_panic() {
        let path_of = |depth: u32| {
            let mut b = VolumeBuilder::new('C');
            // Slot 1 is never set, so it has no parent and an empty name.
            for id in 2..2 + depth {
                b.set(id, "d", id - 1, ATTR_DIRECTORY, 0, 0);
            }
            b.set(2 + depth, "f", 1 + depth, 0, 1, 0);
            b.finish(Source::Walk, Duration::ZERO).unwrap().full_path(2 + depth)
        };
        assert_eq!(path_of(3), native(&format!(r"C:\{}\f", r"\d".repeat(3))));
        assert_eq!(path_of(600), native(&format!(r"C:\{}\f", r"\d".repeat(600))));
    }

    #[test]
    fn entries_detached_from_the_root_are_rejected() {
        let mut b = VolumeBuilder::new('C');
        // Slots 1 and 2 stay unused, so the file's parent is not a real folder.
        b.set(3, "orphan.txt", 2, 0, 1, 0);
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();
        load_error("detached", &cache_bytes(&v), 'C');
    }

    fn cache_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("anything-test-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn staging_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect()
    }

    /// FC-07: concurrent saves of one drive used to share `C.tmp` and fail or interleave.
    #[test]
    fn concurrent_saves_do_not_collide() {
        let dir = cache_dir("concurrent-save");
        let path = dir.join("C.idx");
        let v = sample();
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..8).map(|_| s.spawn(|| v.save(&path))).collect();
            for h in handles {
                h.join().unwrap().unwrap();
            }
        });
        assert_eq!(VolumeIndex::load(&path, 'C').unwrap().len(), v.len());
        assert!(staging_files(&dir).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// FC-07: a superseded job, or an older snapshot, never replaces the cache.
    #[test]
    fn superseded_or_older_snapshots_are_not_published() {
        let dir = cache_dir("superseded-save");
        let path = dir.join("C.idx");
        let newer = sample();
        assert!(!newer.save_unless(&path, &|| true).unwrap());
        assert!(!path.exists());

        assert!(newer.save_unless(&path, &|| false).unwrap());
        let mut older = sample();
        older.built_at = newer.built_at - Duration::from_secs(60);
        assert!(!older.save_unless(&path, &|| false).unwrap());
        assert_eq!(VolumeIndex::load(&path, 'C').unwrap().built_secs(), newer.built_secs());
        assert!(staging_files(&dir).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// FC-11: a cache stamped in the future (clock skew, corruption) must not block every later save.
    #[test]
    fn future_dated_cache_does_not_block_saves() {
        let dir = cache_dir("future-cache");
        let path = dir.join("C.idx");
        let mut future = sample();
        future.built_at = SystemTime::now() + Duration::from_secs(86_400);
        assert!(future.save_unless(&path, &|| false).unwrap());

        let current = sample();
        assert!(current.save_unless(&path, &|| false).unwrap());
        assert!(VolumeIndex::load(&path, 'C').unwrap().built_secs() <= current.built_secs() + 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_staging_files_are_removed() {
        let dir = cache_dir("stale-staging");
        let old = dir.join("C.tmp");
        fs::write(&old, b"left over").unwrap();
        fs::File::options().write(true).open(&old).unwrap().set_modified(SystemTime::now() - 2 * STALE_STAGING).unwrap();
        let recent = dir.join("C.999-0.tmp");
        fs::write(&recent, b"in progress").unwrap();
        sample().save(&dir.join("C.idx")).unwrap();
        assert_eq!(staging_files(&dir), ["C.999-0.tmp"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
