#Requires -Version 5.1
param([ValidateSet('Run','Package','Test')][string]$Action = 'Run')
$ErrorActionPreference = 'Stop'
Push-Location (Resolve-Path "$PSScriptRoot/..").Path
try {
    . "$PSScriptRoot/toolchain.ps1"
    if (!(Get-Command cargo.exe -ErrorAction SilentlyContinue)) {
        throw 'Rust MSVC and Windows SDK are required. See README.md.'
    }
    if ($Action -eq 'Test') {
        cargo test --locked --no-fail-fast
        if ($LASTEXITCODE -ne 0) { throw 'Tests failed.' }
        return
    }
    if ($Action -eq 'Package') {
        $compiler = Get-Command ISCC.exe -ErrorAction SilentlyContinue
        if (!$compiler) {
            $compiler = @("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe","${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
            if (!$compiler) { throw 'Install Inno Setup 6 before packaging.' }
        } else { $compiler = $compiler.Source }
        cargo build --locked --release
        if ($LASTEXITCODE -ne 0) { throw 'Release build failed.' }
        & "$PSScriptRoot/package.ps1" -Iscc $compiler
        Write-Host "Packages: $PWD\target\dist"
    } else {
        cargo build --locked --bins
        if ($LASTEXITCODE -ne 0) { throw 'Build failed.' }
        Start-Process -FilePath "$PWD\target\debug\nous-desktop.exe" -WorkingDirectory $env:USERPROFILE
    }
} finally { Pop-Location }
