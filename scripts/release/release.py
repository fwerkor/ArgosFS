#!/usr/bin/env python3
"""Version validation and archive checksums for ArgosFS."""
from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib
from urllib.error import HTTPError
from urllib.parse import quote
from urllib.request import Request, urlopen

REPO = Path(__file__).resolve().parents[2]
STABLE_VERSION = re.compile(r"(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\Z")
ARCHES = ("x86_64", "aarch64")


def manifest_version() -> str:
    with (REPO / "Cargo.toml").open("rb") as source:
        return tomllib.load(source)["package"]["version"]


def verify_version(requested: str) -> str:
    version = requested or manifest_version()
    if not STABLE_VERSION.fullmatch(version):
        raise ValueError(f"Expected stable x.y.z version, got {version!r}")
    if manifest_version() != version:
        raise ValueError(f"Cargo.toml is {manifest_version()}, not {version}")
    return version


def require_unpublished(tag: str) -> None:
    api = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    repo = os.environ["GITHUB_REPOSITORY"]
    request = Request(
        f"{api}/repos/{repo}/releases/tags/{quote(tag, safe='')}",
        headers={
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "Accept": "application/vnd.github+json",
            "User-Agent": "release-workflow",
        },
    )
    try:
        with urlopen(request, timeout=30):
            pass
    except HTTPError as exc:
        if exc.code == 404:
            return
        raise
    raise ValueError(
        f"A GitHub Release already exists for {tag}. "
        "For a partial publication, re-run failed jobs in the original workflow run."
    )


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def expected_assets(version: str) -> list[str]:
    return [
        f"argosfs-{version}-source.tar.gz",
        *(f"argosfs-{version}-{arch}-unknown-linux-gnu.tar.gz" for arch in ARCHES),
    ]


def main() -> None:
    parser = argparse.ArgumentParser()
    subparsers = parser.add_subparsers(dest="action", required=True)
    check = subparsers.add_parser("check")
    check.add_argument("--version", default="")
    check.add_argument("--git-sha", default="")
    check.add_argument("--check-unpublished", action="store_true")
    args = parser.parse_args()

    version = verify_version(args.version)
    if args.check_unpublished:
        require_unpublished(f"v{version}")
    if args.git_sha:
        sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO, text=True).strip()
        if sha != args.git_sha:
            raise ValueError(f"Checkout {sha} does not match requested commit {args.git_sha}")
        tag = f"v{version}"
        present = subprocess.run(["git", "rev-parse", "--verify", "-q", f"refs/tags/{tag}^{{commit}}"],
                                 cwd=REPO, text=True, capture_output=True, check=False)
        if present.returncode == 0 and present.stdout.strip() != sha:
            raise ValueError(f"Existing {tag} tag points to another commit")
    print(version)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, FileNotFoundError, subprocess.CalledProcessError) as exc:
        sys.exit(str(exc))
