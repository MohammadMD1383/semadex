# Builds the engines of the bundled plugins into plugins\*\bin: all, or those named, as in
# `pwsh -File scripts/build-engines.ps1 js`.
# Pass `-FetchOnly` to only fetch and patch external engine sources without building release binaries.
[CmdletBinding()]
param(
    [switch]$FetchOnly,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Engines
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem

$Root = Split-Path -Parent $PSScriptRoot

function Invoke-External {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$Arguments = @(),
        [string]$WorkingDirectory = $null,
        [hashtable]$Environment = $null
    )
    $savedEnv = @{}
    if ($Environment) {
        foreach ($key in $Environment.Keys) {
            $savedEnv[$key] = [System.Environment]::GetEnvironmentVariable($key, 'Process')
            [System.Environment]::SetEnvironmentVariable($key, $Environment[$key], 'Process')
        }
    }
    if ($WorkingDirectory) {
        Push-Location -LiteralPath $WorkingDirectory
    }
    try {
        & $FilePath @Arguments
        if ($LASTEXITCODE -ne 0) {
            throw "Command failed with exit code ${LASTEXITCODE}: $FilePath $($Arguments -join ' ')"
        }
    }
    finally {
        if ($WorkingDirectory) {
            Pop-Location
        }
        foreach ($key in $savedEnv.Keys) {
            [System.Environment]::SetEnvironmentVariable($key, $savedEnv[$key], 'Process')
        }
    }
}

function Clear-ReadOnly {
    param([Parameter(Mandatory = $true)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) {
        return
    }
    Get-ChildItem -LiteralPath $Path -Recurse -Force -ErrorAction SilentlyContinue | ForEach-Object {
        if ($_.Attributes -band [System.IO.FileAttributes]::ReadOnly) {
            $_.Attributes = $_.Attributes -band (-bnot [System.IO.FileAttributes]::ReadOnly)
        }
    }
}

function Remove-Tree {
    param([Parameter(Mandatory = $true)][string]$Path)
    if (Test-Path -LiteralPath $Path) {
        Clear-ReadOnly -Path $Path
        Remove-Item -LiteralPath $Path -Recurse -Force
    }
}

function Get-StampHash {
    param([Parameter(Mandatory = $true)][string[]]$Paths)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        foreach ($p in ($Paths | Sort-Object)) {
            $bytes = [System.IO.File]::ReadAllBytes($p)
            $null = $sha.TransformBlock($bytes, 0, $bytes.Length, $bytes, 0)
            $sep = [byte[]]@(0)
            $null = $sha.TransformBlock($sep, 0, 1, $sep, 0)
        }
        $null = $sha.TransformFinalBlock([byte[]]@(), 0, 0)
        return ([System.BitConverter]::ToString($sha.Hash) -replace '-', '').ToLowerInvariant()
    }
    finally {
        $sha.Dispose()
    }
}

function Get-Pin {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Pattern
    )
    $text = [System.IO.File]::ReadAllText($Path)
    $m = [regex]::Match($text, $Pattern, [System.Text.RegularExpressions.RegexOptions]::Multiline)
    if (-not $m.Success) {
        throw "Could not match pattern '$Pattern' in $Path"
    }
    return $m.Groups[1].Value.Trim()
}

function Read-Stamp {
    param([string]$Path)
    if (Test-Path -LiteralPath $Path) {
        return ([System.IO.File]::ReadAllText($Path)).Trim()
    }
    return ''
}

function Write-Stamp {
    param([string]$Path, [string]$Value)
    [System.IO.File]::WriteAllText($Path, "$Value`n", [System.Text.UTF8Encoding]::new($false))
}

