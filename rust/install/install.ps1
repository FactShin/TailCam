<#
  TailCam 2 installer for Windows.

  Downloads the release build, checks it against the release's SHA256SUMS,
  puts it in %LOCALAPPDATA%\TailCam\bin, sets the node up, and registers the
  logon Scheduled Task. An existing TailCam (1.x or 2.x) is upgraded in place:
  recordings, settings, the database and the task's name are kept, and if the
  new service does not come up the previous program is put back.

  Windows on ARM runs the x64 build under emulation (Windows 11).

  A full transcript of every run is written to
  %LOCALAPPDATA%\TailCam\install-<timestamp>.log.

  This is the installer for the native build. Until 2.0 is released the
  scripts at the top of the repository still install TailCam 1.x.
#>
[CmdletBinding()]
param(
  [ValidateRange(0, 65535)][int]$Port = 0,
  [string]$Version = $env:TAILCAM_VERSION,
  [ValidateSet("", "hub", "camera", "storage", "compute", "all-in-one")]
  [string]$Preset = $env:TAILCAM_PRESET,
  [string]$NodeName = $env:TAILCAM_NODE_NAME,
  # A folder or URL prefix holding tailcam-<version>-windows-x86_64.tar.gz and
  # SHA256SUMS, to install from a mirror or a build of your own.
  [string]$ReleaseBase = $env:TAILCAM_RELEASE_BASE,
  [switch]$NoColor,
  [switch]$NoService,
  [switch]$NoTailscale,
  [switch]$NonInteractive,
  # Apple Home and Home Assistant are part of TailCam and on unless switched off.
  [switch]$NoHomeKit,
  [switch]$NoHomeAssistant,
  # From the 1.x installer, whose command lines are still written down in
  # people's notes. -Ref chose a branch to install from source and is
  # ignored; this installer never installs Tailscale itself.
  [string]$Ref = $env:TAILCAM_REF,
  [switch]$NoTailscaleInstall
)

$ErrorActionPreference = "Stop"
$Repo = "factshin/tailcam"
$AppDir = Join-Path $env:LOCALAPPDATA "TailCam"
$BinDir = Join-Path $AppDir "bin"
$Exe = Join-Path $BinDir "tailcam.exe"
$OldVenv = Join-Path $AppDir "venv"
$LogPath = Join-Path $AppDir ("install-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".log")
$Platform = "windows-x86_64"

function Info($m) { if ($NoColor -or $env:NO_COLOR) { Write-Host "==> $m" } else { Write-Host "==> $m" -ForegroundColor Cyan } }
function Warn($m) { if ($NoColor -or $env:NO_COLOR) { Write-Host "!!  $m" } else { Write-Host "!!  $m" -ForegroundColor Yellow } }
# Never `exit`: under `irm | iex` that closes the whole window before the
# error can be read. Throw; the driver at the bottom shows it and pauses.
function Fail($m) { throw $m }

# Windows PowerShell 5.1 turns a native command's stderr into a terminating
# error when $ErrorActionPreference is "Stop". Run native commands relaxed
# and look at $LASTEXITCODE.
function Invoke-Native([scriptblock]$Block) {
  $prev = $ErrorActionPreference
  $ErrorActionPreference = "Continue"
  try { & $Block } finally { $ErrorActionPreference = $prev }
}

function Get-ReleaseFile($name, $target) {
  $source = "$ReleaseBase/$name"
  if ($ReleaseBase -match '^https?://') {
    # Windows PowerShell 5.1 defaults to TLS 1.0 on older systems.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $ProgressPreference = "SilentlyContinue"
    Invoke-WebRequest -Uri $source -OutFile $target -UseBasicParsing
  } else {
    Copy-Item -Path (Join-Path $ReleaseBase $name) -Destination $target -Force
  }
}

function Stop-TailCam {
  # A running program cannot be replaced on Windows, and the cameras must be
  # free for the new one. This covers the 2.x server and a 1.x one.
  Stop-ScheduledTask -TaskName "TailCam" -ErrorAction SilentlyContinue
  Get-Process tailcam, tailcamw -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -like "$BinDir*" } |
    Stop-Process -Force -ErrorAction SilentlyContinue
  Get-Process pythonw, python -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -like "$OldVenv*" } |
    Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 1
}

