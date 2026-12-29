//! Follows the changes on a drive with `ReadDirectoryChangesW`, so its index can be patched
//! (`index::patch`) instead of going stale until the next scan. This needs no administrator
//! rights and works on every local file system, NTFS or not. Windows only.

use crate::index::patch::{Change, Disk, Meta, Stat};
use crate::memory::{OutOfMemory, try_push};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Most bytes of reported changes waiting for the receiver; more are dropped and counted as an
/// overflow.
const MAX_QUEUED_BYTES: usize = 8 << 20;

/// What the watcher thread and its receiver share.
#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// Changes were lost since the receiver last asked: only a new scan brings the index up to
    /// date.
    overflow: AtomicBool,
    /// Bytes the changes waiting in the channel take (see [`cost`]).
    queued: AtomicUsize,
    /// Why watching stopped (the drive went away, for example), once it has.
    failed: Mutex<Option<String>>,
}

/// Memory a batch of changes takes while it waits.
fn cost(batch: &[Change]) -> usize {
    batch
        .iter()
        .map(|c| {
            std::mem::size_of::<Change>()
                + match c {
                    Change::Path(p) | Change::Added(p) => p.len(),
                    Change::Renamed { from, to } => from.len() + to.len(),
                }
        })
        .sum()
}

/// The watcher thread's end: sends changes without ever blocking, and drops them (setting the
/// overflow flag) once [`MAX_QUEUED_BYTES`] are waiting.
struct Outbox {
    events: Sender<Vec<Change>>,
    shared: Arc<Shared>,
    limit: usize,
}

impl Outbox {
    fn send(&self, batch: Vec<Change>) {
        let cost = cost(&batch);
        if self.shared.queued.load(Ordering::Relaxed) + cost > self.limit {
            self.overflow();
            return;
        }
        self.shared.queued.fetch_add(cost, Ordering::Relaxed);
        // The receiver lives as long as the thread: `Watcher` joins it before dropping it.
        let _ = self.events.send(batch);
    }

    fn overflow(&self) {
        self.shared.overflow.store(true, Ordering::Relaxed);
    }

    fn fail(&self, why: String) {
        *self.shared.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
    }
}

/// The receiving end of an [`Outbox`].
struct Inbox {
    events: Receiver<Vec<Change>>,
    shared: Arc<Shared>,
}

impl Inbox {
    /// The next batch, waiting up to `timeout`. A watcher thread that ended without saying why
    /// (it panicked) counts as failed, so the receiver does not wait on it for ever.
    fn recv(&self, timeout: Duration) -> Option<Vec<Change>> {
        match self.events.recv_timeout(timeout) {
            Ok(batch) => {
                self.shared.queued.fetch_sub(cost(&batch), Ordering::Relaxed);
                Some(batch)
            }
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                self.shared.failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| "the watcher stopped".into());
                None
            }
        }
    }
}

fn channel(limit: usize) -> (Outbox, Inbox) {
    let (tx, rx) = unbounded();
    let shared = Arc::new(Shared::default());
    (Outbox { events: tx, shared: Arc::clone(&shared), limit }, Inbox { events: rx, shared })
}