function Install-Binary {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )
    $dir = Split-Path -Parent $Destination
    if (-not (Test-Path -LiteralPath $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    $tmp = "$Destination.new"
    Copy-Item -LiteralPath $Source -Destination $tmp -Force
    Move-Item -LiteralPath $tmp -Destination $Destination -Force
}

function Fetch-GitRepo {
    param(
        [Parameter(Mandatory = $true)][string]$TargetDir,
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $true)][string]$Rev,
        [string]$PatchPath = $null
    )
    $stamp = if ($PatchPath) { "$Rev $(Get-StampHash -Paths @($PatchPath))" } else { $Rev }
    $stampFile = Join-Path $TargetDir '.semadex-stamp'
    if ((Read-Stamp $stampFile) -eq $stamp) {
        return
    }
    Remove-Tree $TargetDir
    Invoke-External -FilePath 'git' -Arguments @('init', '-q', $TargetDir)
    Invoke-External -FilePath 'git' -Arguments @('-C', $TargetDir, 'config', 'core.autocrlf', 'false')
    Invoke-External -FilePath 'git' -Arguments @('-C', $TargetDir, 'fetch', '-q', '--depth', '1', $Url, $Rev)
    Invoke-External -FilePath 'git' -Arguments @('-C', $TargetDir, 'checkout', '-q', 'FETCH_HEAD')
    if ($PatchPath) {
        Invoke-External -FilePath 'git' -Arguments @('-C', $TargetDir, 'apply', $PatchPath)
    }
    Write-Stamp -Path $stampFile -Value $stamp
}

function Apply-PatchToTree {
    param(
        [Parameter(Mandatory = $true)][string]$TargetDir,
        [Parameter(Mandatory = $true)][string]$PatchPath
    )
    # Using a temporary git repo inside TargetDir avoids parent .gitignore rules and GNU patch dependencies.
    Invoke-External -FilePath 'git' -Arguments @('init', '-q', $TargetDir)
    try {
        Invoke-External -FilePath 'git' -Arguments @('-C', $TargetDir, 'config', 'core.autocrlf', 'false')
        Invoke-External -FilePath 'git' -Arguments @('-C', $TargetDir, 'apply', $PatchPath)
    }
    finally {
        Remove-Tree (Join-Path $TargetDir '.git')
    }
}

function Assert-Sha256 {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Expected,
        [Parameter(Mandatory = $true)][string]$Label
    )
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $Expected.ToLowerInvariant()) {
        throw "$Label checksum mismatch: got $actual, expected $Expected"
    }
}

function Build-CargoEngine {
    param(
        [Parameter(Mandatory = $true)][string]$EngineDir,
        [Parameter(Mandatory = $true)][string]$PluginId,
        [Parameter(Mandatory = $true)][string]$BinaryName
    )
    $work = Join-Path $Root "engines\$EngineDir"
    Invoke-External -FilePath 'cargo' -Arguments @('build', '--release', '--locked', '--bin', $BinaryName) -WorkingDirectory $work
    Install-Binary -Source (Join-Path $work "target\release\$BinaryName.exe") -Destination (Join-Path $Root "plugins\$PluginId\bin\$BinaryName.exe")
}

function Fetch-Php {
    $fetchSh = Join-Path $Root 'engines\php\fetch.sh'
    $rev = Get-Pin -Path $fetchSh -Pattern '^rev=([0-9a-f]+)\r?$'
    $target = Join-Path $Root 'engines\php\phpantom'
    $patch = Join-Path $Root 'engines\php\phpantom.patch'
    Fetch-GitRepo -TargetDir $target -Url 'https://github.com/PHPantom-dev/phpantom_lsp' -Rev $rev -PatchPath $patch
}

