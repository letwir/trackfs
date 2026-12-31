"""Opt-in real FUSE smoke test using only a temporary music library/mount.

Run with TRACKFS_FUSE_SMOKE=1 and permission to mount /dev/fuse.
"""

import errno
import math
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import unittest
import wave
from pathlib import Path
from threading import Timer

from mutagen.flac import FLAC


@unittest.skipUnless(os.environ.get("TRACKFS_FUSE_SMOKE") == "1", "set TRACKFS_FUSE_SMOKE=1 for a temporary FUSE mount")
class FuseSmokeTests(unittest.TestCase):
    def test_read_flac_tracks_without_artist_or_composer(self):
        self.check_tracks(".flac")

    def test_read_wave_tracks_without_artist_or_composer(self):
        self.check_tracks(".wav")

    def test_read_tracks_and_links_through_symlinked_source_root(self):
        self.check_tracks(".flac", symlink_root=True)

    def check_tracks(self, extension, symlink_root=False):
        unmount = shutil.which("fusermount") or shutil.which("fusermount3")
        if unmount is None or shutil.which("flac") is None:
            self.skipTest("requires fusermount and FLAC 1.5.0")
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
            with log.open("w") as output:
                process = subprocess.Popen(
                    [sys.executable, "-m", "trackfs", "--root-allowed", str(mapped_source), str(mount)],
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


if __name__ == "__main__":
    unittest.main()
