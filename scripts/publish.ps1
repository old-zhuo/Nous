#Requires -Version 7.4
# Run after scripts/package.ps1. Use -WindowsOnly when no Linux build was requested.
[CmdletBinding()]
param([switch]$Publish, [switch]$WindowsOnly, [string]$TargetDir = 'target')
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Push-Location (Resolve-Path "$PSScriptRoot/..")
try {
    $manifest = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).packages |
        Where-Object name -CEQ 'nous'
    $repo = 'local'
    if ($Publish) {
        if ($manifest.repository -cnotmatch '^https://github\.com/([a-zA-Z0-9-]+/[a-zA-Z0-9_.-]+)$') {
            throw 'Configure the GitHub repository in Cargo.toml before publishing.'
        }
        $repo = $Matches[1]
    }
    $tag = "v$($manifest.version)"
    if ($tag -cnotmatch '^v\d+\.\d+\.\d+$') { throw 'Only stable vX.Y.Z tags are supported' }
    $dist = Join-Path $TargetDir "dist/$tag"
    $names = @('nous-windows-x64-setup.exe','nous-windows-x64.zip')
    if (!$WindowsOnly) {
        $names += 'nous-linux-x86_64-musl.tar.gz','nous-linux-aarch64-musl.tar.gz'
    }
    $sums = @(Get-Content -LiteralPath "$dist/SHA256SUMS")
    if ($sums.Count -ne $names.Count) { throw 'Unexpected checksum list' }
    $hashes = @{}
    foreach ($name in $names + 'SHA256SUMS') {
        $hashes[$name] = (Get-FileHash -Algorithm SHA256 -LiteralPath "$dist/$name").Hash.ToLowerInvariant()
        if ($name -ne 'SHA256SUMS' -and $sums -cnotcontains "$($hashes[$name])  $name") {
            throw "Incorrect SHA-256 for $name"
        }
    }
    $product = (Get-Item "$dist/nous-windows-x64-setup.exe").VersionInfo.ProductVersion.Trim()
    if ("v$product" -cne $tag) { throw 'Setup version mismatch' }
    python tests/verify_packages.py --dist $dist
    if ($LASTEXITCODE) { throw 'Package layout or offline session check failed' }
    Write-Output "$repo $tag - $($names.Count) packages verified"
    if (!$Publish) { return }

    $head = git rev-parse HEAD
    if ((git status --porcelain) -or (git rev-parse "$tag^{commit}") -cne $head) {
        throw 'Publish from a clean checkout at the release tag'
    }
    $remote = gh api "repos/$repo/commits/$tag" --jq .sha
    if ($remote -cne $head) { throw 'Remote tag does not match this build' }
    $existing = @(gh api --paginate "repos/$repo/releases" --jq '.[] | .tag_name')
    if ($existing -cnotcontains $tag) {
        gh release create $tag --repo $repo --verify-tag --draft --title "Nous $tag" --notes-file RELEASE.md
    }
    $draft = gh release view $tag --repo $repo --json isDraft,assets | ConvertFrom-Json
    if (!$draft.isDraft) { throw 'Refusing to replace an existing published version' }
    # Resume interrupted uploads, but never overwrite an existing asset.
    $pending = @($names + 'SHA256SUMS' | Where-Object { $draft.assets.name -cnotcontains $_ } |
                 ForEach-Object { "$dist/$_" })
    if ($pending.Count) { gh release upload $tag --repo $repo @pending }
    $release = gh api --paginate "repos/$repo/releases" --jq '.[] | @json' |
        ForEach-Object { $_ | ConvertFrom-Json } | Where-Object tag_name -CEQ $tag
    if (!$release.draft -or $release.prerelease -or $release.assets.Count -ne $hashes.Count) {
        throw 'Unexpected release state. Inspect the draft.'
    }
    foreach ($name in $hashes.Keys) {
        $asset = @($release.assets | Where-Object name -CEQ $name)
        if ($asset.Count -ne 1 -or $asset[0].state -ne 'uploaded' -or
            $asset[0].digest -cne "sha256:$($hashes[$name])") { throw "Remote mismatch for $name" }
    }
    gh release edit $tag --repo $repo --draft=false --latest
    $latest = gh api "repos/$repo/releases/latest" --jq .tag_name
    if ($latest -cne $tag) { throw "Unexpected Latest tag: $latest" }
} finally {
    Pop-Location
}
