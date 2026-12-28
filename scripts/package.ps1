# Makes the Windows downloads of a release in .\dist: the program itself (`core`), and one .zip
# archive for each plugin named, or for everything. Builds what is in them.
#
#   pwsh -File scripts/package.ps1 core jvm
[CmdletBinding()]
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Parts
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$Root = Split-Path -Parent $PSScriptRoot
$Arch = if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq [System.Runtime.InteropServices.Architecture]::Arm64) {
    'aarch64'
} else {
    'x86_64'
}
$Platform = "$Arch-windows"

if (-not $Parts -or $Parts.Count -eq 0) {
    $pluginIds = Get-ChildItem -LiteralPath (Join-Path $Root 'plugins') -Directory | Sort-Object Name | Select-Object -ExpandProperty Name
    $Parts = @('core') + $pluginIds
}

$Dist = Join-Path $Root 'dist'
New-Item -ItemType Directory -Path $Dist -Force | Out-Null

$Work = Join-Path ([System.IO.Path]::GetTempPath()) ("semadex-pkg-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Work -Force | Out-Null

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
        $output = & $FilePath @Arguments
        if ($LASTEXITCODE -ne 0) {
            throw "Command failed with exit code ${LASTEXITCODE}: $FilePath $($Arguments -join ' ')"
        }
        return $output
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

# The licences of all crates, or Go modules, that a workspace is built from, each text once.
function Get-Licenses {
    param([Parameter(Mandatory = $true)][string]$Dir)

    $entries = [System.Collections.Generic.List[object]]::new()
    if (Test-Path -LiteralPath (Join-Path $Dir 'go.mod')) {
        $goEnv = @{ GOWORK = 'off'; GOFLAGS = '' }
        $goVersion = ((Invoke-External -FilePath 'go' -Arguments @('env', 'GOVERSION') -WorkingDirectory $Dir -Environment $goEnv) -join '').Trim()
        $goRoot = ((Invoke-External -FilePath 'go' -Arguments @('env', 'GOROOT') -WorkingDirectory $Dir -Environment $goEnv) -join '').Trim()
        $entries.Add([pscustomobject]@{
            Label = "Go $goVersion (BSD-3-Clause)"
            Dir   = $goRoot
        })
        $fmt = '{{with .Module}}{{.Path}}{{"\t"}}{{or .Version "changed"}}{{"\tsee below\t"}}{{.Dir}}{{end}}'
        $lines = Invoke-External -FilePath 'go' -Arguments @('list', '-deps', '-f', $fmt, '.') -WorkingDirectory $Dir -Environment $goEnv
        $seen = [System.Collections.Generic.HashSet[string]]::new()
        foreach ($line in $lines) {
            if (-not $line -or -not $seen.Add($line)) { continue }
            $cols = $line -split "`t"
            if ($cols.Count -ge 4 -and $cols[3]) {
                $entries.Add([pscustomobject]@{
                    Label = "$($cols[0]) $($cols[1]) ($($cols[2]))"
                    Dir   = $cols[3]
                })
            }
        }
    }
    else {
        $raw = (Invoke-External -FilePath 'cargo' -Arguments @('metadata', '--format-version', '1', '--locked') -WorkingDirectory $Dir) -join "`n"
        $meta = $raw | ConvertFrom-Json
        foreach ($pkg in $meta.packages) {
            $lic = if ($pkg.license) { $pkg.license } else { 'see below' }
            $entries.Add([pscustomobject]@{
                Label = "$($pkg.name) $($pkg.version) ($lic)"
                Dir   = Split-Path -Parent $pkg.manifest_path
            })
        }
    }

    $groups = [System.Collections.Generic.SortedDictionary[string, object]]::new([System.StringComparer]::Ordinal)
    foreach ($entry in $entries) {
        if (-not $entry.Dir -or -not (Test-Path -LiteralPath $entry.Dir)) { continue }
        $files = Get-ChildItem -LiteralPath $entry.Dir -File -ErrorAction SilentlyContinue | Where-Object {
            $_.Name -match '^(?i)(licen[cs]e|notice)'
        } | Sort-Object Name
        foreach ($file in $files) {
            $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
            if (-not $groups.ContainsKey($hash)) {
                $groups[$hash] = [pscustomobject]@{
                    Labels = [System.Collections.Generic.SortedSet[string]]::new([System.StringComparer]::Ordinal)
                    File   = $file.FullName
                }
            }
            $null = $groups[$hash].Labels.Add($entry.Label)
        }
    }

    $sb = [System.Text.StringBuilder]::new()
    foreach ($kv in $groups.GetEnumerator()) {
        $null = $sb.AppendLine('========')
        foreach ($label in $kv.Value.Labels) {
            $null = $sb.AppendLine($label)
        }
        $text = [System.IO.File]::ReadAllText($kv.Value.File)
        $null = $sb.AppendLine($text.TrimEnd("`r", "`n"))
        $null = $sb.AppendLine('')
    }
    return $sb.ToString()
}

function Write-ZipArchive {
    param(
        [Parameter(Mandatory = $true)][string]$SourceDir,
        [Parameter(Mandatory = $true)][string]$ZipPath
    )
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    $fullSource = (Resolve-Path -LiteralPath $SourceDir).Path.TrimEnd('\', '/')
    $prefixLen = $fullSource.Length + 1
    $zip = [System.IO.Compression.ZipFile]::Open($ZipPath, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        $files = Get-ChildItem -LiteralPath $fullSource -Recurse -File | Sort-Object FullName
        foreach ($file in $files) {
            # Always use forward slashes inside ZIP entries so every extractor handles nested paths cleanly.
            $rel = $file.FullName.Substring($prefixLen).Replace('\', '/')
            $entry = $zip.CreateEntry($rel, [System.IO.Compression.CompressionLevel]::Optimal)
            $dst = $entry.Open()
            try {
                $src = [System.IO.File]::OpenRead($file.FullName)
                try {
                    $src.CopyTo($dst)
                }
                finally {
                    $src.Dispose()
                }
            }
            finally {
                $dst.Dispose()
            }
        }
    }
    finally {
        $zip.Dispose()
    }
}

try {
    foreach ($part in $Parts) {
        $dir = Join-Path $Work $part
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        Copy-Item -LiteralPath (Join-Path $Root 'LICENSE') -Destination $dir -Force

        if ($part -eq 'core') {
            $null = Invoke-External -FilePath 'cargo' -Arguments @('build', '--release', '--locked') -WorkingDirectory $Root
            Copy-Item -LiteralPath (Join-Path $Root 'target\release\semadex.exe') -Destination $dir -Force
            $tp = Get-Licenses -Dir $Root
            [System.IO.File]::WriteAllText((Join-Path $dir 'THIRD-PARTY.txt'), $tp, [System.Text.UTF8Encoding]::new($false))
            $name = "semadex-$Platform"
        }
        else {
            [string[]]$engines = if ($part -eq 'jvm') { @('java', 'kotlin') } else { @($part) }
            $global:LASTEXITCODE = 0
            & (Join-Path $PSScriptRoot 'build-engines.ps1') -Engines $engines
            if ($LASTEXITCODE -ne 0) {
                throw "build-engines.ps1 failed for $part with exit code $LASTEXITCODE"
            }

            $pluginSrc = Join-Path $Root "plugins\$part"
            Copy-Item -Path (Join-Path $pluginSrc '*') -Destination $dir -Recurse -Force

            $tp = [System.Text.StringBuilder]::new()
            foreach ($e in $engines) {
                $lic = Join-Path $Root "engines\$e\LICENSE"
                if (Test-Path -LiteralPath $lic) {
                    Copy-Item -LiteralPath $lic -Destination (Join-Path $dir "LICENSE-$e") -Force
                }
                if (Test-Path -LiteralPath (Join-Path $Root "engines\$e\Cargo.toml")) {
                    $null = $tp.Append((Get-Licenses -Dir (Join-Path $Root "engines\$e")))
                }
            }
            if ($part -eq 'go') {
                foreach ($sub in @('engines\go\target\gopls', 'engines\go\debug', 'engines\go\nil')) {
                    $null = $tp.Append((Get-Licenses -Dir (Join-Path $Root $sub)))
                }
            }
            if ($part -eq 'rust') {
                # Two of its programs are built from the sources of others.
                foreach ($e in @('ridx', 'rust-analyzer')) {
                    $subDir = Join-Path $Root "engines\rust\$e"
                    Get-ChildItem -LiteralPath $subDir -Filter 'LICENSE*' -File | ForEach-Object {
                        Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $dir "$($_.Name)-$e") -Force
                    }
                    $null = $tp.Append((Get-Licenses -Dir $subDir))
                }
            }
            if ($part -eq 'python') {
                Copy-Item -LiteralPath (Join-Path $Root 'engines\python\ruff\LICENSE') -Destination (Join-Path $dir 'LICENSE-ruff') -Force
                Copy-Item -LiteralPath (Join-Path $Root 'engines\python\debugpy\LICENSE') -Destination (Join-Path $dir 'LICENSE-debugpy') -Force
                Copy-Item -LiteralPath (Join-Path $Root 'engines\python\salsa\LICENSE-MIT') -Destination (Join-Path $dir 'LICENSE-salsa') -Force
                Copy-Item -LiteralPath (Join-Path $Root 'engines\python\ruff\crates\ty_vendored\vendor\typeshed\LICENSE') -Destination (Join-Path $dir 'LICENSE-typeshed') -Force
            }
            if ($tp.Length -gt 0) {
                [System.IO.File]::WriteAllText((Join-Path $dir 'THIRD-PARTY.txt'), $tp.ToString(), [System.Text.UTF8Encoding]::new($false))
            }
            $name = "semadex-plugin-$part-$Platform"
        }

        $zipPath = Join-Path $Dist "$name.zip"
        Write-ZipArchive -SourceDir $dir -ZipPath $zipPath
        $info = Get-Item -LiteralPath $zipPath
        Write-Output ("{0,12}  {1}" -f $info.Length, $info.FullName)
    }
}
finally {
    if (Test-Path -LiteralPath $Work) {
        Remove-Item -LiteralPath $Work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
