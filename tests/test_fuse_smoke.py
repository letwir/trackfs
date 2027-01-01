"""Opt-in real FUSE smoke test using only a temporary music library/mount.

Run with TRACKFS_FUSE_SMOKE=1 and permission to mount /dev/fuse.
"""

from contextlib import closing
import errno
import hashlib
import math
import os
import shutil
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import time
import unittest
import wave
import zlib
from pathlib import Path
from threading import Timer

from mutagen.flac import FLAC, Picture

from trackfs import sizeindex


@unittest.skipUnless(os.environ.get("TRACKFS_FUSE_SMOKE") == "1", "set TRACKFS_FUSE_SMOKE=1 for a temporary FUSE mount")
class FuseSmokeTests(unittest.TestCase):
    def test_read_flac_tracks_without_artist_or_composer(self):
        self.check_tracks(".flac")

    def test_read_flac_tracks_python_backend(self):
        self.check_tracks(".flac", backend="python")

    def test_read_wave_tracks_without_artist_or_composer(self):
        self.check_tracks(".wav")

    def test_read_tracks_and_links_through_symlinked_source_root(self):
        self.check_tracks(".flac", symlink_root=True)

    def check_tracks(self, extension, symlink_root=False, backend=None):
        unmount = shutil.which("fusermount") or shutil.which("fusermount3")
        if unmount is None or shutil.which("flac") is None:
            self.skipTest("requires fusermount and FLAC 1.5.0")
        effective_backend = backend
        if effective_backend is None:
            effective_backend = (
                "rust"
                if sys.platform.startswith("linux") and sizeindex.resolve_helper() is not None
                else "python"
            )
        with tempfile.TemporaryDirectory(prefix='trackfs smoke "quoted"; ') as directory:
            root = Path(directory)
            source = root / "music"
            mount = root / "mount"
            source.mkdir()
            mount.mkdir()
            audio = root / "input.wav"
            with wave.open(str(audio), "wb") as stream:
                stream.setparams((1, 2, 44100, 0, "NONE", "not compressed"))
                frames = b"".join(struct.pack("<h", int(10000 * math.sin(2 * math.pi * 440 * sample / 44100))) for sample in range(88200))
                stream.writeframes(frames)
            destination = source / ("album" + extension)
            if extension == ".flac":
                subprocess.run(["flac", "--silent", "--force", "-o", str(destination), str(audio)], check=True, timeout=15)
            else:
                shutil.copyfile(audio, destination)
            (source / "album.cue").write_text(
                f'TITLE "Album"\nFILE "album{extension}" WAVE\n'
                'TRACK 01 AUDIO\nTITLE "シンデレラNo.1"\nINDEX 01 00:00:00\n'
                'TRACK 02 AUDIO\nTITLE "mix.flac.#-#.002"\nINDEX 01 00:01:00\n',
                encoding="utf-8",
            )
            mapped_source = source
            if symlink_root:
                mapped_source = root / "music-alias"
                mapped_source.symlink_to(source, target_is_directory=True)
                (source / "notes.txt").write_bytes(b"notes")
                (source / "nested").mkdir()
                (source / "nested" / "absolute-link").symlink_to(source / "notes.txt")
                (source / "directory-link").symlink_to(source / "nested", target_is_directory=True)
            log = root / "trackfs.log"
            cmd = [sys.executable, "-m", "trackfs", "--root-allowed"]
            if backend is not None:
                cmd.extend(["--backend", backend])
            cmd.extend([str(mapped_source), str(mount)])
            with log.open("w") as output:
                process = subprocess.Popen(
                    cmd,
                    stdout=output,
                    stderr=subprocess.STDOUT,
                    env=dict(os.environ, TMPDIR=str(root)),
                )
                watchdog = Timer(45, process.kill)
                watchdog.start()
                try:
                    deadline = time.monotonic() + 15
                    while not os.path.ismount(mount):
                        if process.poll() is not None or time.monotonic() >= deadline:
                            self.fail("temporary FUSE mount failed: " + log.read_text())
                        time.sleep(0.1)
                    names = sorted(name for name in os.listdir(mount) if ".#-#." in name)
                    self.assertEqual(len(names), 2, names)
                    self.assertIn("シンデレラNo.1", names[0])
                    self.assertIn("mix.flac._-_.002", names[1])
                    for index, name in enumerate(names):
                        track_file = root / f"track-{index + 1}.flac"
                        expected_size = (mount / name).stat().st_size
                        with (mount / name).open("rb") as stream:
                            data = stream.read()
                        self.assertEqual(len(data), expected_size)
                        track_file.write_bytes(data)
                        subprocess.run(["flac", "--silent", "--test", str(track_file)], check=True, timeout=15)
                        metadata = FLAC(str(track_file))
                        self.assertAlmostEqual(metadata.info.length, 1.0, places=3)
                        title = ["シンデレラNo.1", "mix.flac.#-#.002"][index]
                        self.assertEqual(metadata["title"], [title])
                        self.assertEqual(metadata["tracknumber"], [str(index + 1)])
                        self.assertNotIn("artist", metadata)
                        self.assertNotIn("composer", metadata)
                    if symlink_root:
                        self.assertTrue((mount / "directory-link").is_symlink())
                        self.assertEqual(os.readlink(mount / "directory-link"), "nested")
                        self.assertEqual(os.readlink(mount / "nested" / "absolute-link"), "../notes.txt")
                        self.assertEqual((mount / "directory-link" / "absolute-link").read_bytes(), b"notes")
                        with self.assertRaises(OSError) as raised:
                            os.open(mount / "notes.txt", os.O_RDONLY | os.O_TRUNC)
                        self.assertEqual(raised.exception.errno, errno.EROFS)
                        self.assertEqual((source / "notes.txt").read_bytes(), b"notes")
                    # Decoder/encoder scratch files must not survive extraction.
                    cached = list(root.glob("tmp*"))
                    if extension == ".flac" and effective_backend == "rust":
                        self.assertEqual(cached, [])
                    else:
                        self.assertEqual(len(cached), 2)
                        self.assertTrue(all(path.read_bytes().startswith(b"fLaC") for path in cached))
                finally:
                    watchdog.cancel()
                    if os.path.ismount(mount):
                        subprocess.run([unmount, "-u", str(mount)], check=True, timeout=10)
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
            self.assertEqual(process.returncode, 0, log.read_text())
            self.assertNotIn("Traceback", log.read_text())

    def test_index_db_and_reuse_frames_round_trip_and_restart_hit(self):
        unmount = shutil.which("fusermount") or shutil.which("fusermount3")
        helper = sizeindex.resolve_helper()
        if unmount is None or shutil.which("flac") is None or helper is None:
            self.skipTest("requires fusermount/fusermount3, flac, and trackfs-plan")
        effective_backend = "rust" if sys.platform.startswith("linux") else "python"

        def tiny_png():
            def chunk(name, data):
                return (struct.pack(">I", len(data)) + name + data
                        + struct.pack(">I", zlib.crc32(name + data) & 0xffffffff))

            return (b"\x89PNG\r\n\x1a\n"
                    + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
                    + chunk(b"IDAT", zlib.compress(b"\x00\xff\x00\x00"))
                    + chunk(b"IEND", b""))

        with tempfile.TemporaryDirectory(prefix='trackfs reuse smoke ') as directory:
            root = Path(directory)
            source = root / "music"
            mount = root / "mount"
            index_dir = root / "index"
            cold_tmp = root / "cold-tmp"
            warm_tmp = root / "warm-tmp"
            for folder in (source, mount, index_dir, cold_tmp, warm_tmp):
                folder.mkdir()
            if os.name == "posix":
                os.chmod(index_dir, 0o700)
            index_db = index_dir / "sizes.db"

            audio = root / "input.wav"
            with wave.open(str(audio), "wb") as stream:
                stream.setparams((2, 2, 44100, 0, "NONE", "not compressed"))
                frames = b"".join(
                    struct.pack("<hh",
                                int(10000 * math.sin(2 * math.pi * 440 * sample / 44100)),
                                int(10000 * math.cos(2 * math.pi * 440 * sample / 44100)))
                    for sample in range(88200 + 137)
                )
                stream.writeframes(frames)
            album_path = source / "album.flac"
            subprocess.run(
                ["flac", "--silent", "--force", "--blocksize=4096", "-o", str(album_path), str(audio)],
                check=True, timeout=15,
            )
            picture = Picture()
            picture.type = 3
            picture.mime = "image/png"
            picture.desc = "Front"
            picture.width = picture.height = 1
            picture.depth = 24
            picture.colors = 0
            picture.data = tiny_png()
            source_meta = FLAC(str(album_path))
            source_meta.add_picture(picture)
            source_meta.save()

            cue_path = source / "album.cue"
            cue_path.write_text(
                'TITLE "Album"\nFILE "album.flac" WAVE\n'
                'TRACK 01 AUDIO\nTITLE "シンデレラNo.1"\nPERFORMER "Original Artist"\nINDEX 01 00:00:00\n'
                'TRACK 02 AUDIO\nTITLE "mix.flac.#-#.002"\nINDEX 01 00:01:00\n',
                encoding="utf-8",
            )

            def with_mount(tmp_dir, log_path, action):
                with log_path.open("w") as output:
                    process = subprocess.Popen(
                        [sys.executable, "-m", "trackfs", "--root-allowed",
                         "--index-db", str(index_db), "--reuse-frames",
                         str(source), str(mount)],
                        stdout=output,
                        stderr=subprocess.STDOUT,
                        env=dict(os.environ, TMPDIR=str(tmp_dir)),
                    )
                    watchdog = Timer(45, process.kill)
                    watchdog.start()
                    try:
                        deadline = time.monotonic() + 15
                        while not os.path.ismount(mount):
                            if process.poll() is not None or time.monotonic() >= deadline:
                                self.fail("temporary FUSE mount failed: " + log_path.read_text())
                            time.sleep(0.1)
                        action()
                    finally:
                        watchdog.cancel()
                        if os.path.ismount(mount):
                            subprocess.run([unmount, "-u", str(mount)], check=True, timeout=10)
                        try:
                            process.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait(timeout=5)
                log_text = log_path.read_text()
                self.assertEqual(process.returncode, 0, log_text)
                self.assertNotIn("Traceback", log_text)

            cold_sizes = {}
            track_names = []

            def cold_check():
                names = sorted(name for name in os.listdir(mount) if ".#-#." in name)
                self.assertEqual(len(names), 2, names)
                track_names.extend(names)
                for index, name in enumerate(names):
                    track_file = root / f"cold-{index + 1}.flac"
                    expected_size = (mount / name).stat().st_size
                    with (mount / name).open("rb") as stream:
                        data = stream.read()
                    self.assertEqual(len(data), expected_size)
                    track_file.write_bytes(data)
                    subprocess.run(["flac", "--silent", "--test", str(track_file)], check=True, timeout=15)
                    metadata = FLAC(str(track_file))
                    self.assertEqual(metadata["title"], [["シンデレラNo.1", "mix.flac.#-#.002"][index]])
                    self.assertEqual(metadata["tracknumber"], [str(index + 1)])
                    self.assertEqual([p.data for p in metadata.pictures], [picture.data])
                    if index == 0:
                        self.assertEqual(metadata["artist"], ["Original Artist"])
                    cold_sizes[name] = expected_size

            with_mount(cold_tmp, root / "cold.log", cold_check)

            if os.name == "posix":
                self.assertEqual(stat.S_IMODE(os.stat(index_db).st_mode), 0o600)
            uri = index_db.absolute().as_uri() + "?mode=ro"
            with closing(sqlite3.connect(uri, uri=True, timeout=0.25)) as connection:
                self.assertEqual(connection.execute("PRAGMA journal_mode").fetchone()[0], "wal")
                rows = dict(connection.execute("SELECT key, size FROM track_sizes").fetchall())
            self.assertEqual(len(rows), 2)
            for name, expected_size in cold_sizes.items():
                key = hashlib.sha256(
                    os.fsencode(sizeindex.canonical_path(os.path.join(os.path.abspath(str(source)), name)))
                ).hexdigest()
                self.assertEqual(rows.get(key), expected_size)

            refreshed_sizes = {}

            def warm_check():
                # Stat-only on warm restart must hit the index DB with zero scratch files.
                for name in track_names:
                    self.assertEqual((mount / name).stat().st_size, cold_sizes[name])
                self.assertEqual(list(warm_tmp.glob("tmp*")), [])

                # Live album.cue edit invalidates the persisted entry and serves refreshed audio.
                cue_path.write_text(
                    'TITLE "Album"\nFILE "album.flac" WAVE\n'
                    'TRACK 01 AUDIO\nTITLE "シンデレラNo.1"\nPERFORMER "Updated Artist Name For Live Invalidation"\nINDEX 01 00:00:00\n'
                    'TRACK 02 AUDIO\nTITLE "mix.flac.#-#.002"\nINDEX 01 00:01:00\n',
                    encoding="utf-8",
                )
                target = track_names[0]
                deadline = time.monotonic() + 5
                refreshed_size = None
                metadata = None
                refreshed_file = root / "refreshed-1.flac"
                while time.monotonic() < deadline:
                    try:
                        refreshed_size = (mount / target).stat().st_size
                        with (mount / target).open("rb") as stream:
                            data = stream.read()
                    except OSError as exc:
                        if exc.errno == errno.EAGAIN:
                            time.sleep(0.1)
                            continue
                        raise
                    if len(data) == refreshed_size and data.startswith(b"fLaC"):
                        refreshed_file.write_bytes(data)
                        candidate = FLAC(str(refreshed_file))
                        if candidate.get("artist") == ["Updated Artist Name For Live Invalidation"]:
                            metadata = candidate
                            break
                    time.sleep(0.1)
                self.assertIsNotNone(metadata, "live album.cue edit did not refresh mounted track")
                subprocess.run(["flac", "--silent", "--test", str(refreshed_file)], check=True, timeout=15)
                self.assertEqual([p.data for p in metadata.pictures], [picture.data])
                warm_cached = list(warm_tmp.glob("tmp*"))
                if effective_backend == "rust":
                    self.assertEqual(warm_cached, [])
                else:
                    self.assertGreaterEqual(len(warm_cached), 1)
                refreshed_sizes[target] = refreshed_size

            with_mount(warm_tmp, root / "warm.log", warm_check)

            with closing(sqlite3.connect(uri, uri=True, timeout=0.25)) as connection:
                updated_rows = dict(connection.execute("SELECT key, size FROM track_sizes").fetchall())
            target_key = hashlib.sha256(
                os.fsencode(sizeindex.canonical_path(os.path.join(os.path.abspath(str(source)), track_names[0])))
            ).hexdigest()
            self.assertEqual(updated_rows.get(target_key), refreshed_sizes[track_names[0]])


if __name__ == "__main__":
    unittest.main()
