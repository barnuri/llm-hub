[CmdletBinding()]
param()
# Offline test of release selection in install-body.ps1. No network, no install.
$ErrorActionPreference = 'Stop'
$path = Join-Path $PSScriptRoot 'install-body.ps1'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($path, [ref] $null, [ref] $null)
$names = 'Get-StableAssetRelease', 'Read-ReleaseJson', 'Get-LatestRelease', 'Write-InstallerMessage'
$funcs = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $names -contains $n.Name }, $true)
foreach ($f in $funcs) { . ([scriptblock]::Create($f.Extent.Text)) }
$Repo = 'o/r'
$A = 'llm-hub-windows-x86_64.exe'
function New-Asset($n = $A, $size = 5, $state = 'uploaded') { @{ name = $n; size = $size; state = $state; browser_download_url = "https://dl/$n" } }
function New-Rel($tag, $assets, $draft = $false, $pre = $false) { @{ tag_name = $tag; draft = $draft; prerelease = $pre; assets = @($assets) } }
$script:calls = @()
function Invoke-InstallerWebRequest([Uri] $Uri) {
    $script:calls += $Uri.AbsoluteUri
    foreach ($k in $script:routes.Keys | Sort-Object Length -Descending) {
        if ($Uri.AbsoluteUri.Contains($k)) {
            if ($script:routes[$k] -eq 'FAIL') { throw 'Download failed (mock)' }
            return [pscustomobject]@{ Content = (ConvertTo-Json -InputObject $script:routes[$k] -Depth 8) }
        }
    }
    throw 'Download failed (unrouted)'
}
function Assert-Equal($actual, $expected, $label) { if ($actual -ne $expected) { throw "$label : expected '$expected' got '$actual'" } }
$L = 'releases/latest'; $P1 = '&page=1'; $P2 = '&page=2'

$script:routes = @{ $L = (New-Rel 'v1.2.0' (New-Asset)) }; $script:calls = @()
Assert-Equal (Get-LatestRelease $A).tag_name 'v1.2.0' 'fast path'
Assert-Equal $script:calls.Count 1 'fast path calls'

$script:routes = @{
    $L = (New-Rel 'v3.0.0' @())
    $P1 = @(
        (New-Rel 'v3.0.0' @()), (New-Rel 'v2.9.0' (New-Asset $A 0)), (New-Rel 'v2.8.0' (New-Asset 'llm-hub-windows-aarch64.exe')),
        (New-Rel 'v2.7.0' (New-Asset $A 5 'starter')), (New-Rel 'v2.6.0' (New-Asset) $true), (New-Rel 'v2.5.0' (New-Asset) $false $true),
        (New-Rel 'v2.4.0-rc1' (New-Asset)), (New-Rel 'v2.10.0' (New-Asset)), (New-Rel 'v2.3.0' (New-Asset)))
    $P2 = @()
}
Assert-Equal (Get-LatestRelease $A).tag_name 'v2.10.0' 'empty latest fallback'

$script:routes = @{ $L = 'FAIL'; $P1 = @((New-Rel 'v1.0.0' @())); $P2 = @((New-Rel 'v0.9.0' (New-Asset))); '&page=3' = @() }
Assert-Equal (Get-LatestRelease $A).tag_name 'v0.9.0' 'pagination'

$script:routes = @{ $L = (New-Rel 'v1.0.0' @()); $P1 = @((New-Rel 'v1.0.0' (New-Asset 'x'))); $P2 = @() }
Assert-Equal ($null -eq (Get-LatestRelease $A)) $true 'no asset'

$script:routes = @{ $L = 'FAIL'; $P1 = 'FAIL' }
$threw = $false; try { Get-LatestRelease $A | Out-Null } catch { $threw = $true }
Assert-Equal $threw $true 'api failure throws'
Write-Output 'install release selection tests: ok'
