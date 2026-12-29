# Architecture

| File | Responsibility |
| --- | --- |
| `src/main.rs` | Window setup (`eframe`) and app icon; dispatches `--mft-helper` to the helper |
| `src/renderer.rs` | Direct3D 12 in place of OpenGL on Windows without a graphics driver |
| `src/app.rs` | The UI: search box, results table, preview/editor, status bar, settings, keys |
| `src/index.rs` | `VolumeIndex` data model, builder, sort orders, folder sizes, disk cache |
| `src/index/patch.rs` | Live updates (Windows): applies reported file system changes to a `VolumeIndex` in place |
| `src/watch.rs` | Follows a drive's changes with `ReadDirectoryChangesW` (Windows, no admin) |
| `src/mft.rs` | NTFS master file table reader (administrator) |
| `src/mft_helper.rs` | The elevated helper process that runs `mft.rs` for the unelevated window, and its pipe protocol |
| `src/walk.rs` | Parallel directory walk (fallback, no admin) |
| `src/indexer.rs` | Drive discovery and background (re)indexing per drive |
| `src/memory.rs` | Running out of memory without ending the process: allocations that report it, and the global allocator with its reserve |
| `src/search.rs` | Query language, parallel filtering, cross-drive merge, background searcher |
| `src/quick_bar.rs` | The quick search bar: its window, its own searcher, launcher-style ranking of the hits |
| `src/hotkey.rs` | Hotkey parsing; the background thread with the global hotkey and the tray icon |
| `src/session_end.rs` | Holds up signing out and shutting down while the inline editor has unsaved changes: on Windows it subclasses the main window to answer `WM_QUERYENDSESSION`; on macOS it adds `applicationShouldTerminate:` to winit's application delegate, which also covers Quit in the Dock's menu |
| `src/preview.rs` | Preview content (bounded image decoding) and inline editing (encoding, line endings, conflicts, save backups and their cleanup) |
| `src/actions.rs` | Shell integration: open, reveal, properties and the external editor (resolved on `PATH` and launched on short-lived worker threads with COM initialised; the properties thread handles messages until its dialog closes) |
| `src/util.rs` | FILETIME and size formatting, local-time helpers, verbatim file-system paths (`fs_path`) and detection of names Win32 would rewrite (`win32_alias`) |

## Index layout

Each drive is one immutable `VolumeIndex`, shared through `Arc` and swapped atomically when a
re-index completes or, on Windows, when followed changes were applied to a copy (see Live
updates below). Entries are fixed-size structs (parent id, attributes, size, FILETIME, offsets
into two string arenas: original names and lowercased names). Entry 0 is the drive root; full
paths are rebuilt on demand by walking parent ids, so no path strings are stored. One function,
`fold_case`, lowercases stored names, the names live updates look up, query text and the quick
bar's ranking term, so they always agree; it writes every small sigma as `σ`, whatever its place
in the word, and composes characters (Unicode NFC), as names made on a Mac may hold `ü` as `u`
and a combining `¨`. With Match case, original names outside ASCII are composed while they are
compared; regular expressions see them unchanged. Names are shown and paths opened in their
original form.

Four sort orders (`by_name`, `by_path`, `by_size`, `by_date`) are precomputed with a parallel
merge sort when the index is built, one after another so a build never runs more sort threads
or merge buffers than one sort needs. The tables this takes are allocated fallibly: without memory
for a merge buffer an order is sorted in place, and without the others the scan fails and the
previous index stays. The tables a scan fills grow fallibly too: once an entry cannot be stored
they are freed, the folder scan's workers end, and the scan fails. Searching walks the order for
the requested column and keeps matching ids, so results come out already sorted and no per-query
sort is needed. The path order sorts by (rank of the parent folder, name). Folder ranks follow the
chain of names from the root, compared name by name (a folder before its subfolders). They are
computed without building paths, so the cost stays linear in depth; this matches full-path text
order except where one sibling's name is a prefix of another's (`a` and `a b`).

Folder sizes are the sum of all files below them, propagated up the parent chain after building.

## Indexing

