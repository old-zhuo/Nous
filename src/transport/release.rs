//! Consume scripts/package.ps1 assets on the client, never on the SSH target.
use super::*;
use ring::digest::{SHA256, digest};
use std::io::Read;

pub(super) const PACKAGE: &str = env!("CARGO_PKG_VERSION");
const MAX: u64 = 128 << 20;
pub const RELEASES_URL: &str = if env!("CARGO_PKG_REPOSITORY").is_empty() {
    ""
} else {
    concat!(env!("CARGO_PKG_REPOSITORY"), "/releases")
};

fn releases_api() -> Result<String> {
    let repo = env!("CARGO_PKG_REPOSITORY")
        .strip_prefix("https://github.com/")
        .context("Expected a public GitHub repository")?;
    Ok(format!("https://api.github.com/repos/{repo}/releases"))
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

// Discovery never selects a Host for SSH deployment. Candidates
// track their own release line until GA; both channels see newer stable builds.
fn candidate(current: &semver::Version, release: Release) -> Option<semver::Version> {
    let v = semver::Version::parse(release.tag_name.strip_prefix('v')?).ok()?;
    if release.draft || release.prerelease == v.pre.is_empty() || !v.cmp_precedence(current).is_gt()
    {
        return None;
    }
    let same_line = (v.major, v.minor, v.patch) == (current.major, current.minor, current.patch);
    (v.pre.is_empty() || (!current.pre.is_empty() && same_line)).then_some(v)
}

pub async fn available_update() -> Result<Option<String>> {
    if RELEASES_URL.is_empty() {
        return Ok(None);
    }
    check_from(&semver::Version::parse(PACKAGE)?).await
}

// Both Desktop and CLI use the public feed. Do not use local GitHub credentials.
async fn check_from(current: &semver::Version) -> Result<Option<String>> {
    let api = releases_api()?;
    let http = reqwest::Client::builder()
        .https_only(true)
        .user_agent(concat!("Nous/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(20))
        .build()?;
    scan_feed(&http, &api, current, latest_stable(current)).await
}

// The fallback future is lazy. A later rate limit must never discard a
// candidate already found on an earlier page, even if Latest was moved.
async fn scan_feed(
    http: &reqwest::Client,
    api: &str,
    current: &semver::Version,
    fallback: impl std::future::Future<Output = Result<Option<String>>>,
) -> Result<Option<String>> {
    let mut best: Option<semver::Version> = None;
    for page in 1.. {
        let response = http
            .get(format!("{api}?per_page=100&page={page}"))
            .send()
            .await?;
        if matches!(response.status().as_u16(), 403 | 429) && current.pre.is_empty() {
            match fallback.await {
                Ok(Some(tag)) => {
                    let version = semver::Version::parse(&tag)?;
                    if best
                        .as_ref()
                        .is_none_or(|old| version.cmp_precedence(old).is_gt())
                    {
                        best = Some(version);
                    }
                }
                Err(err) if best.is_none() => return Err(err),
                Err(_) | Ok(None) => {}
            }
            break;
        }
        let releases: Vec<Release> = response.error_for_status()?.json().await?;
        let last = releases.len() < 100;
        best = releases
            .into_iter()
            .filter_map(|r| candidate(current, r))
            .chain(best)
            .max_by(semver::Version::cmp_precedence);
        if last {
            break;
        }
    }
    Ok(best.map(|v| v.to_string()))
}

// Read only GitHub's redirect, never follow a fallback to another repository.
async fn latest_stable(current: &semver::Version) -> Result<Option<String>> {
    let response = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Nous/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(20))
        .build()?
        .get(format!("{RELEASES_URL}/latest"))
        .send()
        .await?
        .error_for_status()?;
    ensure!(
        response.status().is_redirection(),
        "No GitHub release redirect"
    );
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .context("Missing GitHub release redirect")?
        .to_str()?;
    stable_redirect(current, location)
}

fn stable_redirect(current: &semver::Version, location: &str) -> Result<Option<String>> {
    let tag = location
        .strip_prefix(&format!("{RELEASES_URL}/tag/v"))
        .context("Unexpected GitHub release redirect")?;
    let version = semver::Version::parse(tag)?;
    ensure!(version.pre.is_empty(), "Expected a stable release");
    Ok(version
        .cmp_precedence(current)
        .is_gt()
        .then(|| version.to_string()))
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Linux(&'static str),
    Windows,
}

impl Target {
    pub(super) fn arch(self) -> &'static str {
        match self {
            Self::Linux(arch) => arch,
            Self::Windows => "x86_64",
        }
    }
    pub(super) fn archive(self) -> String {
        match self {
            Self::Linux(arch) => format!("nous-linux-{arch}-musl.tar.gz"),
            Self::Windows => "nous-windows-x64.zip".into(),
        }
    }
}

pub(super) fn platform(line: &str) -> Result<Target> {
    match line {
        "Linux x86_64" | "Linux amd64" => Ok(Target::Linux("x86_64")),
        "Linux aarch64" | "Linux arm64" => Ok(Target::Linux("aarch64")),
        "Windows AMD64" => Ok(Target::Windows),
        _ => anyhow::bail!(
            "Unsupported SSH platform (expected Linux x86_64/ARM64 or Windows x64); set hosts.binary for a manual installation: {}",
            clip(line, 80)
        ),
    }
}

fn verify(name: &str, sums: &str, archive: &[u8]) -> Result<()> {
    let mut hashes = sums.lines().filter_map(|line| {
        let (hash, file) = line.split_once("  ")?;
        (file == name).then_some(hash)
    });
    ensure!(
        hashes.next() == Some(sha256(archive).as_str()) && hashes.next().is_none(),
        "Invalid SHA256SUMS or damaged Nous download"
    );
    Ok(())
}
fn unpack(name: &str, sums: &str, archive: &[u8]) -> Result<Vec<u8>> {
    verify(name, sums, archive)?;
    // Only read the regular file, never extract paths, permissions or symlinks.
    if name == Target::Windows.archive() {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
        let entry = zip.by_name("bin/nous.exe")?;
        let size = entry.size();
        ensure!(
            entry.is_file() && (1..=MAX).contains(&size),
            "Invalid Nous ZIP entry"
        );
        let mut bin = Vec::new();
        entry.take(size + 1).read_to_end(&mut bin)?;
        ensure!(bin.len() as u64 == size, "Invalid Nous executable size");
        return Ok(bin);
    }
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive).take(MAX));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.path_bytes().as_ref() == b"nous" {
            let size = entry.size();
            ensure!(
                entry.header().entry_type().is_file() && (1..=MAX).contains(&size),
                "Invalid Nous archive entry"
            );
            let mut bin = Vec::new();
            entry.read_to_end(&mut bin)?;
            ensure!(bin.len() as u64 == size, "Incomplete Nous archive");
            return Ok(bin);
        }
    }
    anyhow::bail!("Missing nous in Linux archive")
}

