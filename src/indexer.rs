//! Discovers drives and keeps one [`VolumeIndex`] per drive up to date in the background:
//! load the on-disk cache first (instant), then rebuild via the MFT (admin) or a folder walk.
//! On Windows the job then follows the drive's changes and patches the index as they happen.

#[cfg(windows)]
use crate::index::patch::{Applied, Change, Deferred, Disk};
use crate::index::{Source, VolumeIndex, cache_path};
#[cfg(windows)]
use crate::memory::OutOfMemory;
use crate::mft_helper::MftHelper;
#[cfg(windows)]
use crate::watch::{LiveDisk, Watcher};
use crate::{mft, walk};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::collections::BTreeMap;
#[cfg(windows)]
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::time::Instant;
use std::time::{Duration, SystemTime};

/// Followed changes are applied in batches, at most this often…
#[cfg(windows)]
const MIN_APPLY_INTERVAL: Duration = Duration::from_secs(1);
/// …and at least this often while changes keep coming. Between the two, the wait is twenty times
/// the last batch's cost, so patching a big index never takes more than a few percent of a core.
#[cfg(windows)]
const MAX_APPLY_INTERVAL: Duration = Duration::from_secs(30);
/// Changes that could not be applied because the memory ran out are applied again after
/// [`MAX_APPLY_INTERVAL`], doubling up to this while it keeps running out.
#[cfg(windows)]
const MAX_MEMORY_RETRY: Duration = Duration::from_secs(10 * 60);
/// How often a following job checks for changes and for being cancelled.
#[cfg(windows)]
const FOLLOW_TICK: Duration = Duration::from_millis(250);
/// A patched index is written to the cache this long after its first unsaved change, so a restart
/// does not lose what was followed: per million entries, as rewriting the cache costs about 80 MB
/// per million, but at least [`MIN_SAVE_INTERVAL`] and at most [`MAX_SAVE_INTERVAL`].
#[cfg(windows)]
const SAVE_INTERVAL_PER_MILLION: Duration = Duration::from_secs(30 * 60);
#[cfg(windows)]
const MIN_SAVE_INTERVAL: Duration = Duration::from_secs(10 * 60);
#[cfg(windows)]
const MAX_SAVE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// After lost changes, the drive is scanned again, but not sooner than this after the last scan
/// (or three times as long as that scan took). Each failed rescan doubles the wait, up to
/// [`MAX_RESCAN_INTERVAL`].
#[cfg(windows)]
const MIN_RESCAN_INTERVAL: Duration = Duration::from_secs(5 * 60);
#[cfg(windows)]
const MAX_RESCAN_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// After the watcher failed (the drive was unplugged, locked or dismounted), it is started again
/// after this, doubling up to [`MAX_WATCH_RETRY`] while it keeps failing.
#[cfg(windows)]
const MIN_WATCH_RETRY: Duration = Duration::from_secs(30);
#[cfg(windows)]
const MAX_WATCH_RETRY: Duration = Duration::from_secs(10 * 60);
/// Changes waiting to be applied may take this many bytes; beyond it they count as lost.
#[cfg(windows)]
const MAX_PENDING_BYTES: usize = 16 << 20;
/// Most copies of an index kept to apply changes to (see [`Copies`]): the window can hold three
/// at once (the newest, the one its results show and the one the quick search bar's show).
#[cfg(windows)]
const MAX_COPIES: usize = 4;
/// A copy that missed more batches than this, or batches taking more than [`MAX_LOG_BYTES`], is
/// let go instead of being caught up.
#[cfg(windows)]
const MAX_MISSED_BATCHES: u64 = 64;
#[cfg(windows)]
const MAX_LOG_BYTES: usize = if cfg!(test) { 4096 } else { 32 << 20 };

#[derive(Clone, Debug, PartialEq)]
pub struct Drive {
    pub letter: char,
    pub filesystem: String,
    pub label: String,
    /// The volume's serial number (on Linux and macOS the root's device number), 0 if unknown:
    /// tells a cache of this volume from one of another volume that had the same letter.
    pub volume_id: u64,
}

impl Drive {
    pub fn is_ntfs(&self) -> bool {
        self.filesystem.eq_ignore_ascii_case("NTFS")
    }
}

#[derive(Clone, Debug)]
pub enum Phase {
    Waiting,
    Indexing(Source),
    Ready,
    Failed(String),
}

#[derive(Clone)]
pub struct VolumeStatus {
    pub drive: Drive,
    pub phase: Phase,
    pub progress: Arc<AtomicUsize>,
    /// Expected total for progress (MFT records); 0 when unknown.
    pub total: Arc<AtomicUsize>,
    pub entries: usize,
    pub source: Option<Source>,
    pub built_at: Option<SystemTime>,
    pub build_time: Option<Duration>,
    /// Shown while a rebuild of a cached index is running.
    pub refreshing: bool,
    /// Items the last folder scan could not read (they are missing from the index).
    pub skipped: usize,
    /// Folders the last folder scan listed but did not enter: junctions, symbolic links and
    /// mount points (their contents are not indexed under them).
    pub not_followed: usize,
    /// Why the last index could not be written to the cache, if it could not.
    pub cache_error: Option<String>,
    /// Why the last rebuild of an index that stays searchable failed: its results are stale.
    pub refresh_error: Option<String>,
    /// Changes on the drive are being followed (Windows only), so the index stays current.
    pub watching: bool,
    /// Why changes are not followed, if watching failed.
    pub watch_error: Option<String>,
    /// When followed changes last updated the index.
    pub updated_at: Option<SystemTime>,
    /// The job this status belongs to. Only that job may update it or publish an index.
    generation: u64,
}

/// What a job sends the window, with the job's generation.
pub enum IndexEvent {
    /// An index to search.
    Ready(Arc<VolumeIndex>, u64),
    /// Another volume took the drive's letter (Windows): the old one's index is no longer
    /// searchable, and the drive's details changed.
    #[cfg_attr(not(windows), allow(dead_code))]
    Replaced(Drive, u64),
}

/// An [`IndexEvent`] for the window, from the drive's current job.
pub enum Update {
    Ready(Arc<VolumeIndex>),
    Replaced(Drive),
}

pub struct Indexer {
    pub status: Arc<Mutex<BTreeMap<char, VolumeStatus>>>,
    events: Receiver<IndexEvent>,
    tx: Sender<IndexEvent>,
    /// Cancel flag of the running job for each drive.
    cancels: BTreeMap<char, Arc<AtomicBool>>,
    /// Numbers the jobs, so a superseded one can tell it is no longer current.
    next_generation: Arc<AtomicU64>,
    /// The window itself runs as administrator (started that way): the MFT is read in-process.
    pub elevated: bool,
    /// The elevated NTFS helper, when the user started it (FC-18).
    helper: Option<Arc<MftHelper>>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

#[cfg(windows)]
impl VolumeStatus {
    /// The status of a drive nothing is known about yet, for its job `generation`.
    fn new(drive: Drive, generation: u64) -> Self {
        VolumeStatus {
            drive,
            phase: Phase::Waiting,
            progress: Arc::default(),
            total: Arc::default(),
            entries: 0,
            source: None,
            built_at: None,
            build_time: None,
            refreshing: false,
            skipped: 0,
            not_followed: 0,
            cache_error: None,
            refresh_error: None,
            watching: false,
            watch_error: None,
            updated_at: None,
            generation,
        }
    }
}

impl Indexer {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        let (tx, rx) = unbounded();
        Indexer {
            status: Arc::new(Mutex::new(BTreeMap::new())),
            events: rx,
            tx,
            cancels: BTreeMap::new(),
            next_generation: Arc::default(),
            elevated: is_elevated(),
            helper: None,
            notify: Arc::new(notify),
        }
    }

    /// Uses `helper` to read NTFS drives from the next job on.
    pub fn set_mft_helper(&mut self, helper: MftHelper) {
        self.helper = Some(Arc::new(helper));
    }

    /// Whether NTFS drives are read from the master file table (in-process or by the helper).
    pub fn fast_indexing(&self) -> bool {
        self.elevated || self.helper.as_ref().is_some_and(|h| h.is_alive())
    }

    /// Stops indexing a drive and forgets its status.
    pub fn remove(&mut self, letter: char) {
        if let Some(c) = self.cancels.remove(&letter) {
            c.store(true, Ordering::Relaxed);
        }
        self.status.lock().unwrap_or_else(|e| e.into_inner()).remove(&letter);
    }

