<#
.SYNOPSIS
  Download and verify the CC0 FreePats Upright Piano KW (small) SoundFont (.sf2)
  and install it into Surf's soundfonts directory.

.DESCRIPTION
  Asset:   FreePats Upright Piano KW (small, 2019-07-03)
  License: Creative Commons CC0 1.0 Public Domain
  Source:  https://freepats.zenvoid.org/Piano/acoustic-grand-piano.html

  When installed into Surf's soundfonts folder, Surf automatically upgrades the
  default "Surf Piano" instrument from the built-in synth to this sampled piano.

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

$Url           = 'https://freepats.zenvoid.org/Piano/UprightPianoKW/UprightPianoKW-small-SF2-20190703.7z'
$ArchiveName   = 'UprightPianoKW-small-SF2-20190703.7z'
$ArchiveSha256 = '3bd025e7c2ffa9e6f3f99215ce383c9cebbac991cfbf9be1453cdb4328ec3492'
$InnerSf2      = 'UprightPianoKW-small-SF2-20190703\UprightPianoKW-small-20190703.sf2'
$Sf2Name       = 'UprightPianoKW-small-20190703.sf2'
$Sf2Sha256     = 'cf2a98eb38a32c4954b4b6e2caae4112d62dd8e892eceefdd7942b0e7d01ac2f'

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
    $ArchivePath = Join-Path $TmpDir $ArchiveName
    Write-Host 'Downloading FreePats Upright Piano KW (CC0, ~5.8 MiB)...'
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        & curl.exe -fSL --retry 3 -o $ArchivePath $Url
        if ($LASTEXITCODE -ne 0) {
            throw "curl.exe failed with exit code $LASTEXITCODE"
        }
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $ArchivePath -UseBasicParsing
    }

    $ActualArchive = (Get-FileHash -Algorithm SHA256 -LiteralPath $ArchivePath).Hash.ToLowerInvariant()
    if ($ActualArchive -ne $ArchiveSha256) {
        throw "Archive SHA-256 mismatch.`n  expected: $ArchiveSha256`n  actual:   $ActualArchive"
    }

    Write-Host 'Extracting SoundFont...'
    if (Get-Command tar.exe -ErrorAction SilentlyContinue) {
        & tar.exe -xf $ArchivePath -C $TmpDir
        if ($LASTEXITCODE -ne 0) {
            throw "tar.exe extraction failed with exit code $LASTEXITCODE"
        }
    } elseif (Get-Command 7z -ErrorAction SilentlyContinue) {
        & 7z x -y "-o$TmpDir" $ArchivePath | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "7z extraction failed with exit code $LASTEXITCODE"
        }
    } else {
        throw 'Need Windows built-in tar.exe or 7z to extract .7z archive.'
    }

    $Extracted = Join-Path $TmpDir $InnerSf2
    if (-not (Test-Path -LiteralPath $Extracted)) {
        throw "Expected $InnerSf2 inside archive."
    }

    $ActualSf2 = (Get-FileHash -Algorithm SHA256 -LiteralPath $Extracted).Hash.ToLowerInvariant()
    if ($ActualSf2 -ne $Sf2Sha256) {
        throw "SoundFont SHA-256 mismatch.`n  expected: $Sf2Sha256`n  actual:   $ActualSf2"
    }

    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    $TmpTarget = Join-Path $DestDir (".$Sf2Name.tmp.$PID")
    Copy-Item -LiteralPath $Extracted -Destination $TmpTarget -Force
    Move-Item -LiteralPath $TmpTarget -Destination $Target -Force

    Write-Host 'Installed verified CC0 piano SoundFont to:'
    Write-Host "  $Target"
    Write-Host 'Restart Surf (or click SCAN in Library) to use it as the default Surf Piano.'
} finally {
    if (Test-Path -LiteralPath $TmpDir) {
        Remove-Item -Recurse -Force -LiteralPath $TmpDir -ErrorAction SilentlyContinue
    }
}