function Install-TailCam {
  Info "TAILCAM / download, check, install, configure, start"
  if ([Environment]::Is64BitOperatingSystem -ne $true) { Fail "TailCam needs 64-bit Windows." }

  # --- which release -----------------------------------------------------------
  if ($ReleaseBase) {
    if (-not $Version) { Fail "-ReleaseBase needs -Version too." }
  } else {
    if (-not $Version) {
      Info "Looking up the latest TailCam release"
      [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
      try {
        $latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -UseBasicParsing
      } catch { Fail "Could not reach GitHub to find the latest release. Try again, or pass -Version." }
      $Version = ([string]$latest.tag_name).TrimStart("v")
      if (-not $Version) { Fail "GitHub did not name a latest release." }
    }
    $script:ReleaseBase = "https://github.com/$Repo/releases/download/v$Version"
  }
  if ($Version -notmatch '^[0-9A-Za-z.+-]+$') { Fail "That does not look like a version: $Version" }

  # --- download and verify -----------------------------------------------------
  $work = Join-Path ([IO.Path]::GetTempPath()) ("tailcam-install-" + [Guid]::NewGuid().ToString("N"))
  New-Item -ItemType Directory -Force -Path $work | Out-Null
  $previous = Join-Path $BinDir "previous"
  $replaced = $false
  try {
    $archive = "tailcam-$Version-$Platform.tar.gz"
    Info "Downloading TailCam $Version for $Platform"
    try { Get-ReleaseFile $archive (Join-Path $work $archive) }
    catch { Fail "Could not download $archive. Is there a $Platform build of $Version?" }
    try { Get-ReleaseFile "SHA256SUMS" (Join-Path $work "SHA256SUMS") }
    catch { Fail "Could not download SHA256SUMS; refusing to install something unchecked." }
    $expected = ""
    foreach ($line in Get-Content (Join-Path $work "SHA256SUMS")) {
      $fields = $line.Trim() -split '\s+', 2
      if ($fields.Count -eq 2 -and $fields[1].TrimStart("*") -eq $archive) { $expected = $fields[0].ToLower() }
    }
    if (-not $expected) { Fail "SHA256SUMS does not list $archive." }
    $actual = (Get-FileHash -Algorithm SHA256 -Path (Join-Path $work $archive)).Hash.ToLower()
    if ($expected -ne $actual) {
      Fail "Checksum mismatch for ${archive}: the download is damaged or is not what was published. Expected $expected, got $actual."
    }
    # tar ships with Windows 10 1803 and later.
    Invoke-Native { & tar -xzf (Join-Path $work $archive) -C $work }
    if ($LASTEXITCODE -ne 0) { Fail "Could not unpack $archive (tar exited with $LASTEXITCODE)." }
    $unpacked = Join-Path $work "tailcam-$Version-$Platform"
    if (-not (Test-Path (Join-Path $unpacked "tailcam.exe"))) { Fail "The archive has no tailcam.exe in it." }
    Invoke-Native { & (Join-Path $unpacked "tailcam.exe") --version | Out-Null }
    if ($LASTEXITCODE -ne 0) { Fail "The downloaded program does not run on this machine." }

    # --- put it in place -------------------------------------------------------
    Stop-TailCam
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    if (Test-Path $previous) { Remove-Item -Recurse -Force $previous }
    if (Test-Path $Exe) {
      # Kept until the new service has been seen to work.
      New-Item -ItemType Directory -Force -Path $previous | Out-Null
      Get-ChildItem -Path $BinDir -Filter "tailcam*.exe" | Move-Item -Destination $previous -Force
    }
    Copy-Item -Path (Join-Path $unpacked "tailcam*.exe") -Destination $BinDir -Force
    $replaced = $true

    # On PATH for this user (new terminals). A 1.x install put its Python
    # environment's Scripts folder there; the new program takes its place.
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $userPath) { $userPath = "" }
    $oldScripts = Join-Path $OldVenv "Scripts"
    $parts = @(($userPath -split ';') | Where-Object { $_ -and $_ -ne $oldScripts })
    if ($parts -notcontains $BinDir) { $parts += $BinDir }
    $newPath = $parts -join ';'
    if ($newPath -ne $userPath) {
      [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
      Info "Added TailCam to your PATH - open a NEW terminal to use the 'tailcam' command."
    }

    # --- configure -------------------------------------------------------------
    $setup = @("setup")
    if ($Preset) { $setup += @("--preset", $Preset) }
    if ($NodeName) { $setup += @("--node-name", $NodeName) }
    if ($Port -gt 0) { $setup += @("--port", "$Port") }
    if ($NoHomeKit) { $setup += "--no-homekit" }
    if ($NoHomeAssistant) { $setup += "--no-homeassistant" }
    Invoke-Native { & $Exe @setup }
    if ($LASTEXITCODE -ne 0) { Fail "Setup failed." }

    # --- Apple Home and Home Assistant ------------------------------------------
    # Nothing here may fail the install: TailCam works without either.
    if (-not $NoHomeKit) {
      # The HomeKit bridge runs on a Python library. Where this PC shows cameras
      # in Apple Home and cannot yet, fetch it once; the command says nothing
      # when there is nothing to do.
      Invoke-Native { & $Exe addon install homekit --if-wanted }
      if ($LASTEXITCODE -ne 0) { Warn "Apple Home is not set up yet. When you want it, run: tailcam addon install homekit" }
    }
    # They connect to this PC, so its firewall has to let the home network in.
    # Do it before TailCam first listens, or Windows shows its own firewall
    # question.
    $HomeNetwork = -not ($NoHomeKit -and $NoHomeAssistant)
    if ($HomeNetwork) {
      Info "Apple Home and Home Assistant"
      $net = @("network-setup")
      if ($NonInteractive) { $net += "--non-interactive" }
      try { Invoke-Native { & $Exe @net } } catch { Warn "Firewall not checked: $_" }
    }

    # --- service ---------------------------------------------------------------
    if ($NoService) {
      Warn "Service not registered (-NoService). Start it when ready with: tailcam install-service"
    } else {
      Info "Registering the logon task"
      Invoke-Native { & $Exe install-service }
      if ($LASTEXITCODE -ne 0) { Fail "The logon task could not be registered." }
      Invoke-Native { & $Exe service-readiness --timeout 60 }
      if ($LASTEXITCODE -ne 0) { Fail "The new TailCam did not come up. Its log is shown by: tailcam status" }
      if (Test-Path $previous) { Remove-Item -Recurse -Force $previous }
    }
    $replaced = $false
  } catch {
    if ($replaced -and (Test-Path (Join-Path $previous "tailcam.exe"))) {
      Warn "Putting the previous TailCam back."
      Stop-TailCam
      Get-ChildItem -Path $previous -Filter "tailcam*.exe" | Copy-Item -Destination $BinDir -Force
      if (-not $NoService) { Invoke-Native { & $Exe install-service | Out-Null } }
    }
    throw
  } finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
  }

  # --- Tailscale ---------------------------------------------------------------
  if (-not $NoTailscale -and -not $NoService) {
    $tailscale = Get-Command tailscale -ErrorAction SilentlyContinue
    if (-not $tailscale -and (Test-Path "$env:ProgramFiles\Tailscale\tailscale.exe")) { $tailscale = $true }
    if ($tailscale) {
      Info "Publishing the dashboard on your tailnet"
      Invoke-Native { & $Exe tailscale serve }
      if ($LASTEXITCODE -ne 0) { Warn "tailscale serve failed. The dashboard still works on the local network." }
    } else {
      Warn "Tailscale is not installed. Get it from https://tailscale.com/download/windows, sign in, then run: tailcam tailscale serve"
    }
  }

  # --- Start menu -----------------------------------------------------------------
  Invoke-Native { & $Exe app install | Out-Null }
  if ($LASTEXITCODE -eq 0) { Info "Added TailCam to the Start menu" }
  else { Warn "Could not create the Start menu shortcut (run 'tailcam app install' later)." }
  if ($Ref) { Warn "-Ref is from the TailCam 1.x installer and is ignored: TailCam 2 installs a release (-Version X.Y.Z)." }

  if (Test-Path (Join-Path $OldVenv "Scripts\python.exe")) {
    Info "Your TailCam 1.x Python environment is kept at $OldVenv"
    Write-Host "    TailCam 2 does not need it to run. Its optional Python add-on uses it for HomeKit,"
    Write-Host "    model training and your own plugins, so those keep working. See: tailcam addon status"
  }

  Write-Host ""
  Info "TailCam $Version installed."
  Invoke-Native { & $Exe status }
  Write-Host ""
  if (-not $NoService) {
    Info "Open the dashboard at one of the addresses above."
    if ($HomeNetwork) {
      Write-Host ""
      Info "Apple Home and Home Assistant (looking around your network...)"
      try { Invoke-Native { & $Exe network-setup --summary } } catch { Warn "$_" }
    }
  }
  Info "Install log: $LogPath"
}

# --- driver: transcript and readable failures ----------------------------------
New-Item -ItemType Directory -Force -Path $AppDir | Out-Null
$TranscriptStarted = $false
try { Start-Transcript -Path $LogPath -Force | Out-Null; $TranscriptStarted = $true } catch { }
try {
  Install-TailCam
} catch {
  Write-Host ""
  Write-Host ("xx  " + $_.Exception.Message) -ForegroundColor Red
  Write-Host ("    Full install log: " + $LogPath) -ForegroundColor Yellow
  # Keep the window open so the error can be read, unless nobody is there.
  if (-not $NonInteractive -and -not $env:TAILCAM_INSTALL_NONINTERACTIVE -and [Environment]::UserInteractive) {
    try { Read-Host "Press Enter to close" | Out-Null } catch { }
  }
  throw
} finally {
  if ($TranscriptStarted) { try { Stop-Transcript | Out-Null } catch { } }
}
