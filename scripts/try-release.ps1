# Installs what is in a folder of downloads (.\dist) as a user would, away from this checkout, and
# asks every installed engine for the mistake in a small project (including both Java and Kotlin
# from the jvm package). CI runs it on Windows.
#
#   pwsh -File scripts/try-release.ps1 dist jvm js
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [string]$Dist,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Plugins
)

$ErrorActionPreference = 'Stop'

$DistFull = (Resolve-Path -LiteralPath $Dist).Path
if (-not $Plugins -or $Plugins.Count -eq 0) {
    $pluginsDir = Join-Path (Split-Path -Parent $PSScriptRoot) 'plugins'
    if (Test-Path -LiteralPath $pluginsDir) {
        $Plugins = Get-ChildItem -LiteralPath $pluginsDir -Directory | Sort-Object Name | Select-Object -ExpandProperty Name
    } else {
        $Plugins = @('js', 'php', 'go', 'jvm', 'rust', 'python')
    }
}

$Work = Join-Path ([System.IO.Path]::GetTempPath()) ("semadex-try-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Work -Force | Out-Null

$savedEnv = @{}
foreach ($name in @('SEMADEX_PLUGINS_URL', 'SEMADEX_BIN', 'LOCALAPPDATA', 'XDG_DATA_HOME', 'SEMADEX_PLUGIN_PATH')) {
    $savedEnv[$name] = [System.Environment]::GetEnvironmentVariable($name, 'Process')
}

$SemadexBin = Join-Path $Work 'bin'
$SemadexExe = Join-Path $SemadexBin 'semadex.exe'
$DataDir = Join-Path $Work 'data'
$ProjectDir = Join-Path $Work 'project'

function Write-Utf8 {
    param([string]$Path, [string]$Content)
    $parent = Split-Path -Parent $Path
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    [System.IO.File]::WriteAllText($Path, $Content, [System.Text.UTF8Encoding]::new($false))
}

function Test-EngineDiagnostic {
    param(
        [Parameter(Mandatory = $true)][string]$Label,
        [Parameter(Mandatory = $true)][string]$RelativeFile
    )
    [Console]::Out.WriteLine("== $Label")
    [Console]::Out.Flush()
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $out = (& $SemadexExe check $RelativeFile 2>&1 | Out-String)
    }
    finally {
        $ErrorActionPreference = $prevEap
    }
    $sw.Stop()
    [Console]::Out.WriteLine($out.TrimEnd())
    [Console]::Out.WriteLine("   ($($sw.Elapsed.TotalSeconds.ToString('F1'))s)")
    [Console]::Out.Flush()
    $normOut = $out.Replace('\', '/')
    $normFile = $RelativeFile.Replace('\', '/')
    $pattern = '(?s)' + [regex]::Escape("${normFile}:") + '.*error'
    return [bool]($normOut -match $pattern)
}

try {
    [System.Environment]::SetEnvironmentVariable('SEMADEX_PLUGINS_URL', ([System.Uri]$DistFull).AbsoluteUri.TrimEnd('/'), 'Process')
    [System.Environment]::SetEnvironmentVariable('SEMADEX_BIN', $SemadexBin, 'Process')
    [System.Environment]::SetEnvironmentVariable('LOCALAPPDATA', $DataDir, 'Process')
    [System.Environment]::SetEnvironmentVariable('XDG_DATA_HOME', $DataDir, 'Process')
    [System.Environment]::SetEnvironmentVariable('SEMADEX_PLUGIN_PATH', $null, 'Process')

    $global:LASTEXITCODE = 0
    & (Join-Path $DistFull 'install.ps1') -Plugins $Plugins
    if ($LASTEXITCODE -ne 0) {
        throw "install.ps1 failed with exit code $LASTEXITCODE"
    }

    New-Item -ItemType Directory -Path $ProjectDir -Force | Out-Null
    Push-Location -LiteralPath $ProjectDir
    try {
        $failed = [System.Collections.Generic.List[string]]::new()
        foreach ($plugin in $Plugins) {
            switch ($plugin) {
                'js' {
                    Write-Utf8 -Path (Join-Path $ProjectDir 'tsconfig.json') -Content "{}`n"
                    Write-Utf8 -Path (Join-Path $ProjectDir 'a.ts') -Content "export const wrong: number = `"text`";`n"
                    if (-not (Test-EngineDiagnostic -Label 'js' -RelativeFile 'a.ts')) { $failed.Add('js') }
                }
                'php' {
                    Write-Utf8 -Path (Join-Path $ProjectDir 'a.php') -Content "<?php`nfunction f(int `$n): int { return `$n; }`nf();`n"
                    if (-not (Test-EngineDiagnostic -Label 'php' -RelativeFile 'a.php')) { $failed.Add('php') }
                }
                'go' {
                    Write-Utf8 -Path (Join-Path $ProjectDir 'go.mod') -Content "module example.com/a`n"
                    Write-Utf8 -Path (Join-Path $ProjectDir 'a.go') -Content "package a`n`nvar wrong int = `"text`"`n"
                    if (-not (Test-EngineDiagnostic -Label 'go' -RelativeFile 'a.go')) { $failed.Add('go') }
                }
                'jvm' {
                    Write-Utf8 -Path (Join-Path $ProjectDir 'A.java') -Content "class A { int wrong = `"text`"; }`n"
                    if (-not (Test-EngineDiagnostic -Label 'jvm (java)' -RelativeFile 'A.java')) { $failed.Add('jvm:java') }

                    Write-Utf8 -Path (Join-Path $ProjectDir 'B.kt') -Content "val wrong: Int = `"text`"`n"
                    if (-not (Test-EngineDiagnostic -Label 'jvm (kotlin)' -RelativeFile 'B.kt')) { $failed.Add('jvm:kotlin') }
                }
                'rust' {
                    Write-Utf8 -Path (Join-Path $ProjectDir 'Cargo.toml') -Content "[package]`nname = `"a`"`nversion = `"0.1.0`"`nedition = `"2024`"`n"
                    Write-Utf8 -Path (Join-Path $ProjectDir 'src\lib.rs') -Content "pub static WRONG: u32 = `"text`";`n"
                    if (-not (Test-EngineDiagnostic -Label 'rust' -RelativeFile 'src/lib.rs')) { $failed.Add('rust') }
                }
                'python' {
                    Write-Utf8 -Path (Join-Path $ProjectDir 'a.py') -Content "def f(n):`n    return n`n`n`nf()`n"
                    if (-not (Test-EngineDiagnostic -Label 'python' -RelativeFile 'a.py')) { $failed.Add('python') }
                }
                default {
                    throw "unknown plugin in try-release.ps1: $plugin"
                }
            }
        }
        if ($failed.Count -gt 0) {
            $runDir = Join-Path $DataDir 'semadex\run'
            if (Test-Path -LiteralPath $runDir) {
                Get-ChildItem -LiteralPath $runDir -Filter '*.log' -File -ErrorAction SilentlyContinue | ForEach-Object {
                    [Console]::Error.WriteLine("--- daemon log: $($_.Name) ---")
                    [Console]::Error.WriteLine([System.IO.File]::ReadAllText($_.FullName))
                }
            }
            [Console]::Error.WriteLine("not found by: $($failed -join ' ')")
            exit 1
        }
    }
    finally {
        Pop-Location
    }
}
finally {
    if ((Test-Path -LiteralPath $SemadexExe) -and (Test-Path -LiteralPath $ProjectDir)) {
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            & $SemadexExe -C $ProjectDir stop *> $null
        }
        finally {
            $ErrorActionPreference = $prevEap
        }
    }
    foreach ($name in $savedEnv.Keys) {
        [System.Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process')
    }
    if (Test-Path -LiteralPath $Work) {
        Remove-Item -LiteralPath $Work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
