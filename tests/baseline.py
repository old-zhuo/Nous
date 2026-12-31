"""Build a private Host candidate to exercise the transition to this checkout."""

import argparse
import os
import shutil
import subprocess
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def build(output):
    manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    package = tomllib.loads(manifest)["package"]
    version = package["version"]
    candidate = f"{version}-rc.1"
    old = f'name = "{package["name"]}"\nversion = "{version}"'
    new = f'name = "{package["name"]}"\nversion = "{candidate}"'
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        for folder in ("src", "assets", "vendor"):
            shutil.copytree(ROOT / folder, work / folder)
        for name in ("build.rs", "config.example.toml"):
            shutil.copy2(ROOT / name, work / name)
        for name in ("Cargo.toml", "Cargo.lock"):
            contents = (ROOT / name).read_text(encoding="utf-8")
            if contents.count(old) != 1:
                raise ValueError(f"Expected one matching package in {name}")
            (work / name).write_text(contents.replace(old, new), encoding="utf-8", newline="\n")

        # Keep the fixture out of the normal target directory, even when
        # CARGO_TARGET_DIR is set. It must never replace the CLI under test.
        target = work / "target"
        subprocess.run(
            ["cargo", "build", "--locked", "--no-default-features",
             "--bin", "nous", "--target-dir", str(target)],
            cwd=work, check=True,
        )
        exe = "nous.exe" if os.name == "nt" else "nous"
        binary = target / "debug" / exe
        actual = subprocess.check_output([binary, "--version"], text=True).strip()
        if actual != f"nous {candidate}":
            raise ValueError(f"Unexpected test candidate: {actual}")
        return shutil.copy2(binary, output / exe)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    print(build(parser.parse_args().output.resolve()))
