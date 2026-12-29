#!/bin/bash
# Starts the release build and uses it, on Linux and macOS (`live.ps1` does the same on Windows):
#   bash .github/live.sh
# Linux: searches for a file with the keyboard and copies its path, on a virtual screen. Needs
# xvfb, xdotool, xclip and libxkbcommon-x11-0. macOS lets no other program press keys or look at the
# screen without the user's permission, so there it only checks that the app runs and indexes.
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ $(uname) == Linux && ${1:-} != --on-screen ]]; then
  cargo build --locked --release
  exec xvfb-run --auto-servernum --server-args="-screen 0 1280x800x24" bash .github/live.sh --on-screen
fi

folder=$(mktemp -d "$HOME/anything-live-XXXXXX")
app=
mkdir "$folder/home"
trap '[[ -z $app ]] || { kill "$app"; wait "$app"; } 2> /dev/null || true; rm -rf "$folder"' EXIT

fail() {
  echo "$1" >&2
  cat "$folder/log" >&2
  exit 1
}

# With its own folders for the index and the settings: a recent index would be used as it is.
start() {
  env HOME="$folder/home" XDG_CACHE_HOME="$folder/home/cache" XDG_DATA_HOME="$folder/home/data" \
    target/release/Anything > "$folder/log" 2>&1 &
  app=$!
}

if [[ $(uname) == Darwin ]]; then
  cargo build --locked --release
  index="$folder/home/Library/Caches/Anything/index/root.idx"
  start
  for ((i = 0; i < 180; i++)); do
    kill -0 "$app" 2> /dev/null || fail "Anything ended"
    [[ ! -s $index ]] || break
    sleep 1
  done
  [[ -s $index ]] || fail "No index after three minutes"
  sleep 5
  kill -0 "$app" 2> /dev/null || fail "Anything ended after indexing"
  echo "Anything runs and has indexed the disk ($(wc -c < "$index") bytes)"
  exit
fi

name=live-check-$$.txt
echo "live check" > "$folder/$name"
start
window=$(timeout 60 xdotool search --sync --onlyvisible --name '^Anything$' | head -1) || fail "No window"
# Again until the disk is indexed.
for ((i = 0; i < 60; i++)); do
  kill -0 "$app" 2> /dev/null || fail "Anything ended"
  xdotool windowfocus "$window" key ctrl+f key ctrl+a type "$name"
  sleep 1
  xdotool key Down
  sleep 0.5
  xdotool key ctrl+shift+c
  sleep 0.5
  found=$(timeout 5 xclip -selection clipboard -out 2> /dev/null || true)
  if [[ $found == "$folder/$name" ]]; then
    echo "Anything found $found"
    exit
  fi
  sleep 1
done
fail "The file was not found (last copied: '$found')"
