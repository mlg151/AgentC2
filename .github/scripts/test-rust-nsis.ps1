param([Parameter(Mandatory)][string]$BundleDir, [switch]$Candidate, [string]$LegacyInstaller)
$ErrorActionPreference = 'Stop'

function Invoke-WSL {
  & wsl.exe --exec @args
  if ($LASTEXITCODE -ne 0) { throw "wsl.exe failed ($LASTEXITCODE): $args" }
}

function Parse-ClientSize([string[]]$lines) {
  if ($lines.Count -ne 1) { return }
  $parsed = [regex]::Match($lines[0], '\A(?<client>[1-9][0-9]*) (?<cols>[1-9][0-9]*) (?<rows>[1-9][0-9]*)\z')
  if ($parsed.Success) { return $parsed }
}

function Invoke-Installer([string]$path, [string]$options) {
  $setup = Start-Process -FilePath $path -ArgumentList $options -Wait -PassThru
  if ($setup.ExitCode -ne 0) { throw "NSIS exited $($setup.ExitCode): $path" }
}

function Save-DesktopScreenshot([string]$path) {
  Add-Type -AssemblyName System.Drawing
  $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $image = [System.Drawing.Bitmap]::new($bounds.Width, $bounds.Height)
  try {
    $graphics = [System.Drawing.Graphics]::FromImage($image)
    try {
      $graphics.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
      $image.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    } finally { $graphics.Dispose() }
  } finally { $image.Dispose() }
}

function Wait-WorkspaceElement([IntPtr]$window, [string]$name, $controlType = $null) {
  $condition = [System.Windows.Automation.PropertyCondition]::new(
    [System.Windows.Automation.AutomationElement]::NameProperty, $name)
  if ($controlType) {
    $role = [System.Windows.Automation.PropertyCondition]::new(
      [System.Windows.Automation.AutomationElement]::ControlTypeProperty, $controlType)
    $condition = [System.Windows.Automation.AndCondition]::new($condition, $role)
  }
  $deadline = [DateTime]::UtcNow.AddSeconds(20)
  do {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($window)
    $element = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $condition)
    if ($element -and !$element.Current.IsOffscreen) { return $element }
    Start-Sleep -Milliseconds 250
  } while ([DateTime]::UtcNow -lt $deadline)
  throw "Normal AgentC2 startup never showed '$name'"
}

