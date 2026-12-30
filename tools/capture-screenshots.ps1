<#
.SYNOPSIS
    Refreshes the Ferrum Chess documentation screenshots and demo GIF.

.DESCRIPTION
    Drives the real Ferrum Chess executable through its user interface and
    writes the files in docs/screenshots/:

        play-stockfish.png, local-game.png, analysis-review.png,
        library-history.png, settings.png  (client-area PNG captures)
        screens-demo.gif                   (7-frame, 900x600 demo loop)

    The run is deterministic and isolated:

    * the debug executable is built with `cargo build` unless -Exe is given;
    * tools/uci-demo-stub.rs is compiled with rustc into a temporary stub used
      as the Stockfish stand-in through FERRUM_STOCKFISH;
    * APPDATA is pointed at a temporary profile seeded with fixed demo history
      and saved-session records, so no personal data is read or written;
    * clicks are posted as window messages at the coordinates of the fixed
      1200x800 logical layout (no desktop cursor or foreground window needed);
    * the client area is captured with PrintWindow(PW_RENDERFULLCONTENT), so
      the window may be partly off-screen or covered by other windows;
    * ffmpeg turns the GIF frames into screens-demo.gif.

    The client area is always 1200x800 logical pixels; its pixel size follows
    the display scaling of the machine running the script: 1500x1000 pixels at
    125 % scaling, 1200x800 at 100 % scaling (the GitHub-hosted runner).

    Everything is staged in a temporary directory and copied to the output
    directory only after every file has been produced successfully.

.PARAMETER Exe
    Path to an already built ferrum-chess.exe (relative paths are resolved
    against the current directory). When omitted the script runs
    `cargo build` and uses target/debug/ferrum-chess.exe.

.PARAMETER OutDir
    Directory that receives the six output files (relative paths are resolved
    against the current directory). Defaults to docs/screenshots next to the
    repository root.