function Fetch-Python {
    $pyDir = Join-Path $Root 'engines\python'
    $fetchSh = Join-Path $pyDir 'fetch.sh'
    $debugpyVer = Get-Pin -Path $fetchSh -Pattern '^debugpy=([0-9.]+)\r?$'
    $debugpyUrl = (Get-Pin -Path $fetchSh -Pattern '"(https://files\.pythonhosted\.org/[^"]+)"') -replace '\$debugpy', $debugpyVer
    $debugpySha = Get-Pin -Path $fetchSh -Pattern '=\s*([0-9a-f]{64})\s*\] \|\| \{ echo "debugpy'
    $salsaVer = Get-Pin -Path $fetchSh -Pattern '^salsa=([0-9.]+)\r?$'
    $salsaSha = Get-Pin -Path $fetchSh -Pattern '=\s*([0-9a-f]{64})\s*\] \|\| \{ echo "Salsa'
    $ruffRev = Get-Pin -Path $fetchSh -Pattern '^rev=([0-9a-f]+)\r?$'

    $debugpyDir = Join-Path $pyDir 'debugpy'
    $debugpyStamp = Join-Path $debugpyDir '.semadex-stamp'
    if ((Read-Stamp $debugpyStamp) -ne "$debugpyVer-win") {
        Remove-Tree $debugpyDir
        New-Item -ItemType Directory -Path $debugpyDir -Force | Out-Null
        $wheel = Join-Path $debugpyDir 'wheel.zip'
        Invoke-External -FilePath 'curl.exe' -Arguments @('-fsSL', '--retry', '5', '--retry-all-errors', '-o', $wheel, $debugpyUrl)
        Assert-Sha256 -Path $wheel -Expected $debugpySha -Label "debugpy $debugpyVer"
        [System.IO.Compression.ZipFile]::ExtractToDirectory($wheel, $debugpyDir)
        $distInfo = Join-Path $debugpyDir "debugpy-$debugpyVer.dist-info"
        Move-Item -LiteralPath (Join-Path $distInfo 'licenses\LICENSE') -Destination (Join-Path $debugpyDir 'LICENSE') -Force
        Remove-Item -LiteralPath $wheel -Force
        Remove-Tree $distInfo
        $attachDir = Join-Path $debugpyDir 'debugpy\_vendored\pydevd\pydevd_attach_to_process'
        if (Test-Path -LiteralPath $attachDir) {
            Get-ChildItem -LiteralPath $attachDir -Filter '*.pdb' -File | Remove-Item -Force
        }
        Write-Stamp -Path $debugpyStamp -Value "$debugpyVer-win"
    }

    $salsaDir = Join-Path $pyDir 'salsa'
    $salsaPatch = Join-Path $pyDir 'salsa.patch'
    $salsaStampVal = "$salsaVer $(Get-StampHash -Paths @($salsaPatch))"
    $salsaStamp = Join-Path $salsaDir '.semadex-stamp'
    if ((Read-Stamp $salsaStamp) -ne $salsaStampVal) {
        Remove-Tree $salsaDir
        New-Item -ItemType Directory -Path $salsaDir -Force | Out-Null
        $crate = Join-Path $salsaDir 'crate.tar.gz'
        Invoke-External -FilePath 'curl.exe' -Arguments @('-fsSL', '--retry', '5', '--retry-all-errors', '-o', $crate, "https://static.crates.io/crates/salsa/salsa-$salsaVer.crate")
        Assert-Sha256 -Path $crate -Expected $salsaSha -Label "salsa $salsaVer"
        Invoke-External -FilePath 'tar.exe' -Arguments @('-xzf', $crate, '-C', $salsaDir, '--strip-components=1')
        foreach ($drop in @('crate.tar.gz', 'Cargo.lock', 'rust-toolchain.toml')) {
            $p = Join-Path $salsaDir $drop
            if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force }
        }
        Apply-PatchToTree -TargetDir $salsaDir -PatchPath $salsaPatch
        Write-Stamp -Path $salsaStamp -Value $salsaStampVal
    }

    $ruffDir = Join-Path $pyDir 'ruff'
    $ruffPatch = Join-Path $pyDir 'ruff.patch'
    Fetch-GitRepo -TargetDir $ruffDir -Url 'https://github.com/astral-sh/ruff' -Rev $ruffRev -PatchPath $ruffPatch
}

