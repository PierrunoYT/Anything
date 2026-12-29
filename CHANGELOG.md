# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- Windows: Anything did not start, without any message, on systems without a graphics driver, such as
  many virtual machines. It now draws its window with Direct3D 12 there, and says so if no window can
  be opened at all.
- Windows: "Safely remove" failed for external drives while Anything followed their changes. It now
  lets go of a drive that is being removed.
- Windows: a folder renamed while its drive was scanned could be missing its contents in the results
  until the next full scan.
- Windows: a deleted or renamed file could stay in the results when a program had used its short
  name (`LONGNA~1.TXT`).
- Windows: scripts and programs opened from Anything started in Anything's own folder instead of
  theirs, so a script with relative paths worked on the wrong files.
- Fast NTFS indexing: a folder Anything cannot list lost its contents in the results when a change to
  the folder was reported.
- Windows: in a case-sensitive folder, a change in a new folder `src` could change, add or remove
  files of the `Src` next to it in the results.
- Windows: when the re-index of an outdated index failed at startup, it was not tried again, and
  what had changed while Anything was closed stayed missing.
- Windows: renaming a file to a name that is not valid Unicode could replace another file in the
  results.
- Linux: the packages did not ask for `libxkbcommon-x11`, without which Anything ends right after it
  starts in an X11 session. They now depend on it.
- Windows: a drive that could not be read at startup (locked, for example) was not looked at again
  until F5. It is now indexed once it can be read.
- Windows: a disk that took another one's drive letter just before it was indexed was remembered as
  the old disk.
