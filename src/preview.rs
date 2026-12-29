//! Preview pane content and in-place text editing.

use std::collections::BinaryHeap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use crate::memory::{has_room, patiently};
use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui;

/// Bytes shown when previewing (not editing) a text file.
const PREVIEW_BYTES: usize = 512 * 1024;
/// Largest file that can be edited inline. egui lays out the whole buffer as one text block on
/// every change, which gets slow well before this; larger files go to the external editor.
pub const EDIT_MAX_BYTES: u64 = 1024 * 1024;
const DIR_LIMIT: usize = 1000;
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "ico", "webp"];
/// Largest image file that is previewed.
const IMAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Largest image width or height that is decoded.
const IMAGE_MAX_SIDE: u32 = 16_384;
/// Most memory the decoder may allocate (about 64 megapixels as RGBA).
const IMAGE_MAX_ALLOC: u64 = 256 * 1024 * 1024;
/// Decoded images are scaled down to fit this square before they reach the UI.
const IMAGE_PREVIEW_SIDE: u32 = 2048;
/// Bytes of an image scaled down to that square, as RGBA.
const IMAGE_PREVIEW_BYTES: usize = 4 * (IMAGE_PREVIEW_SIDE as usize).pow(2);
/// The most reading a file for the pane or for editing takes: its bytes (up to
/// [`EDIT_MAX_BYTES`]), the text, three times as long when none of it is UTF-8, and a copy of
/// that with other line endings.
const TEXT_ROOM: usize = 8 * EDIT_MAX_BYTES as usize;
/// Shown, and given as the reason for not editing, when the memory runs out.
const NO_MEMORY: &str = "not enough memory";
/// Backups left in the backup folder this long are deleted when Anything starts.
const STALE_BACKUP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub enum Content {
    Text {
        text: String,
        /// Only the first [`PREVIEW_BYTES`] were read.
        truncated: bool,
    },
    Image(ImagePreview),
    Binary(String),
    Directory { entries: Vec<(bool, String)>, total: usize },
    Message(String),
}

/// An image decoded on the preview thread (first frame only, scaled to fit the pane). The UI
/// turns the pixels into a texture, which is freed together with the preview.
pub struct ImagePreview {
    pub pixels: Option<egui::ColorImage>,
    pub texture: Option<egui::TextureHandle>,
}

pub enum SaveError {
    /// The file was modified, replaced or deleted on disk after it was loaded.
    Conflict(Conflict),
    Io(String),
}

/// How the file on disk differs from the one being edited.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conflict {
    /// Same file, different content.
    Changed,
    /// A different file now has this name (renamed over, or deleted and recreated).
    Replaced,
    /// Nothing has this name any more.
    Deleted,
}

impl Conflict {
    /// What happened, and what Overwrite would do about it (MIN-04).
    pub fn describe(self) -> &'static str {
        match self {
            Conflict::Changed => "This file was changed on disk since you opened it. Overwrite replaces those changes.",
            Conflict::Replaced => {
                "A different file has replaced this one on disk since you opened it. Overwrite writes into that file."
            }
            Conflict::Deleted => "This file was deleted on disk since you opened it. Overwrite creates it again.",
        }
    }
}

/// Which file was loaded and what it contained; a save compares this with the file on disk.
/// Modification times are not enough: they can be preserved or reset by other programs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileVersion {
    /// Volume and file id (device and inode elsewhere): a replaced file gets a new one.
    id: FileId,
    /// Content length and hash. The hash (SipHash with fixed keys) is meant to catch accidental
    /// changes, not a deliberately crafted collision; the length must match as well.
    len: u64,
    hash: u64,
}

impl FileVersion {
    fn of(file: &fs::File, bytes: &[u8]) -> io::Result<FileVersion> {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        Ok(FileVersion { id: file_id(file)?, len: bytes.len() as u64, hash: hasher.finish() })
    }
}

/// Volume serial and file id (device and inode elsewhere).
type FileId = (u64, u128);

/// The file's volume serial number and file id. Uses the full 64-bit serial and 128-bit id
/// (`FileIdInfo`): ReFS ids do not fit the 64-bit index of `GetFileInformationByHandle`, which
/// is only the fallback for file systems without `FileIdInfo` (MIN-04).
fn file_id(file: &fs::File) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        };
        // SAFETY: zero is a valid initial state for this plain struct.
        let mut ex: FILE_ID_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the handle stays open for the call; `ex` is writable and its exact size is passed.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut ex).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok != 0 {
            return Ok((ex.VolumeSerialNumber, u128::from_le_bytes(ex.FileId.Identifier)));
        }
        // SAFETY: zero is a valid initial state for this plain struct.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle stays open for the call and `info` is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
        Ok((u64::from(info.dwVolumeSerialNumber), u128::from(index)))
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok((meta.dev(), u128::from(meta.ino())))
    }
}

pub struct Preview {
    pub path: PathBuf,
    pub content: Content,
    pub editing: bool,
    /// Edit buffer with `\n` line endings.
    pub buffer: String,
    pub dirty: bool,
    /// Distinct for every edit session (each [`Preview::begin_edit`] that fills the buffer),
    /// across all previews: the editor's undo history must not carry over between sessions.
    pub edit_session: u64,
    /// Set when the last save stopped because the file differs on disk.
    pub conflict: Option<Conflict>,
    /// The file that had this name when `conflict` was found (`None` if nothing had it):
    /// Overwrite writes only into that one.
    conflict_file: Option<FileId>,
    /// Why the file cannot be edited inline, if it cannot.
    pub not_editable: Option<String>,
    /// The complete file as it was read; `None` until the whole file has been read.
    loaded: Option<FileVersion>,
    /// Who may do what with the file: it keeps that when a save has to create it again.
    #[cfg(unix)]
    permissions: Option<fs::Permissions>,
    /// The whole text of a truncated preview, read on the preview thread for editing.
    edit_text: Option<String>,
    /// Saves end every line with CRLF (else LF).
    crlf: bool,
    /// The file used both CRLF and LF; saving converts every line to one style.
    mixed_newlines: bool,
    bom: bool,
}

/// A preview request: generation, path, whether it is a folder, whether it is for editing.
type Request = (u64, PathBuf, bool, bool);

/// Serial background I/O: rapid selection changes do not spawn unbounded readers.
pub struct PreviewLoader {
    requests: Sender<Request>,
    results: Receiver<(u64, Preview)>,
    generation: u64,
    /// The newest generation requested, so the worker can abandon a folder listing early.
    latest: Arc<AtomicU64>,
}

impl PreviewLoader {
    pub fn new(on_result: impl Fn() + Send + 'static) -> Self {
        let (requests, rx) = unbounded::<Request>();
        let (tx, results) = unbounded();
        let latest = Arc::new(AtomicU64::new(0));
        let newest = Arc::clone(&latest);
        std::thread::Builder::new()
            .name("preview".into())
            .spawn(move || {
                // Once per run, before the first preview: off the UI thread, like all file I/O.
                remove_stale_backups(&backup_dir(), STALE_BACKUP);
                while let Ok(mut request) = rx.recv() {
                    // Skip selections made while the previous read was in progress.
                    while let Ok(newer) = rx.try_recv() {
                        request = newer;
                    }
                    let (generation, path, is_dir, edit) = request;
                    let stale = || newest.load(Ordering::Relaxed) != generation;
                    let preview =
                        if edit { Preview::load_for_edit(&path) } else { Preview::load_cancellable(&path, is_dir, &stale) };
                    if tx.send((generation, preview)).is_err() {
                        break;
                    }
                    on_result();
                }
            })
            .expect("spawn preview thread");
        Self { requests, results, generation: 0, latest }
    }

    pub fn submit(&mut self, path: PathBuf, is_dir: bool) {
        self.send(path, is_dir, false);
    }

    /// Requests a file preview that is also ready for editing (see [`Preview::load_for_edit`]).
    pub fn submit_edit(&mut self, path: PathBuf) {
        self.send(path, false, true);
    }

