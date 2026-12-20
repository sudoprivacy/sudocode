#!/usr/bin/env python3
"""Exercise the publisher and real installer through an interrupted local mirror."""

import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[2]
# The scode a release installs. It keeps every command line it is given beside
# itself, and answers `a2a` as the test asks.
SCODE = """#!/bin/sh
[ $# -eq 0 ] || printf '%s\\n' "$*" >> "$0.calls"
if [ "${1:-}" = a2a ]; then
    [ /dev/stdin -ef /dev/null ] || echo "standard input is not empty" >> "$0.calls"
    printf '%s' "${MIRROR_TEST_A2A_SAYS:-}"
    echo "error: unexpected argument" >&2
    exit "${MIRROR_TEST_A2A_EXIT:-0}"
fi
echo VERSION
"""


def main():
    with tempfile.TemporaryDirectory(prefix="scode-release-e2e-") as temporary:
        root = Path(temporary)
        public = root / "public"
        public.mkdir()
        requests = []

        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, directory=str(public), **kwargs)

            def log_message(self, *_args):
                pass

            def do_GET(self):
                requests.append(self.path.split("?")[0])
                super().do_GET()

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            exercise(root, public, server.server_port, requests)
        finally:
            server.shutdown()
            server.server_close()
            thread.join()
    print("release mirror interruption, retry, pinning and integrity checks passed")