- **MFT** (`mft.rs`) — opens `\\.\X:`, gets the geometry with `FSCTL_GET_NTFS_VOLUME_DATA`, decodes
  the data runs of `$MFT` from record 0, then reads the table in 4 MB chunks. Records are numbered
  by their byte position in `$MFT`, so a record split between two runs (clusters smaller than
  records) is put together from both. For each record it
  applies the update-sequence fixups (rejecting torn records) and parses `$STANDARD_INFORMATION`
  (mtime, attributes), `$FILE_NAME` (parent, name; Win32 names are preferred over DOS 8.3 names)
  and the unnamed `$DATA` attribute (size). Extension records are merged into their base record
  when the base reference's sequence number matches the base record's; an extension stored before
  its base is kept until the base is read.
  Windows hides the reparse point of cloud placeholders (tags `IO_REPARSE_TAG_CLOUD*`) from
  ordinary programs, along with the offline and sparse attributes. The records have them, so the
  reader checks the tag in `$REPARSE_POINT` and clears the same bits; live updates would otherwise
  see an indexed "link" turn into a folder and drop it. For folders whose reparse data is stored
  outside the record, the data's first cluster is read after the table.
  Only records reachable from the root (record 5) through valid parents are kept, which drops the
  NTFS metadata files and anything under `$Extend`. A parent reference is valid only when its
  sequence number matches the parent record's (the volume is read live, so a record can be reused
  meanwhile). Bad input fails closed and falls back to the
  walk:
  - geometry that is incomplete or inconsistent with the volume size;
  - more than 64 Mi records, or record state (about 56 bytes per record), names, hard links or
    the index's entry table and name arenas that cannot be allocated (the record state is freed
    before the index is sorted);
  - a data run that is empty, has a negative or overflowing LCN, or ends past the volume, or a
    sparse run longer than the volume;
  - runs that hold fewer records than `MftValidDataLength` implies, or a sparse run among those
    records (they would read as zeros and vanish with everything under them);
  - a root record (5) that was not read as a folder in use (for example a torn read of the live
    volume), since nothing would be reachable and the index would look empty but complete.

  When `$MFT` is fragmented enough, record 0 holds only the first piece of its run list, and an
  `$ATTRIBUTE_LIST` (resident or not) names every piece by starting VCN and the extension record
  holding it. A stored list is read only up to its declared size (at most 256 KiB, NTFS's own
  limit). Those records
  are read through the runs decoded so far, until the runs hold the whole table; cancelling the
  job stops this between pieces. A piece that is missing,
  starts at the wrong VCN (a gap or overlap), or lies in a record those runs do not reach also
  fails closed.

  Records shorter than the fixed header are skipped.
