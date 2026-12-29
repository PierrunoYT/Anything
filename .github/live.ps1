# Starts the release build on Windows and uses it with the keyboard: finds a file from before the start
# and one created afterwards, and copies their paths. Needs a signed-in desktop that nobody else uses.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms

$exe = Join-Path $PSScriptRoot '..\target\release\Anything.exe' | Resolve-Path
$folder = New-Item -ItemType Directory "C:\anything-live-$PID"
$shell = New-Object -ComObject WScript.Shell
# Its own folders for the index and the settings: a recent index would be used as it is.
$env:LOCALAPPDATA = (New-Item -ItemType Directory (Join-Path $folder 'local')).FullName
$env:APPDATA = (New-Item -ItemType Directory (Join-Path $folder 'roaming')).FullName

function Find-WithAnything($path) {
    # Again until the drive is indexed.
    foreach ($try in 1..60) {
        if ($app.HasExited) { throw "Anything ended with exit code $($app.ExitCode)" }
        [void]$shell.AppActivate($app.Id)
        Start-Sleep -Milliseconds 500
        Set-Clipboard 'nothing copied'
        [Windows.Forms.SendKeys]::SendWait('^f^a' + (Split-Path -Leaf $path))
        Start-Sleep -Seconds 2
        [Windows.Forms.SendKeys]::SendWait('{DOWN}')
        Start-Sleep -Seconds 1
        [Windows.Forms.SendKeys]::SendWait('^+c')
        Start-Sleep -Seconds 1
        $found = Get-Clipboard
        if ($found -eq $path) {
            "Anything found $found"
            return
        }
    }
    throw "$path was not found (last copied: '$found')"
}

$before = Join-Path $folder 'live-check-before.txt'
$after = Join-Path $folder 'live-check-after.txt'
Set-Content $before 'live check'
$app = Start-Process $exe -PassThru
try {
    foreach ($try in 1..60) {
        $app.Refresh()
        if ($app.HasExited) { throw "Anything ended with exit code $($app.ExitCode)" }
        if ($app.MainWindowHandle -ne 0) { break }
        Start-Sleep -Seconds 1
    }
    if ($app.MainWindowHandle -eq 0) { throw 'No window after a minute' }
    Find-WithAnything $before
    Set-Content $after 'live check'
    Find-WithAnything $after
} finally {
    Stop-Process -InputObject $app -Force -ErrorAction SilentlyContinue
    $app.WaitForExit()
    Remove-Item -Recurse -Force $folder
}