def exercise(root, public, port, requests):
    shim = root / "bin"
    shim.mkdir()
    # Only the storage transport is faked. Both production entry points run
    # unchanged, including HTTP readback, SHA verification and tar extraction.
    (shim / "coscmd").write_text(
        """#!/usr/bin/env python3
import os, pathlib, shutil, sys
root = pathlib.Path(os.environ['MIRROR_TEST_ROOT'])
log = root / 'uploads.jsonl'
count = len(log.read_text().splitlines()) if log.exists() else 0
if count + 1 == int(os.environ.get('MIRROR_FAIL_AT', '0')):
    sys.exit(17)
assert sys.argv[1] == 'upload'
target = root / 'public' / sys.argv[3]
target.parent.mkdir(parents=True, exist_ok=True)
pending = target.with_suffix(target.suffix + '.pending')
shutil.copyfile(sys.argv[2], pending)
pending.replace(target)
with log.open('a') as stream:
    stream.write(sys.argv[3] + '\\n')
"""
    )
    (shim / "curl").write_text(
        """#!/usr/bin/env python3
import os, sys, urllib.request, urllib.error
args = sys.argv[1:]
url = args[-1]
base = os.environ['MIRROR_TEST_URL']
if os.environ.get('MIRROR_BLOCK_GITHUB') == '1' and 'github.com/' in url:
    raise RuntimeError('GitHub is unavailable in this region')
for remote, local in [
    ('https://api.github.com/repos/sudoprivacy/sudocode/releases', '/api'),
    ('https://github.com/sudoprivacy/sudocode/releases/download', '/github'),
    ('https://mirror.test', '')]:
    if url.startswith(remote + '/'):
        url = base + local + url[len(remote):]
        break
else:
    raise RuntimeError('unexpected external request: ' + url)
try:
    data = urllib.request.urlopen(url, timeout=10).read()
except urllib.error.HTTPError:
    sys.exit(22)
if '-o' in args:
    with open(args[args.index('-o') + 1], 'wb') as stream:
        stream.write(data)
else:
    sys.stdout.buffer.write(data)
"""
    )
    for path in shim.iterdir():
        path.chmod(0o755)
    env = {
        **os.environ,
        "PATH": str(shim) + os.pathsep + os.environ["PATH"],
        "MIRROR_TEST_ROOT": str(root),
        "MIRROR_TEST_URL": f"http://127.0.0.1:{port}",
        "SCODE_MIRROR": "https://mirror.test/sudocode/release/latest",
        "NO_COLOR": "1",
    }
    for name in ("SCODE_VERSION", "SCODE_INSTALL_DIR"):
        env.pop(name, None)

    def run(args, *, success=True, extra=None, stdin=None):
        result = subprocess.run(
            args, env={**env, **(extra or {})}, capture_output=True, text=True, timeout=60,
            input=stdin,
        )
        assert (result.returncode == 0) == success, result.stdout + result.stderr
        return result

    def prepare(version, *, is_bundle=False):
        dist = root / version
        dist.mkdir()
        for target in ("linux-x64", "linux-arm64", "macos-x64", "macos-arm64"):
            content = SCODE.replace("VERSION", version).encode()
            with tarfile.open(dist / f"scode-{target}.tar.gz", "w:gz") as archive:
                info = tarfile.TarInfo(f"scode-{target}/scode")
                info.size, info.mode = len(content), 0o755
                archive.addfile(info, io.BytesIO(content))
        for arch in ("x64", "arm64"):
            (dist / f"scode-windows-{arch}.zip").write_bytes(version.encode())
        (dist / f"scode_{version[1:]}_amd64.deb").write_bytes(version.encode())
        if is_bundle:
            for arch in ("x64", "arm64"):
                shutil.copyfile(
                    dist / f"scode-linux-{arch}.tar.gz",
                    dist / f"scode-linux-{arch}-bundle.tar.gz",
                )
            (dist / f"scode_{version[1:]}_arm64.deb").write_bytes(version.encode())
        checksums = "".join(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
            for path in sorted(dist.iterdir())
        )
        (dist / "SHA256SUMS.txt").write_text(checksums)
        github = public / "github" / version
        shutil.copytree(dist, github)
        tags = public / "api/tags"
        tags.mkdir(parents=True, exist_ok=True)
        (tags / version).write_text(json.dumps({"tag_name": version}))
        (public / "api/latest").write_text(json.dumps({"tag_name": version}))

    def publish(phase, version, **kwargs):
        return run(
            [
                "python3", str(ROOT / "scripts/publish_release_mirror.py"), phase,
                "--version", version, "--dist", str(root / version),
                "--installer", str(ROOT / "install.sh"),
                "--public-base", env["MIRROR_TEST_URL"],
            ],
            **kwargs,
        )

    installed = root / "installed"

    def install(expected, *flags, success=True, extra=None):
        result = run(
            ["sh", str(ROOT / "install.sh"), "--prefix", str(installed), "--no-sudo", *flags],
            success=success, extra=extra,
        )
        if success:
            assert run([str(installed / "scode")]).stdout.strip() == expected
        return result

    def uploads():
        return (root / "uploads.jsonl").read_text().splitlines()

    pointer = public / "sudocode/release/latest/version.txt"
    prepare("v0.2.31")
    # Before migration there is no pointer: use the same GitHub version for both files.
    install("v0.2.31")
    install("v0.2.31", "--version", "v0.2.31")
    publish("stage", "v0.2.31")
    assert not pointer.exists()
    publish("promote", "v0.2.31")
    requests.clear()
    install("v0.2.31", extra={"MIRROR_BLOCK_GITHUB": "1"})
    assert all(not path.startswith(("/api/", "/github/")) for path in requests)
    prepare("v0.2.32", is_bundle=True)
    dist = root / "v0.2.32"
    manifest = dist / "SHA256SUMS.txt"
    original_manifest = manifest.read_text()
    before = len(uploads())
    extra = dist / "scode-unrecognized.tar.gz"
    extra.write_bytes(b"unexpected archive")
    manifest.write_text(
        original_manifest + f"{hashlib.sha256(extra.read_bytes()).hexdigest()}  {extra.name}\n"
    )
    assert "release artifact set differs" in publish("stage", "v0.2.32", success=False).stderr
    extra.unlink()
    for missing in ("scode-linux-arm64.tar.gz", "scode-linux-arm64-bundle.tar.gz", "scode_0.2.32_arm64.deb"):
        manifest.write_text("".join(
            line for line in original_manifest.splitlines(True)
            if missing not in line
        ))
        assert "release artifact set differs" in publish("stage", "v0.2.32", success=False).stderr
    manifest.write_text(original_manifest)
    assert len(uploads()) == before, "invalid manifests must fail before uploading"
    bundle = dist / "scode-linux-arm64-bundle.tar.gz"
    original_bundle = bundle.read_bytes()
    bundle.write_bytes(b"corrupt bundle")
    assert "local checksum mismatch" in publish("stage", "v0.2.32", success=False).stderr
    assert len(uploads()) == before
    bundle.write_bytes(original_bundle)
    before = len(uploads())
    publish("stage", "v0.2.32", success=False, extra={"MIRROR_FAIL_AT": str(before + 4)})
    staged = uploads()[before:]
    assert len(staged) == 3
    requests.clear()
    install("v0.2.31")
    assert "/api/latest" not in requests
    assert "/sudocode/release/v0.2.31/SHA256SUMS.txt" in requests
    publish("promote", "v0.2.32", success=False)
    assert pointer.read_text().strip() == "v0.2.31"
    publish("stage", "v0.2.32")
    assert all(uploads().count(key) == 1 for key in staged), "retry replaced matching assets"
    # Even interruption after the new installer upload leaves a complete old release.
    publish("promote", "v0.2.32", success=False, extra={"MIRROR_FAIL_AT": str(len(uploads()) + 2)})
    install("v0.2.31")
    publish("promote", "v0.2.32")
    assert (public / "sudocode/release/v0.2.32" / bundle.name).read_bytes() == original_bundle
    install("v0.2.32")
    install("v0.2.31", "--version", "v0.2.31")
    publish("promote", "v0.2.31")
    assert pointer.read_text().strip() == "v0.2.32", "old retry rolled latest backward"
    install("v0.2.32")
    target_os = "macos" if platform.system() == "Darwin" else "linux"
    arch = "arm64" if platform.machine() in ("arm64", "aarch64") else "x64"
    archive = public / f"sudocode/release/v0.2.32/scode-{target_os}-{arch}.tar.gz"
    archive.write_bytes(b"corrupt mirror")
    result = install(None, success=False)
    assert "checksum mismatch" in result.stderr
    assert run([str(installed / "scode")]).stdout.strip() == "v0.2.32"
    result = publish("stage", "v0.2.32", success=False)
    assert "refusing to replace immutable object" in result.stderr
    assert pointer.read_text().strip() == "v0.2.32"
    # An scode older than the first with `a2a update` reads those words as a
    # prompt. Every install above was of one: none was given anything but the
    # version check.
    assert set(calls(installed)) == {"--version"}, calls(installed)
    attachments(root, public, run, prepare, f"scode-{target_os}-{arch}.tar.gz")


