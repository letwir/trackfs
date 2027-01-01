"""Opt-in exact size metadata; audio is never stored in the index.

The database is trusted local state in an operator-owned private directory.
Only the Rust helper writes; Python opens a short-lived read-only connection.
"""

import hashlib
import json
import logging
import os
from pathlib import Path
import shutil
import sqlite3
import stat
import sys
from contextlib import closing
from subprocess import DEVNULL, PIPE, SubprocessError, run

log = logging.getLogger(__name__)
HELPER_TIMEOUT = 10


def digest(value):
    return hashlib.sha256(json.dumps(value, ensure_ascii=True, sort_keys=True,
                                     separators=(",", ":")).encode("utf-8")).hexdigest()


def canonical_path(path):
    return os.path.normcase(os.path.abspath(os.path.normpath(os.fspath(path))))


def validate_index_path(database, *excluded_roots):
    """Reject source/mount placement, network paths and nonprivate POSIX state."""
    raw = os.fspath(database)
    if raw.startswith(("//", "\\\\")):
        raise ValueError("index DB must be on a trusted local filesystem")
    path = os.path.realpath(os.path.abspath(raw))
    for root in excluded_roots:
        if root is None:
            continue
        root = os.path.realpath(os.path.abspath(root))
        try:
            inside = os.path.commonpath((root, path)) == root
        except ValueError:  # Distinct Windows drives.
            inside = False
        if inside:
            raise ValueError("index DB must be outside the source and mount trees")
    parent = os.path.dirname(path)
    if not os.path.isdir(parent):
        raise ValueError("index DB requires an existing private parent directory")
    if os.name == "posix":
        for candidate in (parent, path):
            try:
                info = os.stat(candidate)
            except FileNotFoundError:
                continue
            if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) & 0o077:
                raise ValueError("index DB and its parent must be private and owned by this user")
    if os.path.exists(path) and not os.path.isfile(path):
        raise ValueError("index DB must be a regular file")
    return path


def resolve_helper():
    """Resolve once per manager; prefer the current venv's sibling console."""
    name = "trackfs-plan.exe" if os.name == "nt" else "trackfs-plan"
    sibling = os.path.join(os.path.dirname(sys.executable), name)
    if os.path.isfile(sibling) and os.access(sibling, os.X_OK):
        return sibling
    return shutil.which("trackfs-plan")


def command_version(command):
    result = run([command, "--version"], stdout=PIPE, stderr=PIPE,
                 timeout=HELPER_TIMEOUT, check=True)
    version = result.stdout.decode("utf-8", errors="strict").strip()
    if not version:
        raise ValueError("empty version from {}".format(command))
    return version


class SizeIndex:
    def __init__(self, database, helper):
        self.database = os.fspath(database)
        self.helper = helper
        self.enabled = False
        try:
            run([helper, "index-init", self.database], stdout=DEVNULL, stderr=PIPE,
                timeout=HELPER_TIMEOUT, check=True)
            self.enabled = True
        except (OSError, ValueError, TimeoutError, SubprocessError):
            log.exception("cannot initialize size index; using exact generation")

    def get(self, key, generation):
        if not self.enabled:
            return None
        try:
            uri = Path(self.database).absolute().as_uri() + "?mode=ro"
            with closing(sqlite3.connect(uri, uri=True, timeout=0.25)) as connection:
                connection.execute("PRAGMA query_only=ON")
                # The helper owns WAL configuration. Never change journal mode
                # from a lookup (nor use immutable=1, which ignores live WAL).
                if connection.execute("PRAGMA journal_mode").fetchone()[0] != "wal":
                    raise ValueError("size index is not in WAL mode")
                row = connection.execute(
                    "SELECT size FROM track_sizes WHERE key=? AND generation=?",
                    (key, generation)).fetchone()
            if row is None:
                return None
            if type(row[0]) is not int or row[0] <= 0:
                raise ValueError("invalid exact size in index")
            return row[0]
        except (OSError, ValueError, sqlite3.Error):
            log.exception("cannot read size index; using exact generation")
            return None

    def put(self, key, generation, size):
        if not self.enabled:
            return
        try:
            run([self.helper, "index-put", self.database, key, generation, str(size)],
                stdout=DEVNULL, stderr=PIPE, timeout=HELPER_TIMEOUT, check=True)
        except (OSError, ValueError, TimeoutError, SubprocessError):
            log.exception("cannot publish exact size to index; generated audio remains usable")
