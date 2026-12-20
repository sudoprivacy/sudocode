"""Optionally seed a cold Cargo cache with only the locked nexus-vfs snapshot."""

import os
from pathlib import Path
import subprocess
import tempfile

from vfs_search_cache import UPSTREAM, pin


# Cargo's Git cache key for UPSTREAM on the pinned toolchain. This optimization
# is optional: a changed layout just makes Cargo perform its usual fetch.
CACHE_KEY = "nexus-vfs-7ba64754d4a09694"


def main():
    revision = pin(Path(__file__).resolve().parents[2])
    home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    db = home / "git" / "db" / CACHE_KEY
    if db.exists() or db.is_symlink():
        print("Existing nexus-vfs cache left untouched. Cargo will resolve the locked revision.")
        return

    db.parent.mkdir(parents=True, exist_ok=True)
    # Publish only a verified, complete bare repository, on the same filesystem.
    with tempfile.TemporaryDirectory(dir=db.parent) as temporary:
        stage = Path(temporary) / "snapshot"
        subprocess.run(["git", "init", "--bare", "--quiet", str(stage)], check=True)
        git = ["git", "-C", str(stage)]
        ref = f"refs/commit/{revision}"
        subprocess.run([*git, "fetch", "--no-tags", "--depth=1", UPSTREAM, f"{revision}:{ref}"], check=True)
        actual = subprocess.check_output([*git, "rev-parse", "--verify", ref + "^{commit}"], text=True).strip()
        if actual != revision:
            raise RuntimeError("Fetched nexus-vfs commit differs from Cargo.lock")
        subprocess.run([*git, "update-ref", "--no-deref", "HEAD", revision], check=True)
        subprocess.run([*git, "fsck", "--full", "--no-dangling"], check=True)
        try:
            stage.rename(db)
        except OSError:
            if not db.exists():
                raise
            print("Another process populated the cache. Leaving it untouched.")
            return
    print(f"Fetched the locked nexus-vfs snapshot {revision} into {db}")


if __name__ == "__main__":
    main()