- Windows: searching for a drive, as in `d:` or `d: report`, found nothing without a `\` after it.
- Fast NTFS indexing: a re-index replaced by a newer one just before it finished still sent its
  whole index, which held up the newer one.
- Windows: after another disk took a drive letter, the drive's hover text still showed warnings and
  numbers of the old disk.
- Fast NTFS indexing: a file deleted in a folder you have no access to (as Windows services do all
  the time) made Anything read the whole drive again, as often as every five minutes, and stayed in
  the results until then. It is now removed right away.
- An index counted as made when its scan ended rather than when it started, so a slow scan could
  replace the cache of a newer one.
- Windows: saving the index cache counted as a change to the drive, so it was saved over and over
  although nothing else had changed.
- Quick search: a click could open another file when a live update moved the results while the mouse
  button was down.
- Windows: while Anything was hidden in the notification area, it went on searching at every change
  on a drive, and messages meant for the window ran out unseen.
- The first character typed in the inline editor right before the window closed was lost without a
  question.
- Windows installer: updating while the inline editor had unsaved changes closed Anything anyway and
  lost them. The installer now leaves it running and says that it could not be closed.
- Editing a file that another program had changed since it was selected started from the old text and
  ended in a conflict. The file is now read again when editing starts.
- **Reload from disk** dropped your changes before the file was read, so they were lost when it could
  not be. It is no longer offered for a deleted file.
- Fast NTFS indexing: files in folders whose names Windows cannot use (other systems can write
  `a:b`) were listed with paths that lead nowhere. They are left out, as in a folder scan.
- `Shift` with the arrow or page keys in the preview text selected another file instead of text.
- Windows: when **Overwrite** created a deleted file again and another program renamed it meanwhile,
  the save was reported as done.
- Linux and macOS: a private file that **Overwrite** created again after it was deleted could be read
  by other users. It now keeps its permissions.
- Development: `python tools/daytona/ci.py` without a platform failed on Python 3.12 and older.
- `size:` limits with a fraction were off by one byte, as in `size:<1.1kb`.
- Selecting a large image while the computer was almost out of memory could end Anything.
- Linux and macOS: a symbolic link into a network share that does not answer could hold up the scan
  for good. Links are no longer followed to see where they lead.
- `??` in a wildcard search matched the single letter `İ`.

### Changed

- Development: CI runs on instabox machines, and also starts the app on Windows, Linux and macOS and
  uses it. `.github/windows.sh` runs the Windows checks from any computer.

### Security

- Linux: updated `zbus`, which connects Anything to accessibility tools. A malformed message could cut
  it off from them ([RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724)).

## [0.2.0] - 2026-12-23

### Added

- Live index updates on Windows. Anything follows each drive's changes with
  `ReadDirectoryChangesW`, whether the index came from the master file table or a folder scan,
  and without administrator rights. Files and folders that are created, deleted, renamed, moved
  or modified show up without a re-index, usually a second or two after they change; on a drive
  that changes all the time, updates wait longer, up to 30 seconds, so keeping up takes only a
  few percent of a core. The updated index is written to the cache ten minutes after a change on
  smaller drives and less often on drives with millions of files. A drive whose notifications
  overflowed is re-indexed in the background until a re-index succeeds, and a drive that cannot
  be watched (unplugged, locked or dismounted) is watched again as soon as possible; another disk
  that took its letter meanwhile replaces the old one in the results and is indexed as a new
  drive. The drive's hover text says whether changes are followed. While the window is hidden or
  minimized, the open search runs again only when it is shown.

### Changed

- The index cache format changed (equal names are now ordered by folder, and lowercase names are
  stored in a new form), so the first start after updating indexes every drive again.

### Fixed

- A drive whose changes held thousands of renames along with thousands of changes below deleted
  folders stopped updating for minutes, as each rename looked through every waiting change.
- A folder deleted and replaced by another one within a second or so (as build tools do with their
  output folder) showed up empty, or with the old folder's files, until the next re-index. The new
  folder's contents are now read.
- In a case-sensitive folder (WSL and some developer tools make them), a change to `makefile`
  overwrote, renamed or removed the `Makefile` next to it in the index. Such items are now told
  apart.
- Unplugging or locking a drive during a folder scan replaced its complete index, and the cached
  one, by the part read so far. Such a scan now fails and the previous index stays.
- Files and folders whose names start with a dot are shown dimmed on Linux and macOS, as hidden
  items are on Windows.
- A drive stayed on "indexing" for good when the system refused to start another thread while its
  index was sorted. The sorting now goes on with the threads there are.
- When a manual re-index failed on Windows, the drive's changes were no longer followed until it
  was re-indexed by hand. The scan is now tried again, first after five minutes, and the drive
  followed again once it succeeds.
- Fast NTFS indexing: OneDrive, Dropbox and other cloud folders no longer disappear from the
  results, with everything in them, once something changes in them. The master file table marks
  them like links, a mark Windows hides from programs, so live updates took them for replaced.
- Fast NTFS indexing: a damaged or crafted drive whose master file table claims an endless list
  of fragments no longer keeps the reader busy with no way to cancel it, or uses up the memory.
  Longer lists than NTFS allows are rejected, and reading stops when the job is cancelled or
  the whole table is found.
- Fast NTFS indexing: when the memory runs out while the index is put together, the drive is
  indexed with the folder scan instead of the program or its helper crashing. The data read from
  the drive is also freed before the index is sorted, which lowers the peak memory use.
- Running out of memory while a finished scan is sorted no longer ends Anything or its NTFS
  helper. The sorting makes do with less memory where it can; otherwise the drive's scan fails
  with a message and its previous index stays.
- Running out of memory while a folder scan collects the files it finds no longer ends Anything.
  The scan stops with a message, and the drive's previous index stays.
- Running out of memory while a drive's changes are applied to its index no longer ends Anything.
  The changes wait and are applied once enough memory is free.
- Running out of memory while a saved index is loaded, or one from the NTFS helper is received, no
  longer ends Anything. The drive is scanned instead, and fast indexing stays on.
- Running out of memory for the results of a search no longer ends Anything. The search shows an
  error, the results before it stay, and later searches work as soon as there is memory again.
- Selecting an image or a text file without enough memory to show it no longer ends Anything. The
  preview pane says so instead.
- When the computer is almost out of memory, Anything no longer ends as soon as any small part of it
  asks for more. It keeps 32 MB aside for that, then waits up to ten seconds for memory to be freed,
  and shows "Low memory" in the status bar meanwhile.
- Windows: without any memory left, Anything could still end with a "stack overflow", as Windows
  gets the memory of a thread's stack only when it is used. Threads now have it from the start.
- When the system refused to start another thread, as it does without memory, a drive could stay on
  "indexing" for good, or the NTFS helper ended. The drive is now scanned without that thread, or
  with the folder scan.
- Fast NTFS indexing: a drive whose index is over 4 GiB no longer turns fast indexing off for
  every drive; only that drive is indexed with the folder scan.
- Fast NTFS indexing: on a slow computer with a very large drive, putting the index together
  for more than two minutes no longer counts as a stuck drive, which turned fast indexing off
  just before the index was done. Cancelling a drive now also works in that phase.
- Fast NTFS indexing: putting the computer to sleep while a drive is being read no longer turns
  fast indexing off. The time asleep counted as silence from the helper.
- The notification area icon shows its name when the pointer rests on it; no tooltip appeared.
- When Anything runs as administrator, its notification area icon comes back after Explorer
  restarts. Windows withheld Explorer's announcement, so the icon was gone and a hidden Anything
  could only be reached with the hotkey or by starting it again.
- Quick search bar: it opens centered on a monitor with a different scale than the one it was last
  on. It was placed by its old size and then resized, so it appeared off center.
- Starting Anything twice in quick succession on Windows (such as with a double click too many)
  opens it once. The second start did not notice an instance that was still starting, so both
  loaded every index, and only one of them got the hotkey.
- Windows: opening a folder or a file without an extension (`Invoices`) could start a program of
  the same name beside it (`Invoices.exe`). Open and Properties now always act on the selected
  item itself.
- Linux: the `.deb` and `.rpm` packages needed glibc 2.43, so they did not install on Debian 13,
  Ubuntu 24.04 or Fedora 43. They are now built on Ubuntu 22.04 and need glibc 2.35 or newer
  (Ubuntu 22.04, Debian 12, Fedora 36, openSUSE Leap 15.6 or later). The release stops if the
  program ever needs a newer one.
- Windows: the installed app did not start on computers without the Visual C++ runtime
  (`VCRUNTIME140.dll` was not found). The release no longer needs it.
- Preview: photos taken with a phone or camera held upright were shown lying on their side. The
  preview now follows the orientation stored in the photo (EXIF).
- macOS: saving a file on a network share (SMB) reported a failure although the text was written,
  and left a backup copy behind. Such saves now succeed.
- macOS: selecting a file or folder that is only in the cloud (iCloud Drive and similar) downloaded
  it for the preview. It is now left alone, with a note in the preview pane, as on Windows.
- openSUSE: the `.rpm` package required a package named `libxkbcommon`, which openSUSE does not
  have, so it could not be installed. It now requires the library itself, whatever the package is
  called.
- Development: `tools/daytona/ci.py` left a sandbox running when it did not start in time. It is
  now deleted, and a sandbox that cannot be deleted is named.
- Development: `tools/daytona/ci.py` failed at the first dropped connection to a sandbox, because
  it waited for the wrong kind of error, and asked again without end or pause when a check was
  killed. It now reconnects every 5 seconds, gives up after 24 attempts in a row, and reports a
  killed check as failed.
- Development: stopping `tools/daytona/ci.py` with Ctrl+C left its sandboxes running. They are now
  deleted (or kept, with `--keep`), also one that is still being created, and on Windows Ctrl+C
  takes effect at once instead of when the checks are done.
- Development: a comment in the CI workflow said the dependency policy covers Windows only; it
  covers Windows, Linux and macOS.
- Development: running the release workflow by hand on a tag published a release. A manual run now
  only builds the installers, as documented.
- Development: a pre-release version such as `1.0.0-rc.1` would have been published as the latest
  release. It is now marked as a pre-release.
- Development: the `.rpm` package of a pre-release had a version RPM does not allow
  (`1.0.0-rc.1`). It is now `1.0.0~rc.1`, which counts as older than `1.0.0`.
- Wildcards work with every letter: `*übung*` finds `ÜBUNG.txt`, and `?` stands for one character
  such as `é`, where only ASCII letters matched before. `[ ]` and `{ }` are ordinary characters
  in a wildcard term, so `foo[1]*` finds `foo[1].txt`, `*[1080p]*` no longer finds every name
  with one of those characters, and `*{abc*` is not an error.
- Only the text inside quotes is literal: `"foo bar"|"baz qux"` finds either name and
  `*"my report"*.pdf` uses its wildcards, where one quoted part used to turn the whole term into
  text. After `path:`, quoted `|`, `*` and `?` are now literal text too.
- Greek names ending in a sigma are found: `ΟΔΟΣ` and `οδος` find `ΟΔΟΣ.txt`, and `ΣΥΜΒΑΣ` finds
  `ΣΥΜΒΑΣΗ.pdf`. The final form `ς` and `σ` now count as the same letter unless Match case is on.
- Files whose names store an accented letter as two characters, as names made on a Mac often do,
  are found by typing the letter: `übung` missed such a file before. Names are still shown, and
  files opened, exactly as they are on the disk.
- Quick search and the main window: files changing on a drive while results were open could make
  `Enter`, `Ctrl+Enter` or `Ctrl+Shift+C` act on the wrong item or do nothing. The updated
  results reset the quick search selection to the first row, and a key pressed during the update
  was dropped. The selection now stays on its item, and the keys work during an update.
- The context menu of a result, and a double-click, could act on another file when a live update
  moved the rows meanwhile. A menu command now always goes to the item the menu was opened on,
  or says that it is no longer in the results, and a double-click opens an item only if both
  clicks were on it.
- Signing out of Windows or shutting it down discarded unsaved changes in the inline editor
  without asking. Anything now holds it up, shows its window (also from the notification area)
  and asks whether to save them.
- macOS: `Cmd+Q` quit without asking about unsaved changes in the inline editor. It now asks,
  like closing the window. The system menu that quit the app directly is gone, and `Cmd+H` with
  it.
- macOS: **Quit** in the Dock's menu, logging out and shutting down discarded unsaved changes in the
  inline editor without asking. They are now held up while Anything asks whether to save them.
- The `ANYTHING_EDITOR`, `VISUAL` and `EDITOR` environment variables were ignored after the first
  run, because the default editor was saved as if it had been chosen. Only an editor set in
  Settings is saved now. An editor taken from one of these variables by 0.1.0 still counts as
  chosen; clear the field in Settings to follow the variables again.
- When another disk had taken a drive's letter, F5 kept the old disk's files in the results until
  the new one was indexed, or for good if that failed, and including the drive again in Settings
  indexed it as the old disk. The old disk's files now go at once, and the new disk is indexed as
  a new drive.
- `Esc` in the inline editor also cleared the search, and in a field of Settings also closed
  Settings; now it only leaves the field. With a menu open, `Esc` cleared the search as well, and
  `Enter` and the arrow keys acted on the results instead of the menu.
- `Alt+F4` also counted as `F4` and started editing the selected file while the window closed.
  In the main window and in quick search, the keys that work on their own (`F1`, `F2`, `F4`,
  `F5`, `Esc`, `Tab`, `Enter`, the arrows and `PgUp`/`PgDn`) no longer react while `Alt` is held.
  `Alt+Enter` still shows the properties.
- `Enter` opened the first result when the selected file had just been deleted, renamed or moved.
  It now opens nothing and says that the item is no longer in the results; select another one or
  change the query to go on.
- Messages in the status bar that came while the window was hidden or minimized, such as why
  quick search could not open a file, had expired by the time it was shown. Their six seconds now
  start when the window shows them.
- **Reload from disk** for an edited file that was no longer in the results emptied the preview
  pane. The pane now shows the reloaded file.
- With a file selected and millions of results sorted by path, size or date, the window stuttered
  each time the results were updated, while it looked for the selected file among them. That now
  happens in the background.
- F5 froze the window while a slow drive (a disk that has to spin up, or a faulty one) answered.
  Drives are now looked for in the background, also when a drive is included again in Settings;
  pressing F5 again meanwhile does nothing more.

### Security

- A folder scan on Windows entered folders with names such as `..\x`, `C:\` or `\\host\share`,
  which a prepared NTFS drive can hold: it could run for ever, list another drive or connect to
  a server. Such folders are now listed as `?`, counted as skipped and not entered.
- Fast NTFS indexing: the elevated helper now checks that the pipe it connects to belongs to the
  Anything window that started it, and exits otherwise. It trusted any program that served a
  pipe with a fitting name, and would have sent it the names of all files on a drive.
- The Windows installer now installs for all users (in `Program Files`) by default; installing only
  for you is still offered. In a per-user install, any program you run could replace
  `Anything.exe`, which Fast NTFS indexing then started with administrator rights. Existing
  per-user installs are updated in place, as before: to use Fast NTFS indexing safely, uninstall
  Anything and install it again for all users.
- Linux and macOS: other users of the computer could read the backup copy Anything makes of a file
  while saving it, even when the file itself was private. New backup copies and Anything's own
  new folders are now accessible to your user only.
- Linux and macOS: the folder 0.1.0 created for its indexes and backup copies stayed readable by
  other users of the computer. It is made accessible to your user only when Anything starts.

## [0.1.0] - 2026-12-20

### Added

- Development: `tools/daytona/ci.py` runs CI's Linux and macOS checks on the local working tree
  in Daytona sandboxes, so platform-specific failures show up before pushing.
- Installers: a Windows setup (Inno Setup; per-user by default, Start menu entry, uninstaller), a
  universal macOS disk image with `Anything.app`, and Linux `.deb` and `.rpm` packages that
  install the `anything` command with a desktop entry and icon. Pushing a `vX.Y.Z` tag builds
  them, named `anything-vX.Y.Z-<platform>`, with `SHA256SUMS`, and publishes them as a GitHub
  Release with the version's changelog section as notes. The README has a Download section.
- Anything: a Windows desktop app (egui) modelled on Everything, with one search box over
  every fixed drive.
- App icon (an orange folder with a magnifying glass), embedded in the exe and shown in the window and taskbar.
- Hero screenshot in `docs/media/`.
- README: CI, platforms and license badges and a row of quick links under the tagline.
- NTFS master file table indexing, with a parallel folder scan as the fallback. **⚡ Fast NTFS
  indexing** starts a small elevated helper (one UAC prompt) that reads the master file tables for
  the window, which keeps running without administrator rights (FC-18).
- Per-drive index cache in `%LOCALAPPDATA%\Anything\index`, loaded at startup and refreshed
  in the background when older than a configurable age (default 60 minutes); F5 re-indexes.
- Everything-style query language: AND terms, `"phrases"`, `!negation`, `a|b`, wildcards, path
  terms, `ext:`, `file:`, `folder:`, `size:`, `dm:`, `regex:` and `path:`, plus Match case,
  Match path and Regex toggles.
- Results table sortable by name, path, size (folders show their total size) and date, with
  precomputed sort orders, parallel filtering and a cross-drive merge.
- Preview pane for text, images, binary (hex) and folders, with an inline editor that keeps the
  BOM and CRLF line endings, detects changes made on disk, and asks before discarding edits.
- Open, Show in folder, Properties, Copy path and name, and External editor (`ANYTHING_EDITOR`,
  `VISUAL` or `EDITOR`, else Notepad) from the context menu, preview pane and keyboard shortcuts.
- Settings for the editor command, which drives to index and cache age; window size, sort and
  search options persist between sessions.
- User guide, architecture notes and an opt-in benchmark (`ANYTHING_BENCH_ROOT`).
- CI on Windows (check, `clippy -D warnings`, tests) plus `cargo deny` and `cargo audit`. The
  dependency policy in `deny.toml` checks the Windows graph, keeps advisory checks on, allows
  only reviewed licenses and crates.io sources. A lint policy in `Cargo.toml` requires
  `// SAFETY:` comments on `unsafe` blocks (MIN-03).
- CI also runs the tests in the release profile (overflow checks off) and runs every week, so new
  advisories and yanked crates show up between pushes. Third-party actions are pinned to
  commit SHAs, and Dependabot proposes updates (MIN-04).
- Quick search bar: a system-wide hotkey (default Alt+Space, configurable in Settings) opens a small
  always-on-top search box that ranks programs and close name matches first. Enter opens the
  result, Ctrl+Enter shows it in its folder, Shift+Enter shows all results in the main window.
- Notification area icon while quick search is on: clicking it shows the window, and its menu
  offers Open Anything, Quick search and Exit. Starting Anything again shows the running instance.
- Linux support. Anything used to find no drives on Linux, so nothing was indexed and every search
  came back empty. It now indexes the file system root `/` with the folder scan, including the
  file systems mounted below it but not `/proc`, `/sys`, `/dev` and `/run`. Paths use `/`, and
  `\` and `:` are ordinary characters of names. The cache lives in `$XDG_CACHE_HOME/anything`
  (by default `~/.cache/anything`). The external editor defaults to `ANYTHING_EDITOR`, else
  `xdg-open`. Fast NTFS indexing, quick search and Properties are Windows-only and hidden there.
  CI also checks, lints and tests on Linux.
- macOS support. As on Linux, the one volume is `/`, indexed with the folder scan. The scan does
  not enter `/System/Volumes`, whose data volume already appears at `/` through firmlinks (it
  would list every user file twice), or `/dev`. The cache lives in `~/Library/Caches/Anything`.
  Open uses `open`, Show in folder selects the item in the Finder (`open -R`), and the external
  editor defaults to `ANYTHING_EDITOR`, else the default text editor (`open -t`). `windows-sys`
  is now a Windows-only dependency. CI also checks, lints and tests on macOS.
- The package and GitHub repository descriptions name Windows, Linux and macOS, and the repository
  has the topics `linux`, `macos`, `cross-platform`, `egui` and `everything`. The package has
  crates.io keywords and categories.

### Changed

- Dependencies: egui, eframe and egui_extras 0.37 → 0.38.1 (together; they must share a
  version), windows-sys 0.61 → 0.101, taiki-e/install-action 2.90.3 → 2.91.3.
- The app is renamed Anything (it was FindCraft, and FileCraft before that): the exe, window
  title, cache folder (%LOCALAPPDATA%\Anything, ~/Library/Caches/Anything, ~/.cache/anything),
  settings, the ANYTHING_EDITOR and ANYTHING_BENCH_ROOT variables, the hero image and the GitHub
  repository (github.com/PierrunoYT/Anything; the old URL redirects). Indexes and
  settings from FindCraft are not carried over; the first start rebuilds them.
- Anything is licensed under the GNU General Public License v3.0 or later (it was MIT). The
  `LICENSE` file, the package's `license` field and the README's License section say so.
- Changes are pushed straight to `main` instead of going through pull requests. The branch rule
  that required a pull request is removed (force pushes and deleting `main` stay blocked), and
  `AGENTS.md` and the README's Development section say so.
- README: removed the Freewright and Discord links, and links to [pierruno.dev](https://pierruno.dev/).
- README and user guide: the reveal action is called "Show in folder", matching the app.
- The hero image shows the Anything name and says it runs on Windows, Linux and macOS; it was
  still the "Pounce" render.
- Only the rendered hero image (`docs/media/anything-hero.png`) is in the repository; its HTML
  source and renderer in `promo/` are kept local.
- README: rewritten with a screenshot, a query example table, a per-platform feature table and
  separate Build and Development sections.
- `AGENTS.md` now uses the same short guidelines as ConvertCraft.
- With quick search on (the default), closing the window no longer exits Anything: it keeps
  running in the notification area so that the hotkey keeps working. **Exit** (in the File menu or
  the icon's menu) quits, and turning quick search off in Settings restores the old behaviour. The
  first close explains this once and offers to exit instead.
- Dependabot now also proposes weekly updates for the crates in `Cargo.lock`, not only for the
  GitHub Actions. Fixes for crate advisories used to depend on someone running `cargo update`.
- eframe and egui_extras updated to 0.37 together (the separate Dependabot bumps mixed two egui
  versions and did not compile). Replaced the APIs 0.37 deprecates: `Id::new` → `Id::unique`,
  `TextEdit::vertical_align` → `TextEdit::align`.
- `Tab` switches between the search box and the results: from the search box it moves to the
  results (selecting the first one if none is), and from the results it returns to the search box
  with the query selected, so typing replaces it. It used to walk egui's focus order through the
  option toggles, column headers and other controls.

### Fixed

- Build: Linux and macOS builds pass `cargo clippy -D warnings` again; converting a timestamp to
  `time_t` no longer trips `irrefutable_let_patterns` where `time_t` is 64-bit.
- Dependencies: replaced yanked `pin-project-lite` 0.2.17 and `serde`/`serde_core`/`serde_derive`
  1.0.229 in `Cargo.lock` (now 0.2.19 and 1.0.230) so `cargo deny check` passes.
- Dependencies: `cargo deny` now checks the Linux and macOS graphs as well as Windows, and
  `cargo update` moved off unsound `rustix` 1.1.5 (RUSTSEC-2026-0486), unsound `tokio` 1.53.2
  (RUSTSEC-2026-0386) and yanked `async-executor` 1.14.0. The unmaintained zbus 5 helpers pulled
  in by eframe's Linux accessibility backend are ignored with a reason; the unused `BSL-1.0`
  license allowance is gone.
- Preview: selecting a named pipe, socket or device node on Linux or macOS no longer hangs the
  preview for the rest of the session; non-regular files show "Not a regular file" instead.
- Inline editing: saving a file whose name is near the 255-character limit no longer fails, and
  names ending in a dot or space no longer produce a mangled backup on Windows. The temporary
  backup kept during a save is now named `{pid}-{n}.bak` instead of embedding the file name.
- Quick search bar: pressing the hotkey just as the bar closed itself could leave it hidden but
  marked open, repainting nonstop. It now hides before marking itself closed, and an opened bar
  that does not appear within 2 seconds counts as closed.
- Settings: excluding `/` on Linux and macOS is now remembered after a restart; it was saved
  but dropped again on load.
- Settings: **Delete cached indexes** now refuses when the data folder or its `index` folder is a
  junction or symbolic link, like cache writes and backups already did, instead of deleting the
  `index` folder inside the link's target.
- Indexing: a superseded re-index that finished just as a newer one started could deliver its
  older index after the newer one and replace it. Each job is now numbered, and only a drive's
  current job can publish an index or update its status.
- Fast NTFS indexing: on a fragmented `$MFT` with clusters smaller than records, an extension
  record holding part of `$MFT`'s run list that spans two runs was read partly from the wrong
  cluster; it is now read cluster by cluster. Such records must also be in use and belong to
  `$MFT`, cluster sizes above 4 MB are rejected, and the `$ATTRIBUTE_LIST` buffer is allocated
  fallibly, so a crafted volume falls back to the folder scan instead of aborting.
- Fast NTFS indexing: a name that is not valid UTF-16 (an unpaired surrogate) is now indexed as
  `?` with its folder's contents left out, as the folder scan does. It was indexed with U+FFFD,
  so the entry and everything under it had paths that named nothing or another file.
- External editor: clearing the editor in **Settings** now uses the platform's default editor
  (`open -t` on macOS, `xdg-open` on Linux, Notepad on Windows) instead of always Notepad, which
  failed to start on Linux and macOS.
- Folder scan on Linux and macOS: a modification time past what a Windows file time holds (after
  the year 30828) no longer panics a scan thread in debug builds or wraps to a wrong date in
  release builds; it is clamped. Times before 1970 are now kept instead of being shown as unknown.
- Date Modified: times are shown with the UTC offset in effect on that date, as `dm:` filters
  already used, and the time zone is read again as needed. The offset from startup was applied
  to every file, so dates across a daylight-saving change (or after a time zone change while
  Anything kept running) showed an hour off.
- Inline editing: the mixed line endings warning goes away once a save has written one style
  throughout.
- Shortcuts: Ctrl+S no longer rewrites (and backs up) an unchanged file, like the disabled
  **Save** button; Ctrl+F no longer moves the focus out of a **Settings** field to the search box.
- Fast NTFS indexing: turning it on re-indexes only NTFS drives, as its status message says;
  exFAT, FAT32 and ReFS drives are no longer scanned again for nothing.
- Search: a path query (such as `C:\Users\`) sorted by anything but path no longer scans every
  other drive's whole index to re-sort its empty result.
- NTFS helper: the finished index is streamed to the window instead of first being copied into
  one buffer, which roughly halves the helper's peak memory on large drives.
- Names Windows would read as a different item are now also detected in drive-relative paths
  such as `C:CON`, whose first character used to be skipped.
- Fast NTFS indexing: a file whose first hard link lies in an unreachable folder (such as under
  `$Extend`) keeps its other links in ordinary folders; they used to be dropped with it.
- Status bar messages disappear on time even when the window's scheduled repaint came slightly
  early; they could stay until the next mouse move or key press.
- Copying a path (and pasting into the search box) uses the system clipboard again: eframe's
  clipboard support was turned off, so copies only reached Anything itself.
- Linux: the window opens on Wayland sessions too. Wayland was enabled indirectly without the
  graphics support for it, so window creation could fail; both Wayland and X11 are now built in.
- Inline editing: **Overwrite** applies only to the conflict it was shown for. If the file was
  deleted and another program created a new one at that path before Overwrite was clicked, or
  another file replaced the one shown, the save stops with a new conflict instead of writing
  into that file.
- Enter (and the other result shortcuts) in the main window no longer act on the previous
  query's results when pressed right after typing, while a search is still running, or while the
  query is invalid; like the quick search bar, the key is ignored until the results are current.
- Inline editing: each edit session starts with its own undo history. Undo in a newly edited
  file could bring back text from the file edited before it, which a save then wrote.
- Folder scan on Linux and macOS: a name that is not valid UTF-8 is left out (and counted as
  skipped) instead of being indexed as `?`. `?` is an ordinary name there, so previewing,
  opening or editing such an entry reached the file actually named `?`.
- Inline editing on Linux and macOS: if another editor renames its own save over the file while
  Anything writes it, the save is reported as a conflict (the file was replaced) instead of as
  saved; the name is checked again before and after writing.
- Fast NTFS indexing: a drive that stops responding while the helper reads it no longer holds up
  every other NTFS drive forever. The helper kept reporting in, which counted as alive; now a read
  whose progress stays the same for 2 minutes is given up on, the helper is retired, and the
  remaining drives are indexed with the folder scan.
- Inline editing: unsaved changes (or a save conflict) stay in the preview pane when their file
  leaves the results, for example after changing the query, excluding its drive or re-indexing
  after a rename. The pane said "Select a result" and the edit could no longer be saved,
  overwritten, reloaded or discarded.
- Inline editing: Ctrl+S includes a character typed in the same instant. The shortcut saved before
  the editor took that frame's typing, so the last character could be left out (or, in a file
  without other changes, nothing was saved).
- Inline editing: the preview pane can no longer be hidden (F2 or **View**) while a long file is
  being read for editing. Editing then started in the hidden pane, and both ways to show it again
  were disabled.
- A failed re-index of a drive that already had an index (for example a disconnected drive after
  F5) is now shown: the drive's mark turns to ⚠ and its tooltip gives the error and says the
  results may be out of date. The old index stays searchable, but the drive used to show ✔.
- Re-indexing (F5) finds drives attached since startup and drops drives that are gone; the drive
  list was fixed at startup. Caches now record which volume they were built from, so a disk that
  replaced another under the same letter no longer loads the old disk's index. Existing caches
  are rebuilt once.
- Quick search bar: a hotkey press that came just before the bar hid itself (closing in one frame,
  reopened before the hide took effect) no longer leaves the bar open but invisible. Every
  reopening now shows the window again after any hide already queued.
- Linux and macOS: Open, Show in folder and the external editor no longer leave a defunct
  (zombie) process behind for each use. `open`/`xdg-open` are waited for, so a failure (such as no
  application for the file) is reported instead of ignored; an editor is waited for on its own
  thread.
- Folder scan: if the system refuses to start one of its threads (resources exhausted), the scan
  continues with the threads it has instead of hanging for good; with none, the drive reports an
  error.
- Memory: the search thread's cache of unfiltered results no longer keeps the index it was built
  on alive. After a re-index, the quick search bar's searcher held the whole replaced index until
  the bar was searched again.
- Cache: an index over 4 GiB (possible with many long names) is reported as too large to cache
  instead of being written in full and then rejected, and rebuilt, at every start.
- Fast NTFS indexing: a drive whose names exceed the reader's 4 GiB name space now falls back to
  the folder scan instead of silently dropping the remaining names (and every folder below a
  dropped one).
- Search: `ext:` follows **Match case** like every other term (`ext:txt` no longer finds
  `Notes.TXT` with it on). `dm:today` ends at midnight and `dm:24h`, `dm:7d` and the like end now,
  so files dated in the future no longer match them.
- On Linux and macOS, Help described a quick search hotkey and bar that only exist on Windows. That
  section is now shown on Windows only.
- Status-bar messages such as "Copied full path" stayed up until the next mouse move or key press
  instead of going away after six seconds. The window now wakes up to clear them.
- Choosing Save or Don't save when asked about unsaved changes after clicking another result could
  select a different file, if the index had updated while the question was open. The file clicked
  is now found again in the latest results, and nothing is selected if it is gone.
- Pressing F2 (or View > Preview pane) while editing a file in the preview pane hid the pane, and
  Save and Discard with it. The pane now stays while an edit is open.
- Closing Anything while its window was hidden in the notification area and an inline edit had
  unsaved changes left it running with no way to answer: the question about the changes waited for
  a window that stayed hidden. The window now comes back to ask.
- Opening a file in the external editor (Ctrl+E) froze the window while the editor was looked up
  on `PATH`, for as long as a slow or unreachable network folder there took to answer. The editor
  is now looked up and started in the background, and a failure still shows in the status bar.
- Pressing Enter on a focused button in Settings or Help (such as "Delete cached indexes") opened
  the selected search result instead, and the arrows and other result shortcuts moved or acted on
  the results behind the dialog. Result shortcuts now wait until Settings and Help are closed.
- Cancelling a drive that the NTFS helper is reading (for example by re-indexing it) now stops
  that read. Only drives still waiting for the helper could be cancelled; a running read went on
  to the end of the drive while every other drive waited behind it.
- On Linux and macOS the folder scan no longer runs until memory runs out on a bind mount that
  shows a folder inside itself (such as `mount --bind / /mnt/root`). Each folder is entered once;
  a second path to it is listed but not entered and counted as not followed.
- The folder scan now counts every folder it lists but does not enter. On Linux and macOS, `/proc`,
  `/sys`, `/dev`, `/run`, `/System/Volumes` and symbolic links to folders were left out of the
  count, so the status bar presented the index as complete.
- Fast NTFS indexing no longer gives a file the name or size of a deleted one: a leftover extension
  record of a deleted file was merged into whatever file reused its base record. Extension records
  now count only when their base reference's sequence number matches.
- Fast NTFS indexing no longer aborts Anything when memory runs out while it stores the names and
  hard links of a huge volume: only the record table was allocated with a fallback, the names
  and links grew without one. Running out of memory there now falls back to the folder scan too.
- Fast NTFS indexing no longer loses records that lie in a sparse run of the master file table:
  they were read as zeros, so those files and everything under them silently went missing. Such
  a table now fails the read, and the folder scan indexes the drive instead.
- Searching several drives copied every drive's results twice more than needed on each
  keystroke, and merging them started new threads for every round, more than the CPU runs at
  once with many drives. The matches now go straight into each drive's result list, and the
  merge uses at most as many threads as the CPU runs at once, each started once, and none for
  small results.
- A search whose filter thread crashed was taken for a cancelled one, so no answer came and the
  search spinner kept turning. A crash while searching, merging or ranking now shows an error for
  that query, and the next query is searched as usual.
- Showing the path of an entry more than 512 folders deep whose top folder was never filled in
  (a slot left empty while building the index) crashed Anything. The path is now written from
  its topmost folder, as it already was for shallower entries.
- On Linux and macOS the Date Modified column showed UTC times and `dm:today`, `dm:yesterday` and
  `dm:2026-01-15` started at UTC midnight, so both were off by the local UTC offset. Times now use
  the system time zone (`TZ` or `/etc/localtime`), and each date starts at its own local midnight,
  also across a daylight-saving change, as on Windows.
- Properties (`Alt+Enter` or the context menu) showed no dialog. The shell builds the dialog on a
  thread of its own that, while starting, needs the thread that asked for it to handle messages,
  and that worker thread ended as soon as the request was made. It now keeps handling messages
  until the dialog closes.
- When the quick search bar was told to close (such as by `Alt+F4`) just as the hotkey reopened
  it, the bar stayed open but counted as closed, so the next hotkey press seemed to do nothing.
  The reopen now wins, and the next press closes the bar.
- The quick search bar no longer refuses to open names that end in a dot or space, or that look
  like a device name (`CON`, `NUL.txt`), on systems other than Windows. Only Windows' shell would
  open a different item for those; the main window already made this check on Windows only.
- Turning quick search off no longer freezes the window for up to a second while the hotkey thread
  removes the tray icon. The thread is only asked to stop; turning quick search back on waits on
  its own thread for the old hotkey to be freed, and Anything waits for the icon after its window
  has closed when it exits.
- Turning quick search off or exiting after the hotkey thread had already stopped no longer sends
  Anything's private stop message to the thread's old window handle, which Windows may by then
  have given to another program's window.
- A lock poisoned by an earlier panic no longer brings down the quick search bar or the hotkey
  thread. Taking the bar's state or the next hotkey panicked again, and in the hotkey window's
  procedure that panic crossed into Windows and aborted Anything. The lock is now taken anyway.
- Clicking a quick search result in the same frame as typing no longer opens a result of the
  previous query. Clicks now wait for the search of what was typed, as `Enter` already did.
- Icons in the results, preview pane, sort arrows and status bar (🗀 🗋 ⚡ ⏶ ✔ …) rendered as empty
  boxes: egui 0.37 only bundles its emoji fonts with the `monochrome_emoji_fonts` feature, which is
  now enabled. The few characters no bundled font has (`●`, `→`, `↑`, `↓`) are replaced.
- The deep-chain path query test (FC-12) no longer fails at random in CI: its 500 ms limit sat
  right at the time a glob query takes on a CI runner (520–550 ms). The limit is now 1.5 s, which
  still catches the old quadratic behaviour (about 2 s).
- Choosing *Edit in preview pane* or pressing F4 again while already editing no longer resets the
  buffer and silently discards unsaved changes (FC-03).
- Saving an inline edit no longer recreates a file that was deleted on disk without asking, and
  detects a file that was replaced or rewritten even when its modification time was kept. The
  file is checked and written through one handle, so the path cannot be swapped in between, and
  a copy of the original is kept until the write completes, so a failed save no longer leaves
  it truncated (FC-04).
- A corrupt index cache with an out-of-range build timestamp no longer crashes Anything at
  startup; it is ignored and rebuilt. Loading also rejects caches for another drive, files over
  4 GiB, invalid name ranges, parent loops, incomplete or duplicated sort orders and trailing
  data (FC-02).
- Finishing an index no longer runs its four sort orders side by side. Each sort already uses
  every core, so a large drive briefly ran up to four times as many sort threads as cores and
  held four merge buffers at once, multiplied again when several drives finished together. The
  sorts now run one after another.
- A crafted index cache can no longer make loading run out of memory and crash. Its entry count
  was bounded only by the 4 GiB file size, so it could declare over 100 million entries, needing
  more than 12 GiB while loading. Caches with more than 64 Mi entries (the NTFS reader's limit)
  are now rejected and rebuilt, and the file's bytes are freed before the remaining checks run.
- The index the NTFS helper sends is freed in the same way before its tree and sort orders are
  checked, instead of staying in memory beside the parsed copy until the checks finish.
- A drive with more than 64 Mi entries is no longer written to a cache that loading would reject.
  Its index is still built and searchable, and the drive indicator's hover text says why it is
  not cached.
- Date filters such as `dm:2026-01-15` or `dm:>2026-07-01` now start at local midnight of that
  date. They used the UTC offset in effect today, so for a date on the other side of a
  daylight-saving change the day started and ended an hour early or late. `dm:today` also starts
  at the right time on the day the clocks change.
- Editing a file longer than its preview no longer reads it on the UI thread without a limit.
  The whole file is read on the preview thread, never more than 8 MB, even if it grew after it
  was previewed, and only if it is still a regular file available locally (FC-05).
- Files nested more than 512 folders deep now get their real full path. Before, the top folders
  were dropped and the rest attached to the drive root, so open, edit and save could act on a
  different file. Path sorting and folder sizes use the full depth too, the NTFS index no longer
  skips such files, and caches whose entries do not all reach the root are rejected (FC-06).
- Image previews work on local drives. They used a malformed `file://D:\…` URI that egui's loader
  turned into a network path. Images are now read and decoded on the preview thread within byte,
  size and memory limits, show only their first frame, are scaled down to fit the pane, and their
  texture is freed with the preview. egui's whole-file image loaders are no longer installed (FC-08).
- A malformed image that makes the decoder panic no longer stops previews. The panic ended the
  preview thread, so no other item previewed again (and release builds closed Anything, losing
  unsaved edits); now the pane shows "Cannot show image" for that file.
- Selecting a cloud or archive placeholder that is recalled when it is opened (the
  "recall on open" attribute some sync and storage tiering providers use) no longer downloads it.
  Only offline and recall-on-access placeholders were skipped before; now these get the same
  "not fully available on this device" message instead of a preview.
- Inline editing is limited to files up to 1 MB (was 8 MB); larger files say to use the external
  editor. The editor lays out the whole file as one block of text on every keystroke, so a
  multi-megabyte file took seconds per change and hundreds of MB of memory. A save also no longer
  keeps a second full copy of the text while it runs.
- Save backups in `%LOCALAPPDATA%\Anything\backup` no longer pile up forever. A copy kept after a
  failed save, or one another program held open when the save tried to delete it, stayed there for
  good; Anything now deletes copies older than 7 days when it starts. Like the other writes there,
  the cleanup refuses to work through a junction or symbolic link.
- Open, Show in folder and Properties no longer freeze the window. They ran on the UI thread, where
  looking up the program or building the properties dialog for an item on a slow network share or
  a cloud placeholder could hang Anything for seconds. They now run in the background. Windows'
  own dialogs, such as choosing a program for a file type without one, still appear, and other
  failures are reported in the status bar as before.
- Opening a result or showing it in its folder from the quick search bar no longer freezes
  Anything either. The bar closes at once and the shell works in the background; a failure that
  comes later is reported in the main window's status bar.
- Small correctness fixes (MIN-02):
  - Dates such as `dm:2026-02-31` are rejected instead of rolling over into the next month.
  - A file with mixed `CRLF` and `LF` line endings is no longer converted silently. The editor
    says which ending saving will use, and it is the more common one rather than CRLF whenever
    any line had it.
  - A drive whose indexing thread cannot start shows as failed instead of waiting forever.
  - The drive indicator's hover text reports items a folder scan could not read and cache-save
    errors, which were discarded before.
- The NTFS reader rejects invalid `$MFT` data runs (a negative LCN read as `u64::MAX`, overflowing
  or zero-length runs, runs past the end of the volume) and inconsistent volume geometry, and caps
  the record count at 64 Mi. It falls back to the folder scan instead of reading wrong offsets or
  panicking. Records shorter than the fixed header are skipped instead of read out of bounds (FC-10).
- The window no longer stops responding while the NTFS helper reads a drive. The status bar asked
  whether the helper was still running every frame, and that question waited until the whole
  master file table had been read and sent, so the window froze ("Not Responding") and the
  progress percentage never showed. The answer is now kept apart from the running request.
- An index from the NTFS helper that fails the cache checks no longer turns fast indexing off. The
  helper was dropped as if the connection had broken, so every later drive used the folder scan
  until fast indexing was started again with another UAC prompt. Only a broken or garbled
  exchange stops using the helper now; the rejected drive alone falls back to the folder scan.
- Re-indexing while the NTFS helper is busy no longer queues a full master file table read for
  every superseded job. A cancelled job still asked the helper to read its drive once the pipe was
  free and only then dropped the result, so pressing F5 a few times kept the helper (and the
  spinner) busy for several complete reads. A job cancelled while it waits is no longer sent.
- The elevated NTFS helper stops reading a drive as soon as Anything stops listening (closed or
  gave up on the request). It used to read the whole master file table to the end first, so an
  elevated process kept loading the disk after the window had gone.
- A hung NTFS helper no longer stalls indexing for the rest of the session. Anything waited for
  its answer without a time limit, so a helper stuck on a failing disk kept that drive, and every
  NTFS drive queued behind it, indexing forever. The helper reports progress several times a
  second while it reads; after two minutes without a word Anything stops using it, and the drive
  falls back to the folder scan.
- On NTFS volumes with clusters smaller than a master file table record (formatted with 512-byte
  clusters, for example), a record split across two fragments of the table no longer throws off
  every record after it. Each fragment was cut into records from its own start, so the rest of
  the table was misread: the drive fell back to the slow folder scan, or, when the table had
  spare room, only the first fragment's files were indexed while the drive showed as ready.
  Records are now numbered by their position in the table and put together across fragments.
- A corrupt or crafted NTFS volume can no longer make the master file table reader allocate
  terabytes and abort. A stored `$ATTRIBUTE_LIST` was read one whole run at a time, however long
  the run, before its declared size (at most 16 MB) was checked, and sparse runs had no length
  limit, so their byte counts could wrap. Only the bytes the list declares are read now, and a
  sparse run longer than the volume fails closed like other invalid runs.
- Reading a large master file table on a machine short of memory falls back to the folder scan
  instead of crashing. Its record state (up to about 3.7 GB below the 64 Mi record cap) was
  allocated in a way that ends the process when the memory is not there, so the documented
  fallback never ran.
- Files whose folder is deleted while the master file table is being read are no longer listed
  under whatever new folder reuses its record. The table is read from the live volume, and the
  reader ignored the sequence number NTFS adds to each parent reference, so such files showed up
  with wrong full paths. A parent reference must now match its record's sequence number, and
  entries whose parent does not are left out like other invalid ones.
- A bug in the master file table reader no longer ends Anything or its NTFS helper. Release
  builds aborted the whole process on any panic, so the helper's "the NTFS reader panicked" reply
  could never be sent, and Anything started as administrator closed instead of scanning folders.
  Release builds now unwind: the helper reports the failure and keeps serving, and Anything
  reading the table itself falls back to the folder scan for that drive.
- A panic in one drive's indexing job no longer takes the window down with it. The job held the
  shared drive-status lock while it failed, and the status bar's next read of that lock panicked
  the UI thread; reads now recover the status as it was.
- The drive indicator's hover text says how many linked folders (junctions, symbolic links and
  mounted drives) a folder scan listed without entering. Their contents were left out with no
  sign, so a disk mounted into a folder without a drive letter was never indexed while the drive
  looked complete.