    /// (Re)indexes `drives`, cancelling any job already running for them. Cached indexes younger
    /// than `max_age` are used as-is unless `force`.
    pub fn start(&mut self, drives: Vec<Drive>, max_age: Duration, force: bool) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        for drive in drives {
            let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
            let cancel = Arc::new(AtomicBool::new(false));
            if let Some(old) = self.cancels.insert(drive.letter, Arc::clone(&cancel)) {
                old.store(true, Ordering::Relaxed);
            }
            let previous = status.get(&drive.letter).cloned();
            let st = VolumeStatus {
                drive: drive.clone(),
                phase: if previous.as_ref().is_some_and(|p| matches!(p.phase, Phase::Ready)) { Phase::Ready } else { Phase::Waiting },
                progress: Arc::new(AtomicUsize::new(0)),
                total: Arc::new(AtomicUsize::new(0)),
                entries: previous.as_ref().map_or(0, |p| p.entries),
                source: previous.as_ref().and_then(|p| p.source),
                built_at: previous.as_ref().and_then(|p| p.built_at),
                build_time: previous.as_ref().and_then(|p| p.build_time),
                refreshing: false,
                skipped: previous.as_ref().map_or(0, |p| p.skipped),
                not_followed: previous.as_ref().map_or(0, |p| p.not_followed),
                cache_error: previous.as_ref().and_then(|p| p.cache_error.clone()),
                refresh_error: previous.as_ref().and_then(|p| p.refresh_error.clone()),
                watching: false,
                watch_error: None,
                updated_at: previous.as_ref().and_then(|p| p.updated_at),
                generation,
            };
            status.insert(drive.letter, st.clone());

            let job = Job {
                drive,
                status: Arc::clone(&self.status),
                tx: self.tx.clone(),
                cancel,
                generation,
                generations: Arc::clone(&self.next_generation),
                elevated: self.elevated,
                helper: self.helper.clone(),
                notify: Arc::clone(&self.notify),
                progress: st.progress,
                total: st.total,
                max_age,
                force,
                has_index: previous.is_some_and(|p| matches!(p.phase, Phase::Ready)),
            };
            let letter = job.drive.letter;
            if let Err(e) = std::thread::Builder::new()
                .name(format!("index {letter}"))
                .spawn(move || job.run())
                && let Some(s) = status.get_mut(&letter)
            {
                // Without this the drive would wait forever.
                s.phase = Phase::Failed(format!("could not start indexing: {e}"));
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|s| matches!(s.phase, Phase::Waiting | Phase::Indexing(_)) || s.refreshing)
    }

    /// The next update for the window. One a job sent just before it was superseded, or before
    /// its drive was removed, is still queued then: it is dropped here, as it would bring back
    /// an older index or a removed drive.
    pub fn next_update(&self) -> Option<Update> {
        while let Ok(event) = self.events.try_recv() {
            let (letter, generation, update) = match event {
                IndexEvent::Ready(v, generation) => (v.letter, generation, Update::Ready(v)),
                IndexEvent::Replaced(d, generation) => (d.letter, generation, Update::Replaced(d)),
            };
            let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if status.get(&letter).is_some_and(|s| s.generation == generation) {
                return Some(update);
            }
        }
        None
    }
}

struct Job {
    drive: Drive,
    status: Arc<Mutex<BTreeMap<char, VolumeStatus>>>,
    tx: Sender<IndexEvent>,
    cancel: Arc<AtomicBool>,
    /// Matches the drive's status while this is the drive's current job.
    generation: u64,
    /// The last generation number handed out (`Indexer::next_generation`), for the job that
    /// takes over a replaced volume (Windows).
    #[cfg_attr(not(windows), allow(dead_code))]
    generations: Arc<AtomicU64>,
    elevated: bool,
    helper: Option<Arc<MftHelper>>,
    notify: Arc<dyn Fn() + Send + Sync>,
    progress: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
    max_age: Duration,
    force: bool,
    /// The UI already holds an index for this drive (from an earlier pass).
    has_index: bool,
}

impl Job {
    /// Runs `f` on the drive's status while this job is still the drive's current one. The check
    /// and `f` happen under the status lock, which `Indexer::start` and `Indexer::remove` take to
    /// replace or drop the job, so a superseded job can never act after its successor started.
    fn update(&self, f: impl FnOnce(&mut VolumeStatus)) {
        let current = {
            let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            match status.get_mut(&self.drive.letter) {
                Some(s) if s.generation == self.generation => {
                    f(s);
                    true
                }
                _ => false,
            }
        };
        if current {
            (self.notify)();
        }
    }

    /// Sends the index to the UI and marks the drive ready, if this is still the drive's current
    /// job. Sent under the status lock: a superseded job that passed its cancel check just
    /// before a newer job started used to deliver its older index after the newer one.
    fn publish(&self, v: &Arc<VolumeIndex>) {
        self.update(|s| {
            let _ = self.tx.send(IndexEvent::Ready(Arc::clone(v), self.generation));
            s.phase = Phase::Ready;
            s.entries = v.len();
            s.source = Some(v.source);
            s.built_at = Some(v.built_at);
            s.build_time = Some(v.build_time);
        });
    }

    /// Sends an index patched with followed changes to the UI, under the same rule as
    /// [`Job::publish`].
    #[cfg(windows)]
    fn publish_update(&self, v: &Arc<VolumeIndex>) {
        self.update(|s| {
            let _ = self.tx.send(IndexEvent::Ready(Arc::clone(v), self.generation));
            s.entries = v.len();
            s.updated_at = Some(SystemTime::now());
        });
    }

    fn root(&self) -> std::path::PathBuf {
        // Verbatim, so folders named `x.` or `x ` are listed themselves rather than their
        // `x` twin (or nothing): Win32 strips trailing dots and spaces from plain paths (FC-15).
        if cfg!(windows) { crate::util::fs_path(&format!("{}:\\", self.drive.letter)) } else { "/".into() }
    }

    fn run(self) {
        let mut job = self;
        while let Some(next) = job.run_once() {
            job = next;
        }
    }

    /// Indexes the drive and (on Windows) follows it. Returns the job that takes over when
    /// another volume turned up under the drive's letter.
    fn run_once(self) -> Option<Job> {
        let letter = self.drive.letter;
        let mut have_index = self.has_index;
        let mut fresh = false;
        let mut index = None;

        // Changes are watched from the start, so those made while the index is loaded or built
        // are applied to it afterwards rather than missed.
        #[cfg(windows)]
        let mut watcher = self.start_watcher();
        #[cfg(windows)]
        let mut pending = Pending::default();
        // The drive was looked at before this job started, and another disk may have its letter
        // since. The watcher holds on to the volume it was started on, so this is checked after.
        #[cfg(windows)]
        if let Some(drive) = self.replacement() {
            return self.hand_over(drive);
        }

        // A cache of another volume that had this letter (a replaced disk) is not this one's.
        if !self.has_index
            && let Ok(cached) = VolumeIndex::load(&cache_path(letter), letter)
            && cached.volume_id == self.drive.volume_id
        {
            let age = cached.built_at.elapsed().unwrap_or(Duration::MAX);
            fresh = age < self.max_age;
            let cached = Arc::new(cached);
            self.publish(&cached);
            index = Some(cached);
            have_index = true;
        }
        #[cfg(windows)]
        let mut scanned = Scanned { took: Duration::ZERO, lost: false };
        if !fresh || self.force {
            #[cfg(windows)]
            {
                let (v, mut s) = self.scan_following(have_index, watcher.as_ref(), &mut pending);
                // A failed scan leaves a cached index without what changed while nothing followed
                // the drive: it stays behind until a scan succeeds.
                s.lost |= v.is_none();
                if v.is_none()
                    && let Some(drive) = self.replacement()
                {
                    return self.hand_over(drive);
                }
                index = v.or(index);
                scanned = s;
            }
            #[cfg(not(windows))]
            {
                index = self.scan(have_index).or(index);
            }
        }
        // A re-index that failed leaves the window with the index it had, which this job does not
        // hold and so cannot patch, or with none (a locked drive): the scan is tried again rather
        // than ending the job, after which nothing looked at the drive any more.
        #[cfg(windows)]
        if index.is_none() {
            match self.retry_scan(have_index, &mut watcher, &mut pending, scanned.took)? {
                Retried::Indexed(v, s) => (index, scanned) = (Some(v), s),
                Retried::Replaced(drive) => return self.hand_over(drive),
            }
        }
        #[cfg(windows)]
        if let Some(index) = index
            && let Some(replacement) = self.follow(index, watcher, pending, scanned)
        {
            return self.hand_over(replacement);
        }
        #[cfg(not(windows))]
        drop(index);
        None
    }

