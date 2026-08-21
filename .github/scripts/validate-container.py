#!/usr/bin/env python3

"""Validate the GHCR container publishing infrastructure for `spellotron`.

The image is `ghcr.io/geeknoid/spellotron`, built from the repository Dockerfile
for `linux/amd64` and `linux/arm64`. This script checks the two halves of the
promise the release infrastructure makes: that the Dockerfile is labelled with
its source and runs unprivileged, that the release workflow has a gated job which
authenticates to GHCR with the workflow token, publishes every required tag, and
attaches provenance to the pushed digest, and that ordinary CI has a validation
path that never pushes. It builds nothing and contacts no registry.
"""

from __future__ import annotations

import pathlib

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]
IMAGE = "ghcr.io/geeknoid/spellotron"
REQUIRED_PLATFORMS = {"linux/amd64", "linux/arm64"}


def load_yaml(path: pathlib.Path) -> dict:
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def flatten(value) -> str:
    """A string view of a nested with/tags/labels value, for substring checks."""
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        return "\n".join(flatten(item) for item in value)
    if isinstance(value, dict):
        return "\n".join(f"{key}={flatten(item)}" for key, item in value.items())
    return str(value)


def validate_dockerfile(problems: list[str]) -> None:
    text = (ROOT / "Dockerfile").read_text(encoding="utf-8")
    if f'org.opencontainers.image.source="https://github.com/geeknoid/spellotron"' not in text:
        problems.append("Dockerfile does not label the image with its source repository")
    if 'org.opencontainers.image.title="spellotron"' not in text:
        problems.append("Dockerfile does not title the image 'spellotron'")
    if "ARG VERSION" not in text:
        problems.append("Dockerfile takes no VERSION build argument")
    if "USER spellotron" not in text:
        problems.append("Dockerfile does not drop to an unprivileged user")
    if 'ENTRYPOINT ["spellotron"]' not in text:
        problems.append("Dockerfile entrypoint is not spellotron")


def find_step(job: dict, action_prefix: str) -> dict | None:
    for step in job.get("steps", []):
        if isinstance(step, dict) and step.get("uses", "").startswith(action_prefix):
            return step
    return None


def validate_release_job(problems: list[str]) -> None:
    workflow = load_yaml(ROOT / ".github" / "workflows" / "release.yml")

    # The whole workflow is tag-triggered, which is what makes the container job gated.
    triggers = workflow.get(True, workflow.get("on", {}))
    if "push" not in triggers or "tags" not in triggers["push"]:
        problems.append("release.yml is not gated on tag pushes")

    job = workflow.get("jobs", {}).get("publish-container")
    if job is None:
        problems.append("release.yml has no publish-container job")
        return

    if job.get("permissions", {}).get("packages") != "write":
        problems.append("publish-container lacks packages: write permission")
    if job.get("environment") != "release":
        problems.append("publish-container is not bound to the gated release environment")

    login = find_step(job, "docker/login-action")
    if login is None:
        problems.append("publish-container never logs in to a registry")
    else:
        params = login.get("with", {})
        if params.get("registry") != "ghcr.io":
            problems.append("publish-container does not log in to ghcr.io")
        if "secrets.GITHUB_TOKEN" not in flatten(params.get("password", "")) and \
                "github.token" not in flatten(params.get("password", "")).lower():
            problems.append("publish-container does not authenticate with the workflow GITHUB_TOKEN")

    meta = find_step(job, "docker/metadata-action")
    if meta is None:
        problems.append("publish-container computes no image metadata")
    else:
        params = meta.get("with", {})
        if IMAGE not in flatten(params.get("images", "")):
            problems.append(f"publish-container does not target {IMAGE}")
        tags = flatten(params.get("tags", ""))
        for required in ("{{version}}", "{{major}}.{{minor}}", "{{major}}", "latest"):
            if required not in tags:
                problems.append(f"publish-container is missing the {required!r} tag")

    build = find_step(job, "docker/build-push-action")
    if build is None:
        problems.append("publish-container never builds the image")
    else:
        params = build.get("with", {})
        platforms = set(flatten(params.get("platforms", "")).replace(",", "\n").split())
        if not REQUIRED_PLATFORMS <= platforms:
            problems.append(f"publish-container does not build {sorted(REQUIRED_PLATFORMS)}")
        if str(params.get("push")).lower() != "true":
            problems.append("publish-container does not push on a tag release")

    attest = find_step(job, "actions/attest-build-provenance")
    if attest is None:
        problems.append("publish-container attaches no provenance to the published image")
    elif "digest" not in flatten(attest.get("with", {}).get("subject-digest", "")):
        problems.append("publish-container provenance is not bound to the build digest")


def validate_ci_job(problems: list[str]) -> None:
    workflow = load_yaml(ROOT / ".github" / "workflows" / "main.yml")
    job = workflow.get("jobs", {}).get("container")
    if job is None:
        problems.append("main.yml has no container validation job")
        return

    # The CI path must never be able to push: no registry login, no push=true.
    if find_step(job, "docker/login-action") is not None:
        problems.append("the CI container job logs in to a registry, which it must not")
    for step in job.get("steps", []):
        if isinstance(step, dict) and step.get("uses", "").startswith("docker/build-push-action"):
            if str(step.get("with", {}).get("push")).lower() == "true":
                problems.append("the CI container job pushes the image, which it must not")

    body = flatten(job)
    if "validate-container.py" not in body:
        problems.append("the CI container job does not run the container validation script")


def main() -> None:
    problems: list[str] = []
    validate_dockerfile(problems)
    validate_release_job(problems)
    validate_ci_job(problems)

    if problems:
        raise SystemExit("container packaging validation failed:\n  " + "\n  ".join(problems))

    print(f"validated the {IMAGE} container publishing infrastructure")


if __name__ == "__main__":
    main()