    fn send(&mut self, path: PathBuf, is_dir: bool, edit: bool) {
        self.generation += 1;
        self.latest.store(self.generation, Ordering::Relaxed);
        let _ = self.requests.send((self.generation, path, is_dir, edit));
    }

    /// Only the most recently requested preview may replace the pane.
    pub fn poll(&self) -> Option<Preview> {
        while let Ok((generation, preview)) = self.results.try_recv() {
            if generation == self.generation {
                return Some(preview);
            }
        }
        None
    }
}

impl Preview {
    pub fn load(path: &Path, is_dir: bool) -> Preview {
        Preview::load_cancellable(path, is_dir, &|| false)
    }

    /// Like [`Preview::load`]; a folder listing stops early once `stale` returns true.
    pub fn load_cancellable(path: &Path, is_dir: bool, stale: &dyn Fn() -> bool) -> Preview {
        let mut p = Preview {
            path: path.to_path_buf(),
            content: Content::Message(String::new()),
            editing: false,
            buffer: String::new(),
            dirty: false,
            edit_session: 0,
            conflict: None,
            conflict_file: None,
            not_editable: None,
            loaded: None,
            #[cfg(unix)]
            permissions: None,
            edit_text: None,
            crlf: false,
            mixed_newlines: false,
            bom: false,
        };
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => {
                p.not_editable = Some("file not readable".into());
                p.content = Content::Message(format!("Cannot read file: {e}"));
                return p;
            }
        };
        #[cfg(unix)]
        {
            p.permissions = Some(meta.permissions());
        }
        // Check before reading content, enumerating folders, or handing images to egui.
        // Cloud placeholders must not be downloaded just because a row was selected.
        if is_cloud_placeholder(&meta) {
            p.not_editable = Some("not available locally".into());
            p.content = Content::Message(
                "Not fully available on this device. Preview skipped to avoid a cloud download. Download it in your sync app, then select another result and return.".into(),
            );
            return p;
        }
        if !has_room(TEXT_ROOM) {
            p.not_editable = Some(NO_MEMORY.into());
            p.content = Content::Message("Not enough memory for a preview.".into());
            return p;
        }
        p.content = if is_dir { load_dir(path, stale) } else { p.load_file(&meta) };
        p
    }

    /// Like [`Preview::load`], but a truncated text file is also read in full for editing, so
    /// that read happens on the preview thread instead of the UI thread.
    pub fn load_for_edit(path: &Path) -> Preview {
        let mut p = Preview::load(path, false);
        if p.needs_full_read() {
            match p.read_full() {
                Ok(text) => p.edit_text = Some(text),
                Err(reason) => p.not_editable = Some(reason),
            }
        }
        p
    }

    /// Whether editing has to wait for [`Preview::load_for_edit`] to read the whole file.
    pub fn needs_full_read(&self) -> bool {
        !self.editing
            && self.can_edit()
            && self.edit_text.is_none()
            && matches!(self.content, Content::Text { truncated: true, .. })
    }

    /// Reads the whole file for editing through one handle, so the bytes and the recorded
    /// version match. The read itself stops past [`EDIT_MAX_BYTES`], even if the file grew
    /// since it was previewed. Errors are reasons for [`Preview::not_editable`].
    fn read_full(&mut self) -> Result<String, String> {
        let file = fs::File::open(&self.path).map_err(|e| format!("file not readable ({e})"))?;
        let meta = file.metadata().map_err(|e| format!("file not readable ({e})"))?;
        if !meta.is_file() {
            return Err("not a regular file".into());
        }
        if is_cloud_placeholder(&meta) {
            return Err("not available locally".into());
        }
        if !has_room(TEXT_ROOM) {
            return Err(NO_MEMORY.into());
        }
        let mut bytes = Vec::new();
        (&file).take(EDIT_MAX_BYTES + 1).read_to_end(&mut bytes).map_err(|e| format!("file not readable ({e})"))?;
        if bytes.len() as u64 > EDIT_MAX_BYTES {
            return Err(too_large_to_edit());
        }
        let version = FileVersion::of(&file, &bytes).map_err(|e| format!("file not readable ({e})"))?;
        let (text, valid) = self.decode(&bytes, false);
        if !valid {
            return Err("not UTF-8 text".into());
        }
        self.loaded = Some(version);
        Ok(text)
    }

    fn load_file(&mut self, meta: &fs::Metadata) -> Content {
        // FIFOs, sockets and device nodes: opening one can block the preview thread forever.
        if !meta.is_file() {
            self.not_editable = Some("not a regular file".into());
            return Content::Message("Not a regular file. Preview skipped.".into());
        }
        let ext = self.path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            self.not_editable = Some("image".into());
            return match catch_decoder_panic(|| load_image(&self.path)) {
                Ok(pixels) => Content::Image(ImagePreview { pixels: Some(pixels), texture: None }),
                Err(e) => Content::Message(format!("Cannot show image: {e}")),
            };
        }

        // One byte more than is shown tells whether the file is longer, whatever `meta` says now.
        let mut buf = Vec::with_capacity(PREVIEW_BYTES.min(meta.len() as usize) + 1);
        let file = match fs::File::open(&self.path).and_then(|f| (&f).take(PREVIEW_BYTES as u64 + 1).read_to_end(&mut buf).map(|_| f)) {
            Ok(f) => f,
            Err(e) => {
                self.not_editable = Some("file not readable".into());
                return Content::Message(format!("Cannot read file: {e}"));
            }
        };
        if buf.iter().take(8192).any(|&b| b == 0) {
            self.not_editable = Some("binary file".into());
            return Content::Binary(hex_dump(&buf[..buf.len().min(4096)]));
        }

        let truncated = buf.len() > PREVIEW_BYTES;
        buf.truncate(PREVIEW_BYTES);
        if !truncated {
            self.loaded = FileVersion::of(&file, &buf).ok();
        }
        if meta.len() > EDIT_MAX_BYTES {
            self.not_editable = Some(too_large_to_edit());
        }
        let (text, valid) = self.decode(&buf, truncated);
        if !valid {
            self.not_editable = Some("not UTF-8 text".into());
        }
        Content::Text { text, truncated }
    }

    /// Decodes bytes as UTF-8 (lossy for display); records BOM and line-ending style.
    fn decode(&mut self, bytes: &[u8], truncated: bool) -> (String, bool) {
        let (bom, body) = match bytes.strip_prefix(b"\xEF\xBB\xBF") {
            Some(rest) => (true, rest),
            None => (false, bytes),
        };
        self.bom = bom;
        let (text, valid) = match std::str::from_utf8(body) {
            Ok(s) => (s.to_string(), true),
            // A truncated preview may cut a multi-byte character in half.
            Err(e) if truncated && e.error_len().is_none() => (String::from_utf8_lossy(&body[..e.valid_up_to()]).into_owned(), true),
            Err(_) => (String::from_utf8_lossy(body).into_owned(), false),
        };
        // Mixed files are saved with their more common ending; the editor says so up front.
        let crlf = text.matches("\r\n").count();
        let lf = text.matches('\n').count() - crlf;
        self.crlf = crlf > 0 && crlf >= lf;
        self.mixed_newlines = crlf > 0 && lf > 0;
        (if crlf > 0 { text.replace("\r\n", "\n") } else { text }, valid)
    }

    pub fn can_edit(&self) -> bool {
        matches!(self.content, Content::Text { .. }) && self.not_editable.is_none()
    }

    /// For a file that mixes CRLF and LF, the one line ending every line gets when it is saved.
    pub fn mixed_newlines_saved_as(&self) -> Option<&'static str> {
        self.mixed_newlines.then_some(if self.crlf { "CRLF" } else { "LF" })
    }

    pub fn begin_edit(&mut self) -> Result<(), String> {
        // Already editing (context menu or F4 again): keep the buffer; only Reload discards it.
        if self.editing {
            return Ok(());
        }
        if let Some(reason) = &self.not_editable {
            return Err(format!("Cannot edit inline: {reason}"));
        }
        let Content::Text { text, truncated } = &self.content else {
            return Err("Only text files can be edited inline".into());
        };
        self.buffer = if *truncated {
            // Never read here on the UI thread: `load_for_edit` reads it on the preview thread.
            self.edit_text.take().ok_or("The whole file has not been read for editing yet")?
        } else {
            text.clone()
        };
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        self.edit_session = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        self.editing = true;
        self.dirty = false;
        self.conflict = None;
        Ok(())
    }

    pub fn cancel_edit(&mut self) {
        self.editing = false;
        self.dirty = false;
        self.conflict = None;
        self.buffer.clear();
    }

    /// Writes the edit buffer on the calling thread: [`Preview::save_job`], [`SaveJob::run`]
    /// and [`Preview::finish_save`] in one go. The app runs the job on a worker instead.
    #[cfg(test)]
    pub fn save(&mut self, force: bool) -> Result<(), SaveError> {
        let done = self.save_job(force).run();
        self.finish_save(done)
    }

    /// Everything a save needs, detached from the preview so it can run on another thread. The
    /// job holds the bytes to write, but not a second copy of the buffer: only what the preview
    /// shows afterwards and a fingerprint to tell whether the buffer changed while it ran.
    /// `force` (Overwrite) confirms the current [`Preview::conflict`] only: if the file on disk
    /// has changed identity again since, the save stops with a new conflict instead.
    pub fn save_job(&self, force: bool) -> SaveJob {
        let mut out = Vec::with_capacity(self.buffer.len() + 3);
        if self.bom {
            out.extend_from_slice(b"\xEF\xBB\xBF");
        }
        if self.crlf {
            // Written line by line, without a converted copy of the whole buffer.
            for (i, line) in self.buffer.split('\n').enumerate() {
                if i > 0 {
                    out.extend_from_slice(b"\r\n");
                }
                out.extend_from_slice(line.as_bytes());
            }
        } else {
            out.extend_from_slice(self.buffer.as_bytes());
        }
        let truncated = self.buffer.len() > PREVIEW_BYTES;
        let saved = SavedText {
            len: self.buffer.len(),
            hash: text_hash(&self.buffer),
            shown: truncate_at_char(&self.buffer, PREVIEW_BYTES),
            truncated,
        };
        let confirmed = if force { self.conflict.map(|kind| (kind, self.conflict_file)) } else { None };
        SaveJob {
            path: self.path.clone(),
            out,
            saved,
            loaded: self.loaded,
            #[cfg(unix)]
            permissions: self.permissions.clone(),
            confirmed,
        }
    }

    /// Applies a finished save. Edits made while it ran keep the buffer dirty.
    pub fn finish_save(&mut self, done: SaveDone) -> Result<(), SaveError> {
        if done.path != self.path {
            return Err(SaveError::Io("another item was opened while saving".into()));
        }
        match done.result {
            Ok(version) => {
                self.loaded = Some(version);
                let saved = done.saved;
                self.dirty = self.editing && (self.buffer.len() != saved.len || text_hash(&self.buffer) != saved.hash);
                self.conflict = None;
                // The save wrote one line-ending style throughout.
                self.mixed_newlines = false;
                self.content = Content::Text { text: saved.shown, truncated: saved.truncated };
                Ok(())
            }
            Err(e) => {
                if let SaveError::Conflict(kind) = e {
                    self.conflict = Some(kind);
                    self.conflict_file = done.seen;
                }
                Err(e)
            }
        }
    }
}

