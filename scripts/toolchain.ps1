# A normal MSVC developer shell needs no overrides. NOUS_TOOLCHAIN
# optionally selects an unpacked Rust, Visual C++ and Windows SDK bundle.
if (!$env:NOUS_TOOLCHAIN) { return }
$root = (Resolve-Path -LiteralPath $env:NOUS_TOOLCHAIN -ErrorAction Stop).Path
function Get-NousLatestVersion([string]$Directory, [string]$File) {
    Get-ChildItem -LiteralPath $Directory -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^\d+(\.\d+){1,3}$' -and (Test-Path -LiteralPath (Join-Path $_.FullName $File)) } |
        Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1 -ExpandProperty Name
}
if (Test-Path "$root\cargo\bin\cargo.exe") {
    $env:CARGO_HOME="$root\cargo"
    $env:RUSTUP_HOME="$root\rustup"
    $env:Path="$env:CARGO_HOME\bin;$env:Path"
}
$tools = "$root\msvc\VC\Tools\MSVC"
$compiler = Get-NousLatestVersion $tools 'bin\Hostx64\x64\cl.exe'
$vc="$tools\$compiler"
$sdk="$root\sdk\c"
$v=Get-NousLatestVersion "$sdk\bin" "x64\fxc.exe"
if ($compiler -and $v) {
    $env:Path="$vc\bin\Hostx64\x64;$sdk\bin\$v\x64;$env:Path"
    $env:INCLUDE="$vc\include;$sdk\Include\$v\ucrt;$sdk\Include\$v\um;$sdk\Include\$v\shared;$sdk\Include\$v\winrt"
    $env:LIB="$vc\lib\x64;$sdk\ucrt\x64;$sdk\um\x64"
    $env:VCToolsInstallDir="$vc\"
    $env:WindowsSdkDir="$sdk\"
    $env:WindowsSDKVersion="$v\"
    $env:VSCMD_ARG_TGT_ARCH='x64'
    $env:GPUI_FXC_PATH="$sdk\bin\$v\x64\fxc.exe"
    $env:RC="$sdk\bin\$v\x64\rc.exe"
}
if (Test-Path "$root\inno\ISCC.exe") { $env:Path="$root\inno;$env:Path" }
