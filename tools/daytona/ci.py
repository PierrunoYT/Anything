"""Run CI's Linux and macOS checks on the local working tree in Daytona sandboxes.

Uploads every tracked and untracked (not ignored) file, so uncommitted changes are tested
without pushing. Needs DAYTONA_API_KEY; DAYTONA_V2_API_URL optionally picks a regional API.

    python tools/daytona/ci.py            # Linux and macOS in parallel
    python tools/daytona/ci.py linux      # one platform
    python tools/daytona/ci.py --keep     # leave the sandboxes running afterwards
    python tools/daytona/ci.py macos --macos-region us-east-iad-1
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

from daytona import Daytona
from daytona.v2 import ConnectionError as DaytonaConnectionError
from daytona.v2 import ImageBuilder, Resources

ROOT = Path(__file__).resolve().parents[2]

# Same steps as .github/workflows/ci.yml.
CHECKS = """
cargo check --locked --all-targets --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
"""

# Linux: the Rust image plus the packages CI's Linux job installs.
LINUX_IMAGE = ImageBuilder.from_registry("rust:1-bookworm").run_commands(
    "apt-get update && apt-get install -y --no-install-recommends pkg-config libwayland-dev"
    " libxkbcommon-dev && rm -rf /var/lib/apt/lists/*",
    "rustup component add clippy",
)

# macOS: the base image has Homebrew and Xcode but no Rust.
MACOS_SETUP = """
command -v rustup >/dev/null 2>&1 || [ -x "$HOME/.cargo/bin/rustup" ] ||
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -c clippy
. "$HOME/.cargo/env"
"""

START_TIMEOUT = 600  # seconds; a macOS VM boots far slower than a container

# A dropped log stream is resumed this many times in a row, with this pause in seconds between.
RECONNECTS = 24
RECONNECT_DELAY = 5

# The default Linux shape runs out of memory linking and running the tests. 2 cores = 4 vCPUs;
# memory and disk in GiB.
LINUX_RESOURCES = Resources(cpu=2, cpu_max=2, memory=8, memory_max=8, disk=20, disk_max=20)


class Sandboxes:
    """The sandboxes in use. Each is deleted (or kept, with `--keep`) once: by the thread that
    runs its checks, or on Ctrl+C by the main thread, which also ends what that thread waits for.
    """

    def __init__(self, keep: bool) -> None:
        self.keep = keep
        self.stopping = threading.Event()
        self._lock = threading.Lock()
        self._running: dict[str, object] = {}

    def add(self, platform: str, sandbox) -> None:
        with self._lock:
            self._running[platform] = sandbox

    def release(self, platform: str) -> bool:
        """Delete or keep the platform's sandbox. False if there is none, or not any more."""
        with self._lock:
            sandbox = self._running.pop(platform, None)
        if sandbox is None:
            return False
        if self.keep:
            print(f"[{platform}] kept sandbox {sandbox.id}", flush=True)
            return True
        try:
            sandbox.delete()
        except Exception as error:  # still running and billed: say which one
            print(f"[{platform}] could not delete sandbox {sandbox.id}: {error!r}", flush=True)
        return True

    def stop(self, threads: dict[str, threading.Thread]) -> None:
        """Release every sandbox, also one that is still being created, and end the checks."""
        self.stopping.set()
        # Without a sandbox, a thread is still creating it, or is deleting it already.
        busy = [thread for platform, thread in threads.items() if not self.release(platform)]
        wait_for(busy, START_TIMEOUT)


def wait_for(threads: list[threading.Thread], timeout: float = float("inf")) -> None:
    """Join `threads`. In short steps, as Windows does not deliver Ctrl+C during a join."""
    end = time.monotonic() + timeout
    while any(t.is_alive() for t in threads) and time.monotonic() < end:
        for t in threads:
            t.join(0.2)


def pack_tree() -> Path:
    """Tar the working tree as git sees it, skipping ignored files such as target/."""
    names = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=ROOT, check=True, capture_output=True,
    ).stdout.decode().split("\0")
    fd, path = tempfile.mkstemp(suffix=".tar.gz")
    with os.fdopen(fd, "wb") as out, tarfile.open(fileobj=out, mode="w:gz") as tar:
        for name in names:
            # Deleted but not yet committed files are still listed.
            if name and (ROOT / name).is_file():
                tar.add(ROOT / name, arcname=name)
    return Path(path)


