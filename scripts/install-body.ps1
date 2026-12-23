function Install-LlmHub {
    [CmdletBinding()]
    param(
        [switch] $Copilot,
        [string] $Dir,
        [Alias('Profile')]
        [string] $CopilotProfile = 'copilot',
        [ValidateSet('github-copilot', 'github-copilot-vscode')]
        [string] $AuthFlow = 'github-copilot',
        [switch] $DeviceLogin,
        [switch] $SkipGhLogin,
        [switch] $NoService,
        [switch] $ServiceSystem,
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

function Write-InstallerMessage([string] $Message) {
    Write-Information $Message -InformationAction Continue
}

function Write-Step([string] $Message) {
    Write-InstallerMessage "`n== $Message"
}

function Write-Ok([string] $Message) {
    Write-InstallerMessage "  ok: $Message"
}

function Write-Todo([string] $Message) {
    Write-InstallerMessage "  do: $Message"
}

function Assert-InstallFailure([string] $Message) {
    throw $Message
}

function Get-UserHome {
    if ($HOME) {
        return $HOME
    }
    if ($env:USERPROFILE) {
        return $env:USERPROFILE
    }
    Assert-InstallFailure 'HOME and USERPROFILE are not set.'
}

function Resolve-InstallDir([string] $RequestedInstallDir) {
    if ($RequestedInstallDir) {
        return [IO.Path]::GetFullPath($RequestedInstallDir)
    }
    if ($env:LLM_HUB_INSTALL_DIR) {
        return [IO.Path]::GetFullPath($env:LLM_HUB_INSTALL_DIR)
    }
    if (-not $env:LOCALAPPDATA) {
        Assert-InstallFailure 'LOCALAPPDATA is not set.'
    }
    return Join-Path $env:LOCALAPPDATA 'llm-hub\bin'
}

function Resolve-SettingsDir([string] $RequestedSettingsDir) {
    if ($RequestedSettingsDir) {
        return [IO.Path]::GetFullPath($RequestedSettingsDir)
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

function Clear-UserPath([string] $Folder) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $kept = @(Split-PathEntry $userPath | Where-Object { -not (Test-PathEntryEqual $_ $Folder) })
    [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')

    $sessionKept = @(Split-PathEntry $env:Path | Where-Object { -not (Test-PathEntryEqual $_ $Folder) })
    $env:Path = $sessionKept -join ';'
    Write-Ok "removed $Folder from the USER PATH"
}

function Build-WebRequestParam([Uri] $Uri, [Uri] $RequestProxy) {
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
    $parameters = Build-WebRequestParam $Uri $script:RequestProxy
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
    $parameters = Build-WebRequestParam $Uri $script:RequestProxy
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

function Get-StableAssetRelease($Releases, [string] $AssetName) {
    $best = $null
    $bestVersion = $null
    foreach ($release in @($Releases)) {
        if (-not $release -or $release.draft -ne $false -or $release.prerelease -ne $false) { continue }
        $text = ([string] $release.tag_name) -replace '^v', ''
        if ($text -notmatch '^\d+\.\d+\.\d+$') { continue }
        $asset = @($release.assets) | Where-Object { $_.name -eq $AssetName -and $_.state -eq 'uploaded' -and $_.size -gt 0 -and $_.browser_download_url } | Select-Object -First 1
        if (-not $asset) { continue }
        $version = [Version] $text
        if (-not $bestVersion -or $version -gt $bestVersion) {
            $best = $release
            $bestVersion = $version
        }
    }
    return $best
}

function Read-ReleaseJson($Response) {
    try {
        return $Response.Content | ConvertFrom-Json
    }
    catch {
        throw "GitHub returned an invalid release response: $($_.Exception.Message)"
    }
}

# Fast path: releases/latest. When Latest has no usable asset, scan the release list (paged).
function Get-LatestRelease([string] $AssetName) {
    $base = "https://api.github.com/repos/$Repo/releases"
    $latestError = $null
    try {
        $found = Get-StableAssetRelease (Read-ReleaseJson (Invoke-InstallerWebRequest ([Uri] "$base/latest"))) $AssetName
        if ($found) { return $found }
    }
    catch {
        $latestError = $_.Exception.Message
    }
    Write-InstallerMessage "  latest release has no usable $AssetName, scanning all releases"
    $all = @()
    for ($page = 1; $page -le 10; $page++) {
        try {
            $items = @(Read-ReleaseJson (Invoke-InstallerWebRequest ([Uri] "${base}?per_page=100&page=$page")))
        }
        catch {
            if ($page -eq 1) {
                if ($latestError) { throw $latestError }
                throw
            }
            break
        }
        if ($items.Count -eq 0) { break }
        $all += $items
    }
    return Get-StableAssetRelease $all $AssetName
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

function Move-RunningBinaryAside([string] $Destination) {
    if (-not (Test-Path -LiteralPath $Destination)) {
        return
    }
    $previous = Join-Path (Split-Path $Destination -Parent) 'llm-hub.old.exe'
    Move-Item -LiteralPath $Destination -Destination $previous -Force
    Write-InstallerMessage "  previous binary kept at $previous"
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
                Assert-InstallFailure '-SkipDownload needs -BinaryPath or an existing llm-hub on PATH.'
            }
            $source = $command.Source
        }
        $source = [IO.Path]::GetFullPath($source)
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            Assert-InstallFailure "Binary path does not exist: $source"
        }
        if ([IO.Path]::GetFullPath($destination) -ne $source) {
            Move-RunningBinaryAside $destination
            Copy-Item -LiteralPath $source -Destination $destination -Force
        }
        Write-Ok "installed local binary from $source"
    }
    else {
        $release = Get-LatestRelease $ReleaseAsset
        if (-not $release) {
            Assert-InstallFailure "No stable release publishes a nonempty $ReleaseAsset."
        }
        $asset = $release.assets | Where-Object { $_.name -eq $ReleaseAsset } | Select-Object -First 1
        $temporary = Join-Path ([IO.Path]::GetTempPath()) ("llm-hub-{0}.exe" -f [Guid]::NewGuid().ToString('N'))
        Write-InstallerMessage "  downloading $($asset.browser_download_url)"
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
            Write-InstallerMessage "  note: release $($release.tag_name) publishes no checksum for $ReleaseAsset"
        }
        Move-RunningBinaryAside $destination
        Move-Item -LiteralPath $temporary -Destination $destination -Force
        Write-Ok "installed latest release $($release.tag_name)"
        $temporary = $null
    }

    if ($temporary -and (Test-Path -LiteralPath $temporary)) {
        Remove-Item -LiteralPath $temporary -Force
    }
    return $destination
}

function Write-ManagedEnv([string] $File, [string] $Key, [string] $Value, [bool] $ReplaceValue) {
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

function Initialize-Copilot([string] $SettingsDir, [string] $Executable, [string] $RequestedAuthFlow, [bool] $UseDeviceLogin, [bool] $AvoidGhLogin, [bool] $AvoidInstall) {
    if ($CopilotProfile -notmatch '^[a-z0-9-]+$') {
        Assert-InstallFailure '-Profile may contain only a-z, 0-9, and a hyphen.'
    }
    $prefix = 'LLM_HUB_' + $CopilotProfile.Replace('-', '_').ToUpperInvariant()

    Write-Step 'Copilot 1/4 GitHub CLI (gh)'
    $ghCommand = Get-Command gh -ErrorAction SilentlyContinue
    if (-not $ghCommand) {
        if ($AvoidInstall) {
            Assert-InstallFailure 'gh is missing and -SkipInstall is set.'
        }
        if (Get-Command winget -ErrorAction SilentlyContinue) {
            Invoke-External (Get-Command winget).Source @('install', '--id', 'GitHub.cli', '--exact', '--silent', '--accept-package-agreements', '--accept-source-agreements')
            $ghCommand = Get-Command gh -ErrorAction SilentlyContinue
        }
        if (-not $ghCommand) {
            Assert-InstallFailure 'Install GitHub CLI from https://cli.github.com, then rerun with -Copilot.'
        }
    }
    $gh = $ghCommand.Source
    Write-Ok "gh at $gh"

    Write-Step 'Copilot 2/4 profile settings'
    Write-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_BASE_URL" 'https://api.githubcopilot.com' $script:ReplaceManagedEnv
    Write-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_DISPLAY_NAME" 'GitHub Copilot' $script:ReplaceManagedEnv
    Write-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_AUTH" $RequestedAuthFlow $script:ReplaceManagedEnv
    Write-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_GH_PATH" $gh $script:ReplaceManagedEnv
    if ($UseDeviceLogin) {
        Write-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_GITHUB_TOKEN_SOURCE" 'login' $script:ReplaceManagedEnv
    }
    else {
        Write-ManagedEnv (Join-Path $SettingsDir '.env') "${prefix}_GITHUB_TOKEN_SOURCE" 'auto' $script:ReplaceManagedEnv
    }

    Push-Location $SettingsDir
    try {
        Write-Step 'Copilot 3/4 GitHub login'
        if ($UseDeviceLogin) {
            Invoke-External $Executable @('copilot', 'login', '--profile', $CopilotProfile)
            Write-Ok "device login stored for profile $CopilotProfile"
        }
        else {
            & $gh auth status -h github.com *> $null
            if ($LASTEXITCODE -eq 0) {
                Write-Ok 'gh is logged in to github.com'
            }
            elseif ($AvoidGhLogin) {
                Assert-InstallFailure 'gh is not logged in and -SkipGhLogin is set. Run: gh auth login -h github.com -s read:user -p https -w'
            }
            else {
                Invoke-External $gh @('auth', 'login', '-h', 'github.com', '-s', 'read:user', '-p', 'https', '-w')
            }
        }

        Write-Step 'Copilot 4/4 GitHub token check'
        if (-not $UseDeviceLogin) {
            $token = (& $gh auth token -h github.com 2>$null) -join ''
            if (-not $token) {
                Assert-InstallFailure 'gh gives no token. Run: gh auth login -h github.com -s read:user -p https -w'
            }
            $user = Invoke-RestMethod -Uri 'https://api.github.com/user' -Headers @{ Authorization = "Bearer $token"; Accept = 'application/vnd.github+json' } -TimeoutSec 15
            if (-not $user.login) {
                Assert-InstallFailure 'GitHub rejected the gh token (api.github.com/user). Run gh auth login again.'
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

function Test-Health([string] $SettingsFolder) {
    $deadline = [DateTime]::UtcNow.AddSeconds(60)
    while ([DateTime]::UtcNow -lt $deadline) {
        try {
            $response = Invoke-WebRequest -Uri $HealthUrl -UseBasicParsing -TimeoutSec 2
            if ($response.StatusCode -eq 200) {
                return
            }
        }
        catch {
            Write-Verbose "Health probe failed: $($_.Exception.Message)"
        }
        Start-Sleep -Milliseconds 500
    }
    Assert-InstallFailure "llm-hub did not answer $HealthUrl within 60 seconds. Check $(Join-Path $SettingsFolder 'logs\llm-hub.log')."
}

function Write-TailscaleHelp {
    $tailscale = Get-Command tailscale -ErrorAction SilentlyContinue
    if (-not $tailscale) {
        return
    }
    $tailscaleIp = (& $tailscale.Source ip -4 2>$null | Select-Object -First 1).Trim()
    if (-not $tailscaleIp) {
        Write-InstallerMessage '  note: tailscale is installed but did not report an IPv4 address'
        return
    }
    Write-InstallerMessage "  Tailscale IP: $tailscaleIp"
    Write-InstallerMessage "  Peer command (when the peer feature is installed): llm-hub peer add <name> http://${tailscaleIp}:8888"
    Write-InstallerMessage '  Allow Tailscale inbound 8888 in an elevated PowerShell only:'
    Write-InstallerMessage '  New-NetFirewallRule -DisplayName "llm-hub Tailscale" -Direction Inbound -Action Allow -Protocol TCP -LocalPort 8888 -RemoteAddress 100.64.0.0/10'
}

$resolvedInstallDir = Resolve-InstallDir $InstallDir
$resolvedSettingsDir = Resolve-SettingsDir $Dir
$resolvedBinary = Join-Path $resolvedInstallDir 'llm-hub.exe'
$script:RequestProxy = if ($Proxy) { $Proxy } else { $null }
$script:ReplaceManagedEnv = [bool] $ForceEnv

if ($Purge -and -not $Uninstall) {
    Assert-InstallFailure '-Purge requires -Uninstall.'
}

if ($Uninstall) {
    Write-Step 'background service'
    if (Test-Path -LiteralPath $resolvedBinary) {
        & $resolvedBinary service uninstall
        if ($LASTEXITCODE -ne 0) {
            Write-InstallerMessage '  note: llm-hub service uninstall reported an error; continuing with file cleanup'
        }
    }
    else {
        $uninstallCommand = Get-Command llm-hub -ErrorAction SilentlyContinue
        if ($uninstallCommand) {
            & $uninstallCommand.Source service uninstall
            if ($LASTEXITCODE -ne 0) {
                Write-InstallerMessage '  note: llm-hub service uninstall reported an error; continuing with file cleanup'
            }
        }
        else {
            Write-Ok 'llm-hub binary not found; removing any leftover service, scheduled task and launcher files'
            & sc.exe stop llm-hub 2>$null | Out-Null
            & sc.exe delete llm-hub 2>$null | Out-Null
            & schtasks.exe /End /TN llm-hub 2>$null | Out-Null
            & schtasks.exe /Delete /TN llm-hub /F 2>$null | Out-Null
            if ($env:LOCALAPPDATA) {
                $launcherFolder = Join-Path $env:LOCALAPPDATA 'llm-hub'
                foreach ($launcherFile in @('llm-hub-service.cmd', 'llm-hub-service.xml')) {
                    $launcherPath = Join-Path $launcherFolder $launcherFile
                    if (Test-Path -LiteralPath $launcherPath) {
                        Remove-Item -LiteralPath $launcherPath -Force
                    }
                }
            }
        }
    }

    Write-Step 'installed files'
    Clear-UserPath $resolvedInstallDir
    if (Test-Path -LiteralPath $resolvedBinary) {
        try {
            Remove-Item -LiteralPath $resolvedBinary -Force
        }
        catch {
            Move-RunningBinaryAside $resolvedBinary
            Write-InstallerMessage '  binary was running; previous binary kept as llm-hub.old.exe'
        }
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
    Write-InstallerMessage "`nUninstall complete."
    return
}

$runningOnWindows = $env:OS -eq 'Windows_NT'
if (-not $runningOnWindows) {
    Write-InstallerMessage 'note: running outside Windows. Binary and service operations may not work.'
}

Write-Step 'llm-hub binary'
if ($SkipInstall -and -not $BinaryPath -and -not $SkipDownload) {
    $existing = Get-Command llm-hub -ErrorAction SilentlyContinue
    if (-not $existing) {
        Assert-InstallFailure 'llm-hub is missing and -SkipInstall is set.'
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
Write-ManagedEnv $envFile 'LLM_HUB_PERSISTENT' 'true' $script:ReplaceManagedEnv
Write-Ok ".env at $envFile"

if ($Copilot) {
    Initialize-Copilot $resolvedSettingsDir $resolvedBinary $AuthFlow ([bool] $DeviceLogin) ([bool] $SkipGhLogin) ([bool] $SkipInstall)
}

$serviceSettingsDir = $resolvedSettingsDir
Write-Step 'background service'
if ($NoService) {
    Write-Ok 'skipped (-NoService)'
}
else {
    Push-Location $resolvedSettingsDir
    try {
        $serviceArgs = @('service', 'install', '--elevate')
        if ($ServiceSystem) {
            $serviceArgs += '--system'
        }
        else {
            Write-InstallerMessage '  llm-hub service install runs the service as you and asks for your Windows password (hidden input, or set LLM_HUB_SERVICE_PASSWORD). Use -ServiceSystem to run as LocalSystem instead.'
        }
        Invoke-External $resolvedBinary $serviceArgs
    }
    finally {
        Pop-Location
    }
    Test-Health $serviceSettingsDir
    Write-Ok 'background service installed and running (health check passed)'
}

Write-InstallerMessage "`nDone."
$version = (& $resolvedBinary --version 2>$null | Select-Object -First 1)
if (-not $version) {
    $version = $resolvedBinary
}
Write-InstallerMessage "  Version: $version"
Write-InstallerMessage "  URL: $HealthUrl"
Write-InstallerMessage "  Logs: $(Join-Path $serviceSettingsDir 'logs\llm-hub.log')"
if ($Copilot) {
    Write-InstallerMessage "  Start Claude Code on Copilot: cd `"$resolvedSettingsDir`"; llm-hub claude $CopilotProfile/auto"
}
Write-TailscaleHelp
}

function Convert-InstallerArgument([string[]] $Values) {
    $switches = @('Copilot', 'DeviceLogin', 'SkipGhLogin', 'NoService', 'ServiceSystem', 'ForceEnv', 'SkipInstall', 'SkipDownload', 'Uninstall', 'Purge')
    $parameters = @{}
    for ($index = 0; $index -lt $values.Count; $index++) {
        $name = $values[$index]
        if (-not $name.StartsWith('-')) {
            throw "Installer arguments contain an unexpected value '$name'."
        }
        $key = $name.Substring(1)
        $key = if ($key -ieq 'Profile') { 'CopilotProfile' } else { $key }
        if ($switches -contains $key) {
            $parameters[$key] = $true
            continue
        }
        $valueParameters = @('Dir', 'CopilotProfile', 'AuthFlow', 'BinaryPath', 'InstallDir', 'Proxy')
        if ($valueParameters -contains $key -and $index + 1 -lt $values.Count -and -not $values[$index + 1].StartsWith('-')) {
            $index++
            $parameters[$key] = $values[$index]
            continue
        }
        throw "Installer arguments contain invalid option '$name'."
    }
    return $parameters
}

function Convert-InstallerEnvironmentArgument([string] $Text) {
    $tokens = $null
    $parseErrors = $null
    [System.Management.Automation.Language.Parser]::ParseInput($Text, [ref] $tokens, [ref] $parseErrors) | Out-Null
    if ($parseErrors.Count -ne 0) {
        throw "LLM_HUB_INSTALL_ARGS is invalid: $($parseErrors -join '; ')"
    }
    $values = @($tokens | Where-Object { $_.Kind -notin @('EndOfInput', 'NewLine') } | ForEach-Object {
        $value = $_.Extent.Text
        if ($value.Length -ge 2 -and (($value[0] -eq "'" -and $value[$value.Length - 1] -eq "'") -or ($value[0] -eq '"' -and $value[$value.Length - 1] -eq '"'))) {
            $value.Substring(1, $value.Length - 2)
        }
        else {
            $value
        }
    })
    return Convert-InstallerArgument $values
}

$parameters = if (@($args).Count -gt 0) {
    Convert-InstallerArgument ([string[]] $args)
}
elseif ($env:LLM_HUB_INSTALL_ARGS) {
    Convert-InstallerEnvironmentArgument $env:LLM_HUB_INSTALL_ARGS
}
else {
    @{}
}
Install-LlmHub @parameters
