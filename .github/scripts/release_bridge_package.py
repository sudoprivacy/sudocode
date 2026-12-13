"""Check that a built scode carries the A2A bridge package of its own commit.

`scode a2a setup` unpacks the package built into scode under the user's home
and verifies it before it sets anything up. This runs that entry point in an
empty home with a stand-in for Node.js that reports a version and does nothing
else, so setup stops right after unpacking: nothing is registered and nothing
is contacted. The unpacked package is then verified by its own `--verify`
under the real Node.js.

Usage: release_bridge_package.py <scode> [--commit <sha>]
"""

import argparse
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile


def stand_in(directory):
    """A `node` that answers `--version` and fails anything else."""
    if os.name == "nt":
        path = directory / "node.cmd"
        path.write_text('@echo off\nif "%~1"=="--version" (\n  echo v22.0.0\n  exit /b 0\n)\nexit /b 1\n',
                        encoding="ascii", newline="\r\n")
    else:
        path = directory / "node"
        path.write_text('#!/bin/sh\n[ "$1" = "--version" ] && echo v22.0.0 && exit 0\nexit 1\n', encoding="ascii")
        path.chmod(0o755)
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", type=pathlib.Path)
    parser.add_argument("--commit", help="the commit scode was built from (default: HEAD)")
    args = parser.parse_args()
    binary = args.binary.resolve()
    commit = args.commit or subprocess.run(
        ["git", "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
    node = shutil.which("node")
    if not node:
        sys.exit("release_bridge_package: node is required on this runner")
    with tempfile.TemporaryDirectory() as scratch:
        scratch = pathlib.Path(scratch).resolve()
        home = scratch / "home"
        home.mkdir()
        setup = subprocess.run(
            [str(binary), "a2a", "setup", "claude", "--node", str(stand_in(scratch))],
            env={**os.environ, "HOME": str(home), "USERPROFILE": str(home)},
            capture_output=True, text=True, check=False)
        package = home.joinpath(".local", "share", "sudocode", "acp", "versions", commit,
                                "node_modules", "@sudocode", "acp")
        entry = package / "dist" / "server.cjs"
        if not entry.is_file():
            sys.exit(f"release_bridge_package: {binary.name} did not unpack a bridge package for {commit}:\n"
                     f"{setup.stdout}{setup.stderr}")
        subprocess.run([node, str(entry), "--verify"], check=True)
    print(f"{binary.name}: carries the bridge package of {commit}")


if __name__ == "__main__":
    main()