/// Watches a folder and everything below it until dropped.
pub struct Watcher {
    inbox: Inbox,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.inbox.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Watcher {
    /// Starts watching `root` (normally a verbatim drive root, `\\?\X:\`). Returns once the first
    /// read is armed, so every change made from then on is reported. Fails when the folder
    /// cannot be watched.
    pub fn start(root: &Path) -> std::io::Result<Watcher> {
        let dir = sys::open(root)?;
        let (outbox, inbox) = channel(MAX_QUEUED_BYTES);
        let (armed_tx, armed_rx) = crossbeam_channel::bounded(1);
        let thread = std::thread::Builder::new().name(format!("watch {}", root.display())).spawn({
            let root = root.to_path_buf();
            move || sys::run(dir, &root, &outbox, armed_tx)
        })?;
        let mut watcher = Watcher { inbox, thread: Some(thread) };
        match armed_rx.recv() {
            Ok(Ok(())) => Ok(watcher),
            Ok(Err(e)) => Err(e),
            // The thread ended without a word: it panicked.
            Err(_) => {
                drop(watcher.thread.take().map(JoinHandle::join));
                Err(std::io::Error::other("the watcher thread ended"))
            }
        }
    }

    /// A watcher whose thread has already ended without a word, as one that panicked.
    #[cfg(test)]
    pub fn ended() -> Watcher {
        let (_, inbox) = channel(MAX_QUEUED_BYTES);
        Watcher { inbox, thread: None }
    }

    /// The next batch of changes, waiting up to `timeout` for one. Paths are relative to the
    /// watched folder. Returns at once, with [`Watcher::failure`] set, once watching has ended.
    pub fn recv(&self, timeout: Duration) -> Option<Vec<Change>> {
        self.inbox.recv(timeout)
    }

    /// Whether changes were lost since the last call.
    pub fn take_overflow(&self) -> bool {
        self.inbox.shared.overflow.swap(false, Ordering::Relaxed)
    }

    /// Why watching stopped, if it has.
    pub fn failure(&self) -> Option<String> {
        self.inbox.shared.failed.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

const FILE_ACTION_ADDED: u32 = 1;
const FILE_ACTION_REMOVED: u32 = 2;
const FILE_ACTION_RENAMED_OLD_NAME: u32 = 4;
const FILE_ACTION_RENAMED_NEW_NAME: u32 = 5;

/// Reads the `FILE_NOTIFY_INFORMATION` records in `buf` as (action, path) pairs. Stops at the
/// first record that does not fit. A path that is not valid Unicode is left out, as the index
/// cannot name it (and a similar path could name another item): an item renamed to one is gone,
/// and one renamed from one is new.
fn records(buf: &[u8]) -> Vec<(u32, String)> {
    let u32_at = |at: usize| buf.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let mut out = Vec::new();
    let mut at = 0usize;
    while let (Some(next), Some(action), Some(len)) = (u32_at(at), u32_at(at + 4), u32_at(at + 8)) {
        let Some(name) = buf.get(at + 12..at + 12 + len as usize) else { break };
        let units: Vec<u16> = name.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        match String::from_utf16(&units) {
            Ok(path) => out.push((action, path)),
            Err(_) => {
                if action == FILE_ACTION_RENAMED_NEW_NAME
                    && let Some((old, _)) = out.last_mut().filter(|(old, _)| *old == FILE_ACTION_RENAMED_OLD_NAME)
                {
                    *old = FILE_ACTION_REMOVED;
                }
            }
        }
        if next == 0 {
            break;
        }
        at += next as usize;
    }
    out
}

/// Turns records into changes: a rename's old and new name become one [`Change::Renamed`]; a new
/// item, and a new name without its old one, a [`Change::Added`]; everything else, and an old
/// name alone, names a path to check. Windows reports a move to another folder as a removal and
/// an addition.
fn changes(records: Vec<(u32, String)>) -> Vec<Change> {
    let mut out = Vec::new();
    let mut old: Option<String> = None;
    for (action, path) in records {
        match action {
            FILE_ACTION_RENAMED_OLD_NAME => {
                if let Some(o) = old.replace(path) {
                    out.push(Change::Path(o));
                }
            }
            FILE_ACTION_RENAMED_NEW_NAME => match old.take() {
                Some(from) => out.push(Change::Renamed { from, to: path }),
                None => out.push(Change::Added(path)),
            },
            _ => {
                out.extend(old.take().map(Change::Path));
                // Each change is checked against the disk as it is now, so the same path reported
                // again right away (added, then modified) needs checking only once.
                if action == FILE_ACTION_ADDED {
                    if !matches!(out.last(), Some(Change::Added(p)) if *p == path) {
                        out.push(Change::Added(path));
                    }
                } else if !matches!(out.last(), Some(Change::Path(p) | Change::Added(p)) if *p == path) {
                    out.push(Change::Path(path));
                }
            }
        }
    }
    out.extend(old.map(Change::Path));
    out
}

/// The disk the changes happened on, for [`crate::index::patch`].
pub struct LiveDisk {
    root: PathBuf,
}

impl LiveDisk {
    pub fn new(root: PathBuf) -> Self {
        LiveDisk { root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        if rel.is_empty() { self.root.clone() } else { self.root.join(rel) }
    }
}

fn meta(m: &std::fs::Metadata) -> Meta {
    let (attrs, size, mtime) = crate::walk::attributes(m);
    Meta { attrs, size, mtime }
}

impl Disk for LiveDisk {
    fn stat(&self, rel: &str) -> Stat {
        match std::fs::symlink_metadata(self.path(rel)) {
            Ok(m) => Stat::Found(meta(&m)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stat::Missing,
            // ERROR_INVALID_NAME, ERROR_DIRECTORY: a path through a file, or a name no item has.
            Err(e) if matches!(e.raw_os_error(), Some(123 | 267)) => Stat::Missing,
            Err(_) => Stat::Unknown,
        }
    }

    fn list(&self, rel: &str) -> Result<Option<Vec<(String, Meta)>>, OutOfMemory> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(self.path(rel)) else { return Ok(None) };
        for e in rd.flatten() {
            // Names that are not valid Unicode are left out, as the scans do with their contents.
            if let (Ok(name), Ok(m)) = (e.file_name().into_string(), e.metadata()) {
                try_push(&mut out, (name, meta(&m)))?;
            }
        }
        Ok(Some(out))
    }
}

mod sys {
    use super::{Outbox, changes, records};
    use crossbeam_channel::Sender;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0, CM_NOTIFY_FILTER_0_1,
        CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CM_Register_Notification, CM_Unregister_Notification, CR_SUCCESS, HCMNOTIFICATION,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_IO_INCOMPLETE, ERROR_NOTIFY_ENUM_DIR, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetLongPathNameW, OPEN_EXISTING, ReadDirectoryChangesW,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

    /// Size of the buffer the changes are read into. Changes that do not fit before it is read
    /// again are lost (and reported as an overflow).
    const BUFFER_BYTES: usize = 512 << 10;
    /// How often a waiting watcher checks whether it should stop, in milliseconds.
    const STOP_CHECK_MS: u32 = 250;

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    pub fn open(root: &Path) -> io::Result<OwnedHandle> {
        let name = wide(root);
        // SAFETY: `name` is NUL-terminated and outlives the call; the other arguments are flags
        // and null pointers the function accepts.
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `h` is a valid handle that nothing else owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    /// Replaces 8.3 short names (`PROGRA~1`) in `rel`, which notifications sometimes carry, by
    /// the long names the index holds. Paths that no longer exist keep their last component.
    fn long_names(root: &Path, rel: String) -> String {
        if !rel.contains('~') {
            return rel;
        }
        let long = |rel: &str| -> Option<String> {
            let full = wide(&root.join(rel));
            let mut buf = vec![0u16; 1024];
            loop {
                // SAFETY: `full` is NUL-terminated and `buf` holds `buf.len()` units.
                let n = unsafe { GetLongPathNameW(full.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
                if n == 0 || n > 1 << 16 {
                    return None;
                }
                if n < buf.len() {
                    buf.truncate(n);
                    break;
                }
                buf.resize(n, 0);
            }
            let long = std::ffi::OsString::from_wide(&buf).into_string().ok()?;
            let prefix = root.to_str()?;
            let rest = long.get(..prefix.len()).filter(|p| p.eq_ignore_ascii_case(prefix)).map(|_| &long[prefix.len()..])?;
            Some(rest.trim_start_matches('\\').to_owned())
        };
        if let Some(l) = long(&rel) {
            return l;
        }
        match rel.rsplit_once('\\') {
            Some((parent, name)) => match long(parent) {
                Some(p) if !p.is_empty() => format!("{p}\\{name}"),
                _ => rel,
            },
            None => rel,
        }
    }

    /// The `OVERLAPPED` and buffer of the reads, on the heap and only ever reached through raw
    /// pointers: Windows writes to both while a read is outstanding, so no Rust reference to
    /// them may exist then. Freed when dropped, which `run` only lets happen once no read is
    /// outstanding.
    struct Io {
        ov: *mut OVERLAPPED,
        buf: *mut u64,
    }

    impl Io {
        fn new() -> Io {
            // SAFETY: an all-zero OVERLAPPED is valid.
            let ov = Box::into_raw(Box::new(unsafe { std::mem::zeroed::<OVERLAPPED>() }));
            // `u64`s, so the buffer is DWORD-aligned as the function requires.
            let buf = Box::into_raw(vec![0u64; BUFFER_BYTES / 8].into_boxed_slice()).cast::<u64>();
            Io { ov, buf }
        }
    }

    impl Drop for Io {
        fn drop(&mut self) {
            // SAFETY: both come from `Box::into_raw` in `Io::new`, with these types and length,
            // and no read uses them any more (see `Io`).
            unsafe {
                drop(Box::from_raw(self.ov));
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(self.buf, BUFFER_BYTES / 8)));
            }
        }
    }

    /// How long Windows is kept waiting for the watched folder to be closed.
    const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);

    /// Shared with [`on_device_event`], which Windows calls on a thread of its own.
    #[derive(Default)]
    pub struct Release {
        /// The user asked to remove the drive, which an open handle on it prevents.
        asked: AtomicBool,
        closed: Mutex<bool>,
        changed: Condvar,
    }

    /// Hears of the drive's safe removal until dropped.
    pub struct RemovalNotice {
        notice: HCMNOTIFICATION,
        /// From `Box::into_raw`; read by the callback, and freed once it cannot run any more.
        release: *mut Release,
    }

    impl RemovalNotice {
        /// For the drive the open folder `h` is on. `None` when Windows does not tell: the drive
        /// is watched all the same.
        pub fn register(h: HANDLE) -> Option<RemovalNotice> {
            let filter = CM_NOTIFY_FILTER {
                cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
                Flags: 0,
                FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
                Reserved: 0,
                u: CM_NOTIFY_FILTER_0 { DeviceHandle: CM_NOTIFY_FILTER_0_1 { hTarget: h } },
            };
            let release = Box::into_raw(Box::<Release>::default());
            let mut notice: HCMNOTIFICATION = std::ptr::null_mut();
            // SAFETY: `filter` is initialised for its type and `notice` writable; `release` stays
            // allocated until the notice is unregistered (`drop`).
            let result = unsafe { CM_Register_Notification(&filter, release.cast(), Some(on_device_event), &mut notice) };
            if result != CR_SUCCESS {
                // SAFETY: from `Box::into_raw` above; nothing was registered that could use it.
                drop(unsafe { Box::from_raw(release) });
                return None;
            }
            Some(RemovalNotice { notice, release })
        }

        fn release(&self) -> &Release {
            // SAFETY: allocated for as long as `self` lives, and only ever shared.
            unsafe { &*self.release }
        }

        fn asked(&self) -> bool {
            self.release().asked.load(Ordering::Relaxed)
        }

        /// Lets a waiting callback return: the folder is closed.
        fn closed(&self) {
            let release = self.release();
            *release.closed.lock().unwrap_or_else(|e| e.into_inner()) = true;
            release.changed.notify_all();
        }
    }

    impl Drop for RemovalNotice {
        fn drop(&mut self) {
            // Unregistering waits for a running callback, which must not wait for the timeout.
            self.closed();
            // SAFETY: registered in `register`, unregistered only here and not by the callback.
            // Afterwards the callback does not run any more, so `release` can be freed.
            unsafe {
                CM_Unregister_Notification(self.notice);
                drop(Box::from_raw(self.release));
            }
        }
    }

    /// Asks the watcher to close the folder and waits until it has: Windows checks for open
    /// handles once this returns. The drive is never refused.
    unsafe extern "system" fn on_device_event(
        _notice: HCMNOTIFICATION,
        context: *const core::ffi::c_void,
        action: CM_NOTIFY_ACTION,
        _data: *const CM_NOTIFY_EVENT_DATA,
        _size: u32,
    ) -> u32 {
        if action == CM_NOTIFY_ACTION_DEVICEQUERYREMOVE {
            // SAFETY: the `Release` given to `register`, alive until the notice is unregistered.
            let release = unsafe { &*context.cast::<Release>() };
            release.asked.store(true, Ordering::Relaxed);
            let closed = release.closed.lock().unwrap_or_else(|e| e.into_inner());
            drop(release.changed.wait_timeout_while(closed, RELEASE_TIMEOUT, |closed| !*closed));
        }
        0
    }

    /// Plays the removal of the drive: whether Windows would be told that it can go on only once
    /// the folder is closed.
    #[cfg(test)]
    pub fn waits_until_closed(notice: &RemovalNotice) -> bool {
        let release = notice.release as usize;
        let windows = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            // SAFETY: as Windows calls it; the caller's `notice` outlives this thread, joined below.
            unsafe { on_device_event(std::ptr::null_mut(), release as *const _, CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, std::ptr::null(), 0) };
            start.elapsed()
        });
        while !notice.asked() {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(50));
        let waited = !windows.is_finished();
        notice.closed();
        waited && windows.join().unwrap() < RELEASE_TIMEOUT
    }

    /// The result of the read started with `ov` (the bytes it wrote, or its error), once Windows
    /// is done with `ov` and its buffer. Asks without waiting on the event, so completion is
    /// established even when waiting on the event failed.
    ///
    /// # Safety
    /// `ov` must point to the live `OVERLAPPED` of a read started on `h` whose buffer is alive.
    unsafe fn finish(h: HANDLE, ov: *const OVERLAPPED) -> io::Result<u32> {
        loop {
            let mut got = 0u32;
            // SAFETY: the caller's guarantee; not waiting (the last argument), this only reads
            // the request's status through the pointer.
            if unsafe { GetOverlappedResult(h, ov, &mut got, 0) } != 0 {
                return Ok(got);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_IO_INCOMPLETE as i32) {
                return Err(err);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Cancels the read started with `ov` and returns once it has finished with its buffer.
    ///
    /// # Safety
    /// As for [`finish`].
    unsafe fn cancel(h: HANDLE, ov: *const OVERLAPPED) {
        // SAFETY: the caller's guarantee.
        unsafe {
            CancelIoEx(h, ov);
            let _ = finish(h, ov);
        }
    }

    /// Reads changes until stopped or until watching fails. `armed` hears whether the first read
    /// could be started.
    pub fn run(dir: OwnedHandle, root: &Path, out: &Outbox, armed: Sender<io::Result<()>>) {
        let mut armed = Some(armed);
        let fail = |armed: &mut Option<Sender<io::Result<()>>>, err: io::Error| match armed.take() {
            Some(a) => drop(a.send(Err(err))),
            None => out.fail(err.to_string()),
        };
        let h = dir.as_raw_handle();
        // SAFETY: null attributes and name are allowed; a manual-reset event, initially unset.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            fail(&mut armed, io::Error::last_os_error());
            return;
        }
        // SAFETY: `event` is a valid handle that nothing else owns.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let removal = RemovalNotice::register(h);
        // Declared after `event` and `dir`, so it is dropped before they are closed.
        let io = Io::new();
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_CREATION;
        let stop = || out.shared.stop.load(Ordering::Relaxed);
        loop {
            // SAFETY: no read is outstanding, so nothing else uses `io.ov`; writing through the
            // pointer creates no reference. An all-zero OVERLAPPED is valid.
            unsafe { io.ov.write(OVERLAPPED { hEvent: event.as_raw_handle(), ..std::mem::zeroed() }) };
            // SAFETY: `event` is a valid event handle.
            unsafe { ResetEvent(event.as_raw_handle()) };
            // SAFETY: `io.buf` holds `BUFFER_BYTES` bytes and `io.ov` is valid; both stay alive
            // and are reached only through these pointers until the read completes: every path
            // below establishes completion (`finish`, or `cancel`) before `io` can be dropped.
            let started = unsafe { ReadDirectoryChangesW(h, io.buf.cast(), BUFFER_BYTES as u32, 1, filter, std::ptr::null_mut(), io.ov, None) };
            if started == 0 {
                fail(&mut armed, io::Error::last_os_error());
                return;
            }
            if let Some(a) = armed.take() {
                let _ = a.send(Ok(()));
            }
            loop {
                // SAFETY: `event` is a valid event handle.
                let waited = unsafe { WaitForSingleObject(event.as_raw_handle(), STOP_CHECK_MS) };
                if waited == WAIT_OBJECT_0 {
                    break;
                }
                if waited != WAIT_TIMEOUT {
                    // WAIT_FAILED: waiting again would fail again, at once, for ever.
                    let err = io::Error::last_os_error();
                    // SAFETY: `io.ov` belongs to the read started above, on `h`, into `io.buf`.
                    unsafe { cancel(h, io.ov) };
                    out.fail(err.to_string());
                    return;
                }
                if stop() {
                    // SAFETY: as above.
                    unsafe { cancel(h, io.ov) };
                    return;
                }
                if let Some(removal) = removal.as_ref().filter(|r| r.asked()) {
                    // SAFETY: as above.
                    unsafe { cancel(h, io.ov) };
                    drop(dir);
                    removal.closed();
                    // The job looks for the drive again, in case it stays after all.
                    out.fail("the drive is being removed".into());
                    return;
                }
            }
            // SAFETY: as above.
            let result = unsafe { finish(h, io.ov) };
            if stop() {
                return;
            }
            let got = match result {
                Ok(got) => got,
                Err(err) if err.raw_os_error() == Some(ERROR_NOTIFY_ENUM_DIR as i32) => {
                    out.overflow();
                    continue;
                }
                // Anything else, cancelled reads included (nothing here cancels them unless it
                // stops), ends watching: the job then starts it again.
                Err(err) => {
                    out.fail(err.to_string());
                    return;
                }
            };
            if got == 0 {
                // The changes did not fit in the buffer.
                out.overflow();
                continue;
            }
            // SAFETY: the read has completed, so nothing writes to the buffer while this view
            // lives; its first `got` bytes (at most its size) were written by the read, and
            // viewing initialized `u64`s as bytes is always valid.
            let bytes = unsafe { std::slice::from_raw_parts(io.buf.cast::<u8>(), (got as usize).min(BUFFER_BYTES)) };
            let list: Vec<_> = records(bytes).into_iter().map(|(action, path)| (action, long_names(root, path))).collect();
            let found = changes(list);
            if !found.is_empty() {
                out.send(found);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(next: u32, action: u32, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut r = Vec::new();
        r.extend_from_slice(&next.to_le_bytes());
        r.extend_from_slice(&action.to_le_bytes());
        r.extend_from_slice(&((units.len() * 2) as u32).to_le_bytes());
        for u in units {
            r.extend_from_slice(&u.to_le_bytes());
        }
        while r.len() % 4 != 0 {
            r.push(0);
        }
        r
    }

    fn buffer(items: &[(u32, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (k, (action, name)) in items.iter().enumerate() {
            let last = k + 1 == items.len();
            let len = record(0, *action, name).len() as u32;
            buf.extend(record(if last { 0 } else { len }, *action, name));
        }
        buf
    }

    #[test]
    fn notification_records_are_read() {
        let buf = buffer(&[(1, "a.txt"), (3, r"dir\é.txt"), (2, "x")]);
        assert_eq!(records(&buf), [(1, "a.txt".into()), (3, r"dir\é.txt".into()), (2, "x".into())]);
        // A name that is not valid Unicode was read as one with U+FFFD, which another item can have.
        let mut buf = buffer(&[(4, "a"), (5, "x"), (4, "y"), (5, "b"), (1, "z")]);
        for at in [2 * 16 - 4, 3 * 16 - 4, 5 * 16 - 4] {
            buf[at..at + 2].copy_from_slice(&0xD800u16.to_le_bytes());
        }
        assert_eq!(changes(records(&buf)), [Change::Path("a".into()), Change::Added("b".into())]);
        let buf = buffer(&[(1, "a.txt"), (3, r"dir\é.txt"), (2, "x")]);
        // A record cut short ends the list instead of reading past the buffer.
        assert_eq!(records(&buf[..buf.len() - 3]).len(), 2);
        assert!(records(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn renames_are_paired() {
        let p = |s: &str| Change::Path(s.into());
        let got = changes(vec![
            (FILE_ACTION_RENAMED_OLD_NAME, "old".into()),
            (FILE_ACTION_RENAMED_NEW_NAME, "new".into()),
            (FILE_ACTION_RENAMED_OLD_NAME, "half".into()),
            (FILE_ACTION_ADDED, "f".into()),
            (3, "f".into()),
            (3, "f".into()),
            (FILE_ACTION_RENAMED_NEW_NAME, "lonely".into()),
            (FILE_ACTION_RENAMED_OLD_NAME, "end".into()),
        ]);
        let added = |s: &str| Change::Added(s.into());
        assert_eq!(got, [Change::Renamed { from: "old".into(), to: "new".into() }, p("half"), added("f"), added("lonely"), p("end")]);
    }

    /// Changes beyond the byte limit are dropped and set the overflow flag, which stays set until
    /// the receiver takes it, even when nothing else is reported after (the drive went quiet).
    #[test]
    fn a_full_queue_sets_the_overflow_flag() {
        let one = |p: &str| vec![Change::Path(p.into())];
        let (out, inbox) = channel(2 * cost(&one("a")));
        let watcher = Watcher { inbox, thread: None };
        out.send(one("a"));
        out.send(one("b"));
        out.send(one("c"));
        assert!(watcher.take_overflow());
        assert!(!watcher.take_overflow());
        let tick = Duration::from_millis(1);
        assert_eq!(watcher.recv(tick), Some(one("a")));
        assert_eq!(watcher.recv(tick), Some(one("b")));
        assert_eq!(watcher.recv(tick), None);
        // Taking them made room again.
        out.send(one("d"));
        assert_eq!(watcher.recv(tick), Some(one("d")));
        assert!(!watcher.take_overflow());
        assert_eq!(watcher.failure(), None);
        out.fail("the drive went away".into());
        assert_eq!(watcher.failure().as_deref(), Some("the drive went away"));
    }

    /// An open handle keeps Windows from removing a drive safely, so the watcher hears of it and
    /// closes its own. Removing a drive cannot be tested here; the callback is called instead.
    #[test]
    fn the_folder_is_closed_when_its_drive_is_removed() {
        let dir = sys::open(&crate::util::fs_path(&std::env::temp_dir().to_string_lossy())).unwrap();
        let notice = sys::RemovalNotice::register(std::os::windows::io::AsRawHandle::as_raw_handle(&dir));
        assert!(notice.is_some(), "Windows does not tell about the drive's removal");
        assert!(sys::waits_until_closed(&notice.unwrap()));
    }

    /// Changes made on disk right after `start` returns reach the watcher, and patching a scanned
    /// index with them gives what a new scan gives.
    #[test]
    fn watched_changes_patch_a_scanned_index() {
        use crate::index::patch::Deferred;
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;
        let plain = std::env::temp_dir().join(format!("anything-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&plain);
        std::fs::create_dir_all(plain.join("keep")).unwrap();
        std::fs::write(plain.join("keep").join("old.txt"), "old").unwrap();
        for (folder, name) in [("dist", "before.txt"), (r"other\dist", "after.txt")] {
            std::fs::create_dir_all(plain.join(folder)).unwrap();
            std::fs::write(plain.join(folder).join(name), "x").unwrap();
        }
        let root = crate::util::fs_path(&plain.to_string_lossy());
        let scan = || {
            let zero = || AtomicUsize::new(0);
            crate::walk::walk_volume('T', &root, &zero(), &zero(), &zero(), &AtomicBool::new(false)).unwrap()
        };
        let before = scan();

        let watcher = Watcher::start(&root).unwrap();
        std::fs::create_dir_all(plain.join("new").join("deep")).unwrap();
        std::fs::write(plain.join("new").join("deep").join("a.txt"), "hello").unwrap();
        std::fs::write(plain.join("keep").join("old.txt"), "longer now").unwrap();
        std::fs::rename(plain.join("keep"), plain.join("kept")).unwrap();
        // Another folder takes the place of a deleted one.
        std::fs::remove_dir_all(plain.join("dist")).unwrap();
        std::fs::rename(plain.join("other").join("dist"), plain.join("dist")).unwrap();

        let disk = LiveDisk::new(root.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        let all = |v: &crate::index::VolumeIndex| {
            let mut c: Vec<(String, u64)> = v.by_name.iter().map(|&i| (v.full_path(i), v.entry(i).size)).collect();
            c.sort();
            c
        };
        let expected = all(&scan());
        // Everything reported so far, applied as one batch (as the indexer batches them).
        let mut reported = Vec::new();
        let mut v = before.clone();
        while all(&v) != expected && Instant::now() < deadline {
            if let Some(c) = watcher.recv(Duration::from_millis(200)) {
                reported.extend(c);
                v = before.clone();
                v.apply(&reported, &mut Deferred::default(), &disk).unwrap();
            }
        }
        drop(watcher);
        let _ = std::fs::remove_dir_all(&plain);
        assert_eq!(all(&v), expected);
    }
}
