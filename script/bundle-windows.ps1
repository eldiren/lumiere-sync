# Build the Windows packages of Lumiere Sync: an installer (.exe, Inno Setup)
# and a portable .zip, for x86_64. See docs\BUILDING.md and spec section 11.
#
# Start it with script\bundle-windows.cmd. This file must run on Windows
# PowerShell 5.1: no "&&", no ternary, and ASCII only (5.1 reads a file without
# a byte-order mark as ANSI).

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

$AppName = 'Lumiere Sync'
$DistPrefix = 'LumiereSync'
$RustTarget = 'x86_64-pc-windows-msvc'
$RustBinaries = @('lumiere-sync.exe', 'lsync.exe', 'lsync-native-host.exe')
$StorjHelper = 'lsync-storj.exe'

function Write-Step([string]$Text) {
    Write-Host ''
    Write-Host "==> $Text"
}

function Stop-Script([string]$Message, [int]$Code = 1) {
    [Console]::Error.WriteLine("error: $Message")
    exit $Code
}

function Show-Usage {
    Write-Host @'
Usage: script\bundle-windows.cmd [--portable-only] [--skip-extension] [--check] [--help]

Builds Lumiere Sync for Windows x86_64 and writes

  dist\LumiereSync-<version>-windows-x86_64.exe   installer (Inno Setup)
  dist\LumiereSync-<version>-windows-x86_64.zip   portable build
  dist\SHA256SUMS

Options:
  --portable-only   build only the portable .zip; Inno Setup is not needed
  --skip-extension  do not build or include the browser extension
  --check           only check that the required tools are there
  -h, --help        show this help

Runs on Windows only; cross-compiling is not supported. Required tools are
checked first and are never installed by this script.

Signing (optional; without it the build is UNSIGNED and says so):
  WINDOWS_SIGN_CERT_SHA1        thumbprint of a certificate in the certificate store
  WINDOWS_SIGN_PFX              or: path of a .pfx file
  WINDOWS_SIGN_PFX_PASSWORD     password of that .pfx file
  WINDOWS_SIGN_TIMESTAMP_URL    RFC 3161 server (default http://timestamp.digicert.com)

Other variables:
  ISCC                          path of ISCC.exe, if Inno Setup is somewhere unusual
  LSYNC_NOTICES_TOOL            auto | about | license | metadata (default auto)
'@
}

# Splits the wrapper's raw argument string; "double quotes" group words.
function Split-Arguments([string]$Line) {
    $list = @()
    if ($Line) {
        foreach ($m in [regex]::Matches($Line, '"([^"]*)"|(\S+)')) {
            if ($m.Groups[1].Success) { $list += $m.Groups[1].Value } else { $list += $m.Groups[2].Value }
        }
    }
    return , $list
}

# Runs a program, shows its output, and stops the script if it fails (PKG-2).
function Invoke-Tool([string]$Exe, [string[]]$Arguments, [string]$WorkDir) {
    Push-Location -LiteralPath $WorkDir
    try {
        & $Exe @Arguments | Out-Host
        $code = $LASTEXITCODE
    }
    finally {
        Pop-Location
    }
    if ($code -ne 0) {
        throw "this command failed with exit code ${code}: $Exe $($Arguments -join ' ')"
    }
}

# Looks for a program on PATH, then in the given usual places.
function Find-Program([string]$Name, [string[]]$Candidates) {
    $cmd = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Path }
    foreach ($pattern in $Candidates) {
        if (-not $pattern) { continue }
        $hit = Get-Item -Path $pattern -ErrorAction SilentlyContinue | Sort-Object FullName | Select-Object -Last 1
        if ($hit) { return $hit.FullName }
    }
    return $null
}

