#!/usr/bin/env python3
"""ART-TOOLCHAIN: the Dockerfiles and CI name the same toolchain versions.

rust-toolchain.toml pins Rust. rustup honours it over the server image's tag, so
a stale tag does not break the build; it only misstates the compiler and costs
every image build a toolchain download. The console image's stages must share
one node image whose major version is the one CI tests the console with.
"""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gatelib import REPOSITORY_ROOT, Gate  # noqa: E402

SERVER_DOCKERFILE = "deploy/docker/Dockerfile"
CONSOLE_DOCKERFILE = "deploy/docker/Dockerfile.console"

RUST_IMAGE = re.compile(r"^FROM\s+rust:(\d+\.\d+\.\d+)", re.MULTILINE)
NODE_IMAGE = re.compile(r"^FROM\s+(node:(\d+)\S*)", re.MULTILINE)
WORKFLOW_TOOLCHAIN = re.compile(r"^\s*toolchain:\s*['\"]?([^'\"\s#]+)", re.MULTILINE)
WORKFLOW_NODE = re.compile(r"^\s*node-version:\s*['\"]?(\d+)", re.MULTILINE)


def main(gate: Gate) -> None:
    workflows = {path.name: path.read_text() for path in sorted((REPOSITORY_ROOT / ".github/workflows").glob("*.yml"))}

    channel = str(tomllib.loads((REPOSITORY_ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"])
    gate.context["rust"] = channel

    images = RUST_IMAGE.findall((REPOSITORY_ROOT / SERVER_DOCKERFILE).read_text())
    gate.require(f"{SERVER_DOCKERFILE} builds from a versioned rust image", bool(images))
    gate.check(f"{SERVER_DOCKERFILE} builds from rust:{channel}", all(tag == channel for tag in images), images)

    # The fuzz job installs nightly on purpose; nothing it builds ships.
    stale = sorted(f"{name}: {value}" for name, text in workflows.items()
                   for value in WORKFLOW_TOOLCHAIN.findall(text) if value not in (channel, "nightly"))
    gate.check(f"every CI toolchain pin is {channel}", not stale, stale)

    nodes = NODE_IMAGE.findall((REPOSITORY_ROOT / CONSOLE_DOCKERFILE).read_text())
    gate.require(f"{CONSOLE_DOCKERFILE} builds from a node image", bool(nodes))
    references = sorted({reference for reference, _ in nodes})
    gate.check(f"every stage of {CONSOLE_DOCKERFILE} uses the same node image", len(references) == 1, references)
    major = nodes[0][1]
    gate.context["node"] = major

    tested = sorted(f"{name}: {value}" for name, text in workflows.items() for value in WORKFLOW_NODE.findall(text))
    gate.require("CI installs Node.js", bool(tested))
    differing = [pin for pin in tested if not pin.endswith(f": {major}")]
    gate.check(f"CI tests the console with the image's Node.js {major}", not differing, differing)


if __name__ == "__main__":
    Gate("ART-TOOLCHAIN", "one Rust and one Node.js version per artifact").run(main)