def create(daytona: Daytona, platform: str, macos_region: str | None):
    labels = {"project": "anything", "purpose": "ci"}
    if platform == "linux":
        return daytona.v2.create_from_build(LINUX_IMAGE, labels=labels, resources=LINUX_RESOURCES)
    return daytona.v2.create_macos("base-macos", region=macos_region, labels=labels)


def run(sandbox, script: str, cwd: str, label: str, stopping: threading.Event) -> int:
    """Run `script` under bash, print its output line by line with `label`, return its exit code."""
    handle = sandbox.process.start(f"set -eu\n{script}", cwd=cwd, shell="bash")
    cursor, partial, result, drops = None, "", None, 0
    while result is None:
        try:
            for event in handle.stream_logs(cursor=cursor):
                cursor, drops = event.cursor, 0
                if event.type == "log":
                    *lines, partial = (partial + event.frame.data).split("\n")
                    for line in lines:
                        print(f"[{label}] {line}", flush=True)
                elif event.type == "state":
                    result = event.result
            if result is None:  # stream ended without a state event
                result = handle.wait()
        except DaytonaConnectionError:  # not Python's own ConnectionError
            drops += 1
            # The pause ends early on Ctrl+C; otherwise resume from the last cursor.
            if drops > RECONNECTS or stopping.wait(RECONNECT_DELAY):
                raise
    if partial:
        print(f"[{label}] {partial}", flush=True)
    return -1 if result.exit_code is None else result.exit_code  # None: ended by a signal


def check(
    daytona: Daytona,
    platform: str,
    macos_region: str | None,
    tarball: Path,
    sandboxes: Sandboxes,
    results: dict,
) -> None:
    try:
        print(f"[{platform}] creating sandbox", flush=True)
        # Added before waiting, so a sandbox that never starts is deleted below as well.
        sandbox = create(daytona, platform, macos_region)
        sandboxes.add(platform, sandbox)
        if sandboxes.stopping.is_set():
            return
        sandbox.wait(timeout=START_TIMEOUT)
        print(f"[{platform}] sandbox {sandbox.id} is {sandbox.state}", flush=True)
        home = sandbox.exec('printf %s "$HOME"').stdout
        sandbox.fs.upload_file(tarball, f"{home}/anything.tar.gz")
        workdir = f"{home}/anything"
        unpack = f"rm -rf {workdir} && mkdir {workdir} && tar -xzf {home}/anything.tar.gz -C {workdir}"
        setup = MACOS_SETUP if platform == "macos" else ""
        script = f"{unpack}\n{setup}\ncd {workdir}\n{CHECKS}"
        results[platform] = run(sandbox, script, home, platform, sandboxes.stopping)
    except Exception as error:  # report per platform; the other one keeps running
        if not sandboxes.stopping.is_set():
            print(f"[{platform}] failed: {error!r}", flush=True)
        results[platform] = -1
    finally:
        sandboxes.release(platform)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    # No list as the default: Python 3.12 and older check it as one choice and reject it.
    parser.add_argument("platforms", nargs="*", choices=["linux", "macos"], help="default: both")
    parser.add_argument("--keep", action="store_true", help="don't delete the sandboxes afterwards")
    parser.add_argument(
        "--macos-region",
        help="region of the Mac reservation (e.g. us-east-iad-1); default: the API's choice",
    )
    args = parser.parse_args()
    platforms = args.platforms or ["linux", "macos"]
    if not os.environ.get("DAYTONA_API_KEY"):
        sys.exit("Set DAYTONA_API_KEY (app.daytona.io > Keys).")

    tarball = pack_tree()
    results: dict[str, int] = {}
    sandboxes = Sandboxes(args.keep)
    try:
        with Daytona() as daytona:
            # Daemons: after Ctrl+C, one that is stuck must not keep the program running.
            threads = {
                p: threading.Thread(
                    target=check,
                    args=(daytona, p, args.macos_region, tarball, sandboxes, results),
                    daemon=True,
                )
                for p in dict.fromkeys(platforms)
            }
            try:
                for t in threads.values():
                    t.start()
                wait_for(list(threads.values()))
            except KeyboardInterrupt:
                print("Stopping; Ctrl+C again may leave sandboxes running.", flush=True)
                sandboxes.stop(threads)
                return 130
    finally:
        tarball.unlink()

    for platform, code in results.items():
        print(f"{platform}: {'passed' if code == 0 else f'FAILED ({code})'}")
    return 0 if results and all(code == 0 for code in results.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
