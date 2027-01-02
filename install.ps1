<#
  TailCam installer for Windows.

  Run:
    irm https://raw.githubusercontent.com/factshin/tailcam/main/install.ps1 | iex

  Installs TailCam into a per-user virtualenv, registers a logon Scheduled Task,
  and (when Tailscale is running) exposes the dashboard over your tailnet.

  Windows on ARM (Surface / Snapdragon X): TailCam's camera stack (OpenCV)
  publishes no native ARM64 wheels yet, so this installer uses x64 Python,
  which Windows 11 runs transparently under emulation. Requires Windows 11  -
  Windows 10 on ARM cannot emulate x64.

  A full transcript of every run is written to
  %LOCALAPPDATA%\TailCam\install-<timestamp>.log  -  if anything goes wrong,
  that file has the whole story.
#>
[CmdletBinding()]
param(
  [ValidateRange(0, 65535)][int]$Port = 0,
  [string]$Ref = $env:TAILCAM_REF,
  [string]$Version = "1.11.0",
  [ValidateSet("", "hub", "camera", "storage", "compute", "all-in-one")]
  [string]$Preset = $env:TAILCAM_PRESET,
  [string]$NodeName = $env:TAILCAM_NODE_NAME,
  [switch]$NoColor,
  [switch]$NoService,
  [switch]$NoTailscale,
  [switch]$NoTailscaleInstall,
  [switch]$NonInteractive
)

