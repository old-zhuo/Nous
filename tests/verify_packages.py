"""Run locally before publishing and on fresh runners after publication."""
import argparse
from hashlib import sha256
from pathlib import Path
import platform
import posixpath
from urllib.parse import unquote, urlsplit
import re
import subprocess
import tarfile
import tempfile
import time
import tomllib
import zipfile
import os

VERSION = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf8"))["package"]["version"]
SETUP = "nous-windows-x64-setup.exe"
ZIP = "nous-windows-x64.zip"
LINUX = {name: f"nous-linux-{name}-musl.tar.gz" for name in ("x86_64", "aarch64")}
WINDOWS = {SETUP, ZIP}
ASSETS = WINDOWS | set(LINUX.values())
DOCS = {"LICENSE", "README.md", "README.zh.md", "RELEASE.md", "vendor/README.md",
        "docs/maintenance.md", "docs/build.md", "docs/LICENSE-LUCIDE", "assets/LICENSE-BLOBATAR"}


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def check_doc_links(names, content):
    for name in names:
        if not name.endswith(".md"):
            continue
        text = content(name).decode("utf8")
        for ref in re.findall(r'(?:\]\(|(?:href|src)=")([^"\s)]+)', text):
            url = urlsplit(ref)
            if url.scheme or url.netloc or not url.path:
                continue
            target = posixpath.normpath(posixpath.join(posixpath.dirname(name), unquote(url.path)))
            require(target in names, f"Broken package link in {name}: {ref}")


def inspect(archive, smoke):
    windows = archive.name == ZIP
    entry = "bin/nous.exe" if windows else "nous"
    with (zipfile.ZipFile(archive) if windows else tarfile.open(archive, "r:gz")) as bundle:
        names = bundle.namelist() if windows else bundle.getnames()
        require(len(names) == len(set(names)), "Duplicate archive entry")
        require(DOCS | {entry} <= set(names), f"Incomplete archive {archive}")
        if windows:
            require("Nous.exe" in names and "nous.exe" not in names, "Incorrect Windows layout")
        else:
            require(bundle.getmember(entry).mode & 0o111, "Host is not executable")
        def content(name):
            return bundle.read(name) if windows else bundle.extractfile(name).read()
        check_doc_links(names, content)
        for name in DOCS:
            # Markdown can have platform-specific line endings on checkouts.
            require(content(name).replace(b"\r\n", b"\n") == Path(name).read_bytes().replace(b"\r\n", b"\n"),
                    f"Stale {name} in {archive}")
        if not smoke:
            return
        with tempfile.TemporaryDirectory() as tmp:
            cli = Path(tmp) / entry
            cli.parent.mkdir(exist_ok=True)
            cli.write_bytes(content(entry))
            cli.chmod(0o700)
            env = dict(os.environ, NOUS_HOME=str(Path(tmp) / "profile"))
            def run(*args):
                return subprocess.check_output([str(cli), *args], env=env, cwd=tmp, timeout=45).strip()
            require(run("--version") == f"nous {VERSION}".encode(), "Version mismatch")
            try:
                session = run("new", ".").decode()
                run("shell", session, "echo nous-package-ok")
                require(b"nous-package-ok" in run("watch", session), "CLI session did not finish")
            finally:
                run("shutdown")
                # Shutdown acknowledges the request before the Windows
                # loader releases the executable in our temporary profile.
                if os.name == "nt":
                    deadline = time.monotonic() + 15
                    while True:
                        try:
                            with cli.open("r+b"):
                                break
                        except PermissionError:
                            if time.monotonic() >= deadline:
                                raise
                            time.sleep(0.1)
            print(f"{archive.name} passed CLI smoke test")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dist", type=Path, default=Path("target/dist") / ("v" + VERSION))
    parser.add_argument("--native-only", action="store_true")
    args = parser.parse_args()
    native = ZIP if os.name == "nt" else LINUX.get(platform.machine())
    if args.native_only:
        require(native is not None, "No release archive for this runner")
    sums = {}
    for line in (args.dist / "SHA256SUMS").read_text(encoding="ascii").splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  ([A-Za-z0-9_.-]+)", line)
        require(match and match[2] not in sums, f"Malformed or duplicate checksum {line}")
        sums[match[2]] = match[1]
    require(set(sums) in (WINDOWS, ASSETS), "Release asset matrix does not match SHA256SUMS")
    if args.native_only:
        require(native in sums, "No native archive in this release")
    for name, digest in sums.items():
        if args.native_only and name != native and not (native == ZIP and name == SETUP):
            continue
        archive = args.dist / name
        require(sha256(archive.read_bytes()).hexdigest() == digest, f"Digest mismatch for {name}")
        if name != SETUP:
            inspect(archive, name == native)
    print(f"Nous {VERSION} package verification passed")


if __name__ == "__main__":
    main()