function Assert-InstalledWorkspace([string]$executable, [string]$evidence) {
  Add-Type -AssemblyName UIAutomationClient
  Add-Type -AssemblyName UIAutomationTypes
  $profile = New-Item -ItemType Directory (Join-Path $env:RUNNER_TEMP "rust-nsis-workspace-$PID")
  Copy-Item -LiteralPath 'tests/fixtures/workspace-v1.json' -Destination (Join-Path $profile 'workspace.json')
  $originalProfile = $env:AGENTC2_DATA_DIR
  $originalWebView = $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS
  $workspaceApp = $null
  $liveName = 'hq-' + [Guid]::NewGuid().ToString('N').Substring(0, 12)
  $liveId = $null
  try {
    # The saved workspace includes an unreachable SSH host. Only a current
    # session from the disposable WSL host should be selectable in ORBAT.
    $liveId = Invoke-WSL tmux -f /dev/null new-session -dP -F '#{session_id}' -s $liveName sleep 180
    if ($liveId -notmatch '^\$[0-9]+$') { throw 'No WSL fixture session ID' }
    Invoke-WSL tmux set-option -t $liveId '@hq_provider' terminal
    Invoke-WSL tmux set-option -t $liveId '@hq_title' 'Live WSL fixture'
    $env:AGENTC2_DATA_DIR = $profile.FullName
    $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = '--force-renderer-accessibility'
    # Launch exactly as the installed shortcut does. The explicit PTY probe
    # below exercises a separate entry point.
    $workspaceApp = Start-Process -FilePath $executable -PassThru
    $deadline = [DateTime]::UtcNow.AddSeconds(40)
    do {
      if ($workspaceApp.HasExited) { throw "AgentC2 exited $($workspaceApp.ExitCode) during normal startup" }
      $workspaceApp.Refresh()
      $window = $workspaceApp.MainWindowHandle
      if ($window -ne [IntPtr]::Zero -and $workspaceApp.MainWindowTitle -eq 'AgentC2') { break }
      Start-Sleep -Milliseconds 200
    } while ([DateTime]::UtcNow -lt $deadline)
    if ($window -eq [IntPtr]::Zero -or $workspaceApp.MainWindowTitle -ne 'AgentC2') {
      throw 'No AgentC2 window opened on normal startup'
    }
    $null = Wait-WorkspaceElement $window 'ORBAT ROSTER'
    $null = Wait-WorkspaceElement $window 'Live WSL fixture'
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($window)
    foreach ($stale in 'Managed fixture', 'Local terminal fixture') {
      $condition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::NameProperty, $stale)
      foreach ($entry in $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $condition)) {
        if (!$entry.Current.IsOffscreen) { throw "Cached session appeared in the live roster: $stale" }
      }
    }
    Save-DesktopScreenshot (Join-Path $evidence 'normal-startup.png')
    $settings = Wait-WorkspaceElement $window 'Settings'
    $settings.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    $null = Wait-WorkspaceElement $window 'SSH hosts'
    Save-DesktopScreenshot (Join-Path $evidence 'normal-startup-settings.png')
    $close = Wait-WorkspaceElement $window 'Close settings'
    $close.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    $create = Wait-WorkspaceElement $window 'Create session'
    $create.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    # WebView2 exposes both the label and the combo as "Session type".
    # Its select need not support ValuePattern. Verify the rendered summary
    # and the mode-specific fields while driving the actual keyboard control.
    $type = Wait-WorkspaceElement $window 'Session type' ([System.Windows.Automation.ControlType]::ComboBox)
    $null = Wait-WorkspaceElement $window 'Primary fixture · host default directory · Shell · shared directory'
    $providerName = [System.Windows.Automation.PropertyCondition]::new(
      [System.Windows.Automation.AutomationElement]::NameProperty, 'Launch provider')
    foreach ($provider in $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $providerName)) {
      if (!$provider.Current.IsOffscreen) { throw 'Shell should not show a provider selector' }
    }
    Save-DesktopScreenshot (Join-Path $evidence 'normal-startup-shell.png')
    $type.SetFocus()
    [System.Windows.Forms.SendKeys]::SendWait('{DOWN}')
    $null = Wait-WorkspaceElement $window 'Launch provider'
    # Starting instructions are unique to New agent, unlike Launch provider.
    $null = Wait-WorkspaceElement $window 'Starting instructions'
    Save-DesktopScreenshot (Join-Path $evidence 'normal-startup-launch.png')
    'PASS Windows NSIS opens the Situation Room, host settings, and provider launch with no launch arguments'
  } catch {
    if ($workspaceApp -and !$workspaceApp.HasExited) {
      try { Save-DesktopScreenshot (Join-Path $evidence 'normal-startup-failed.png') } catch { Write-Warning $_ }
    }
    throw
  } finally {
    $env:AGENTC2_DATA_DIR = $originalProfile
    $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = $originalWebView
    if ($workspaceApp -and !$workspaceApp.HasExited) {
      $null = $workspaceApp.CloseMainWindow()
      if (!$workspaceApp.WaitForExit(10000)) { Stop-Process -InputObject $workspaceApp -Force }
    }
    if ($liveId -match '^\$[0-9]+$' -and
        (Invoke-WSL tmux display-message -p -t $liveId '#{session_name}') -eq $liveName) {
      Invoke-WSL tmux kill-session -t $liveId
    }
  }
}

if ((Parse-ClientSize @()).Success -or (Parse-ClientSize @('123 80 24', '124 80 24')).Success -or
    (Parse-ClientSize @('banner')).Success -or (Parse-ClientSize @('123 80 24')).Groups['cols'].Value -ne '80') {
  throw 'WSL client size parser self-check failed'
}

$packages = @(Get-ChildItem -LiteralPath (Join-Path $BundleDir 'nsis') -Filter '*.exe' -File)
if ($packages.Count -ne 1 -or $packages[0].Length -eq 0) { throw "Expected exactly one nonempty NSIS installer under $BundleDir/nsis" }
if ((Invoke-WSL printenv WSL_DISTRO_NAME) -ne 'AgentC2-CI') { throw 'NSIS PTY probe requires the disposable AgentC2-CI WSL distro as default' }

