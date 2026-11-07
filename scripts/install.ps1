<#
.SYNOPSIS
    CompuShare installer for Windows (x86_64).

.DESCRIPTION
    Downloads a release archive from GitHub, checks its minisign signature
    against the public key below, checks its SHA-256 against the signed
    SHA256SUMS, and installs compushare.exe and cs-engine.exe.
    Any mismatch stops the install before anything is written.

    Needs PowerShell 5.1 or later and minisign.exe on PATH
    (https://jedisct1.github.io/minisign/, or: scoop install minisign).

.PARAMETER Version
    Release tag to install, e.g. v0.2.0. Default: the latest release.

.PARAMETER Dir
    Install directory. Default: $env:LOCALAPPDATA\Programs\CompuShare

.PARAMETER AddToPath
    Add the install directory to the current user's PATH.

.EXAMPLE
    .\install.ps1 -Version v0.2.0 -AddToPath
#>
[CmdletBinding()]
param(
    [string]$Version = $env:COMPUSHARE_VERSION,
    [string]$Dir = $(if ($env:COMPUSHARE_INSTALL_DIR) { $env:COMPUSHARE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\CompuShare' }),
    [switch]$AddToPath
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Repo = 'Akshat-Agrawal18/CompuShare'

# Release signing public key (minisign). PLACEHOLDER: replace with the
# second line of the release key's .pub file before the first release; see
# docs/releasing.md. Keep it identical to MINISIGN_PUBKEY in install.sh.
$MinisignPubKey = 'PLACEHOLDER-set-at-first-release'

function Fail([string]$Message) {
    Write-Error "install.ps1: error: $Message" -ErrorAction Continue
    exit 1
}
function Say([string]$Message) { Write-Host "install.ps1: $Message" }

if ($MinisignPubKey.StartsWith('PLACEHOLDER')) {
    Fail 'this copy of install.ps1 has no release public key yet; download it from a tagged release'
}

$minisign = Get-Command minisign -ErrorAction SilentlyContinue
if (-not $minisign) {
    Fail 'minisign.exe is required to verify the download (https://jedisct1.github.io/minisign/, or: scoop install minisign)'
}

$arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
if ($arch -ne [System.Runtime.InteropServices.Architecture]::X64) {
    Fail "no release build for Windows/$arch; build from source (see README.md)"
}
$target = 'x86_64-pc-windows-msvc'

# TLS 1.2+ for Windows PowerShell 5.1.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

function Get-File([string]$Url, [string]$OutFile) {
    if (-not $Url.StartsWith('https://')) { Fail "refusing non-HTTPS URL $Url" }
    Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -MaximumRedirection 5
}

if (-not $Version) {
    try {
        $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -UseBasicParsing
        $Version = $rel.tag_name
    } catch {
        Fail "cannot find the latest release: $_"
    }
}
if (-not $Version.StartsWith('v')) { $Version = "v$Version" }
if ($Version -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$') {
    Fail "'$Version' is not a release tag like v0.2.0"
}

$name = "compushare-$Version-$target"
$archive = "$name.zip"
$base = "https://github.com/$Repo/releases/download/$Version"

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("compushare-install-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    Say "downloading $archive ($Version)"
    foreach ($f in @($archive, "$archive.minisig", 'SHA256SUMS', 'SHA256SUMS.minisig')) {
        try { Get-File "$base/$f" (Join-Path $tmp $f) } catch { Fail "download failed: $base/$f ($_)" }
    }

    # minisign checks the signature and the signed trusted comment. The
    # release workflow writes "compushare <tag> <file>" there, so a validly
    # signed file from another release, or a different file, is refused.
    function Test-Signature([string]$File) {
        $path = Join-Path $tmp $File
        $out = & $minisign.Source -V -P $MinisignPubKey -m $path -x "$path.minisig" 2>&1 | Out-String
        if ($LASTEXITCODE -ne 0) { Fail "BAD SIGNATURE for ${File}; not installing`n$out" }
        $want = "compushare $Version $File"
        $got = ''
        foreach ($line in ($out -split "`r?`n")) {
            if ($line.StartsWith('Trusted comment: ')) { $got = $line.Substring(17) }
        }
        if ($got -ne $want) { Fail "signature for $File is for '$got', expected '$want'; not installing" }
    }
    Test-Signature 'SHA256SUMS'
    Test-Signature $archive

    $expected = @(Get-Content (Join-Path $tmp 'SHA256SUMS') | ForEach-Object {
            $parts = $_ -split '\s+', 2
            if ($parts.Count -eq 2 -and ($parts[1] -eq $archive -or $parts[1] -eq "*$archive")) { $parts[0] }
        })
    if ($expected.Count -ne 1 -or $expected[0] -notmatch '^[0-9a-f]{64}$') {
        Fail "$archive is not listed exactly once in SHA256SUMS"
    }
    $actual = (Get-FileHash -Algorithm SHA256 -Path (Join-Path $tmp $archive)).Hash.ToLowerInvariant()
    if ($actual -ne $expected[0]) {
        Fail "SHA-256 mismatch for $archive (expected $($expected[0]), got $actual); not installing"
    }
    Say 'signature and SHA-256 verified'

    # Refuse archives with entries outside "$name/".
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead((Join-Path $tmp $archive))
    try {
        foreach ($e in $zip.Entries) {
            $p = $e.FullName -replace '\\', '/'
            if (-not ($p -eq "$name/" -or $p.StartsWith("$name/")) -or ("/$p/" -like '*/../*') -or $p.Contains(':')) {
                Fail "unexpected path in archive: $($e.FullName)"
            }
        }
    } finally {
        $zip.Dispose()
    }

    $x = Join-Path $tmp 'x'
    Expand-Archive -Path (Join-Path $tmp $archive) -DestinationPath $x
    foreach ($bin in @('compushare.exe', 'cs-engine.exe')) {
        if (-not (Test-Path -PathType Leaf (Join-Path $x "$name\$bin"))) { Fail "archive is missing $bin" }
    }

    New-Item -ItemType Directory -Force -Path $Dir | Out-Null
    foreach ($bin in @('compushare.exe', 'cs-engine.exe')) {
        # Copy next to the target, then rename, so a half-written binary is
        # never on PATH. A running compushare.exe cannot be replaced.
        $new = Join-Path $Dir ".$bin.new"
        Copy-Item -Force (Join-Path $x "$name\$bin") $new
        Move-Item -Force $new (Join-Path $Dir $bin)
    }
    Say "installed compushare and cs-engine $Version to $Dir"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $onPath = $userPath -and (($userPath -split ';') -contains $Dir)
    if ($AddToPath -and -not $onPath) {
        $newPath = if ($userPath) { "$userPath;$Dir" } else { $Dir }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Say "added $Dir to your user PATH; open a new terminal to use it"
    } elseif (-not $onPath) {
        Say "note: $Dir is not on your PATH; rerun with -AddToPath or add it yourself"
    }
    Say 'next: compushare init   (see README.md, Quick start)'
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tmp
}