.PARAMETER KeepTemp
    Keep the temporary profile, logs and GIF frames after the run (their path
    is printed).

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools/capture-screenshots.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools/capture-screenshots.ps1 -Exe target\debug\ferrum-chess.exe -OutDir target\screenshots-check
#>
[CmdletBinding()]
param(
    [string]$Exe,
    [string]$OutDir,
    [switch]$KeepTemp
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------
# Paths and state
# ---------------------------------------------------------------------------

$script:RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$script:StubSource = Join-Path $PSScriptRoot 'uci-demo-stub.rs'
$script:TempRoot = $null
$script:StageDir = $null
$script:GifDir = $null
$script:LogPath = $null
$script:AppExe = $null
$script:StubExe = $null
$script:Ffmpeg = $null
$script:OutputDir = $null
$script:AppProcess = $null
$script:Hwnd = [IntPtr]::Zero
$script:RunNumber = 0
$script:AppOutLog = $null
$script:AppErrLog = $null
$script:Dpi = 96
$script:RefToPx = 1.0
$script:ClientW = 1200
$script:ClientH = 800
$script:AnchorX = 0
$script:AnchorY = 0

# The click coordinates below were recorded in the 1500x1000 client area a
# 125 % (120 DPI) display produces for the fixed 1200x800 logical layout.
# Ref() maps them to the physical pixels of the current display scaling.
$script:Nav = @{
    Stockfish = @(901, 46)
    Local     = @(1071, 46)
    Analysis  = @(1199, 46)
    Library   = @(1304, 46)
    Settings  = @(1420, 46)
}
$script:ScreenTitle = @{
    Stockfish = 'Play vs Stockfish'
    Local     = 'Local game'
    Analysis  = 'Analysis'
    Library   = 'Library'
    Settings  = 'Settings'
}

# 1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d3 d6 6. Nbd2 Be6 7. Bb3 Bxb3
$script:StockfishMoves = @(
    '4,2,4,4', '6,1,5,3', '5,1,2,4', '2,2,2,3', '3,2,3,3', '1,1,3,2', '2,4,1,3'
)
# 1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6
$script:LocalMoves = @(
    '4,2,4,4', '4,7,4,5', '6,1,5,3', '1,8,2,6', '5,1,1,5', '0,7,0,6', '1,5,0,4', '6,8,5,6'
)
# 1. e4 e5 2. Nf3
$script:GifLocalMoves = @('4,2,4,4', '4,7,4,5', '6,1,5,3')

# Fixed demo records written into the isolated profile (same content as the
# records used for the 0.8.0 screenshots; timestamps are fixed so the UTC
# dates shown in Library, Settings and the Lists never change).
$script:DemoGames = @(
    @{ Name = 'demo-game-1.json'; Json = '{"format": 1, "timestamp_ms": 1797792120000, "mode": "Stockfish", "pgn": "1. e4 e5 2. Bc4 Nc6 3. Qh5 Nf6 4. Qxf7# 1-0"}' }
    @{ Name = 'demo-game-2.json'; Json = '{"format": 1, "timestamp_ms": 1797595800000, "mode": "Local", "pgn": "1. f3 e5 2. g4 Qh4# 0-1"}' }
    @{ Name = 'demo-game-3.json'; Json = '{"format": 1, "timestamp_ms": 1797366600000, "mode": "Local", "pgn": "1. e4 e5 2. Nf3 Nf6 3. Nxe5 d6 4. Nf3 Nxe4 5. d4 d5 1/2-1/2"}' }
)
$script:DemoSessions = @(
    @{ Name = 'demo-session-1.json'; Json = '{"format": 1, "timestamp_ms": 1797844500000, "pgn": "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 *", "mode": "Stockfish", "player": "White", "flipped": false, "depth": 10}' }
    @{ Name = 'demo-session-2.json'; Json = '{"format": 1, "timestamp_ms": 1797714300000, "pgn": "1. d4 d5 2. c4 e6 3. Nc3 Nf6 *", "mode": "Local", "player": "Black", "flipped": true, "depth": 10}' }
)
$script:OutputNames = @(
    'play-stockfish.png', 'local-game.png', 'analysis-review.png',
    'library-history.png', 'settings.png', 'screens-demo.gif'
)

function Write-Log {
    param([string]$Message)
    $line = '[{0}] {1}' -f (Get-Date -Format 'HH:mm:ss'), $Message
    Write-Host $line
    if ($script:LogPath) {
        Add-Content -LiteralPath $script:LogPath -Value $line -Encoding UTF8
    }
}

# ---------------------------------------------------------------------------
# Win32 helpers (C# 5 syntax only: Windows PowerShell 5.1 compiles with the
# .NET Framework C# 5 compiler)
# ---------------------------------------------------------------------------

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class FerrumShot
{
    public delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);

    [DllImport("user32.dll")] static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int max);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextLength(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr hwnd, IntPtr after, int x, int y, int cx, int cy, uint flags);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr hwnd);
    [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr hwnd, IntPtr hdc);
    [DllImport("user32.dll")] static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);
    [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleDC(IntPtr hdc);
    [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleBitmap(IntPtr hdc, int width, int height);
    [DllImport("gdi32.dll")] static extern IntPtr SelectObject(IntPtr hdc, IntPtr obj);
    [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr obj);
    [DllImport("gdi32.dll")] static extern bool DeleteDC(IntPtr hdc);
    [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] static extern bool GetCursorPos(out POINT point);
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr hwnd, ref POINT point);

    // PowerShell 5.1 is DPI-unaware by default, which virtualises window
    // rectangles, PrintWindow output and mouse coordinates on scaled
    // displays. Make this process per-monitor DPI aware (v2) so every Win32
    // call below works in real physical pixels.
    public static void EnableDpiAwareness()
    {
        try
        {
            if (SetProcessDpiAwarenessContext(new IntPtr(-4))) { return; }
        }
        catch (EntryPointNotFoundException)
        {
        }
        SetProcessDPIAware();
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }

    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int X, Y; }

    public static string Title(IntPtr hwnd)
    {
        int length = GetWindowTextLength(hwnd);
        StringBuilder text = new StringBuilder(Math.Max(length + 1, 256));
        GetWindowText(hwnd, text, text.Capacity);
        return text.ToString();
    }

    // Visible top-level windows of a process as "hwnd|title" rows.
    public static string[] VisibleWindows(uint pid)
    {
        List<string> rows = new List<string>();
        EnumWindows(delegate(IntPtr hwnd, IntPtr lParam)
        {
            uint owner;
            GetWindowThreadProcessId(hwnd, out owner);
            if (owner == pid && IsWindowVisible(hwnd))
            {
                rows.Add(hwnd.ToInt64().ToString() + "|" + Title(hwnd));
            }
            return true;
        }, IntPtr.Zero);
        return rows.ToArray();
    }

    public static int ClientWidth(IntPtr hwnd)
    {
        RECT rect;
        if (!GetClientRect(hwnd, out rect)) { return -1; }
        return rect.Right - rect.Left;
    }

    public static int ClientHeight(IntPtr hwnd)
    {
        RECT rect;
        if (!GetClientRect(hwnd, out rect)) { return -1; }
        return rect.Bottom - rect.Top;
    }

    public static int OuterWidth(IntPtr hwnd)
    {
        RECT rect;
        if (!GetWindowRect(hwnd, out rect)) { return -1; }
        return rect.Right - rect.Left;
    }

    public static int OuterHeight(IntPtr hwnd)
    {
        RECT rect;
        if (!GetWindowRect(hwnd, out rect)) { return -1; }
        return rect.Bottom - rect.Top;
    }

    public static uint Dpi(IntPtr hwnd)
    {
        return GetDpiForWindow(hwnd);
    }

    // Moves/resizes without activating, changing z-order or triggering a menu loop.
    public static bool Place(IntPtr hwnd, int x, int y, int width, int height)
    {
        return SetWindowPos(hwnd, IntPtr.Zero, x, y, width, height, 0x0014);
    }

    // Moves without resizing, changing z-order or activating.
    public static bool Move(IntPtr hwnd, int x, int y)
    {
        return SetWindowPos(hwnd, IntPtr.Zero, x, y, 0, 0, 0x0015);
    }

    // Raises the window above non-topmost windows without moving, resizing
    // or activating it.
    public static bool KeepOnTop(IntPtr hwnd)
    {
        return SetWindowPos(hwnd, new IntPtr(-1), 0, 0, 0, 0, 0x0043);
    }

    // Physical screen position of the client area's top-left corner.
    public static int[] ClientOrigin(IntPtr hwnd)
    {
        POINT point = new POINT();
        point.X = 0;
        point.Y = 0;
        ClientToScreen(hwnd, ref point);
        int[] result = new int[2];
        result[0] = point.X;
        result[1] = point.Y;
        return result;
    }

    // Moves the real mouse cursor and confirms it arrived; returns false when
    // the desktop does not accept cursor input.
    public static bool MoveCursor(int x, int y)
    {
        if (!SetCursorPos(x, y)) { return false; }
        POINT point;
        if (!GetCursorPos(out point)) { return false; }
        return point.X == x && point.Y == y;
    }

    public static bool PostMouse(IntPtr hwnd, uint msg, int wParam, int x, int y)
    {
        int lParam = ((y & 0xFFFF) << 16) | (x & 0xFFFF);
        return PostMessage(hwnd, msg, new IntPtr(wParam), new IntPtr(lParam));
    }

    public static bool PostClose(IntPtr hwnd)
    {
        return PostMessage(hwnd, 0x0010, IntPtr.Zero, IntPtr.Zero);
    }

    // Renders the client area into an off-screen bitmap with PrintWindow.
    // Returns an HBITMAP the caller must release with DeleteObject, or Zero.
    public static IntPtr CaptureClientBitmap(IntPtr hwnd, int width, int height)
    {
        IntPtr screenDc = GetDC(hwnd);
        if (screenDc == IntPtr.Zero) { return IntPtr.Zero; }
        IntPtr memDc = CreateCompatibleDC(screenDc);
        if (memDc == IntPtr.Zero) { ReleaseDC(hwnd, screenDc); return IntPtr.Zero; }
        IntPtr bitmap = CreateCompatibleBitmap(screenDc, width, height);
        if (bitmap == IntPtr.Zero) { DeleteDC(memDc); ReleaseDC(hwnd, screenDc); return IntPtr.Zero; }
        IntPtr previous = SelectObject(memDc, bitmap);
        // PW_CLIENTONLY (0x1) | PW_RENDERFULLCONTENT (0x2)
        bool printed = PrintWindow(hwnd, memDc, 3);
        SelectObject(memDc, previous);
        DeleteDC(memDc);
        ReleaseDC(hwnd, screenDc);
        if (!printed) { DeleteObject(bitmap); return IntPtr.Zero; }
        return bitmap;
    }

    public static void FreeBitmap(IntPtr bitmap)
    {
        if (bitmap != IntPtr.Zero) { DeleteObject(bitmap); }
    }
}
"@

