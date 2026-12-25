<#
.SYNOPSIS
    Tests build-package.ps1 with a stand-in recorder executable.

.DESCRIPTION
    Compiles the stand-in meeting-assistant installer into a temporary folder, checks that a wrong
    SHA-256 is refused, builds the package with the right hash, and checks that the zip holds exactly
    the five files and that meeting-assistant.exe is byte-for-byte unchanged. It runs the packaged Setup.cmd
    with NoDefaultCurrentDirectoryInExePath set and a stand-in in place of the runner, to check that Setup.cmd
    finds the runner beside it. It never runs the recorder installer or the runner setup and writes no
    registry value.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Import-Module Microsoft.PowerShell.Utility -ErrorAction SilentlyContinue

function Assert-ExitCode([string]$What) {
    if ($LASTEXITCODE -ne 0) {
        throw "$What failed with exit code $LASTEXITCODE."
    }
}

function Invoke-Package([string[]]$Arguments) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $lines = & powershell -NoProfile -ExecutionPolicy Bypass -File $buildScript @Arguments 2>&1
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    return @{ Code = $code; Text = (($lines | ForEach-Object { "$_" }) -join "`n") }
}

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$buildScript = Join-Path $PSScriptRoot 'build-package.ps1'
$fixture = Join-Path $root 'tests\fixtures\setup-assistant-stand-in.rs'
$runnerFixture = Join-Path $root 'tests\fixtures\setup-child-stand-in.rs'
$work = Join-Path ([System.IO.Path]::GetTempPath()) ("mmr-package-test-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $work | Out-Null
try {
    $rustc = $null
    $cargoCommand = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if ($cargoCommand) {
        $candidate = Join-Path (Split-Path $cargoCommand.Source -Parent) 'rustc.exe'
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $rustc = $candidate
        }
    }
    if (-not $rustc) {
        $rustcCommand = Get-Command rustc.exe -ErrorAction SilentlyContinue
        if ($rustcCommand) {
            $rustc = $rustcCommand.Source
        }
    }
    if (-not $rustc) {
        throw 'rustc.exe is needed to build the stand-in recorder executable.'
    }
    $standin = Join-Path $work 'meeting-assistant.exe'
    & $rustc --edition=2021 $fixture -o $standin
    Assert-ExitCode 'rustc stand-in'
    $hash = (Get-FileHash -LiteralPath $standin -Algorithm SHA256).Hash.ToLowerInvariant()

    $wrong = '0' * 64
    $wrongRun = Invoke-Package @('-AssistantExe', $standin, '-AssistantSha256', $wrong)
    if ($wrongRun.Code -eq 0) {
        throw "A wrong SHA-256 was accepted:`n$($wrongRun.Text)"
    }
    if ($wrongRun.Text -notmatch 'SHA-256 mismatch') {
        throw "The wrong-hash refusal did not mention the mismatch:`n$($wrongRun.Text)"
    }
    Write-Host 'PASS wrong hash refused'

    $malformed = 'not-a-hash'
    $malformedRun = Invoke-Package @('-AssistantExe', $standin, '-AssistantSha256', $malformed)
    if ($malformedRun.Code -eq 0) {
        throw "A malformed SHA-256 was accepted:`n$($malformedRun.Text)"
    }
    Write-Host 'PASS malformed hash refused'

    $successRun = Invoke-Package @('-AssistantExe', $standin, '-AssistantSha256', $hash)
    if ($successRun.Code -ne 0) {
        throw "build-package.ps1 failed with exit code $($successRun.Code):`n$($successRun.Text)"
    }
    $zipLine = @($successRun.Text -split "`n" | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '\.zip$' } | Select-Object -Last 1)
    if (-not $zipLine) {
        throw "build-package.ps1 did not print the zip path:`n$($successRun.Text)"
    }
    $zipPath = $zipLine
    if (-not (Test-Path -LiteralPath $zipPath -PathType Leaf)) {
        throw "The reported zip does not exist: $zipPath"
    }
    Write-Host "PASS built $zipPath"

    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
    try {
        $names = @($archive.Entries | ForEach-Object { $_.FullName })
        $expectedNames = @(
            'Setup.cmd',
            'meeting-assistant.exe',
            'meeting-minutes-runner-watch.exe',
            'meeting-minutes-runner.exe',
            'meeting-minutes.exe'
        )
        $actualSorted = (($names | Sort-Object) -join '|')
        $expectedSorted = (($expectedNames | Sort-Object) -join '|')
        if ($names.Count -ne 5 -or $actualSorted -ne $expectedSorted) {
            throw "The zip entries were [$($names -join ', ')], expected [$($expectedNames -join ', ')]."
        }
        Write-Host 'PASS zip holds the five files'

        $extract = Join-Path $work 'extracted'
        New-Item -ItemType Directory -Force -Path $extract | Out-Null
        foreach ($entry in $archive.Entries) {
            $destination = Join-Path $extract $entry.FullName
            $input = $entry.Open()
            try {
                $output = [System.IO.File]::Create($destination)
                try {
                    $input.CopyTo($output)
                } finally {
                    $output.Dispose()
                }
            } finally {
                $input.Dispose()
            }
        }
        $extractedAssistant = Join-Path $extract 'meeting-assistant.exe'
        $extractedHash = (Get-FileHash -LiteralPath $extractedAssistant -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($extractedHash -ne $hash) {
            throw "meeting-assistant.exe in the zip changed bytes: expected $hash, got $extractedHash."
        }
        $originalBytes = [System.IO.File]::ReadAllBytes($standin)
        $extractedBytes = [System.IO.File]::ReadAllBytes($extractedAssistant)
        if ($originalBytes.Length -ne $extractedBytes.Length) {
            throw 'meeting-assistant.exe in the zip has another length.'
        }
        for ($i = 0; $i -lt $originalBytes.Length; $i++) {
            if ($originalBytes[$i] -ne $extractedBytes[$i]) {
                throw "meeting-assistant.exe in the zip differs at byte $i."
            }
        }
        Write-Host 'PASS meeting-assistant.exe bytes unchanged'

        $setupText = [System.IO.File]::ReadAllText((Join-Path $extract 'Setup.cmd'))
        $command = '"%~dp0meeting-minutes-runner.exe" setup --assistant "%~dp0meeting-assistant.exe"'
        if (-not $setupText.Contains($command)) {
            throw "Setup.cmd does not contain: $command`n$setupText"
        }
        if ($setupText -notmatch '(?m)^\s*pause\s*$') {
            throw "Setup.cmd does not pause:`n$setupText"
        }
        Write-Host 'PASS Setup.cmd runs setup with the packaged recorder and pauses'

        # Setup.cmd, opened where the current folder is kept out of the program search, still finds the runner
        # beside it. A stand-in takes the runner's place, so nothing is installed.
        $setupRun = Join-Path $work 'setup-run'
        New-Item -ItemType Directory -Force -Path $setupRun | Out-Null
        [System.IO.File]::WriteAllText((Join-Path $setupRun 'Setup.cmd'), $setupText, [System.Text.Encoding]::ASCII)
        & $rustc --edition=2021 $runnerFixture -o (Join-Path $setupRun 'meeting-minutes-runner.exe')
        Assert-ExitCode 'rustc runner stand-in'
        $marker = Join-Path $work 'runner-started.txt'
        $previousMarker = $env:MMR_SETUP_CHILD_MARKER
        $previousSearch = $env:NoDefaultCurrentDirectoryInExePath
        $previousPreference = $ErrorActionPreference
        $env:MMR_SETUP_CHILD_MARKER = $marker
        $env:NoDefaultCurrentDirectoryInExePath = '1'
        $ErrorActionPreference = 'Continue'
        try {
            $setupOutput = ("`r`n" | & cmd.exe /d /c (Join-Path $setupRun 'Setup.cmd') 2>&1 | ForEach-Object { "$_" }) -join "`n"
        } finally {
            $ErrorActionPreference = $previousPreference
            $env:MMR_SETUP_CHILD_MARKER = $previousMarker
            $env:NoDefaultCurrentDirectoryInExePath = $previousSearch
        }
        $started = if (Test-Path -LiteralPath $marker) { [System.IO.File]::ReadAllText($marker).Trim() } else { '' }
        if ($started -ne 'meeting-minutes-runner.exe') {
            throw "Setup.cmd did not start the runner beside it with NoDefaultCurrentDirectoryInExePath set:`n$setupOutput"
        }
        Write-Host 'PASS Setup.cmd starts the runner beside it with NoDefaultCurrentDirectoryInExePath set'

    } finally {
        $archive.Dispose()
    }
    Write-Host 'All packaging checks passed.'
} finally {
    if (Test-Path -LiteralPath $work) {
        Remove-Item -LiteralPath $work -Recurse -Force
    }
}
