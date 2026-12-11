<#
.SYNOPSIS
Launch a desktop app window, capture a screenshot, and optionally hover/click a client coordinate.

.DESCRIPTION
Slint winit backend ignores synthetic cursor movement, so hover and click are delivered with PostMessage.
Coordinates are client-relative pixels, packed as (y << 16) | (x & 0xFFFF).

If the launched process hands off to another process (e.g. Windows 11 notepad), the window is
located by image name instead of by the PID returned from Start-Process.

.EXAMPLE
pwsh -File slint-probe.ps1 -ExePath .\target\ui-check-1\app.exe -ShotPath .\target\shot-1.png

.EXAMPLE
pwsh -File slint-probe.ps1 -ExePath .\target\ui-check-1\app.exe -Hover 220,180 -Click -ShotPath .\target\shot-hover.png
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$ExePath,
    [string]$ShotPath,
    [int[]]$Hover,
    [switch]$Click,
    [int]$SettleMs = 1500,
    [int]$WindowTimeoutMs = 15000,
    [int]$KeepRunningSeconds = 0,
    [switch]$LeaveRunning
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$cs = 'using System; using System.Runtime.InteropServices; public class SlintProbe { [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; } [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam); [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd); [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect); }'
Add-Type -TypeDefinition $cs

function New-MouseLParam([int]$x, [int]$y) {
    return [IntPtr](($y -shl 16) -bor ($x -band 0xFFFF))
}

$exe = (Resolve-Path -LiteralPath $ExePath).Path
$imageName = [System.IO.Path]::GetFileNameWithoutExtension($exe)
$launchTime = Get-Date
$started = Start-Process -FilePath $exe -PassThru
Start-Sleep -Milliseconds $SettleMs

$deadline = (Get-Date).AddMilliseconds($WindowTimeoutMs)
$target = $null
while ((Get-Date) -lt $deadline) {
    foreach ($cand in @(Get-Process -Name $imageName -ErrorAction SilentlyContinue)) {
        if ($cand.MainWindowHandle -ne [IntPtr]::Zero) { $target = $cand; break }
    }
    if ($target) { break }
    Start-Sleep -Milliseconds 250
}
if (-not $target) { throw "No window appeared for image name '$imageName' within ${WindowTimeoutMs}ms" }
$hwnd = $target.MainWindowHandle
[void][SlintProbe]::SetForegroundWindow($hwnd)
Start-Sleep -Milliseconds 400

# Only the process this probe launched, or a successor it handed off to, is ours
# to stop. A pre-existing instance may own the window when single-instance
# handoff focuses it instead of opening a second window.
$ownedPids = [System.Collections.Generic.HashSet[int]]::new()
[void]$ownedPids.Add($started.Id)
if ($target.Id -ne $started.Id) {
    try {
        if ($target.StartTime -ge $launchTime.AddSeconds(-1)) {
            [void]$ownedPids.Add($target.Id)
        }
    } catch { }
}

if ($Hover) {
    [void][SlintProbe]::PostMessage($hwnd, 0x0200, [IntPtr]::Zero, (New-MouseLParam $Hover[0] $Hover[1]))
    Start-Sleep -Milliseconds 500
    if ($Click) {
        [void][SlintProbe]::PostMessage($hwnd, 0x0201, [IntPtr]1, (New-MouseLParam $Hover[0] $Hover[1]))
        Start-Sleep -Milliseconds 80
        [void][SlintProbe]::PostMessage($hwnd, 0x0202, [IntPtr]::Zero, (New-MouseLParam $Hover[0] $Hover[1]))
        Start-Sleep -Milliseconds 600
    }
}

if ($ShotPath) {
    $rect = New-Object SlintProbe+RECT
    [void][SlintProbe]::GetWindowRect($hwnd, [ref]$rect)
    $w = $rect.Right - $rect.Left
    $h = $rect.Bottom - $rect.Top
    $bmp = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bmp.Size)
    $g.Dispose()
    $dir = Split-Path -Parent $ShotPath
    if ($dir -and -not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $bmp.Save($ShotPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Output "shot=$ShotPath size=${w}x${h}"
}

if ($KeepRunningSeconds -gt 0) { Start-Sleep -Seconds $KeepRunningSeconds }
if (-not $LeaveRunning) {
    foreach ($ownedPid in $ownedPids) {
        if (-not (Get-Process -Id $ownedPid -ErrorAction SilentlyContinue)) { continue }
        try { Stop-Process -Id $ownedPid -Force -ErrorAction Stop; Write-Output "stopped pid=$ownedPid" } catch { }
    }
}
Write-Output "window=$hwnd pid=$($target.Id)"
