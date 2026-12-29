#!/bin/bash
# Runs CI's Windows checks of the current commit on a Windows machine of instabox.sh, which has no
# ready GitHub Actions jobs for Windows as it has for Linux and macOS:
#   bash .github/windows.sh
# Needs the `instabox` CLI, signed in or with INSTABOX_API_KEY. The machine starts from a snapshot
# with Rust and the Visual C++ build tools, and is deleted at the end.
set -euo pipefail

snapshot=alp-windows-2
box=anything-windows-${GITHUB_RUN_ID:-$$}-${GITHUB_RUN_ATTEMPT:-1}
source=$(mktemp -d)
trap 'rm -rf "$source"; instabox rm --yes "$box" > /dev/null 2>&1 || true' EXIT

# The machine also goes if this script is killed.
instabox create --name "$box" --snapshot "$snapshot" --delete-after 1h --auto-suspend 0 --secrets none --no-vault \
  --ready-timeout 10m > /dev/null
git -c core.autocrlf=false archive --format=tar.gz -o "$source/source.tgz" HEAD
instabox push "$box" "$source/source.tgz" /c/Users/dev/source.tgz > /dev/null
# `exec` has no desktop, so a scheduled task runs the checks on the one of the signed-in user.
instabox exec "$box" --timeout 300 -- '
  mkdir -p /c/anything && tar -xzf /c/Users/dev/source.tgz -C /c/anything && touch /c/anything/checks.log
  until tasklist | grep -qi explorer.exe; do sleep 2; done
  export MSYS_NO_PATHCONV=1
  schtasks /create /f /tn checks /sc once /st 23:59 /it /tr "powershell -NoProfile -ExecutionPolicy Bypass -File C:\\anything\\.github\\windows.ps1"
  schtasks /run /tn checks' > /dev/null

# Prints the output as it comes, until the exit code is there.
lines=0
for ((i = 0; i < 240; i++)); do
  output=$(instabox exec "$box" --timeout 60 -- "
    sleep 10
    code=\$(cat /c/anything/checks.code 2> /dev/null | tr -d '\r\n')
    tail -n +$((lines + 1)) /c/anything/checks.log | tr -cd '\11\12\40-\176'
    echo \"code=\$code\"")
  code=${output##*code=}
  output=${output%code=*}
  if [[ -n $output ]]; then
    printf '%s' "$output"
    lines=$((lines + $(printf '%s' "$output" | wc -l)))
  fi
  [[ -z $code ]] || exit "$code"
done
echo "The checks did not end in time" >&2
exit 1
