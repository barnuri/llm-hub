[CmdletBinding()]
param(
    [switch] $Copilot,
    [string] $Dir,
    [string] $Profile = 'copilot',
    [ValidateSet('github-copilot', 'github-copilot-vscode')]
    [string] $AuthFlow = 'github-copilot',
    [switch] $DeviceLogin,
    [switch] $SkipGhLogin,
    [switch] $NoService,
    [switch] $ForceEnv,
    [switch] $SkipInstall,
    [switch] $SkipDownload,
    [string] $BinaryPath,
    [string] $InstallDir,
    [switch] $Uninstall,
    [switch] $Purge,
    [Uri] $Proxy
)

$ErrorActionPreference = 'Stop'
$Repo = 'barnuri/llm-hub'
$ReleaseAsset = 'llm-hub-windows-x86_64.exe'
$HealthUrl = 'http://127.0.0.1:8888/healthz'

function Write-Step([string] $Message) {
    Write-Host "`n== $Message"
}

function Write-Ok([string] $Message) {
    Write-Host "  ok: $Message"
}

function Write-Todo([string] $Message) {
    Write-Host "  do: $Message"
}

function Stop-Install([string] $Message) {
    throw $Message
}

function Get-UserHome {
    if ($HOME) {
        return $HOME
    }
    if ($env:USERPROFILE) {
        return $env:USERPROFILE
    }
    Stop-Install 'HOME and USERPROFILE are not set.'
}

function Resolve-InstallDir([string] $RequestedInstallDir) {
    if ($RequestedInstallDir) {
        return [IO.Path]::GetFullPath($RequestedInstallDir)
    }
    if ($env:LLM_HUB_INSTALL_DIR) {
        return [IO.Path]::GetFullPath($env:LLM_HUB_INSTALL_DIR)
    }
    if (-not $env:LOCALAPPDATA) {
        Stop-Install 'LOCALAPPDATA is not set.'
    }
    return Join-Path $env:LOCALAPPDATA 'llm-hub\bin'
}

function Resolve-SettingsDir {
    if ($Dir) {
        return [IO.Path]::GetFullPath($Dir)
    }
    return Join-Path (Get-UserHome) 'llm-hub'
}

function Split-PathEntry([string] $Value) {
    if (-not $Value) {
        return @()
    }
    return @($Value -split ';' | Where-Object { $_ })
}

function Test-PathEntryEqual([string] $Left, [string] $Right) {
    return $Left.TrimEnd('\') -ieq $Right.TrimEnd('\')
}

function Add-UserPath([string] $Folder) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = Split-PathEntry $userPath
    if (-not ($entries | Where-Object { Test-PathEntryEqual $_ $Folder })) {
        $newPath = if ($userPath) { "$userPath;$Folder" } else { $Folder }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Todo "added $Folder to the USER PATH"
    }
    else {
        Write-Ok "$Folder is already in the USER PATH"
    }

    $sessionEntries = Split-PathEntry $env:Path
    if (-not ($sessionEntries | Where-Object { Test-PathEntryEqual $_ $Folder })) {
        $env:Path = if ($env:Path) { "$Folder;$env:Path" } else { $Folder }
    }
}

function Remove-UserPath([string] $Folder) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $kept = @(Split-PathEntry $userPath | Where-Object { -not (Test-PathEntryEqual $_ $Folder) })
    [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')

    $sessionKept = @(Split-PathEntry $env:Path | Where-Object { -not (Test-PathEntryEqual $_ $Folder) })
    $env:Path = $sessionKept -join ';'
    Write-Ok "removed $Folder from the USER PATH"
}

function New-WebRequestParam([Uri] $Uri, [Uri] $RequestProxy) {
    $result = @{
        Uri = $Uri.AbsoluteUri
        Headers = @{ 'User-Agent' = 'llm-hub-installer' }
        UseBasicParsing = $true
    }
    if ($RequestProxy) {
        $result.Proxy = $RequestProxy.AbsoluteUri
    }
    elseif ($env:HTTPS_PROXY) {
        $result.Proxy = $env:HTTPS_PROXY
    }
    elseif ($env:HTTP_PROXY) {
        $result.Proxy = $env:HTTP_PROXY
    }
    return $result
}

