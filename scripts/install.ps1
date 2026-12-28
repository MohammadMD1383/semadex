# Installs semadex and, if named, plugins for this user on Windows:
#
#   & ([scriptblock]::Create((irm https://github.com/MohammadMD1383/semadex/releases/latest/download/install.ps1))) jvm js
#
# The program goes to %LOCALAPPDATA%\semadex\bin, or to $env:SEMADEX_BIN.
[CmdletBinding()]
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Plugins
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
if ([System.Net.ServicePointManager]::SecurityProtocol -ne 0) {
    [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor [System.Net.SecurityProtocolType]::Tls12
}

$Base = if ($env:SEMADEX_PLUGINS_URL) {
    $env:SEMADEX_PLUGINS_URL.TrimEnd('/')
} else {
    'https://github.com/MohammadMD1383/semadex/releases/latest/download'
}

$Bin = if ($env:SEMADEX_BIN) {
    $env:SEMADEX_BIN
} elseif ($env:LOCALAPPDATA) {
    Join-Path $env:LOCALAPPDATA 'semadex\bin'
} else {
    Join-Path $HOME '.local\bin'
}

$Arch = if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq [System.Runtime.InteropServices.Architecture]::Arm64) {
    'aarch64'
} else {
    'x86_64'
}
$Name = "semadex-$Arch-windows.zip"

function Get-Asset {
    param(
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $true)][string]$Destination
    )
    if ($Url -match '^file://') {
        $localPath = ([System.Uri]::new($Url)).LocalPath
        Copy-Item -LiteralPath $localPath -Destination $Destination -Force
        return
    }
    Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $Destination
}

$Work = Join-Path ([System.IO.Path]::GetTempPath()) ("semadex-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Work -Force | Out-Null

try {
    $sumsPath = Join-Path $Work 'SHA256SUMS'
    Get-Asset -Url "$Base/SHA256SUMS" -Destination $sumsPath

    $expected = $null
    foreach ($line in [System.IO.File]::ReadAllLines($sumsPath)) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2] -eq $Name) {
                $expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        [Console]::Error.WriteLine("there is no $Name; build semadex from source")
        exit 1
    }

    $archivePath = Join-Path $Work $Name
    Get-Asset -Url "$Base/$Name" -Destination $archivePath

    $actual = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        [Console]::Error.WriteLine("checksum mismatch for ${Name}: got $actual, expected $expected; nothing was installed")
        exit 1
    }

    $unpackDir = Join-Path $Work 'unpack'
    [System.IO.Compression.ZipFile]::ExtractToDirectory($archivePath, $unpackDir)

    New-Item -ItemType Directory -Path $Bin -Force | Out-Null
    $exe = Join-Path $Bin 'semadex.exe'
    Copy-Item -LiteralPath (Join-Path $unpackDir 'semadex.exe') -Destination $exe -Force

    $version = (& $exe --version) -join ''
    if ($LASTEXITCODE -ne 0) {
        throw "installed semadex failed --version with exit code $LASTEXITCODE"
    }
    Write-Output "installed $version in $Bin"

    $normBin = $Bin.TrimEnd('\', '/')
    $inPath = ($env:PATH -split ';') | Where-Object { $_ -and ($_.TrimEnd('\', '/') -ieq $normBin) }
    if (-not $inPath) {
        Write-Output "note: $Bin is not in PATH"
    }

    if ($Plugins -and $Plugins.Count -gt 0) {
        & $exe plugin install @Plugins
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    }
}
finally {
    if (Test-Path -LiteralPath $Work) {
        Remove-Item -LiteralPath $Work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
