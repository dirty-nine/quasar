<#
.SYNOPSIS
  Downloads, verifies and installs the Windows sidecar tools quasar bundles.

.DESCRIPTION
  Reads scripts/sidecars.lock.json (pinned versions, URLs and SHA256 hashes)
  and fills src-tauri/binaries/ the way Tauri's `externalBin` expects:

      src-tauri/binaries/<tool>-x86_64-pc-windows-msvc.exe

  for every tool in quasar_core::tool::ALL_TOOLS (ffmpeg, ffprobe, exiftool,
  cjpeg, djpeg, jpegtran, oxipng, pngquant, cwebp, heif-enc,
  heif-dec, tiffcp). Files a tool needs next to it at run time (DLLs, the
  exiftool_files Perl runtime) go to src-tauri/binaries/runtime/, and the
  script writes src-tauri/tauri.sidecar-runtime.conf.json, which bundles them
  at the install root (next to quasar.exe and the tools). Licence files found
  in the archives are copied to src-tauri/licenses/<package>/.

  Safety rules:
    * Every download is checked with Get-FileHash (SHA256) against the lock.
    * A package whose lock entry has "sha256": null is refused unless
      -AllowUnverified is given. With it, the script prints the hash it
      computed: check it against the publisher's checksum (see
      "checksum_source" in the lock) and write it into the lock.
    * A hash that does not match ALWAYS stops the script (also with
      -AllowUnverified).
    * Two different files with the same runtime name (e.g. two zlib1.dll)
      stop the script.
    * Nothing is executed from a download except, at the end, each installed
      tool's version query (skip with -SkipSmokeTest).

  Then build the installer (Windows, from the repository root):

      cargo tauri build --config src-tauri/tauri.sidecars.conf.json --config src-tauri/tauri.sidecar-runtime.conf.json

.PARAMETER AllowUnverified
  Accept lock entries without a SHA256 (prints the computed hash). Never
  accepts a mismatching hash.