- A fixed drive with an I/O fault no longer brings up a Windows error dialog before Anything's
  window opens. Checking each drive's file system at startup could show a "drive not ready" style
  system message; the check now fails quietly and the drive shows without a file system.
- Out-of-range numbers in queries, such as `size:9223372036854775807` or `dm:9223372036854775807y`,
  are reported as errors instead of panicking the search worker (debug builds) or wrapping into
  wrong filters (release builds). A relative date reaching back before 1601 matches every date.
  The saved re-index age is clamped to the settings range of one week (FC-09).
- Previewing a folder with millions of entries no longer collects and sorts all of them to show
  1,000. Only the first 1,000 in display order are kept while the rest are counted, and the
  listing stops as soon as another item is selected. The folder scan streams large folders in
  bounded batches, so a slow collector holds the workers back, and it can be cancelled part-way
  through a folder (MIN-01).
- Concurrent cache saves for the same drive no longer collide on one `<letter>.tmp` file, which
  made most of them fail under load. Saves use unique, exclusively created and synced staging
  files. A cancelled indexing job no longer replaces the cache, and an older snapshot never
  replaces a newer one from another instance. Leftover staging files are cleaned up (FC-07).
- Saving an inline edit no longer reads, hashes and backs up the whole file on the UI thread
  (FC-13):
  - The save runs on a worker thread, so checking, backing up, writing and flushing no longer
    freeze the window.
  - A file whose length changed since it was loaded is a conflict, found without reading it.
  - Overwrite streams the backup copy instead of holding the file in memory. A file that grew to
    gigabytes can be overwritten without using memory equal to its size.