$ErrorActionPreference = "Stop"
$VersionExplicit = $PSBoundParameters.ContainsKey("Version")
$Repo = "factshin/tailcam"
$AppDir = Join-Path $env:LOCALAPPDATA "TailCam"
$VenvDir = Join-Path $AppDir "venv"
$BackupDir = "$VenvDir.old"
$LegacyVenvDir = Join-Path $env:LOCALAPPDATA "AnyCam\venv"
$LogPath = Join-Path $AppDir ("install-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".log")

# ARM64 detection. PROCESSOR_ARCHITEW6432 catches the case where this script
# itself runs inside an emulated x64 PowerShell on an ARM64 machine.
$IsArm64 = ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") -or ($env:PROCESSOR_ARCHITEW6432 -eq "ARM64")

function Info($m) { if ($NoColor -or $env:NO_COLOR) { Write-Host "==> $m" } else { Write-Host "==> $m" -ForegroundColor Cyan } }
function Warn($m) { if ($NoColor -or $env:NO_COLOR) { Write-Host "!!  $m" } else { Write-Host "!!  $m" -ForegroundColor Yellow } }
# NEVER `exit` here: under `irm | iex` the script runs in the session scope, so
# `exit` kills the whole PowerShell window before the error can be read. Throw
# instead  -  the try/catch at the bottom shows the message, points at the log,
# and pauses so the window stays open.
function Fail($m) { throw $m }

# Windows PowerShell 5.1 turns a native command's stderr into a terminating
# NativeCommandError when $ErrorActionPreference is "Stop" and the stream is
# redirected (`2>$null`)  -  so a harmless probe like `python -c ...` or
# `tailscale status --json` killed the install. Run such probes with the
# preference relaxed; the caller still inspects $LASTEXITCODE / output.
function Invoke-Native([scriptblock]$Block) {
  $prev = $ErrorActionPreference
  $ErrorActionPreference = "Continue"
  try { & $Block } finally { $ErrorActionPreference = $prev }
}

# --- locate / install Python 3.10+ (x64 on ARM64 machines) -------------------
function Test-PyVersion($exe, $argList) {
  try {
    Invoke-Native { & $exe @argList -c "import sys; raise SystemExit(0 if sys.version_info[:2] >= (3, 10) else 1)" 2>$null }
    return ($LASTEXITCODE -eq 0)
  } catch { return $false }
}

function Get-PyMachine($exe, $argList) {
  try {
    $m = Invoke-Native { & $exe @argList -c "import platform; print(platform.machine())" 2>$null }
    if ($LASTEXITCODE -eq 0) { return ("$m").Trim() }
  } catch { }
  return ""
}

function Find-Python {
  $rejectedArm = $false
  $candidates = @()
  if (Get-Command py -ErrorAction SilentlyContinue) { $candidates += ,@{ Exe = "py"; Args = @("-3") } }
  foreach ($name in @("python", "python3")) {
    if (Get-Command $name -ErrorAction SilentlyContinue) { $candidates += ,@{ Exe = $name; Args = @() } }
  }
  foreach ($cand in $candidates) {
    if (-not (Test-PyVersion $cand.Exe $cand.Args)) { continue }
    if ($IsArm64) {
      # A native ARM64 interpreter cannot install TailCam: OpenCV (and several
      # other dependencies) ship no win_arm64 wheels. Only accept x64 builds,
      # which Windows 11 runs under emulation.
      $machine = Get-PyMachine $cand.Exe $cand.Args
      if ($machine -eq "ARM64" -or $machine -eq "aarch64") {
        $script:RejectedArmPython = $true
        Warn ("Skipping " + $cand.Exe + "  -  it's native ARM64 Python, but TailCam needs x64 " +
              "Python on this PC (OpenCV has no ARM64 wheels yet; x64 runs via Windows emulation).")
        continue
      }
    }
    return $cand
  }
  return $null
}

function Install-X64Python {
  if (Get-Command winget -ErrorAction SilentlyContinue) {
    $wingetArgs = @("install", "-e", "--id", "Python.Python.3.12", "--silent",
                    "--accept-package-agreements", "--accept-source-agreements")
    if ($IsArm64) {
      # winget prefers the native (arm64) build by default; force x64.
      Info "ARM64 PC detected  -  installing x64 Python 3.12 (runs via Windows 11 emulation),"
      Info "because OpenCV publishes no native ARM64 wheels yet."
      $wingetArgs += @("--architecture", "x64")
    } else {
      Info "Installing Python 3.12 via winget..."
    }
    & winget @wingetArgs
    if ($LASTEXITCODE -ne 0) { Warn "winget returned exit code $LASTEXITCODE (may be fine if already installed)." }
    $env:Path = [System.Environment]::GetEnvironmentVariable("Path", "Machine") + ";" +
                [System.Environment]::GetEnvironmentVariable("Path", "User")
    return
  }
  # No winget: fetch the official x64 installer from python.org.
  $pyUrl = "https://www.python.org/ftp/python/3.12.10/python-3.12.10-amd64.exe"
  $pyExe = Join-Path $env:TEMP "python-3.12.10-amd64.exe"
  Info "winget not found  -  downloading x64 Python from python.org..."
  Invoke-WebRequest -Uri $pyUrl -OutFile $pyExe
  Start-Process -FilePath $pyExe -ArgumentList "/quiet", "InstallAllUsers=0", "PrependPath=1" -Wait
  $env:Path = [System.Environment]::GetEnvironmentVariable("Path", "Machine") + ";" +
              [System.Environment]::GetEnvironmentVariable("Path", "User")
}

function Test-JarvisPackages($venv) {
  # Jarvis is the optional voice assistant ('tailcam[jarvis]'). Look for both
  # folders: httpx2 alone also comes with the AI training extras.
  $site = Join-Path $venv "Lib\site-packages"
  return ((Test-Path (Join-Path $site "httpx2")) -and (Test-Path (Join-Path $site "qrcode")))
}

function Stop-TailCamProcesses {
  Stop-ScheduledTask -TaskName "TailCam Jarvis" -ErrorAction SilentlyContinue
  Stop-ScheduledTask -TaskName "TailCam" -ErrorAction SilentlyContinue
  Stop-ScheduledTask -TaskName "AnyCam" -ErrorAction SilentlyContinue
  Get-Process pythonw, python -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -like "$VenvDir*" -or $_.Path -like "$LegacyVenvDir*" } |
    Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 1
}

