"""Opt-in exact size metadata; audio is never stored in the index.

The database is trusted local state in an operator-owned private directory.
Only the Rust helper writes; Python reuses a per-thread read-only connection.
"""

import hashlib
import json
import logging
import os
from pathlib import Path
import shutil
import sqlite3
import stat
from subprocess import DEVNULL, PIPE, SubprocessError, run
import sys
import threading
import weakref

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


def _close_connections(lock, connections):
    with lock:
        to_close = list(connections)
        connections.clear()
    for connection in to_close:
        try:
            connection.close()
        except sqlite3.Error:
            pass


class SizeIndex:
    def __init__(self, database, helper):
        self.database = os.fspath(database)
        self.helper = helper
        self.enabled = False
        self._local = threading.local()
        self._lock = threading.Lock()
        self._connections = set()
        self._epoch = 0
        self._finalizer = weakref.finalize(
            self, _close_connections, self._lock, self._connections
        )
        try:
            run([helper, "index-init", self.database], stdout=DEVNULL, stderr=PIPE,
                timeout=HELPER_TIMEOUT, check=True)
            self.enabled = True
        except (OSError, ValueError, TimeoutError, SubprocessError):
            log.exception("cannot initialize size index; using exact generation")

    def _db_identity(self):
        info = os.stat(self.database)
        return (info.st_dev, info.st_ino)

    def _discard_local_connection(self):
        connection = getattr(self._local, "connection", None)
        self._local.connection = None
        self._local.stat_key = None
        if connection is not None:
            with self._lock:
                self._connections.discard(connection)
            try:
                connection.close()
            except sqlite3.Error:
                pass

    def _get_connection(self):
        connection = getattr(self._local, "connection", None)
        if connection is not None:
            if getattr(self._local, "epoch", None) != self._epoch:
                self._local.connection = None
                self._local.stat_key = None
                connection = None
            else:
                cached_key = getattr(self._local, "stat_key", None)
                if cached_key is not None and self._db_identity() != cached_key:
                    self._discard_local_connection()
                    connection = None
        if connection is not None:
            return connection

        uri = Path(self.database).absolute().as_uri() + "?mode=ro"
        connection = sqlite3.connect(uri, uri=True, timeout=0.25, check_same_thread=False)
        try:
            connection.execute("PRAGMA query_only=ON")
            # The helper owns WAL configuration. Never change journal mode
            # from a lookup (nor use immutable=1, which ignores live WAL).
            mode_row = connection.execute("PRAGMA journal_mode").fetchone()
            if mode_row is None or str(mode_row[0]).lower() != "wal":
                raise ValueError("size index is not in WAL mode")
            try:
                stat_key = self._db_identity()
            except FileNotFoundError:
                stat_key = None
        except BaseException:
            try:
                connection.close()
            except sqlite3.Error:
                pass
            raise

        with self._lock:
            epoch = self._epoch
            self._connections.add(connection)
        self._local.connection = connection
        self._local.stat_key = stat_key
        self._local.epoch = epoch
        return connection

    def close(self):
        with self._lock:
            self._epoch += 1
            to_close = list(self._connections)
            self._connections.clear()
        self._local.connection = None
        self._local.stat_key = None
        self._local.epoch = self._epoch
        for connection in to_close:
            try:
                connection.close()
            except sqlite3.Error:
                pass

    def get(self, key, generation):
        if not self.enabled:
            return None
        try:
            connection = self._get_connection()
            row = connection.execute(
                "SELECT size FROM track_sizes WHERE key=? AND generation=?",
                (key, generation)).fetchone()
            if row is None:
                return None
            if type(row[0]) is not int or row[0] <= 0:
                raise ValueError("invalid exact size in index")
            return row[0]
        except (OSError, ValueError, sqlite3.Error):
            self._discard_local_connection()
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
