//! Fallback indexer: a parallel directory walk (works without administrator rights).

use crate::index::{ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_REPARSE_POINT, NONE, Source, VolumeBuilder, VolumeIndex, thread_count, valid_name};
use crossbeam_channel::{RecvTimeoutError, Sender, bounded, unbounded};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Most entries sent to the collector at once; big folders are streamed in several batches.
const BATCH: usize = if cfg!(test) { 8 } else { 4096 };
/// Batches waiting for the collector before workers wait for it. Only workers send and only the
/// collector receives, so a full channel slows the workers down but cannot deadlock.
const QUEUED_BATCHES: usize = 64;
/// Folders waiting in the shared queue before a worker keeps the ones it finds on its own stack
/// (walked depth-first), which bounds the shared queue without ever blocking a worker on it.
const SHARED_QUEUE_LIMIT: usize = 4096;
/// Folders below `/` that are listed but not entered. On Linux these are kernel and runtime file
/// systems: their entries are processes, devices and settings rather than files, number in the
/// hundreds of thousands and change all the time. On macOS `/System/Volumes` holds the data
/// volume, whose folders (`Users`, `Applications`, …) already appear at `/` through firmlinks, so
/// entering it would list every user file twice; `/dev` holds devices.
const PSEUDO_FOLDERS: &[&str] = if cfg!(windows) {
    &[]
} else if cfg!(target_os = "macos") {
    &["/System/Volumes", "/dev"]
} else {
    &["/proc", "/sys", "/dev", "/run"]
};

/// State every worker shares.
struct Shared<'a> {
    next_id: AtomicU32,
    /// Set once the scan has failed, for one of the reasons below or because the collector could
    /// not store an entry: the workers end.
    failed: AtomicBool,
    /// Set when ids ran out: entry ids are `u32` and `NONE` is reserved (MIN-04).
    out_of_ids: AtomicBool,
    /// Set when a worker could not get the memory for what it found.
    out_of_memory: AtomicBool,
    /// Set when the drive itself went away (unplugged, dismounted): what was read is only a part.
    gone: AtomicBool,
    /// Folders found but not finished, wherever they wait.
    pending: AtomicUsize,
    skipped: &'a AtomicUsize,
    /// Folders listed but not walked: reparse points, symbolic links, [`PSEUDO_FOLDERS`] and
    /// folders already walked under another path.
    not_followed: &'a AtomicUsize,
    cancel: &'a AtomicBool,
    /// `(device, inode)` of every folder walked. A bind mount can show a folder inside itself
    /// (`mount --bind / /mnt/root`), which would be walked forever; Windows has no such loops,
    /// since reparse points are never entered.
    #[cfg(unix)]
    visited: std::sync::Mutex<std::collections::HashSet<(u64, u64)>>,
}

impl<'a> Shared<'a> {
    /// The state of a scan whose root is waiting to be read; ids start at `first_id`.
    fn new(first_id: u32, skipped: &'a AtomicUsize, not_followed: &'a AtomicUsize, cancel: &'a AtomicBool) -> Self {
        Shared {
            next_id: AtomicU32::new(first_id),
            failed: AtomicBool::new(false),
            out_of_ids: AtomicBool::new(false),
            out_of_memory: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            pending: AtomicUsize::new(1),
            skipped,
            not_followed,
            cancel,
            #[cfg(unix)]
            visited: Default::default(),
        }
    }

    /// Whether the workers should end: the scan failed or was cancelled.
    fn stopped(&self) -> bool {
        self.failed.load(Ordering::Relaxed) || self.cancel.load(Ordering::Relaxed)
    }

    /// Ends the scan because of `why`, one of the flags above.
    fn fail(&self, why: &AtomicBool) {
        why.store(true, Ordering::Relaxed);
        self.failed.store(true, Ordering::Relaxed);
    }

    /// Counts an item that could not be read because of `error`.
    fn skip(&self, error: &std::io::Error) {
        self.skipped.fetch_add(1, Ordering::Relaxed);
        if drive_gone(error) {
            self.gone.store(true, Ordering::Relaxed);
        }
    }

    /// Whether the folder with this metadata (not followed) is walked for the first time; marks
    /// it walked. Without the memory for that the scan fails.
    #[cfg(unix)]
    fn first_visit(&self, meta: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        let mut visited = self.visited.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if visited.try_reserve(1).is_err() {
            self.fail(&self.out_of_memory);
            return false;
        }
        visited.insert((meta.dev(), meta.ino()))
    }

