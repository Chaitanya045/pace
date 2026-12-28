#!/usr/bin/env python3
"""Compute and idempotently apply stable PACE release version bumps."""

from __future__ import annotations

import argparse
import re
import sys
from collections.abc import Iterable
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from version import (  # noqa: E402
    ANDROID_VERSION_CODE_MAX,
    REPO_ROOT,
    SEMVER_RE,
    SemVer,
    highest_stable_tag,
    parse_tags_csv,
    read_current_version,
)

VERIFY_PACE_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"(?<=PACE v)\d+\.\d+\.\d+"),
    re.compile(r"(?<=`pace-voice` v)\d+\.\d+\.\d+"),
    re.compile(r"(?<=Verify v)\d+\.\d+\.\d+"),
    re.compile(r"(?<=release binary reports `)\d+\.\d+\.\d+(?=`)"),
    re.compile(r'(?<=`version` is `")\d+\.\d+\.\d+(?="`)'),
    re.compile(r'(?<=doctor\.version == ")\d+\.\d+\.\d+(?=")'),
    re.compile(r'(?<=version: ")\d+\.\d+\.\d+(?=")'),
)


def compute_next_version(
    bump: str,
    custom: str | None = None,
    existing_tags: Iterable[str] | None = None,
    repo_root: Path = REPO_ROOT,
) -> SemVer:
    """Compute the next stable SemVer from custom override or max(Cargo.toml, highest stable tag)."""
    if custom is not None and custom.strip():
        cleaned = custom.strip()
        if cleaned.startswith("v"):
            cleaned = cleaned[1:]
        if not SEMVER_RE.match(cleaned):
            raise ValueError(f"Invalid custom version: {custom!r} (expected X.Y.Z or vX.Y.Z)")
        return SemVer.parse(cleaned)

    current = read_current_version(repo_root)
    highest = highest_stable_tag(existing_tags) if existing_tags is not None else None
    base = max(current, highest) if highest is not None else current
    return base.bump(bump)


def _update_cargo_toml_package(path: Path, package_name: str, new_version: str) -> bool:
    text = path.read_text(encoding="utf-8")
    pattern = re.compile(
        r'(?ms)(^\[package\]\s*\n(?:(?!^\[).)*?^name\s*=\s*"'
        + re.escape(package_name)
        + r'"\s*\n(?:(?!^\[).)*?^version\s*=\s*")([^"]+)(")'
    )
    updated, count = pattern.subn(rf"\g<1>{new_version}\g<3>", text, count=1)
    if count != 1:
        raise ValueError(f"Could not find [package] {package_name!r} version in {path}")
    if updated != text:
        path.write_text(updated, encoding="utf-8")
        return True
    return False


def _update_cargo_lock_packages(
    path: Path, package_names: tuple[str, ...], new_version: str
) -> bool:
    text = path.read_text(encoding="utf-8")
    updated = text
    for pkg in package_names:
        pattern = re.compile(
            r'(?m)(^\[\[package\]\]\nname = "'
            + re.escape(pkg)
            + r'"\nversion = ")([^"]+)(")'
        )
        updated, count = pattern.subn(rf"\g<1>{new_version}\g<3>", updated, count=1)
        if count != 1:
            raise ValueError(f"Could not find exact [[package]] block for {pkg!r} in {path}")
    if updated != text:
        path.write_text(updated, encoding="utf-8")
        return True
    return False


def _update_android_gradle(path: Path, new_version: str, new_code: int) -> bool:
    text = path.read_text(encoding="utf-8")
    name_re = re.compile(
        r'(?ms)(val\s+paceVersionName\s*=.*?\?:\s*")([^"]+)(")'
    )
    code_re = re.compile(
        r"(?ms)(val\s+paceVersionCode\s*=.*?\?:\s*)([\d_]+)"
    )
    updated, name_count = name_re.subn(rf"\g<1>{new_version}\g<3>", text, count=1)
    if name_count != 1:
        raise ValueError(f"Could not find paceVersionName fallback in {path}")
    updated, code_count = code_re.subn(rf"\g<1>{new_code}", updated, count=1)
    if code_count != 1:
        raise ValueError(f"Could not find paceVersionCode fallback in {path}")
    if updated != text:
        path.write_text(updated, encoding="utf-8")
        return True
    return False