function Invoke-InstallerWebRequest([Uri] $Uri) {
    $parameters = New-WebRequestParam $Uri $script:RequestProxy
    try {
        return Invoke-WebRequest @parameters
    }
    catch {
        $message = $_.Exception.Message
        if ($message -match 'certificate|trust relationship|SSL/TLS|secure channel') {
            throw "TLS certificate validation failed while downloading $($Uri.AbsoluteUri). The installer will not bypass certificate checks. Configure the corporate root certificate or HTTPS proxy, then rerun. Original error: $message"
        }
        throw "Download failed for $($Uri.AbsoluteUri). Check the network, proxy, and HTTPS proxy settings. Original error: $message"
    }
}

function Save-File([Uri] $Uri, [string] $Destination) {
    $parameters = New-WebRequestParam $Uri $script:RequestProxy
    $parameters.OutFile = $Destination
    try {
        Invoke-WebRequest @parameters
    }
    catch {
        $message = $_.Exception.Message
        if ($message -match 'certificate|trust relationship|SSL/TLS|secure channel') {
            throw "TLS certificate validation failed while downloading $($Uri.AbsoluteUri). The installer will not bypass certificate checks. Configure the corporate root certificate or HTTPS proxy, then rerun. Original error: $message"
        }
        throw "Download failed for $($Uri.AbsoluteUri). Check the network, proxy, and HTTPS proxy settings. Original error: $message"
    }
}

function Get-LatestRelease {
    $apiUri = [Uri] "https://api.github.com/repos/$Repo/releases/latest"
    $response = Invoke-InstallerWebRequest $apiUri
    try {
        return $response.Content | ConvertFrom-Json
    }
    catch {
        throw "GitHub returned an invalid release response: $($_.Exception.Message)"
    }
}

function Get-ReleaseChecksum($Release, [string] $AssetName) {
    $assetNames = @(
        "$AssetName.sha256",
        'SHA256SUMS',
        'SHA256SUMS.txt',
        'checksums.txt'
    )
    foreach ($name in $assetNames) {
        $asset = $Release.assets | Where-Object { $_.name -eq $name } | Select-Object -First 1
        if (-not $asset) {
            continue
        }
        $response = Invoke-InstallerWebRequest ([Uri] $asset.browser_download_url)
        $match = [regex]::Match($response.Content, "(?im)^\\s*([a-f0-9]{64})\\s+(?:\\*|\\.)?($([regex]::Escape($AssetName)))\\s*$")
        if ($match.Success) {
            return $match.Groups[1].Value.ToLowerInvariant()
        }
        if ($name -eq "$AssetName.sha256") {
            $bare = [regex]::Match($response.Content, '(?i)^[\s]*([a-f0-9]{64})')
            if ($bare.Success) {
                return $bare.Groups[1].Value.ToLowerInvariant()
            }
        }
    }
    return $null
}