function Fetch-Rust {
    $rustDir = Join-Path $Root 'engines\rust'
    $fetchSh = Join-Path $rustDir 'fetch.sh'
    $text = [System.IO.File]::ReadAllText($fetchSh)
    $pinMatches = [regex]::Matches($text, '^get\s+(\S+)\s+(\S+)\s+([0-9a-f]+)\r?$', [System.Text.RegularExpressions.RegexOptions]::Multiline)
    if ($pinMatches.Count -eq 0) {
        throw "No pinned repositories found in $fetchSh"
    }
    foreach ($m in $pinMatches) {
        $folder = $m.Groups[1].Value
        $repo = $m.Groups[2].Value
        $rev = $m.Groups[3].Value
        $patch = Join-Path $rustDir "$folder.patch"
        $patchArg = if (Test-Path -LiteralPath $patch) { $patch } else { $null }
        Fetch-GitRepo -TargetDir (Join-Path $rustDir $folder) -Url "https://github.com/$repo" -Rev $rev -PatchPath $patchArg
    }
}

function Prepare-Gopls {
    $goDir = Join-Path $Root 'engines\go'
    $buildSh = Join-Path $goDir 'build.sh'
    $version = Get-Pin -Path $buildSh -Pattern '^version=(\S+)\r?$'
    $patch = Join-Path $goDir 'gopls.patch'
    $newDir = Join-Path $goDir 'new'
    $stampFiles = @($patch) + (Get-ChildItem -LiteralPath $newDir -Recurse -File | Select-Object -ExpandProperty FullName)
    $stampVal = "$version $(Get-StampHash -Paths $stampFiles)"
    $src = Join-Path $goDir 'target\gopls'
    $stampFile = Join-Path $src '.semadex-stamp'
    if ((Read-Stamp $stampFile) -eq $stampVal) {
        return $src
    }
    Push-Location -LiteralPath ([System.IO.Path]::GetTempPath())
    try {
        $json = & go mod download -json "golang.org/x/tools/gopls@$version"
        if ($LASTEXITCODE -ne 0) {
            throw "go mod download failed with exit code $LASTEXITCODE"
        }
    }
    finally {
        Pop-Location
    }
    $mod = ($json -join "`n") | ConvertFrom-Json
    $modDir = $mod.Dir
    if (-not $modDir -or -not (Test-Path -LiteralPath $modDir)) {
        throw "go mod download did not return a valid Dir for gopls@$version"
    }
    Remove-Tree $src
    New-Item -ItemType Directory -Path (Split-Path -Parent $src) -Force | Out-Null
    Copy-Item -LiteralPath $modDir -Destination $src -Recurse -Force
    Clear-ReadOnly -Path $src
    Apply-PatchToTree -TargetDir $src -PatchPath $patch
    Copy-Item -Path (Join-Path $newDir '*') -Destination $src -Recurse -Force
    Write-Stamp -Path $stampFile -Value $stampVal
    return $src
}

function Build-Go {
    $src = Prepare-Gopls
    if ($FetchOnly) {
        return
    }
    $binDir = Join-Path $Root 'plugins\go\bin'
    New-Item -ItemType Directory -Path $binDir -Force | Out-Null
    $goEnv = @{ GOWORK = 'off'; GOFLAGS = ''; CGO_ENABLED = '0' }
    Invoke-External -FilePath 'go' -Arguments @('build', '-trimpath', '-ldflags', '-s -w', '-o', (Join-Path $binDir 'semadex-go.exe.new'), '.') -WorkingDirectory $src -Environment $goEnv
    foreach ($p in @('debug', 'nil')) {
        $dir = Join-Path $Root "engines\go\$p"
        Invoke-External -FilePath 'go' -Arguments @('build', '-trimpath', '-ldflags', '-s -w', '-o', (Join-Path $binDir "semadex-go-$p.exe.new"), '.') -WorkingDirectory $dir -Environment $goEnv
    }
    foreach ($p in @('semadex-go', 'semadex-go-debug', 'semadex-go-nil')) {
        Move-Item -LiteralPath (Join-Path $binDir "$p.exe.new") -Destination (Join-Path $binDir "$p.exe") -Force
    }
}