- Extreme file times, which any user can set, and folder sizes that add up past the maximum no
  longer overflow. Debug builds panicked on the UI thread when such a row was shown; release
  builds could show a wrong date or a folder size of zero (FC-19).
- Deep folder trees index in linear time. Building the full paths for the path sort and summing
  folder sizes both cost time and memory proportional to the depth of every entry. A 32,000-level
  chain took about 4 s and 1.3 GB in release builds; it is now a few milliseconds. The path sort
  now orders folders by their names from the root, compared name by name. This is the same as
  sorting the full path text except where one sibling's name is a prefix of another's (`a` and
  `a b`), where folders sort by their own chain (FC-12).
- Path queries (`\`, `/`, `path:`, *Match path*) no longer rebuild every result's full path from
  the drive root. On a 20,000-level folder chain each keystroke took about 2 s; it now takes
  milliseconds, whatever the sort column (FC-12).
- A quoted term with a `/`, such as `"src/main"`, now matches full paths like the same term
  without quotes. Only unquoted terms had their `/` read as `\`, so quoted ones found nothing.
- `!folder:tmp` and `!file:tmp` now exclude the folders (or files) containing `tmp` and keep
  everything else. The `!` applied only to the text, so `!folder:tmp` meant "folders not
  containing `tmp`" and hid every file.
- A search sorted by name, size or date over several drives no longer copies its whole merged
  result list once more before returning it: about 40 MB of memory traffic per keystroke on a
  5-million-entry index.
- A keystroke no longer starts a thread per drive plus up to 32 more per drive (128 or more on a
  machine with four drives) to filter the index. All drives now share one set of at most as many
  threads as the CPU runs at once, and filtering fewer than 50,000 entries starts none.
- Date filters (`dm:2026-03-29`, `dm:yesterday`, `dm:>date`, `dm:<=date`, `dm:a..b`) now end each
  day at the next date's midnight. They used to add 24 hours to the day's start, so on a
  daylight-saving change day the range ended an hour early or late.
- The searcher no longer keeps an unfiltered result list for every sort order clicked (up to
  eight, about 320 MB on a 5-million-entry index). It keeps the last two, enough to flip a column
  between ascending and descending.
- If the search thread has stopped (after a crash in it), a search now reports "Searching stopped
  working. Restart Anything." instead of showing a spinner that never ends.
- Hiding the preview pane (F2 or *View → Preview pane*) while typing in its editor no longer
  leaves the arrow keys, Enter, F4, Ctrl+E and the other result shortcuts switched off until the
  pane was shown again and the editor lost focus.
- Pressing Enter, F4, the arrow keys and the other result shortcuts while typing in a Settings
  field (such as *External editor* or the hotkey) now edits the field. Enter used to open the
  selected result and the key never reached the field.
- When the preview went away while a save was running, finishing the save no longer drops what
  waited for it: closing the window or switching to another result now goes ahead, and the status
  bar reports whether the file was saved.
- With results sorted by name, keeping the selected item selected when new results arrive no
  longer checks every result: it looks only at the results with the same name. Clearing the query
  on a large index used to compare the name of every entry.
- The taskbar icon loaded at startup is now a shared system icon, so its handle is no longer
  leaked for the life of the process.
- A cache stamped with a build time more than five minutes in the future (clock skew, or a
  corrupt cache) no longer blocks every later save. The drive used to be rebuilt on every launch
  and its new index never written back, silently (FC-11).
- Items whose names end in a dot or a space are previewed, edited and saved themselves. Before,
  Win32 path normalisation sent these actions to a sibling (`report.txt.` opened `report.txt`), and
  the folder scan listed a `sub.` folder's twin `sub` or nothing. File-system calls and the folder
  scan now use verbatim `\\?\` paths. Open, Show in folder, Properties and External editor take
  only plain paths, so they are refused for such names and for device names such as `CON` (FC-15).
- The NTFS index lists a file with several hard links under each of them, as the folder scan
  does. It kept only one name per record before, so the two modes found different sets (MIN-04).
- When a save stops because the file differs on disk, the message says whether it was changed,
  replaced by a different file or deleted, and what Overwrite will do. Before, it said only
  "changed or was deleted", so Overwrite could write into a file that had replaced the original
  without saying so (MIN-04).
- Starting Anything or turning quick search on no longer freezes the window while Explorer is
  slow to add the notification area icon, for example while the taskbar restarts. The background
  thread now reports that it has started before it adds the icon, instead of after.
- When the quick search background thread ends unexpectedly while the window is hidden, Anything
  wakes up to bring the window back and say so. It used to depend on eframe happening to run the
  app's logic for a hidden window, so it could stay unreachable with no tray icon or hotkey.
- The quick search bar hides its window through the message queue instead of with a synchronous
  call made while its state is locked. Had Windows run the bar's UI again during that call,
  Anything would have hung waiting for its own lock.
- The quick search bar takes the keyboard focus once it is actually on screen. The hotkey thread
  used to make it the foreground window before the busy UI thread had shown it, so while
  Anything was indexing or merging, keystrokes could go to an invisible window.
- Pressing the quick search hotkey twice in quick succession closes the bar again. The hotkey
  decided by whether the window was already visible, which lags behind showing and hiding it, so
  a fast second press could open the bar again instead of closing it (and the other way round).
- The notification area icon's menu opens at the icon when opened with the keyboard (the Menu key
  or Shift+F10), instead of wherever the mouse pointer happened to be, and an item can be chosen by
  releasing the right mouse button over it.
- Restoring the notification area icon after Explorer restarts no longer leaks an icon handle
  each time; the icon is loaded as a shared resource.
- Turning quick search off or exiting releases the hotkey explicitly, before removing the
  notification area icon. It was left to window teardown, after the icon, so if Explorer was slow
  to respond, turning quick search back on could report the hotkey as taken by Anything itself.
- Leaving the hotkey field in Settings without changing the hotkey no longer registers it again.
  Each time the field lost focus the hotkey was briefly released and re-registered, so a press at
  that moment was lost. A hotkey that failed to register is still retried.
- Closing Settings while still typing in the hotkey field applies the hotkey typed there. Before,
  only leaving the field did, so Settings kept showing a hotkey that was never registered (and
  was not saved), with no error. Text that is not a hotkey gives way to the hotkey in effect when
  Settings closes, and its error no longer replaces a message saying why quick search is not
  working.
- `Shift+Enter` in the quick search bar no longer discards your saved search options for good. It
  still switches the main window to the default options so that it shows the bar's results, but
  only for the session: your own Match case, Match path and Regex choices are what is remembered,
  unless you change an option yourself afterwards.
- The save conflict check identifies the file by its full 64-bit volume serial and 128-bit file id
  (`FileIdInfo`) and compares its length as well as its content hash. The 64-bit file index used
  before cannot hold ReFS ids (MIN-04).
- `!` and the `file:`, `folder:`, `ext:`, `size:`, `dm:`, `regex:` and `path:` prefixes apply to a
  quoted phrase written after them: `!"old copy"` and `folder:"my docs"` work. They were searched
  for as text before (`!old copy`, `folder:my docs`). Inside quotes everything stays literal (MIN-04).
- Loading a cache checks that its sort orders are sorted exactly as a rebuild would sort them, so
  a tampered cache can no longer show results out of order (MIN-04).
- Indexing fails with a clear error instead of corrupting the index when a drive exceeds the
  index format's limits: about 4 billion entries (the folder scan's id counter used to wrap to the
  root's id) or 4 GiB of file names (offsets used to wrap onto other names) (MIN-04).
- The folder scan's id counter can no longer hand out ids past the limit when several workers run
  out at once. It used to wrap, so workers could draw the reserved id, the root's id and reused ids
  before noticing; it now stops at the last valid id.
- The folder scan stores a name that is not valid Unicode (an NTFS name with an unpaired
  surrogate) as `?`, as the NTFS index does, counts it as skipped and does not enter such a folder.
  It stored the name with a replacement character before, so the entry could not be previewed,
  opened or revealed, its contents were listed under a wrong path, and the drive looked fully indexed.
- The cache of unfiltered results (an empty query) holds the snapshot it was computed on instead of
  only its address, so a newer snapshot allocated at a reused address can never be shown the old
  results (MIN-04).
- Failures of Open report what ShellExecute returned (for example "no application
  is associated with this kind of file") instead of an unrelated last OS error (MIN-04).
- On a volume whose `$MFT` is fragmented enough that its run list continues in an
  `$ATTRIBUTE_LIST`, the NTFS reader no longer indexes only the records the first runs cover
  while reporting the drive as ready. It reads every piece the attribute list names, from the
  extension records holding them, and checks that the pieces join up and cover the whole table.
  Anything inconsistent falls back to the folder scan (FC-14).
- `cargo deny check` passes again: the lockfile moves `clipboard-win` from the yanked 5.4.1 to
  5.4.3, which the CI supply-chain job rejected (FC-16).
- The NTFS reader no longer defines `read_volume` twice for non-Windows targets, which stopped
  the crate from compiling there with E0428. CI only builds on Windows, so it went unnoticed.
- A drive whose root MFT record cannot be read (for example a torn read of the live volume) is no
  longer indexed as empty. No child record then matched the root, so the NTFS reader returned an
  index with no entries, which was shown as ready, saved to the cache and trusted until it
  expired. The read now fails and the folder scan takes over.
- The quick search bar no longer opens a result of an earlier query. After a query error such as
  `regex:(` it kept the old rows, so Enter opened one while the footer showed the error; and
  Enter pressed right after typing acted on the rows of the previous keystroke. Errors now clear
  the rows, and Enter, Ctrl+Enter and Ctrl+Shift+C wait until the search for what was typed has
  answered.
- Settings no longer accept a quick search hotkey of Shift plus a letter, digit or other ordinary
  key (such as `Shift+A` or `Shift+Space`). Windows reserved it system-wide, so no other program
  could type that capital letter or symbol any more. A hotkey needs Ctrl, Alt or Win, as the
  guide always said; function keys such as `Shift+F5` still work.

### Security

- Another program of the same user can no longer keep the NTFS helper from connecting by
  reconnecting to its pipe in a loop: the helper gave up on a busy pipe after 10 seconds while
  the window waited 60. It now keeps trying for as long as the window waits.
- When `%LOCALAPPDATA%\Anything` was a junction or symbolic link, saving the cache or a backup
  still created a missing `index` or `backup` folder inside the link's target before refusing
  the write. The data folders are now checked from the outermost down, and a missing one is only
  created once the folder above it passed, so nothing is created through a link.
- Another program can no longer stop Anything from starting by creating a window with the class
  name of Anything's hidden window: every start took it for a running Anything, asked it to show
  itself and exited. A window now only counts if its process runs the same Anything executable.
- Another program can no longer switch off the quick search hotkey and tray icon by posting one
  message to Anything's hidden window, whose class name is fixed and easy to find. The private
  stop message now has to carry a random value only Anything knows, and is ignored otherwise.
- External editor launches no longer go through `cmd /C`, so shell syntax in a file name (such as
  `a&calc&.txt` or `%VAR%`) can no longer run commands. The editor is resolved on `PATH` and
  started directly; `.cmd` shims such as VS Code's `code` still work. Quoted editor paths with
  spaces are now accepted (FC-01).
- A rewritten index cache can no longer give an entry a name such as `..\..\Windows\win.ini`, under
  which a harmless-looking row would preview, edit, save or open another file. Loading rejects
  names that are empty, `.`, `..` or contain `\`, `/` or NUL. Show in folder refuses paths with a
  `"`, which could end Explorer's argument and add switches of its own (FC-17).
- An index entry can no longer be named like `notes.txt:payload`. Windows reads such a name as the
  `payload` data stream of the neighbouring file `notes.txt`, so previewing, editing or saving the
  entry acted on a hidden stream of another file. Loading a cache now rejects names containing
  `:`, and the indexers store them as `?`, like other names that are not a usable path component.
- Loading an index cache now applies the same name checks to each entry's lowercased name, which
  search and the selection use. Before, only the displayed name was checked, so a rewritten
  cache could pair a harmless name with a lowercased one such as `..\..\x`.
- Open, Show in folder, Properties and the external editor now also refuse items named like the
  devices `CONIN$`, `CONOUT$` and `CLOCK$`, or `COM¹`–`COM³` and `LPT¹`–`LPT³`, which Windows
  reads as `COM1`–`COM3` and `LPT1`–`LPT3`, and check components separated by `/` as well as
  `\`. Before, such a path was handed to the shell, which acted on a device or a different item.
- An instance running as administrator no longer trusts state that unelevated programs of the same
  user can change (FC-18):
  - It asks before running the external editor command, which comes from saved settings or the
    environment, and shows the program it resolves to. It asks once per command per session.
  - Cache saves, the staging cleanup and save backups refuse to write when `%LOCALAPPDATA%\Anything`,
    `index` or `backup` is a junction or symbolic link, which could aim them at a protected folder.
- The external editor is no longer looked up in the current folder. An empty or relative `PATH`
  entry (`a;;b`, `.\bin`) made Anything look for the editor in whatever folder it was started
  from, so a program planted there could run instead, and the program it reported could differ
  from the one Windows then started. Such entries are skipped, a relative editor path is refused,
  and the editor is started by the full path it was resolved to.
- When Anything runs as administrator, confirming the external editor now runs exactly the
  program the confirmation showed. Before, the command was looked up again by name after you
  confirmed it, so the program that ran was not bound to the one you had checked, and later
  launches of the same command were never checked again. A confirmed command that now resolves to
  another program is asked about again (FC-18).
- Show in folder starts `explorer.exe` from the Windows folder. It ran a bare `explorer`, which
  Windows looks up in Anything's own folder first, so an `explorer.exe` placed next to a portable
  `Anything.exe` ran instead.
- Fast NTFS indexing no longer runs the whole window as administrator (FC-18). **Run as admin**
  restarted Anything elevated, so opening files, editing, saving, backups, cache writes and the
  external editor all ran with administrator rights on state that unelevated programs can change.
  Now only a small helper runs elevated:
  - it reads master file tables and nothing else;
  - it is reached through a single-instance, local-only pipe and cannot be impersonated through it;
  - the window checks everything it sends like a cache file.
  The safeguards above still apply when Anything itself is started as administrator.
- Another program of the same user can no longer pose as the NTFS helper. The pipe's name can be
  listed and any unelevated program could open it first, and Anything trusted whichever program
  connected: it could feed in a made-up index (fake names offered for open, edit and delete, and
  saved to the cache) and lock the real helper out. Anything now checks that the connected
  process is the helper it started, disconnects anyone else and keeps waiting for the helper.

[Unreleased]: https://github.com/PierrunoYT/Anything/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/PierrunoYT/Anything/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/PierrunoYT/Anything/releases/tag/v0.1.0
