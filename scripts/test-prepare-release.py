#!/usr/bin/env python3
"""Tests release version preparation contracts."""

from __future__ import annotations

import datetime as dt
import importlib.util
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location(
    "prepare_release", ROOT / "scripts" / "prepare-release.py"
)
assert SPEC is not None
assert SPEC.loader is not None
PREPARE_RELEASE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PREPARE_RELEASE)
RELEASE_VERSION = "2026.8.2"


class PrepareReleaseTest(unittest.TestCase):
    def prepare_copy(self) -> Path:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        for relative_path in (
            *PREPARE_RELEASE.PACKAGE_MANIFESTS,
            *(path for path, _ in PREPARE_RELEASE.LOCKFILE_PACKAGES),
            Path("nix/packages.nix"),
            Path("nix/checks/nixos/oci.nix"),
            Path("tests/ssh_ingress_test.sh"),
        ):
            destination = root / relative_path
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / relative_path, destination)
        return root

    def test_prerelease_versions(self) -> None:
        for suffix in ("alpha.1", "beta.2", "rc.1"):
            with self.subTest(suffix=suffix):
                root = self.prepare_copy()
                version = f"{RELEASE_VERSION}-{suffix}"
                result = subprocess.run(
                    [sys.executable, str(ROOT / "scripts/prepare-release.py"),
                     "--root", str(root), "--version", version],
                    text=True, capture_output=True, check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, version + "\n")
                self.assertEqual(result.stderr, "")
                self.assertEqual(PREPARE_RELEASE.current_version(root), version)
                for relative in PREPARE_RELEASE.PACKAGE_MANIFESTS:
                    manifest = tomllib.loads((root / relative).read_text())
                    self.assertEqual(manifest["package"]["version"], version)
                for relative, names in PREPARE_RELEASE.LOCKFILE_PACKAGES:
                    lockfile = tomllib.loads((root / relative).read_text())
                    for name in names:
                        package = next(p for p in lockfile["package"] if p["name"] == name)
                        self.assertEqual(package["version"], version)

    def test_invalid_versions_leave_files_unchanged(self) -> None:
        for version in ("2026.8.2-rc", "2026.8.2-rc.01", "2026.8.2-preview.1",
                        "2026.08.2-rc.1", "2026.8.02", "2026.13.2-rc.1"):
            with self.subTest(version=version):
                root = self.prepare_copy()
                before = {p: p.read_bytes() for p in root.rglob("*") if p.is_file()}
                result = subprocess.run(
                    [sys.executable, str(ROOT / "scripts/prepare-release.py"),
                     "--root", str(root), "--version", version],
                    text=True, capture_output=True, check=False,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("release version must match", result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertEqual({p: p.read_bytes() for p in before}, before)

    def test_default_version_promotes_prerelease(self) -> None:
        root = self.prepare_copy()
        PREPARE_RELEASE.prepare_release(root, f"{RELEASE_VERSION}-rc.2")
        self.assertEqual(
            PREPARE_RELEASE.next_version(root, dt.date(2026, 9, 1)), RELEASE_VERSION
        )
        result = subprocess.run(
            [sys.executable, str(ROOT / "scripts/prepare-release.py"), "--root", str(root)],
            text=True, capture_output=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, RELEASE_VERSION + "\n")
        self.assertEqual(result.stderr, "")
        self.assertEqual(PREPARE_RELEASE.current_version(root), RELEASE_VERSION)

    def test_default_version_advances_stable_release(self) -> None:
        root = self.prepare_copy()
        PREPARE_RELEASE.prepare_release(root, RELEASE_VERSION)
        self.assertEqual(PREPARE_RELEASE.next_version(root, dt.date(2026, 8, 1)), "2026.8.3")
        self.assertEqual(PREPARE_RELEASE.next_version(root, dt.date(2026, 9, 1)), "2026.9.0")

    def test_release_versions_shared_telemetry(self) -> None:
        root = self.prepare_copy()
        relative = Path("crates/telchar-telemetry/Cargo.toml")
        destination = root / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / relative, destination)
        PREPARE_RELEASE.prepare_release(root, RELEASE_VERSION)
        manifest = tomllib.loads(destination.read_text())
        self.assertEqual(manifest["package"]["version"], RELEASE_VERSION)
        lockfile = tomllib.loads((root / "Cargo.lock").read_text())
        package = next(
            p for p in lockfile["package"] if p["name"] == "telchar-telemetry"
        )
        self.assertEqual(package["version"], RELEASE_VERSION)

    def test_release_preserves_runtime_check(self) -> None:
        root = self.prepare_copy()
        runtime_check = root / "nix/checks/nixos/oci.nix"
        before = runtime_check.read_text()

        PREPARE_RELEASE.prepare_release(root, RELEASE_VERSION)

        after = runtime_check.read_text()
        self.assertEqual(after, before)

    def test_release_updates_every_versioned_lockfile(self) -> None:
        root = self.prepare_copy()

        PREPARE_RELEASE.prepare_release(root, RELEASE_VERSION)

        for relative_path, package_names in PREPARE_RELEASE.LOCKFILE_PACKAGES:
            lockfile = tomllib.loads((root / relative_path).read_text())
            for name in package_names:
                package = next(p for p in lockfile["package"] if p["name"] == name)
                self.assertEqual(package["version"], RELEASE_VERSION)


if __name__ == "__main__":
    unittest.main()