# Puts a tool's folder on PATH for this process only, if it is not there yet.
function Add-ToProcessPath([string]$ExePath) {
    $dir = Split-Path -Parent $ExePath
    $entries = $env:PATH -split ';' | ForEach-Object { $_.TrimEnd('\') }
    if ($entries -notcontains $dir.TrimEnd('\')) {
        $env:PATH = "$dir;$env:PATH"
        Write-Host "note: using $ExePath (not on PATH; added for this run only)"
    }
}

function Get-WorkspaceVersion([string]$CargoToml) {
    $inside = $false
    foreach ($line in [IO.File]::ReadAllLines($CargoToml)) {
        if ($line -match '^\[workspace\.package\]') { $inside = $true; continue }
        if ($line -match '^\[') { $inside = $false }
        if ($inside -and $line -match '^version\s*=\s*"(\d+\.\d+\.\d+[^"]*)"') { return $Matches[1] }
    }
    throw "could not read [workspace.package] version from $CargoToml"
}

function Get-WindowsKitsRoot {
    foreach ($key in @('HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots',
            'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows Kits\Installed Roots')) {
        $props = Get-ItemProperty -Path $key -ErrorAction SilentlyContinue
        if ($props -and ($props.PSObject.Properties.Name -contains 'KitsRoot10') -and (Test-Path -LiteralPath $props.KitsRoot10)) {
            return $props.KitsRoot10
        }
    }
    return $null
}

function Write-Sha256Sums([string]$Dist) {
    $lines = @()
    foreach ($file in (Get-ChildItem -LiteralPath $Dist -File -Filter "$DistPrefix-*" | Sort-Object Name)) {
        if ($file.Extension -eq '.asc') { continue }
        $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $lines += "$hash  $($file.Name)"
    }
    $path = Join-Path $Dist 'SHA256SUMS'
    # Same format as sha256sum: LF line ends, no byte-order mark.
    [IO.File]::WriteAllText($path, (($lines -join "`n") + "`n"), (New-Object System.Text.UTF8Encoding $false))
    Write-Host "wrote $path"
}

function Invoke-Bundle([string[]]$Argv, [string]$ScriptPath) {
    # --- arguments (PKG-7) --------------------------------------------------
    $portableOnly = $false
    $skipExtension = $false
    $checkOnly = $false
    foreach ($arg in $Argv) {
        switch -CaseSensitive ($arg) {
            '--help' { Show-Usage; exit 0 }
            '-h' { Show-Usage; exit 0 }
            '/?' { Show-Usage; exit 0 }
            '--portable-only' { $portableOnly = $true }
            '--skip-extension' { $skipExtension = $true }
            '--check' { $checkOnly = $true }
            default {
                [Console]::Error.WriteLine("error: unknown argument: $arg")
                [Console]::Error.WriteLine('Run "script\bundle-windows.cmd --help" for usage.')
                exit 2
            }
        }
    }

    # --- this OS only (PKG-8) -----------------------------------------------
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        Stop-Script "script\bundle-windows.ps1 builds on Windows only and this is $([Environment]::OSVersion.Platform). Cross-compiling is not supported (spec PKG-8); run it on Windows."
    }
    $cpu = $env:PROCESSOR_ARCHITEW6432
    if (-not $cpu) { $cpu = $env:PROCESSOR_ARCHITECTURE }
    if ($cpu -ne 'AMD64') {
        Stop-Script "this machine is $cpu. The Windows bundle is built on and for x86_64 only (arm64 comes later, spec 11.3); cross-compiling is not supported."
    }

    $root = (Resolve-Path -LiteralPath (Join-Path (Split-Path -Parent $ScriptPath) '..')).Path
    $dist = Join-Path $root 'dist'
    $version = Get-WorkspaceVersion (Join-Path $root 'Cargo.toml')
    $what = 'installer and portable zip'
    if ($portableOnly) { $what = 'portable zip only' }
    Write-Step "Lumiere Sync ${version}: Windows bundle (x86_64, $what)"

    # --- tool check (PKG-1) -------------------------------------------------
    $missing = New-Object System.Collections.Generic.List[string]

    $cargo = Find-Program 'cargo.exe' @("$env:USERPROFILE\.cargo\bin\cargo.exe")
    if ($cargo) {
        Add-ToProcessPath $cargo
        Push-Location -LiteralPath $root
        try { $rustHost = (& rustc -vV | Where-Object { $_ -like 'host: *' }) -replace '^host: ', '' } finally { Pop-Location }
        if ($rustHost -ne $RustTarget) {
            $missing.Add("Rust toolchain for $RustTarget (the active one is '$rustHost')`n      install with: rustup set default-host $RustTarget")
        }
    }
    else {
        $missing.Add("cargo (Rust, MSVC toolchain)`n      install with: winget install --id Rustlang.Rustup -e")
    }

    $vsInstall = $null
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere) {
        $vsInstall = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1
    }
    if (-not $vsInstall) {
        $missing.Add("Visual Studio C++ build tools (MSVC x64)`n      install with: winget install --id Microsoft.VisualStudio.2022.BuildTools -e --override `"--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended`"")
    }

    $kits = Get-WindowsKitsRoot
    $sdkLib = $null
    if ($kits) { $sdkLib = Get-Item -Path (Join-Path $kits 'Lib\10.*\um\x64\kernel32.lib') -ErrorAction SilentlyContinue | Select-Object -First 1 }
    if (-not $sdkLib) {
        $missing.Add("Windows SDK (x64 libraries)`n      install with: winget install --id Microsoft.WindowsSDK.10.0.26100 -e")
    }

    $go = Find-Program 'go.exe' @("$env:LOCALAPPDATA\Programs\go\bin\go.exe", "$env:ProgramFiles\Go\bin\go.exe")
    if ($go) { Add-ToProcessPath $go }
    else { $missing.Add("go (builds the Storj helper and the notices)`n      install with: winget install --id GoLang.Go -e") }

    $iscc = $null
    if (-not $portableOnly) {
        if ($env:ISCC -and (Test-Path -LiteralPath $env:ISCC)) { $iscc = $env:ISCC }
        else {
            $iscc = Find-Program 'ISCC.exe' @("${env:ProgramFiles(x86)}\Inno Setup*\ISCC.exe", "$env:ProgramFiles\Inno Setup*\ISCC.exe", "$env:LOCALAPPDATA\Programs\Inno Setup*\ISCC.exe")
        }
        if (-not $iscc) {
            $missing.Add("Inno Setup (ISCC.exe, builds the installer)`n      install with: winget install --id JRSoftware.InnoSetup -e`n      (or pass --portable-only to build just the portable .zip)")
        }
    }

    if (-not $skipExtension) {
        $node = Find-Program 'node.exe' @("$env:ProgramFiles\nodejs\node.exe")
        if ($node) { Add-ToProcessPath $node }
        else { $missing.Add("node (Node.js, builds the browser extension)`n      install with: winget install --id OpenJS.NodeJS.LTS -e") }
        if (-not (Test-Path -LiteralPath (Join-Path $root 'extension\build.mjs'))) {
            $missing.Add("extension\build.mjs (the browser extension build script is not in this checkout)`n      install with: restore the extension\ directory, or pass --skip-extension to bundle without the extension")
        }
    }

    $signing = [bool]($env:WINDOWS_SIGN_CERT_SHA1 -or $env:WINDOWS_SIGN_PFX)
    $signtool = $null
    if ($signing) {
        $candidates = @()
        if ($kits) { $candidates += (Join-Path $kits 'bin\10.*\x64\signtool.exe') }
        $signtool = Find-Program 'signtool.exe' $candidates
        if (-not $signtool) {
            $missing.Add("signtool.exe (Windows SDK; needed because signing variables are set)`n      install with: winget install --id Microsoft.WindowsSDK.10.0.26100 -e")
        }
        if ($env:WINDOWS_SIGN_PFX -and -not (Test-Path -LiteralPath $env:WINDOWS_SIGN_PFX)) {
            Stop-Script "WINDOWS_SIGN_PFX points to a file that does not exist: $env:WINDOWS_SIGN_PFX"
        }
    }

    if ($missing.Count -gt 0) {
        [Console]::Error.WriteLine("error: $($missing.Count) required tool(s) are missing. Nothing was built.")
        [Console]::Error.WriteLine('This script does not install anything itself. Install them, then run it again:')
        [Console]::Error.WriteLine('')
        foreach ($m in $missing) { [Console]::Error.WriteLine("  - $m") }
        exit 1
    }

    if ($checkOnly) {
        Write-Host 'All required tools are there.'
        return
    }

    # --- build (PKG-3) ------------------------------------------------------
    # Link the C runtime statically so that the portable build starts on a
    # clean Windows without the Visual C++ redistributable. Left alone when the
    # caller already controls the Rust flags.
    $crtVar = 'CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS'
    if (-not $env:RUSTFLAGS -and -not $env:CARGO_ENCODED_RUSTFLAGS -and -not (Test-Path "Env:$crtVar")) {
        Set-Item -Path "Env:$crtVar" -Value '-C target-feature=+crt-static'
    }

    Write-Step 'cargo build --release --locked'
    Invoke-Tool 'cargo' @('build', '--release', '--locked', '-p', 'ls-app', '-p', 'ls-cli') $root

    Push-Location -LiteralPath $root
    try { $metadataJson = & cargo metadata --format-version 1 --no-deps --locked } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    $targetDir = (($metadataJson -join '') | ConvertFrom-Json).target_directory
    $release = Join-Path $targetDir 'release'
    $work = Join-Path $targetDir 'bundle\windows'
    $stage = Join-Path $work $DistPrefix
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $stage, $dist | Out-Null

    Write-Step 'Building the Storj helper'
    Invoke-Tool $env:ComSpec @('/d', '/c', (Join-Path $root 'helpers\storj\build.cmd'), $stage) $root

    Write-Step 'Staging files'
    foreach ($bin in $RustBinaries) {
        $source = Join-Path $release $bin
        if (-not (Test-Path -LiteralPath $source)) {
            if ($bin -eq 'lsync-native-host.exe') {
                throw "cannot package: the browser native-messaging host '$bin' was not built. It is the second [[bin]] of crates\ls-cli; add it there, then run this script again."
            }
            throw "cannot package: cargo did not produce $source"
        }
        Copy-Item -LiteralPath $source -Destination $stage
    }
    if (-not (Test-Path -LiteralPath (Join-Path $stage $StorjHelper))) {
        throw "cannot package: helpers\storj\build.cmd did not produce $StorjHelper"
    }
    Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination (Join-Path $stage 'LICENSE.txt')

    Write-Step 'Generating third-party notices'
    Invoke-Tool 'go' @('run', (Join-Path $root 'script\lib\third-party-notices.go'), '-root', $root,
        '-out', (Join-Path $stage 'THIRD-PARTY-NOTICES.txt'), '-target', $RustTarget) $root

    if ($skipExtension) {
        Write-Host 'NOTE: --skip-extension given: the browser extension is NOT in this bundle.'
    }
    else {
        Write-Step 'Building the browser extension'
        Invoke-Tool 'node' @('extension/build.mjs') $root
        # Only the archives of this version: extension\dist can hold older ones.
        $zips = @(Get-ChildItem -Path (Join-Path $root "extension\dist\*-$version.zip") -ErrorAction SilentlyContinue)
        if ($zips.Count -eq 0) { throw "node extension/build.mjs produced no extension\dist\*-$version.zip" }
        $extensionDir = Join-Path $stage 'extension'
        New-Item -ItemType Directory -Force -Path $extensionDir | Out-Null
        foreach ($zip in $zips) { Copy-Item -LiteralPath $zip.FullName -Destination $extensionDir }
    }

    # Icon. The master is resources\icons\png\icon-1024.png.
    # resources\icons\icon.ico is used as it is when it was made from that
    # master (MASTER.sha256 records which one); otherwise ImageMagick converts
    # the master, and without ImageMagick the older .ico is used.
    $icon = Join-Path $stage 'lumiere-sync.ico'
    $master = Join-Path $root 'resources\icons\png\icon-1024.png'
    $committedIcon = Join-Path $root 'resources\icons\icon.ico'
    $stampFile = Join-Path $root 'resources\icons\MASTER.sha256'
    $upToDate = $false
    if (Test-Path -LiteralPath $stampFile) {
        $bytes = [IO.File]::ReadAllBytes($master)
        $sha = [Security.Cryptography.SHA256]::Create()
        $have = -join ($sha.ComputeHash($bytes) | ForEach-Object { $_.ToString('x2') })
        $upToDate = ($have -eq ([IO.File]::ReadAllText($stampFile)).Trim())
    }
    $magick = Find-Program 'magick.exe' @()
    if ($upToDate) {
        Copy-Item -LiteralPath $committedIcon -Destination $icon
    }
    elseif ($magick) {
        Invoke-Tool $magick @($master, '-define', 'icon:auto-resize=256,128,64,48,32,24,16', $icon) $root
    }
    else {
        Write-Host "warning: $master has changed since resources\icons\icon.ico was generated, and ImageMagick (magick.exe) is not installed: using the older icon. Regenerate it with script\lib\make-icons.py."
        Copy-Item -LiteralPath $committedIcon -Destination $icon
    }

    # --- signing (PKG-6) ----------------------------------------------------
    $signArgs = @()
    $signState = 'UNSIGNED'
    if ($signing) {
        $timestamp = $env:WINDOWS_SIGN_TIMESTAMP_URL
        if (-not $timestamp) { $timestamp = 'http://timestamp.digicert.com' }
        $signArgs = @('sign', '/fd', 'SHA256', '/tr', $timestamp, '/td', 'SHA256')
        if ($env:WINDOWS_SIGN_CERT_SHA1) { $signArgs += @('/sha1', $env:WINDOWS_SIGN_CERT_SHA1) }
        else {
            $signArgs += @('/f', $env:WINDOWS_SIGN_PFX)
            if ($env:WINDOWS_SIGN_PFX_PASSWORD) { $signArgs += @('/p', $env:WINDOWS_SIGN_PFX_PASSWORD) }
        }
        Write-Step 'Signing the programs (Authenticode)'
        $exes = @(Get-ChildItem -LiteralPath $stage -Filter '*.exe' | ForEach-Object { $_.FullName })
        Invoke-Tool $signtool ($signArgs + $exes) $root
        $signState = 'SIGNED (Authenticode)'
    }
    else {
        Write-Step 'Signing: UNSIGNED'
        Write-Host 'No signing variables are set (WINDOWS_SIGN_CERT_SHA1 or WINDOWS_SIGN_PFX), so this build is UNSIGNED.'
        Write-Host 'Windows SmartScreen will warn users about it. It is fine for local testing.'
    }

    # --- portable zip -------------------------------------------------------
    $base = "$DistPrefix-$version-windows-x86_64"
    $zipPath = Join-Path $dist "$base.zip"
    $setupPath = Join-Path $dist "$base.exe"
    Write-Step 'Building the portable zip'
    if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    Add-Type -AssemblyName System.IO.Compression
    # Entries are added one by one with '/' separators: on Windows PowerShell 5.1
    # CreateFromDirectory writes '\', which other unzip tools reject or mishandle.
    $stageParent = (Split-Path -Parent $stage).TrimEnd('\') + '\'
    $zipFile = [IO.Compression.ZipFile]::Open($zipPath, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in (Get-ChildItem -LiteralPath $stage -Recurse -File | Sort-Object FullName)) {
            $entryName = $file.FullName.Substring($stageParent.Length).Replace('\', '/')
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zipFile, $file.FullName, $entryName, [IO.Compression.CompressionLevel]::Optimal)
        }
    } finally {
        $zipFile.Dispose()
    }

    # --- installer ----------------------------------------------------------
    if (-not $portableOnly) {
        Write-Step 'Building the installer (Inno Setup)'
        if (Test-Path -LiteralPath $setupPath) { Remove-Item -LiteralPath $setupPath -Force }
        $numeric = ($version -replace '[-+].*$', '') + '.0'
        $isccArgs = @('/Qp', "/DAppVersion=$version", "/DAppNumericVersion=$numeric", "/DStageDir=$stage",
            "/DOutputDir=$dist", "/DOutputBaseFilename=$base")
        if ($signing) {
            # Inno Setup signs the uninstaller and the installer itself with this
            # command. $q is its placeholder for a quote and $f for the file.
            $quoted = @($signArgs | ForEach-Object { if ($_ -match '\s') { '$q' + $_ + '$q' } else { $_ } })
            $isccArgs += '/DSignToolName=lsyncsign'
            $isccArgs += ('/Slsyncsign=$q' + $signtool + '$q ' + ($quoted -join ' ') + ' $f')
        }
        $isccArgs += (Join-Path $root 'resources\windows\installer.iss')
        Invoke-Tool $iscc $isccArgs $root
        if (-not (Test-Path -LiteralPath $setupPath)) { throw "Inno Setup did not produce $setupPath" }
    }

    Write-Sha256Sums $dist

    Write-Step 'Done'
    if (-not $portableOnly) { Write-Host "  $setupPath" }
    Write-Host "  $zipPath"
    if ($portableOnly) { Write-Host 'NOTE: --portable-only given: the installer was NOT built.' }
    Write-Host "Signing: $signState"
    if (-not $signing) {
        Write-Host '  Set WINDOWS_SIGN_CERT_SHA1 or WINDOWS_SIGN_PFX to sign. See docs\BUILDING.md.'
    }
    Write-Host 'The installer registers the browser native-messaging host; users of the portable build turn it on in Settings (spec PKG-12).'
}

# --- entry point ------------------------------------------------------------
# The wrapper runs this file as a script block (so that no execution policy can
# stop it) and passes its location and arguments in environment variables.
$scriptPath = $PSCommandPath
$argv = @($args)
if (-not $scriptPath) {
    $scriptPath = $env:LSYNC_BUNDLE_PS1
    $argv = Split-Arguments $env:LSYNC_BUNDLE_ARGS
}
if (-not $scriptPath) {
    Stop-Script 'cannot find my own location; start this script with script\bundle-windows.cmd'
}
try {
    Invoke-Bundle $argv $scriptPath
}
catch {
    Stop-Script $_.Exception.Message
}
exit 0
