import os
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path
from threading import Thread
from types import SimpleNamespace
from unittest.mock import create_autospec, patch

from trackfs.albuminfo import AlbumInfo
from trackfs.cuesheet import Time, Track
from trackfs.flactracks import FlacSplitException, TrackInfo, TrackManager
from trackfs.fusepath import FusePath


class MetadataTests(unittest.TestCase):
    def test_composer_fallback_with_all_missing_tag_combinations(self):
        cases = [
            ({}, None),
            ({"ARTIST": ["Artist"]}, ["Artist"]),
            ({"COMPOSER": ["Composer"]}, ["Composer"]),
            ({"ARTIST": ["Artist"], "COMPOSER": ["Composer"]}, ["Composer"]),
        ]
        for tags, expected in cases:
            with self.subTest(tags=tags):
                album = object.__new__(AlbumInfo)
                track = SimpleNamespace(tags=dict)
                with patch.object(album, "_album_tags", return_value=tags.copy()), patch.object(album, "track", return_value=track), patch.object(album, "tracks", return_value=[track]):
                    result = album.track_tags(1)
                self.assertEqual(result.get("COMPOSER"), expected)
                self.assertEqual(result["TRACKTOTAL"], ["1"])

    def test_whitespace_is_trimmed_without_losing_shell_quoting(self):
        self.assertEqual(TrackManager._tag_as_flac_arg(" TITLE ", " Test "), "--tag=TITLE=Test")
        value = "quote'; $(echo unsafe)"
        argument = TrackManager._tag_as_flac_arg(" TITLE ", " " + value + " ")
        self.assertEqual(shlex.split(argument), ["--tag=TITLE=" + value])

    def test_album_without_cue_is_safe_and_missing_tracks_are_rejected(self):
        album = object.__new__(AlbumInfo)
        album.path = "album.flac"
        album.__dict__["meta"] = SimpleNamespace(tags=[])
        album.__dict__["cue"] = None
        self.assertEqual(album._album_tags(), {})
        with self.assertRaisesRegex(ValueError, "track 1 not found"):
            album.track_tags(1)

    def test_unknown_cue_encoding_is_ignored(self):
        with tempfile.TemporaryDirectory() as directory:
            audio = Path(directory) / "album.flac"
            audio.touch()
            audio.with_suffix(".cue").write_bytes(b"TITLE Test\n")
            album = AlbumInfo(str(audio))
            with patch("trackfs.albuminfo.chardet.detect", return_value={"encoding": None}), self.assertLogs("trackfs.albuminfo", level="WARNING"):
                self.assertIsNone(album._cue_from_external_file())

    def test_unrecognized_audio_is_rejected(self):
        album = object.__new__(AlbumInfo)
        album.path = "invalid.flac"
        with patch("trackfs.albuminfo.File", return_value=None), self.assertRaisesRegex(ValueError, "unsupported or invalid"):
            _ = album.meta

    def test_integer_seconds_are_exact_and_invalid_arity_is_rejected(self):
        for seconds in [0, 1, 59, 60, 61, 3600, 2**53 + 1]:
            with self.subTest(seconds=seconds):
                minutes, remainder = divmod(seconds, 60)
                self.assertEqual(Time.create(seconds), Time(minutes, remainder, 0))
        self.assertEqual(Time.create(1, 2, 3), Time(1, 2, 3))
        for arguments in [(1, 2), (1, 2, 3, 4)]:
            with self.subTest(arguments=arguments), self.assertRaises(ValueError):
                Time.create(*arguments)