    /// Another volume that has the drive's letter now, if there is one.
    #[cfg(windows)]
    fn replacement(&self) -> Option<Drive> {
        match resume(self.drive.volume_id, drive_info(self.drive.letter)) {
            Resume::Replaced(drive) => Some(drive),
            Resume::Wait | Resume::Same => None,
        }
    }

    /// Gives the drive to a new job for `drive`, another volume that now has its letter, if this
    /// is still the drive's current job: under a new generation, so nothing this job sent or
    /// sends any more is taken, and starting from an empty index, so nothing of the old volume
    /// is patched with the new one's changes.
    #[cfg(windows)]
    fn hand_over(&self, drive: Drive) -> Option<Job> {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let s = status.get_mut(&self.drive.letter).filter(|s| s.generation == self.generation)?;
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        // Nothing of the old volume's status is about the new one.
        *s = VolumeStatus::new(drive.clone(), generation);
        let (progress, total) = (Arc::clone(&s.progress), Arc::clone(&s.total));
        // Under the lock, like a publication, so it is dropped once the drive is superseded too.
        let _ = self.tx.send(IndexEvent::Replaced(drive.clone(), generation));
        drop(status);
        (self.notify)();
        Some(Job {
            drive,
            status: Arc::clone(&self.status),
            tx: self.tx.clone(),
            cancel: Arc::clone(&self.cancel),
            generation,
            generations: Arc::clone(&self.generations),
            elevated: self.elevated,
            helper: self.helper.clone(),
            notify: Arc::clone(&self.notify),
            progress,
            total,
            max_age: self.max_age,
            force: false,
            has_index: false,
        })
    }

    /// Builds the index from the MFT or a folder scan, saves and publishes it. `have_index`: the
    /// window already shows an index for this drive, which stays until the new one is ready.
    fn scan(&self, have_index: bool) -> Option<Arc<VolumeIndex>> {
        let letter = self.drive.letter;
        let helper = self.helper.as_ref().filter(|h| h.is_alive());
        let use_mft = self.drive.is_ntfs() && (self.elevated || helper.is_some());
        self.update(|s| {
            if have_index {
                s.refreshing = true;
            } else {
                s.phase = Phase::Indexing(if use_mft { Source::Mft } else { Source::Walk });
            }
        });

        let (skipped, not_followed) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mut result = match (use_mft, helper) {
            (false, _) => Err(anyhow::anyhow!("no administrator rights")),
            // A panic in the reader (a parser bug on a volume it misreads) falls back to the
            // folder scan instead of ending the indexing thread with the drive left waiting.
            (true, _) if self.elevated => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                mft::read_volume(letter, &self.progress, &self.total, &self.cancel)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the NTFS reader panicked"))),
            // A job cancelled while it waited for the pipe is not sent, and one cancelled while
            // the helper reads stops that read; an index that arrived anyway is dropped.
            (true, Some(h)) => h.read_volume(letter, &self.progress, &self.total, &self.cancel).and_then(|v| {
                anyhow::ensure!(!self.cancel.load(Ordering::Relaxed), "cancelled");
                Ok(v)
            }),
            (true, None) => unreachable!("use_mft implies elevation or a helper"),
        };
        if result.is_err() && !self.cancel.load(Ordering::Relaxed) {
            self.total.store(0, Ordering::Relaxed);
            self.update(|s| {
                if !have_index {
                    s.phase = Phase::Indexing(Source::Walk);
                }
            });
            result = walk::walk_volume(letter, &self.root(), &self.progress, &skipped, &not_followed, &self.cancel);
        }

        // An index of another disk must not pass for this one's.
        #[cfg(windows)]
        let result = result.and_then(|v| {
            anyhow::ensure!(self.replacement().is_none(), "another disk took the drive's letter");
            Ok(v)
        });
        match result {
            Ok(mut v) => {
                v.volume_id = self.drive.volume_id;
                // A cancelled (superseded) job must not replace the newer job's cache.
                let superseded = || self.cancel.load(Ordering::Relaxed);
                let cache_error = v.save_unless(&cache_path(letter), &superseded).err().map(|e| e.to_string());
                let v = Arc::new(v);
                self.publish(&v);
                self.update(|s| {
                    s.refreshing = false;
                    s.skipped = skipped.load(Ordering::Relaxed);
                    s.not_followed = not_followed.load(Ordering::Relaxed);
                    s.cache_error = cache_error;
                    s.refresh_error = None;
                });
                Some(v)
            }
            Err(e) => {
                self.update(|s| {
                    s.refreshing = false;
                    if have_index {
                        // The previous index stays searchable, marked as out of date.
                        s.refresh_error = Some(e.to_string());
                    } else {
                        s.phase = Phase::Failed(e.to_string());
                    }
                });
                None
            }
        }
    }
}

// ─── Live updates (Windows) ─────────────────────────────────────────────────

/// How a scan that ran while changes were followed went.
#[cfg(windows)]
struct Scanned {
    took: Duration,
    /// Changes were lost while it ran, possibly in folders it had already read.
    lost: bool,
}

/// How [`Job::retry_scan`] ended.
#[cfg(windows)]
enum Retried {
    Indexed(Arc<VolumeIndex>, Scanned),
    /// Another volume has the letter now.
    Replaced(Drive),
}

#[cfg(windows)]
impl Job {
    /// Scans the drive again after a scan that `took` this long failed, as often as after lost
    /// changes (see [`Recovery`]), until a scan succeeds. While the volume cannot even be read
    /// (locked, unplugged), it is looked for as often as a failed watcher is started again.
    /// `None` once the job is cancelled. `have_index`: see [`Job::scan`].
    fn retry_scan(&self, have_index: bool, watcher: &mut Option<Watcher>, pending: &mut Pending, took: Duration) -> Option<Retried> {
        let mut recovery = Recovery::new(Instant::now(), took);
        recovery.lost();
        let mut probe_wait = MIN_WATCH_RETRY;
        let mut next_probe = (self.drive.volume_id == 0).then(|| Instant::now() + probe_wait);
        while !self.cancel.load(Ordering::Relaxed) {
            // The next scan finds what changes until then, so it is not kept.
            match watcher.as_ref().filter(|w| w.failure().is_none()) {
                Some(w) => drop(w.recv(FOLLOW_TICK)),
                None => {
                    *watcher = None;
                    std::thread::sleep(FOLLOW_TICK);
                }
            }
            let now = Instant::now();
            if !next_probe.map_or_else(|| recovery.due(now), |at| now >= at) {
                continue;
            }
            match resume(self.drive.volume_id, drive_info(self.drive.letter)) {
                Resume::Replaced(drive) => return Some(Retried::Replaced(drive)),
                Resume::Wait => {
                    next_probe = Some(now + probe_wait);
                    probe_wait = (probe_wait * 2).min(MAX_WATCH_RETRY);
                    continue;
                }
                Resume::Same => (next_probe, probe_wait) = (None, MIN_WATCH_RETRY),
            }
            if watcher.is_none() {
                *watcher = self.start_watcher();
            }
            pending.clear();
            let (v, s) = self.scan_following(have_index, watcher.as_ref(), pending);
            if let Some(v) = v {
                return Some(Retried::Indexed(v, s));
            }
            recovery.scanned(false, s.lost, s.took, Instant::now());
        }
        None
    }

    /// Starts following the drive's changes, noting why in the status when it cannot.
    fn start_watcher(&self) -> Option<Watcher> {
        match Watcher::start(&self.root()) {
            Ok(w) => Some(w),
            Err(e) => {
                self.update(|s| s.watch_error = Some(e.to_string()));
                None
            }
        }
    }