    #[cfg(not(unix))]
    fn first_visit(&self, _: &std::fs::Metadata) -> bool {
        true
    }
}

struct Raw {
    idx: u32,
    parent: u32,
    name: String,
    attrs: u32,
    size: u64,
    mtime: i64,
}

/// Indexes everything under `root` (normally `X:\`). Ids are handed out by an atomic counter so
/// workers can enqueue subdirectories with their final id while a single collector fills the table.
/// Folders and entries that cannot be read are left out and counted in `skipped`; folders that are
/// reparse points (junctions, symbolic links, mount points), symbolic links to folders and
/// [`PSEUDO_FOLDERS`] are listed but not walked, and counted in `not_followed`.
pub fn walk_volume(
    letter: char,
    root: &Path,
    progress: &AtomicUsize,
    skipped: &AtomicUsize,
    not_followed: &AtomicUsize,
    cancel: &AtomicBool,
) -> anyhow::Result<VolumeIndex> {
    let start = Instant::now();
    std::fs::read_dir(root)?; // fail early when the drive is not readable

    let shared = Shared::new(1, skipped, not_followed, cancel);
    #[cfg(unix)]
    shared.first_visit(&std::fs::metadata(root)?);
    let (work_tx, work_rx) = unbounded::<(PathBuf, u32)>();
    let (out_tx, out_rx) = bounded::<Vec<Raw>>(QUEUED_BATCHES);
    work_tx.send((root.to_path_buf(), 0))?;

    let threads = (thread_count() / 2).max(2);
    let mut builder = VolumeBuilder::new(letter);

    // Workers are started fallibly: a failed `spawn` used to panic out of the scope before the
    // collector ran, while the workers already started blocked forever on the full output
    // channel, so the scope never ended. The walk goes on with the workers it has.
    let mut started = 0;
    std::thread::scope(|s| {
        for _ in 0..threads {
            let work_tx = work_tx.clone();
            let work_rx = work_rx.clone();
            let out_tx = out_tx.clone();
            let shared = &shared;
            let worker = std::thread::Builder::new().name("folder-scan".into()).spawn_scoped(s, move || {
                let mut local = Vec::new();
                while !shared.stopped() {
                    let (dir, dir_id) = match local.pop() {
                        Some(job) => job,
                        None => match work_rx.recv_timeout(Duration::from_millis(5)) {
                            Ok(job) => job,
                            Err(RecvTimeoutError::Timeout) => {
                                if shared.pending.load(Ordering::Acquire) == 0 {
                                    break;
                                }
                                continue;
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                        },
                    };
                    read_one_dir(&dir, dir_id, shared, &mut local, &work_tx, &out_tx);
                    shared.pending.fetch_sub(1, Ordering::AcqRel);
                }
            });
            if worker.is_err() {
                break;
            }
            started += 1;
        }
        drop(out_tx);

        for batch in out_rx.iter() {
            for raw in batch {
                builder.set(raw.idx, &raw.name, raw.parent, raw.attrs, raw.size, raw.mtime);
            }
            if builder.check_capacity().is_err() {
                // The batches still sent are taken, so no worker waits for ever to send one.
                shared.failed.store(true, Ordering::Relaxed);
                continue;
            }
            progress.store(builder.len(), Ordering::Relaxed);
        }
    });

    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("cancelled");
    }
    anyhow::ensure!(started > 0, "could not start a folder scan thread");
    if shared.out_of_ids.load(Ordering::Relaxed) {
        anyhow::bail!("the drive has more than {} entries", NONE - 1);
    }
    anyhow::ensure!(!shared.out_of_memory.load(Ordering::Relaxed), "not enough memory for the index");
    builder.check_capacity()?;
    // A drive that went away part-way left its remaining folders "unreadable": the part that was
    // read must not replace a complete index. The root is read again for the errors only it gives.
    anyhow::ensure!(!shared.gone.load(Ordering::Relaxed), "the drive went away during the scan");
    std::fs::read_dir(root)?;
    Ok(builder.finish(Source::Walk, start.elapsed())?)
}

