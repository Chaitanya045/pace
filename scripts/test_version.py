#!/usr/bin/env python3
"""Unit tests for scripts/version.py and scripts/bump_version.py."""

from __future__ import annotations

import io
import json
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import bump_version  # noqa: E402
import version  # noqa: E402
from version import (  # noqa: E402
    REPO_ROOT,
    ReleaseVersion,
    SemVer,
    resolve_dev,
    resolve_nightly,
    resolve_stable,
)


class VersionResolutionTests(unittest.TestCase):
    def test_semver_and_release_version_are_frozen(self) -> None:
        sv = SemVer(0, 1, 4)
        rv = resolve_stable(sv)
        with self.assertRaises(Exception):
            sv.patch = 5  # type: ignore[misc]
        with self.assertRaises(Exception):
            rv.version_code = 0  # type: ignore[misc]

    def test_resolve_stable(self) -> None:
        rv = resolve_stable(SemVer(0, 1, 4))
        self.assertEqual(
            rv,
            ReleaseVersion(
                tag="v0.1.4",
                version_name="0.1.4",
                version_code=1_000_104_999,
                channel="stable",
            ),
        )
        self.assertEqual(resolve_stable("v0.1.4"), rv)
        self.assertEqual(resolve_stable("0.1.4"), rv)
        with self.assertRaises(ValueError):
            resolve_stable("v0.1.4-nightly1")

    def test_resolve_dev(self) -> None:
        rv = resolve_dev(SemVer(0, 1, 5))
        self.assertEqual(
            rv,
            ReleaseVersion(
                tag="v0.1.5-dev",
                version_name="0.1.5-dev",
                version_code=1_000_105_001,
                channel="dev",
            ),
        )

    def test_resolve_nightly_advances_past_released_current(self) -> None:
        rv = resolve_nightly(SemVer(0, 1, 4), ["v0.1.3", "v0.1.4"])
        self.assertEqual(
            rv,
            ReleaseVersion(
                tag="v0.1.5-nightly1",
                version_name="0.1.5-nightly1",
                version_code=1_000_105_001,
                channel="nightly",
            ),
        )

    def test_resolve_nightly_increments_existing_nightlies_with_optional_dot(self) -> None:
        tags = [
            "v0.1.4",
            "v0.1.5-nightly1",
            "v0.1.5-nightly.2",
            "v0.1.5-nightly9",
            "v0.1.4-nightly42",
        ]
        rv = resolve_nightly(SemVer(0, 1, 4), tags)
        self.assertEqual(
            rv,
            ReleaseVersion(
                tag="v0.1.5-nightly10",
                version_name="0.1.5-nightly10",
                version_code=1_000_105_010,
                channel="nightly",
            ),
        )

    def test_resolve_nightly_keeps_ahead_cargo_version(self) -> None:
        rv = resolve_nightly(SemVer(0, 2, 0), ["v0.1.4", "v0.2.0-nightly3"])
        self.assertEqual(
            rv,
            ReleaseVersion(
                tag="v0.2.0-nightly4",
                version_name="0.2.0-nightly4",
                version_code=1_000_200_004,
                channel="nightly",
            ),
        )

    def test_resolve_nightly_advances_from_higher_stable_tag(self) -> None:
        rv = resolve_nightly(SemVer(0, 1, 4), ["v0.1.4", "v0.2.0"])
        self.assertEqual(rv.tag, "v0.2.1-nightly1")
        self.assertEqual(rv.version_code, 1_000_201_001)

    def test_resolve_nightly_with_no_tags(self) -> None:
        rv = resolve_nightly(SemVer(0, 1, 4), [])
        self.assertEqual(rv.tag, "v0.1.4-nightly1")
        self.assertEqual(rv.version_code, 1_000_104_001)

    def test_resolve_nightly_rejects_overflow_above_998(self) -> None:
        with self.assertRaises(ValueError):
            resolve_nightly(SemVer(0, 1, 4), ["v0.1.4", "v0.1.5-nightly998"])

    def test_monotonic_version_code_ordering(self) -> None:
        stable_0_1_4 = resolve_stable(SemVer(0, 1, 4))
        nightly_0_1_5_1 = resolve_nightly(SemVer(0, 1, 4), ["v0.1.4"])
        nightly_0_1_5_2 = resolve_nightly(SemVer(0, 1, 4), ["v0.1.4", "v0.1.5-nightly1"])
        stable_0_1_5 = resolve_stable(SemVer(0, 1, 5))
        nightly_0_1_6_1 = resolve_nightly(SemVer(0, 1, 5), ["v0.1.4", "v0.1.5"])
        nightly_0_2_0_1 = resolve_nightly(SemVer(0, 2, 0), ["v0.1.5"])
        stable_0_2_0 = resolve_stable(SemVer(0, 2, 0))
        stable_1_0_0 = resolve_stable(SemVer(1, 0, 0))

        codes = [
            1004,  # Legacy v0.1.4 Android fallback versionCode
            stable_0_1_4.version_code,
            nightly_0_1_5_1.version_code,
            nightly_0_1_5_2.version_code,
            stable_0_1_5.version_code,
            nightly_0_1_6_1.version_code,
            nightly_0_2_0_1.version_code,
            stable_0_2_0.version_code,
            stable_1_0_0.version_code,
        ]
        for prev, curr in zip(codes, codes[1:]):
            self.assertLess(prev, curr)

    def test_cli_shell_and_json_formats(self) -> None:
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = version.main(
                ["nightly", "--existing-tags", "v0.1.4", "--format", "shell"]
            )
        self.assertEqual(rc, 0)
        lines = buf.getvalue().strip().splitlines()
        self.assertIn("TAG=v0.1.5-nightly1", lines)
        self.assertIn("VERSION_NAME=0.1.5-nightly1", lines)
        self.assertIn("VERSION_CODE=1000105001", lines)
        self.assertIn("CHANNEL=nightly", lines)

        buf_json = io.StringIO()
        with redirect_stdout(buf_json):
            rc = version.main(
                ["stable", "v0.1.5", "--format", "json"]
            )
        self.assertEqual(rc, 0)
        payload = json.loads(buf_json.getvalue())
        self.assertEqual(
            payload,
            {
                "tag": "v0.1.5",
                "version_name": "0.1.5",
                "version_code": 1_000_105_999,
                "channel": "stable",
            },
        )


