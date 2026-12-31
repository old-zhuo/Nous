# Run only on a disposable Windows runner, never over a user's installation.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:GITHUB_ACTIONS -ne 'true') {
    throw 'Requires a disposable GitHub-hosted runner'
}
$version = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).packages[0].version
$setup = Resolve-Path "target/dist/v$version/nous-windows-x64-setup.exe"
$dir = Join-Path $env:RUNNER_TEMP 'Nous installation'
$links = @('Programs','DesktopDirectory') | ForEach-Object {
    Join-Path ([Environment]::GetFolderPath($_)) 'Nous.lnk'
}
foreach ($path in @($dir) + $links) {
    if (Test-Path -LiteralPath $path) { throw "Already exists: $path" }
}
function Install-NousTestSetup([string]$Path) {
    $process = Start-Process -WindowStyle Hidden -FilePath $Path -Wait -PassThru -ArgumentList @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', '/TASKS=desktopicon,addpath', "/DIR=`"$dir`""
    )
    if ($process.ExitCode) { throw "Setup failed: $($process.ExitCode)" }
}
$cli = Join-Path $dir 'bin/nous.exe'
$env:NOUS_HOME = Join-Path $env:RUNNER_TEMP 'Nous isolated data'
Install-NousTestSetup $setup.Path
if ((& $cli --version) -cne "nous $version") { throw 'Initial CLI version mismatch' }
$session = & $cli new .
& $cli shell $session 'echo nous-reinstall-proof'
& $cli watch $session
& $cli shutdown
Start-Sleep -Seconds 2
Install-NousTestSetup $setup.Path
if ((& $cli --version) -cne "nous $version") { throw 'Installed CLI version mismatch' }
if ((Get-Item "$dir\Nous.exe").VersionInfo.ProductVersion -cne $version) { throw 'Desktop version mismatch' }
if ((& $cli show $session --json | Out-String) -notmatch 'nous-reinstall-proof') { throw 'Missing history after reinstall' }
& $cli shutdown
$parts = [Environment]::GetEnvironmentVariable('Path','User') -split ';'
if (@($parts | Where-Object { $_.Trim('"').TrimEnd('\') -ieq "$dir\bin" }).Count -ne 1) {
    throw 'Expected one PATH entry for the reinstalled CLI'
}
$hash = (Get-FileHash assets/nous.ico).Hash
$icon = Join-Path $dir "nous-$hash.ico"
if ((Get-FileHash -LiteralPath $icon).Hash -ne $hash) { throw 'Different installed artwork' }
$shell = New-Object -ComObject Shell.Application
$wsh = New-Object -ComObject WScript.Shell
foreach ($path in $links) {
    $file = Get-Item -LiteralPath $path
    $item = $shell.NameSpace($file.DirectoryName).ParseName($file.Name)
    $link = $wsh.CreateShortcut($path)
    if ($item.ExtendedProperty('System.AppUserModel.ID') -cne 'local.nous.App' -or
        $link.TargetPath -ne "$dir\Nous.exe" -or
        $link.IconLocation -ne "$icon,0") { throw "Incorrect shortcut identity or icon: $path" }
    Write-Host "Verified $path -> $($link.IconLocation)"
}

# Modified for Nous.