[FerrumShot]::EnableDpiAwareness()

# ---------------------------------------------------------------------------
# Process and command helpers
# ---------------------------------------------------------------------------

function Invoke-Tool {
    param(
        [string]$FilePath,
        [string[]]$Arguments,
        [string]$Label,
        [string]$WorkingDirectory
    )
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $output = @()
    $code = -1
    $pushed = $false
    try {
        if ($WorkingDirectory) {
            Push-Location -LiteralPath $WorkingDirectory
            $pushed = $true
        }
        $output = @(& $FilePath @Arguments 2>&1 | ForEach-Object { $_.ToString() })
        $code = $LASTEXITCODE
    } finally {
        if ($pushed) { Pop-Location }
        $ErrorActionPreference = $previous
    }
    if ($code -ne 0) {
        $tail = ($output | Select-Object -Last 25) -join [Environment]::NewLine
        throw ("{0} failed with exit code {1}.{2}{3}" -f $Label, $code, [Environment]::NewLine, $tail)
    }
    return $output
}

function Resolve-ToolPath {
    param([string]$Name, [string]$Hint)
    $command = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $command) {
        throw ("{0} was not found on PATH. {1}" -f $Name, $Hint)
    }
    return $command.Source
}

function Assert-AppAlive {
    $process = $script:AppProcess
    if ($null -eq $process) { return }
    $process.Refresh()
    if ($process.HasExited) {
        $details = ''
        if ($script:AppErrLog -and (Test-Path -LiteralPath $script:AppErrLog)) {
            $tail = @(Get-Content -LiteralPath $script:AppErrLog -ErrorAction SilentlyContinue | Select-Object -Last 8)
            if ($tail.Count -gt 0) { $details = ' stderr: ' + ($tail -join ' | ') }
        }
        throw ("Ferrum Chess exited unexpectedly (exit code {0}).{1}" -f $process.ExitCode, $details)
    }
}

# ---------------------------------------------------------------------------
# Window discovery, title synchronisation, sizing
# ---------------------------------------------------------------------------

function Wait-MainWindow {
    param([uint32]$ProcessId, [int]$TimeoutMs = 30000)
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    $found = [IntPtr]::Zero
    while ($stopwatch.ElapsedMilliseconds -lt $TimeoutMs) {
        Assert-AppAlive
        $titled = @()
        foreach ($row in [FerrumShot]::VisibleWindows($ProcessId)) {
            $parts = $row.Split('|', 2)
            if ($parts[1].Length -gt 0) { $titled += $row }
        }
        $main = @($titled | Where-Object { $_.Split('|', 2)[1] -like 'Ferrum Chess*' })
        if ($main.Count -gt 1) {
            throw ("Expected one Ferrum Chess main window, found {0}: {1}" -f $main.Count, ($main -join ' ; '))
        }
        if ($main.Count -eq 1) {
            $found = [IntPtr][long]$main[0].Split('|', 2)[0]
            break
        }
        Start-Sleep -Milliseconds 150
    }
    if ($found -eq [IntPtr]::Zero) {
        $titles = @([FerrumShot]::VisibleWindows($ProcessId) | ForEach-Object { $_.Split('|', 2)[1] } | Where-Object { $_ })
        throw ("Timed out waiting for the Ferrum Chess main window. Visible titles: '{0}'" -f ($titles -join "', '"))
    }
    # Let startup settle, then require that there is still exactly one main window.
    Start-Sleep -Milliseconds 450
    Assert-AppAlive
    $again = @()
    foreach ($row in [FerrumShot]::VisibleWindows($ProcessId)) {
        $parts = $row.Split('|', 2)
        if ($parts[1] -like 'Ferrum Chess*') { $again += [long]$parts[0] }
    }
    if ($again.Count -ne 1 -or $again[0] -ne $found.ToInt64()) {
        throw ("The main window was not stable at startup ({0} Ferrum Chess window(s) visible)." -f $again.Count)
    }
    return $found
}

function Wait-Title {
    param(
        [IntPtr]$Hwnd,
        [string]$Pattern,
        [int]$TimeoutMs = 15000,
        [string]$What = 'window title'
    )
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    while ($stopwatch.ElapsedMilliseconds -lt $TimeoutMs) {
        Assert-AppAlive
        $title = [FerrumShot]::Title($Hwnd)
        if ($title -match $Pattern) { return $title }
        Start-Sleep -Milliseconds 80
    }
    throw ("Timed out after {0} ms waiting for {1} (pattern /{2}/); last title: '{3}'" -f $TimeoutMs, $What, $Pattern, [FerrumShot]::Title($Hwnd))
}

# Waits until the title is exactly "Ferrum Chess <dash> <Screen>" (no busy or
# status suffix) continuously for StableMs, and at least MinWaitMs has passed.
# Used to wait for engine work to finish after a move or a review request.
function Wait-CleanTitle {
    param(
        [IntPtr]$Hwnd,
        [string]$Screen,
        [int]$StableMs = 350,
        [int]$MinWaitMs = 250,
        [int]$TimeoutMs = 30000
    )
    $pattern = '^Ferrum Chess . ' + [regex]::Escape($Screen) + '$'
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    $cleanSince = -1
    while ($stopwatch.ElapsedMilliseconds -lt $TimeoutMs) {
        Assert-AppAlive
        $title = [FerrumShot]::Title($Hwnd)
        if ($title -match $pattern) {
            if ($cleanSince -lt 0) { $cleanSince = $stopwatch.ElapsedMilliseconds }
            if ($stopwatch.ElapsedMilliseconds -ge $MinWaitMs -and ($stopwatch.ElapsedMilliseconds - $cleanSince) -ge $StableMs) {
                return $title
            }
        } else {
            $cleanSince = -1
        }
        Start-Sleep -Milliseconds 40
    }
    throw ("Timed out after {0} ms waiting for the '{1}' screen to become idle; last title: '{2}'" -f $TimeoutMs, $Screen, [FerrumShot]::Title($Hwnd))
}