.PARAMETER LocalToolDir
  Folder with tools that have no official Windows binaries (libheif's
  heif-enc/heif-dec, libtiff's tiffcp) and the DLLs they need, e.g. copied
  from an MSYS2 UCRT64 install. See "build" in the lock file.

.PARAMETER SevenZip
  Path to 7z.exe (needed to unpack the libjpeg-turbo installer). Default:
  7z.exe on PATH, then C:\Program Files\7-Zip\7z.exe.

.PARAMETER Only
  Install only these package ids (e.g. -Only libwebp,oxipng).

.PARAMETER SkipSmokeTest
  Do not run the installed tools' version query.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\fetch-sidecars.ps1 -LocalToolDir C:\quasar-tools
#>
[CmdletBinding()]
param(
  [switch]$AllowUnverified,
  [string]$LocalToolDir,
  [string]$SevenZip,
  [string[]]$Only,
  [switch]$SkipSmokeTest
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'   # Invoke-WebRequest is very slow with the progress bar
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$RepoRoot = Split-Path -Parent $PSScriptRoot
$LockPath = Join-Path $PSScriptRoot 'sidecars.lock.json'
$TauriDir = Join-Path $RepoRoot 'src-tauri'
$BinDir = Join-Path $TauriDir 'binaries'
$RuntimeDir = Join-Path $BinDir 'runtime'
$CacheDir = Join-Path $BinDir '.cache'
$LicenseDir = Join-Path $TauriDir 'licenses'
$RuntimeConf = Join-Path $TauriDir 'tauri.sidecar-runtime.conf.json'
$ManifestPath = Join-Path $BinDir 'sidecars.manifest.json'

# The tools quasar runs; must equal quasar_core::tool::ALL_TOOLS.
$AllTools = @('ffmpeg', 'ffprobe', 'exiftool', 'cjpeg', 'djpeg', 'jpegtran', 'oxipng', 'pngquant', 'cwebp',
  'heif-enc', 'heif-dec', 'tiffcp')

function Fail([string]$msg) {
  Write-Host "ERROR: $msg" -ForegroundColor Red
  exit 1
}

function Get-Sha256([string]$path) {
  return (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLowerInvariant()
}

function Find-SevenZip {
  if ($SevenZip) {
    if (-not (Test-Path -LiteralPath $SevenZip)) { Fail "7-Zip not found at $SevenZip" }
    return $SevenZip
  }
  $cmd = Get-Command 7z.exe -ErrorAction SilentlyContinue
  if ($cmd) { return $cmd.Source }
  $default = Join-Path $env:ProgramFiles '7-Zip\7z.exe'
  if (Test-Path -LiteralPath $default) { return $default }
  Fail 'Unpacking the libjpeg-turbo installer needs 7-Zip (https://www.7-zip.org/); install it or pass -SevenZip <path to 7z.exe>.'
}

# Exactly one file (or folder) named $name under $root.
function Find-One([string]$root, [string]$name, [switch]$Directory) {
  if ($Directory) {
    $hits = @(Get-ChildItem -LiteralPath $root -Recurse -Directory | Where-Object { $_.Name -ieq $name })
  } else {
    $hits = @(Get-ChildItem -LiteralPath $root -Recurse -File | Where-Object { $_.Name -ieq $name })
  }
  if ($hits.Count -eq 0) { return $null }
  if ($hits.Count -gt 1) { Fail "more than one '$name' under ${root}: $($hits.FullName -join ', ')" }
  return $hits[0]
}

# --- read the lock ---------------------------------------------------------
if (-not (Test-Path -LiteralPath $LockPath)) { Fail "lock file missing: $LockPath" }
$lock = Get-Content -LiteralPath $LockPath -Raw -Encoding UTF8 | ConvertFrom-Json
$triple = $lock.target
if ($triple -ne 'x86_64-pc-windows-msvc') { Fail "unexpected target '$triple' in the lock" }

$provided = @()
foreach ($p in $lock.packages) { $provided += @($p.provides.PSObject.Properties.Name) }
$missing = @($AllTools | Where-Object { $provided -notcontains $_ })
$extra = @($provided | Where-Object { $AllTools -notcontains $_ })
if ($missing.Count -or $extra.Count) {
  Fail "the lock must provide exactly the tools quasar runs. Missing: $($missing -join ', '); not used: $($extra -join ', ')"
}

$packages = @($lock.packages)
if ($Only) {
  # `-File script.ps1 -Only a,b` passes one string "a,b".
  $Only = @($Only | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
  $packages = @($packages | Where-Object { $Only -contains $_.id })
  if ($packages.Count -eq 0) { Fail "no package matches -Only $($Only -join ',')" }
}

# Refuse unverified packages before downloading anything.
$unverified = @($packages | Where-Object { $_.url -and -not $_.sha256 })
if ($unverified.Count -and -not $AllowUnverified) {
  Write-Host 'These packages have no pinned SHA256 in scripts/sidecars.lock.json:' -ForegroundColor Yellow
  foreach ($p in $unverified) { Write-Host "  $($p.id) $($p.version): $($p.status)" -ForegroundColor Yellow }
  Fail 'refusing to install unverified downloads. Fill in "sha256" (see "checksum_source"), or pass -AllowUnverified to download them and print their hashes for you to check.'
}
$local = @($packages | Where-Object { -not $_.url })
if ($local.Count -and -not $LocalToolDir) {
  Fail "these tools have no official Windows binaries and must come from -LocalToolDir: $(($local | ForEach-Object { $_.id }) -join ', '). See 'build' in the lock file."
}
if ($LocalToolDir) {
  if (-not (Test-Path -LiteralPath $LocalToolDir -PathType Container)) { Fail "-LocalToolDir not found: $LocalToolDir" }
  $LocalToolDir = (Resolve-Path -LiteralPath $LocalToolDir).Path
}

New-Item -ItemType Directory -Force -Path $BinDir, $RuntimeDir, $CacheDir, $LicenseDir | Out-Null
if ($Only) {
  Write-Host "NOTE: -Only installs some packages; the generated runtime config lists only their files. Run without -Only before building the installer." -ForegroundColor Yellow
} else {
  # A full run starts from an empty runtime folder (no stale DLLs).
  Get-ChildItem -LiteralPath $RuntimeDir | Remove-Item -Recurse -Force
}

$manifest = [ordered]@{ generated = (Get-Date).ToString('s'); target = $triple; tools = [ordered]@{}; runtime = [ordered]@{}; packages = [ordered]@{} }
$runtimeHashes = @{}

function Add-Runtime([string]$source, [string]$pkg) {
  $item = Get-Item -LiteralPath $source
  $dest = Join-Path $RuntimeDir $item.Name
  if ($item.PSIsContainer) {
    if (Test-Path -LiteralPath $dest) { Remove-Item -LiteralPath $dest -Recurse -Force }
    Copy-Item -LiteralPath $source -Destination $dest -Recurse
    $script:manifest.runtime[$item.Name] = [ordered]@{ package = $pkg; folder = $true }
    return
  }
  $hash = Get-Sha256 $source
  if ($script:runtimeHashes.ContainsKey($item.Name) -and $script:runtimeHashes[$item.Name] -ne $hash) {
    Fail "two different '$($item.Name)' files (from $pkg and $($script:manifest.runtime[$item.Name].package)); they would overwrite each other at the install root"
  }
  $script:runtimeHashes[$item.Name] = $hash
  Copy-Item -LiteralPath $source -Destination $dest -Force
  $script:manifest.runtime[$item.Name] = [ordered]@{ package = $pkg; sha256 = $hash }
}

foreach ($p in $packages) {
  Write-Host "== $($p.id) $($p.version)" -ForegroundColor Cyan
  if ($p.url) {
    $file = Join-Path $CacheDir ("{0}-{1}.{2}" -f $p.id, ($p.version -replace '[^0-9A-Za-z.]', '_'), ($(if ($p.archive -eq 'zip') { 'zip' } else { 'exe' })))
    if (-not (Test-Path -LiteralPath $file)) {
      Write-Host "   downloading $($p.url)"
      $tmp = "$file.partial"
      Invoke-WebRequest -Uri $p.url -OutFile $tmp -UseBasicParsing -UserAgent 'quasar-fetch-sidecars'
      Move-Item -LiteralPath $tmp -Destination $file -Force
    }
    $hash = Get-Sha256 $file
    if ($p.sha256) {
      if ($hash -ne $p.sha256.ToLowerInvariant()) {
        Remove-Item -LiteralPath $file -Force
        Fail "SHA256 mismatch for $($p.id): expected $($p.sha256), got $hash. The download was deleted; do not use it."
      }
      Write-Host "   sha256 ok $hash" -ForegroundColor Green
    } else {
      Write-Host "   UNVERIFIED: sha256 of the download is $hash" -ForegroundColor Yellow
      Write-Host "   Check it against: $($p.checksum_source)" -ForegroundColor Yellow
      Write-Host "   then set `"sha256`": `"$hash`" for '$($p.id)' in scripts/sidecars.lock.json." -ForegroundColor Yellow
    }
    $src = Join-Path $CacheDir "$($p.id)-unpacked"
    if (Test-Path -LiteralPath $src) { Remove-Item -LiteralPath $src -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $src | Out-Null
    switch ($p.archive) {
      'zip' { Expand-Archive -LiteralPath $file -DestinationPath $src -Force }
      'nsis-7z' {
        $7z = Find-SevenZip
        & $7z x -y "-o$src" $file | Out-Null
        if ($LASTEXITCODE -ne 0) { Fail "7-Zip could not unpack $file" }
      }
      default { Fail "unknown archive type '$($p.archive)' for $($p.id)" }
    }
    $manifest.packages[$p.id] = [ordered]@{ version = $p.version; url = $p.url; sha256 = $hash; verified = [bool]$p.sha256 }
  } else {
    $src = $LocalToolDir
    $manifest.packages[$p.id] = [ordered]@{ version = $p.version; source = "local: $LocalToolDir"; verified = $false }
  }

  # Tools, renamed for externalBin.
  foreach ($prop in $p.provides.PSObject.Properties) {
    $tool = $prop.Name
    $exe = Find-One $src $prop.Value
    if (-not $exe) { Fail "$($p.id): '$($prop.Value)' not found in $src" }
    $dest = Join-Path $BinDir "$tool-$triple.exe"
    Copy-Item -LiteralPath $exe.FullName -Destination $dest -Force
    $manifest.tools[$tool] = [ordered]@{ package = $p.id; from = $exe.FullName; sha256 = (Get-Sha256 $dest) }
    Write-Host "   $tool -> $dest"
  }

  # Files the tools need beside them at run time.
  foreach ($r in @($p.runtime)) {
    if (-not $r) { continue }
    if ($r.Contains('*')) {
      # A pattern: every match in the folder of the package's first tool.
      $first = Find-One $src (@($p.provides.PSObject.Properties)[0].Value)
      foreach ($f in @(Get-ChildItem -LiteralPath $first.DirectoryName -File -Filter $r)) { Add-Runtime $f.FullName $p.id }
    } elseif ($r -like '*.*') {
      $f = Find-One $src $r
      if (-not $f) { Fail "$($p.id): runtime file '$r' not found in $src" }
      Add-Runtime $f.FullName $p.id
    } else {
      $d = Find-One $src $r -Directory
      if (-not $d) { Fail "$($p.id): runtime folder '$r' not found in $src" }
      Add-Runtime $d.FullName $p.id
    }
  }

  # Licence texts shipped in the archive.
  $ld = Join-Path $LicenseDir $p.id
  New-Item -ItemType Directory -Force -Path $ld | Out-Null
  $found = 0
  foreach ($l in @($p.license_files)) {
    if (-not $l) { continue }
    # Every copy (some packages repeat a licence in several folders).
    foreach ($f in @(Get-ChildItem -LiteralPath $src -Recurse -File | Where-Object { $_.Name -ieq $l })) {
      $rel = $f.FullName.Substring($src.Length).TrimStart('\', '/') -replace '[\\/]', '_'
      Copy-Item -LiteralPath $f.FullName -Destination (Join-Path $ld $rel) -Force
      $found++
    }
  }
  if ($found -eq 0) {
    Write-Host "   NOTE: no licence file found in the package; put the texts for '$($p.license)' into $ld by hand (THIRD_PARTY.md says where they come from)." -ForegroundColor Yellow
  }
}

# --- Visual C++ runtime ----------------------------------------------------
# libjpeg-turbo and oxipng need it, and a PC without the redistributable has none.
$crt = Get-ChildItem "${env:ProgramFiles(x86)}\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\vcruntime140.dll",
  "$env:ProgramFiles\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\vcruntime140.dll" -ErrorAction SilentlyContinue |
  Sort-Object { $_.VersionInfo.FileVersionRaw } | Select-Object -Last 1
if (-not $crt) { Fail 'vcruntime140.dll not found: install the Visual Studio C++ Build Tools' }
Add-Runtime $crt.FullName 'visual-cpp-redistributable'

# --- Tauri config that bundles the runtime files at the install root -------
$resources = [ordered]@{}
foreach ($name in $manifest.runtime.Keys) {
  if ($manifest.runtime[$name].Contains('folder')) {
    $resources["binaries/runtime/$name/"] = "$name/"
  } else {
    $resources["binaries/runtime/$name"] = $name
  }
}
# Tauri rejects unknown keys, so the file holds only `bundle.resources`.
$conf = [ordered]@{ bundle = [ordered]@{ resources = $resources } }
# UTF-8 without a BOM (Windows PowerShell's -Encoding UTF8 writes one).
$utf8 = New-Object System.Text.UTF8Encoding($false)
[IO.File]::WriteAllText($RuntimeConf, ($conf | ConvertTo-Json -Depth 5), $utf8)
[IO.File]::WriteAllText($ManifestPath, ($manifest | ConvertTo-Json -Depth 6), $utf8)
Write-Host "wrote $RuntimeConf and $ManifestPath"

# --- smoke test ------------------------------------------------------------
if (-not $SkipSmokeTest) {
  # Tools resolve their DLLs from their own folder: test from a copy of the
  # install layout (tools + runtime side by side).
  $stage = Join-Path $CacheDir 'stage'
  if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
  New-Item -ItemType Directory -Force -Path $stage | Out-Null
  Copy-Item -Path (Join-Path $RuntimeDir '*') -Destination $stage -Recurse -Force
  $versionArgs = @{ ffmpeg = '-version'; ffprobe = '-version'; exiftool = '-ver'; cjpeg = '-version'; djpeg = '-version';
    jpegtran = '-version'; oxipng = '--version'; pngquant = '--version'; cwebp = '-version';
    'heif-enc' = '--version'; 'heif-dec' = '--version'; tiffcp = '-h' }
  $bad = @()
  foreach ($tool in $manifest.tools.Keys) {
    $exe = Join-Path $stage "$tool.exe"
    Copy-Item -LiteralPath (Join-Path $BinDir "$tool-$triple.exe") -Destination $exe -Force
    # Windows PowerShell turns a native tool's stderr into errors: do not
    # let that stop the script here.
    $ErrorActionPreference = 'Continue'
    $lines = @(& $exe $versionArgs[$tool] 2>&1)
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    $out = if ($lines.Count) { "$($lines[0])" } else { '' }
    # tiffcp -h and cjpeg -version exit non-zero by design; a missing DLL
    # exits with 0xC0000135 (-1073741515), a bad image with 0xC000007B.
    if ($code -eq -1073741515 -or $code -eq -1073741701) { $bad += "$tool (missing DLL, exit $code)" }
    Write-Host ("   {0,-9} {1}" -f $tool, $out)
  }
  if ($bad.Count) { Fail "tools that do not start: $($bad -join ', ')" }
}

$unv = @($manifest.packages.Keys | Where-Object { -not $manifest.packages[$_].verified })
if ($unv.Count) {
  Write-Host "Installed, but NOT hash-verified: $($unv -join ', '). Do not ship an installer built from them until downloads have their SHA256 checked and pinned in the lock, and local builds are recorded (version, where they came from) in THIRD_PARTY.md." -ForegroundColor Yellow
}
Write-Host 'Done. Build the installer with:' -ForegroundColor Green
Write-Host '  cargo tauri build --config src-tauri/tauri.sidecars.conf.json --config src-tauri/tauri.sidecar-runtime.conf.json'
