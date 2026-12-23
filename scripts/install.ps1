#Requires -Version 5.1
[CmdletBinding()]
param(
    [switch]$Server,
    [string]$Version = "latest",
    [string]$BinDir = "$env:LOCALAPPDATA\tmate\bin"
)

$ErrorActionPreference = "Stop"

$Repo = "majian4work/teammate"
$Bundle = if ($Server) { "server" } else { "desktop" }
$Arch = "x86_64"
$Archive = "tmate-$Bundle-$Version-windows-$Arch.zip"

if ($Version -eq "latest") {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $BaseUrl = "https://github.com/$Repo/releases/download/$Version"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("tmate-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    $ChecksumsPath = Join-Path $TmpDir "SHA256SUMS.txt"

    Write-Host "Downloading $Archive..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $ChecksumsPath

    Write-Host "Verifying SHA-256 checksum..."
    $ExpectedLine = Select-String -Path $ChecksumsPath -Pattern ("\s+" + [regex]::Escape($Archive) + "$") | Select-Object -First 1
    if (-not $ExpectedLine) {
        throw "Checksum entry not found for $Archive in SHA256SUMS.txt"
    }
    $Expected = ($ExpectedLine.Line.Trim() -split '\s+')[0].ToLowerInvariant()
    $Actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Expected -ne $Actual) {
        throw "Checksum mismatch! expected=$Expected actual=$Actual"
    }

    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    Expand-Archive -Force -Path $ArchivePath -DestinationPath $BinDir

    # Ensure BinDir is on user PATH
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathEntries = if ($UserPath) { $UserPath -split ';' } else { @() }
    if (-not ($PathEntries | Where-Object { $_.TrimEnd('\') -ieq $BinDir.TrimEnd('\') })) {
        $NewPath = if ([string]::IsNullOrWhiteSpace($UserPath)) { $BinDir } else { "$UserPath;$BinDir" }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path = "$env:Path;$BinDir"
        Write-Host "Added $BinDir to user PATH."
    }

    Write-Host "Installed Teammate ($Bundle) to $BinDir."
    if (-not $Server) {
        Write-Host "Run 'tmate-desktop' to launch Teammate."
    } else {
        Write-Host "Run 'tmate-ctl status' to start and verify tmated."
    }
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TmpDir
}
