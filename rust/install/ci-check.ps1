<#
  Runs install.ps1 for real against the build in target\debug.

  The build is packaged the way a release is (an archive and SHA256SUMS in a
  folder) and the installer is pointed at that folder, with the per-user
  application folders redirected to a scratch directory. No logon task is
  registered. It does add the scratch bin folder to the user's PATH, so run
  it in CI, not on a machine you care about.
#>
param([string]$Bin = (Join-Path $PSScriptRoot "..\target\debug\tailcam.exe"))

$ErrorActionPreference = "Stop"
function Fail($m) { throw "FAILED: $m" }
function Step($m) { Write-Host ""; Write-Host "--- $m" }

if (-not (Test-Path $Bin)) { Fail "no build at $Bin (run: cargo build -p tailcam)" }
$binDir = Split-Path -Parent (Resolve-Path $Bin)
$version = ((& $Bin --version) -split '\s+')[-1]
$work = Join-Path ([IO.Path]::GetTempPath()) ("tailcam-install-check-" + [Guid]::NewGuid().ToString("N"))
$package = "tailcam-$version-windows-x86_64"
$release = Join-Path $work "release"
New-Item -ItemType Directory -Force -Path $release, (Join-Path $work "package\$package"), (Join-Path $work "local"), (Join-Path $work "roaming") | Out-Null
Copy-Item (Join-Path $binDir "tailcam.exe"), (Join-Path $binDir "tailcamw.exe") (Join-Path $work "package\$package")
& tar -czf (Join-Path $release "$package.tar.gz") -C (Join-Path $work "package") $package
if ($LASTEXITCODE -ne 0) { Fail "could not package the build" }
$sum = (Get-FileHash -Algorithm SHA256 (Join-Path $release "$package.tar.gz")).Hash.ToLower()
Set-Content -Path (Join-Path $release "SHA256SUMS") -Value "$sum  $package.tar.gz" -Encoding ascii

# Everything the installer and the program write goes under the scratch folder.
$env:LOCALAPPDATA = Join-Path $work "local"
$env:APPDATA = Join-Path $work "roaming"
foreach ($name in "TAILCAM_CONFIG_DIR", "TAILCAM_DATA_DIR", "TAILCAM_PRESET", "TAILCAM_NODE_NAME", "TAILCAM_VERSION", "TAILCAM_RELEASE_BASE") {
  Remove-Item "Env:$name" -ErrorAction SilentlyContinue
}
$installer = Join-Path $PSScriptRoot "install.ps1"
$installed = Join-Path $env:LOCALAPPDATA "TailCam\bin\tailcam.exe"
$common = @{ Version = $version; NoService = $true; NoTailscale = $true; NonInteractive = $true; NoColor = $true }

try {
  Step "a fresh install"
  & $installer @common -ReleaseBase $release -Preset camera -Port 18555 -NodeName ci-box
  if (-not (Test-Path $installed)) { Fail "the program was not installed" }
  if (-not (Test-Path (Join-Path (Split-Path $installed) "tailcamw.exe"))) { Fail "the windowless launcher was not installed" }
  if (((& $installed --version) -join " ") -notmatch [regex]::Escape($version)) { Fail "the installed program reports another version" }
  $config = Get-ChildItem -Path $work -Recurse -Filter config.toml | Select-Object -First 1
  if (-not $config) { Fail "setup wrote no settings" }
  $text = Get-Content $config.FullName -Raw
  if ($text -notmatch '(?m)^port = 18555\r?$') { Fail "the port was not set" }
  if ($text -notmatch '(?m)^name = "ci-box"\r?$') { Fail "the node name was not set" }
  if ($text -notmatch '"capture"') { Fail "the camera preset was not applied" }

  Step "an upgrade keeps the settings"
  & $installer @common -ReleaseBase $release
  if ((Get-Content $config.FullName -Raw) -ne $text) { Fail "an upgrade with no options changed the settings" }
  if (((& $installed --version) -join " ") -notmatch [regex]::Escape($version)) { Fail "the upgrade left no working program" }

  Step "a command line written for the 1.x installer still works"
  & $installer @common -ReleaseBase $release -Ref main -NoTailscaleInstall
  if ((Get-Content $config.FullName -Raw) -ne $text) { Fail "the old options changed the settings" }
  $shortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\TailCam.url"
  if (-not (Test-Path $shortcut)) { Fail "no Start menu shortcut was created" }

  Step "Apple Home that is on where there is no Python does not stop the install"
  & $installed homekit on | Out-Null
  if ((Get-Content $config.FullName -Raw) -notmatch '(?ms)^\[homekit\]\r?\n[^\[]*?^enabled = true\r?$') { Fail "homekit on did not switch it on" }
  $env:TAILCAM_PYTHON = Join-Path $work "no-python-here"
  try { & $installer @common -ReleaseBase $release } finally { Remove-Item Env:TAILCAM_PYTHON -ErrorAction SilentlyContinue }
  if ((Get-Content $config.FullName -Raw) -notmatch '(?ms)^\[homekit\]\r?\n[^\[]*?^enabled = true\r?$') { Fail "the install switched Apple Home off" }

  Step "Apple Home and Home Assistant can be left out"
  & $installer @common -ReleaseBase $release -NoHomeKit -NoHomeAssistant
  $left = Get-Content $config.FullName -Raw
  if ($left -notmatch '(?ms)^\[homekit\]\r?\n[^\[]*?^enabled = false\r?$') { Fail "-NoHomeKit left Apple Home on" }
  if ($left -notmatch '(?ms)^\[homeassistant\]\r?\n[^\[]*?^discover = false\r?$') { Fail "-NoHomeAssistant left the search on" }

  Step "a damaged download is refused and changes nothing"
  $damaged = Join-Path $work "damaged"
  New-Item -ItemType Directory -Force -Path $damaged | Out-Null
  Copy-Item (Join-Path $release "SHA256SUMS") $damaged
  $bytes = [IO.File]::ReadAllBytes((Join-Path $release "$package.tar.gz"))
  [IO.File]::WriteAllBytes((Join-Path $damaged "$package.tar.gz"), [byte[]]($bytes[0..99999]))
  $before = (Get-FileHash -Algorithm SHA256 $installed).Hash
  $refused = $false
  try { & $installer @common -ReleaseBase $damaged } catch {
    $refused = $true
    if ("$_" -notmatch "Checksum mismatch") { Fail "the refusal does not say why: $_" }
  }
  if (-not $refused) { Fail "a download that does not match its checksum was installed" }
  if ((Get-FileHash -Algorithm SHA256 $installed).Hash -ne $before) { Fail "a refused install changed the program" }

  Write-Host ""
  Write-Host "The installer works."
} finally {
  # Whatever the installs opened in this machine's firewall is closed again.
  if (Test-Path $installed) { try { & $installed network-setup --remove *> $null } catch { } }
  Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