/// The edit buffer a save wrote, as far as the preview needs it afterwards.
struct SavedText {
    /// Length and hash of the whole buffer (SipHash with fixed keys, like [`FileVersion`]).
    len: usize,
    hash: u64,
    /// What the preview shows once the save is done: at most [`PREVIEW_BYTES`] of it.
    shown: String,
    truncated: bool,
}

fn text_hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// A save detached from the preview (see [`Preview::save_job`]).
pub struct SaveJob {
    path: PathBuf,
    /// Bytes to write: the buffer with its byte-order mark and line endings restored.
    out: Vec<u8>,
    saved: SavedText,
    loaded: Option<FileVersion>,
    #[cfg(unix)]
    permissions: Option<fs::Permissions>,
    /// The conflict Overwrite was confirmed for, with the file that had the name then.
    confirmed: Option<(Conflict, Option<FileId>)>,
}

/// The outcome of a [`SaveJob`], for [`Preview::finish_save`].
pub struct SaveDone {
    path: PathBuf,
    saved: SavedText,
    result: Result<FileVersion, SaveError>,
    /// The file that had the name when a conflict was found.
    seen: Option<FileId>,
}

impl SaveDone {
    /// The file and whether it was written, for when its preview has gone.
    pub fn into_outcome(self) -> (PathBuf, Result<(), SaveError>) {
        (self.path, self.result.map(|_| ()))
    }
}

impl SaveJob {
    /// Writes the file. Refuses when it was changed, replaced or deleted on disk since it was
    /// loaded, unless Overwrite confirmed that very conflict: the file must still be the one
    /// the conflict was about, and a confirmed deletion only ever creates a new file (a file
    /// that appeared since is a new conflict). The file is checked and written through one
    /// handle, so swapping the path (rename, link, junction) in between cannot redirect the write. Memory stays
    /// within the loaded size: a different length is a conflict found without reading, and
    /// Overwrite streams the backup however large the file has grown (FC-13).
    pub fn run(self) -> SaveDone {
        let mut seen = None;
        let result = self.write(&mut seen);
        SaveDone { path: self.path, saved: self.saved, result, seen }
    }

    fn write(&self, seen: &mut Option<FileId>) -> Result<FileVersion, SaveError> {
        let io_err = |e: io::Error| SaveError::Io(e.to_string());
        let replaced = Err(SaveError::Conflict(Conflict::Replaced));
        let recreate = matches!(self.confirmed, Some((Conflict::Deleted, _)));
        let file = match open_for_save(&self.path) {
            Ok(mut file) => {
                let id = file_id(&file).map_err(io_err)?;
                *seen = Some(id);
                match self.confirmed {
                    None => self.check_unchanged(&file, id)?,
                    // Overwrite was confirmed for this very file.
                    Some((Conflict::Changed | Conflict::Replaced, Some(confirmed))) if confirmed == id => {}
                    // A file appeared, or another one took the name, after the conflict shown.
                    Some(_) => return replaced,
                }
                if !self.still_named(id, seen) {
                    return replaced;
                }
                write_in_place(&mut file, &self.out, &backup_dir()).map_err(io_err)?;
                file
            }
            // Deleted on disk: only an Overwrite confirmed for that deletion recreates it.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !recreate => {
                return Err(SaveError::Conflict(Conflict::Deleted));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut options = fs::File::options();
                options.write(true).create_new(true);
                only_readable_by_others(&mut options);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                let mut file = match options.open(&self.path) {
                    Ok(file) => file,
                    // Created by someone else just now: never written into unconfirmed.
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        *seen = fs::File::open(&self.path).and_then(|f| file_id(&f)).ok();
                        return replaced;
                    }
                    Err(e) => return Err(io_err(e)),
                };
                // Before anything is written: others may not have been allowed to read it.
                #[cfg(unix)]
                if let Some(permissions) = &self.permissions {
                    file.set_permissions(permissions.clone()).map_err(io_err)?;
                }
                file.write_all(&self.out).and_then(|()| sync_to_disk(&file)).map_err(io_err)?;
                file
            }
            Err(e) => return Err(io_err(e)),
        };
        // Written into a file another program has since renamed away: the name now holds its
        // file, not this save. Reported as a conflict, so the buffer stays unsaved.
        if !self.still_named(file_id(&file).map_err(io_err)?, seen) {
            return replaced;
        }
        FileVersion::of(&file, &self.out).map_err(io_err)
    }

    /// Whether the path still names the open file `id`. On Windows the save's sharing mode keeps
    /// other programs from renaming or deleting it meanwhile; Linux and macOS have no such lock,
    /// so another editor's save (a new file renamed over this one) is caught by checking again.
    /// Otherwise `seen` is set to the file that has the name now, if any.
    fn still_named(&self, id: FileId, seen: &mut Option<FileId>) -> bool {
        #[cfg(windows)]
        {
            let _ = (id, seen);
            true
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::MetadataExt;
            let now = fs::metadata(&self.path).ok().map(|m| (m.dev(), u128::from(m.ino())));
            *seen = now;
            now == Some(id)
        }
    }

    /// A conflict when the open file is not the version that was loaded. The content is read
    /// only when the identity and length match, so never more than the loaded size.
    fn check_unchanged(&self, file: &fs::File, id: FileId) -> Result<(), SaveError> {
        let io = |e: io::Error| SaveError::Io(e.to_string());
        let conflict = |kind| Err(SaveError::Conflict(kind));
        let Some(loaded) = self.loaded else { return conflict(Conflict::Changed) };
        if id != loaded.id {
            return conflict(Conflict::Replaced);
        }
        if file.metadata().map_err(io)?.len() != loaded.len {
            return conflict(Conflict::Changed);
        }
        let mut original = Vec::with_capacity(loaded.len as usize);
        file.take(loaded.len + 1).read_to_end(&mut original).map_err(io)?;
        if FileVersion::of(file, &original).map_err(io)? != loaded {
            return conflict(Conflict::Changed);
        }
        Ok(())
    }

}

