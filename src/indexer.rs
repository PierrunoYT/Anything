//! Discovers drives and keeps one [`VolumeIndex`] per drive up to date in the background:
//! load the on-disk cache first (instant), then rebuild via the MFT (admin) or a folder walk.

use crate::index::{Source, VolumeIndex, cache_path};
use crate::mft_helper::MftHelper;
use crate::{mft, walk};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug)]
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
    /// The job this status belongs to. Only that job may update it or publish an index.
    generation: u64,
}

pub enum IndexEvent {
    Ready(Arc<VolumeIndex>),
}

pub struct Indexer {
    pub status: Arc<Mutex<BTreeMap<char, VolumeStatus>>>,
    pub events: Receiver<IndexEvent>,
    tx: Sender<IndexEvent>,
    /// Cancel flag of the running job for each drive.
    cancels: BTreeMap<char, Arc<AtomicBool>>,
    /// Numbers the jobs, so a superseded one can tell it is no longer current.
    next_generation: u64,
    /// The window itself runs as administrator (started that way): the MFT is read in-process.
    pub elevated: bool,
    /// The elevated NTFS helper, when the user started it (FC-18).
    helper: Option<Arc<MftHelper>>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl Indexer {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        let (tx, rx) = unbounded();
        Indexer {
            status: Arc::new(Mutex::new(BTreeMap::new())),
            events: rx,
            tx,
            cancels: BTreeMap::new(),
            next_generation: 0,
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
            self.next_generation += 1;
            let generation = self.next_generation;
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
                generation,
            };
            status.insert(drive.letter, st.clone());

            let job = Job {
                drive,
                status: Arc::clone(&self.status),
                tx: self.tx.clone(),
                cancel,
                generation,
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
}

struct Job {
    drive: Drive,
    status: Arc<Mutex<BTreeMap<char, VolumeStatus>>>,
    tx: Sender<IndexEvent>,
    cancel: Arc<AtomicBool>,
    /// Matches the drive's status while this is the drive's current job.
    generation: u64,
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
    fn publish(&self, v: VolumeIndex) {
        let (entries, source, built_at, build_time) = (v.len(), v.source, v.built_at, v.build_time);
        let v = Arc::new(v);
        self.update(|s| {
            let _ = self.tx.send(IndexEvent::Ready(v));
            s.phase = Phase::Ready;
            s.entries = entries;
            s.source = Some(source);
            s.built_at = Some(built_at);
            s.build_time = Some(build_time);
        });
    }

    fn run(self) {
        let letter = self.drive.letter;
        let mut have_index = self.has_index;
        let mut fresh = false;

        // A cache of another volume that had this letter (a replaced disk) is not this one's.
        if !self.has_index
            && let Ok(cached) = VolumeIndex::load(&cache_path(letter), letter)
            && cached.volume_id == self.drive.volume_id
        {
                let age = cached.built_at.elapsed().unwrap_or(Duration::MAX);
                fresh = age < self.max_age;
                self.publish(cached);
                have_index = true;
            }
        if fresh && !self.force {
            return;
        }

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
            // Verbatim, so folders named `x.` or `x ` are listed themselves rather than their
            // `x` twin (or nothing): Win32 strips trailing dots and spaces from plain paths (FC-15).
            let root = if cfg!(windows) { crate::util::fs_path(&format!("{letter}:\\")) } else { "/".into() };
            result = walk::walk_volume(letter, &root, &self.progress, &skipped, &not_followed, &self.cancel);
        }

        match result {
            Ok(mut v) => {
                v.volume_id = self.drive.volume_id;
                // A cancelled (superseded) job must not replace the newer job's cache.
                let superseded = || self.cancel.load(Ordering::Relaxed);
                let cache_error = v.save_unless(&cache_path(letter), &superseded).err().map(|e| e.to_string());
                self.publish(v);
                self.update(|s| {
                    s.refreshing = false;
                    s.skipped = skipped.load(Ordering::Relaxed);
                    s.not_followed = not_followed.load(Ordering::Relaxed);
                    s.cache_error = cache_error;
                    s.refresh_error = None;
                });
            }
            Err(e) => self.update(|s| {
                s.refreshing = false;
                if have_index {
                    // The previous index stays searchable, marked as out of date.
                    s.refresh_error = Some(e.to_string());
                } else {
                    s.phase = Phase::Failed(e.to_string());
                }
            }),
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
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
    use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetThreadErrorMode};
    const DRIVE_FIXED: u32 = 3;

    // This runs before the window exists: a drive with an I/O fault must not raise a system
    // error dialog ("drive not ready") while it is probed, it just shows no file system.
    let mut old_mode = 0;
    // SAFETY: valid mode flags and a writable u32 for the previous mode; affects this thread only.
    let restore = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX, &mut old_mode) } != 0;
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
        // SAFETY: `root` is a NUL-terminated UTF-16 string.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
            continue;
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
        };
        let text = |buf: &[u16]| {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        };
        drives.push(Drive {
            letter,
            filesystem: if ok != 0 { text(&fs) } else { String::new() },
            label: if ok != 0 { text(&label) } else { String::new() },
            volume_id: if ok != 0 { u64::from(serial) } else { 0 },
        });
    }
    if restore {
        // SAFETY: restores the mode read above; the previous mode is not needed.
        unsafe { SetThreadErrorMode(old_mode, std::ptr::null_mut()) };
    }
    drives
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

    /// A superseded job whose index arrived after its successor's replaced the newer index.
    #[test]
    fn only_the_current_job_publishes() {
        let mut indexer = Indexer::new(|| {});
        let drive = Drive { letter: 'C', filesystem: "NTFS".into(), label: String::new(), volume_id: 0 };
        let (status, tx) = (Arc::clone(&indexer.status), indexer.tx.clone());
        let job = |generation| Job {
            drive: drive.clone(),
            status: Arc::clone(&status),
            tx: tx.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            generation,
            elevated: false,
            helper: None,
            notify: Arc::new(|| {}),
            progress: Arc::default(),
            total: Arc::default(),
            max_age: Duration::ZERO,
            force: false,
            has_index: false,
        };
        let sample = crate::index::tests::sample;
        // Job 2 is C's current job; job 1 is the one it superseded.
        let current = VolumeStatus {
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
            generation: 2,
        };
        indexer.status.lock().unwrap().insert('C', current);

        job(1).publish(sample());
        assert!(indexer.events.try_recv().is_err(), "the superseded job published");
        assert!(matches!(indexer.status.lock().unwrap()[&'C'].phase, Phase::Waiting));

        job(2).publish(sample());
        assert!(matches!(indexer.events.try_recv(), Ok(IndexEvent::Ready(_))));
        assert!(matches!(indexer.status.lock().unwrap()[&'C'].phase, Phase::Ready));

        // A removed drive's job publishes nothing either.
        indexer.remove('C');
        job(2).publish(sample());
        assert!(indexer.events.try_recv().is_err());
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