function Set-ClientSize {
    param([IntPtr]$Hwnd, [int]$Width, [int]$Height)
    for ($i = 0; $i -lt 6; $i++) {
        $cw = [FerrumShot]::ClientWidth($Hwnd)
        $ch = [FerrumShot]::ClientHeight($Hwnd)
        if ($cw -lt 0 -or $ch -lt 0) { throw 'Could not read the client area size.' }
        if ($cw -eq $Width -and $ch -eq $Height) { return }
        $ow = [FerrumShot]::OuterWidth($Hwnd)
        $oh = [FerrumShot]::OuterHeight($Hwnd)
        if ($ow -le 0 -or $oh -le 0) { throw 'Could not read the window size.' }
        $newOuterW = $ow + ($Width - $cw)
        $newOuterH = $oh + ($Height - $ch)
        if (-not [FerrumShot]::Place($Hwnd, 0, 0, $newOuterW, $newOuterH)) {
            throw 'SetWindowPos failed while sizing the window.'
        }
        Start-Sleep -Milliseconds 250
    }
    $cw = [FerrumShot]::ClientWidth($Hwnd)
    $ch = [FerrumShot]::ClientHeight($Hwnd)
    throw ("Could not size the client area to {0}x{1} (it is {2}x{3})." -f $Width, $Height, $cw, $ch)
}

function Initialize-Geometry {
    param([IntPtr]$Hwnd)
    $dpi = [int][FerrumShot]::Dpi($Hwnd)
    if ($dpi -le 0) { $dpi = 96 }
    $clientW = [int][Math]::Round(1200.0 * $dpi / 96.0)
    $clientH = [int][Math]::Round(800.0 * $dpi / 96.0)
    Set-ClientSize -Hwnd $Hwnd -Width $clientW -Height $clientH
    # Pin the window to the top-left corner of the primary display and keep it
    # above other windows. Synthetic clicks below need the real mouse cursor to
    # rest inside the window (see Sync-Pointer), and this guarantees that the
    # anchor point is on screen even on a 1024x768 desktop.
    if (-not [FerrumShot]::Move($Hwnd, 0, 0)) { throw 'SetWindowPos failed while moving the window.' }
    Start-Sleep -Milliseconds 250
    if (-not [FerrumShot]::KeepOnTop($Hwnd)) { throw 'SetWindowPos failed while raising the window.' }
    Start-Sleep -Milliseconds 250
    $dpiAfter = [int][FerrumShot]::Dpi($Hwnd)
    if ($dpiAfter -ne $dpi) {
        throw ("Display scaling changed while sizing the window (DPI {0} -> {1}); keep the window on one display and retry." -f $dpi, $dpiAfter)
    }
    $cwAfter = [FerrumShot]::ClientWidth($Hwnd)
    $chAfter = [FerrumShot]::ClientHeight($Hwnd)
    if ($cwAfter -ne $clientW -or $chAfter -ne $clientH) {
        throw ("The client area changed while positioning the window ({0}x{1}; expected {2}x{3})." -f $cwAfter, $chAfter, $clientW, $clientH)
    }
    $origin = [FerrumShot]::ClientOrigin($Hwnd)
    $script:AnchorX = $origin[0] + 4
    $script:AnchorY = $origin[1] + 4
    if ($script:AnchorX -lt 0 -or $script:AnchorY -lt 0) {
        throw ("The window client area is not on screen (origin {0},{1})." -f $origin[0], $origin[1])
    }
    $script:Dpi = $dpi
    $script:ClientW = $clientW
    $script:ClientH = $clientH
    $script:RefToPx = ([double]$dpi) / 120.0
}

# Maps a reference pixel (1500x1000 client at 125 % scaling) to a physical
# client pixel of the current display scaling.
function Ref {
    param([double]$Value)
    return [int][Math]::Round($Value * $script:RefToPx)
}

# ---------------------------------------------------------------------------
# Synthetic mouse input (posted window messages, no physical cursor)
# ---------------------------------------------------------------------------

function Send-MouseMove {
    param([IntPtr]$Hwnd, [int]$X, [int]$Y)
    [void][FerrumShot]::PostMouse($Hwnd, 0x0200, 0, $X, $Y)
}

# iced (through winit) only routes a posted click to the widget under the
# point when its tracked cursor is available, and winit clears that tracking as
# soon as Windows reports WM_MOUSELEAVE for the *real* cursor. Keeping the real
# cursor parked on a neutral corner pixel of the window (which is topmost, so
# the cursor is really over it) keeps that from happening and needs neither
# the foreground window nor the desktop cursor position for the click itself.
function Sync-Pointer {
    # Jiggle by two pixels so a real WM_MOUSEMOVE is always generated, even
    # when the cursor is already parked on the anchor.
    if (-not [FerrumShot]::MoveCursor($script:AnchorX + 2, $script:AnchorY)) {
        throw ("Could not place the mouse cursor at {0},{1}; the desktop may be locked or not interactive." -f $script:AnchorX, $script:AnchorY)
    }
    Start-Sleep -Milliseconds 35
    if (-not [FerrumShot]::MoveCursor($script:AnchorX, $script:AnchorY)) {
        throw ("Could not place the mouse cursor at {0},{1}; the desktop may be locked or not interactive." -f $script:AnchorX, $script:AnchorY)
    }
    Start-Sleep -Milliseconds 100
}