Add-Type -AssemblyName System.Windows.Forms
Add-Type @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class PreviewWindow {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
    [StructLayout(LayoutKind.Sequential)] public struct Point { public int x, y; }
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr window, ref Point point);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, int dx, int dy, uint data, UIntPtr extra);
    [StructLayout(LayoutKind.Sequential)] struct GUIThreadInfo {
        public int size, flags;
        public IntPtr active, focus, capture, menuOwner, moveSize, caret;
        public int left, top, right, bottom;
    }
    [DllImport("user32.dll", SetLastError=true)] static extern bool GetGUIThreadInfo(uint thread, ref GUIThreadInfo info);
    [DllImport("user32.dll")] static extern bool IsChild(IntPtr parent, IntPtr window);
    [StructLayout(LayoutKind.Sequential)] struct MouseInput {
        public int x, y;
        public uint data, flags, time;
        public UIntPtr extra;
    }
    [StructLayout(LayoutKind.Sequential)] struct KeyboardInput {
        public ushort key, scan;
        public uint flags, time;
        public UIntPtr extra;
    }
    [StructLayout(LayoutKind.Explicit)] struct InputData {
        // The mouse member supplies the full Win32 INPUT size and alignment.
        [FieldOffset(0)] public MouseInput mouse;
        [FieldOffset(0)] public KeyboardInput keyboard;
    }
    [StructLayout(LayoutKind.Sequential)] struct Input {
        public uint type;
        public InputData data;
    }
    [DllImport("user32.dll", SetLastError=true)] static extern uint SendInput(uint count, Input[] inputs, int size);
    const ushort LeftShift = 0xa0;
    static Input Key(ushort code, bool release = false) {
        return new Input { type = 1, data = new InputData {
            keyboard = new KeyboardInput { key = code, flags = release ? 2u : 0u }
        } };
    }
    static void Send(Input[] inputs) {
        uint sent = SendInput((uint)inputs.Length, inputs, Marshal.SizeOf(typeof(Input)));
        if (sent != inputs.Length)
            throw new Win32Exception(Marshal.GetLastWin32Error(), "SendInput inserted " + sent + " of " + inputs.Length + " key events");
    }
    public static void TypeKeys(IntPtr window, string keys, bool holdShift) {
        if (GetForegroundWindow() != window)
            throw new InvalidOperationException("The NSIS fixture lost keyboard focus");
        var inputs = new List<Input>();
        if (holdShift) inputs.Add(Key(LeftShift));
        foreach (char code in keys) {
            inputs.Add(Key(code));
            inputs.Add(Key(code, true));
        }
        Send(inputs.ToArray());
    }
    public static void ReleaseShift() { Send(new[] { Key(LeftShift, true) }); }
    public static string Focus(IntPtr window) {
        var info = new GUIThreadInfo { size = Marshal.SizeOf(typeof(GUIThreadInfo)) };
        if (!GetGUIThreadInfo(0, ref info)) return "focus lookup failed: " + Marshal.GetLastWin32Error();
        return "foreground=" + (info.active == window) + " focused=" + (info.focus != IntPtr.Zero)
            + " childFocused=" + IsChild(window, info.focus);
    }
}
'@

