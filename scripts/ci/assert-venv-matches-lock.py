#!/usr/bin/env python3
"""Fail when the running interpreter's venv drifts from a Poetry lock.

`poetry sync` makes the venv equal the lock; this script is the independent
observation that it did, so a restored cache, a stray `pip install` or a
resolver quirk cannot silently put Pillow, yarl or any other locked package
back into an advisory range.

Checks, for the platform this runs on (PEP 508 markers evaluated against the
running interpreter):
  * every installed distribution that the lock lists must be at the locked
    version;
  * every locked package the platform needs (non-optional groups) must be
    installed;
  * no installed distribution may be absent from the lock, except the build
    tooling in BUILD_TOOLING (PyInstaller is pip-installed after the sync).

Usage (from the venv, e.g. via `poetry run`):
    assert-venv-matches-lock.py python-bridge/poetry.lock [--groups main,dev]

Exit 0 conforms, 1 drift, 2 usage or unreadable input.
"""
from __future__ import annotations

import argparse
import re
import sys
import tomllib
from importlib import metadata
from pathlib import Path

from packaging.markers import Marker

# Installed by the workflow after the sync, or by the interpreter itself.
BUILD_TOOLING = {
    "pip",
    "setuptools",
    "wheel",
    "pyinstaller",
    "pyinstaller-hooks-contrib",
    "altgraph",
    "macholib",
    "pefile",
    "pywin32-ctypes",
}


def norm(name: str) -> str:
    return re.sub(r"[-_.]+", "-", name).lower()


def installed_distributions() -> dict[str, str]:
    out: dict[str, str] = {}
    for dist in metadata.distributions():
        name = dist.metadata["Name"]
        if name:
            out[norm(name)] = dist.version
    return out


# Poetry serialises its never-satisfiable EmptyMarker as this literal, which is
# not PEP 508 and which `packaging` refuses to parse.
POETRY_EMPTY_MARKER = "<empty>"


def _evaluate(marker: str, env: dict[str, str] | None) -> bool:
    if marker.strip() == POETRY_EMPTY_MARKER:
        return False
    return Marker(marker).evaluate(env)


def _applies(markers, groups: set[str], env: dict[str, str] | None) -> bool:
    """Does a lock entry's `markers` select it for any of `groups`?"""
    if not markers:
        return True
    if isinstance(markers, str):
        return _evaluate(markers, env)
    # Poetry writes only groups whose marker is not "any": a group listed in
    # `groups` but absent from the table applies unconditionally.
    return any(g not in markers or _evaluate(markers[g], env) for g in groups)


def check(
    lock: dict,
    installed: dict[str, str],
    groups: set[str],
    env: dict[str, str] | None = None,
) -> list[str]:
    problems: list[str] = []
    # A lock may list one name several times, each version behind a disjoint
    # platform marker (torch 2.11.0 vs 2.11.0+cu128). The locked version of a
    # name is therefore the one(s) whose marker selects this platform; only
    # when none does are all of its versions accepted.
    all_versions: dict[str, set[str]] = {}
    selected_versions: dict[str, set[str]] = {}
    required: set[str] = set()
    # Path dependencies are installed from a sibling checkout's HEAD, so their
    # version is the sibling's own and is not a property of this lock.
    path_deps: set[str] = set()
    for pkg in lock["package"]:
        name = norm(pkg["name"])
        markers = pkg.get("markers")
        pkg_groups = set(pkg.get("groups", ["main"]))
        in_groups = pkg_groups & groups
        all_versions.setdefault(name, set()).add(pkg["version"])
        # Select by the requested groups; an entry in none of them is judged
        # by its own groups (it may still be installed, e.g. by another sync).
        if _applies(markers, in_groups or pkg_groups, env):
            selected_versions.setdefault(name, set()).add(pkg["version"])
        if pkg.get("source", {}).get("type") in ("directory", "file"):
            path_deps.add(name)
        if in_groups and _applies(markers, in_groups, env):
            required.add(name)
    locked = {
        name: " or ".join(sorted(selected_versions.get(name) or versions))
        for name, versions in all_versions.items()
    }
    for name, versions in sorted(all_versions.items()):
        allowed = selected_versions.get(name) or versions
        have = installed.get(name)
        if have is not None and have not in allowed and name not in path_deps:
            problems.append(f"{name}: installed {have}, lock {locked[name]}")
    for name in sorted(required - installed.keys()):
        problems.append(f"{name}: locked {locked[name]} but not installed")
    for name in sorted(installed.keys() - locked.keys() - BUILD_TOOLING):
        problems.append(f"{name}: installed {installed[name]} but not in the lock")
    return problems


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("lock", type=Path)
    ap.add_argument("--groups", default="main,dev")
    args = ap.parse_args(argv)
    try:
        lock = tomllib.loads(args.lock.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as exc:
        print(f"cannot read {args.lock}: {exc}", file=sys.stderr)
        return 2
    problems = check(lock, installed_distributions(), set(args.groups.split(",")))
    if problems:
        print(f"venv does not match {args.lock}:", file=sys.stderr)
        for p in problems:
            print(f"  {p}", file=sys.stderr)
        return 1
    print(f"venv matches {args.lock} ({len(lock['package'])} locked packages)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
