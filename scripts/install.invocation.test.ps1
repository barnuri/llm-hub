$ErrorActionPreference = 'Stop'
$installer = Join-Path $PSScriptRoot 'install.ps1'
$body = Join-Path $PSScriptRoot 'install-body.ps1'
$source = Get-Content -LiteralPath $installer -Raw
$testRoot = Join-Path ([IO.Path]::GetTempPath()) ('llm-hub-invocation-' + [Guid]::NewGuid().ToString('N'))
$bin = Join-Path $testRoot 'bin'
$settings = Join-Path $testRoot 'settings'
$fakeBinary = Join-Path $testRoot $(if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) { 'llm-hub.cmd' } else { 'llm-hub' })
New-Item -ItemType Directory -Path $testRoot -Force | Out-Null
if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {
    [IO.File]::WriteAllText($fakeBinary, "@echo llm-hub-test`r`n", [Text.Encoding]::ASCII)
}
else {
    [IO.File]::WriteAllText($fakeBinary, "#!/bin/sh`necho llm-hub-test`n", [Text.Encoding]::ASCII)
    & chmod +x $fakeBinary
}
New-Item -ItemType Directory -Path $bin -Force | Out-Null

function Invoke-Case([string] $Name, [scriptblock] $Command, [string[]] $Expected) {
    $global:LASTEXITCODE = 0
    $output = & $Command 2>&1 6>&1 | Out-String
    if ($global:LASTEXITCODE -is [int] -and $global:LASTEXITCODE -ne 0) {
        throw "$Name failed with installer exit code $global:LASTEXITCODE`n$output"
    }
    foreach ($text in $Expected) {
        if (-not $output.Contains($text)) {
            throw "$Name did not print '$text'.`n$output"
        }
    }
    Write-Host "${Name}: ok"
}

$fakeGh = Join-Path $testRoot $(if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) { 'gh.cmd' } else { 'gh' })
if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {
    $fakeGhText = "@echo off`r`necho %* | findstr install-body.ps1 >nul`r`nif %errorlevel% equ 0 (type `"$body`") else (type `"$installer`")`r`n"
    [IO.File]::WriteAllText($fakeGh, $fakeGhText, [Text.Encoding]::ASCII)
}
else {
    $fakeGhText = '#!/bin/sh' + "`n" + 'case "$*" in *install-body.ps1*) cat ' + "'$body'" + ';; *) cat ' + "'$installer'" + ';; esac' + "`n"
    [IO.File]::WriteAllText($fakeGh, $fakeGhText, [Text.Encoding]::ASCII)
    & chmod +x $fakeGh
}

$irmAlias = Get-Alias irm -ErrorAction SilentlyContinue
Remove-Item Alias:irm -Force -ErrorAction SilentlyContinue
function global:irm {
    param([string] $Uri)
    Get-Content -LiteralPath $body -Raw
}

function global:gh {
    param([Parameter(ValueFromRemainingArguments = $true)] [string[]] $Arguments)
    Get-Content -LiteralPath $installer -Raw
}

$oldFlags = $env:LLM_HUB_INSTALL_ARGS
$oldPath = $env:Path
try {
    $env:Path = "$testRoot$([IO.Path]::PathSeparator)$oldPath"
    $env:LLM_HUB_INSTALL_ARGS = "-SkipInstall -InstallDir '$bin' -Dir '$settings' -NoService"
    Invoke-Case 'irm pipeline' { Get-Content -LiteralPath $installer -Raw | Invoke-Expression } @('Done.', 'skipped (-NoService)')

    $env:LLM_HUB_INSTALL_ARGS = "-SkipInstall -InstallDir '$bin' -Dir '$settings' -NoService"
    Invoke-Case 'gh pipeline' { gh api repos/barnuri/llm-hub/contents/scripts/install.ps1 -H 'Accept: application/vnd.github.raw' | Invoke-Expression } @('Done.', 'skipped (-NoService)')

    $env:LLM_HUB_INSTALL_ARGS = $null
    Invoke-Case 'irm scriptblock' { & ([scriptblock]::Create((Get-Content -LiteralPath $installer -Raw))) -SkipInstall -InstallDir $bin -Dir $settings -NoService } @('Done.', 'skipped (-NoService)')
    Invoke-Case 'gh scriptblock' { & ([scriptblock]::Create(((gh api repos/barnuri/llm-hub/contents/scripts/install.ps1 -H 'Accept: application/vnd.github.raw') | Out-String))) -SkipInstall -InstallDir $bin -Dir $settings -NoService } @('Done.', 'skipped (-NoService)')
    Invoke-Case 'saved file' { & $installer -SkipInstall -InstallDir $bin -Dir $settings -NoService } @('Done.', 'skipped (-NoService)')
    Invoke-Case 'File switch' { & (Get-Process -Id $PID).Path -NoProfile -File $installer -SkipInstall -InstallDir $bin -Dir $settings -NoService } @('Done.', 'skipped (-NoService)')
}
finally {
    $env:LLM_HUB_INSTALL_ARGS = $oldFlags
    $env:Path = $oldPath
    Remove-Item Function:\global:irm -Force -ErrorAction SilentlyContinue
    Remove-Item Function:\global:gh -Force -ErrorAction SilentlyContinue
    if ($irmAlias) { Set-Alias irm $irmAlias.Definition -Scope Global -Force }
    Remove-Item -LiteralPath $testRoot -Recurse -Force -ErrorAction SilentlyContinue
}

$content = Get-Content -LiteralPath $body -Raw
$entryPointContent = Get-Content -LiteralPath $installer -Raw
if (@($entryPointContent -split "`r?`n" | Where-Object { $_ }).Count -ne 1) {
    throw 'Regression: the public installer is not a single line.'
}
$oldHeader = ([string] $content) -match '(?m)^\[CmdletBinding\(\)\]\s*\r?\nparam\('
if ($oldHeader) {
    throw 'Regression: installer starts with a top-level CmdletBinding and param block.'
}
Write-Host 'PowerShell invocation matrix: ok'
