#!/usr/bin/env python3
"""Evaluate host-system flake derivations in independent Nix processes."""

import json
import subprocess
import sys


def evaluate(reference, *arguments):
    return subprocess.check_output(
        ["nix", "eval", "--impure", reference, *arguments], text=True
    ).strip()


def evaluate_json(reference, *arguments):
    try:
        return json.loads(evaluate(reference, *arguments, "--json"))
    except json.JSONDecodeError as error:
        raise ValueError(f"Invalid JSON from {reference}: {error}") from error


def main():
    system = evaluate_json("--expr", "builtins.currentSystem")
    for output in ("packages", "checks", "devShells"):
        reference = f".#{output}.{system}"
        names = evaluate_json(reference, "--apply", "builtins.attrNames")
        for name in names:
            target = f"{reference}.{json.dumps(name)}"
            print(f"Checking {target}", flush=True)
            path = evaluate(
                target,
                "--apply",
                'value: if builtins.isAttrs value && value.type or null == "derivation" then value.drvPath else throw "Expected a derivation"',
                "--raw",
            )
            print(path, flush=True)
    modules = evaluate_json(
        ".#nixosModules",
        "--apply",
        "modules: builtins.all (module: builtins.isFunction module || builtins.isAttrs module) (builtins.attrValues modules)",
    )
    if modules is not True:
        raise ValueError("NixOS modules must be functions or attribute sets")


if __name__ == "__main__":
    try:
        main()
    except (OSError, subprocess.CalledProcessError, ValueError) as error:
        sys.exit(f"Flake evaluation failed: {error}")
