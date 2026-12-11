[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$scriptPath = Join-Path $PSScriptRoot 'install-body.ps1'
$entryPoint = Join-Path $PSScriptRoot 'install.ps1'
$content = Get-Content -LiteralPath $scriptPath -Raw
$entryPointContent = Get-Content -LiteralPath $entryPoint -Raw
$entryPointLines = @($entryPointContent -split "`r?`n" | Where-Object { $_ })
if ($entryPointLines.Count -ne 1) {
    throw 'scripts/install.ps1 must remain one parser-complete line for Invoke-Expression.'
}
$tokens = $null
$parseErrors = $null
[System.Management.Automation.Language.Parser]::ParseFile($scriptPath, [ref] $tokens, [ref] $parseErrors) | Out-Null
if ($parseErrors.Count -ne 0) {
    throw "PowerShell parse errors: $($parseErrors -join '; ')"
}

$nonAscii = [regex]::Matches($content, '[^\x00-\x7F]')
if ($nonAscii.Count -ne 0 -or ($entryPointContent.ToCharArray() | Where-Object { [int] $_ -gt 127 }).Count -ne 0) {
    throw 'The installer files must contain ASCII only.'
}

if ($content -match '(?im)\b(Invoke-Expression|iex)\b') {
    throw 'scripts/install.ps1 must not invoke dynamic PowerShell content.'
}

$required = @(
    'LLM_HUB_PERSISTENT',
    'service install',
    'service uninstall',
    'http://127.0.0.1:8888/healthz',
    '100.64.0.0/10',
    'LLM_HUB_INSTALL_DIR',
    'LLM_HUB_INSTALL_ARGS',
    'Install-LlmHub @parameters'
)
foreach ($text in $required) {
    if ($content.IndexOf($text, [StringComparison]::Ordinal) -lt 0) {
        throw "scripts/install.ps1 is missing '$text'."
    }
}

Write-Output 'install.ps1 static checks: ok'