function Install-Binary([string] $Folder) {
    New-Item -ItemType Directory -Force -Path $Folder | Out-Null
    $destination = Join-Path $Folder 'llm-hub.exe'
    $source = $BinaryPath
    $temporary = $null

    if ($SkipDownload) {
        if (-not $source) {
            $command = Get-Command llm-hub -ErrorAction SilentlyContinue
            if (-not $command) {
                Stop-Install '-SkipDownload needs -BinaryPath or an existing llm-hub on PATH.'
            }
            $source = $command.Source
        }
        $source = [IO.Path]::GetFullPath($source)
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            Stop-Install "Binary path does not exist: $source"
        }
        if ([IO.Path]::GetFullPath($destination) -ne $source) {
            Copy-Item -LiteralPath $source -Destination $destination -Force
        }
        Write-Ok "installed local binary from $source"
    }
    else {
        $release = Get-LatestRelease
        $asset = $release.assets | Where-Object { $_.name -eq $ReleaseAsset } | Select-Object -First 1
        if (-not $asset) {
            Stop-Install "Latest release $($release.tag_name) does not publish $ReleaseAsset."
        }
        $temporary = Join-Path ([IO.Path]::GetTempPath()) ("llm-hub-{0}.exe" -f [Guid]::NewGuid().ToString('N'))
        Write-Host "  downloading $($asset.browser_download_url)"
        Save-File ([Uri] $asset.browser_download_url) $temporary
        $expected = Get-ReleaseChecksum $release $ReleaseAsset
        if ($expected) {
            $actual = (Get-FileHash -LiteralPath $temporary -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $expected) {
                throw "Checksum mismatch for $ReleaseAsset. Expected $expected, got $actual."
            }
            Write-Ok "SHA256 checksum verified"
        }
        else {
            Write-Host "  note: release $($release.tag_name) publishes no checksum for $ReleaseAsset"
        }
        Move-Item -LiteralPath $temporary -Destination $destination -Force
        Write-Ok "installed latest release $($release.tag_name)"
        $temporary = $null
    }

    if ($temporary -and (Test-Path -LiteralPath $temporary)) {
        Remove-Item -LiteralPath $temporary -Force
    }
    return $destination
}

function Set-ManagedEnv([string] $File, [string] $Key, [string] $Value, [bool] $ReplaceValue) {
    $lines = if (Test-Path -LiteralPath $File) { @(Get-Content -LiteralPath $File) } else { @() }
    $pattern = "^$([regex]::Escape($Key))="
    $hasValue = $lines | Where-Object { $_ -match $pattern } | Select-Object -First 1
    if ($hasValue -and -not $ReplaceValue) {
        Write-Ok "$Key already set (use -ForceEnv to replace)"
        return
    }
    $remaining = @($lines | Where-Object { $_ -notmatch $pattern })
    $remaining += "$Key=$Value"
    [IO.File]::WriteAllLines($File, [string[]] $remaining, (New-Object Text.UTF8Encoding($false)))
    if ($hasValue) {
        Write-Ok "$Key replaced"
    }
    else {
        Write-Todo "added $Key"
    }
}

function Invoke-External([string] $FilePath, [string[]] $Arguments) {
    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$FilePath failed with exit code $LASTEXITCODE."
    }
}