- **Walk** (`walk.rs`) — starts from the verbatim root `\\?\X:\`, so folders whose names end in a
  dot or a space are listed themselves (Win32 strips those characters from plain paths). Worker
  threads pull directories from a shared queue. Every entry gets its
  final id from an atomic counter, so subdirectories are queued with their id and a single
  collector thread fills the table without any path lookups. Junctions, symlinks and mount points
  are listed but not followed; they are counted for the status bar's hover text. On Windows a name
  that is not valid Unicode, or not one path component (`..\x`, `C:\`: NTFS allows them, and
  joined to a path they lead elsewhere), is stored as `?` (which no real file can be named), counted as skipped
  and, for a folder, not entered. On Linux and macOS, where `?` is an ordinary name, such an entry
  is left out and counted as skipped. On Windows the
  metadata comes from the directory listing itself. Entries reach
  the collector in batches of at most 4,096 through a bounded channel. Only workers send and only
  the collector receives, so a slow collector holds the workers back without any risk of
  deadlock. When the shared queue holds 4,096 folders, a worker keeps the folders it finds on its
  own stack and walks them depth-first. Cancellation is checked between entries, not only
  between folders. A scan during which the drive went away fails rather than returning the part
  it read.
- **Linux** — `fixed_drives` returns one volume, the file system root, with the id `/` in place
  of a drive letter. It is always walked from `/`; `/proc`, `/sys`, `/dev` and `/run` are listed
  but not entered, and symbolic links are not followed (their metadata is not followed either).
  Like junctions on Windows, those folders and all symbolic links count as not followed; where a
  link leads is not looked up, as that can hang on a network share that does not answer.
  A folder whose device and inode were already walked (a bind mount showing a folder inside
  itself) is not entered again and counts as not followed too.
  `util::SEP` and `util::volume_name` give paths without a drive prefix, separated by `/`, and
  `valid_name` only rejects `/` and NUL, since `\` and `:` are valid in Linux names. The MFT
  reader, its helper and the hotkey module are built and tested everywhere but only run on Windows.
- **macOS** — the same single `/` volume as Linux. `walk::PSEUDO_FOLDERS` skips `/System/Volumes`
  (its `Data` volume is firmlinked to `/Users`, `/Applications` and so on, so walking it would
  index every user file twice) and `/dev`. `actions` uses `/usr/bin/open` (and `open -R` to reveal),
  and the cache is under `~/Library/Caches/Anything`. `windows-sys` is a Windows-only dependency.
- **Local time** — on Windows `util` converts with the system time zone API; on Linux and macOS
  with the C library (`localtime_r`, `mktime` through `libc`, a dependency outside Windows only),
  so the Date Modified column and `dm:` dates follow `TZ` or `/etc/localtime`.
- **Indexer** (`indexer.rs`) — one thread per drive: load the cache and publish it, then rebuild
  if the cache is missing or too old (MFT for NTFS drives when the helper runs or the window
  itself is elevated, else walk, with walk as the fallback when the MFT read fails or panics),
  save the cache and publish again. Each drive has its own cancel flag. Progress is exposed through
  atomics that the status bar reads. Each job has a generation number; it updates the drive's
  status and sends an index only under the status lock and while its generation is the drive's
  current one, and the window takes a queued index only if its generation is still current, so
  neither a superseded job nor one whose drive was removed can replace a newer index or bring the
  drive back. On Windows the thread then stays on to follow the drive (below) until its job is
  cancelled. For F5, and when a drive is included again, a worker thread looks for the drives
  first, as a slow or faulty one can take seconds to answer; `App::logic` takes over what it found
  and starts the jobs. A drive whose volume serial changed is dropped and indexed as a new one.
- **Live updates** (Windows only: `watch.rs`, `index/patch.rs`) — the job starts a watcher before
  it loads or builds the index, and `Watcher::start` returns only once the first read is armed,
  so changes made meanwhile are queued, not missed. The watcher thread keeps an overlapped
  `ReadDirectoryChangesW` on the verbatim drive root (whole subtree, 512 KiB buffer) and waits on
  it in 250 ms steps so it can stop. A failed wait (anything but done or timed out) cancels the
  read and reports the failure. Whether a read has finished with its buffer is asked of the
  request itself (`GetOverlappedResult` without waiting, until it is no longer incomplete), not
  of its event, so the buffer is never freed under a pending read. The `OVERLAPPED` and the
  buffer live on the heap and are reached only through raw pointers, as Windows writes to them
  while a read is outstanding. A read that ends in any other error, a cancelled one included,
  and a watcher thread that ended without a word (its channel disconnected) count as failures
  too. Each buffer becomes a list of changes: a path to check,
  or a rename (old and new name paired). 8.3 short names are turned into long names with
  `GetLongPathNameW`. Batches are queued without ever blocking, up to 8 MiB; beyond
  that, and when the buffer overflowed (`ERROR_NOTIFY_ENUM_DIR`, or zero bytes), the watcher sets
  a shared overflow flag that the job checks every 250 ms, so lost changes are noticed even if
  the drive then goes quiet. While a scan runs, a second thread keeps taking the queued changes.
  The job collects them (a path already waiting is not queued twice, up to 16 MiB; more count as
  lost) and applies them at most once a second, waiting twenty times as long as the last batch
  took (up to 30 s), so a busy drive costs a few percent of a core at most.
  The folder scan reads folders by path, so one renamed before its turn is empty in its index:
  every item renamed while a folder scan ran is read from the disk again.
  - **Reconciling.** A change only names a path. `VolumeIndex::apply` compares the index with the
    disk at that path now, so late, repeated or reordered changes are harmless. An item that
    exists but is not in the index is added, a new folder with everything below it (listed like
    the walk, links not entered). A folder reported as new where the index already has one is read
    again: it may be another folder moved to the place of a deleted one, and Windows reports a
    move between folders as a removal and an addition of the folder alone. One that is gone is
    removed, a folder with its subtree. Windows may report an item by its 8.3 name, and for one
    that is gone nothing tells the long name: the folder it was in is then listed, and what is no
    longer there removed. One that
    exists is updated (attributes, size, time, and the name's case). A path whose folder is gone
    too is held back (`Deferred`, kept from batch to batch): a rename of that folder, in this
    batch or a later one, checks it again at the new place, and a deletion of the folder removes
    it anyway. One still waiting two batches later, while the index still has its folder, asks
    for a rescan. A rename keeps the entry and moves it (and so its subtree), replacing an item
    already at the new path; when the index lacks the destination folder, that folder is added
    first and the copy of the moved item it lists is replaced. When a folder stands at a moved
    folder's old path again, a change below that path checked since (in this batch or an earlier
    one) may have found the new folder and dropped an item that moved along, so the moved folder
    is read again from the disk. A rename that cannot be followed (the item moved on, A → B → C)
    whose old path holds a folder again reads that folder from the disk too, as what the index
    has below it belongs to the moved one. An item that cannot be checked (no access) is left as
    it is, and so are the contents of a folder that cannot be listed. Names that are not valid
    Unicode are not followed: an item renamed to one is removed, one renamed from one added.
  - **Lookups.** Paths are resolved component by component from the root by binary search in
    `by_name`, which orders equal names by parent id, so a lookup costs `O(log n)` however many
    items share a name (`index.js`, `.git`). An item is found by its exact name first; when only
    the case differs, the folder is listed to see whether it holds both (a case-sensitive one can).
    Entries a batch adds, renames or moves are found
    through a small map; the name and parent they are still listed under are remembered until
    the batch merges them back in.
  - **Sort orders.** Entries keep their ids; new ones are appended, removed ones become unused
    slots. Folder sizes are adjusted up the parent chain. Each order then drops the changed and
    removed entries and merges the changed ones back in by binary search, a pass over the order
    rather than a sort. The path order compares two entries by the chains of folder names above
    them, which orders them like the folder ranks without computing those, because folders keep
    their relative order. When a folder was renamed or moved (its whole subtree moves), or more
    than 10,000 entries changed, the path order is sorted again instead. Once unused slots or
    dead names make up half of the index, it is rebuilt without them.
  - **Copies.** The window holds the published index, so changes go to another copy (`Copies`):
    one nothing else holds any more, which first replays the batches it missed. Only when the
    window holds every copy is a new one made, up to four (the window holds at most three: the
    newest, the one its results show and the quick search bar's); after that changes wait. So a
    busy drive is not copied for every batch. A copy is published like a scanned index when the
    batch changed it, or when it is not the published copy and replayed batches: a change undone
    since reads the same to both, yet the published copy still shows it. The window searches it
    again when it is visible, and the selection is restored by path. While the window is hidden
    or minimized, searches wait until it is shown. The replayed batches are kept for the copy
    furthest behind; a copy that missed more than 64 batches, or batches of more than 32 MiB, is
    let go.
  - **Low memory.** The tables a patch takes, and a new copy, are allocated fallibly. Without
    memory for a copy the changes wait. When it runs out during a patch, that copy is half-changed
    and dropped, and its batch goes back to the waiting changes, to be tried again after 30 s,
    doubling up to 10 minutes; the published copy is never touched. If no copy is left, the drive
    is scanned again like after a failed re-index.
  - **Saving and recovery.** A patched index is saved to the cache 30 minutes per million entries
    after its first unsaved change (10 minutes to 6 hours), as each save rewrites the whole cache;
    a batch that holds only changes to the cache folder itself does not count as one. The index's
    build time stays that of the scan, so the cache age still decides when the drive is
    scanned again at startup. Lost changes (an overflow, an index that ran out of ids or name
    space, or a held-back change whose folder change never came) mark the drive as behind until a
    rescan succeeds: the first is at least five minutes, or three times the last scan's time,
    after the last scan, and each failed one doubles the wait, up to an hour. A failed re-index
    asked for by the user is tried again on the same schedule, and so is the refresh of a cached
    index at startup. A drive that has no index at all, because it could not be read (locked, for
    example), is looked for like one whose watcher failed, and scanned once it can be. When the watcher
    fails (the drive was unplugged, locked or dismounted), it is started again after 30 s,
    doubling up to 10 minutes, and the drive is scanned again once it runs. The watcher also ends
    when the user removes the drive safely (`CM_Register_Notification`), as Windows refuses that
    while its handle on the drive is open. While no watcher
    runs, no change is applied. Before it starts again, the drive's volume serial is read; while
    it cannot be read, the watcher is not started. When another disk now has the letter, the job
    hands the drive to a new job under a new generation, with the new disk's details and no
    index, which indexes it like a new drive, and tells the window (`IndexEvent::Replaced`,
    generation-checked like an index; the drive's serial is also read when a job starts and when
    its scan has ended): the window takes the new disk's details for later
    re-indexes and drops the old disk's index from the search at once. Nothing of the old disk's
    index or changes is kept.
- **NTFS helper** (`mft_helper.rs`) — the window never needs administrator rights.
  - **Start.** *Fast NTFS indexing* creates a named pipe with a random name, single instance
    (`FILE_FLAG_FIRST_PIPE_INSTANCE`) and local only, then starts `Anything.exe --mft-helper
    <pipe>` with the `runas` verb.
  - **Connect.** The helper accepts only Anything's pipe names. It opens the pipe with
    `SECURITY_IDENTIFICATION`, so whoever serves the pipe cannot impersonate its elevated token,
    and exits unless the pipe's server (`GetNamedPipeServerProcessId`) is the process whose id is
    in the pipe's name.
    The window checks the client's process id (`GetNamedPipeClientProcessId`) against the
    helper it started; any other client is disconnected and the window keeps waiting. Both sides
    wait up to the same 60 seconds: the helper retries a busy pipe as long as the window waits.
  - **Serve.** It answers one request at a time ("index drive X") with progress messages and
    the index in the cache format, or with an error, also when the index is over the 4 GiB the
    window accepts (that drive then gets the folder scan and the helper stays in use). It writes
    no files, reads no settings, starts nothing, and exits when the pipe closes. A progress
    message that cannot be sent cancels the read in progress. So does a `C` from the window,
    which it sends after the next progress message once the drive's job is cancelled
    (superseded); the helper checks for it with `PeekNamedPipe` between progress messages,
    answers with an error (also instead of an index finished meanwhile), and skips a `C` that
    arrives after its reply.
  - **Check.** The window parses what it receives with `VolumeIndex::from_bytes`, which applies
    every check a cache file gets. Without the memory for an index, it skips the message, so the
    helper stays in use, and that drive gets the folder scan. One request is served at a time, so
    NTFS drives are read one after another. A request that hears nothing from the helper for two
    minutes (progress arrives every 150 ms) is aborted with `CancelIoEx` and the helper is no
    longer used. The same happens when the progress stays the same for two minutes during the read
    (a stuck drive), but not after it: the progress reaches the total only when nothing is left to
    read, and building the index may
    take as long as it needs. Time the computer sleeps does not count towards either timeout.
    A cancelled job also stops between the stages of the build.

## Cache format

`%LOCALAPPDATA%\Anything\index\<letter>.idx` (on Linux `$XDG_CACHE_HOME/anything/index/root.idx`,
by default under `~/.cache`; on macOS `~/Library/Caches/Anything/index/root.idx`), little-endian:
magic and version, drive letter (`/` on Linux and macOS), volume id (the volume serial number;
on Linux and macOS the root's device number), source, build time, both name arenas, the entry
table and the four sort orders. A cache whose volume id differs from the drive's (another disk
that now has the letter) is not loaded, and does not count as a newer snapshot when saving.
Version 4 orders equal names in `by_name` by parent id, and version 5 holds lowercased names as
`fold_case` makes them; a cache of an earlier version is not loaded, so the drive is indexed
again once.

Each save writes and syncs its own staging file, `<letter>.<pid>-<n>.tmp`, created exclusively so
concurrent saves never share one, and renames it into place, so readers always see a whole
snapshot. The rename is skipped in two cases: the indexing job was superseded (checked under a
process-wide lock, together with the rename), or the cache already holds a snapshot built later,
for example by another Anything instance, of the same volume. The newest snapshot wins. Staging files more than an
hour old are leftovers from a crash and are deleted.

Loading reads at most 4 GiB and checks everything
before the index is used:
- the drive letter matches the drive being loaded;
- the source byte and build timestamp are valid;
- the cache holds at most 64 Mi entries (the NTFS reader's record limit), so a crafted count
  cannot make loading allocate many times the file's size;
- every name range lies inside its arena on character boundaries, and every linked entry's name
  and lowercased name are one path component (not empty, `.` or `..`, no `\`, `/`, `:` or NUL;
  the NTFS reader and the folder scan store `?` for names that are not);
- parent ids are in range, entry 0 is a root folder, and every entry with a parent reaches
  the root through its parent links (no loops, no unused slot along the way), so full paths are
  always rebuilt completely, at any depth;
- each sort order lists every entry with a parent exactly once, and is sorted exactly as a
  rebuild would sort it (the path check recomputes the folder ranks, which sorts only the folders);
- no bytes are left over.

The file's bytes are freed before the tree and order checks, which build tables of their own.
A cache that fails any check, or that there is not enough memory for, is ignored and rebuilt; a
malformed cache never causes a panic.

## Searching

`Query::parse` turns the text into clauses (AND), each with alternatives (OR, from `a|b`) and an
optional negation. A clause is a substring test (`memchr::memmem` on the lowercased name arena),
a wildcard (turned into an anchored regex over the same lowercased names, or the original ones with
Match case), a regex, an extension, type, size or date test. Full paths are only built
for path terms, once per entry, in a per-thread scratch buffer. The buffer keeps the folder chain
of the last path and only adds or drops the names that differ, so a query with path terms is
filtered in path order (where consecutive paths share most of their folders) and its hits are
then taken in the requested order. That keeps path queries linear however deep the folders.

Queries over more than 50,000 entries in all are cut into parts of each drive's sort order, and
one set of worker threads (as many as the CPU runs at once, at most 32) works through the parts
of every drive; smaller queries are filtered on the searcher's own thread. Each part's matches are
kept as hits, and a drive's first part becomes its result list, so only further parts are copied.
Per-drive results are then merged by the sort key, each half of the drives merged on its own
thread while the thread budget lasts, so the merge also runs no more threads than the CPU at
once (path order just concatenates drives in letter order).

The `Searcher` runs on a background thread. Every keystroke submits a request with a new
generation number; running searches check it periodically and abandon stale work, and only the
newest result is shown. Each response carries the `Index` snapshot its hits refer to, so the UI
never mixes ids from different snapshots. The unfiltered lists of the last two sort orders used
are cached per snapshot, so clearing the query is instant. A panic while answering a request (in
a filter worker, the merge or the ranker) is caught on the searcher's thread and answered with an
error for that generation; the thread keeps serving later requests. So is a search whose hits there
is no memory for, after another try without the cached lists. If the thread is gone anyway,
`submit` answers with an error itself, so the UI never waits for a result that cannot come.

## UI

`egui`/`eframe` (OpenGL backend; on Windows, Direct3D 12 when no window opens with OpenGL, which
needs a graphics driver). Without a driver the processor draws the frames, slower than `egui` can
ask for them, so `renderer::finish_frame` waits for each before the next. The results table
(`egui_extras::TableBuilder`) only lays out visible rows, so millions of results scroll smoothly.
Selection is remembered by path and restored
when new results or a new index arrive: a request carries the selected item, and the searcher finds
its row, as looking through millions of results would hold up the UI thread. If the selection has
changed meanwhile, the results go back to the searcher for the new item before they are shown.
Release builds use the Windows GUI subsystem (no console).

The preview thread decodes images and text with libraries that end the process when an allocation
fails, so it first asks for the most memory that can take (`memory::has_room`). Without it, the pane
shows a message.

The small allocations everywhere else, most of them in `egui` and the standard library, cannot
report a failure either. The global allocator (`memory::Reserve`) therefore keeps 32 MB aside. When
an allocation of up to 4 MiB fails, it frees that reserve and tries again, then every 100 ms for ten
seconds, while the scan or search that used up the memory fails and frees its own; only then does
the process end. Bigger allocations fail at once on other threads, as the code of the big tables
handles that, but get the same treatment on the UI thread and while an image is decoded
(`memory::patiently`). `App::logic` sets the reserve aside again once there is memory for it; until
then the status bar shows "Low memory". On Windows a stack that cannot grow ends the process as
well, so `build.rs` has the linker commit the first 256 KiB of every thread's stack, and the UI
thread commits 1 MiB when it starts.

## Quick search and running in the background

While the main window is hidden, `eframe` runs no UI for it, only `App::logic`, and only when a
repaint is requested. So everything that has to continue then (closing, the index snapshots, polling
the background thread) lives in `logic`, and these two parts work without the window:

- **Background thread** (`hotkey.rs`) — owns a hidden top-level window with the `RegisterHotKey`
  hotkey and the tray icon, and runs its message loop. On the hotkey it places the bar and queues
  showing it, so the bar appears without waiting for the throttled repaint of a hidden main window.
  The bar then takes the foreground from its own thread once it is visible: the process that
  receives a hotkey may do that, but a window that is not shown yet cannot take keystrokes. The
  window class also identifies a running instance, which a second start asks to show its window
  before exiting. That request and Explorer's `TaskbarCreated` (which adds the icon again) are
  allowed through the message filter, so both reach an elevated instance. Since any program can
  register that class name, a window only counts if its process runs the same executable
  (`QueryFullProcessImageNameW`, compared without case).
  The window appears only once the instance has started up, so `main` first takes the mutex
  `Local\Anything-<hash of the executable's path>` and keeps it until the process ends. While
  another instance has it, a second start looks for the window for up to 3 seconds. If none
  appears (quick search is off there), it starts normally; if the mutex is freed (that instance
  was exiting), it takes over at once.