/// Reads and decodes an image within byte, size and memory budgets. Only the first frame of an
/// animation is decoded, and the result is scaled down to [`IMAGE_PREVIEW_SIDE`] and turned the
/// way its EXIF orientation says (phones store photos sideways and note how they were held).
fn load_image(path: &Path) -> Result<egui::ColorImage, String> {
    use image::ImageDecoder;
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if len > IMAGE_MAX_BYTES {
        return Err(format!("larger than {} MB", IMAGE_MAX_BYTES / (1024 * 1024)));
    }
    // The file, and as much again that the decoder may keep of it (a PNG's texts, for example).
    let mut bytes = Vec::new();
    if !has_room(2 * len as usize) || bytes.try_reserve_exact(len as usize + 1).is_err() {
        return Err(NO_MEMORY.into());
    }
    (&file).take(len).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let mut reader = image::ImageReader::new(io::Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(IMAGE_MAX_SIDE);
    limits.max_image_height = Some(IMAGE_MAX_SIDE);
    limits.max_alloc = Some(IMAGE_MAX_ALLOC);
    reader.limits(limits.clone());
    let mut decoder = patiently(|| reader.into_decoder()).map_err(|e| e.to_string())?;
    // `ImageReader::decode` counts the decoded image against the limit; `into_decoder` does not.
    limits.reserve(decoder.total_bytes()).map_err(|e| e.to_string())?;
    decoder.set_limits(limits).map_err(|e| e.to_string())?;
    if !has_image_room(decoder.total_bytes()) {
        return Err(NO_MEMORY.into());
    }
    // Something else can take the memory first: the decoder then waits for more.
    patiently(|| {
        // Unreadable metadata is no reason not to show the image.
        let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut image = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
        if image.width().max(image.height()) > IMAGE_PREVIEW_SIDE {
            image = image.thumbnail(IMAGE_PREVIEW_SIDE, IMAGE_PREVIEW_SIDE);
        }
        // After scaling down: turning by 90° makes a copy.
        image.apply_orientation(orientation);
        let rgba = image.into_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        Ok(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
    })
}

/// Whether there is memory to decode an image of `total` bytes: for the image, up to twice as much
/// for the decoder's own tables (progressive JPEGs), and the scaled image with the copies made of
/// it. The decoders end the process without it.
fn has_image_room(total: u64) -> bool {
    let needed = usize::try_from(total).ok().and_then(|n| n.checked_mul(3)?.checked_add(4 * IMAGE_PREVIEW_BYTES));
    needed.is_some_and(has_room)
}

/// Runs an image decoder on untrusted file content. A decoder that panics on a malformed file
/// is reported like any other decoding error instead of ending the preview thread, after which
/// no preview would load again. This relies on panics unwinding (no `panic = "abort"`).
fn catch_decoder_panic<T>(decode: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode))
        .unwrap_or_else(|_| Err("the image decoder failed on this file".into()))
}

/// Offline, recall-on-open or recall-on-access files (cloud and HSM placeholders) would be
/// downloaded by opening or reading them; so would "dataless" files and folders on macOS (iCloud
/// Drive and other File Provider apps), whose metadata is local but whose content is not.
fn is_cloud_placeholder(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        is_placeholder_attributes(meta.file_attributes())
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        /// `<sys/stat.h>`; the libc crate does not have it.
        const SF_DATALESS: u32 = 0x4000_0000;
        meta.st_flags() & SF_DATALESS != 0
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = meta;
        false
    }
}

#[cfg(windows)]
fn is_placeholder_attributes(attributes: u32) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    };
    attributes & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0
}

/// Opens the existing file for a save. Other programs may still read it, but on Windows they
/// cannot write, rename or delete it until the save is done.
fn open_for_save(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::File::options();
    options.read(true).write(true);
    only_readable_by_others(&mut options);
    options.open(path)
}

/// Lets other programs only read the file while it is open, on Windows ([`SaveJob::still_named`]
/// relies on it). Linux and macOS have no such lock.
fn only_readable_by_others(options: &mut fs::OpenOptions) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ);
    }
    #[cfg(not(windows))]
    let _ = options;
}

/// Waits until the file's content is on disk. On Apple systems `sync_all` asks the drive to flush
/// its cache as well (`F_FULLFSYNC`), which SMB shares and some other file systems refuse; there
/// a plain `fsync` is all that can be had, and the save itself has not failed.
fn sync_to_disk(file: &fs::File) -> io::Result<()> {
    let synced = file.sync_all();
    #[cfg(target_vendor = "apple")]
    if let Err(e) = &synced
        && matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL))
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor stays open for the call.
        return if unsafe { libc::fsync(file.as_raw_fd()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
    }
    synced
}

/// Where a save keeps a copy of the original until the new content is completely written.
fn backup_dir() -> PathBuf {
    if cfg!(test) {
        // One folder for every test run: backup names already carry the process id, and each
        // backup is deleted when its save completes, so nothing builds up between runs (MIN-04).
        std::env::temp_dir().join("anything-test-backup")
    } else {
        crate::index::data_dir().join("backup")
    }
}

/// Deletes backups in `dir` last written more than `max_age` ago: copies kept after a failed
/// restore (the error named them), or ones another program held open when the save tried to
/// delete them. Only an existing folder is swept, never through a junction or link (FC-18), and
/// only regular files in it.
fn remove_stale_backups(dir: &Path, max_age: Duration) {
    if fs::symlink_metadata(dir).is_err() || crate::index::ensure_own_dir(dir).is_err() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        // Not followed: a link's own metadata, which is not a regular file.
        let Ok(meta) = entry.metadata() else { continue };
        let stale = meta.modified().is_ok_and(|t| t.elapsed().is_ok_and(|age| age > max_age));
        if meta.is_file() && stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Overwrites `file` with `new` through its open handle, so permissions, attributes and hard
/// links are kept. The current content is first streamed to `backup_dir` (constant memory,
/// whatever the file's size); the copy is deleted once the write completes or the original has
/// been streamed back after a failure. Otherwise the error names it.
fn write_in_place(file: &mut fs::File, new: &[u8], backup_dir: &Path) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let backup = write_backup(backup_dir, file)?;
    match overwrite(file, new) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(())
        }
        Err(e) if restore(file, &backup).is_ok() => {
            let _ = fs::remove_file(&backup);
            Err(e)
        }
        Err(e) => Err(io::Error::new(e.kind(), format!("{e} (the original is saved as {})", backup.display()))),
    }
}