$evidence = New-Item -ItemType Directory -Force 'test-results/rust-nsis'
$retained = New-Item -ItemType Directory -Force (Join-Path $env:RUNNER_TEMP 'rust-tested-packages')
$installer = Join-Path $retained $packages[0].Name
Copy-Item -LiteralPath $packages[0].FullName -Destination $installer
$hash = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash.ToLowerInvariant()
"$hash  $($packages[0].Name)`n" | Set-Content (Join-Path $retained 'SHA256SUMS.txt') -Encoding utf8 -NoNewline
$install = Join-Path $env:RUNNER_TEMP "rust-nsis-$PID"
if ($LegacyInstaller) {
  if (!$Candidate -or (Test-Path $install)) { throw 'Upgrade requires a fresh Windows candidate runner' }
  Invoke-Installer $LegacyInstaller "/S /D=$install"
  $legacyHash = (Get-FileHash -LiteralPath (Join-Path $install 'AgentC2.exe') -Algorithm SHA256).Hash
}
Invoke-Installer $installer "/S /D=$install"
if ($LegacyInstaller) {
  if ((Get-FileHash -LiteralPath (Join-Path $install 'AgentC2.exe') -Algorithm SHA256).Hash -eq $legacyHash) {
    throw 'The candidate did not replace the previous Rust executable'
  }
  'PASS NSIS upgraded the installed Rust desktop in place' | Tee-Object -FilePath (Join-Path $evidence 'installer-transition.txt')
}
$title = if ($Candidate) { 'AgentC2' } else { 'AgentC2 Rust Preview' }
$binaryName = if ($Candidate) { 'AgentC2.exe' } else { 'agentc2-rust-preview.exe' }
$executable = Join-Path $install $binaryName
if (!(Test-Path -LiteralPath $executable -PathType Leaf)) { throw "NSIS did not install $executable" }
# PE signature offset, then the COFF Machine field (IMAGE_FILE_MACHINE_AMD64).
$binary = [IO.BinaryReader]::new([IO.File]::OpenRead($executable))
try {
  $binary.BaseStream.Position = 0x3c
  $binary.BaseStream.Position = $binary.ReadUInt32()
  if ($binary.ReadUInt32() -ne 0x4550 -or $binary.ReadUInt16() -ne 0x8664) { throw "Expected an x64 Windows executable: $executable" }
} finally { $binary.Dispose() }

if ($Candidate) { Assert-InstalledWorkspace $executable $evidence.FullName }