    /// [`Job::scan`], with the changes the watcher reports meanwhile added to `pending`, so they
    /// do not pile up (and overflow) while the drive is read.
    fn scan_following(&self, have_index: bool, watcher: Option<&Watcher>, pending: &mut Pending) -> (Option<Arc<VolumeIndex>>, Scanned) {
        let started = Instant::now();
        let Some(w) = watcher else {
            let v = self.scan(have_index);
            return (v, Scanned { took: started.elapsed(), lost: false });
        };
        // Changes lost before the scan started are in what it reads.
        w.take_overflow();
        let done = AtomicBool::new(false);
        let queue = &mut *pending;
        let (v, mut lost) = std::thread::scope(|s| {
            let done = &done;
            let drain = std::thread::Builder::new().spawn_scoped(s, move || drain(w, done, queue));
            let v = self.scan(have_index);
            done.store(true, Ordering::Relaxed);
            // Without the thread the changes wait in the watcher, which notes when they are too many.
            (v, drain.is_ok_and(|drain| drain.join().expect("draining changes does not panic")))
        });
        // The folder scan reads folders by path: one renamed before its turn came was not found
        // any more and is empty in the index. The NTFS reader knows them by number.
        if v.as_ref().is_some_and(|v| matches!(v.source, Source::Walk)) {
            while let Some(batch) = w.recv(Duration::ZERO) {
                lost |= !pending.add(batch);
            }
            lost |= !pending.reread_renamed();
        }
        (v, Scanned { took: started.elapsed(), lost: lost || w.take_overflow() })
    }

    /// Applies the changes the watcher reports to `index` until the job is cancelled: scans the
    /// drive again when changes were lost, and starts the watcher again when it failed. Returns
    /// the drive found when the watcher is started again on another volume with the same letter.
    fn follow(&self, index: Arc<VolumeIndex>, mut watcher: Option<Watcher>, mut pending: Pending, scanned: Scanned) -> Option<Drive> {
        self.update(|s| {
            s.watching = watcher.is_some();
            if watcher.is_some() {
                s.watch_error = None;
            }
        });
        let disk = LiveDisk::new(self.root());
        let mut copies = Copies::new(index);
        let mut recovery = Recovery::new(Instant::now(), scanned.took);
        if scanned.lost {
            recovery.lost();
        }
        let mut watch_retry = MIN_WATCH_RETRY;
        let mut next_watch = Instant::now() + watch_retry;
        let mut wait = MIN_APPLY_INTERVAL;
        let mut unsaved: Option<Instant> = None;
        let caches = cache_folder(self.drive.letter);

        while !self.cancel.load(Ordering::Relaxed) {
            match &watcher {
                Some(w) => {
                    if let Some(batch) = w.recv(FOLLOW_TICK)
                        && !pending.add(batch)
                    {
                        recovery.lost();
                    }
                    if w.take_overflow() {
                        recovery.lost();
                    }
                    if let Some(e) = w.failure() {
                        watcher = None;
                        next_watch = Instant::now() + watch_retry;
                        self.update(|s| {
                            s.watching = false;
                            s.watch_error = Some(e);
                        });
                    }
                }
                None => {
                    std::thread::sleep(FOLLOW_TICK);
                    if Instant::now() >= next_watch {
                        // The drive may have been replaced while it was gone: nothing is read
                        // from it until its volume is known to be the indexed one.
                        watcher = match resume(self.drive.volume_id, drive_info(self.drive.letter)) {
                            Resume::Replaced(drive) => return Some(drive),
                            Resume::Wait => None,
                            Resume::Same => self.start_watcher(),
                        };
                        if watcher.is_some() {
                            // What changed while nothing watched is only found by a scan.
                            recovery.lost();
                            watch_retry = MIN_WATCH_RETRY;
                            self.update(|s| {
                                s.watching = true;
                                s.watch_error = None;
                            });
                        } else {
                            watch_retry = (watch_retry * 2).min(MAX_WATCH_RETRY);
                            next_watch = Instant::now() + watch_retry;
                        }
                    }
                }
            }

            if watcher.is_some() && recovery.due(Instant::now()) {
                // What was pending is in the new scan, if it succeeds; if not, the index stays
                // marked as behind and the scan is tried again later.
                pending.clear();
                let (v, s) = self.scan_following(true, watcher.as_ref(), &mut pending);
                recovery.scanned(v.is_some(), s.lost, s.took, Instant::now());
                if let Some(v) = v {
                    copies = Copies::new(v);
                    unsaved = None;
                }
                continue;
            }

            if pending.due(wait, watcher.is_some())
                && let Some(i) = copies.writable()
            {
                let batch = pending.take();
                // Saving the cache changes the drive too: that alone is no reason to save again.
                let own = !batch.is_empty() && caches.as_ref().is_some_and(|dir| batch.iter().all(|c| is_within(c, dir)));
                let started = Instant::now();
                let patched = match copies.apply(i, batch, &disk) {
                    Ok(patched) => patched,
                    Err(batch) => {
                        if copies.is_empty() {
                            // Nothing is left to apply changes to: only a scan makes a new index.
                            self.update(|s| s.refresh_error = Some("not enough memory to apply the drive's changes".into()));
                            return match self.retry_scan(true, &mut watcher, &mut pending, recovery.scan_took)? {
                                Retried::Indexed(v, s) => self.follow(v, watcher, pending, s),
                                Retried::Replaced(drive) => Some(drive),
                            };
                        }
                        // They wait with what comes in meanwhile, for memory to be free again.
                        if !pending.add(batch) {
                            recovery.lost();
                        }
                        wait = (wait * 2).clamp(MAX_APPLY_INTERVAL, MAX_MEMORY_RETRY);
                        continue;
                    }
                };
                if patched.rescan {
                    recovery.lost();
                }
                if patched.publish {
                    self.publish_update(copies.latest());
                    if !own {
                        unsaved.get_or_insert_with(Instant::now);
                    }
                }
                if copies.waiting() {
                    // Changes that wait for their folder's rename are checked again later, even
                    // when nothing else changes.
                    pending.touch();
                }
                wait = (started.elapsed() * 20).clamp(MIN_APPLY_INTERVAL, MAX_APPLY_INTERVAL);
            }

            if unsaved.is_some_and(|t| t.elapsed() >= save_interval(copies.latest().len())) {
                unsaved = None;
                let superseded = || self.cancel.load(Ordering::Relaxed);
                let cache_error = copies.latest().save_unless(&cache_path(self.drive.letter), &superseded).err().map(|e| e.to_string());
                self.update(|s| s.cache_error = cache_error);
            }
        }
        None
    }
}

/// What a job whose watcher failed does when it tries to start it again.
#[cfg(windows)]
#[derive(Debug, PartialEq)]
enum Resume {
    /// The volume could not be read: try again later.
    Wait,
    /// It is the indexed volume: watch it again.
    Same,
    /// Another volume has the letter now: it is indexed as a new drive.
    Replaced(Drive),
}

/// What to do with the drive found under the letter of a volume with id `indexed`.
#[cfg(windows)]
fn resume(indexed: u64, found: Option<Drive>) -> Resume {
    match found {
        None => Resume::Wait,
        Some(d) if d.volume_id == indexed => Resume::Same,
        Some(d) => Resume::Replaced(d),
    }
}

/// Adds the changes `w` reports to `pending` until `done` is set or watching ends (the job then
/// starts the watcher again). Returns whether changes were lost.
#[cfg(windows)]
fn drain(w: &Watcher, done: &AtomicBool, pending: &mut Pending) -> bool {
    let mut lost = false;
    while !done.load(Ordering::Relaxed) && w.failure().is_none() {
        if let Some(batch) = w.recv(FOLLOW_TICK) {
            lost |= !pending.add(batch);
        }
    }
    lost
}

