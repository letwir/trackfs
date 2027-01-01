import os
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path
from threading import Thread
from types import SimpleNamespace
from unittest.mock import create_autospec, patch

from mutagen.flac import FLAC

from trackfs.albuminfo import AlbumInfo
from trackfs.cuesheet import Time, Track
from trackfs.flactracks import FlacSplitException, TrackInfo, TrackManager
from trackfs.fusepath import FusePath


class MetadataTests(unittest.TestCase):
    def test_composer_is_not_invented_with_all_missing_tag_combinations(self):
        cases = [
            ({}, None),
            ({"ARTIST": ["Artist"]}, None),
            ({"COMPOSER": ["Composer"]}, ["Composer"]),
            ({"ARTIST": ["Artist"], "COMPOSER": ["Composer"]}, ["Composer"]),
        ]
        for tags, expected in cases:
            with self.subTest(tags=tags):
                album = object.__new__(AlbumInfo)
                track = SimpleNamespace(tags=dict)
                with patch.object(album, "_album_tags", return_value=tags.copy()), patch.object(album, "track", return_value=track), patch.object(album, "tracks", return_value=[track]):
                    result = album.track_tags(1)
                if expected is None:
                    self.assertNotIn("COMPOSER", result)
                else:
                    self.assertEqual(result["COMPOSER"], expected)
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
        with patch("trackfs.flactracks.Thread"):
            self.manager._add("track", self.temp_file)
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
            # The entry remains discoverable until unlink has succeeded,
            # but no other opener can acquire its reference while locked.
            self.assertIn("track", self.manager.registry)
            remove(path)

        with patch("trackfs.flactracks.os.remove", side_effect=check_remove):
            self.manager._cleanup_cache()
        self.assertFalse(self.temp_file.exists())
        self.assertNotIn("track", self.manager.registry)

    def test_active_track_is_not_evicted(self):
        with patch("trackfs.flactracks.Thread"):
            self.manager._add("track", self.temp_file)
        self.manager.cache_max_bytes = 0
        self.manager._cleanup_cache()
        self.assertTrue(self.temp_file.exists())
        self.assertEqual(self.manager["track"].ref_count, 1)
        self.manager.registry["track"] = TrackInfo(self.temp_file, 0, 0)
        self.manager._cleanup_cache()
        self.assertFalse(self.temp_file.exists())

    def flac_album(self, tags):
        album = create_autospec(AlbumInfo, instance=True)
        album.format.return_value = "FLAC"
        track = Track(1, "A", start=Time(0, 0, 0), end=Time(0, 1, 0))
        album.track.return_value = track
        album.tracks.return_value = [track]
        album.meta = SimpleNamespace(info=SimpleNamespace(sample_rate=44100, channels=2, bits_per_sample=16, total_samples=44100), pictures=[])
        album.track_tags.return_value = tags
        return album

    def test_decoder_failure_is_not_hidden_by_a_successful_encoder(self):
        fp = FusePath("album", ".flac", True, 1, "Title")
        album = self.flac_album({"TITLE": ["quote'; $(echo unsafe)"]})
        temporary = Path(self.directory.name) / "output 'quoted'.flac"
        temporary.touch()
        with patch("trackfs.flactracks.albuminfo.get", return_value=album), \
                patch.object(self.manager, "_new_temp_filename", return_value=str(temporary)) as new_temp, \
                patch.object(self.manager, "_find_album_art", return_value=None), \
                patch.object(self.manager, "_add") as publish, \
                patch("trackfs.flactracks.FLAC") as metadata, \
                patch("trackfs.flactracks.Popen") as popen, \
                patch("trackfs.flactracks.run", return_value=subprocess.CompletedProcess([], 0)) as run:
            decoder = popen.return_value.__enter__.return_value
            decoder.wait.return_value = 5
            with self.assertRaisesRegex(FlacSplitException, "failed to extract track #1"):
                self.manager.prepare_track(fp.vpath, fp)
        self.assertTrue(self.manager._is_unregistered(fp.vpath))
        self.assertFalse(temporary.exists())
        self.assertEqual(set(Path(self.directory.name).iterdir()), {self.temp_file})
        new_temp.assert_called_once_with()
        publish.assert_not_called()
        metadata.assert_not_called()
        album.track_tags.assert_not_called()
        self.assertEqual(popen.call_count, 1)
        self.assertEqual(popen.call_args.args[0], ["flac", "-dsc", "--skip=0", "--until=44100", fp.source])
        self.assertFalse(popen.call_args.kwargs.get("shell", False))
        run.assert_called_once()
        encoded_arguments = run.call_args.args[0]
        self.assertIsInstance(encoded_arguments, list)
        self.assertIn(str(temporary), encoded_arguments)
        self.assertFalse(any(argument.startswith("--tag=") for argument in encoded_arguments))
        self.assertFalse(run.call_args.kwargs.get("shell", False))
        self.assertIs(run.call_args.kwargs["stdin"], decoder.stdout)
        decoder.wait.assert_called_once_with()
        decoder.stdout.close.assert_called_once_with()

    def test_quoted_metadata_is_written_by_mutagen_not_passed_as_arguments(self):
        fp = FusePath("album", ".flac", True, 1, "Title")
        tags = {"TITLE": [" quote'; $(echo unsafe) 日本語 ", "second title"],
                "COMMENT": [" First line\nsecond line\r\n ", ""]}
        album = self.flac_album(tags)
        temporary = Path(self.directory.name) / "output 'quoted'.flac"
        temporary.touch()
        encoded = create_autospec(FLAC, instance=True)
        encoded.info = SimpleNamespace(total_samples=44100, sample_rate=44100, channels=2, bits_per_sample=16)
        with patch.object(self.manager, "_new_temp_filename", return_value=str(temporary)) as new_temp, \
                patch.object(self.manager, "_find_album_art", return_value=None), \
                patch.object(self.manager, "_add") as publish, \
                patch("trackfs.flactracks.FLAC", return_value=encoded) as metadata, \
                patch("trackfs.flactracks.Popen") as popen, \
                patch("trackfs.flactracks.run", return_value=subprocess.CompletedProcess([], 0)) as run:
            decoder = popen.return_value.__enter__.return_value
            decoder.wait.return_value = 0
            result = self.manager._extract_flac_track(fp.vpath, fp, album)
        self.assertEqual(result, str(temporary))
        self.assertTrue(temporary.exists())
        self.assertEqual(set(Path(self.directory.name).iterdir()), {self.temp_file, temporary})
        new_temp.assert_called_once_with()
        metadata.assert_called_once_with(str(temporary))
        encoded.clear.assert_called_once_with()
        self.assertEqual(encoded.__setitem__.call_count, len(tags))
        for name, values in tags.items():
            encoded.__setitem__.assert_any_call(name, values)
        encoded.add_picture.assert_not_called()
        encoded.save.assert_called_once_with()
        publish.assert_called_once_with(fp.vpath, str(temporary), 1.0)
        album.track_tags.assert_called_once_with(1)
        run.assert_called_once()
        arguments = run.call_args.args[0]
        self.assertIsInstance(arguments, list)
        self.assertIn(str(temporary), arguments)
        self.assertFalse(any(argument.startswith("--tag=") for argument in arguments))
        self.assertFalse(run.call_args.kwargs.get("shell", False))
        self.assertFalse(popen.call_args.kwargs.get("shell", False))
        self.assertIs(run.call_args.kwargs["stdin"], decoder.stdout)
        decoder.wait.assert_called_once_with()
        decoder.stdout.close.assert_called_once_with()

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
