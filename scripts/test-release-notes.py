#!/usr/bin/env python3

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
RELEASE_WORKFLOW = REPOSITORY_ROOT / ".github" / "workflows" / "release.yml"


class ReleaseNotesTests(unittest.TestCase):
    def test_release_workflow_passes_multiline_image_notes(self) -> None:
        for suffix in ("", "-alpha.1", "-beta.2", "-rc.1"):
            with self.subTest(suffix=suffix):
                self.check_release_arguments("2026.9.1" + suffix)

    def check_release_arguments(self, version: str) -> None:
        workflow = RELEASE_WORKFLOW.read_text()
        script = workflow.split("      - name: Create draft GitHub release\n", 1)[1]
        script = script.split("\n      - name: Publish release images\n", 1)[0]
        shell = script.split("        run: |\n", 1)[1]
        shell = "\n".join(line[10:] for line in shell.splitlines())

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            arguments = root / "arguments"
            gh = root / "gh"
            gh.write_text(
                f"#!{sys.executable}\n"
                "import os, pathlib, sys\n"
                "pathlib.Path(os.environ['CAPTURED_ARGUMENTS']).write_bytes(\n"
                "    b''.join(os.fsencode(arg) + b'\\0' for arg in sys.argv[1:]))\n"
            )
            gh.chmod(0o755)
            subprocess.run(
                ["bash", "-eu", "-o", "pipefail", "-c", shell],
                check=True,
                env={
                    "CAPTURED_ARGUMENTS": str(arguments),
                    "GITHUB_SHA": "0123456789abcdef",
                    "PATH": f"{root}:{os.environ['PATH']}",
                    "RELEASE_VERSION": version,
                },
            )

            values = arguments.read_bytes().split(b"\0")
            self.assertEqual(b"--prerelease" in values, "-" in version)
            self.assertEqual(b"--latest=false" in values, "-" in version)
            notes = values[values.index(b"--notes") + 1].decode()
            self.assertEqual(
                notes,
                "OCI images:\n"
                f"- ghcr.io/techcyte/telchar:{version}\n"
                f"- ghcr.io/techcyte/telchar-nomad-worker:{version}\n"
                f"- ghcr.io/techcyte/telchar-nix-daemon:{version}\n"
                f"- ghcr.io/techcyte/telchar-ssh-ingress:{version}",
            )


if __name__ == "__main__":
    unittest.main()