function Click-Ref {
    param([IntPtr]$Hwnd, [double]$RefX, [double]$RefY, [int]$SettleMs = 180)
    $x = Ref $RefX
    $y = Ref $RefY
    Sync-Pointer
    Send-MouseMove -Hwnd $Hwnd -X $x -Y $y
    Start-Sleep -Milliseconds 70
    [void][FerrumShot]::PostMouse($Hwnd, 0x0201, 1, $x, $y)   # WM_LBUTTONDOWN, MK_LBUTTON
    Start-Sleep -Milliseconds 70
    [void][FerrumShot]::PostMouse($Hwnd, 0x0202, 0, $x, $y)   # WM_LBUTTONUP
    Start-Sleep -Milliseconds $SettleMs
}

# Parks the tracked pointer on plain background so no hover highlight is captured.
function Park-Mouse {
    param([IntPtr]$Hwnd)
    Sync-Pointer
    Send-MouseMove -Hwnd $Hwnd -X 2 -Y 2
    Start-Sleep -Milliseconds 140
}

# Board geometry of the fixed 1200x800 logical layout with White at the bottom,
# in reference pixels: files a=0..h=7, ranks 1..8.
function Get-SquareRef {
    param([int]$File, [int]$Rank)
    $x = 171.0 + ($File + 0.5) * 88.5
    $y = 222.0 + (8 - $Rank + 0.5) * 88.5
    return @($x, $y)
}

function Play-RefMove {
    param([IntPtr]$Hwnd, [string]$Move, [int]$AfterMs = 220)
    $parts = $Move.Split(',')
    $from = Get-SquareRef -File ([int]$parts[0]) -Rank ([int]$parts[1])
    $to = Get-SquareRef -File ([int]$parts[2]) -Rank ([int]$parts[3])
    Click-Ref -Hwnd $Hwnd -RefX $from[0] -RefY $from[1] -SettleMs 150
    Click-Ref -Hwnd $Hwnd -RefX $to[0] -RefY $to[1] -SettleMs $AfterMs
}

function Go-Screen {
    param([IntPtr]$Hwnd, [string]$Key, [int]$SettleMs = 650)
    $point = $script:Nav[$Key]
    $title = $script:ScreenTitle[$Key]
    $pattern = '^Ferrum Chess . ' + [regex]::Escape($title) + '$'
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        Click-Ref -Hwnd $Hwnd -RefX $point[0] -RefY $point[1] -SettleMs 150
        try {
            $null = Wait-Title -Hwnd $Hwnd -Pattern $pattern -TimeoutMs 3000 -What ("the '{0}' screen" -f $title)
            Park-Mouse -Hwnd $Hwnd
            Start-Sleep -Milliseconds $SettleMs
            return
        } catch {
            if ($attempt -eq 3) { throw }
            Write-Log ("navigation click on '{0}' was not registered; retrying" -f $Key)
        }
    }
}

# Clicks and waits until the window title reports the given screen as idle.
function Click-UntilIdle {
    param([IntPtr]$Hwnd, [double]$RefX, [double]$RefY, [string]$Screen, [int]$TimeoutMs = 4000)
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        Click-Ref -Hwnd $Hwnd -RefX $RefX -RefY $RefY -SettleMs 150
        try {
            $null = Wait-CleanTitle -Hwnd $Hwnd -Screen $Screen -StableMs 300 -MinWaitMs 250 -TimeoutMs $TimeoutMs
            return
        } catch {
            if ($attempt -eq 3) { throw }
            Write-Log 'click was not registered; retrying'
        }
    }
}

# ---------------------------------------------------------------------------
# Capture
# ---------------------------------------------------------------------------

function Test-ImageContent {
    param($Bitmap)
    $seen = New-Object 'System.Collections.Generic.HashSet[int]'
    $stepX = [Math]::Max(1, [int]($Bitmap.Width / 40))
    $stepY = [Math]::Max(1, [int]($Bitmap.Height / 30))
    for ($y = [int]($stepY / 2); $y -lt $Bitmap.Height; $y += $stepY) {
        for ($x = [int]($stepX / 2); $x -lt $Bitmap.Width; $x += $stepX) {
            [void]$seen.Add($Bitmap.GetPixel($x, $y).ToArgb())
            if ($seen.Count -ge 16) { return $true }
        }
    }
    return ($seen.Count -ge 16)
}