async fn get(
    http: &reqwest::Client,
    version: &str,
    file: &str,
    max: u64,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>> {
    ensure!(
        !RELEASES_URL.is_empty(),
        "No release repository configured. For SSH, set NOUS_HOST_DIR to your local builds."
    );
    let url = format!("{RELEASES_URL}/download/v{version}/{file}");
    let mut response = http
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("Missing or inaccessible release/asset: v{version}/{file}"))?;
    let total = response.content_length();
    ensure!(total.is_none_or(|n| n <= max), "Oversized release asset");
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            (bytes.len() + chunk.len()) as u64 <= max,
            "Oversized release asset"
        );
        bytes.extend_from_slice(&chunk);
        progress(bytes.len() as u64, total);
    }
    Ok(bytes)
}

#[cfg(feature = "desktop")]
pub async fn desktop_package(
    version: &semver::Version,
    name: &str,
    progress: impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>> {
    ensure!(
        version
            .cmp_precedence(&semver::Version::parse(PACKAGE)?)
            .is_gt(),
        "Not a newer release"
    );
    ensure!(
        name.starts_with("nous-")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "Invalid asset name"
    );
    let http = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(600))
        .build()?;
    let v = version.to_string();
    let sums = get(&http, &v, "SHA256SUMS", 65536, |_, _| {}).await?;
    let bytes = get(&http, &v, name, 256 << 20, progress).await?;
    verify(name, std::str::from_utf8(&sums)?, &bytes)?;
    Ok(bytes)
}

