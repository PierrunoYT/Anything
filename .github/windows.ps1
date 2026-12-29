# The Windows part of `windows.sh`: runs CI's checks on the desktop of the machine, as some tests and
# the app itself need one. Writes the output to C:\checks.log and then the exit code to C:\checks.code.
$env:PATH += ";$env:USERPROFILE\.cargo\bin"
Set-Location (Join-Path $PSScriptRoot '..')

$code = 0
foreach ($command in @(
        'rustup update stable --no-self-update'
        'cargo clippy --locked --all-targets --all-features -- -D warnings'
        'cargo test --locked --all-features'
        # Overflow checks are off in release builds, so wrapping bugs can behave differently there.
        'cargo test --locked --all-features --release'
        'cargo build --locked --release'
        'powershell -NoProfile -ExecutionPolicy Bypass -File .github\live.ps1'
    )) {
    cmd /c "echo ^> $command>> C:\checks.log & $command >> C:\checks.log 2>&1"
    $code = $LASTEXITCODE
    if ($code -ne 0) { break }
}
Set-Content C:\checks.code $code