function Get-CaptureBitmap {
    param([IntPtr]$Hwnd, [int]$Width, [int]$Height)
    $hbitmap = [FerrumShot]::CaptureClientBitmap($Hwnd, $Width, $Height)
    if ($hbitmap -eq [IntPtr]::Zero) { return $null }
    try {
        $source = [System.Drawing.Image]::FromHbitmap($hbitmap)
        try {
            $bitmap = New-Object System.Drawing.Bitmap($Width, $Height, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
            try {
                # Fixed 96 DPI metadata keeps PNG chunks independent of the host display.
                $bitmap.SetResolution(96.0, 96.0)
                $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
                try {
                    $graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
                    $graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::Half
                    $graphics.CompositingMode = [System.Drawing.Drawing2D.CompositingMode]::SourceCopy
                    $graphics.DrawImage($source, 0, 0, $Width, $Height)
                } finally { $graphics.Dispose() }
            } catch {
                $bitmap.Dispose()
                throw
            }
            return $bitmap
        } finally {
            $source.Dispose()
        }
    } finally {
        [FerrumShot]::FreeBitmap($hbitmap)
    }
}

function Save-Capture {
    param([IntPtr]$Hwnd, [string]$Path)
    $width = [FerrumShot]::ClientWidth($Hwnd)
    $height = [FerrumShot]::ClientHeight($Hwnd)
    if ($width -ne $script:ClientW -or $height -ne $script:ClientH) {
        throw ("Unexpected client size {0}x{1}; expected {2}x{3}." -f $width, $height, $script:ClientW, $script:ClientH)
    }
    $problem = 'PrintWindow did not return an image'
    for ($attempt = 1; $attempt -le 12; $attempt++) {
        Assert-AppAlive
        $bitmap = Get-CaptureBitmap -Hwnd $Hwnd -Width $width -Height $height
        if ($null -eq $bitmap) {
            Start-Sleep -Milliseconds 300
            continue
        }
        try {
            if (-not (Test-ImageContent -Bitmap $bitmap)) {
                $problem = 'the captured image was blank'
                Start-Sleep -Milliseconds 300
                continue
            }
            $bitmap.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
            $problem = $null
        } finally {
            $bitmap.Dispose()
        }
        if ($null -eq $problem) { break }
    }
    if ($null -ne $problem) {
        throw ("Could not capture the window to {0}: {1}" -f $Path, $problem)
    }
}

function Take-Shot {
    param([IntPtr]$Hwnd, [string]$Path, [string]$Label)
    Park-Mouse -Hwnd $Hwnd
    Start-Sleep -Milliseconds 260
    Save-Capture -Hwnd $Hwnd -Path $Path
    if (-not (Test-Path -LiteralPath $Path)) { throw ("Capture file missing: {0}" -f $Path) }
    Write-Log ("captured {0}: {1} ({2} bytes)" -f $Label, (Split-Path -Leaf $Path), (Get-Item -LiteralPath $Path).Length)
}

# ---------------------------------------------------------------------------
# App lifecycle and isolated profile
# ---------------------------------------------------------------------------

function Reset-DemoProfile {
    $appdata = Join-Path $script:TempRoot 'appdata'
    if (Test-Path -LiteralPath $appdata) { Remove-Item -LiteralPath $appdata -Recurse -Force }
    $base = Join-Path $appdata 'FerrumChess'
    $gamesDir = Join-Path $base 'games'
    $sessionsDir = Join-Path $base 'sessions'
    New-Item -ItemType Directory -Force -Path $gamesDir, $sessionsDir | Out-Null
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    foreach ($record in $script:DemoGames) {
        [System.IO.File]::WriteAllText((Join-Path $gamesDir $record.Name), $record.Json, $utf8)
    }
    foreach ($record in $script:DemoSessions) {
        [System.IO.File]::WriteAllText((Join-Path $sessionsDir $record.Name), $record.Json, $utf8)
    }
    return $appdata
}

function Start-DemoApp {
    if ($null -ne $script:AppProcess) { Stop-DemoApp }
    $appdata = Reset-DemoProfile
    $env:APPDATA = $appdata
    $env:FERRUM_STOCKFISH = $script:StubExe
    $script:RunNumber = $script:RunNumber + 1
    $script:AppOutLog = Join-Path $script:TempRoot ("app-{0}-stdout.log" -f $script:RunNumber)
    $script:AppErrLog = Join-Path $script:TempRoot ("app-{0}-stderr.log" -f $script:RunNumber)
    Write-Log ("launching the app (run {0}) with isolated profile {1}" -f $script:RunNumber, $appdata)
    $process = Start-Process -FilePath $script:AppExe -WorkingDirectory $script:TempRoot -PassThru -RedirectStandardOutput $script:AppOutLog -RedirectStandardError $script:AppErrLog
    $script:AppProcess = $process
    $script:Hwnd = [IntPtr]::Zero
    $hwnd = Wait-MainWindow -ProcessId ([uint32]$process.Id) -TimeoutMs 30000
    $script:Hwnd = $hwnd
    Initialize-Geometry -Hwnd $hwnd
    $title = [FerrumShot]::Title($hwnd)
    Write-Log ("main window: '{0}'  dpi={1}  client={2}x{3}" -f $title, $script:Dpi, $script:ClientW, $script:ClientH)
    $null = Wait-CleanTitle -Hwnd $hwnd -Screen 'Play vs Stockfish' -StableMs 250 -MinWaitMs 250 -TimeoutMs 15000
    Start-Sleep -Milliseconds 550
}

function Stop-DemoApp {
    $process = $script:AppProcess
    if ($null -eq $process) { return }
    $hwnd = $script:Hwnd
    try {
        $process.Refresh()
        if (-not $process.HasExited) {
            if ($hwnd -ne [IntPtr]::Zero) {
                [void][FerrumShot]::PostClose($hwnd)
            } else {
                [void]$process.CloseMainWindow()
            }
            if (-not $process.WaitForExit(5000)) {
                foreach ($row in [FerrumShot]::VisibleWindows([uint32]$process.Id)) {
                    $parts = $row.Split('|', 2)
                    if ($parts[1] -like 'Ferrum Chess*') {
                        [void][FerrumShot]::PostClose([IntPtr][long]$parts[0])
                    }
                }
                if (-not $process.WaitForExit(3000)) {
                    Write-Log 'the app did not close in time; stopping the process'
                    Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
                    [void]$process.WaitForExit(2000)
                }
            }
            if ($process.HasExited) {
                $exitCode = $null
                try { $exitCode = $process.ExitCode } catch { }
                if ($null -ne $exitCode) {
                    Write-Log ("app closed (exit code {0})" -f $exitCode)
                } else {
                    Write-Log 'app closed'
                }
            }
        }
    } finally {
        $script:AppProcess = $null
        $script:Hwnd = [IntPtr]::Zero
    }
}

# ---------------------------------------------------------------------------
# Scenarios
# ---------------------------------------------------------------------------

function Invoke-GifFrames {
    Write-Log 'phase 1/2: demo GIF frames'
    Start-DemoApp
    $hwnd = $script:Hwnd
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:GifDir 'frame-01.png') -Label 'GIF frame 1 (Play vs Stockfish)'
    Go-Screen -Hwnd $hwnd -Key 'Local'
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:GifDir 'frame-02.png') -Label 'GIF frame 2 (Local game, empty board)'
    foreach ($move in $script:GifLocalMoves) {
        Play-RefMove -Hwnd $hwnd -Move $move -AfterMs 260
    }
    Start-Sleep -Milliseconds 400
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:GifDir 'frame-03.png') -Label 'GIF frame 3 (Local game, 1. e4 e5 2. Nf3)'
    # Copy the three-move game to Analysis (the button sits below the move list).
    Click-UntilIdle -Hwnd $hwnd -RefX 1185 -RefY 946 -Screen 'Analysis'
    Start-Sleep -Milliseconds 400
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:GifDir 'frame-04.png') -Label 'GIF frame 4 (Analysis, copied game)'
    # Review tab, then 4... Nc6 on the board: shows the evaluation and arrow.
    # Selecting the already active tab again is a no-op, so the click is sent
    # twice in case the first one is lost.
    Click-Ref -Hwnd $hwnd -RefX 1190 -RefY 255 -SettleMs 300
    Click-Ref -Hwnd $hwnd -RefX 1190 -RefY 255 -SettleMs 200
    $null = Wait-CleanTitle -Hwnd $hwnd -Screen 'Analysis' -StableMs 350 -MinWaitMs 300 -TimeoutMs 30000
    Play-RefMove -Hwnd $hwnd -Move '1,8,2,6' -AfterMs 150
    $null = Wait-CleanTitle -Hwnd $hwnd -Screen 'Analysis' -StableMs 350 -MinWaitMs 250 -TimeoutMs 30000
    Start-Sleep -Milliseconds 400
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:GifDir 'frame-05.png') -Label 'GIF frame 5 (Analysis review tab with arrow)'
    Go-Screen -Hwnd $hwnd -Key 'Library'
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:GifDir 'frame-06.png') -Label 'GIF frame 6 (Library)'
    Go-Screen -Hwnd $hwnd -Key 'Settings'
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:GifDir 'frame-07.png') -Label 'GIF frame 7 (Settings)'
    Stop-DemoApp
}