- **Bar** (`quick_bar.rs`) — a *deferred* viewport, which renders on its own; an immediate one only
  renders inside its parent's pass, which does not run for a hidden window. Its state is therefore
  behind a mutex, and it has its own `Searcher`. The main window passes it each new index snapshot.
  Showing and hiding use Win32 calls rather than viewport commands, so that winit's idea of the
  window stays consistent. Hiding happens on the bar's own thread (the hotkey thread only signals),
  because only then does Windows return the foreground to the previous window. It is queued with
  `ShowWindowAsync` all the same, because the bar holds its state's lock while its UI runs.

Calls the hotkey thread makes on the bar are asynchronous (`ShowWindowAsync`, `SWP_ASYNCWINDOWPOS`),
because the main thread owns that window and a synchronous call would wait for it. Since the
window's visibility lags behind these calls, the hotkey toggles whether the bar is meant to be
open, kept in `BarSignals`, instead of reading it. `WM_CLOSE` to the hidden window comes from
outside (`taskkill` sends it to every top-level window), so it means "exit" and goes through the
usual unsaved-edits question; the app stops the thread with a private message instead. That message
carries a random per-thread cookie in `wparam` and is ignored without it: the window class is
fixed, so any program could find the window and post the message.

Dropping `Background` does not wait for the thread, since the UI would freeze meanwhile: it only
posts the stop message, and skips even that once the window is gone, as its handle may belong to
another window by then. The next `Background`'s thread waits instead (up to a second, off the UI
thread) until the old one has unregistered the hotkey, before registering it, so turning quick
search off and on again does not find the hotkey taken. `main` waits the same way for the last
thread to remove its tray icon, after the window has closed.

Key presses are read before the text box takes the frame's typing but run after it (`read_keys`,
then `run`), so a key pressed in the same frame as a character sees the new query. A click on a row
goes through `run` too. Open, Show in folder and Copy path are ignored while the rows answer an
older query than the one typed (`answered`); a query error clears them. A search that repeats the
query on a newer index snapshot does not block them, and its results keep the selected item by full
path. The main window tells the two apart the same way.

Ranking runs on the bar searcher's thread. It looks at no more than the first 500,000 hits and keeps
the best few, comparing how the name matches the first plain search term or quoted phrase, then
programs and shortcuts, visibility, name length and depth.