function Test-WebView2 {
  # WebView2 Runtime is registered under EdgeUpdate Clients (per-machine or
  # per-user). Its absence isn't fatal  -  the app falls back to the browser.
  $guid = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
  foreach ($root in @("HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients",
                      "HKLM:\SOFTWARE\Microsoft\EdgeUpdate\Clients",
                      "HKCU:\SOFTWARE\Microsoft\EdgeUpdate\Clients")) {
    $v = (Get-ItemProperty "$root\$guid" -ErrorAction SilentlyContinue).pv
    if ($v -and $v -ne "0.0.0.0") { return $true }
  }
  return $false
}

function Setup-DesktopApp($venvPy) {
  # The tray app (issue #38): optional backends + a Start-menu shortcut. The
  # embedded dashboard window needs the WebView2 Runtime; without it the app
  # still works and opens the dashboard in the browser instead.
  Write-Host ""
  Info "Installing the TailCam desktop app (tray + Start menu)"
  if (-not (Test-WebView2)) {
    Warn "Microsoft Edge WebView2 Runtime not detected  -  the dashboard will open in your"
    Warn "browser. For the embedded window, install it from:"
    Write-Host "        https://developer.microsoft.com/microsoft-edge/webview2/"
  }
  & $venvPy -m pip install --quiet "pywebview>=5" "pystray>=0.19" "pillow>=10"
  if ($LASTEXITCODE -eq 0) {
    & $venvPy -m tailcam app install --autostart
  } else {
    Warn "Desktop backends failed to install  -  skip for now; retry: pip install 'tailcam[desktop]'"
  }
}

