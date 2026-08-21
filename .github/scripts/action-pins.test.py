#!/usr/bin/env python3

import pathlib
import re
import sys


def check_pins(root: pathlib.Path) -> list[str]:
    reference_re = re.compile(r"^\s*uses:\s*([^#\s]+)(?:\s+#.*)?$")
    sha_re = re.compile(r"^[0-9a-f]{40}$")
    failures = []

    action = root / "action.yml"
    paths = [action] if action.exists() else []
    paths.extend((root / ".github").rglob("*.yml"))

    for path in paths:
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            match = reference_re.match(line)
            if not match:
                continue
            reference = match.group(1)
            if reference.startswith(("./", "docker://")):
                continue
            _, separator, revision = reference.rpartition("@")
            if not separator or not sha_re.fullmatch(revision):
                failures.append(f"{path}:{number}: action is not pinned to a full commit SHA: {reference}")

    return failures


if __name__ == "__main__":
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(".")
    failures = check_pins(root)
    if failures:
        raise SystemExit("\n".join(failures))