$session = "nsis-$PID"
$fixture = Invoke-WSL mktemp /tmp/agentc2-nsis.XXXXXXXX
if ($fixture -notmatch '^/tmp/agentc2-nsis\.[A-Za-z0-9]{8}$') { throw "Unexpected WSL fixture path: '$fixture'" }
$app = $null
try {
  # Pass source on stdin, not through PowerShell -> wsl.exe -> tmux shell quoting.
  $source = @'
import sys, termios, time, tty

fd = sys.stdin.fileno()
canonical = termios.tcgetattr(fd)
canonical[3] &= ~termios.ECHO
try:
    tty.setcbreak(fd)
    print("FIXTURE READY", flush=True)
    prefix = sys.stdin.read(6)
finally:
    termios.tcsetattr(fd, termios.TCSANOW, canonical)
print("SHIFT PREFIX " + repr(prefix), flush=True)
token = prefix + input()
print("RECEIVED AGENTC2" if token == "AGENTC2" else "UNEXPECTED " + repr(token), flush=True)
time.sleep(120)
'@
  $source | wsl.exe --exec tee $fixture | Out-Null
  if ($LASTEXITCODE -ne 0) { throw 'Could not write the disposable WSL pane fixture' }
  $paneId = Invoke-WSL tmux -f /dev/null new-session -dP -F '#{pane_id}' -s $session python3 $fixture
  if ($paneId -notmatch '^%[0-9]+$' -or (Invoke-WSL tmux display-message -p -t $paneId '#{session_name}') -ne $session) {
    throw "Unexpected WSL tmux pane '$paneId' for fixture '$session'"
  }
  Invoke-WSL tmux set-option -t "=${session}:" status off
  $deadline = [DateTime]::UtcNow.AddSeconds(10)
  do {
    $pane = Invoke-WSL tmux capture-pane -p -t $paneId
    if ($pane -ccontains 'FIXTURE READY') { break }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  $pane | Out-File (Join-Path $evidence 'tmux-before-input.txt')
  if ($pane -cnotcontains 'FIXTURE READY') { throw "WSL fixture did not start in $paneId; see $evidence" }
  $savedDiagnostics = $env:AGENTC2_PREVIEW_PTY_DIAGNOSTICS
  try {
    $env:AGENTC2_PREVIEW_PTY_DIAGNOSTICS = '1'
    $app = Start-Process -FilePath $executable -ArgumentList '--local-session', $session -PassThru -RedirectStandardOutput (Join-Path $evidence 'native.log') -RedirectStandardError (Join-Path $evidence 'native-stderr.log')
  } finally { $env:AGENTC2_PREVIEW_PTY_DIAGNOSTICS = $savedDiagnostics }

  $deadline = [DateTime]::UtcNow.AddSeconds(40)
  do {
    if ($app.HasExited) { throw "Installed app exited $($app.ExitCode) before showing its window" }
    $app.Refresh()
    $window = $app.MainWindowHandle
    if ($window -ne [IntPtr]::Zero -and $app.MainWindowTitle -eq $title) { break }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  if ($window -eq [IntPtr]::Zero -or $app.MainWindowTitle -ne $title) { throw "Installed app window did not map (pid $($app.Id), title '$($app.MainWindowTitle)'; see $evidence)" }
  "Mapped window: $($app.MainWindowTitle) (pid $($app.Id), HWND $window)"

  # Wait for the real WSL attachment and initial xterm fit, not just a native frame.
  $clientFormat = '#{client_pid} #{client_width} #{client_height}'
  # Accept the attachment as soon as it exists. 100x30 is the seed size the
  # window may legitimately fit to, so requiring a different size here would
  # reject a healthy client; the resize assertion below proves the fit instead.
  $deadline = [DateTime]::UtcNow.AddSeconds(30)
  $rawBefore = @()
  do {
    $rawBefore = @(Invoke-WSL tmux list-clients -t "=$session" -F $clientFormat)
    $before = Parse-ClientSize $rawBefore
    if ($before) { break }
    $before = $null
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  if (!$before) {
    # Record what the window actually showed before failing, so the next run
    # says why instead of only "no client".
    try {
      Save-DesktopScreenshot (Join-Path $evidence 'attach-failed.png')
    } catch { "Screenshot unavailable: $_" | Out-File (Join-Path $evidence 'attach-failed-error.txt') }
    "exited=$($app.HasExited) title=$($app.MainWindowTitle) raw=[$($rawBefore -join ';')]" | Out-File (Join-Path $evidence 'attach-failed-state.txt')
    # Record whether this runner's WSL gives the packaged preview a terminal
    # and which WSL-side tmux clients exist, beside the screenshot, so the next
    # failure states what the preview could see instead of leaving it to
    # inference. A PTY spawned by the app is a separate question from this
    # probe's own stdio, so this is evidence, not a verdict.
    try {
      $wslTty = & wsl.exe --exec sh -c 'if [ -t 0 ] || [ -t 1 ]; then echo tty; else echo no-tty; fi' 2>&1
      "wsl stdio isatty: $wslTty" | Out-File -Append (Join-Path $evidence 'attach-failed-state.txt')
      $clients = & wsl.exe --exec tmux list-clients -F '#{client_pid} #{client_width} #{client_height}' 2>&1
      "wsl tmux clients: $clients" | Out-File -Append (Join-Path $evidence 'attach-failed-state.txt')
    } catch { "wsl stdio probe failed: $_" | Out-File -Append (Join-Path $evidence 'attach-failed-state.txt') }
    throw "Installed preview did not attach a WSL tmux client (pid/width/height: '$rawBefore'); see $evidence/attach-failed.png"
  }
  $clientPid = [int]$before.Groups['client'].Value
  $columns = [int]$before.Groups['cols'].Value
  $rows = [int]$before.Groups['rows'].Value
  "WSL tmux client before input: $($before.Value)" | Tee-Object -FilePath (Join-Path $evidence 'input-focus.txt')

  $null = (New-Object -ComObject WScript.Shell).AppActivate($app.Id)
  if ([PreviewWindow]::GetForegroundWindow() -ne $window) { throw 'Installed preview does not have keyboard focus; runner needs an interactive Windows desktop' }
  # The foreground HWND alone does not focus WebView2 / xterm. Click inside
  # the terminal pane (right of the sidebar, clear of toolbar and controls).
  $originalCursor = [System.Windows.Forms.Cursor]::Position
  $point = New-Object 'PreviewWindow+Point'
  $point.x = 480
  $point.y = 280
  if (![PreviewWindow]::ClientToScreen($window, [ref]$point)) { throw 'Could not locate the preview terminal pane' }
  try {
    [System.Windows.Forms.Cursor]::Position = [System.Drawing.Point]::new($point.x, $point.y)
    [PreviewWindow]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
    [PreviewWindow]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
    [PreviewWindow]::Focus($window) | Tee-Object -Append -FilePath (Join-Path $evidence 'input-focus.txt')
    # Keep native Shift down until WebView2 and the WSL pane have processed
    # the letters. SendKeys returns before the target has processed its input.
    try {
      [PreviewWindow]::TypeKeys($window, 'AGENTC', $true)
      $deadline = [DateTime]::UtcNow.AddSeconds(15)
      do {
        $pane = Invoke-WSL tmux capture-pane -p -t $paneId
        if ($pane -cmatch '^SHIFT PREFIX ') { break }
        Start-Sleep -Milliseconds 200
      } while ([DateTime]::UtcNow -lt $deadline)
      $pane | Out-File (Join-Path $evidence 'tmux-shift-prefix.txt')
      if ($pane -cnotcontains "SHIFT PREFIX 'AGENTC'") {
        throw 'Shifted native key input did not reach the WSL pane exactly; see tmux-shift-prefix.txt'
      }
    } finally { [PreviewWindow]::ReleaseShift() }
    [PreviewWindow]::TypeKeys($window, "2`r", $false)
    [PreviewWindow]::Focus($window) | Tee-Object -Append -FilePath (Join-Path $evidence 'input-focus.txt')
  } finally { [System.Windows.Forms.Cursor]::Position = $originalCursor }
  $deadline = [DateTime]::UtcNow.AddSeconds(15)
  do {
    $pane = Invoke-WSL tmux capture-pane -p -t $paneId
    if ($pane -ccontains 'RECEIVED AGENTC2' -or ($pane -cmatch '^UNEXPECTED ')) { break }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  $pane | Out-File (Join-Path $evidence 'tmux-pane.txt')
  if ($pane -cnotcontains 'RECEIVED AGENTC2') { throw 'Native keyboard input did not round-trip through the installed preview to WSL tmux; see tmux-pane.txt' }

  # SWP_NOMOVE | SWP_NOZORDER: resize the actual window, not the PTY directly.
  if (![PreviewWindow]::SetWindowPos($window, [IntPtr]::Zero, 0, 0, 720, 440, 0x0006)) { throw 'Native preview resize failed' }
  $deadline = [DateTime]::UtcNow.AddSeconds(15)
  do {
    $rawAfter = @(Invoke-WSL tmux list-clients -t "=$session" -F $clientFormat)
    $after = Parse-ClientSize $rawAfter
    # The preview fits a client it owns by releasing it and attaching its
    # replacement at the new size, so the PID changes; one client remains.
    if ($after -and [int]$after.Groups['client'].Value -ne $clientPid -and [int]$after.Groups['cols'].Value -lt $columns -and [int]$after.Groups['rows'].Value -lt $rows) { break }
    $after = $null
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  "WSL tmux client pid/width/height: '$($before.Value)' -> '$rawAfter'" | Tee-Object -FilePath (Join-Path $evidence 'resize.txt')
  if (!$after) { throw 'Windows preview resize did not refit the WSL tmux client' }
  'PASS installed NSIS preview mapped, native keyboard reached WSL tmux, and native resize changed PTY dimensions'
  if ($LegacyInstaller) {
    $null = $app.CloseMainWindow()
    if (!$app.WaitForExit(10000)) { throw 'Rust app did not exit before rollback' }
    Invoke-Installer (Join-Path $install 'uninstall.exe') '/S'
    Invoke-Installer $LegacyInstaller "/S /D=$install"
    if ((Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash -ne $legacyHash -or
        (Invoke-WSL tmux display-message -p -t $paneId '#{session_name}') -ne $session) {
      throw 'Rollback did not restore the previous Rust executable and keep the live tmux session'
    }
    'PASS Rust 0.5.1 rollback restored the original executable with the same WSL tmux pane' |
      Tee-Object -FilePath (Join-Path $evidence 'installer-transition.txt') -Append
  }
} finally {
  if ($app -and !$app.HasExited) { Stop-Process -InputObject $app -Force }
  & wsl.exe --exec tmux kill-session -t "=$session" 2>$null
  & wsl.exe --exec rm -- $fixture
}