/// The folder of the index caches as a lowercase path on drive `letter`, if it is on that drive.
#[cfg(windows)]
fn cache_folder(letter: char) -> Option<String> {
    let file = cache_path(letter);
    let dir = file.parent()?.to_str()?;
    let (drive, path) = dir.strip_prefix(r"\\?\").unwrap_or(dir).split_once(":\\")?;
    drive.eq_ignore_ascii_case(letter.encode_utf8(&mut [0; 4])).then(|| path.to_lowercase())
}

/// Whether `change` is about the folder `dir` (a lowercase path) or something in it only.
#[cfg(windows)]
fn is_within(change: &Change, dir: &str) -> bool {
    let within = |path: &str| path.to_lowercase().strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'));
    match change {
        Change::Path(p) | Change::Added(p) => within(p),
        Change::Renamed { from, to } => within(from) && within(to),
    }
}

/// Bytes a change takes while it waits or is kept for replaying.
#[cfg(windows)]
fn change_bytes(change: &Change) -> usize {
    std::mem::size_of::<Change>()
        + match change {
            Change::Path(p) | Change::Added(p) => p.len(),
            Change::Renamed { from, to } => from.len() + to.len(),
        }
}

/// How long a patched index of `entries` entries waits before it is written to the cache.
#[cfg(windows)]
fn save_interval(entries: usize) -> Duration {
    SAVE_INTERVAL_PER_MILLION.mul_f64(entries as f64 / 1e6).clamp(MIN_SAVE_INTERVAL, MAX_SAVE_INTERVAL)
}

/// Changes waiting to be applied. A path already waiting is not queued again (each is checked
/// against the disk as it is when applied), unless a rename came in between.
#[cfg(windows)]
#[derive(Default)]
struct Pending {
    changes: Vec<Change>,
    /// Paths queued since the last rename, and whether as [`Change::Added`], which covers a plain
    /// change of the same path but not the other way round.
    queued: HashMap<String, bool>,
    /// Bytes `changes` and `queued` take.
    bytes: usize,
    /// When the oldest waiting change came in.
    since: Option<Instant>,
}

#[cfg(windows)]
impl Pending {
    /// Adds `batch`. Returns false, dropping everything, when it would take more than
    /// [`MAX_PENDING_BYTES`] or the memory is not available: the changes are lost.
    fn add(&mut self, batch: Vec<Change>) -> bool {
        self.since.get_or_insert_with(Instant::now);
        for change in batch {
            if self.changes.try_reserve(1).is_err() || self.queued.try_reserve(1).is_err() {
                self.clear();
                return false;
            }
            match &change {
                Change::Path(p) | Change::Added(p) => {
                    let added = matches!(change, Change::Added(_));
                    match self.queued.get_mut(p) {
                        Some(queued_added) if *queued_added || !added => continue,
                        Some(queued_added) => *queued_added = true,
                        None => {
                            self.bytes += p.len() + std::mem::size_of::<(String, bool)>();
                            self.queued.insert(p.clone(), added);
                        }
                    }
                }
                Change::Renamed { .. } => self.queued.clear(),
            }
            self.bytes += change_bytes(&change);
            self.changes.push(change);
            if self.bytes > MAX_PENDING_BYTES {
                self.clear();
                return false;
            }
        }
        true
    }

    /// Has every renamed item read from the disk, with everything in it, instead of trusting what
    /// the index has below its old path. Returns false, dropping everything, without the memory.
    fn reread_renamed(&mut self) -> bool {
        let renames = self.changes.iter().filter(|c| matches!(c, Change::Renamed { .. })).count();
        let mut changes = Vec::new();
        if changes.try_reserve_exact(self.changes.len() + renames).is_err() {
            self.clear();
            return false;
        }
        for change in self.changes.drain(..) {
            let added = match &change {
                Change::Renamed { to, .. } => Some(Change::Added(to.clone())),
                _ => None,
            };
            changes.push(change);
            if let Some(added) = added {
                self.bytes += change_bytes(&added);
                changes.push(added);
            }
        }
        self.changes = changes;
        true
    }

    /// Whether the oldest waiting change has waited `wait` and may be applied: only while the
    /// drive is `watched`, as without a watcher it may be gone, or be another volume by now,
    /// until the job has checked it is still the indexed one.
    fn due(&self, wait: Duration, watched: bool) -> bool {
        watched && self.since.is_some_and(|t| t.elapsed() >= wait)
    }

    /// Makes a batch due after the usual wait, even an empty one.
    fn touch(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }

    fn take(&mut self) -> Vec<Change> {
        let changes = std::mem::take(&mut self.changes);
        self.clear();
        changes
    }

    fn clear(&mut self) {
        *self = Pending::default();
    }
}

/// When a drive whose changes were lost is scanned again. It stays marked as behind until a
/// rescan succeeds; each failed one doubles the wait before the next.
#[cfg(windows)]
struct Recovery {
    behind: bool,
    last_scan: Instant,
    scan_took: Duration,
    failures: u32,
}

#[cfg(windows)]
impl Recovery {
    fn new(last_scan: Instant, scan_took: Duration) -> Self {
        Recovery { behind: false, last_scan, scan_took, failures: 0 }
    }

    /// Changes were lost: the index is behind the drive.
    fn lost(&mut self) {
        self.behind = true;
    }

    fn next_scan(&self) -> Instant {
        let wait = MIN_RESCAN_INTERVAL.max(self.scan_took * 3);
        self.last_scan + wait.saturating_mul(2u32.saturating_pow(self.failures)).min(MAX_RESCAN_INTERVAL.max(wait))
    }

    fn due(&self, now: Instant) -> bool {
        self.behind && now >= self.next_scan()
    }

    /// A rescan ended at `now` after `took`; `lost_meanwhile`: changes were lost while it ran.
    fn scanned(&mut self, ok: bool, lost_meanwhile: bool, took: Duration, now: Instant) {
        self.last_scan = now;
        self.scan_took = took;
        if ok {
            self.failures = 0;
            self.behind = lost_meanwhile;
        } else {
            self.failures += 1;
        }
    }
}

/// The copies of a drive's index that followed changes are applied to. The window holds the
/// copy published last (and may hold older ones while their results show), so a batch goes to a
/// copy nothing else holds any more, which first catches up on the batches it missed. Only when
/// there is none is the index copied, so a busy drive is not copied for every batch.
///
/// Every copy that has all batches applied holds what the published one holds: it is either
/// the published copy, a copy of a copy that held that, or one a batch did not change.
#[cfg(windows)]
struct Copies {
    copies: Vec<Copy>,
    /// The batches applied since the copy furthest behind, with the bytes each takes: `log[0]` is
    /// batch number `first`.
    log: VecDeque<(Vec<Change>, usize)>,
    log_bytes: usize,
    first: u64,
    next_id: u64,
    /// The copy the window got last.
    published: u64,
}

#[cfg(windows)]
struct Copy {
    id: u64,
    index: Arc<VolumeIndex>,
    /// Number of batches applied to it.
    applied: u64,
    /// Changes waiting there for their folder's rename.
    deferred: Deferred,
}

/// What [`Copies::apply`] did.
#[cfg(windows)]
struct Patched {
    /// The copy the batch went to may hold something the window does not: publish it.
    publish: bool,
    /// Only a rescan brings the index up to date (see [`Applied::rescan`]).
    rescan: bool,
}

#[cfg(windows)]
impl Copies {
    fn new(index: Arc<VolumeIndex>) -> Self {
        Copies {
            copies: vec![Copy { id: 0, index, applied: 0, deferred: Deferred::default() }],
            log: VecDeque::new(),
            log_bytes: 0,
            first: 0,
            next_id: 1,
            published: 0,
        }
    }

    /// No copy is left: the last one was dropped because the memory ran out while it was patched.
    fn is_empty(&self) -> bool {
        self.copies.is_empty()
    }

    fn head(&self) -> u64 {
        self.first + self.log.len() as u64
    }

    fn latest_copy(&self) -> &Copy {
        self.copies.iter().max_by_key(|c| c.applied).expect("a job without copies ends")
    }

    /// The copy with the most batches applied: every one, unless the memory ran out for the last.
    fn latest(&self) -> &Arc<VolumeIndex> {
        &self.latest_copy().index
    }

    /// Changes wait in the latest copy for their folder's rename.
    fn waiting(&self) -> bool {
        !self.latest_copy().deferred.is_empty()
    }

    /// A copy that nothing else holds, the one with the most batches applied; a new copy of the
    /// latest one when there is none and fewer than [`MAX_COPIES`] exist. `None` while the window
    /// holds them all, or the memory for a new one is not available: the changes then wait.
    fn writable(&mut self) -> Option<usize> {
        let free = (0..self.copies.len()).filter(|&i| Arc::strong_count(&self.copies[i].index) == 1).max_by_key(|&i| self.copies[i].applied);
        if free.is_some() || self.copies.len() >= MAX_COPIES {
            return free;
        }
        let latest = self.latest_copy();
        let copy = Copy {
            id: self.next_id,
            index: Arc::new(latest.index.try_clone().ok()?),
            applied: latest.applied,
            deferred: latest.deferred.clone(),
        };
        self.next_id += 1;
        self.copies.push(copy);
        Some(self.copies.len() - 1)
    }

    /// Applies the batches copy `i` missed, then `batch`, and lets go of copies far behind. When
    /// the memory runs out, the copy is dropped, as it is half-changed, and `batch` returned.
    fn apply(&mut self, i: usize, batch: Vec<Change>, disk: &dyn Disk) -> Result<Patched, Vec<Change>> {
        let head = self.head();
        let c = &mut self.copies[i];
        let missed = (c.applied - self.first) as usize;
        // Nothing else holds it, so this moves it away from any weak references, not copies it.
        let v = Arc::make_mut(&mut c.index);
        let applied = self.log.iter().skip(missed).map(|(b, _)| b).chain(std::iter::once(&batch)).try_fold(
            Applied::default(),
            |all, b| {
                let a = v.apply(b, &mut c.deferred, disk)?;
                Ok::<_, OutOfMemory>(Applied { changed: all.changed | a.changed, rescan: all.rescan | a.rescan })
            },
        );
        let Ok(applied) = applied else {
            self.copies.swap_remove(i);
            return Err(batch);
        };
        c.applied = head + 1;
        // A copy that caught up may differ from the published one even when reconciling changed
        // nothing in it: a file changed and then changed back reads the same to both.
        let publish = applied.changed || (c.id != self.published && missed < self.log.len());
        if publish {
            self.published = c.id;
        }
        let bytes = batch.iter().map(change_bytes).sum();
        self.log.push_back((batch, bytes));
        self.log_bytes += bytes;
        self.trim();
        Ok(Patched { publish, rescan: applied.rescan })
    }

    /// Drops the batches every copy has, letting go of the copies furthest behind (the window
    /// frees them) while the rest would keep more than [`MAX_MISSED_BATCHES`] batches or
    /// [`MAX_LOG_BYTES`] bytes.
    fn trim(&mut self) {
        let head = self.head();
        loop {
            let first = self.copies.iter().map(|c| c.applied).min().unwrap_or(head);
            while self.first < first {
                let (_, bytes) = self.log.pop_front().expect("the log holds every batch from `first` on");
                self.log_bytes -= bytes;
                self.first += 1;
            }
            if head - self.first <= MAX_MISSED_BATCHES && self.log_bytes <= MAX_LOG_BYTES {
                return;
            }
            // Never the latest copy: it is not behind, and the log is not empty here.
            self.copies.retain(|c| c.applied != first);
        }
    }
}

// ─── Windows queries ────────────────────────────────────────────────────────

#[cfg(windows)]
pub fn is_elevated() -> bool {
    // SAFETY: no arguments; returns a BOOL.
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

#[cfg(windows)]
pub fn fixed_drives() -> Vec<Drive> {
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    // This runs before the window exists: a drive with an I/O fault must not raise a system
    // error dialog ("drive not ready") while it is probed, it just shows no file system.
    without_error_dialogs(|| {
        // SAFETY: no arguments.
        let mask = unsafe { GetLogicalDrives() };
        (0..26u32).filter(|i| mask & (1 << i) != 0).filter_map(|i| probe((b'A' + i as u8) as char)).map(|(d, _)| d).collect()
    })
}

/// The fixed drive with `letter` now, if its volume could be read: a watcher that failed checks
/// it before it starts again, as another disk may have taken the letter meanwhile.
#[cfg(windows)]
fn drive_info(letter: char) -> Option<Drive> {
    without_error_dialogs(|| probe(letter)).filter(|&(_, read)| read).map(|(d, _)| d)
}

/// Runs `f` with this thread's system error dialogs ("drive not ready") off.
#[cfg(windows)]
fn without_error_dialogs<T>(f: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetThreadErrorMode};
    let mut old_mode = 0;
    // SAFETY: valid mode flags and a writable u32 for the previous mode; affects this thread only.
    let restore = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX, &mut old_mode) } != 0;
    let result = f();
    if restore {
        // SAFETY: restores the mode read above; the previous mode is not needed.
        unsafe { SetThreadErrorMode(old_mode, std::ptr::null_mut()) };
    }
    result
}

