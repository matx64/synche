param([string]$Binary, [switch]$Uninstall)

function Get-Installed($BinPath) {
    Get-Process synche -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $BinPath -and $_.Id -ne $cliPid }
}

function Stop-Synche($BinPath) {
    Get-Installed $BinPath |
        ForEach-Object { Stop-Process -Id $_.Id -Force; $_.WaitForExit() }
}

function Remove-Leftovers($Dir) {
    Get-ChildItem $Dir -Filter 'synche-old-*.exe' -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue
}

function Switch-Binary($New, $BinPath, $Old) {
    $replacing = Test-Path $BinPath
    if ($replacing) { Move-Item $BinPath $Old -Force }
    try {
        Move-Item $New $BinPath -Force
    } catch {
        if ($replacing) { Move-Item $Old $BinPath -Force }
        throw
    }
}

function Remove-Binary($BinPath, $Old) {
    if (-not (Test-Path $BinPath)) { return }
    Move-Item $BinPath $Old -Force
    Remove-Item $Old -Force -ErrorAction SilentlyContinue
    $temp = [IO.Path]::GetTempPath()
    if ((Test-Path $Old) -and [IO.Path]::GetPathRoot($temp) -eq [IO.Path]::GetPathRoot($Old)) {
        Move-Item $Old $temp -Force
    }
}

function Set-UserPath($BinDir, [bool]$Present) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    $current = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    $entries = @($current -split ';' | Where-Object { $_ })
    if (($entries -contains $BinDir) -ne $Present) {
        $kept = @($entries | Where-Object { $_ -ne $BinDir })
        if ($Present) { $kept += $BinDir }
        $key.SetValue('Path', ($kept -join ';'), 'ExpandString')
        [Environment]::SetEnvironmentVariable('SynchePathRefresh', $null, 'User')
    }
    $key.Close()
}

function Get-Release($Dir) {
    $url = $env:SYNCHE_DOWNLOAD_URL
    if (-not $url) {
        $release = 'latest/download'
        if ($env:SYNCHE_VERSION) { $release = "download/v$($env:SYNCHE_VERSION -replace '^v')" }
        $url = "https://github.com/matx64/synche/releases/$release"
    }
    $archive = 'synche-windows-x86_64.zip'
    $zip = Join-Path $Dir $archive
    Write-Host "Downloading $archive"
    Invoke-WebRequest -UseBasicParsing "$url/$archive" -OutFile $zip
    Invoke-WebRequest -UseBasicParsing "$url/$archive.sha256" -OutFile "$zip.sha256"
    $expected = ((Get-Content "$zip.sha256" -Raw).Trim() -split '\s+')[0]
    $sha = [Security.Cryptography.SHA256]::Create()
    $actual = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($zip))) -replace '-'
    if ($actual -ne $expected) {
        throw "checksum mismatch for $archive"
    }
    & "$env:SystemRoot\System32\tar.exe" -xf $zip -C $Dir
    if ($LASTEXITCODE -ne 0) { throw "could not extract $archive" }
    (Get-ChildItem $Dir -Recurse -Filter synche.exe | Select-Object -First 1).FullName
}

function Install-Synche($Binary) {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $temp = Join-Path ([IO.Path]::GetTempPath()) "synche-install-$PID"
    New-Item -ItemType Directory -Force $temp | Out-Null
    try {
        if ($Binary) {
            $Binary = (Resolve-Path -LiteralPath $Binary).ProviderPath
        } else {
            $Binary = Get-Release $temp
        }
        $version = & $Binary --version
        if ($LASTEXITCODE -ne 0) { throw "$Binary does not run on this system" }
        $previous = try { & $binPath --version } catch { $null }
        New-Item -ItemType Directory -Force $binDir | Out-Null
        Copy-Item -LiteralPath $Binary "$binPath.new" -Force
        $updating = [bool](Get-Installed $binPath)
        Stop-Synche $binPath
        Remove-Leftovers $binDir
        Switch-Binary "$binPath.new" $binPath $oldPath
        Remove-Item $oldPath -Force -ErrorAction SilentlyContinue
    } finally {
        Remove-Item $temp -Recurse -Force -ErrorAction SilentlyContinue
    }

    Set-UserPath $binDir $true
    if (($env:Path -split ';') -notcontains $binDir) { $env:Path += ";$binDir" }

    $launch = "`"$env:SystemRoot\System32\conhost.exe`" --headless `"$binPath`""
    if (-not (Test-Path $runKey)) { New-Item $runKey -Force | Out-Null }
    Set-ItemProperty $runKey -Name Synche -Value $launch
    Start-Process "$env:SystemRoot\System32\conhost.exe" -ArgumentList '--headless', "`"$binPath`""
    Start-Sleep -Seconds 2
    if (-not (Get-Installed $binPath)) {
        throw "Synche was installed but does not stay up; is another copy running? Logs: $env:APPDATA\synche\logs"
    }

    Write-Host ""
    if ($previous -and $previous -ne $version) {
        Write-Host "$version installed (was $($previous -replace '^synche '))."
    } else {
        Write-Host "$version installed."
    }
    Write-Host "  binary:   $binPath"
    Write-Host "  startup:  runs in the background, starts at sign-in"
    Write-Host "  logs:     $env:APPDATA\synche\logs"
    Write-Host "  web GUI:  http://127.0.0.1:42880"
    Write-Host ""
    Write-Host "If Windows Firewall asks, allow Synche on private networks."

    if (-not $updating -and [Environment]::UserInteractive -and -not $env:CI) {
        Write-Host "Opening the web GUI."
        for ($try = 0; $try -lt 15; $try++) {
            & $binPath open
            if ($LASTEXITCODE -eq 0) { return }
            Start-Sleep -Seconds 1
        }
    }
    Write-Host "Open the web GUI:  synche open"
}

function Uninstall-Synche {
    $ErrorActionPreference = 'Stop'
    Stop-Synche $binPath
    Remove-ItemProperty $runKey -Name Synche -ErrorAction SilentlyContinue
    Set-UserPath $binDir $false
    Remove-Leftovers $binDir
    Remove-Leftovers ([IO.Path]::GetTempPath())
    Remove-Binary $binPath $oldPath
    if ((Test-Path $binDir) -and -not (Get-ChildItem $binDir -Force)) { Remove-Item $binDir }
    Write-Host "Synche and its startup entry removed."
    Write-Host "Kept: config, data and logs in $env:APPDATA\synche, and your synced folders."
}

$binDir = Join-Path $env:LOCALAPPDATA 'Programs\Synche'
$binPath = Join-Path $binDir 'synche.exe'
$oldPath = Join-Path $binDir "synche-old-$PID.exe"
$cliPid = $env:SYNCHE_CLI_PID
Remove-Item Env:SYNCHE_CLI_PID, Env:SYNCHE_SCRIPT -ErrorAction SilentlyContinue
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

if ($Uninstall) { Uninstall-Synche } else { Install-Synche $Binary }