class CacheLifecycleTests(unittest.TestCase):
    def setUp(self):
        self.manager = TrackManager()
        self.addCleanup(self.manager.preload_pool.shutdown, wait=True)
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.temp_file = Path(self.directory.name) / "track.flac"
        self.temp_file.write_bytes(b"flac")

    def test_expired_track_is_checked_and_deleted_under_the_same_lock(self):
        with patch("trackfs.flactracks.Thread") as thread:
            self.manager._add("track", self.temp_file)
            cleanup = thread.call_args.kwargs["target"]
        self.manager.registry["track"] = TrackInfo(self.temp_file, 0, 0)
        remove = os.remove

        def check_remove(path):
            acquired = []

            def try_lock_from_another_thread():
                locked = self.manager.rwlock.acquire(blocking=False)
                acquired.append(locked)
                if locked:
                    self.manager.rwlock.release()

            probe = Thread(target=try_lock_from_another_thread)
            probe.start()
            probe.join(timeout=5)
            self.assertFalse(probe.is_alive())
            self.assertEqual(acquired, [False])
            self.assertNotIn("track", self.manager.registry)
            remove(path)

        with patch("trackfs.flactracks.os.remove", side_effect=check_remove):
            cleanup()
        self.assertFalse(self.temp_file.exists())

    def test_active_track_is_not_evicted(self):
        with patch("trackfs.flactracks.Thread") as thread:
            self.manager._add("track", self.temp_file)
            cleanup = thread.call_args.kwargs["target"]

        def release_after_wait(_seconds):
            self.assertTrue(self.temp_file.exists())
            self.assertEqual(self.manager["track"].ref_count, 1)
            self.manager.registry["track"] = TrackInfo(self.temp_file, 0, 0)

        with patch("trackfs.flactracks.time.sleep", side_effect=release_after_wait) as sleep:
            cleanup()
        sleep.assert_called_once()
        self.assertFalse(self.temp_file.exists())

    def test_decoder_failure_is_not_hidden_by_a_successful_encoder(self):
        fp = FusePath("album", ".flac", True, 1, "Title")
        album = create_autospec(AlbumInfo, instance=True)
        album.format.return_value = "FLAC"
        album.track.return_value = Track(1, "A", start=Time(0, 0, 0), end=Time(0, 1, 0))
        album.track_tags.return_value = {"TITLE": ["quote'; $(echo unsafe)"]}
        temporary = [Path(self.directory.name) / 'output "quoted".flac', Path(self.directory.name) / "picture"]
        for path in temporary:
            path.touch()
        with patch("trackfs.flactracks.albuminfo.get", return_value=album), patch("trackfs.flactracks.time.sleep"), patch.object(self.manager, "_new_temp_filename", side_effect=[str(path) for path in temporary]), patch.object(self.manager, "_find_album_art", return_value=None), patch("trackfs.flactracks.Popen") as popen, patch("trackfs.flactracks.run", side_effect=[subprocess.CompletedProcess([], 1), subprocess.CompletedProcess([], 0)]) as run:
            decoder = popen.return_value.__enter__.return_value
            decoder.wait.return_value = 5
            with self.assertRaises(FlacSplitException):
                self.manager.prepare_track(fp.vpath, fp)
        self.assertTrue(self.manager._is_unregistered(fp.vpath))
        self.assertTrue(all(not path.exists() for path in temporary))
        self.assertIsInstance(popen.call_args.args[0], list)
        encoded_arguments = run.call_args_list[1].args[0]
        self.assertIn(str(temporary[0]), encoded_arguments)
        self.assertIn("--tag=TITLE=quote'; $(echo unsafe)", encoded_arguments)
        self.assertFalse(any(call.kwargs.get("shell", False) for call in run.call_args_list))
        decoder.stdout.close.assert_called_once()

    def test_stat_uses_exact_generated_size_and_balances_its_reference(self):
        fp = FusePath("album", ".flac", True, 1, "Title")
        with patch.object(self.manager, "prepare_track", return_value=self.temp_file) as prepare, patch.object(self.manager, "release_track") as release:
            self.assertEqual(self.manager.estimate_track_file_size(fp.vpath, fp), 4)
        prepare.assert_called_once_with(fp.vpath, fp)
        release.assert_called_once_with(fp.vpath, fp)

    def test_stat_releases_its_reference_when_the_generated_file_is_missing(self):
        fp = FusePath("album", ".flac", True, 1, "Title")
        with patch.object(self.manager, "prepare_track", return_value=self.temp_file), patch.object(self.manager, "release_track") as release, patch("trackfs.flactracks.os.stat", side_effect=FileNotFoundError), self.assertRaises(FileNotFoundError):
            self.manager.estimate_track_file_size(fp.vpath, fp)
        release.assert_called_once_with(fp.vpath, fp)

    def test_failed_preparation_does_not_leave_an_announced_track(self):
        fp = FusePath("album", ".flac", True, 1, "Title")
        invalid_tracks = [None, SimpleNamespace(start=None, end=Time(0, 1, 0)), SimpleNamespace(start=Time(0, 0, 0), end=None)]
        for audio_format in ["FLAC", "WAVE"]:
            for track in invalid_tracks:
                with self.subTest(audio_format=audio_format, track=track):
                    with patch("trackfs.flactracks.albuminfo.get") as get_album, patch("trackfs.flactracks.time.sleep"), patch.object(self.manager, "_new_temp_filename") as new_temp:
                        get_album.return_value.format.return_value = audio_format
                        get_album.return_value.track.return_value = track
                        with self.assertRaises(FlacSplitException):
                            self.manager.prepare_track(fp.vpath, fp)
                        new_temp.assert_not_called()
                    self.assertTrue(self.manager._is_unregistered(fp.vpath))


class LauncherTests(unittest.TestCase):
    def check_launcher(self, library=None):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            capture = root / "arguments"
            fake_trackfs = root / "trackfs"
            fake_trackfs.write_text('#!/bin/sh\nprintf "%s\\000" "$FUSE_LIBRARY_PATH" "$@" > "$CAPTURE"\n')
            fake_trackfs.chmod(0o755)
            # Never let this test write to the real /etc/passwd.
            fake_getent = root / "getent"
            fake_getent.write_text("#!/bin/sh\nexit 0\n")
            fake_getent.chmod(0o755)
            environment = os.environ.copy()
            environment.pop("FUSE_LIBRARY_PATH", None)
            environment["PATH"] = directory + os.pathsep + environment["PATH"]
            environment["CAPTURE"] = str(capture)
            if library is not None:
                environment["FUSE_LIBRARY_PATH"] = library
            arguments = ["-t", "256", "/source with spaces", "/mount with spaces"]
            launcher = Path(__file__).resolve().parents[1] / "launcher.sh"
            subprocess.run(["/bin/sh", str(launcher), *arguments], env=environment, check=True, timeout=5)
            captured = capture.read_bytes().decode().split("\0")[:-1]
            self.assertEqual(captured, [library or "/usr/lib/libfuse.so.2", *arguments])

    def test_arguments_with_spaces_remain_separate(self):
        self.check_launcher()

    def test_explicit_fuse_library_is_preserved(self):
        self.check_launcher("/custom/libfuse.so")


if __name__ == "__main__":
    unittest.main()