function Set-Copilot([string] $SettingsDir, [string] $Executable, [bool] $UseDeviceLogin, [bool] $AvoidGhLogin, [bool] $AvoidInstall) {
    if ($Profile -notmatch '^[a-z0-9-]+$') {
        Stop-Install '-Profile may contain only a-z, 0-9, and a hyphen.'
    }
    $prefix = 'LLM_HUB_' + $Profile.Replace('-', '_').ToUpperInvariant()

    Write-Step 'Copilot 1/4 GitHub CLI (gh)'
    $ghCommand = Get-Command gh -ErrorAction SilentlyContinue
    if (-not $ghCommand) {
        if ($AvoidInstall) {
            Stop-Install 'gh is missing and -SkipInstall is set.'
        }
        if (Get-Command winget -ErrorAction SilentlyContinue) {
            Invoke-External (Get-Command winget).Source @('install', '--id', 'GitHub.cli', '--exact', '--silent', '--accept-package-agreements', '--accept-source-agreements')
            $ghCommand = Get-Command gh -ErrorAction SilentlyContinue
        }
        if (-not $ghCommand) {
            Stop-Install 'Install GitHub CLI from https://cli.github.com, then rerun with -Copilot.'
        }
    }
    $gh = $ghCommand.Source
    Write-Ok "gh at $gh"

    Write-Step 'Copilot 2/4 profile settings'
    Set-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_BASE_URL" 'https://api.githubcopilot.com' $script:ReplaceManagedEnv
    Set-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_DISPLAY_NAME" 'GitHub Copilot' $script:ReplaceManagedEnv
    Set-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_AUTH" $AuthFlow $script:ReplaceManagedEnv
    Set-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_GH_PATH" $gh $script:ReplaceManagedEnv
    if ($UseDeviceLogin) {
        Set-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_GITHUB_TOKEN_SOURCE" 'login' $script:ReplaceManagedEnv
    }
    else {
        Set-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_GITHUB_TOKEN_SOURCE" 'auto' $script:ReplaceManagedEnv
    }

    Push-Location $SettingsDir
    try {
        Write-Step 'Copilot 3/4 GitHub login'
        if ($UseDeviceLogin) {
            Invoke-External $Executable @('copilot', 'login', '--profile', $Profile)
            Write-Ok "device login stored for profile $Profile"
        }
        else {
            & $gh auth status -h github.com *> $null
            if ($LASTEXITCODE -eq 0) {
                Write-Ok 'gh is logged in to github.com'
            }
            elseif ($AvoidGhLogin) {
                Stop-Install 'gh is not logged in and -SkipGhLogin is set. Run: gh auth login -h github.com -s read:user -p https -w'
            }
            else {
                Invoke-External $gh @('auth', 'login', '-h', 'github.com', '-s', 'read:user', '-p', 'https', '-w')
            }
        }

        Write-Step 'Copilot 4/4 GitHub token check'
        if (-not $UseDeviceLogin) {
            $token = (& $gh auth token -h github.com 2>$null) -join ''
            if (-not $token) {
                Stop-Install 'gh gives no token. Run: gh auth login -h github.com -s read:user -p https -w'
            }
            $user = Invoke-RestMethod -Uri 'https://api.github.com/user' -Headers @{ Authorization = "Bearer $token"; Accept = 'application/vnd.github+json' } -TimeoutSec 15
            if (-not $user.login) {
                Stop-Install 'GitHub rejected the gh token (api.github.com/user). Run gh auth login again.'
            }
            Write-Ok "GitHub user: $($user.login)"
        }
        else {
            Write-Ok 'device login mode: token checked when llm-hub starts'
        }
    }
    finally {
        Pop-Location
    }
}

function Test-Health {
    $deadline = [DateTime]::UtcNow.AddSeconds(60)
    while ([DateTime]::UtcNow -lt $deadline) {
        try {
            $response = Invoke-WebRequest -Uri $HealthUrl -UseBasicParsing -TimeoutSec 2
            if ($response.StatusCode -eq 200) {
                return
            }
        }
        catch {
        }
        Start-Sleep -Milliseconds 500
    }
    Stop-Install "llm-hub did not answer $HealthUrl within 60 seconds. Check $SettingsDir\logs\llm-hub.log."
}

function Write-TailscaleHelp {
    $tailscale = Get-Command tailscale -ErrorAction SilentlyContinue
    if (-not $tailscale) {
        return
    }
    $tailscaleIp = (& $tailscale.Source ip -4 2>$null | Select-Object -First 1).Trim()
    if (-not $tailscaleIp) {
        Write-Host '  note: tailscale is installed but did not report an IPv4 address'
        return
    }
    Write-Host "  Tailscale IP: $tailscaleIp"
    Write-Host "  Peer command (when the peer feature is installed): llm-hub peer add <name> http://${tailscaleIp}:8888"
    Write-Host '  Allow Tailscale inbound 8888 in an elevated PowerShell only:'
    Write-Host '  New-NetFirewallRule -DisplayName "llm-hub Tailscale" -Direction Inbound -Action Allow -Protocol TCP -LocalPort 8888 -RemoteAddress 100.64.0.0/10'
}

$resolvedInstallDir = Resolve-InstallDir $InstallDir
$resolvedSettingsDir = Resolve-SettingsDir
$resolvedBinary = Join-Path $resolvedInstallDir 'llm-hub.exe'
$script:RequestProxy = if ($Proxy) { $Proxy } else { $null }
$script:ReplaceManagedEnv = [bool] $ForceEnv

if ($Purge -and -not $Uninstall) {
    Stop-Install '-Purge requires -Uninstall.'
}