/// Whether `error` says that the drive is no longer there, rather than one item on it.
#[cfg(windows)]
fn drive_gone(error: &std::io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_DEV_NOT_EXIST, ERROR_DEVICE_NOT_CONNECTED, ERROR_DEVICE_REMOVED, ERROR_FILE_INVALID, ERROR_NO_SUCH_DEVICE, ERROR_NOT_READY,
    };
    // `ERROR_FILE_INVALID`: the volume was dismounted under an open file.
    let codes =
        [ERROR_DEV_NOT_EXIST, ERROR_DEVICE_NOT_CONNECTED, ERROR_DEVICE_REMOVED, ERROR_FILE_INVALID, ERROR_NO_SUCH_DEVICE, ERROR_NOT_READY];
    error.raw_os_error().is_some_and(|code| codes.contains(&(code as u32)))
}

/// Elsewhere the scan covers everything mounted below `/`, which itself does not go away.
#[cfg(not(windows))]
fn drive_gone(_: &std::io::Error) -> bool {
    false
}

/// `name` as the index can store it, or `None` when it cannot be stored exactly or is not one path
/// component. NTFS itself allows names such as `..\x`, `C:\` or `\\host\share` (other systems
/// write them): joined to the folder's path they lead back up, to another drive or to a server, so
/// entering such a folder could scan for ever, or anything.
fn usable_name(name: &OsStr) -> Option<&str> {
    name.to_str().filter(|n| valid_name(n))
}

/// Lists one folder, streaming its entries to the collector in batches of at most [`BATCH`] and
/// queueing its subfolders. Stops part-way when the walk failed or is cancelled.
fn read_one_dir(
    dir: &Path,
    dir_id: u32,
    shared: &Shared,
    local: &mut Vec<(PathBuf, u32)>,
    work_tx: &Sender<(PathBuf, u32)>,
    out_tx: &Sender<Vec<Raw>>,
) {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            // The folder itself is indexed; its contents are not.
            shared.skip(&e);
            return;
        }
    };
    let mut batch = Vec::new();
    for entry in rd {
        if shared.stopped() {
            return;
        }
        if batch.try_reserve(1).is_err() || local.try_reserve(1).is_err() {
            shared.fail(&shared.out_of_memory);
            return;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                shared.skip(&e);
                continue;
            }
        };
        // A name that is not valid Unicode (an NTFS name with an unpaired surrogate) cannot be
        // stored exactly: it is indexed as `?`, as the NTFS index does, counted as skipped, and a
        // folder with such a name is not entered because its children's paths would be wrong.
        // `?` cannot name a real file on Windows. Elsewhere it can, so a name that is not UTF-8
        // is left out entirely: as `?` its actions would reach another file of that name.
        // A name that is not one path component is treated the same (see `usable_name`).
        let file_name = entry.file_name();
        let usable = usable_name(&file_name);
        let lossy = usable.is_none();
        if lossy && cfg!(not(windows)) {
            shared.skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let name = usable.unwrap_or("?").to_owned();
        // On Windows this metadata comes from the directory listing itself (no extra syscall).
        let Ok(meta) = entry.metadata() else {
            shared.skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let (mut attrs, size, mtime) = attributes(&meta);
        // Outside Windows a leading dot is what hides an item.
        if cfg!(not(windows)) && name.starts_with('.') {
            attrs |= ATTR_HIDDEN;
        }
        let Some(idx) = next_entry_id(&shared.next_id) else {
            shared.fail(&shared.out_of_ids);
            break;
        };
        if lossy {
            shared.skipped.fetch_add(1, Ordering::Relaxed);
        }
        let path = entry.path();
        let pseudo = PSEUDO_FOLDERS.iter().any(|p| path == Path::new(p));
        let is_dir = attrs & ATTR_DIRECTORY != 0;
        let reparse = attrs & ATTR_REPARSE_POINT != 0;
        if !lossy && !pseudo && is_dir && !reparse && shared.first_visit(&meta) {
            shared.pending.fetch_add(1, Ordering::AcqRel);
            let job = (path, idx);
            if work_tx.len() < SHARED_QUEUE_LIMIT {
                let _ = work_tx.send(job);
            } else {
                local.push(job);
            }
        } else if (is_dir && (!lossy || reparse)) || links_to_folder(&meta, &path) {
            // Listed but not entered (a folder with a lossy name is counted as skipped instead).
            shared.not_followed.fetch_add(1, Ordering::Relaxed);
        }
        batch.push(Raw { idx, parent: dir_id, name, attrs, size, mtime });
        if batch.len() == BATCH {
            let _ = out_tx.send(std::mem::take(&mut batch));
        }
    }
    if !batch.is_empty() {
        let _ = out_tx.send(batch);
    }
}