function Install-TailCam {
  $script:RejectedArmPython = $false
  $py = Find-Python
  if (-not $py) {
    if ($script:RejectedArmPython) {
      Warn "Only native ARM64 Python was found; installing x64 Python alongside it."
    } else {
      Warn "Python 3.10+ not found."
    }
    Install-X64Python
    $py = Find-Python
    if (-not $py) {
      Fail ("Python 3.10+ (x64) is required. Install it from https://www.python.org/downloads/ " +
            "(pick the 64-bit/AMD64 installer and check 'Add to PATH'), then re-run this installer.")
    }
  }
  Info ("Using Python: " + $py.Exe + " " + ($py.Args -join " "))

  # --- non-destructive install, built AT THE FINAL PATH -----------------------
  # pip's Windows console-script launchers (tailcam.exe, pip.exe) embed the
  # ABSOLUTE path of their interpreter at install time, so a venv built at
  # venv.new and renamed to venv leaves every launcher pointing at a path that
  # no longer exists ("Fatal error in launcher: Unable to create process").
  # Windows venvs are not relocatable. So instead: set the OLD venv aside with
  # a rename (cheap, reversible), build the new one at its final path, and put
  # the old one back if pip fails  -  a failed upgrade never bricks a node.
  New-Item -ItemType Directory -Force -Path $AppDir | Out-Null
  if (Test-Path $BackupDir) { Remove-Item -Recurse -Force $BackupDir -ErrorAction SilentlyContinue }
  # Jarvis lives in the same venv: remember what there was before it is replaced.
  # Its task counts as well: its packages may have got lost in an earlier run.
  $JarvisTask = Get-ScheduledTask -TaskName "TailCam Jarvis" -ErrorAction SilentlyContinue
  $HadJarvis = [bool]$JarvisTask -or (Test-JarvisPackages $VenvDir)
  $JarvisWasRunning = $JarvisTask -and ($JarvisTask.State -eq "Running")
  $HadPrevious = $false
  # A legacy-only install can still write config or hold venv files open.
  # Stop both layouts before configuration migration or starting the new build.
  if ((Test-Path $VenvDir) -or (Test-Path $LegacyVenvDir)) {
    Info "Stopping TailCam and legacy AnyCam processes"
    Stop-TailCamProcesses
  }
  if (Test-Path $VenvDir) {
    Info "Setting the current install aside (restored automatically if this run fails)"
    try {
      Move-Item $VenvDir $BackupDir
      $HadPrevious = $true
    } catch {
      Fail ("Couldn't set aside the current install at $VenvDir  -  a TailCam process or " +
            "terminal is holding files open. Close them (or reboot) and re-run the installer.")
    }
  }

  function Restore-Previous($why) {
    Stop-TailCamProcesses
    Disable-ScheduledTask -TaskName "TailCam" -ErrorAction SilentlyContinue | Out-Null
    Remove-Item -Recurse -Force $VenvDir -ErrorAction SilentlyContinue
    if ($HadPrevious) {
      Move-Item $BackupDir $VenvDir
      Warn "Previous installation restored at $VenvDir; service left stopped."
      if ($JarvisWasRunning) {
        Info "Starting Jarvis again"
        Start-ScheduledTask -TaskName "TailCam Jarvis" -ErrorAction SilentlyContinue
      }
    }
    Fail "$why Repair the saved config before running: tailcam install-service"
  }

  Info "Creating virtualenv at $VenvDir"
  $PyArgs = $py.Args
  & $py.Exe @PyArgs -m venv $VenvDir
  if ($LASTEXITCODE -ne 0) { Restore-Previous "Failed to create the virtualenv (python -m venv). See the log for details." }
  $VenvPy = Join-Path $VenvDir "Scripts\python.exe"
  $TailcamBin = Join-Path $VenvDir "Scripts\tailcam.exe"
  $Scripts = Join-Path $VenvDir "Scripts"

  & $VenvPy -m pip install --upgrade pip
  if ($env:TAILCAM_VERSION -and -not $VersionExplicit) { $Version = $env:TAILCAM_VERSION }
  $Spec = "tailcam==$Version"
  if ($Ref) { $Spec = "https://github.com/$Repo/archive/$Ref.zip" }
  Info "Installing TailCam from $Spec"
  & $VenvPy -m pip install $Spec
  if ($LASTEXITCODE -ne 0) {
    if ($IsArm64) {
      Restore-Previous ("pip install failed. This is an ARM64 PC: make sure the Python used above is x64 " +
            "(this installer selects it automatically) and that you're on Windows 11, which can " +
            "run x64 programs under emulation. Scroll up for pip's error, or read the log.")
    }
    Restore-Previous "pip install failed. Scroll up for pip's error, or read the log."
  }
  if (-not (Test-Path $TailcamBin)) {
    Restore-Previous "tailcam.exe was not created by pip  -  the install is incomplete. See the log."
  }
  # Configure before registration or backup disposal. Failed configuration keeps
  # the restored service STOPPED: older versions may enable unsafe defaults.
  $SetupArgs = @("--json")
  if ($Preset) { $SetupArgs += @("--preset", $Preset) }
  if ($NodeName) { $SetupArgs += @("--node-name", $NodeName) }
  if ($Port) { $SetupArgs += @("--port", "$Port") }
  $SetupText = & $VenvPy -m tailcam setup @SetupArgs
  if ($LASTEXITCODE -ne 0) { Restore-Previous "Setup failed." }
  try { $NodeSetup = $SetupText | ConvertFrom-Json }
  catch { Restore-Previous "Setup returned an invalid result." }
  Info ("Workloads: " + ($NodeSetup.roles -join ", "))
  Info ("Dashboard when running: " + $NodeSetup.url)

  # A new venv comes without extras: put Jarvis's packages back from what TailCam
  # was just installed from. Best effort, a failure here never fails the install.
  # Releases before 1.11.0 don't have it.
  $HasJarvis = Test-Path (Join-Path $VenvDir "Lib\site-packages\tailcam\jarvis_cli.py")
  if ($HadJarvis -and $HasJarvis) {
    $JarvisSpec = "tailcam[jarvis]==$Version"
    if ($Ref) { $JarvisSpec = "tailcam[jarvis] @ $Spec" }
    Info "Putting Jarvis's packages back ($JarvisSpec)"
    try { & $VenvPy -m pip install $JarvisSpec } catch { Warn "$_" }
    # Look again afterwards: pip only warns when a release has no such extra.
    if ($LASTEXITCODE -ne 0 -or -not (Test-JarvisPackages $VenvDir)) {
      Warn "Jarvis's packages could not be put back; run: tailcam jarvis install"
    }
  }

  # New install verified only after registration AND local startup succeed.
  if (-not $NoService) {
    try {
      Info "Registering logon task"
      & $VenvPy -m tailcam install-service
      if ($LASTEXITCODE -ne 0) { throw "Service registration failed." }
      & $VenvPy -m tailcam.service.readiness --timeout 30
      if ($LASTEXITCODE -ne 0) { throw "Service startup verification failed; inspect the service and install logs." }
    } catch { Restore-Previous $_.Exception.Message }
    if ($HadPrevious) { Remove-Item -Recurse -Force $BackupDir -ErrorAction SilentlyContinue }
  } else {
    Warn "Service not started (-NoService); startup has not been verified."
    if ($HadPrevious) { Warn "Previous installation retained at $BackupDir." }
    if ($JarvisWasRunning -and $HasJarvis) { Warn "Jarvis is stopped as well. Start it again with: tailcam jarvis start" }
  }
  if ($HadJarvis -and -not $HasJarvis) {
    # An older TailCam stays: there the task could only fail, at every login.
    if ($JarvisTask) { Unregister-ScheduledTask -TaskName "TailCam Jarvis" -Confirm:$false -ErrorAction SilentlyContinue }
    Warn "This version of TailCam has no Jarvis. Its settings are kept. After the next update, run: tailcam jarvis install"
  }

  # Legacy binaries can be removed after the new installation is ready.
  if (Test-Path $LegacyVenvDir) {
    Info "Removing old AnyCam virtualenv at $LegacyVenvDir"
    Remove-Item -Recurse -Force $LegacyVenvDir -ErrorAction SilentlyContinue
  }

  # Remove the pre-rename AnyCam logon task if present. Runs even with
  # -NoService so a stale task can't keep launching the old build.
  if (Get-ScheduledTask -TaskName "AnyCam" -ErrorAction SilentlyContinue) {
    Info "Removing old AnyCam logon task"
    Stop-ScheduledTask -TaskName "AnyCam" -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName "AnyCam" -Confirm:$false -ErrorAction SilentlyContinue
  }

  # Put `tailcam` on PATH for this user (takes effect in new terminals). Drop
  # the pre-rename AnyCam Scripts dir from PATH if it's there.
  $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
  if (-not $userPath) { $userPath = "" }
  $LegacyScripts = Join-Path $LegacyVenvDir "Scripts"
  $parts = @(($userPath -split ';') | Where-Object { $_ -and $_ -ne $LegacyScripts })
  if ($parts -notcontains $Scripts) { $parts += $Scripts }
  $newPath = $parts -join ';'
  if ($newPath -ne $userPath) {
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    Info "Added TailCam to your PATH  -  open a NEW terminal to use the 'tailcam' command."
  }

  # --- Tailscale serve --------------------------------------------------------
  function Find-Tailscale {
    if (Get-Command tailscale -ErrorAction SilentlyContinue) { return $true }
    foreach ($p in @("$env:ProgramFiles\Tailscale\tailscale.exe",
                     "${env:ProgramFiles(x86)}\Tailscale\tailscale.exe")) {
      if (Test-Path $p) { return $true }
    }
    return $false
  }

  function Get-TailscaleExe {
    $cmd = Get-Command tailscale -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    foreach ($p in @("$env:ProgramFiles\Tailscale\tailscale.exe",
                     "${env:ProgramFiles(x86)}\Tailscale\tailscale.exe")) {
      if (Test-Path $p) { return $p }
    }
    return $null
  }
  function Get-TailscaleState {
    $exe = Get-TailscaleExe
    if (-not $exe) { return "" }
    try {
      $json = Invoke-Native { & $exe status --json 2>$null | Out-String }
      if (-not $json) { return "" }
      return (ConvertFrom-Json $json).BackendState
    } catch { return "" }
  }
  function Install-Tailscale {
    if ($NoTailscaleInstall) {
      Warn "Tailscale not found (-NoTailscaleInstall). Install it from https://tailscale.com/download/windows"
      return $false
    }
    $winget = Get-Command winget -ErrorAction SilentlyContinue
    if (-not $winget) {
      Warn "Tailscale not found and winget is unavailable. Install it from https://tailscale.com/download/windows, sign in, then run: tailcam tailscale serve"
      return $false
    }
    Info "Installing Tailscale (winget)"
    & winget install --id Tailscale.Tailscale -e --accept-source-agreements --accept-package-agreements
    if (Find-Tailscale) { return $true }
    Warn "Tailscale installation failed. Install it from https://tailscale.com/download/windows"
    return $false
  }
  function Wait-TailscaleLogin {
    # `tailscale up` prints a login URL and returns once the browser login
    # completes; then confirm the backend reports Running.
    $timeout = 600
    if ($env:TAILCAM_TAILSCALE_LOGIN_TIMEOUT) { $timeout = [int]$env:TAILCAM_TAILSCALE_LOGIN_TIMEOUT }
    if ((Get-TailscaleState) -eq "Running") { Info "Tailscale is connected."; return $true }
    if ($NonInteractive -or $env:TAILCAM_INSTALL_NONINTERACTIVE) {
      Warn "Tailscale is not signed in. Run 'tailscale up' (sign in via the link), then: tailcam tailscale serve"
      return $false
    }
    $exe = Get-TailscaleExe
    $state = Get-TailscaleState
    if (-not $state) {
      # No daemon to talk to: `tailscale up` can't succeed and polling won't help.
      Warn "The Tailscale service isn't running (open the Tailscale app from the Start menu, or: Start-Service Tailscale)."
      Warn "Once it's up, run: tailscale up   then: tailcam tailscale serve"
      return $false
    }
    Write-Host ""
    Info "Tailscale needs to sign in. A login link will appear below - open it on ANY device"
    Write-Host "    and approve this PC. The installer waits up to ${timeout}s."
    Write-Host ""
    $upRc = 1
    try { Invoke-Native { & $exe up --timeout "${timeout}s" }; $upRc = $LASTEXITCODE } catch { Warn "tailscale up: $_" }
    $state = Get-TailscaleState
    if ($state -eq "Running") { Info "Tailscale is connected."; return $true }
    # Poll only when `up` failed AND the daemon is alive waiting on a browser
    # login. Empty/Stopped means the daemon is gone or was brought down  -
    # waiting ten minutes can't change that.
    if ($upRc -eq 0 -or $state -ne "NeedsLogin") {
      if (-not $state) { Warn "The Tailscale service stopped responding. Open the Tailscale app, sign in, then run: tailcam tailscale serve" }
      elseif ($state -eq "Stopped") { Warn "Tailscale is stopped (signed in, not connected). Run 'tailscale up', then: tailcam tailscale serve" }
      else { Warn "Tailscale is in state '$state'. TailCam works locally; once connected run: tailcam tailscale serve" }
      return $false
    }
    $waited = 0
    while ($waited -lt $timeout) {
      $state = Get-TailscaleState
      if ($state -eq "Running") { Write-Host ""; Info "Tailscale is connected."; return $true }
      if ($state -ne "NeedsLogin") {
        Write-Host ""
        Warn "Tailscale stopped waiting for the login (state: '$state'). Open the Tailscale app, sign in, then run: tailcam tailscale serve"
        return $false
      }
      Start-Sleep -Seconds 3
      $waited += 3
      if (($waited % 30) -eq 0) { Write-Host "    ...still waiting for the Tailscale login ($($timeout - $waited)s left)" }
    }
    Warn "Timed out waiting for the Tailscale login. TailCam works locally; once signed in run: tailcam tailscale serve"
    return $false
  }

  if (-not $NoTailscale) {
    $tsReady = $true
    if (-not (Find-Tailscale)) { $tsReady = Install-Tailscale }
    if ($tsReady) { $tsReady = Wait-TailscaleLogin }
    if ($tsReady) {
      Info "Exposing TailCam over Tailscale"
      & $VenvPy -m tailcam tailscale serve
    }
  }

  # --- desktop app (tray + Start-menu shortcut) -------------------------------
  Setup-DesktopApp $VenvPy

  # AI motion labeling (optional, local Ollama)
  if ($NodeSetup.roles -contains "analysis") {
  Write-Host ""
  Info "AI motion labeling (optional)"
  $ollama = Get-Command ollama -ErrorAction SilentlyContinue
  if ($ollama) {
    $models = Invoke-Native { & ollama list 2>$null | Out-String }
    if ($models -match 'moondream|llava|minicpm-v|llama3.2-vision|bakllava') {
      Write-Host "    Ollama is installed and a vision model is downloaded."
    } else {
      Warn "Ollama is installed, but no vision model is downloaded yet. Get one:"
      Write-Host "        ollama pull moondream"
    }
  } else {
    Write-Host "    To label what your cameras see (person / animal / vehicle...), install Ollama"
    Write-Host "    from https://ollama.com/download/windows, then download a model:"
    Write-Host "        ollama pull moondream"
  }
  Write-Host "    You can also do all of this from the TailCam UI -> AI."
  }

  # Stop-TailCamProcesses force-killed a running tray earlier; if the user
  # has the tray set to start at logon, bring it back now rather than leaving
  # it gone until the next sign-in.
  $runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
  if (-not $NoService -and (Get-ItemProperty -Path $runKey -Name "TailCam" -ErrorAction SilentlyContinue).TailCam) {
    $pythonw = Join-Path $VenvDir "Scripts\pythonw.exe"
    if (-not (Test-Path $pythonw)) { $pythonw = "pythonw" }
    try {
      Start-Process -FilePath $pythonw -ArgumentList '-m','tailcam','app','--no-window' -WindowStyle Hidden
      Info "Relaunched the TailCam tray app."
    } catch { Warn "Could not relaunch the tray app ($_). Start it from the Start menu." }
  }

  Write-Host ""
  Info "TailCam installed."
  & $VenvPy -m tailcam status
  Write-Host ""
  if ($NoService) { Warn "TailCam's own service was not started. To run TailCam on this computer: tailcam install-service" }
  else { Info "Open the web UI at one of the URLs above." }
  Info "Manage it with: $TailcamBin <command>   (status, tailscale serve, uninstall-service, ...)"
  Info "Install log: $LogPath"
}