function Play-EngineMove {
    param([IntPtr]$Hwnd, [string]$Move)
    Play-RefMove -Hwnd $Hwnd -Move $Move -AfterMs 120
    $null = Wait-CleanTitle -Hwnd $Hwnd -Screen 'Play vs Stockfish' -StableMs 300 -MinWaitMs 250 -TimeoutMs 30000
}

function Invoke-MainScreens {
    Write-Log 'phase 2/2: documentation screenshots'
    Start-DemoApp
    $hwnd = $script:Hwnd

    # 1. Play vs Stockfish: 1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d3 d6 6. Nbd2 Be6 7. Bb3 Bxb3
    foreach ($move in $script:StockfishMoves) {
        Play-EngineMove -Hwnd $hwnd -Move $move
    }
    Start-Sleep -Milliseconds 350
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:StageDir 'play-stockfish.png') -Label 'Play vs Stockfish'

    # 2. Copy the finished game to Analysis and review the entire game.
    Click-UntilIdle -Hwnd $hwnd -RefX 1185 -RefY 946 -Screen 'Analysis'
    # Review tab, then "Analyze entire game". While the review runs the window
    # title reports progress ("... Reviewing game... k/15"); afterwards the
    # report is shown and the title returns to plain "Analysis". Both clicks
    # are repeated if the expected progress never appears.
    $started = $false
    for ($attempt = 1; $attempt -le 3 -and -not $started; $attempt++) {
        Click-Ref -Hwnd $hwnd -RefX 1190 -RefY 255 -SettleMs 200
        $null = Wait-CleanTitle -Hwnd $hwnd -Screen 'Analysis' -StableMs 350 -MinWaitMs 300 -TimeoutMs 30000
        Click-Ref -Hwnd $hwnd -RefX 1174 -RefY 461 -SettleMs 200
        try {
            $null = Wait-Title -Hwnd $hwnd -Pattern '^Ferrum Chess . Analysis . Reviewing game.* [0-9]+/[0-9]+$' -TimeoutMs 5000 -What 'the entire-game review to start'
            $started = $true
        } catch {
            if ($attempt -eq 3) { throw }
            Write-Log 'game review did not start after the click; retrying'
        }
    }
    $null = Wait-CleanTitle -Hwnd $hwnd -Screen 'Analysis' -StableMs 400 -MinWaitMs 300 -TimeoutMs 120000
    Start-Sleep -Milliseconds 500
    # Select the report row for 3. Bc4 (Inaccuracy), which sets the board to ply 4
    # and draws the best-move arrow f1-b5 (the title does not change).
    Click-Ref -Hwnd $hwnd -RefX 1180 -RefY 670 -SettleMs 700
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:StageDir 'analysis-review.png') -Label 'Analysis review'

    # 3. Library (History only) and Settings.
    Go-Screen -Hwnd $hwnd -Key 'Library'
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:StageDir 'library-history.png') -Label 'Library'
    Go-Screen -Hwnd $hwnd -Key 'Settings'
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:StageDir 'settings.png') -Label 'Settings'

    # 4. Local game: 1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6
    Go-Screen -Hwnd $hwnd -Key 'Local'
    foreach ($move in $script:LocalMoves) {
        Play-RefMove -Hwnd $hwnd -Move $move -AfterMs 260
    }
    Start-Sleep -Milliseconds 500
    Take-Shot -Hwnd $hwnd -Path (Join-Path $script:StageDir 'local-game.png') -Label 'Local game'
    Stop-DemoApp
}

