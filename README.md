<p align="center"><img src="assets/logos/logo.png" alt="Anything logo: an orange folder with a magnifying glass" width="160"></p>

<h1 align="center">Anything</h1>

<p align="center"><strong>Find any file on your computer as fast as you can type.</strong></p>

<p align="center">
  <a href="https://github.com/PierrunoYT/Anything/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/PierrunoYT/Anything/ci.yml?branch=main&label=CI&logo=github" alt="CI"></a>
  <img src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-0078D4" alt="Platforms: Windows | macOS | Linux">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-4c1" alt="License: GPL-3.0"></a>
</p>

<p align="center">
  <a href="#download">Download</a> ·
  <a href="#features">Features</a> ·
  <a href="docs/user-guide.md">User guide</a> ·
  <a href="#development">Development</a>
</p>

Anything is a free, open-source file search app for Windows, Linux and macOS, in the spirit of
[Everything](https://www.voidtools.com/) and written in Rust. It indexes every file and folder on
your drives once, keeps the index cached, and filters millions of entries on every keystroke.

Anything is one of the open-source desktop apps from [Pierruno](https://pierruno.dev/).

<p align="center"><img src="docs/media/anything-hero.png" alt="Anything main window showing search results"></p>

## Features

- **All drives, one search box.** Results sort by name, path, size or date.
- **Fast NTFS indexing (Windows).** Turn on **⚡ Fast NTFS indexing** and a small elevated helper
  reads each drive's master file table directly, indexing a drive in seconds. The main window never
  needs administrator rights; without the helper, Anything uses a parallel folder scan.
- **Instant startup.** Indexes are cached on disk and refreshed in the background.
- **Live updates (Windows).** New, changed, renamed and deleted files show up while Anything runs,
  usually a second or two after they change, without a re-index or administrator rights.
- **Everything-style queries.** Combine filters, wildcards and operators:

  | Query | Finds |
  | --- | --- |
  | `ext:pdf invoice` | PDFs with "invoice" in the name |
  | `size:>100mb` | files larger than 100 MB |
  | `dm:today` | files modified today |
  | `folder:src` | folders whose name contains `src` |
  | `report !draft` | "report" but not "draft" |
  | `jpg\|png` | either term |
  | `regex:^\d{4}-` | names matching a regular expression |

- **Preview and edit.** Text files open in an inline editor (Ctrl+S saves, keeping the encoding and
  line endings); images, hex dumps and folder listings preview too.
- **Shell actions.** Open, show in folder, Properties, copy path, open in an external editor.
- **Quick search bar (Windows).** Press **Alt+Space** anywhere for a launcher-style search box that
  ranks programs and close matches first. Anything keeps running in the notification area when
  its window is closed.

## Platforms

| | Windows | Linux | macOS |
| --- | :---: | :---: | :---: |
| Folder scan indexing | ✓ | ✓ (from `/`) | ✓ (from `/`) |
| Fast NTFS indexing | ✓ | | |
| Live updates | ✓ | | |
| Quick search bar | ✓ | | |
| Properties dialog | ✓ | | |
| Search, preview, editing | ✓ | ✓ | ✓ |

## Performance

Measured on a machine with 7 drives and 13 million files, without admin rights:

| Task | Time / size |
| --- | --- |
| Folder scan of a 4.2 M-entry SSD | 18.7 s |
| Load that drive from cache | 0.35 s |
| Typical search | 7–90 ms |
| All 13 M entries, unfiltered | 35 ms |
| Memory use | ~1.6 GB |

## Download

Get the latest version from the [Releases page](https://github.com/PierrunoYT/Anything/releases/latest).
Each release has an installer per platform, named `anything-vX.Y.Z-<platform>`, and a
`SHA256SUMS` file to check them:

| Platform | File | Install |
| --- | --- | --- |
| Windows 10/11 (x64) | `anything-vX.Y.Z-windows-x64-setup.exe` | Run it. It installs for all users (one UAC prompt), or only for you without one if you choose so, and adds a Start menu entry and an uninstaller in **Settings → Apps**. |
| macOS 11+ (Apple silicon and Intel) | `anything-vX.Y.Z-macos-universal.dmg` | Open it and drag **Anything** to **Applications**. |
| Debian, Ubuntu (x64) | `anything-vX.Y.Z-linux-x64.deb` | `sudo apt install ./anything-vX.Y.Z-linux-x64.deb` |
| Fedora, openSUSE (x64) | `anything-vX.Y.Z-linux-x64.rpm` | `sudo dnf install ./anything-vX.Y.Z-linux-x64.rpm`, on openSUSE `sudo zypper install --allow-unsigned-rpm ./anything-vX.Y.Z-linux-x64.rpm` |

The Linux packages need glibc 2.35 or newer: Ubuntu 22.04, Debian 12, Fedora 36, openSUSE Leap 15.6
or later versions of them. On Linux the command is `anything`, and the app appears in the desktop's
app menu. The installers are not code-signed yet:

- **Windows:** SmartScreen may warn about an unknown publisher; choose **More info → Run anyway**.
  Use **Fast NTFS indexing** only from an install for all users: it runs `Anything.exe` with
  administrator rights, and in an install only for you, any program you run could replace that file
  first. Updating keeps the kind of install you have; to change it, uninstall Anything first.
- **macOS:** Gatekeeper blocks the first start. Run `xattr -d com.apple.quarantine /Applications/Anything.app`,
  or allow it under **System Settings → Privacy & Security**.

## Build and run

To build from source instead, you need a recent stable [Rust toolchain](https://rustup.rs/).

**Windows**

```powershell
cargo build --release
.\target\release\Anything.exe
```

Click **⚡ Fast NTFS indexing** in the status bar to switch to MFT indexing (one UAC prompt for the
helper).

**Linux** needs the Wayland and xkbcommon development files (Debian/Ubuntu:
`sudo apt install pkg-config libwayland-dev libxkbcommon-dev`). **macOS** needs nothing extra.

```sh
cargo build --release
./target/release/Anything
```

## Documentation

- [User guide](docs/user-guide.md): the window, search syntax, editing, shortcuts and settings
- [Architecture](docs/architecture.md): index layout, MFT reader and search engine
- [Changelog](CHANGELOG.md)

## Development

Changes are committed and pushed straight to `main`, one commit per fix; no pull request or review
is needed. Force pushes to `main` and deleting it are blocked.

Run the same checks as CI before pushing:

```powershell
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo deny check
```

To run the checks on machines of [instabox](https://instabox.sh/docs), as CI does (needs the
`instabox` CLI, signed in):

```sh
# Linux, with uncommitted changes
instabox run --push . --timeout 10m -- 'sudo apt-get update && sudo apt-get install -y pkg-config libwayland-dev libxkbcommon-dev && cargo test --locked'
# Windows, the last commit (Git Bash)
bash .github/windows.sh
```

To run CI's Linux and macOS checks on your working tree, including uncommitted changes, in
[Daytona](https://www.daytona.io/docs) sandboxes (`DAYTONA_API_KEY` must be set):

```powershell
pip install -r tools/daytona/requirements.txt
python tools/daytona/ci.py           # or: linux, macos; --keep leaves the sandboxes running
```

Ctrl+C stops the checks and deletes the sandboxes (`--keep` keeps them). `--macos-region` picks
the region of your Mac reservation (`mac_models.catalog()` lists them).

The macOS sandbox runs on a Mac reserved by your Daytona organization; without a reservation
(or auto-reserve) it fails with `NO_ACTIVE_RESERVATION`.

To benchmark against a real drive:

```powershell
$env:ANYTHING_BENCH_ROOT = "D:\"; cargo test --release bench_real_drive -- --ignored --nocapture
```

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs on instabox machines; `instabox ci`
lists its jobs. The Windows machine starts from the snapshot `alp-windows-2` of the workspace, with
the key in the repository secret `INSTABOX_API_KEY`; pull requests get no key and use GitHub's Windows
machines. CI builds, lints and tests on Windows (debug and release), Linux and macOS. It also starts
the app on each: on Windows and Linux it searches for a file with the keyboard, on macOS, where that
needs the user's permission, it only checks that the app keeps running and writes its index
([`live.ps1`](.github/live.ps1), [`live.sh`](.github/live.sh)). And it checks dependencies with
`cargo deny` (policy in [`deny.toml`](deny.toml)) and `cargo audit`. It also runs weekly so new
advisories show up between pushes. Third-party actions are pinned to commit SHAs; Dependabot keeps them and the crates in
`Cargo.lock` current.

### Releasing

Versions follow [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html). To release:

1. Move the `[Unreleased]` entries in `CHANGELOG.md` to `## [X.Y.Z] - YYYY-MM-DD` and set
   `version` in `Cargo.toml` to `X.Y.Z`; commit and push.
2. Tag the commit and push the tag:
   `git tag -a vX.Y.Z -m "Anything vX.Y.Z"; git push origin vX.Y.Z`

The tag starts [`.github/workflows/release.yml`](.github/workflows/release.yml), which checks the
tag matches `Cargo.toml`, builds the installers, and publishes a GitHub Release with them,
`SHA256SUMS`, and the changelog section as its notes. A version with a `-` (`1.0.0-rc.1`) is
published as a pre-release, not as the latest release; the Linux packages write it `1.0.0~rc.1`,
which package managers sort before `1.0.0`. The installer sources are in `packaging/`
(Inno Setup script, macOS `Info.plist`, Linux `.desktop` file) and `Cargo.toml`
(`[package.metadata.deb]`, `[package.metadata.generate-rpm]`). Running the workflow by hand
(**Actions → Release → Run workflow**) builds the installers as artifacts without publishing.

## License

Anything is free software, licensed under the [GNU General Public License v3.0 or later](LICENSE).
It comes with no warranty; see [LICENSE](LICENSE) for details.
