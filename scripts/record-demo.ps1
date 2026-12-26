# True Stereo — 1-Click Live Window Screenshot & Demo GIF Recorder
# Run this from your desktop PowerShell while True Stereo is open to generate:
#   assets/screenshot.png  (HD screenshot of the True Stereo window only)
#   assets/demo.gif        (Smooth animated GIF showing live VU meters & telemetry)
param(
    [string]$FfmpegPath = "ffmpeg"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$OutDir = Join-Path $RepoRoot "assets"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$framesDir = Join-Path $env:TEMP "true_stereo_demo_frames"
if (Test-Path $framesDir) { Remove-Item -Recurse -Force $framesDir }
New-Item -ItemType Directory -Force -Path $framesDir | Out-Null

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class TrueStereoWinCap {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }

    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern int GetWindowTextW(IntPtr hWnd, StringBuilder lpString, int nMaxCount);

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);

    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr hWnd);

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

    [DllImport("user32.dll")]
    public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdcBlt, uint nFlags);

    public static IntPtr FindMainWindow(uint[] targetPids) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((hWnd, lParam) => {
            if (!IsWindowVisible(hWnd)) {
                return true;
            }
            uint pid;
            GetWindowThreadProcessId(hWnd, out pid);
            if (Array.IndexOf(targetPids, pid) < 0) {
                return true;
            }
            var sb = new StringBuilder(256);
            GetWindowTextW(hWnd, sb, sb.Capacity);
            if (sb.ToString().StartsWith("True Stereo ")) {
                found = hWnd;
                return false;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
"@

$targetPids = @(Get-Process -Name "true-stereo" -ErrorAction SilentlyContinue | ForEach-Object { [uint32]$_.Id })
if ($targetPids.Count -eq 0) {
    Write-Error "Please open True Stereo main window first, then run this script again."
    exit 1
}

$hwnd = [TrueStereoWinCap]::FindMainWindow($targetPids)
if ($hwnd -eq [IntPtr]::Zero) {
    Write-Error "Please show the True Stereo main window (not hidden in tray), then run this script again."
    exit 1
}

[void][TrueStereoWinCap]::ShowWindow($hwnd, 9) # SW_RESTORE
Start-Sleep -Milliseconds 400

$rect = New-Object TrueStereoWinCap+RECT
[void][TrueStereoWinCap]::GetWindowRect($hwnd, [ref]$rect)
$w = $rect.Right - $rect.Left
$h = $rect.Bottom - $rect.Top
if ($w -le 0 -or $h -le 0) {
    Write-Error "Invalid window dimensions (${w}x${h}). Ensure the window is visible and not minimized."
    exit 1
}
Write-Host "Recording True Stereo window (${w}x${h}) for ~4 seconds..." -ForegroundColor Cyan

$frameCount = 44
for ($f = 0; $f -lt $frameCount; $f++) {
    $bmp = New-Object System.Drawing.Bitmap($w, $h, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    [void][TrueStereoWinCap]::PrintWindow($hwnd, $hdc, 2) # PW_RENDERFULLCONTENT
    $g.ReleaseHdc($hdc)
    $g.Dispose()

    $framePath = Join-Path $framesDir ("frame_{0:D3}.png" -f $f)
    $bmp.Save($framePath, [System.Drawing.Imaging.ImageFormat]::Png)
    if ($f -eq 15) {
        $bmp.Save((Join-Path $OutDir "screenshot.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    }
    $bmp.Dispose()
    Start-Sleep -Milliseconds 85
}

$gifOut = Join-Path $OutDir "demo.gif"
$palette = Join-Path $framesDir "palette.png"
$inputPattern = Join-Path $framesDir "frame_%03d.png"

$prevEap = $ErrorActionPreference
$ErrorActionPreference = "Continue"
& $FfmpegPath -y -framerate 12 -i $inputPattern -vf "scale=780:-1:flags=lanczos,palettegen=max_colors=128:stats_mode=diff" $palette 2>$null
$ff1 = $LASTEXITCODE
if ($ff1 -ne 0) {
    $ErrorActionPreference = $prevEap
    Remove-Item -Recurse -Force $framesDir -ErrorAction SilentlyContinue
    Write-Error "ffmpeg palettegen failed with exit code $ff1"
    exit $ff1
}
& $FfmpegPath -y -framerate 12 -i $inputPattern -i $palette -lavfi "scale=780:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" $gifOut 2>$null
$ff2 = $LASTEXITCODE
$ErrorActionPreference = $prevEap
if ($ff2 -ne 0) {
    Remove-Item -Recurse -Force $framesDir -ErrorAction SilentlyContinue
    Write-Error "ffmpeg paletteuse failed with exit code $ff2"
    exit $ff2
}

Remove-Item -Recurse -Force $framesDir -ErrorAction SilentlyContinue
Write-Host "Done! Saved assets/screenshot.png and assets/demo.gif" -ForegroundColor Green
