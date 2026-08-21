#!/usr/bin/env python3

"""Validate the publishable npm artifact for `spellotron` without publishing it.

The npm package is a pure-Node launcher with no runtime dependencies, so the
publishable tarball can be assembled and inspected entirely offline. This script
checks that the manifest names the package `spellotron`, wires the `spellotron`
command to the launcher, declares no dependencies, and that `npm pack` would ship
the launcher and nothing extraneous — no tests, and no `node_modules`.
"""

from __future__ import annotations

import json
import pathlib
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[2]
NPM = ROOT / "spellotron" / "packaging" / "npm"

REQUIRED_FILES = {
    "package.json",
    "LICENSE",
    "README.md",
    "bin/spellotron.js",
    "lib/launcher.js",
    "lib/release.js",
}
FORBIDDEN_PREFIXES = ("node_modules/", "test/")


def main() -> None:
    problems: list[str] = []

    manifest = json.loads((NPM / "package.json").read_text(encoding="utf-8"))
    if manifest.get("name") != "spellotron":
        problems.append(f"package name is {manifest.get('name')!r}, not 'spellotron'")
    if manifest.get("bin", {}).get("spellotron") != "bin/spellotron.js":
        problems.append("the `spellotron` bin is not wired to bin/spellotron.js")
    if manifest.get("dependencies"):
        problems.append(f"the launcher should have no runtime dependencies: {manifest['dependencies']!r}")
    if "node" not in manifest.get("engines", {}):
        problems.append("package.json does not declare a Node engine range")
    if manifest.get("license") != "MIT":
        problems.append(f"package license is {manifest.get('license')!r}, not 'MIT'")

    shebang = (NPM / "bin" / "spellotron.js").read_text(encoding="utf-8").splitlines()[0]
    if not shebang.startswith("#!/usr/bin/env node"):
        problems.append("bin/spellotron.js is missing its Node shebang")

    packed = subprocess.run(
        ["npm", "pack", "--dry-run", "--json"],
        cwd=NPM,
        check=True,
        text=True,
        capture_output=True,
    )
    report = json.loads(packed.stdout)
    files = {entry["path"] for entry in report[0]["files"]}

    missing = REQUIRED_FILES - files
    if missing:
        problems.append(f"npm pack would omit required files: {sorted(missing)!r}")
    for path in files:
        if path.startswith(FORBIDDEN_PREFIXES):
            problems.append(f"npm pack would ship an artifact it should not: {path}")

    if problems:
        raise SystemExit("npm packaging validation failed:\n  " + "\n  ".join(problems))

    print(f"validated publishable npm package {report[0]['filename']} with {len(files)} files")


if __name__ == "__main__":
    main()