def calls(directory):
    record = directory / "scode.calls"
    return record.read_text().splitlines() if record.exists() else []


def attachments(root, public, run, prepare, archive):
    """From the first release that can, the installed scode moves what is attached."""
    moved = "agent network attachments: moved to this version's bridge\n  Start a new session.\n"

    def install(directory, version, *, success=True, extra=None, piped=False):
        flags = ["--prefix", str(directory), "--no-sudo", "--version", version]
        if piped:
            # As `curl ... | sh` runs it: the shell reads the script from its input.
            return run(["sh", "-s", "--", *flags], success=success, extra=extra,
                       stdin=(ROOT / "install.sh").read_text())
        return run(["sh", str(ROOT / "install.sh"), *flags], success=success, extra=extra)

    for version, asked in [
        ("v0.2.46", False), ("v0.2.47-rc.1", True), ("v0.2.47", True),
        ("v0.2.100", True), ("v0.10.0", True), ("v1.0.0", True),
    ]:
        prepare(version)
        directory = root / f"attached-{version}"
        result = install(directory, version, extra={"MIRROR_TEST_A2A_SAYS": moved})
        expected = ["--version", "a2a update --plain"] if asked else ["--version"]
        assert calls(directory) == expected, (version, calls(directory))
        # What scode says is shown after the install is reported as working.
        assert result.stdout.endswith(f"{version}\n" + (moved if asked else "")), result.stdout
        assert "unexpected argument" not in result.stderr, result.stderr

    directory = root / "attached-v0.2.47"
    # A step that fails, or an scode that does not know the command, leaves a good install.
    result = install(directory, "v0.2.47", extra={"MIRROR_TEST_A2A_EXIT": "2"})
    assert result.stdout.endswith("v0.2.47\n"), result.stdout
    assert "unexpected argument" not in result.stderr, result.stderr
    # The step cannot read the script the shell is still running.
    install(directory, "v0.2.47", piped=True)
    assert calls(directory) == ["--version", "a2a update --plain"] * 3, calls(directory)
    # A release that does not install moves nothing with the scode that is still there.
    prepare("v0.2.48")
    (public / "github/v0.2.48" / archive).write_bytes(b"corrupt release")
    result = install(directory, "v0.2.48", success=False)
    assert "checksum mismatch" in result.stderr, result.stderr
    assert calls(directory) == ["--version", "a2a update --plain"] * 3, calls(directory)


if __name__ == "__main__":
    main()