# --- top-level driver: transcript + readable failures ------------------------
# Everything runs inside try/catch so ANY failure (explicit Fail or an uncaught
# terminating error) prints its message, points at the transcript, and pauses  -
# the window never vanishes with the error unread.
New-Item -ItemType Directory -Force -Path $AppDir | Out-Null
$TranscriptStarted = $false
try { Start-Transcript -Path $LogPath -Force | Out-Null; $TranscriptStarted = $true } catch { }
try {
  Install-TailCam
} catch {
  Write-Host ""
  Write-Host ("xx  " + $_.Exception.Message) -ForegroundColor Red
  Write-Host ("    Full install log: " + $LogPath) -ForegroundColor Yellow
  # Keep the window open for interactive runs so the error is readable. Skipped
  # for the detached self-updater (TAILCAM_INSTALL_NONINTERACTIVE) and -NonInteractive.
  if (-not $NonInteractive -and -not $env:TAILCAM_INSTALL_NONINTERACTIVE -and [Environment]::UserInteractive) {
    try { Read-Host "Press Enter to close" | Out-Null } catch { }
  }
  # Preserve a failed process exit code without closing an interactive `iex` host.
  throw
} finally {
  if ($TranscriptStarted) { try { Stop-Transcript | Out-Null } catch { } }
}