function New-DemoGif {
    $frames = Join-Path $script:GifDir 'frame-%02d.png'
    $output = Join-Path $script:StageDir 'screens-demo.gif'
    $filter = 'scale=900:-1:flags=lanczos,split[s0][s1];[s0]palettegen=max_colors=96:stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle'
    $arguments = @(
        '-hide_banner', '-loglevel', 'error', '-y',
        '-framerate', '1/1.5', '-i', $frames,
        '-vf', $filter, '-loop', '0', $output
    )
    $null = Invoke-Tool -FilePath $script:Ffmpeg -Arguments $arguments -Label 'ffmpeg (screens-demo.gif)' -WorkingDirectory $script:TempRoot
    if (-not (Test-Path -LiteralPath $output)) { throw 'ffmpeg did not create screens-demo.gif' }
    $size = (Get-Item -LiteralPath $output).Length
    if ($size -lt 20000) { throw ("screens-demo.gif is suspiciously small ({0} bytes)" -f $size) }
    Write-Log ("encoded screens-demo.gif ({0} bytes)" -f $size)
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

$savedAppData = $env:APPDATA
$savedStockfish = $env:FERRUM_STOCKFISH
$exitCode = 0

try {
    if (-not (Test-Path -LiteralPath (Join-Path $script:RepoRoot 'Cargo.toml'))) {
        throw ("Repository root not found from the script location: {0}" -f $script:RepoRoot)
    }
    if (-not (Test-Path -LiteralPath $script:StubSource)) {
        throw ("Missing UCI stand-in source: {0}" -f $script:StubSource)
    }
    if ($OutDir) {
        $resolvedOut = $OutDir
        if (-not [System.IO.Path]::IsPathRooted($resolvedOut)) {
            $resolvedOut = Join-Path (Get-Location).Path $resolvedOut
        }
        $script:OutputDir = [System.IO.Path]::GetFullPath($resolvedOut)
    } else {
        $script:OutputDir = Join-Path $script:RepoRoot 'docs\screenshots'
    }

    $script:TempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('ferrum-screenshots-' + [Guid]::NewGuid().ToString('N'))
    $script:StageDir = Join-Path $script:TempRoot 'out'
    $script:GifDir = Join-Path $script:TempRoot 'gif'
    $script:LogPath = Join-Path $script:TempRoot 'capture.log'
    New-Item -ItemType Directory -Force -Path $script:TempRoot, $script:StageDir, $script:GifDir, (Join-Path $script:TempRoot 'stub') | Out-Null
    Write-Log ("repository: {0}" -f $script:RepoRoot)
    Write-Log ("output directory: {0}" -f $script:OutputDir)
    Write-Log ("temporary directory: {0}" -f $script:TempRoot)

    $script:Ffmpeg = Resolve-ToolPath -Name 'ffmpeg' -Hint 'Install ffmpeg and make sure ffmpeg.exe is on PATH.'
    $rustc = Resolve-ToolPath -Name 'rustc' -Hint 'Install a Rust toolchain (rustup) and make sure cargo and rustc are on PATH.'

    # Executable under test.
    if ($Exe) {
        $candidate = $Exe
        if (-not [System.IO.Path]::IsPathRooted($candidate)) {
            $candidate = Join-Path (Get-Location).Path $candidate
        }
        if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            throw ("Executable not found: {0}" -f $Exe)
        }
        $script:AppExe = (Resolve-Path -LiteralPath $candidate).Path
        Write-Log ("using the supplied executable: {0}" -f $script:AppExe)
    } else {
        $cargo = Resolve-ToolPath -Name 'cargo' -Hint 'Install a Rust toolchain (rustup) and make sure cargo and rustc are on PATH.'
        Write-Log 'building the debug executable (cargo build)...'
        $null = Invoke-Tool -FilePath $cargo -Arguments @('build') -Label 'cargo build' -WorkingDirectory $script:RepoRoot
        $targetDir = Join-Path $script:RepoRoot 'target'
        if ($env:CARGO_TARGET_DIR) {
            if ([System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
                $targetDir = $env:CARGO_TARGET_DIR
            } else {
                $targetDir = Join-Path $script:RepoRoot $env:CARGO_TARGET_DIR
            }
        }
        $script:AppExe = Join-Path $targetDir 'debug\ferrum-chess.exe'
        if (-not (Test-Path -LiteralPath $script:AppExe -PathType Leaf)) {
            throw ("cargo build did not produce {0}" -f $script:AppExe)
        }
        Write-Log ("built executable: {0}" -f $script:AppExe)
    }

    # Deterministic UCI stand-in.
    $script:StubExe = Join-Path $script:TempRoot 'stub\uci-demo-stub.exe'
    Write-Log 'compiling tools/uci-demo-stub.rs...'
    $null = Invoke-Tool -FilePath $rustc -Arguments @('--edition', '2021', '-O', '-o', $script:StubExe, $script:StubSource) -Label 'rustc (UCI stand-in)' -WorkingDirectory $script:RepoRoot
    if (-not (Test-Path -LiteralPath $script:StubExe -PathType Leaf)) { throw 'rustc did not produce the UCI stand-in executable' }

    Invoke-GifFrames
    Invoke-MainScreens
    New-DemoGif

    foreach ($name in $script:OutputNames) {
        if (-not (Test-Path -LiteralPath (Join-Path $script:StageDir $name))) {
            throw ("Expected output was not produced: {0}" -f $name)
        }
    }
    New-Item -ItemType Directory -Force -Path $script:OutputDir | Out-Null
    foreach ($name in $script:OutputNames) {
        $source = Join-Path $script:StageDir $name
        $destination = Join-Path $script:OutputDir $name
        Copy-Item -LiteralPath $source -Destination $destination -Force
        $hash = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash.ToLowerInvariant()
        Write-Log ("wrote {0}  ({1} bytes)  sha256 {2}" -f $destination, (Get-Item -LiteralPath $destination).Length, $hash)
    }
    Write-Log 'all screenshots refreshed successfully.'
} catch {
    $exitCode = 1
    Write-Log ("ERROR: {0}" -f $_.Exception.Message)
    foreach ($logFile in @($script:AppOutLog, $script:AppErrLog)) {
        if ($logFile -and (Test-Path -LiteralPath $logFile)) {
            $tail = @(Get-Content -LiteralPath $logFile -Tail 15 -ErrorAction SilentlyContinue)
            if ($tail.Count -gt 0) {
                Write-Log ("last lines of {0}:" -f (Split-Path -Leaf $logFile))
                foreach ($line in $tail) { Write-Log ("  " + $line) }
            }
        }
    }
} finally {
    try { Stop-DemoApp } catch { }
    $env:APPDATA = $savedAppData
    if ($null -eq $savedStockfish) {
        Remove-Item Env:FERRUM_STOCKFISH -ErrorAction SilentlyContinue
    } else {
        $env:FERRUM_STOCKFISH = $savedStockfish
    }
    if ($script:TempRoot -and (Test-Path -LiteralPath $script:TempRoot)) {
        if ($KeepTemp) {
            Write-Log ("temporary files kept at {0}" -f $script:TempRoot)
        } else {
            for ($attempt = 1; $attempt -le 3; $attempt++) {
                try {
                    Remove-Item -LiteralPath $script:TempRoot -Recurse -Force -ErrorAction Stop
                    break
                } catch {
                    Start-Sleep -Milliseconds 400
                }
            }
        }
    }
}

if ($exitCode -ne 0) { exit $exitCode }
exit 0