/// Streams `source` to a new `{pid}-{n}.bak` in `dir`. The name never includes the original's:
/// a name near the 255-character limit would make it too long, and on Windows a trailing dot or
/// space would be stripped from it. On Linux and macOS only this user can read the copy, since
/// the original may be just as private.
fn write_backup(dir: &Path, source: &mut impl Read) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    crate::index::ensure_own_dir(dir)?;
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    loop {
        let path = dir.join(format!("{}-{}.bak", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut file = match options.open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = io::copy(source, &mut file).and_then(|_| sync_to_disk(&file)) {
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        return Ok(path);
    }
}

/// Streams the backup at `backup` back into `file` after a failed write.
fn restore(file: &mut fs::File, backup: &Path) -> io::Result<()> {
    let mut source = fs::File::open(backup)?;
    let len = source.metadata()?.len();
    file.seek(SeekFrom::Start(0))?;
    io::copy(&mut source, file)?;
    file.set_len(len)?;
    sync_to_disk(file)
}

fn overwrite(file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
    let len = bytes.len() as u64;
    // Grow first, so running out of disk space fails before any byte is replaced.
    if len > file.metadata()?.len() {
        file.set_len(len)?;
    }
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(len)?;
    sync_to_disk(file)
}

/// Why a file over [`EDIT_MAX_BYTES`] is not edited inline.
fn too_large_to_edit() -> String {
    format!("larger than {} MB; use the external editor (Ctrl+E)", EDIT_MAX_BYTES / (1024 * 1024))
}

fn truncate_at_char(s: &str, max: usize) -> String {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Lists a folder: folders first, then by case-insensitive name. Only the first [`DIR_LIMIT`]
/// entries in that order are kept (a max-heap of that size), so a folder with millions of
/// entries costs `DIR_LIMIT` entries of memory while the rest are only counted. The listing
/// stops early once `stale` says a newer preview was requested.
fn load_dir(path: &Path, stale: &dyn Fn() -> bool) -> Content {
    let rd = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => return Content::Message(format!("Cannot read folder: {e}")),
    };
    // (not a folder, lowercase name, name): ascending order is display order.
    let mut top: BinaryHeap<(bool, String, String)> = BinaryHeap::with_capacity(DIR_LIMIT + 1);
    let mut total = 0usize;
    for entry in rd.flatten() {
        if total.is_multiple_of(1024) && stale() {
            return Content::Message("Preview cancelled".into());
        }
        total += 1;
        let name = entry.file_name().to_string_lossy().into_owned();
        let key = (!entry.file_type().is_ok_and(|t| t.is_dir()), name.to_lowercase(), name);
        if top.len() < DIR_LIMIT {
            top.push(key);
        } else if top.peek().is_some_and(|last| key < *last) {
            top.pop();
            top.push(key);
        }
    }
    let entries = top.into_sorted_vec().into_iter().map(|(not_dir, _, name)| (!not_dir, name)).collect();
    Content::Directory { entries, total }
}

/// Classic 16-bytes-per-row dump: offset, hex bytes, printable ASCII. Written straight into one
/// string, without a temporary per byte.
fn hex_dump(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    // Offset (10), 16 hex columns (48), separator (1), ASCII (16) and newline (1).
    let mut out = String::with_capacity(bytes.len().div_ceil(16) * 76);
    for (row, chunk) in bytes.chunks(16).enumerate() {
        let _ = write!(out, "{:08x}  ", row * 16);
        for b in chunk {
            let _ = write!(out, "{b:02x} ");
        }
        for _ in chunk.len()..16 {
            out.push_str("   ");
        }
        out.push(' ');
        out.extend(chunk.iter().map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' }));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    /// Writes a fixture. The folder is shared by every run and each name belongs to one test, so
    /// a run overwrites the files of the last one instead of leaving a new folder behind.
    fn temp(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join("anything-test-preview");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    /// MIN-02: mixed line endings are reported before saving and saved in the more common style.
    #[test]
    fn mixed_line_endings_are_announced() {
        let path = temp("mixed.txt", b"a\r\nb\nc\r\n");
        let mut p = Preview::load(&path, false);
        assert_eq!(p.mixed_newlines_saved_as(), Some("CRLF"));
        p.begin_edit().unwrap();
        assert_eq!(p.buffer, "a\nb\nc\n");
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nb\r\nc\r\n");

        // Mostly LF: saved as LF, not converted to CRLF because of a single CRLF.
        let path = temp("mostly-lf.txt", b"a\nb\nc\r\n");
        let mut p = Preview::load(&path, false);
        assert_eq!(p.mixed_newlines_saved_as(), Some("LF"));
        p.begin_edit().unwrap();
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"a\nb\nc\n");
        assert_eq!(p.mixed_newlines_saved_as(), None, "the warning outlived the save that fixed it");

        assert_eq!(Preview::load(&temp("only-crlf.txt", b"a\r\nb\r\n"), false).mixed_newlines_saved_as(), None);
    }

    #[test]
    fn edits_preserve_bom_and_crlf() {
        let path = temp("crlf.txt", b"\xEF\xBB\xBFone\r\ntwo\r\n");
        let mut p = Preview::load(&path, false);
        assert!(matches!(&p.content, Content::Text { text, .. } if text == "one\ntwo\n"));
        p.begin_edit().unwrap();
        p.buffer.push_str("three\n");
        p.dirty = true;
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"\xEF\xBB\xBFone\r\ntwo\r\nthree\r\n");
        assert!(!p.dirty);
    }

    /// FC-05: a file that grew past the limit after it was previewed is not read past the limit,
    /// and a truncated preview is never read in full on the calling (UI) thread.
    #[test]
    fn edit_read_is_capped_and_off_the_ui_thread() {
        let path = temp("grows.txt", &vec![b'a'; 600 * 1024]);
        let mut p = Preview::load(&path, false);
        assert!(p.needs_full_read());
        fs::write(&path, vec![b'b'; 2 * 1024 * 1024]).unwrap();

        assert!(p.begin_edit().is_err());
        assert!(!p.editing && p.buffer.is_empty());
        let reason = p.read_full().unwrap_err();
        assert!(reason.contains("larger than 1 MB"), "{reason}");

        let p = Preview::load_for_edit(&path);
        assert!(!p.can_edit() && !p.needs_full_read());
        fs::remove_file(path).unwrap();
    }

    /// Inline editing used to admit 8 MB into one egui text field, which lays the whole buffer
    /// out again on every change. Past 1 MB the file is left to the external editor.
    #[test]
    fn files_over_a_megabyte_go_to_the_external_editor() {
        let path = temp("over-edit-limit.txt", &vec![b'a'; EDIT_MAX_BYTES as usize + 1]);
        let mut p = Preview::load_for_edit(&path);
        let reason = p.begin_edit().unwrap_err();
        assert!(reason.contains("larger than 1 MB") && reason.contains("external editor"), "{reason}");
        fs::write(&path, vec![b'a'; EDIT_MAX_BYTES as usize]).unwrap();
        assert!(Preview::load_for_edit(&path).begin_edit().is_ok());
        fs::remove_file(path).unwrap();
    }

    /// MIN-04: file identity comes from the full `FileIdInfo` id: two handles to one file agree,
    /// and a different file, even with the same content, does not.
    #[test]
    fn file_ids_identify_files() {
        let a = temp("id-a.txt", b"same");
        let b = temp("id-b.txt", b"same");
        let id = |p: &Path| file_id(&fs::File::open(p).unwrap()).unwrap();
        assert_eq!(id(&a), id(&a));
        assert_ne!(id(&a), id(&b));
        assert_ne!(id(&a).1, 0);
    }

    /// FC-18: backups are never written through a junction planted on the backup folder.
    #[cfg(windows)]
    #[test]
    fn backups_do_not_write_through_junctions() {
        let dir = std::env::temp_dir().join(format!("anything-backup-junction-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        let link = dir.join("link");
        crate::index::tests::junction(&link, &target);

        assert!(write_backup(&link, &mut &b"secret"[..]).is_err());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// FC-15: with the verbatim path the app now passes, `report.txt.` is previewed and saved
    /// itself. With a plain path Win32 stripped the dot, and both acted on `report.txt`.
    #[cfg(windows)]
    #[test]
    fn trailing_dot_names_are_previewed_and_saved_themselves() {
        let dir = std::env::temp_dir().join(format!("anything-preview-dots-{}", std::process::id()));
        let vdir = crate::util::fs_path(&dir.to_string_lossy());
        fs::create_dir_all(&vdir).unwrap();
        fs::write(vdir.join("report.txt"), "OTHER").unwrap();
        fs::write(vdir.join("report.txt."), "HIDDEN").unwrap();

        let path = crate::util::fs_path(&format!(r"{}\report.txt.", dir.display()));
        let mut p = Preview::load(&path, false);
        assert!(matches!(&p.content, Content::Text { text, .. } if text == "HIDDEN"));
        p.begin_edit().unwrap();
        p.buffer.push('!');
        p.dirty = true;
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(vdir.join("report.txt.")).unwrap(), b"HIDDEN!");
        assert_eq!(fs::read(vdir.join("report.txt")).unwrap(), b"OTHER");
        fs::remove_dir_all(&vdir).unwrap();
    }

    /// FC-13: a file that grew after editing began is a conflict, found from its length without
    /// reading it. Overwrite still saves it: the backup is streamed, never held in memory, and
    /// removed once the write completes. Saving used to refuse such files entirely.
    #[test]
    fn grown_files_are_conflicts_and_overwrite_streams_the_backup() {
        let path = temp("save-grows.txt", b"small");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        p.buffer.push('!');
        let big = 9 * 1024 * 1024;
        fs::write(&path, vec![b'b'; big]).unwrap();

        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Changed))));
        assert_eq!(fs::metadata(&path).unwrap().len(), big as u64);
        assert!(p.save(true).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"small!");
        assert!(!p.dirty && p.conflict.is_none());
        fs::remove_file(path).unwrap();
    }

    /// FC-13: a save runs as a detached job (the app runs it on a worker thread). Typing while it
    /// runs keeps the buffer dirty, and the result is not applied to another item's preview.
    #[test]
    fn save_jobs_run_detached_from_the_preview() {
        let path = temp("save-job.txt", b"one");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        p.buffer = "two".into();
        p.dirty = true;
        let job = p.save_job(false);
        p.buffer.push_str(" and more");
        let done = std::thread::spawn(move || job.run()).join().unwrap();
        assert!(p.finish_save(done).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert!(p.dirty, "edits made during the save are still unsaved");

        let job = p.save_job(false);
        let mut other = Preview::load(&temp("save-job-other.txt", b"x"), false);
        assert!(other.finish_save(job.run()).is_err());
    }

    /// A name at the 255-character component limit used to make the backup name too long, so
    /// every save of that file failed.
    #[test]
    fn files_with_maximal_names_can_be_saved() {
        let path = temp(&format!("{}.txt", "n".repeat(251)), b"before");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        p.buffer = "after".into();
        p.dirty = true;
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"after");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn large_files_are_read_in_full_for_editing() {
        let mut text = "line\r\n".repeat(100_000);
        let path = temp("large.txt", text.as_bytes());
        let mut p = Preview::load_for_edit(&path);
        assert!(matches!(p.content, Content::Text { truncated: true, .. }));
        assert!(!p.needs_full_read());
        p.begin_edit().unwrap();
        assert_eq!(p.buffer, text.replace("\r\n", "\n"));

        p.buffer.push_str("end\n");
        text.push_str("end\r\n");
        assert!(p.save(false).is_ok());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        fs::remove_file(path).unwrap();
    }

    /// FC-03: starting an edit again on the same file must not reset unsaved work.
    #[test]
    fn re_entering_edit_keeps_unsaved_work() {
        let path = temp("reenter.txt", b"original");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        p.buffer = "unsaved work".into();
        p.dirty = true;
        p.begin_edit().unwrap();
        assert_eq!(p.buffer, "unsaved work");
        assert!(p.dirty && p.editing);
        p.cancel_edit();
        p.begin_edit().unwrap();
        assert_eq!(p.buffer, "original");
        assert!(!p.dirty);
    }

    #[test]
    fn detects_conflicting_changes_on_disk() {
        let path = temp("conflict.txt", b"a\n");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, b"changed elsewhere\n").unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
        p.buffer = "mine\n".into();
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Changed))));
        assert_eq!(p.conflict, Some(Conflict::Changed));
        assert!(p.save(true).is_ok());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
    }

    /// FC-04: a file deleted on disk is a conflict; only Overwrite recreates it.
    #[test]
    fn deleted_file_is_a_conflict() {
        let path = temp("deleted.txt", b"original");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        p.buffer = "replacement".into();
        fs::remove_file(&path).unwrap();
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Deleted))));
        assert!(!path.exists());
        assert!(p.save(true).is_ok());
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    }

    /// A private file deleted while it was edited could be read by everyone once Overwrite had
    /// created it again.
    #[cfg(unix)]
    #[test]
    fn a_file_created_again_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        for mode in [0o600, 0o644, 0o755] {
            let path = temp(&format!("created-again-{mode:o}.txt"), b"secret");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let mut p = Preview::load(&path, false);
            p.begin_edit().unwrap();
            fs::remove_file(&path).unwrap();
            assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Deleted))));
            assert!(p.save(true).is_ok());
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, mode);
            fs::remove_file(path).unwrap();
        }
    }

    /// A file created again by Overwrite could be renamed or replaced while it was written, and
    /// the save was reported as done although the name led to another file.
    #[cfg(windows)]
    #[test]
    fn files_being_saved_cannot_be_renamed() {
        let path = temp("locked-while-saved.txt", b"x");
        let away = path.with_extension("away");
        let _ = fs::remove_file(&away);
        fs::remove_file(&path).unwrap();
        let mut options = fs::File::options();
        options.write(true).create_new(true);
        only_readable_by_others(&mut options);
        let file = options.open(&path).unwrap();
        assert!(fs::rename(&path, &away).is_err());
        assert!(fs::File::options().write(true).open(&path).is_err());
        assert!(fs::read(&path).is_ok());
        drop(file);
        fs::remove_file(path).unwrap();
    }

    /// The editor keeps undo history per session: every new session must be told apart, even
    /// when the same preview is edited again, while F4 on a session in progress keeps it.
    #[test]
    fn every_edit_session_is_distinct() {
        let mut a = Preview::load(&temp("session-a.txt", b"a"), false);
        let mut b = Preview::load(&temp("session-b.txt", b"b"), false);
        a.begin_edit().unwrap();
        let first = a.edit_session;
        a.begin_edit().unwrap();
        assert_eq!(a.edit_session, first, "F4 again continues the session");
        a.cancel_edit();
        a.begin_edit().unwrap();
        b.begin_edit().unwrap();
        assert!(first != 0 && a.edit_session != first && b.edit_session != a.edit_session);
    }

    /// On Linux and macOS another editor can rename its new file over this one while a save
    /// writes it. The save then reported success for a file the name no longer reached.
    #[cfg(unix)]
    #[test]
    fn a_file_renamed_away_is_not_reported_as_saved() {
        let path = temp("renamed-away.txt", b"original");
        let p = {
            let mut p = Preview::load(&path, false);
            p.begin_edit().unwrap();
            p.buffer = "mine".into();
            p
        };
        let job = p.save_job(false);
        let other = temp("renamed-away-other.txt", b"from another editor");
        // Opened by the save, then replaced by the other editor's file before the final check.
        let mut file = open_for_save(&path).unwrap();
        let id = file_id(&file).unwrap();
        fs::rename(&other, &path).unwrap();
        let mut seen = None;
        assert!(!job.still_named(id, &mut seen));
        assert_eq!(seen, Some(file_id(&fs::File::open(&path).unwrap()).unwrap()));
        write_in_place(&mut file, b"mine", &backup_dir()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "from another editor");
    }

    /// Overwrite confirmed for a deletion wrote into whatever file had appeared at the path by
    /// the time it was clicked; confirmed for one file, it wrote into any other that replaced it.
    #[test]
    fn overwrite_applies_only_to_the_conflict_shown() {
        let path = temp("overwrite-bound.txt", b"original");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        p.buffer = "mine".into();
        fs::remove_file(&path).unwrap();
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Deleted))));

        fs::write(&path, b"created elsewhere").unwrap();
        assert!(matches!(p.save(true), Err(SaveError::Conflict(Conflict::Replaced))));
        assert_eq!(fs::read_to_string(&path).unwrap(), "created elsewhere");

        // Shown that file, but another replaced it before Overwrite: not written either.
        let other = temp("overwrite-bound-other.txt", b"another file");
        fs::rename(&other, &path).unwrap();
        assert!(matches!(p.save(true), Err(SaveError::Conflict(Conflict::Replaced))));
        assert_eq!(fs::read_to_string(&path).unwrap(), "another file");
        // Overwrite confirmed for the file now there writes into it.
        assert!(p.save(true).is_ok());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
    }

    /// FC-04: keeping the modification time does not hide a rewritten or replaced file.
    #[test]
    fn same_mtime_changes_are_conflicts() {
        let path = temp("same-mtime.txt", b"original");
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        p.buffer = "mine".into();

        fs::write(&path, b"ORIGINAL").unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Changed))), "rewritten in place");

        let other = temp("same-mtime-other.txt", b"original");
        fs::File::options().write(true).open(&other).unwrap().set_modified(mtime).unwrap();
        fs::rename(&other, &path).unwrap();
        // MIN-04: a replacement is reported as such, since Overwrite would write into it.
        assert!(matches!(p.save(false), Err(SaveError::Conflict(Conflict::Replaced))), "replaced by another file");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    }

    /// FC-04: when a write fails and the original cannot be put back, a copy of it survives.
    #[test]
    fn failed_write_keeps_a_copy_of_the_original() {
        let path = temp("failed-write.txt", b"original");
        let dir = std::env::temp_dir().join(format!("anything-backup-failed-{}", std::process::id()));
        // A read-only handle makes both the write and the restore fail.
        let mut file = fs::File::open(&path).unwrap();
        let err = write_in_place(&mut file, b"new content", &dir).unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"original");
        let backups: Vec<PathBuf> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(backups.len(), 1);
        assert!(err.to_string().contains(&backups[0].display().to_string()), "{err}");
        assert_eq!(fs::read(&backups[0]).unwrap(), b"original");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Other users could read the backup of a private file, during a save or after a failed one.
    #[cfg(unix)]
    #[test]
    fn backups_are_readable_by_their_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("anything-backup-private-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let backup = write_backup(&dir, &mut &b"secret"[..]).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let modes = (mode(&dir), mode(&backup));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(modes, (0o700, 0o600));
    }

    #[test]
    fn successful_saves_leave_no_backup() {
        let path = temp("no-backup.txt", b"before");
        let dir = std::env::temp_dir().join(format!("anything-backup-ok-{}", std::process::id()));
        let mut file = open_for_save(&path).unwrap();
        write_in_place(&mut file, b"after, and longer", &dir).unwrap();
        drop(file);
        assert_eq!(fs::read(&path).unwrap(), b"after, and longer");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Backups a save could not delete, or kept after a failed restore, used to pile up forever.
    /// Week-old ones are now swept at startup; recent ones may still be needed and stay.
    #[test]
    fn stale_backups_are_swept() {
        let dir = std::env::temp_dir().join(format!("anything-backup-sweep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("1-0-old.txt");
        let recent = dir.join("1-1-recent.txt");
        fs::write(&old, b"old").unwrap();
        fs::write(&recent, b"recent").unwrap();
        let week_ago = SystemTime::now() - STALE_BACKUP - Duration::from_secs(60);
        fs::File::options().write(true).open(&old).unwrap().set_modified(week_ago).unwrap();

        remove_stale_backups(&dir, STALE_BACKUP);
        assert!(!old.exists());
        assert!(recent.exists());
        fs::remove_dir_all(&dir).unwrap();
        remove_stale_backups(&dir, STALE_BACKUP);
        assert!(!dir.exists(), "a missing backup folder is not created");
    }

    /// FC-18: the sweep never deletes through a junction planted on the backup folder.
    #[cfg(windows)]
    #[test]
    fn backup_sweep_does_not_follow_junctions() {
        let dir = std::env::temp_dir().join(format!("anything-backup-sweep-junction-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        let victim = target.join("important.txt");
        fs::write(&victim, b"keep").unwrap();
        let week_ago = SystemTime::now() - STALE_BACKUP - Duration::from_secs(60);
        fs::File::options().write(true).open(&victim).unwrap().set_modified(week_ago).unwrap();
        let link = dir.join("link");
        crate::index::tests::junction(&link, &target);

        remove_stale_backups(&link, STALE_BACKUP);
        let kept = victim.exists();
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(kept);
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbaImage::new(width, height)
            .write_to(&mut io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn binary_and_images_are_not_editable() {
        let bin = temp("data.bin", &[0, 1, 2, 3, 255]);
        let p = Preview::load(&bin, false);
        assert!(matches!(p.content, Content::Binary(_)));
        assert!(!p.can_edit());
        let img = temp("pic.png", &png(2, 2));
        let p = Preview::load(&img, false);
        assert!(matches!(p.content, Content::Image(_)));
        assert!(!p.can_edit());
    }

    #[test]
    fn hex_dump_layout() {
        let dump = hex_dump(b"0123456789abcdef\x00 ~");
        let pad = " ".repeat(3 * 13);
        assert_eq!(
            dump,
            format!(
                "00000000  30 31 32 33 34 35 36 37 38 39 61 62 63 64 65 66  0123456789abcdef\n\
                 00000010  00 20 7e {pad} . ~\n"
            )
        );
    }

    /// FC-08: images are read from the local path (no `file://` URI that the loader turned into
    /// a network path), decoded on the preview thread and scaled down for the pane.
    #[test]
    fn images_are_decoded_locally_and_scaled() {
        // `#`, spaces and non-ASCII characters broke URI-based loading.
        let path = temp("wide #1 ünïcode.png", &png(4096, 1024));
        match Preview::load(&path, false).content {
            Content::Image(ImagePreview { pixels: Some(pixels), .. }) => assert_eq!(pixels.resolution(), [2048, 512]),
            _ => panic!("expected a decoded image"),
        }
        fs::remove_file(path).unwrap();
    }

    /// Without the memory for a preview the process ended while the file was read or the image
    /// decoded. The pane now says so.
    #[test]
    fn previews_without_memory_for_them_are_not_loaded() {
        use crate::index::tests::refusing;
        let text = temp("no-memory.txt", &vec![b'x'; PREVIEW_BYTES + 1]);
        let (p, refused) = refusing(1, || Preview::load(&text, false));
        assert!(refused && !p.can_edit());
        assert!(matches!(p.content, Content::Message(m) if m.contains("memory")));
        // The preview fits, but not the whole file.
        let mut p = Preview::load(&text, false);
        assert!(p.needs_full_read());
        let (whole, refused) = refusing(1, || p.read_full());
        assert!(refused);
        assert_eq!(whole.unwrap_err(), NO_MEMORY);

        // An image's file and its decoder fit in what is asked for first, the pixels do not.
        let image = temp("no-memory.png", &png(1024, 1024));
        let (p, refused) = refusing(1, || Preview::load(&image, false));
        assert!(refused);
        assert!(matches!(p.content, Content::Message(m) if m.contains("memory")));
        assert_eq!(refusing(1, || has_image_room(4 * 1024 * 1024)), (false, true));
        assert!(has_image_room(4 * 1024 * 1024) && !has_image_room(u64::MAX));
        assert!(load_image(&image).is_ok());
        fs::remove_file(text).unwrap();
        fs::remove_file(image).unwrap();
    }

    /// Reading a big image file without the memory for it ended the process.
    #[test]
    fn big_image_files_without_memory_for_them_are_not_loaded() {
        let mut bmp = Vec::new();
        image::RgbImage::new(1600, 1200).write_to(&mut io::Cursor::new(&mut bmp), image::ImageFormat::Bmp).unwrap();
        let path = temp("no-memory-big.bmp", &bmp);
        for refuse in 1..=2 {
            let (result, refused) = crate::index::tests::refusing(refuse, || load_image(&path));
            assert!(refused);
            assert_eq!(result.unwrap_err(), NO_MEMORY);
        }
        assert!(load_image(&path).is_ok());
        fs::remove_file(path).unwrap();
    }

    /// Photos taken with the phone held upright were shown lying on their side: the camera
    /// stores them sideways and notes the rotation in the EXIF data.
    #[test]
    fn photos_are_turned_as_their_exif_orientation_says() {
        use image::ImageEncoder;
        // White on the left, black on the right; orientation 6 is "turn 90° clockwise to show".
        let photo = image::RgbImage::from_fn(64, 32, |x, _| image::Rgb([if x < 32 { 255 } else { 0 }; 3]));
        let exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut bytes);
        encoder.set_exif_metadata(exif).unwrap();
        encoder.write_image(&photo, 64, 32, image::ExtendedColorType::Rgb8).unwrap();
        let path = temp("exif-orientation.jpg", &bytes);

        let pixels = load_image(&path).unwrap();
        assert_eq!(pixels.resolution(), [32, 64]);
        assert!(pixels[(16, 4)].r() > 200, "the left side of the stored image is on top");
        assert!(pixels[(16, 60)].r() < 50);
        fs::remove_file(path).unwrap();
    }

    /// A small file can claim dimensions within the side limit whose pixels need far more memory
    /// than the budget: refused before anything of that size is allocated.
    #[test]
    fn images_over_the_memory_budget_are_not_decoded() {
        let mut bmp = Vec::new();
        image::RgbImage::new(1, 1).write_to(&mut io::Cursor::new(&mut bmp), image::ImageFormat::Bmp).unwrap();
        // Width and height in the BMP header: 16,000 × 16,000 pixels, 768 MB as RGB.
        bmp[18..22].copy_from_slice(&16_000u32.to_le_bytes());
        bmp[22..26].copy_from_slice(&16_000u32.to_le_bytes());
        let path = temp("over-budget.bmp", &bmp);
        let error = load_image(&path).unwrap_err();
        assert!(error.contains("Memory limit"), "{error}");
        fs::remove_file(path).unwrap();
    }

    /// Opening a FIFO with no writer blocks; the preview must refuse it instead of hanging.
    #[cfg(unix)]
    #[test]
    fn special_files_are_not_opened() {
        let dir = std::env::temp_dir().join(format!("anything-fifo-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["pipe", "pipe.png"] {
            let fifo = dir.join(name);
            assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
            let p = Preview::load(&fifo, false);
            assert!(matches!(&p.content, Content::Message(m) if m.starts_with("Not a regular file")));
            assert_eq!(p.not_editable.as_deref(), Some("not a regular file"));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_or_broken_images_are_not_decoded() {
        let broken = temp("broken.png", b"not really a png");
        assert!(matches!(Preview::load(&broken, false).content, Content::Message(m) if m.starts_with("Cannot show image")));
        // A PNG header claiming more pixels than the side limit is refused before decoding.
        let huge = temp("huge.png", &png(IMAGE_MAX_SIDE + 1, 1));
        assert!(matches!(Preview::load(&huge, false).content, Content::Message(m) if m.starts_with("Cannot show image")));
        fs::remove_file(broken).unwrap();
        fs::remove_file(huge).unwrap();
    }

    /// A decoder panic on a malformed image used to end the preview thread (or, with
    /// `panic = "abort"`, the app); it is now an error shown in the pane.
    #[test]
    fn image_decoder_panics_become_errors() {
        let result: Result<(), String> = catch_decoder_panic(|| panic!("malformed chunk"));
        assert_eq!(result.unwrap_err(), "the image decoder failed on this file");
        assert_eq!(catch_decoder_panic(|| Ok::<_, String>(7)), Ok(7));
    }

    /// MIN-01: a big folder keeps only `DIR_LIMIT` entries (still in display order) and the
    /// listing stops as soon as a newer preview is requested.
    #[test]
    fn folder_listing_is_bounded_and_cancellable() {
        let dir = std::env::temp_dir().join(format!("anything-preview-big-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Zed folder")).unwrap();
        for i in 0..DIR_LIMIT + 5 {
            fs::write(dir.join(format!("file {i:04}.txt")), b"").unwrap();
        }

        let p = Preview::load(&dir, true);
        let Content::Directory { entries, total } = p.content else { panic!("expected a folder listing") };
        assert_eq!(total, DIR_LIMIT + 6);
        assert_eq!(entries.len(), DIR_LIMIT);
        assert_eq!(entries[0], (true, "Zed folder".to_string()), "folders first");
        assert_eq!(entries[1].1, "file 0000.txt");
        assert_eq!(entries[DIR_LIMIT - 1].1, format!("file {:04}.txt", DIR_LIMIT - 2));

        let cancelled = Preview::load_cancellable(&dir, true, &|| true);
        assert!(matches!(cancelled.content, Content::Message(m) if m.contains("cancelled")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn background_previews_only_deliver_the_latest_selection() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let first = temp("first.txt", b"first preview");
        let last = temp("last.txt", b"last preview");
        let (ready_tx, ready_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        let first_result = AtomicBool::new(true);
        let mut loader = PreviewLoader::new(move || {
            ready_tx.send(()).unwrap();
            if first_result.swap(false, Ordering::Relaxed) {
                // Hold the worker while the UI changes selection, without timing races.
                let _ = release_rx.recv();
            }
        });
        loader.submit(first.clone(), false);
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        fs::write(&first, b"updated preview").unwrap();
        loader.submit(last.clone(), false);
        // Returning to the same path must still discard its older result.
        loader.submit(first.clone(), false);
        assert!(loader.poll().is_none());
        release_tx.send(()).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let preview = loader.poll().expect("latest preview");
        assert_eq!(preview.path, first);
        assert!(matches!(preview.content, Content::Text { text, .. } if text == "updated preview"));
        fs::remove_file(first).unwrap();
        fs::remove_file(last).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn offline_items_are_not_read_or_sent_to_image_loaders() {
        use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};

        let text = temp("offline.txt", b"local text");
        let image = temp("offline.png", &png(1, 1));
        let folder = text.parent().unwrap().join("offline-folder");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("child.txt"), b"child").unwrap();
        for (path, is_dir) in [(&text, false), (&image, false), (&folder, true)] {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let attributes = fs::metadata(path).unwrap().file_attributes();
            // SAFETY: NUL-terminated path to a disposable test fixture.
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes | FILE_ATTRIBUTE_OFFLINE) }, 0);
            let mut preview = Preview::load(path, is_dir);
            // Restore before assertions so a failed check doesn't leave an offline fixture.
            // SAFETY: same NUL-terminated path as above.
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes) }, 0);
            assert!(matches!(&preview.content, Content::Message(msg) if msg.contains("cloud download")));
            assert!(!preview.can_edit());
            assert!(preview.begin_edit().is_err());
        }
        assert!(matches!(Preview::load(&text, false).content, Content::Text { text, .. } if text == "local text"));
        assert!(matches!(Preview::load(&image, false).content, Content::Image(_)));
        assert!(matches!(Preview::load(&folder, true).content, Content::Directory { total: 1, .. }));
        fs::remove_file(text).unwrap();
        fs::remove_file(image).unwrap();
        fs::remove_dir_all(folder).unwrap();
    }

    /// Recall-on-open placeholders were opened and read, which downloads them. Only a sync
    /// provider can set the attribute, so the check is tested on attribute values.
    #[cfg(windows)]
    #[test]
    fn every_placeholder_attribute_skips_the_preview() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
        };
        for attribute in [FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS] {
            assert!(is_placeholder_attributes(attribute | FILE_ATTRIBUTE_ARCHIVE), "{attribute:#x}");
        }
        assert!(!is_placeholder_attributes(FILE_ATTRIBUTE_ARCHIVE));
    }
}
