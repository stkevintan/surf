<#
.SYNOPSIS
  Download and verify Signal's A320U General MIDI SoundFont (.sf2) and install
  it into Surf's soundfonts directory.

.DESCRIPTION
  Surf downloads A320U.sf2 automatically on first launch unless disabled with
  SURF_AUTO_DOWNLOAD_SOUNDFONT=0. This script lets you pre-install or cache it
  manually.

  Asset:   A320U General MIDI SoundFont (~9.25 MiB, 128 GM instruments + drums)
  Author:  Milton Paredes (Copyright 2005)
  License: GNU GPL v2 (separate asset; not bundled in Surf's source or binaries)
           https://cdn.jsdelivr.net/gh/ryohey/signal@4569a31/public/A320U-license.txt
  Source:  https://github.com/ryohey/signal (public/A320U.sf2)

.PARAMETER DestDir
  Optional destination directory. Defaults to $env:SURF_STATE_DIR\soundfonts
  when SURF_STATE_DIR is set, otherwise $env:APPDATA\Surf\soundfonts.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File tools\fetch-piano-sf2.ps1
#>
[CmdletBinding()]
param(
    [string]$DestDir
)

$ErrorActionPreference = 'Stop'

$Url       = 'https://cdn.jsdelivr.net/gh/ryohey/signal@4569a31/public/A320U.sf2'
$Sf2Name   = 'A320U.sf2'
$Sf2Sha256 = 'c3455f5ce7425e5ec737b4c6e8dd2ea2bd4ad407908853413ce7c44480bf89c8'

if (-not $DestDir) {
    if ($env:SURF_STATE_DIR) {
        $DestDir = Join-Path $env:SURF_STATE_DIR 'soundfonts'
    } elseif ($env:APPDATA) {
        $DestDir = Join-Path (Join-Path $env:APPDATA 'Surf') 'soundfonts'
    } else {
        throw 'APPDATA is not set; pass -DestDir explicitly.'
    }
}

$Target = Join-Path $DestDir $Sf2Name
if (Test-Path -LiteralPath $Target) {
    $ExistingHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $Target).Hash.ToLowerInvariant()
    if ($ExistingHash -eq $Sf2Sha256) {
        Write-Host "Already installed and verified: $Target"
        exit 0
    }
    Write-Warning "Existing file hash mismatch ($ExistingHash); re-downloading..."
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("surf-sf2-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $Downloaded = Join-Path $TmpDir $Sf2Name
    Write-Host 'Downloading A320U General MIDI SoundFont (GPL v2, ~9.25 MiB)...'
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        & curl.exe -fSL --retry 3 -o $Downloaded $Url
        if ($LASTEXITCODE -ne 0) {
            throw "curl.exe failed with exit code $LASTEXITCODE"
        }
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $Downloaded -UseBasicParsing
    }

    $ActualSf2 = (Get-FileHash -Algorithm SHA256 -LiteralPath $Downloaded).Hash.ToLowerInvariant()
    if ($ActualSf2 -ne $Sf2Sha256) {
        throw "SoundFont SHA-256 mismatch.`n  expected: $Sf2Sha256`n  actual:   $ActualSf2"
    }

    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    $TmpTarget = Join-Path $DestDir (".$Sf2Name.tmp.$PID")
    Copy-Item -LiteralPath $Downloaded -Destination $TmpTarget -Force
    Move-Item -LiteralPath $TmpTarget -Destination $Target -Force

    Write-Host 'Installed verified A320U General MIDI SoundFont to:'
    Write-Host "  $Target"
    Write-Host 'Restart Surf (or click Rescan in Library) to use it.'
} finally {
    if (Test-Path -LiteralPath $TmpDir) {
        Remove-Item -Recurse -Force -LiteralPath $TmpDir -ErrorAction SilentlyContinue
    }
}