/// The drive with `letter` if it is a fixed one, and whether its volume information was read.
#[cfg(windows)]
fn probe(letter: char) -> Option<(Drive, bool)> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    const DRIVE_FIXED: u32 = 3;
    let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
    // SAFETY: `root` is a NUL-terminated UTF-16 string.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return None;
    }
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let mut serial = 0u32;
    // SAFETY: buffers are valid for the lengths passed; `serial` is a writable u32.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } != 0;
    let text = |buf: &[u16]| {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    };
    let drive = Drive {
        letter,
        filesystem: if ok { text(&fs) } else { String::new() },
        label: if ok { text(&label) } else { String::new() },
        volume_id: if ok { u64::from(serial) } else { 0 },
    };
    Some((drive, ok))
}

/// Outside Windows there are no drive letters: the one volume is the file system root, with the
/// id `/`, and its folder scan also covers the file systems mounted below it.
#[cfg(not(windows))]
pub fn fixed_drives() -> Vec<Drive> {
    // The last `/` line of the mount table is the one in effect, e.g. `/dev/sda2 / ext4 rw 0 0`.
    // Only Linux has it; elsewhere (macOS) the file system is left unnamed.
    let filesystem = std::fs::read_to_string("/proc/self/mounts")
        .unwrap_or_default()
        .lines()
        .rev()
        .find_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            (fields.next() == Some("/")).then(|| fields.next().unwrap_or_default().to_string())
        })
        .unwrap_or_default();
    use std::os::unix::fs::MetadataExt;
    let volume_id = std::fs::metadata("/").map_or(0, |m| m.dev());
    vec![Drive { letter: '/', filesystem, label: String::new(), volume_id }]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panic in an indexing job while it updates the status poisons the status map. The UI
    /// thread reads it every frame and used to panic too.
    #[test]
    fn a_poisoned_status_map_is_still_readable() {
        let mut indexer = Indexer::new(|| {});
        let status = Arc::clone(&indexer.status);
        let _ = std::thread::spawn(move || {
            let _guard = status.lock().unwrap();
            panic!("an indexing job panicked");
        })
        .join();
        assert!(indexer.status.is_poisoned());
        assert!(!indexer.is_busy());
        indexer.remove('C');
    }

    fn test_drive(volume_id: u64) -> Drive {
        Drive { letter: 'C', filesystem: "NTFS".into(), label: String::new(), volume_id }
    }

    fn test_job(indexer: &Indexer, drive: &Drive, generation: u64) -> Job {
        Job {
            drive: drive.clone(),
            status: Arc::clone(&indexer.status),
            tx: indexer.tx.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            generation,
            generations: Arc::clone(&indexer.next_generation),
            elevated: false,
            helper: None,
            notify: Arc::new(|| {}),
            progress: Arc::default(),
            total: Arc::default(),
            max_age: Duration::ZERO,
            force: false,
            has_index: false,
        }
    }

    /// Makes `generation` the drive's current job, as `Indexer::start` does.
    fn make_current(indexer: &Indexer, drive: &Drive, generation: u64) {
        indexer.next_generation.store(generation, Ordering::Relaxed);
        let status = VolumeStatus {
            drive: drive.clone(),
            phase: Phase::Waiting,
            progress: Arc::default(),
            total: Arc::default(),
            entries: 0,
            source: None,
            built_at: None,
            build_time: None,
            refreshing: false,
            skipped: 0,
            not_followed: 0,
            cache_error: None,
            refresh_error: None,
            watching: false,
            watch_error: None,
            updated_at: None,
            generation,
        };
        indexer.status.lock().unwrap().insert(drive.letter, status);
    }

    /// A superseded job whose index arrived after its successor's replaced the newer index.
    #[test]
    fn only_the_current_job_publishes() {
        let mut indexer = Indexer::new(|| {});
        let drive = test_drive(0);
        let job = |generation| test_job(&indexer, &drive, generation);
        let sample = crate::index::tests::sample;
        // Job 2 is C's current job; job 1 is the one it superseded.
        make_current(&indexer, &drive, 2);

        job(1).publish(&Arc::new(sample()));
        assert!(indexer.events.try_recv().is_err(), "the superseded job published");
        assert!(matches!(indexer.status.lock().unwrap()[&'C'].phase, Phase::Waiting));
        #[cfg(windows)]
        {
            job(1).publish_update(&Arc::new(sample()));
            assert!(indexer.events.try_recv().is_err(), "the superseded job published live changes");
            assert!(indexer.status.lock().unwrap()[&'C'].updated_at.is_none());
        }

        job(2).publish(&Arc::new(sample()));
        assert!(matches!(indexer.events.try_recv(), Ok(IndexEvent::Ready(_, 2))));
        assert!(matches!(indexer.status.lock().unwrap()[&'C'].phase, Phase::Ready));
        #[cfg(windows)]
        {
            job(2).publish_update(&Arc::new(sample()));
            assert!(matches!(indexer.events.try_recv(), Ok(IndexEvent::Ready(_, 2))));
            assert!(indexer.status.lock().unwrap()[&'C'].updated_at.is_some());
        }

        // A removed drive's job publishes nothing either.
        indexer.remove('C');
        test_job(&indexer, &drive, 2).publish(&Arc::new(sample()));
        assert!(indexer.events.try_recv().is_err());
    }

    /// An index a job queued just before its drive was removed (or before a newer job took the
    /// drive) is still queued then: taking it brought the removed drive back.
    #[test]
    fn queued_indexes_of_removed_drives_and_old_jobs_are_dropped() {
        let mut indexer = Indexer::new(|| {});
        let drive = test_drive(0);
        let sample = || Arc::new(crate::index::tests::sample());
        make_current(&indexer, &drive, 2);
        test_job(&indexer, &drive, 2).publish(&sample());
        indexer.remove('C');
        assert!(indexer.next_update().is_none(), "a removed drive came back");

        make_current(&indexer, &drive, 2);
        test_job(&indexer, &drive, 2).publish(&sample());
        make_current(&indexer, &drive, 3);
        assert!(indexer.next_update().is_none(), "a superseded job's index was taken");
        test_job(&indexer, &drive, 3).publish(&sample());
        assert!(indexer.next_update().is_some());
    }

    /// Another disk with the drive's letter (found when the watcher starts again) gets a job of
    /// its own: the old one's indexes are no longer taken.
    #[cfg(windows)]
    #[test]
    fn a_replaced_volume_is_indexed_by_a_new_job() {
        let indexer = Indexer::new(|| {});
        let (old, new) = (test_drive(1), test_drive(2));
        let sample = || Arc::new(crate::index::tests::sample());
        make_current(&indexer, &old, 2);
        assert!(test_job(&indexer, &old, 1).hand_over(new.clone()).is_none(), "a superseded job handed over");

        let job = test_job(&indexer, &old, 2);
        job.publish(&sample());
        job.update(|s| (s.refresh_error, s.skipped) = (Some("unreadable".into()), 7));
        job.progress.store(100, Ordering::Relaxed);
        let next = job.hand_over(new.clone()).unwrap();
        {
            // The old disk's warnings and progress were shown for the new one.
            let status = indexer.status.lock().unwrap();
            let s = &status[&'C'];
            assert!(s.refresh_error.is_none() && s.source.is_none());
            assert_eq!((s.skipped, s.entries, s.progress.load(Ordering::Relaxed)), (0, 0, 0));
            assert!(Arc::ptr_eq(&s.progress, &next.progress));
        }
        assert_eq!(next.generation, 3);
        assert!(!next.has_index);
        assert_eq!(indexer.status.lock().unwrap()[&'C'].drive.volume_id, 2);
        assert!(matches!(indexer.status.lock().unwrap()[&'C'].phase, Phase::Waiting));
        job.publish(&sample());
        // The window hears of the new volume (and drops the old one's index), and takes no
        // index of the old volume, queued before or after.
        assert!(matches!(indexer.next_update(), Some(Update::Replaced(d)) if d == new));
        assert!(indexer.next_update().is_none(), "the old volume's index was taken");
        next.publish(&sample());
        assert!(matches!(indexer.next_update(), Some(Update::Ready(_))));
    }

    /// Every save of the cache was followed as a change to the drive, which made for another save
    /// although nothing else had changed.
    #[cfg(windows)]
    #[test]
    fn saving_the_cache_is_no_change_to_save() {
        let path = |p: &str| Change::Path(p.into());
        let dir = r"users\me\appdata\local\anything\index";
        assert!(is_within(&path(r"Users\me\AppData\Local\Anything\index\C.idx"), dir));
        assert!(is_within(&path(r"Users\me\AppData\Local\Anything\index"), dir));
        assert!(!is_within(&path(r"Users\me\AppData\Local\Anything\index2"), dir));
        assert!(!is_within(&path(r"Users\me\AppData\Local\Anything"), dir));
        let renamed = |from: &str| Change::Renamed { from: from.into(), to: format!(r"{dir}\C.idx") };
        assert!(is_within(&renamed(&format!(r"{dir}\C.1-0.tmp")), dir));
        assert!(!is_within(&renamed("C.idx"), dir));
    }

    /// After lost changes the drive stays marked as behind until a rescan succeeds: a failed one
    /// used to forget the loss for good. Failed rescans are retried, each after a longer wait.
    #[cfg(windows)]
    #[test]
    fn lost_changes_stay_lost_until_a_rescan_succeeds() {
        let start = Instant::now();
        let took = Duration::from_secs(1);
        let mut r = Recovery::new(start, took);
        assert!(!r.due(start + MAX_RESCAN_INTERVAL));
        r.lost();
        assert!(!r.due(start), "a rescan right after the last scan");
        let first = start + MIN_RESCAN_INTERVAL;
        assert!(r.due(first));

        r.scanned(false, false, took, first);
        assert!(!r.due(first + MIN_RESCAN_INTERVAL), "a failed rescan is retried after a longer wait");
        assert!(r.due(first + 2 * MIN_RESCAN_INTERVAL), "a failed rescan forgot the lost changes");
        let second = first + 2 * MIN_RESCAN_INTERVAL;
        r.scanned(false, false, took, second);
        assert!(r.due(second + 4 * MIN_RESCAN_INTERVAL));
        for _ in 0..40 {
            r.scanned(false, false, took, second);
        }
        assert!(r.due(second + MAX_RESCAN_INTERVAL), "the wait grows without bound");

        // Changes lost while the successful rescan ran keep the drive behind.
        r.scanned(true, true, took, second);
        assert!(r.due(second + MIN_RESCAN_INTERVAL));
        r.scanned(true, false, took, second);
        assert!(!r.due(second + MAX_RESCAN_INTERVAL));
    }

    #[cfg(windows)]
    #[test]
    fn pending_changes_are_coalesced_and_bounded() {
        use crate::index::patch::Change::{Path, Renamed};
        let p = |s: &str| Path(s.to_owned());
        let mut pending = Pending::default();
        assert!(!pending.due(Duration::ZERO, true));
        assert!(pending.add(vec![p("a"), p("b"), p("a")]));
        assert!(pending.add(vec![p("b"), Renamed { from: "a".into(), to: "c".into() }, p("a")]));
        assert!(pending.due(Duration::ZERO, true));
        // `a` again after the rename: it may name another item by then.
        assert_eq!(pending.take(), [p("a"), p("b"), Renamed { from: "a".into(), to: "c".into() }, p("a")]);
        assert!(!pending.due(Duration::ZERO, true));

        let long = "x".repeat(1 << 16);
        let lost = (0..MAX_PENDING_BYTES >> 16).any(|i| !pending.add(vec![p(&format!("{long}{i}"))]));
        assert!(lost);
        assert!(pending.take().is_empty());
    }

    /// See `a_folder_renamed_before_it_was_scanned_is_read` in `index::patch`.
    #[cfg(windows)]
    #[test]
    fn items_renamed_during_a_folder_scan_are_read_again() {
        let renamed = |from: &str, to: &str| Change::Renamed { from: from.into(), to: to.into() };
        let mut pending = Pending::default();
        assert!(pending.add(vec![renamed("a", "b"), Change::Path("x".into()), renamed("b", "c")]));
        assert!(pending.reread_renamed());
        let added = |p: &str| Change::Added(p.into());
        assert_eq!(pending.take(), [renamed("a", "b"), added("b"), Change::Path("x".into()), renamed("b", "c"), added("c")]);
    }

    /// A drive whose index (the sample one) has `readme.md` at `size`.
    #[cfg(windows)]
    struct ReadmeDisk(u64);

    #[cfg(windows)]
    impl crate::index::patch::Disk for ReadmeDisk {
        fn stat(&self, path: &str) -> crate::index::patch::Stat {
            use crate::index::patch::{Meta, Stat};
            match path {
                r"docs\readme.md" => Stat::Found(Meta { attrs: 0, size: self.0, mtime: 10 }),
                r"src\main.rs" => Stat::Found(Meta { attrs: 0, size: 300, mtime: 50 }),
                _ => Stat::Unknown,
            }
        }

        fn list(&self, _path: &str) -> Result<Option<Vec<(String, crate::index::patch::Meta)>>, OutOfMemory> {
            Ok(None)
        }
    }

    /// Changes go to a copy the window no longer holds, caught up on the batches it missed; the
    /// whole index used to be copied for every batch.
    #[cfg(windows)]
    #[test]
    fn changes_are_applied_to_copies_the_window_let_go() {
        let readme = |v: &VolumeIndex| v.entry(v.by_name.iter().copied().find(|&i| v.name(i) == "readme.md").unwrap()).size;
        let batch = || vec![Change::Path(r"docs\readme.md".into())];
        let mut copies = Copies::new(Arc::new(crate::index::tests::sample()));
        let first = Arc::as_ptr(copies.latest());
        // The window holds the published index, so the first batch needs a copy of it.
        let shown = Arc::clone(copies.latest());
        let i = copies.writable().unwrap();
        assert!(copies.apply(i, batch(), &ReadmeDisk(200)).unwrap().publish);
        assert_ne!(Arc::as_ptr(copies.latest()), first);
        assert_eq!(readme(copies.latest()), 200);

        // The window takes the new one and lets the first go, which takes the next batch after
        // catching up on the one it missed.
        let window = Arc::clone(copies.latest());
        drop(shown);
        let i = copies.writable().unwrap();
        assert!(copies.apply(i, vec![Change::Path(r"src\main.rs".into())], &ReadmeDisk(200)).unwrap().publish);
        assert_eq!(Arc::as_ptr(copies.latest()), first);
        assert_eq!(readme(copies.latest()), 200);
        assert_eq!(copies.copies.len(), 2);
        assert!(copies.log.is_empty() || copies.first > 0);

        // While the window holds every copy, new ones are made up to the limit, then changes wait.
        let mut held = vec![window, Arc::clone(copies.latest())];
        while let Some(i) = copies.writable() {
            assert!(copies.apply(i, batch(), &ReadmeDisk(300 + held.len() as u64)).unwrap().publish);
            held.push(Arc::clone(copies.latest()));
        }
        assert_eq!(copies.copies.len(), MAX_COPIES);
        held.clear();
        let i = copies.writable().unwrap();
        assert!(copies.apply(i, batch(), &ReadmeDisk(999)).unwrap().publish);
        assert_eq!(readme(copies.latest()), 999);
    }

    /// 100 → 200 → 100: the copy the window let go still read 100 and so did not change, and
    /// the window kept showing 200 for good.
    #[cfg(windows)]
    #[test]
    fn a_change_undone_is_published_from_a_copy_that_caught_up() {
        let readme = |v: &VolumeIndex| v.entry(v.by_name.iter().copied().find(|&i| v.name(i) == "readme.md").unwrap()).size;
        let batch = || vec![Change::Path(r"docs\readme.md".into())];
        let mut copies = Copies::new(Arc::new(crate::index::tests::sample()));
        assert_eq!(readme(copies.latest()), 100);
        let shown = Arc::clone(copies.latest());
        let i = copies.writable().unwrap();
        assert!(copies.apply(i, batch(), &ReadmeDisk(200)).unwrap().publish);
        let window = Arc::clone(copies.latest());
        assert_eq!(readme(&window), 200);
        drop(shown);

        let i = copies.writable().unwrap();
        assert!(copies.apply(i, batch(), &ReadmeDisk(100)).unwrap().publish, "the window kept the undone change");
        assert_eq!(readme(copies.latest()), 100);
        drop(window);
        // The published copy, already caught up, takes the next batch: nothing to publish.
        let i = copies.writable().unwrap();
        assert!(!copies.apply(i, batch(), &ReadmeDisk(100)).unwrap().publish);
    }

    /// When the memory runs out, the changes wait and the published index stays as it is; a copy
    /// that was half-changed is dropped, and the changes are applied to another one later.
    #[cfg(windows)]
    #[test]
    fn changes_wait_while_the_memory_is_short() {
        use crate::index::tests::refusing;
        use crate::index::{ATTR_DIRECTORY, VolumeBuilder};
        let readme = |v: &VolumeIndex| v.entry(v.by_name.iter().copied().find(|&i| v.name(i) == "readme.md").unwrap()).size;
        let batch = || vec![Change::Path(r"docs\readme.md".into())];
        // Big enough that its tables count as large allocations.
        let mut b = VolumeBuilder::new('C');
        let docs = b.push("docs", 0, ATTR_DIRECTORY, 0, 30);
        b.push("readme.md", docs, 0, 100, 10);
        for i in 0..30_000 {
            b.push(&format!("{i}.txt"), 0, 0, 1, 1);
        }
        let mut copies = Copies::new(Arc::new(b.finish(Source::Walk, Duration::ZERO).unwrap()));
        let window = Arc::clone(copies.latest());

        // No memory for a copy.
        assert_eq!(refusing(1, || copies.writable()), (None, true));
        assert_eq!(copies.copies.len(), 1);
        // Enough for a copy, but not for patching it.
        let i = copies.writable().unwrap();
        let (result, refused) = refusing(1, || copies.apply(i, batch(), &ReadmeDisk(200)));
        assert!(refused);
        assert_eq!(result.err(), Some(batch()));
        assert_eq!((copies.copies.len(), readme(copies.latest())), (1, 100));
        assert!(Arc::ptr_eq(copies.latest(), &window));
        // Memory is free again.
        let i = copies.writable().unwrap();
        assert!(copies.apply(i, batch(), &ReadmeDisk(200)).unwrap().publish);
        assert_eq!((readme(copies.latest()), readme(&window)), (200, 100));

        // The window let the only copy go: once that is lost, the job has to scan again.
        drop(copies);
        let mut copies = Copies::new(window);
        let i = copies.writable().unwrap();
        let (result, refused) = refusing(1, || copies.apply(i, batch(), &ReadmeDisk(200)));
        assert!(refused && result.is_err() && copies.is_empty());
    }

    /// A copy the window holds for long pinned every batch since, without bound on their size.
    #[cfg(windows)]
    #[test]
    fn the_replay_log_is_bounded_in_bytes() {
        let mut copies = Copies::new(Arc::new(crate::index::tests::sample()));
        let held = Arc::clone(copies.latest());
        let long = |n: usize| vec![Change::Path(format!("{}{n}", "x".repeat(1000)))];
        for n in 0..20 {
            let i = copies.writable().unwrap();
            copies.apply(i, long(n), &ReadmeDisk(100)).unwrap();
            assert!(copies.log_bytes <= MAX_LOG_BYTES, "{} bytes kept", copies.log_bytes);
        }
        assert_eq!(copies.copies.len(), 1, "the copy far behind was kept");
        drop(held);
    }

    /// A watcher thread that ended (it panicked) made the draining during a scan spin until the
    /// scan ended, and the following job spin for good.
    #[cfg(windows)]
    #[test]
    fn draining_stops_when_the_watcher_ended() {
        let w = Watcher::ended();
        let started = Instant::now();
        assert!(!drain(&w, &AtomicBool::new(false), &mut Pending::default()));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(w.failure().is_some(), "the job would not start it again");
    }

    /// Changes that came before the watcher failed used to be applied while nothing watched,
    /// reading whatever volume had the letter by then.
    #[cfg(windows)]
    #[test]
    fn changes_wait_while_nothing_watches() {
        let mut pending = Pending::default();
        assert!(pending.add(vec![Change::Path("a".into())]));
        assert!(!pending.due(Duration::ZERO, false));
        assert!(pending.due(Duration::ZERO, true));
    }

    /// A volume that cannot be read is not watched again (it may be another one); one with
    /// another serial is indexed as a new drive.
    #[cfg(windows)]
    #[test]
    fn the_volume_is_checked_before_it_is_watched_again() {
        assert_eq!(resume(1, None), Resume::Wait);
        assert_eq!(resume(1, Some(test_drive(1))), Resume::Same);
        assert_eq!(resume(1, Some(test_drive(2))), Resume::Replaced(test_drive(2)));
    }

    #[cfg(windows)]
    #[test]
    fn bigger_indexes_are_saved_less_often() {
        assert_eq!(save_interval(1000), MIN_SAVE_INTERVAL);
        assert_eq!(save_interval(2_000_000), 2 * SAVE_INTERVAL_PER_MILLION);
        assert_eq!(save_interval(1_000_000_000), MAX_SAVE_INTERVAL);
    }

    /// Outside Windows no drive was found, so nothing was indexed and every search came back
    /// empty. The file system root is now the one volume.
    #[cfg(not(windows))]
    #[test]
    fn the_file_system_root_is_the_volume_outside_windows() {
        let drives = fixed_drives();
        assert_eq!(drives.len(), 1);
        assert_eq!(drives[0].letter, '/');
        assert!(!drives[0].is_ntfs());
    }
}