pub(super) async fn download(target: Target) -> Result<Vec<u8>> {
    let http = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(120))
        .build()?;
    let name = target.archive();
    let sums = get(&http, PACKAGE, "SHA256SUMS", 65536, |_, _| {}).await?;
    let archive = get(&http, PACKAGE, &name, MAX, |_, _| {}).await?;
    tokio::task::spawn_blocking(move || unpack(&name, std::str::from_utf8(&sums)?, &archive))
        .await?
}

/// Explicit opt-in for testing release builds before publication. Debug clients
/// default to the cross-build tree next to target/debug, never the process cwd.
pub(super) async fn development(target: Target) -> Result<Option<Vec<u8>>> {
    let root = match std::env::var_os("NOUS_HOST_DIR") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(debug_assertions) => std::env::current_exe()?
            .parent()
            .and_then(|p| p.parent())
            .context("Missing Cargo target directory")?
            .to_owned(),
        None => return Ok(None),
    };
    ensure!(root.is_absolute(), "NOUS_HOST_DIR must be absolute");
    let file = match target {
        Target::Linux(arch) => root.join(format!("{arch}-unknown-linux-musl/release/nous")),
        Target::Windows => root.join("x86_64-pc-windows-msvc/release/nous.exe"),
    };
    let bytes = tokio::fs::read(&file).await.with_context(|| {
        format!(
            "Build the development Host or set NOUS_HOST_DIR: {}",
            file.display()
        )
    })?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= MAX,
        "Invalid development Host size"
    );
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_release_endpoints_and_rate_limit_fallback() -> Result<()> {
        if let Some(repo) = env!("CARGO_PKG_REPOSITORY").strip_prefix("https://github.com/") {
            assert_eq!(
                releases_api()?,
                format!("https://api.github.com/repos/{repo}/releases")
            );
            assert_eq!(RELEASES_URL, format!("https://github.com/{repo}/releases"));
        } else {
            assert!(releases_api().is_err());
            assert!(RELEASES_URL.is_empty());
        }
        let current = semver::Version::parse("1.10.0")?;
        let redirect = |tag: &str| stable_redirect(&current, &format!("{RELEASES_URL}/tag/{tag}"));
        assert_eq!(redirect("v1.10.1")?.as_deref(), Some("1.10.1"));
        assert_eq!(redirect("v1.10.0")?, None);
        assert_eq!(redirect("v1.9.9")?, None);
        assert!(redirect("v1.10.1-rc.1").is_err());
        assert!(redirect("latest").is_err());
        assert!(
            stable_redirect(
                &current,
                "https://example.invalid/unrelated/releases/tag/v1.0.0"
            )
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn later_rate_limit_preserves_the_best_verified_candidate() -> Result<()> {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        for (status, latest, expected) in [
            (403, Some("1.11.0"), "1.12.0"),
            (429, Some("1.13.0"), "1.13.0"),
            (429, None, "1.12.0"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let server = tokio::spawn(async move {
                let entry =
                    serde_json::json!({"tag_name":"v1.12.0","draft":false,"prerelease":false});
                let page = serde_json::to_string(&vec![entry; 100]).unwrap();
                for (i, (code, body)) in
                    [(200, page.as_str()), (status, "")].into_iter().enumerate()
                {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut req = Vec::new();
                    while req.len() < 8192 && !req.ends_with(b"\r\n\r\n") {
                        req.push(stream.read_u8().await.unwrap());
                    }
                    assert!(
                        String::from_utf8_lossy(&req)
                            .contains(&format!("per_page=100&page={} ", i + 1))
                    );
                    let msg = format!(
                        "HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(msg.as_bytes()).await.unwrap();
                }
            });
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()?;
            let result = scan_feed(
                &client,
                &format!("http://{addr}/releases"),
                &"1.10.0".parse()?,
                async { Ok(Some(latest.context("redirect unavailable")?.to_owned())) },
            )
            .await?;
            assert_eq!(result.as_deref(), Some(expected));
            server.await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a published release and anonymous GitHub access"]
    async fn live_public_update_check() -> Result<()> {
        let previous = semver::Version::new(0, 0, 0);
        let found = check_from(&previous)
            .await?
            .context("Expected the published stable release")?;
        let stable = latest_stable(&previous)
            .await?
            .context("No stable redirect")?;
        assert_eq!(found, stable);
        assert_eq!(found, PACKAGE);
        assert_eq!(available_update().await?, None);
        eprintln!("Published release {found} matches this build");
        Ok(())
    }

    #[test]
    fn update_channels_use_semver_not_publication_order() {
        let allows = |current: &str, tag: &str, prerelease, draft| {
            candidate(
                &current.parse().unwrap(),
                Release {
                    tag_name: tag.into(),
                    prerelease,
                    draft,
                },
            )
            .is_some()
        };
        for stage in ["alpha.1", "beta.1", "rc.1"] {
            let tag = format!("v0.7.0-{stage}");
            assert!(!allows("0.6.0", &tag, true, false));
            assert!(!allows("0.6.0", &tag, false, false));
            assert!(!allows("0.6.0-rc.1", &tag, true, false));
        }
        assert!(allows("0.7.0-alpha.1", "v0.7.0-beta.1", true, false));
        assert!(allows("0.7.0-beta.1", "v0.7.0-rc.1", true, false));
        assert!(allows("0.6.0-rc.1", "v0.6.0-rc.2", true, false));
        assert!(allows("0.6.0-rc.2", "v0.6.0-rc.10", true, false));
        assert!(allows("0.6.0-rc.2", "v0.6.0", false, false));
        assert!(allows("0.6.0", "v0.7.0", false, false));
        assert!(!allows("0.6.0", "v0.7.0", false, true));
        assert!(!allows("0.6.0", "v0.7.0", true, false));
        assert!(!allows("0.6.0", "v0.6.0+rebuild", false, false));
    }
    #[test]
    fn only_release_platforms() {
        assert_eq!(platform("Linux arm64").unwrap().arch(), "aarch64");
        assert_eq!(platform("Linux x86_64").unwrap().arch(), "x86_64");
        assert_eq!(platform("Windows AMD64").unwrap(), Target::Windows);
        assert!(platform("Windows ARM64").is_err());
        assert!(platform("Darwin arm64").is_err());
        assert!(platform("Linux x86_64;command").is_err());
    }
    #[test]
    fn windows_zip_only_reads_the_verified_cli() {
        use std::io::{Cursor, Write};
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("nested/nous.exe", options).unwrap();
        zip.write_all(b"wrong").unwrap();
        zip.start_file("bin/nous.exe", options).unwrap();
        zip.write_all(b"host").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let name = Target::Windows.archive();
        let sums = format!("{}  {name}\n", sha256(&bytes));
        assert_eq!(unpack(&name, &sums, &bytes).unwrap(), b"host");
        assert!(unpack(&name, &sums, &bytes[1..]).is_err());
    }
    #[test]
    fn archive_requires_exact_unique_checksum_and_regular_file() {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            Default::default(),
        ));
        let mut h = tar::Header::new_ustar();
        h.set_size(3);
        tar.append_data(&mut h, "nous", &b"bin"[..]).unwrap();
        let archive = tar.into_inner().unwrap().finish().unwrap();
        let sums = format!("{}  host\n", sha256(&archive));
        assert_eq!(unpack("host", &sums, &archive).unwrap(), b"bin");
        assert!(unpack("other", &sums, &archive).is_err());
        assert!(unpack("host", &sums.repeat(2), &archive).is_err());
        assert!(unpack("host", &sums, &archive[1..]).is_err());
    }
}

// Modified for Nous.
