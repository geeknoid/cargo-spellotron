#!/usr/bin/env python3
"""Verify that every Cargo ``-p`` value in workflow files names a workspace package."""

import pathlib
import re
import sys

CARGO_P = re.compile(r"\bcargo\s+\S+\s+.*?-p\s+(\S+)")
PACKAGE_NAME = re.compile(r'^\s*name\s*=\s*"([^"]+)"', re.MULTILINE)

root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(".")

# Collect workspace package names from Cargo.toml files under crates/.
packages: set[str] = set()
for manifest in (root / "crates").rglob("Cargo.toml"):
    text = manifest.read_text(encoding="utf-8")
    match = PACKAGE_NAME.search(text)
    if match:
        packages.add(match.group(1))

if not packages:
    raise SystemExit("no workspace packages found — check the repository root")

failures: list[str] = []
for path in sorted((root / ".github").rglob("*.yml")):
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        stripped = line.strip()
        if stripped.startswith("#"):
            continue
        for match in CARGO_P.finditer(stripped):
            spec = match.group(1).strip('"').strip("'")
            if spec.startswith("$") or spec.startswith("{"):
                continue
            if spec not in packages:
                failures.append(f"{path}:{number}: -p {spec} does not name a workspace package (known: {', '.join(sorted(packages))})")

if failures:
    raise SystemExit("\n".join(failures))
