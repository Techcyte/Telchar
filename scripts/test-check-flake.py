#!/usr/bin/env python3
"""Exercise isolated flake evaluation through the Nix CLI."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check-flake.py").resolve()


class FlakeEvaluationTests(unittest.TestCase):
    def evaluate(self, check, module="{}"):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            root.joinpath("flake.nix").write_text(
                "{ outputs = { self }: let system = builtins.currentSystem; "
                'package = builtins.derivation { name = "evaluation-fixture"; '
                'inherit system; builder = "/bin/sh"; }; in { '
                "packages.${system}.default = package; "
                f"checks.${{system}}.contract = {check}; "
                "devShells.${system}.default = package; "
                f"nixosModules.default = {module}; "
                "}; }"
            )
            environment = os.environ.copy()
            environment["NIX_CONFIG"] = "experimental-features = nix-command flakes"
            return subprocess.run(
                ["python3", str(SCRIPT)],
                cwd=root,
                env=environment,
                capture_output=True,
                text=True,
                check=False,
            )

    def test_evaluates_packages_checks_shells_and_modules(self):
        result = self.evaluate("package")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Checking .#checks.", result.stdout)

    def test_rejects_failed_derivation(self):
        result = self.evaluate('throw "fixture evaluation failure"')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("fixture evaluation failure", result.stderr)

    def test_rejects_non_derivation(self):
        result = self.evaluate('{ drvPath = "/not-a-derivation"; }')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Expected a derivation", result.stderr)

    def test_rejects_invalid_module(self):
        result = self.evaluate("package", "42")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("NixOS modules must be functions or attribute sets", result.stderr)


if __name__ == "__main__":
    unittest.main()
