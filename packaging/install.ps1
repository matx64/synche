param([string]$Binary, [switch]$Uninstall)

function Stop-Synche($BinPath) {
    Get-Process synche -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $BinPath } |
        ForEach-Object { Stop-Process -Id $_.Id -Force; $_.WaitForExit() }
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
    if (-not $url) { $url = 'https://github.com/matx64/synche/releases/latest/download' }
    $archive = 'synche-windows-x86_64.zip'
    $zip = Join-Path $Dir $archive
    Write-Host "Downloading $archive"
    Invoke-WebRequest -UseBasicParsing "$url/$archive" -OutFile $zip
    Invoke-WebRequest -UseBasicParsing "$url/$archive.sha256" -OutFile "$zip.sha256"
    $expected = ((Get-Content "$zip.sha256" -Raw).Trim() -split '\s+')[0]
    if ((Get-FileHash $zip -Algorithm SHA256).Hash -ne $expected) {
        throw "checksum mismatch for $archive"
    }
    Expand-Archive $zip -DestinationPath $Dir
    (Get-ChildItem $Dir -Recurse -Filter synche.exe | Select-Object -First 1).FullName
}

function Install-Synche($Binary) {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $temp = Join-Path ([IO.Path]::GetTempPath()) "synche-install-$PID"
    New-Item -ItemType Directory -Force $temp | Out-Null
    try {
        if (-not $Binary) { $Binary = Get-Release $temp }
        $version = & $Binary --version
        if ($LASTEXITCODE -ne 0) { throw "$Binary does not run on this system" }
        $updating = Test-Path $binPath
        Stop-Synche $binPath
        New-Item -ItemType Directory -Force $binDir | Out-Null
        Copy-Item $Binary $binPath -Force
    } finally {
        Remove-Item $temp -Recurse -Force -ErrorAction SilentlyContinue
    }

    Set-UserPath $binDir $true
    if (($env:Path -split ';') -notcontains $binDir) { $env:Path += ";$binDir" }

    $launch = "`"$env:SystemRoot\System32\conhost.exe`" --headless `"$binPath`""
    Set-ItemProperty $runKey -Name Synche -Value $launch
    Start-Process "$env:SystemRoot\System32\conhost.exe" -ArgumentList '--headless', "`"$binPath`""

    Write-Host ""
    Write-Host "$version installed."
    Write-Host "  binary:   $binPath"
    Write-Host "  startup:  runs in the background, starts at sign-in"
    Write-Host "  logs:     $env:APPDATA\synche\logs"
    Write-Host "  web GUI:  http://127.0.0.1:42880"
    Write-Host ""
    Write-Host "If Windows Firewall asks, allow Synche on private networks."

    if (-not $updating -and [Environment]::UserInteractive -and -not $env:CI) {
        Write-Host "Opening the web GUI, signed in."
        for ($try = 0; $try -lt 15; $try++) {
            Start-Sleep -Seconds 1
            $open = Start-Process $binPath -ArgumentList 'open' -NoNewWindow -Wait -PassThru
            if ($open.ExitCode -eq 0) { return }
        }
    }
    Write-Host "Sign in to the web GUI:  synche open"
}

function Uninstall-Synche {
    $ErrorActionPreference = 'Stop'
    Stop-Synche $binPath
    Remove-ItemProperty $runKey -Name Synche -ErrorAction SilentlyContinue
    Set-UserPath $binDir $false
    if (Test-Path $binPath) { Remove-Item $binPath -Force }
    if ((Test-Path $binDir) -and -not (Get-ChildItem $binDir -Force)) { Remove-Item $binDir }
    Write-Host "Synche and its startup entry removed."
    Write-Host "Kept: config, data and logs in $env:APPDATA\synche, and your synced folders."
}

$binDir = Join-Path $env:LOCALAPPDATA 'Programs\Synche'
$binPath = Join-Path $binDir 'synche.exe'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

if ($Uninstall) { Uninstall-Synche } else { Install-Synche $Binary }
