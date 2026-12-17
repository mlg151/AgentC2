param([Parameter(Mandatory)][string]$BundleDir)
$ErrorActionPreference = 'Stop'

function Invoke-WSL {
  & wsl.exe --exec @args
  if ($LASTEXITCODE -ne 0) { throw "wsl.exe failed ($LASTEXITCODE): $args" }
}

$packages = @(Get-ChildItem -LiteralPath (Join-Path $BundleDir 'nsis') -Filter '*.exe' -File)
if ($packages.Count -ne 1 -or $packages[0].Length -eq 0) { throw "Expected exactly one nonempty NSIS installer under $BundleDir/nsis" }
if ((Invoke-WSL printenv WSL_DISTRO_NAME) -ne 'AgentC2-CI') { throw 'NSIS PTY probe requires the disposable AgentC2-CI WSL distro as default' }

Add-Type -AssemblyName System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class PreviewWindow {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
}
'@

$evidence = New-Item -ItemType Directory -Force 'test-results/rust-nsis'
$retained = New-Item -ItemType Directory -Force (Join-Path $env:RUNNER_TEMP 'rust-tested-packages')
$installer = Join-Path $retained $packages[0].Name
Copy-Item -LiteralPath $packages[0].FullName -Destination $installer
$hash = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash.ToLowerInvariant()
"$hash  $($packages[0].Name)`n" | Set-Content (Join-Path $retained 'SHA256SUMS.txt') -Encoding utf8 -NoNewline
$install = Join-Path $env:RUNNER_TEMP "rust-nsis-$PID"
$setup = Start-Process -FilePath $installer -ArgumentList "/S /D=$install" -Wait -PassThru
if ($setup.ExitCode -ne 0) { throw "NSIS installer exited $($setup.ExitCode): $($packages[0].FullName)" }
$executable = Join-Path $install 'agentc2-rust-preview.exe'
if (!(Test-Path -LiteralPath $executable -PathType Leaf)) { throw "NSIS did not install $executable" }
# PE signature offset, then the COFF Machine field (IMAGE_FILE_MACHINE_AMD64).
$binary = [IO.BinaryReader]::new([IO.File]::OpenRead($executable))
try {
  $binary.BaseStream.Position = 0x3c
  $binary.BaseStream.Position = $binary.ReadUInt32()
  if ($binary.ReadUInt32() -ne 0x4550 -or $binary.ReadUInt16() -ne 0x8664) { throw "Expected an x64 Windows executable: $executable" }
} finally { $binary.Dispose() }

$session = "nsis-$PID"
$app = $null
try {
  $paneId = Invoke-WSL tmux -f /dev/null new-session -dP -F '#{pane_id}' -s $session sh -c 'stty -echo; read -r token; case $token in AGENTC2) echo RECEIVED AGENTC2;; esac; exec sleep 120'
  if ($paneId -notmatch '^%[0-9]+$' -or (Invoke-WSL tmux display-message -p -t $paneId '#{session_name}') -ne $session) {
    throw "Unexpected WSL tmux pane '$paneId' for fixture '$session'"
  }
  Invoke-WSL tmux set-option -t "=${session}:" status off
  $app = Start-Process -FilePath $executable -ArgumentList '--local-session', $session -PassThru -RedirectStandardOutput (Join-Path $evidence 'native.log') -RedirectStandardError (Join-Path $evidence 'native-stderr.log')

  $deadline = [DateTime]::UtcNow.AddSeconds(40)
  do {
    if ($app.HasExited) { throw "Installed preview exited $($app.ExitCode) before showing its window" }
    $app.Refresh()
    $window = $app.MainWindowHandle
    if ($window -ne [IntPtr]::Zero -and $app.MainWindowTitle -eq 'AgentC2 Rust Preview') { break }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  if ($window -eq [IntPtr]::Zero -or $app.MainWindowTitle -ne 'AgentC2 Rust Preview') { throw "Installed preview window did not map (pid $($app.Id), title '$($app.MainWindowTitle)'; see $evidence)" }
  "Mapped window: $($app.MainWindowTitle) (pid $($app.Id), HWND $window)"

  # Wait for the real WSL attachment and initial xterm fit, not just a native frame.
  $deadline = [DateTime]::UtcNow.AddSeconds(30)
  do {
    $before = Invoke-WSL tmux list-clients -t "=$session" -F '#{client_width} #{client_height}'
    if ($before -ne '100 30' -and $before -match '^([0-9]+) ([0-9]+)$') { break }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  if ($before -eq '100 30' -or $before -notmatch '^([0-9]+) ([0-9]+)$') { throw "Installed preview did not attach and fit the WSL tmux client (dimensions: '$before')" }
  $columns = [int]$Matches[1]
  $rows = [int]$Matches[2]

  $null = (New-Object -ComObject WScript.Shell).AppActivate($app.Id)
  if ([PreviewWindow]::GetForegroundWindow() -ne $window) { throw 'Installed preview does not have keyboard focus; runner needs an interactive Windows desktop' }
  [System.Windows.Forms.SendKeys]::SendWait('AGENTC2{ENTER}')
  $deadline = [DateTime]::UtcNow.AddSeconds(15)
  do {
    $pane = Invoke-WSL tmux capture-pane -p -t $paneId
    if ($pane -contains 'RECEIVED AGENTC2') { break }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  $pane | Out-File (Join-Path $evidence 'tmux-pane.txt')
  if ($pane -notcontains 'RECEIVED AGENTC2') { throw 'Native keyboard input did not round-trip through the installed preview to WSL tmux' }

  # SWP_NOMOVE | SWP_NOZORDER: resize the actual window, not the PTY directly.
  if (![PreviewWindow]::SetWindowPos($window, [IntPtr]::Zero, 0, 0, 720, 440, 0x0006)) { throw 'Native preview resize failed' }
  $deadline = [DateTime]::UtcNow.AddSeconds(15)
  do {
    $after = Invoke-WSL tmux list-clients -t "=$session" -F '#{client_width} #{client_height}'
    if ($after -match '^([0-9]+) ([0-9]+)$' -and [int]$Matches[1] -lt $columns -and [int]$Matches[2] -lt $rows) { break }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  "WSL tmux client: '$before' -> '$after'" | Tee-Object -FilePath (Join-Path $evidence 'resize.txt')
  if ($after -notmatch '^([0-9]+) ([0-9]+)$' -or [int]$Matches[1] -ge $columns -or [int]$Matches[2] -ge $rows) { throw 'Windows preview resize did not shrink the WSL tmux client' }
  'PASS installed NSIS preview mapped, native keyboard reached WSL tmux, and native resize changed PTY dimensions'
} finally {
  if ($app -and !$app.HasExited) { Stop-Process -InputObject $app -Force }
  & wsl.exe --exec tmux kill-session -t "=$session" 2>$null
}