if ($Uninstall) {
    Write-Step 'background service'
    if (Test-Path -LiteralPath $resolvedBinary) {
        & $resolvedBinary service uninstall
        if ($LASTEXITCODE -ne 0) {
            Write-Host '  note: llm-hub service uninstall reported an error; continuing with file cleanup'
        }
    }
    else {
        $uninstallCommand = Get-Command llm-hub -ErrorAction SilentlyContinue
        if ($uninstallCommand) {
            & $uninstallCommand.Source service uninstall
            if ($LASTEXITCODE -ne 0) {
                Write-Host '  note: llm-hub service uninstall reported an error; continuing with file cleanup'
            }
        }
        else {
            Write-Ok 'llm-hub is not installed; no service command was run'
        }
    }

    Write-Step 'installed files'
    Remove-UserPath $resolvedInstallDir
    if (Test-Path -LiteralPath $resolvedBinary) {
        Remove-Item -LiteralPath $resolvedBinary -Force
        Write-Ok "removed $resolvedBinary"
    }
    else {
        Write-Ok "$resolvedBinary is already absent"
    }
    if ($Purge -and (Test-Path -LiteralPath $resolvedSettingsDir)) {
        Remove-Item -LiteralPath $resolvedSettingsDir -Recurse -Force
        Write-Ok "removed $resolvedSettingsDir"
    }
    else {
        Write-Ok "kept settings at $resolvedSettingsDir"
    }
    Write-Host "`nUninstall complete."
    return
}

$runningOnWindows = $env:OS -eq 'Windows_NT'
if (-not $runningOnWindows) {
    Write-Host 'note: running outside Windows. Binary and service operations may not work.'
}

Write-Step 'llm-hub binary'
if ($SkipInstall -and -not $BinaryPath -and -not $SkipDownload) {
    $existing = Get-Command llm-hub -ErrorAction SilentlyContinue
    if (-not $existing) {
        Stop-Install 'llm-hub is missing and -SkipInstall is set.'
    }
    $resolvedBinary = $existing.Source
    Write-Ok "llm-hub at $resolvedBinary (skipped update)"
}
else {
    if ($BinaryPath -or $SkipDownload) {
        $SkipDownload = $true
    }
    $resolvedBinary = Install-Binary $resolvedInstallDir
    Add-UserPath $resolvedInstallDir
    $resolvedBinary = Join-Path $resolvedInstallDir 'llm-hub.exe'
}

Write-Step 'settings folder and .env'
New-Item -ItemType Directory -Force -Path $resolvedSettingsDir | Out-Null
$envFile = Join-Path $resolvedSettingsDir '.env'
if (-not (Test-Path -LiteralPath $envFile)) {
    [IO.File]::WriteAllText($envFile, '', (New-Object Text.UTF8Encoding($false)))
}
Set-ManagedEnv $envFile 'LLM_HUB_PERSISTENT' 'true' $script:ReplaceManagedEnv
Write-Ok ".env at $envFile"

if ($Copilot) {
    Set-Copilot $resolvedSettingsDir $resolvedBinary ([bool] $DeviceLogin) ([bool] $SkipGhLogin) ([bool] $SkipInstall)
}

Write-Step 'background service'
if ($NoService) {
    Write-Ok 'skipped (-NoService)'
}
else {
    Push-Location $resolvedSettingsDir
    try {
        Invoke-External $resolvedBinary @('service', 'install')
    }
    finally {
        Pop-Location
    }
    Write-Ok 'background service installed and running'
    Test-Health
}

Write-Host "`nDone."
$version = (& $resolvedBinary --version 2>$null | Select-Object -First 1)
if (-not $version) {
    $version = $resolvedBinary
}
Write-Host "  Version: $version"
Write-Host "  URL: $HealthUrl"
Write-Host "  Logs: $(Join-Path $resolvedSettingsDir 'logs\llm-hub.log')"
if ($Copilot) {
    Write-Host "  Start Claude Code on Copilot: cd `"$resolvedSettingsDir`"; llm-hub claude $Profile/auto"
}
Write-TailscaleHelp
