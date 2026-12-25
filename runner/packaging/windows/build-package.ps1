<#
.SYNOPSIS
    Builds the Windows package of Meeting Assistant that installs the recorder and its minutes programs together.

.DESCRIPTION
    Verifies the meeting-assistant executable with SHA-256 before building anything, builds the release
    meeting-minutes-runner, meeting-minutes-runner-watch and meeting-minutes programs, and writes one zip
    holding: meeting-minutes-runner.exe, meeting-minutes-runner-watch.exe, meeting-minutes.exe,
    meeting-assistant.exe unchanged, and Setup.cmd. Setup.cmd runs
    `"%~dp0meeting-minutes-runner.exe" setup --assistant "%~dp0meeting-assistant.exe"` and waits for a key. It names the
    runner by its folder, so it also starts where NoDefaultCurrentDirectoryInExePath keeps the current folder out of
    the search. The zip is written to <target>\windows\Meeting-Assistant-Minutes-<version>.zip and its path
    is the last line of stdout. No installer runs and no registry value is written by this script.

.PARAMETER AssistantExe
    Path to the built meeting-assistant.exe to include unchanged.

.PARAMETER AssistantSha256
    Expected SHA-256 of AssistantExe as 64 hexadecimal characters. A mismatch stops the script before it builds.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File packaging\windows\build-package.ps1 -AssistantExe .\meeting-assistant.exe -AssistantSha256 0123...abcd
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$AssistantExe,
    [Parameter(Mandatory = $true)][string]$AssistantSha256
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Import-Module Microsoft.PowerShell.Utility -ErrorAction SilentlyContinue

function Assert-ExitCode([string]$What) {
    if ($LASTEXITCODE -ne 0) {
        throw "$What failed with exit code $LASTEXITCODE."
    }
}

$expected = $AssistantSha256.Trim().ToLowerInvariant()
if ($expected -notmatch '^[0-9a-f]{64}$') {
    throw '-AssistantSha256 must be 64 hexadecimal characters.'
}
if (-not (Test-Path -LiteralPath $AssistantExe -PathType Leaf)) {
    throw "-AssistantExe was not found: $AssistantExe"
}
$assistant = (Resolve-Path -LiteralPath $AssistantExe).Path
$actual = (Get-FileHash -LiteralPath $assistant -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actual -ne $expected) {
    throw "SHA-256 mismatch for $assistant`: expected $expected, got $actual. Nothing was built or packaged."
}

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$manifest = Join-Path $root 'Cargo.toml'
$metadata = cargo metadata --format-version 1 --no-deps --manifest-path $manifest | ConvertFrom-Json
Assert-ExitCode 'cargo metadata'
$package = @($metadata.packages | Where-Object { $_.name -eq 'meeting-minutes-runner' })[0]
if (-not $package) {
    throw 'meeting-minutes-runner was not found in Cargo.toml.'
}
$version = $package.version
$target = $metadata.target_directory

Write-Host "Building meeting-minutes-runner $version"
cargo build --release --locked --manifest-path $manifest --bin meeting-minutes-runner --bin meeting-minutes-runner-watch --bin meeting-minutes
Assert-ExitCode 'cargo build'

$release = Join-Path $target 'release'
$runner = Join-Path $release 'meeting-minutes-runner.exe'
$watch = Join-Path $release 'meeting-minutes-runner-watch.exe'
$minutes = Join-Path $release 'meeting-minutes.exe'
foreach ($file in @($runner, $watch, $minutes)) {
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
        throw "The release build did not produce $file."
    }
}

$out = Join-Path $target 'windows'
New-Item -ItemType Directory -Force -Path $out | Out-Null
$zipPath = Join-Path $out "Meeting-Assistant-Minutes-$version.zip"
$staging = Join-Path $out ("package-staging-" + [Guid]::NewGuid().ToString('N'))
$tempZip = $zipPath + '.tmp'
New-Item -ItemType Directory -Force -Path $staging | Out-Null
try {
    Copy-Item -LiteralPath $runner -Destination (Join-Path $staging 'meeting-minutes-runner.exe')
    Copy-Item -LiteralPath $watch -Destination (Join-Path $staging 'meeting-minutes-runner-watch.exe')
    Copy-Item -LiteralPath $minutes -Destination (Join-Path $staging 'meeting-minutes.exe')
    Copy-Item -LiteralPath $assistant -Destination (Join-Path $staging 'meeting-assistant.exe')
    $stagedHash = (Get-FileHash -LiteralPath (Join-Path $staging 'meeting-assistant.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($stagedHash -ne $expected) {
        throw "The staged meeting-assistant.exe changed while copying (expected $expected, got $stagedHash)."
    }
    $setup = @(
        '@echo off'
        'cd /d "%~dp0"'
        '"%~dp0meeting-minutes-runner.exe" setup --assistant "%~dp0meeting-assistant.exe"'
        'pause'
        ''
    ) -join "`r`n"
    [System.IO.File]::WriteAllText((Join-Path $staging 'Setup.cmd'), $setup, [System.Text.Encoding]::ASCII)

    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    if (Test-Path -LiteralPath $tempZip) {
        Remove-Item -LiteralPath $tempZip -Force
    }
    $archive = [System.IO.Compression.ZipFile]::Open($tempZip, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($name in @(
            'meeting-minutes-runner.exe',
            'meeting-minutes-runner-watch.exe',
            'meeting-minutes.exe',
            'meeting-assistant.exe',
            'Setup.cmd'
        )) {
            $file = Join-Path $staging $name
            [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive, $file, $name, [System.IO.Compression.CompressionLevel]::Optimal)
        }
    } finally {
        $archive.Dispose()
    }
    Move-Item -LiteralPath $tempZip -Destination $zipPath -Force
} finally {
    if (Test-Path -LiteralPath $staging) {
        Remove-Item -LiteralPath $staging -Recurse -Force
    }
    if (Test-Path -LiteralPath $tempZip) {
        Remove-Item -LiteralPath $tempZip -Force
    }
}

Write-Host "Wrote $zipPath"
Write-Output $zipPath
