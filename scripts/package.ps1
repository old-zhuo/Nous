#Requires -Version 5.1
# Run after cargo build --locked --release. Opt into a fresh Linux cross-build with -BuildLinux.
param([string]$TargetDir = 'target', [string]$Iscc = 'ISCC.exe', [switch]$BuildLinux, [string]$LinuxTargetDir = '')
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path "$PSScriptRoot/..").Path
Push-Location $root
try {
    $target = (Resolve-Path $TargetDir).Path
    $version = (& "$target/release/nous.exe" --version) -creplace '^nous ', ''
    if ($LASTEXITCODE -or $version -notmatch '^\d+\.\d+\.\d+(-[a-z]+\.\d+)?$') { throw 'Invalid Nous build' }
    $manifest = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).packages | Where-Object name -eq 'nous'
    if ($LASTEXITCODE -or $version -cne $manifest.version) { throw 'Cargo/build mismatch' }
    if ($env:GITHUB_REF_TYPE -eq 'tag' -and $env:GITHUB_REF_NAME -cne "v$version") { throw 'Tag/version mismatch' }
    foreach ($exe in 'nous.exe','nous-desktop.exe') {
        $info = (Get-Item "$target/release/$exe").VersionInfo
        if ($info.ProductVersion -cne $version) { throw "Version mismatch: $exe" }
    }
    $numeric = $info.FileMajorPart,$info.FileMinorPart,$info.FileBuildPart,$info.FilePrivatePart -join '.'
    $out = (New-Item -ItemType Directory -Force "$target/dist/v$version").FullName
    $bundle = "$out/nous-windows-x64.zip"
    # Do not recursively include working directories: they can contain private files.
    $files = @('config.example.toml','LICENSE','README.md','RELEASE.md','docs/LICENSE-LUCIDE','assets/LICENSE-BLOBATAR',
        'assets/nous.svg','assets/nous.png','README.zh.md','docs/build.md','docs/sync-performance.md','docs/guide.zh.md','docs/themes.md','docs/architecture.md','docs/verification.md',
        'docs/epochs.md','docs/extensions.md','docs/history.md','docs/nixos.md','docs/prefix.md',
        'docs/recollection.md','docs/runtime.md','docs/native-subagents.md','docs/theme-v1.schema.json',
        'scripts/ci.yml.example','docs/LICENSE-MPL',
        'vendor/README.md','docs/maintenance.md')
    $stage = Join-Path $target 'windows-bundle'
    New-Item -ItemType Directory -Force "$stage/bin" | Out-Null
    Copy-Item -LiteralPath "$target/release/nous.exe" -Destination "$stage/bin/nous.exe"
    Copy-Item -LiteralPath "$target/release/nous-desktop.exe" -Destination "$stage/Nous.exe"
    tar -a -cf $bundle -C $stage Nous.exe bin/nous.exe -C $root @files
    if ($LASTEXITCODE) { throw 'Windows archive failed' }
    & $Iscc /Q "/DVersion=$version" "/DNumericVersion=$numeric" "/DBin=$target/release" "/O$out" scripts/nous.iss
    $setup = "$out/nous-windows-x64-setup.exe"
    if ($LASTEXITCODE -or !(Test-Path $setup)) { throw 'Setup build failed' }
    $archives = @($bundle, $setup)
    if ($BuildLinux) {
        if ($PSVersionTable.PSVersion -lt [version]'7.4') { throw 'Linux packaging requires PowerShell 7.4+' }
        $linuxRoot = if ($LinuxTargetDir) { [IO.Path]::GetFullPath($LinuxTargetDir) } else { $target }
        cargo zigbuild --locked --release --target-dir $linuxRoot --no-default-features --bin nous --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl
        if ($LASTEXITCODE) { throw 'Linux cross-build failed' }
        foreach ($arch in 'x86_64','aarch64') {
            $dir = "$linuxRoot/$arch-unknown-linux-musl/release"
            $dest = "$out/nous-linux-$arch-musl.tar.gz"
            # Windows bsdtar omits the Linux executable bit. Emit explicit Unix modes.
            $gzip = [IO.Compression.GZipStream]::new([IO.File]::Create($dest), [IO.Compression.CompressionMode]::Compress)
            $writer = [System.Formats.Tar.TarWriter]::new($gzip)
            try {
                foreach ($name in @('nous') + $files) {
                    $path = if ($name -eq 'nous') { "$dir/nous" } else { $name }
                    $entry = [System.Formats.Tar.UstarTarEntry]::new([System.Formats.Tar.TarEntryType]::RegularFile, $name)
                    $entry.Mode = if ($name -eq 'nous') { [System.IO.UnixFileMode]493 } else { [System.IO.UnixFileMode]420 }
                    $entry.DataStream = [IO.File]::OpenRead((Resolve-Path $path).Path)
                    try { $writer.WriteEntry($entry) } finally { $entry.DataStream.Dispose() }
                }
            } finally { $writer.Dispose(); $gzip.Dispose() }
            $archives += $dest
        }
    }
    $lines = foreach ($archive in $archives) {
        $hash = [Security.Cryptography.SHA256]::Create()
        $stream = [IO.File]::OpenRead($archive)
        try {
            $hex = [BitConverter]::ToString($hash.ComputeHash($stream)).Replace('-', '').ToLowerInvariant()
            "$hex  $([IO.Path]::GetFileName($archive))"
        } finally { $stream.Dispose(); $hash.Dispose() }
    }
    [IO.File]::WriteAllText("$out/SHA256SUMS", ($lines -join "`n") + "`n", [Text.Encoding]::ASCII)
    Get-Content "$out/SHA256SUMS"
} finally { Pop-Location }