def _update_verify_pace_skill(skill_dir: Path, new_version: str) -> list[Path]:
    changed: list[Path] = []
    if not skill_dir.is_dir():
        return changed
    for md_path in sorted(skill_dir.rglob("*.md")):
        text = md_path.read_text(encoding="utf-8")
        updated = text
        for pat in VERIFY_PACE_PATTERNS:
            updated = pat.sub(new_version, updated)
        if updated != text:
            md_path.write_text(updated, encoding="utf-8")
            changed.append(md_path)
    return changed


def apply_version(
    version: str | SemVer,
    version_code: int,
    repo_root: Path = REPO_ROOT,
) -> list[Path]:
    """Idempotently apply version & Android versionCode across repository manifests."""
    if isinstance(version, SemVer):
        ver = version
    else:
        cleaned = version.strip()
        if cleaned.startswith("v"):
            cleaned = cleaned[1:]
        if not SEMVER_RE.match(cleaned):
            raise ValueError(f"Invalid version: {version!r} (expected X.Y.Z)")
        ver = SemVer.parse(cleaned)

    if version_code <= 0 or version_code > ANDROID_VERSION_CODE_MAX:
        raise ValueError(
            f"version_code must be within 1..{ANDROID_VERSION_CODE_MAX}, got {version_code}"
        )

    ver_str = str(ver)
    changed: list[Path] = []

    root_cargo = repo_root / "Cargo.toml"
    if _update_cargo_toml_package(root_cargo, "pace-voice", ver_str):
        changed.append(root_cargo)

    core_cargo = repo_root / "crates" / "pace-client-core" / "Cargo.toml"
    if _update_cargo_toml_package(core_cargo, "pace-client-core", ver_str):
        changed.append(core_cargo)

    cargo_lock = repo_root / "Cargo.lock"
    if _update_cargo_lock_packages(cargo_lock, ("pace-voice", "pace-client-core"), ver_str):
        changed.append(cargo_lock)

    android_gradle = repo_root / "android" / "app" / "build.gradle.kts"
    if _update_android_gradle(android_gradle, ver_str, version_code):
        changed.append(android_gradle)

    verify_skill_dir = repo_root / ".cursor" / "skills" / "verify-pace"
    changed.extend(_update_verify_pace_skill(verify_skill_dir, ver_str))

    return changed


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Compute next stable PACE version or apply a version bump to repo files."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    next_cmd = sub.add_parser("next", help="Compute the next stable X.Y.Z version.")
    next_cmd.add_argument("bump", choices=("patch", "minor", "major"))
    next_cmd.add_argument(
        "custom",
        nargs="?",
        default="",
        help="Optional explicit version override (X.Y.Z or vX.Y.Z).",
    )
    next_cmd.add_argument(
        "--existing-tags",
        default=None,
        help="Comma-separated list of existing git tags (defaults to `git tag -l`).",
    )
    next_cmd.add_argument("--repo-root", type=Path, default=REPO_ROOT, help=argparse.SUPPRESS)

    apply_cmd = sub.add_parser("apply", help="Idempotently update repo files to <ver> <code>.")
    apply_cmd.add_argument("version", help="Stable SemVer string (X.Y.Z or vX.Y.Z).")
    apply_cmd.add_argument("version_code", type=int, help="Android integer versionCode.")
    apply_cmd.add_argument("--repo-root", type=Path, default=REPO_ROOT, help=argparse.SUPPRESS)

    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    try:
        if args.command == "next":
            tags = parse_tags_csv(args.existing_tags, repo_root=args.repo_root)
            next_ver = compute_next_version(
                bump=args.bump,
                custom=args.custom,
                existing_tags=tags,
                repo_root=args.repo_root,
            )
            print(next_ver)
        else:
            apply_version(
                version=args.version,
                version_code=args.version_code,
                repo_root=args.repo_root,
            )
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