/// Hands out the next entry id, or `None` once the last valid id is used. The counter stops at
/// `NONE` instead of wrapping, so no worker can ever draw `NONE`, the root's id 0 or a reused id.
fn next_entry_id(next: &AtomicU32) -> Option<u32> {
    // A plain CAS loop: `fetch_update` is deprecated (renamed `try_update`) on newer toolchains,
    // and `try_update` does not exist on older ones.
    let mut id = next.load(Ordering::Relaxed);
    loop {
        if id == NONE || id == 0 {
            return None;
        }
        match next.compare_exchange_weak(id, id + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(id),
            Err(current) => id = current,
        }
    }
}

/// Attributes, size and FILETIME modification time of an item, as the index stores them.
#[cfg(windows)]
pub(crate) fn attributes(meta: &std::fs::Metadata) -> (u32, u64, i64) {
    use std::os::windows::fs::MetadataExt;
    let attrs = meta.file_attributes();
    let size = if attrs & ATTR_DIRECTORY != 0 { 0 } else { meta.file_size() };
    (attrs, size, meta.last_write_time() as i64)
}

#[cfg(not(windows))]
fn attributes(meta: &std::fs::Metadata) -> (u32, u64, i64) {
    let attrs = if meta.is_dir() { ATTR_DIRECTORY } else { 0 };
    let mtime = meta.modified().map_or(0, crate::util::to_filetime);
    (attrs, if meta.is_dir() { 0 } else { meta.len() }, mtime)
}