function Build-Rust {
    Fetch-Rust
    if ($FetchOnly) {
        return
    }
    $rustDir = Join-Path $Root 'engines\rust'
    $v = ([System.IO.File]::ReadAllText((Join-Path $rustDir 'toolchain'))).Trim()
    Invoke-External -FilePath 'rustup' -Arguments @('toolchain', 'install', $v, '--profile', 'minimal', '--component', 'rustc-dev,rust-src,llvm-tools')
    $ridxDir = Join-Path $rustDir 'ridx'
    Invoke-External -FilePath 'cargo' -Arguments @("+$v", 'build', '--release', '--locked', '-p', 'ridx') -WorkingDirectory $ridxDir
    Invoke-External -FilePath 'cargo' -Arguments @("+$v", 'build', '--release', '--locked', '-p', 'ridx-driver', '--target-dir', 'target/driver') -WorkingDirectory $ridxDir -Environment @{
        RUSTC_BOOTSTRAP = '1'
        RUSTFLAGS       = '-C prefer-dynamic'
    }
    $raDir = Join-Path $rustDir 'rust-analyzer'
    Invoke-External -FilePath 'cargo' -Arguments @("+$v", 'build', '--release', '--locked', '-p', 'rust-analyzer', '--bin', 'rust-analyzer') -WorkingDirectory $raDir
    Build-CargoEngine -EngineDir 'rust' -PluginId 'rust' -BinaryName 'rust-engine'
    $extras = @(
        @{ Src = 'ridx\target\release\ridx.exe'; Name = 'ridx.exe' },
        @{ Src = 'ridx\target\driver\release\ridx-driver.exe'; Name = 'ridx-driver.exe' },
        @{ Src = 'rust-analyzer\target\release\rust-analyzer.exe'; Name = 'rust-analyzer.exe' }
    )
    foreach ($item in $extras) {
        Install-Binary -Source (Join-Path $rustDir $item.Src) -Destination (Join-Path $Root "plugins\rust\bin\$($item.Name)")
    }
}

if (-not $Engines -or $Engines.Count -eq 0) {
    $Engines = @('java', 'kotlin', 'js', 'php', 'go', 'rust', 'python')
}

foreach ($e in $Engines) {
    switch ($e) {
        'java' {
            if (-not $FetchOnly) { Build-CargoEngine -EngineDir 'java' -PluginId 'jvm' -BinaryName 'java-analyzer' }
        }
        'kotlin' {
            if (-not $FetchOnly) { Build-CargoEngine -EngineDir 'kotlin' -PluginId 'jvm' -BinaryName 'kotlin-analyzer' }
        }
        'js' {
            if (-not $FetchOnly) { Build-CargoEngine -EngineDir 'js' -PluginId 'js' -BinaryName 'js-engine' }
        }
        'php' {
            Fetch-Php
            if (-not $FetchOnly) { Build-CargoEngine -EngineDir 'php' -PluginId 'php' -BinaryName 'semadex-php' }
        }
        'go' {
            Build-Go
        }
        'rust' {
            Build-Rust
        }
        'python' {
            Fetch-Python
            if (-not $FetchOnly) {
                Build-CargoEngine -EngineDir 'python' -PluginId 'python' -BinaryName 'semadex-python'
                $dstDebugpy = Join-Path $Root 'plugins\python\bin\debugpy'
                Remove-Tree $dstDebugpy
                Copy-Item -LiteralPath (Join-Path $Root 'engines\python\debugpy') -Destination $dstDebugpy -Recurse -Force
                Get-ChildItem -LiteralPath $dstDebugpy -Directory -Recurse -Filter '__pycache__' -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
            }
        }
        default {
            [Console]::Error.WriteLine("unknown engine: $e")
            exit 2
        }
    }
}
