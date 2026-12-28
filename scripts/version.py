#!/usr/bin/env python3
"""Release version & Obtainium-compatible Android versionCode resolution for PACE."""

from __future__ import annotations

import argparse
import dataclasses
import json
import re
import subprocess
import sys
from collections.abc import Iterable
from dataclasses import dataclass
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - Python < 3.11 fallback
    tomllib = None  # type: ignore[assignment]

REPO_ROOT = Path(__file__).resolve().parent.parent

SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
STABLE_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
STABLE_INPUT_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)$")
NIGHTLY_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)-nightly\.?(\d+)$")
NIGHTLY_INPUT_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)-nightly\.?(\d+)$")
DEV_INPUT_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)(?:-dev)?$")

ANDROID_VERSION_CODE_MAX = 2_147_483_647
NIGHTLY_MIN = 1
NIGHTLY_MAX = 998


@dataclass(frozen=True, order=True)
class SemVer:
    """Semantic version triple (major.minor.patch)."""

    major: int
    minor: int
    patch: int

    def __post_init__(self) -> None:
        if self.major < 0 or self.minor < 0 or self.patch < 0:
            raise ValueError(f"SemVer components must be non-negative: {self}")
        if self.minor >= 100 or self.patch >= 100:
            raise ValueError(
                f"SemVer minor/patch must be < 100 for monotonic versionCode encoding: {self}"
            )
        if self.base_version_code() + 999 > ANDROID_VERSION_CODE_MAX:
            raise ValueError(f"SemVer exceeds Android 32-bit versionCode range: {self}")

    @classmethod
    def parse(cls, raw: str) -> SemVer:
        cleaned = raw.strip()
        if cleaned.startswith("v"):
            cleaned = cleaned[1:]
        match = SEMVER_RE.match(cleaned)
        if not match:
            raise ValueError(f"Invalid semantic version: {raw!r} (expected X.Y.Z)")
        return cls(int(match.group(1)), int(match.group(2)), int(match.group(3)))

    def base_version_code(self) -> int:
        return (
            1_000_000_000
            + self.major * 10_000_000
            + self.minor * 100_000
            + self.patch * 1_000
        )

    def bump(self, level: str) -> SemVer:
        if level == "patch":
            return SemVer(self.major, self.minor, self.patch + 1)
        if level == "minor":
            return SemVer(self.major, self.minor + 1, 0)
        if level == "major":
            return SemVer(self.major + 1, 0, 0)
        raise ValueError(f"Unsupported bump level: {level!r} (expected patch|minor|major)")

    def __str__(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"


@dataclass(frozen=True)
class ReleaseVersion:
    """Resolved release coordinates across CLI, Android APK, and GitHub Release."""

    tag: str
    version_name: str
    version_code: int
    channel: str


def read_current_version(repo_root: Path = REPO_ROOT) -> SemVer:
    """Read the current pace-voice base version from Cargo.toml."""
    cargo_toml = repo_root / "Cargo.toml"
    text = cargo_toml.read_text(encoding="utf-8")

    if tomllib is not None:
        data = tomllib.loads(text)
        pkg = data.get("package")
        if not isinstance(pkg, dict) or pkg.get("name") != "pace-voice":
            raise ValueError(f"{cargo_toml} does not declare [package] name = 'pace-voice'")
        version_str = pkg.get("version")
        if not isinstance(version_str, str):
            raise ValueError(f"{cargo_toml} missing string [package].version")
        return SemVer.parse(version_str)

    # Fallback parser for environments without tomllib.
    pkg_block = re.search(r"(?ms)^\[package\]\s*\n(.*?)(?=^\[|\Z)", text)
    if not pkg_block:
        raise ValueError(f"{cargo_toml} missing [package] section")
    block_text = pkg_block.group(1)
    if not re.search(r'(?m)^name\s*=\s*"pace-voice"\s*$', block_text):
        raise ValueError(f"{cargo_toml} does not declare name = 'pace-voice'")
    ver_match = re.search(r'(?m)^version\s*=\s*"([^"]+)"\s*$', block_text)
    if not ver_match:
        raise ValueError(f"{cargo_toml} missing [package].version")
    return SemVer.parse(ver_match.group(1))


def parse_tags_csv(csv_value: str | None, repo_root: Path = REPO_ROOT) -> list[str]:
    """Parse a comma/newline-separated tag list, or fall back to `git tag -l`."""
    if csv_value is not None:
        return [t.strip() for t in re.split(r"[,\n]+", csv_value) if t.strip()]
    proc = subprocess.run(
        ["git", "-C", str(repo_root), "tag", "-l"],
        check=True,
        capture_output=True,
        text=True,
    )
    return [line.strip() for line in proc.stdout.splitlines() if line.strip()]


def highest_stable_tag(existing_tags: Iterable[str]) -> SemVer | None:
    """Return the highest SemVer among strict stable tags (^vX.Y.Z$)."""
    highest: SemVer | None = None
    for tag in existing_tags:
        match = STABLE_TAG_RE.match(tag.strip())
        if not match:
            continue
        ver = SemVer(int(match.group(1)), int(match.group(2)), int(match.group(3)))
        if highest is None or ver > highest:
            highest = ver
    return highest


def resolve_dev(current: SemVer) -> ReleaseVersion:
    """Resolve a dev channel build for the given base version."""
    return ReleaseVersion(
        tag=f"v{current}-dev",
        version_name=f"{current}-dev",
        version_code=current.base_version_code() + 1,
        channel="dev",
    )


def resolve_stable(target: SemVer | str) -> ReleaseVersion:
    """Resolve a stable channel release (vX.Y.Z)."""
    if isinstance(target, str):
        match = STABLE_INPUT_RE.match(target.strip())
        if not match:
            raise ValueError(f"Invalid stable tag/version: {target!r} (expected vX.Y.Z or X.Y.Z)")
        ver = SemVer(int(match.group(1)), int(match.group(2)), int(match.group(3)))
    else:
        ver = target
    return ReleaseVersion(
        tag=f"v{ver}",
        version_name=str(ver),
        version_code=ver.base_version_code() + 999,
        channel="stable",
    )


def resolve_nightly(current: SemVer, existing_tags: Iterable[str]) -> ReleaseVersion:
    """Resolve the next monotonic nightly pre-release (vX.Y.Z-nightlyN)."""
    tags = [t.strip() for t in existing_tags if t.strip()]
    highest_stable = highest_stable_tag(tags)
    target = current
    if highest_stable is not None and current <= highest_stable:
        target = SemVer(highest_stable.major, highest_stable.minor, highest_stable.patch + 1)

    max_n = 0
    for tag in tags:
        match = NIGHTLY_TAG_RE.match(tag)
        if not match:
            continue
        tag_ver = SemVer(int(match.group(1)), int(match.group(2)), int(match.group(3)))
        if tag_ver == target:
            n = int(match.group(4))
            if n > max_n:
                max_n = n

    next_n = max_n + 1
    if next_n < NIGHTLY_MIN or next_n > NIGHTLY_MAX:
        raise ValueError(
            f"Nightly counter {next_n} out of allowed range {NIGHTLY_MIN}..{NIGHTLY_MAX} for {target}"
        )

    return ReleaseVersion(
        tag=f"v{target}-nightly{next_n}",
        version_name=f"{target}-nightly{next_n}",
        version_code=target.base_version_code() + next_n,
        channel="nightly",
    )


def resolve_explicit_nightly(raw_tag: str) -> ReleaseVersion:
    """Parse an explicit nightly tag such as v0.1.5-nightly3."""
    match = NIGHTLY_INPUT_RE.match(raw_tag.strip())
    if not match:
        raise ValueError(
            f"Invalid nightly tag: {raw_tag!r} (expected vX.Y.Z-nightlyN)"
        )
    ver = SemVer(int(match.group(1)), int(match.group(2)), int(match.group(3)))
    n = int(match.group(4))
    if n < NIGHTLY_MIN or n > NIGHTLY_MAX:
        raise ValueError(f"Nightly counter {n} out of allowed range {NIGHTLY_MIN}..{NIGHTLY_MAX}")
    return ReleaseVersion(
        tag=f"v{ver}-nightly{n}",
        version_name=f"{ver}-nightly{n}",
        version_code=ver.base_version_code() + n,
        channel="nightly",
    )


def format_output(rv: ReleaseVersion, fmt: str) -> str:
    if fmt == "json":
        return json.dumps(dataclasses.asdict(rv))
    if fmt == "shell":
        return "\n".join(
            [
                f"TAG={rv.tag}",
                f"VERSION_NAME={rv.version_name}",
                f"VERSION_CODE={rv.version_code}",
                f"CHANNEL={rv.channel}",
            ]
        )
    raise ValueError(f"Unsupported output format: {fmt!r}")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Resolve PACE release tag, versionName, and Android versionCode."
    )
    parser.add_argument("channel", choices=("dev", "stable", "nightly"))
    parser.add_argument(
        "tag",
        nargs="?",
        default=None,
        help="Optional explicit tag/version override.",
    )
    parser.add_argument(
        "--existing-tags",
        default=None,
        help="Comma-separated list of existing git tags (defaults to `git tag -l`).",
    )
    parser.add_argument(
        "--format",
        choices=("shell", "json"),
        default="shell",
        help="Output format (default: shell).",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=REPO_ROOT,
        help=argparse.SUPPRESS,
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    repo_root: Path = args.repo_root

    try:
        if args.channel == "dev":
            if args.tag:
                match = DEV_INPUT_RE.match(args.tag.strip())
                if not match:
                    raise ValueError(f"Invalid dev version: {args.tag!r}")
                ver = SemVer(int(match.group(1)), int(match.group(2)), int(match.group(3)))
            else:
                ver = read_current_version(repo_root)
            rv = resolve_dev(ver)
        elif args.channel == "stable":
            if args.tag:
                rv = resolve_stable(args.tag)
            else:
                rv = resolve_stable(read_current_version(repo_root))
        else:
            if args.tag:
                rv = resolve_explicit_nightly(args.tag)
            else:
                current = read_current_version(repo_root)
                existing_tags = parse_tags_csv(args.existing_tags, repo_root=repo_root)
                rv = resolve_nightly(current, existing_tags)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    print(format_output(rv, args.format))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
