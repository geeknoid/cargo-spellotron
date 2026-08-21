#!/usr/bin/env python3

import argparse
import hashlib
import json
import pathlib
import subprocess


def run(*arguments: str, capture: bool = False) -> str:
    result = subprocess.run(
        arguments,
        check=True,
        text=True,
        stdout=subprocess.PIPE if capture else None,
    )
    return result.stdout if capture else ""


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--allow-dirty", action="store_true")
    arguments = parser.parse_args()

    root = pathlib.Path(__file__).resolve().parents[2]
    lock = root / "Cargo.lock"
    fingerprint = root / "crates/cargo-spellotron-lib/cache-inputs/Cargo.lock.sha256"
    expected = hashlib.sha256(lock.read_bytes()).hexdigest()
    actual = fingerprint.read_text(encoding="utf-8").strip()
    if actual != expected:
        raise SystemExit(f"{fingerprint.relative_to(root)} does not match Cargo.lock")

    package_files = run(
        "cargo",
        "package",
        "-p",
        "cargo-spellotron-lib",
        "--list",
        *(["--allow-dirty"] if arguments.allow_dirty else []),
        capture=True,
    ).splitlines()
    required = "cache-inputs/Cargo.lock.sha256"
    if required not in package_files:
        raise SystemExit(f"cargo-spellotron-lib package omits {required}")

    metadata = json.loads(run("cargo", "metadata", "--format-version", "1", "--locked", "--no-deps", capture=True))
    members = set(metadata["workspace_members"])
    excluded = [
        package["name"]
        for package in metadata["packages"]
        if package["id"] in members and package["publish"] == []
    ]
    command = ["cargo", "package", "--workspace", "--locked"]
    for name in excluded:
        command.extend(["--exclude", name])
    if arguments.allow_dirty:
        command.append("--allow-dirty")
    run(*command)


if __name__ == "__main__":
    main()