class BumpVersionTests(unittest.TestCase):
    def test_compute_next_version_patch_minor_major_and_custom(self) -> None:
        self.assertEqual(
            bump_version.compute_next_version("patch", existing_tags=["v0.1.4"]),
            SemVer(0, 1, 5),
        )
        self.assertEqual(
            bump_version.compute_next_version("minor", existing_tags=["v0.1.4"]),
            SemVer(0, 2, 0),
        )
        self.assertEqual(
            bump_version.compute_next_version("major", existing_tags=["v0.1.4"]),
            SemVer(1, 0, 0),
        )
        # Respects higher stable tag over Cargo.toml.
        self.assertEqual(
            bump_version.compute_next_version("patch", existing_tags=["v0.1.4", "v0.3.2"]),
            SemVer(0, 3, 3),
        )
        # Ignores prerelease tags when finding highest stable tag.
        self.assertEqual(
            bump_version.compute_next_version(
                "patch", existing_tags=["v0.1.4", "v0.1.5-nightly4", "v0.9.0-rc1"]
            ),
            SemVer(0, 1, 5),
        )
        # Custom version strips optional leading v and validates X.Y.Z.
        self.assertEqual(
            bump_version.compute_next_version("patch", custom="v0.4.0", existing_tags=["v0.1.4"]),
            SemVer(0, 4, 0),
        )
        self.assertEqual(
            bump_version.compute_next_version("patch", custom="0.4.1", existing_tags=["v0.1.4"]),
            SemVer(0, 4, 1),
        )
        with self.assertRaises(ValueError):
            bump_version.compute_next_version("patch", custom="v0.4.1-beta1")

    def test_apply_version_is_idempotent_on_temp_repo_copy(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Copy the real repository manifest files into the temp copy.
            for rel in (
                Path("Cargo.toml"),
                Path("crates/pace-client-core/Cargo.toml"),
                Path("Cargo.lock"),
                Path("android/app/build.gradle.kts"),
            ):
                dst = root / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(REPO_ROOT / rel, dst)

            verify_src = REPO_ROOT / ".cursor" / "skills" / "verify-pace"
            if verify_src.is_dir():
                shutil.copytree(verify_src, root / ".cursor" / "skills" / "verify-pace")

            target_ver = "0.1.5"
            target_code = 1_000_105_999

            changed_first = bump_version.apply_version(target_ver, target_code, repo_root=root)
            self.assertGreaterEqual(len(changed_first), 4)

            # Verify Cargo.toml & crates/pace-client-core/Cargo.toml updated.
            self.assertEqual(version.read_current_version(root), SemVer(0, 1, 5))
            core_toml = (root / "crates/pace-client-core/Cargo.toml").read_text(encoding="utf-8")
            self.assertIn('version = "0.1.5"', core_toml)

            # Verify Cargo.lock updated ONLY pace-voice and pace-client-core, leaving other 0.1.4x crates untouched.
            lock_text = (root / "Cargo.lock").read_text(encoding="utf-8")
            self.assertIn('[[package]]\nname = "pace-voice"\nversion = "0.1.5"\n', lock_text)
            self.assertIn(
                '[[package]]\nname = "pace-client-core"\nversion = "0.1.5"\n', lock_text
            )
            self.assertIn('version = "0.1.47"', lock_text)
            self.assertIn('version = "0.1.45"', lock_text)

            # Verify Android build.gradle.kts updated.
            gradle_text = (root / "android/app/build.gradle.kts").read_text(encoding="utf-8")
            self.assertIn('?: "0.1.5"', gradle_text)
            self.assertIn("?: 1000105999", gradle_text)

            # Verify .cursor/skills/verify-pace updated cleanly without touching unrelated versions.
            if verify_src.is_dir():
                skill_md = (root / ".cursor/skills/verify-pace/SKILL.md").read_text(
                    encoding="utf-8"
                )
                self.assertIn("Verify PACE v0.1.5", skill_md)
                self.assertIn("`pace-voice` v0.1.5", skill_md)
                self.assertIn("release binary reports `0.1.5`", skill_md)
                self.assertNotIn("0.1.4", skill_md)

                init_md = (
                    root / ".cursor/skills/verify-pace/features/init-and-doctor.md"
                ).read_text(encoding="utf-8")
                self.assertIn('`version` is `"0.1.5"`', init_md)

                gating_md = (
                    root / ".cursor/skills/verify-pace/features/intentional-voice-gating.md"
                ).read_text(encoding="utf-8")
                self.assertIn("PACE v0.1.5", gating_md)
                self.assertIn('doctor.version == "0.1.5"', gating_md)
                self.assertIn("Silero VAD v6.3", gating_md)

                for md_file in (root / ".cursor/skills/verify-pace").rglob("*.md"):
                    self.assertNotIn(
                        "0.1.4",
                        md_file.read_text(encoding="utf-8"),
                        f"Stale version left in {md_file.name}",
                    )

            # Second run must be a strict no-op (idempotent).
            snapshot = {
                p.relative_to(root): p.read_text(encoding="utf-8")
                for p in root.rglob("*")
                if p.is_file()
            }
            changed_second = bump_version.apply_version(target_ver, target_code, repo_root=root)
            self.assertEqual(changed_second, [])
            for rel, expected_content in snapshot.items():
                self.assertEqual((root / rel).read_text(encoding="utf-8"), expected_content)


if __name__ == "__main__":
    unittest.main()