/// Whether an entry is a symbolic link to a folder outside Windows, where its own metadata (not
/// followed) does not say so. On Windows such a link is a folder reparse point.
#[cfg(not(windows))]
fn links_to_folder(meta: &std::fs::Metadata, path: &Path) -> bool {
    meta.file_type().is_symlink() && std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

#[cfg(windows)]
fn links_to_folder(_: &std::fs::Metadata, _: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Such names exist on NTFS drives other systems wrote to; none may be joined to a path.
    #[cfg(windows)]
    #[test]
    fn names_that_lead_elsewhere_are_not_entered() {
        for name in [r"..\x", r"\\host\share", r"C:\", r"a\b", "a/b", "file:stream", ".."] {
            assert_eq!(usable_name(OsStr::new(name)), None, "{name}");
        }
        assert_eq!(usable_name(OsStr::new("..x")), Some("..x"));
    }

    #[cfg(unix)]
    #[test]
    fn dotfiles_are_hidden() {
        let root = std::env::temp_dir().join(format!("anything-walk-dot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".config")).unwrap();
        std::fs::write(root.join("a.txt"), "x").unwrap();
        let zero = || AtomicUsize::new(0);
        let v = walk_volume('/', &root, &zero(), &zero(), &zero(), &AtomicBool::new(false)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let hidden: Vec<&str> = v.by_name.iter().filter(|&&i| v.entry(i).attrs & ATTR_HIDDEN != 0).map(|&i| v.name(i)).collect();
        assert_eq!(hidden, [".config"]);
    }

    /// Running out of memory while the found files were collected ended the process. The scan
    /// now fails, and its workers end although much of the tree is still to be read.
    #[test]
    fn running_out_of_memory_fails_the_scan() {
        let root = std::env::temp_dir().join(format!("anything-walk-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in 0..40 {
            let dir = root.join(format!("d{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..100 {
                std::fs::write(dir.join(format!("{f}{}", "x".repeat(100))), "").unwrap();
            }
        }
        let zero = || AtomicUsize::new(0);
        // This thread collects, so the tables' growth is what is refused.
        let scan = || walk_volume('T', &root, &zero(), &zero(), &zero(), &AtomicBool::new(false));
        let (mut failed, mut found) = (0, 0);
        for refuse in 1..=4 {
            let (result, refused) = crate::index::tests::refusing(refuse, scan);
            assert!(refused);
            match result {
                Ok(v) => found = v.len(),
                Err(e) => {
                    assert!(e.to_string().contains("memory"), "{e}");
                    failed += 1;
                }
            }
        }
        let whole = scan().unwrap().len();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((failed, found, whole), (4, 0, 4040));
    }

    #[test]
    fn walks_a_directory_tree() {
        let root = std::env::temp_dir().join(format!("anything-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        std::fs::write(root.join("a").join("one.txt"), "hello").unwrap();
        std::fs::write(root.join("a").join("b").join("two.rs"), "fn main() {}").unwrap();

        let skipped = AtomicUsize::new(0);
        let v = walk_volume('T', &root, &AtomicUsize::new(0), &skipped, &AtomicUsize::new(0), &AtomicBool::new(false)).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(v.len(), 4);
        assert_eq!(skipped.load(Ordering::Relaxed), 0);
        let two = v.by_name.iter().copied().find(|&i| v.name(i) == "two.rs").unwrap();
        assert_eq!(v.full_path(two), crate::util::native(r"T:\a\b\two.rs"));
        let a = v.by_name.iter().copied().find(|&i| v.name(i) == "a").unwrap();
        assert_eq!(v.entry(a).size, 17);
    }

    /// FC-15: from a verbatim root, a folder named `sub.` is listed itself. With a plain root its
    /// path became `sub`, so its contents were skipped or replaced by those of a `sub` twin.
    #[cfg(windows)]
    #[test]
    fn trailing_dot_folders_are_walked_themselves() {
        let plain = std::env::temp_dir().join(format!("anything-walk-dots-{}", std::process::id()));
        let root = crate::util::fs_path(&plain.to_string_lossy());
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub.")).unwrap();
        std::fs::create_dir_all(root.join("sub2")).unwrap();
        std::fs::create_dir_all(root.join("sub2.")).unwrap();
        std::fs::write(root.join("sub.").join("inner.txt"), "x").unwrap();
        std::fs::write(root.join("sub2").join("decoy.txt"), "x").unwrap();
        std::fs::write(root.join("sub2.").join("real.txt"), "x").unwrap();

        let skipped = AtomicUsize::new(0);
        let v = walk_volume('T', &root, &AtomicUsize::new(0), &skipped, &AtomicUsize::new(0), &AtomicBool::new(false)).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        let path_of = |name: &str| -> Vec<String> {
            v.by_name.iter().copied().filter(|&i| v.name(i) == name).map(|i| v.full_path(i)).collect()
        };
        assert_eq!(skipped.load(Ordering::Relaxed), 0);
        assert_eq!(path_of("inner.txt"), [r"T:\sub.\inner.txt"]);
        assert_eq!(path_of("real.txt"), [r"T:\sub2.\real.txt"]);
        assert_eq!(path_of("decoy.txt"), [r"T:\sub2\decoy.txt"]);
    }

    /// Junctions (like mount points and directory symbolic links) are listed but not walked, and
    /// counted, so the status bar can say that their contents are not indexed there. They used
    /// to be left out without any sign.
    #[cfg(windows)]
    #[test]
    fn reparse_folders_are_counted() {
        let root = std::env::temp_dir().join(format!("anything-walk-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real").join("file.txt"), "").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join("link"))
            .arg(root.join("real"))
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed: {made:?}");

        let (skipped, not_followed) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let v = walk_volume('T', &root, &AtomicUsize::new(0), &skipped, &not_followed, &AtomicBool::new(false)).unwrap();
        let _ = std::fs::remove_dir(root.join("link"));
        let _ = std::fs::remove_dir_all(&root);

        let mut paths: Vec<String> = v.by_name.iter().map(|&i| v.full_path(i)).collect();
        paths.sort();
        assert_eq!(paths, [r"T:\link", r"T:\real", r"T:\real\file.txt"]);
        assert_eq!(not_followed.load(Ordering::Relaxed), 1);
        assert_eq!(skipped.load(Ordering::Relaxed), 0);
    }

    /// A symbolic link to a folder is listed but not entered, and counted like a junction on
    /// Windows. It used to be left out of the count, so the index looked complete.
    #[cfg(unix)]
    #[test]
    fn symlinked_folders_are_counted() {
        let root = std::env::temp_dir().join(format!("anything-walk-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real").join("file.txt"), "").unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();

        let (skipped, not_followed) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let v = walk_volume('T', &root, &AtomicUsize::new(0), &skipped, &not_followed, &AtomicBool::new(false)).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(v.len(), 3);
        assert_eq!(not_followed.load(Ordering::Relaxed), 1);
        assert_eq!(skipped.load(Ordering::Relaxed), 0);
    }

    /// Runs `read_one_dir` alone and returns the batches it sent.
    fn read_alone(dir: &Path, skipped: &AtomicUsize, cancel: &AtomicBool) -> Vec<Vec<Raw>> {
        read_alone_from(dir, 1, skipped, cancel).0
    }

    /// Like `read_alone`, handing out ids from `first_id`; also says whether ids ran out.
    fn read_alone_from(dir: &Path, first_id: u32, skipped: &AtomicUsize, cancel: &AtomicBool) -> (Vec<Vec<Raw>>, bool) {
        let not_followed = AtomicUsize::new(0);
        let shared = Shared::new(first_id, skipped, &not_followed, cancel);
        let (work_tx, _work_rx) = unbounded();
        let (out_tx, out_rx) = unbounded();
        read_one_dir(dir, 0, &shared, &mut Vec::new(), &work_tx, &out_tx);
        drop(out_tx);
        (out_rx.iter().collect(), shared.out_of_ids.load(Ordering::Relaxed))
    }

    /// MIN-04: entry ids are `u32`. The counter used to wrap to 0, the root's id, after 2^32
    /// entries; it now stops at the last valid id and the walk fails.
    #[test]
    fn ids_never_wrap_to_the_root() {
        let dir = std::env::temp_dir().join(format!("anything-walk-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            std::fs::write(dir.join(format!("{i}.txt")), "").unwrap();
        }
        let (batches, out_of_ids) = read_alone_from(&dir, NONE - 2, &AtomicUsize::new(0), &AtomicBool::new(false));
        let _ = std::fs::remove_dir_all(&dir);

        let ids: Vec<u32> = batches.iter().flatten().map(|r| r.idx).collect();
        assert!(out_of_ids);
        assert_eq!(ids, [NONE - 2, NONE - 1]);
    }

    /// Concurrent workers used to keep drawing ids past the limit (`NONE`, 0, 1, …) from a
    /// wrapping counter before seeing `out_of_ids`. The allocator now refuses for good.
    #[test]
    fn id_allocator_refuses_after_the_limit() {
        let next = AtomicU32::new(NONE - 2);
        assert_eq!(next_entry_id(&next), Some(NONE - 2));
        assert_eq!(next_entry_id(&next), Some(NONE - 1));
        for _ in 0..3 {
            assert_eq!(next_entry_id(&next), None);
        }
        assert_eq!(next.load(Ordering::Relaxed), NONE);
    }

    /// A name with an unpaired surrogate used to be stored with U+FFFD, a name that does not
    /// denote the file, and its folder was walked under that wrong path. It is now stored as `?`,
    /// counted as skipped, and the folder is not entered.
    #[cfg(windows)]
    #[test]
    fn invalid_unicode_names_are_counted_and_not_entered() {
        use std::os::windows::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!("anything-walk-lossy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bad = dir.join(std::ffi::OsString::from_wide(&[0x61, 0xD800]));
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("inner.txt"), "").unwrap();
        let (skipped, not_followed) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (tx, rx) = unbounded();
        let cancel = AtomicBool::new(false);
        let shared = Shared::new(1, &skipped, &not_followed, &cancel);
        let (out_tx, out_rx) = unbounded();
        read_one_dir(&dir, 0, &shared, &mut Vec::new(), &tx, &out_tx);
        drop(out_tx);
        let _ = std::fs::remove_dir_all(&dir);

        let names: Vec<String> = out_rx.iter().flatten().map(|r| r.name).collect();
        assert_eq!(names, ["?"]);
        assert_eq!(skipped.load(Ordering::Relaxed), 1);
        // Not entered because of its name, not because it is a reparse point.
        assert_eq!(not_followed.load(Ordering::Relaxed), 0);
        assert!(rx.try_recv().is_err());
    }

    /// On Unix a name that is not UTF-8 was indexed as `?`, a real name there: opening or
    /// editing it reached the file actually named `?`. It is now left out and counted.
    #[cfg(unix)]
    #[test]
    fn non_utf8_names_are_left_out() {
        use std::os::unix::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!("anything-walk-non-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Some file systems (macOS APFS) refuse such names: nothing to test there.
        if std::fs::write(dir.join(std::ffi::OsString::from_vec(b"a\xFF".to_vec())), "").is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        std::fs::write(dir.join("?"), "").unwrap();
        let (skipped, not_followed) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (tx, _rx) = unbounded();
        let cancel = AtomicBool::new(false);
        let shared = Shared::new(1, &skipped, &not_followed, &cancel);
        let (out_tx, out_rx) = unbounded();
        read_one_dir(&dir, 0, &shared, &mut Vec::new(), &tx, &out_tx);
        drop(out_tx);
        let _ = std::fs::remove_dir_all(&dir);

        let names: Vec<String> = out_rx.iter().flatten().map(|r| r.name).collect();
        assert_eq!(names, ["?"], "only the file really named `?`");
        assert_eq!(skipped.load(Ordering::Relaxed), 1);
    }

    /// MIN-02: unreadable folders are counted instead of silently missing.
    #[test]
    fn unreadable_folders_are_counted() {
        let skipped = AtomicUsize::new(0);
        let missing = std::env::temp_dir().join(format!("anything-walk-missing-{}", std::process::id()));
        assert!(read_alone(&missing, &skipped, &AtomicBool::new(false)).is_empty());
        assert_eq!(skipped.load(Ordering::Relaxed), 1);
    }

    /// MIN-01: a big folder reaches the collector in bounded batches, and cancellation stops the
    /// listing part-way instead of after the whole folder.
    #[test]
    fn big_folders_are_streamed_and_cancellable() {
        let dir = std::env::temp_dir().join(format!("anything-walk-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..3 * BATCH + 1 {
            std::fs::write(dir.join(format!("{i}.txt")), "").unwrap();
        }
        let batches = read_alone(&dir, &AtomicUsize::new(0), &AtomicBool::new(false));
        let cancelled = read_alone(&dir, &AtomicUsize::new(0), &AtomicBool::new(true));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(batches.len(), 4);
        assert!(batches.iter().all(|b| b.len() <= BATCH));
        assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 3 * BATCH + 1);
        assert!(cancelled.is_empty());
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use crate::index::{Index, SortKey};
    use crate::search::{Query, SearchOptions, Sort, search};
    use std::sync::Arc;

    /// `ANYTHING_BENCH_ROOT=D:\ cargo test --release bench_real_drive -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_real_drive() {
        let root = std::env::var("ANYTHING_BENCH_ROOT").unwrap_or_else(|_| r"D:\".into());
        let letter = root.chars().next().unwrap().to_ascii_uppercase();
        let t = Instant::now();
        let v = walk_volume(letter, Path::new(&root), &AtomicUsize::new(0), &AtomicUsize::new(0), &AtomicUsize::new(0), &AtomicBool::new(false))
            .unwrap();
        eprintln!("walk: {} entries in {:.2?} (build incl. sorting {:.2?})", v.len(), t.elapsed(), v.build_time);

        let path = std::env::temp_dir().join("anything-bench.idx");
        let t = Instant::now();
        v.save(&path).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        eprintln!("cache save: {:.2?} ({} MB)", t.elapsed(), size / 1_000_000);
        let t = Instant::now();
        let v = crate::index::VolumeIndex::load(&path, letter).unwrap();
        eprintln!("cache load: {:.2?}", t.elapsed());
        let _ = std::fs::remove_file(&path);

        let index = Index::default().with_volume(Arc::new(v));
        for (q, key) in [
            ("", SortKey::Name),
            ("a", SortKey::Name),
            ("main", SortKey::Name),
            ("*.rs", SortKey::Size),
            ("ext:png;jpg size:>1mb", SortKey::Modified),
            (r"github\ readme", SortKey::Path),
            (r"regex:^[0-9]+\.txt$", SortKey::Name),
        ] {
            let query = Query::parse(q, SearchOptions::default()).unwrap();
            let t = Instant::now();
            let hits = search(&index, &query, Sort { key, descending: false }, &|| false).unwrap();
            eprintln!("search {q:<26} {:>9} hits in {:.1?}", hits.len(), t.elapsed());
        }
    }
}
