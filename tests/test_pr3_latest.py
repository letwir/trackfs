"""Regressions for the refreshed PR #3 head and its integration fixes."""

import errno
import os
import stat
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch

from trackfs.flactracks import TrackInfo
from trackfs.fuseops import TrackFSOps
from trackfs.fusepath import FusePath


class LatestIntegrationTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.ops = self.make_ops(self.root)
        self.fp = FusePath(str(self.root / "album"), ".flac", True, 1, "Title")
        self.key = self.fp.vpath

    def make_ops(self, root):
        ops = TrackFSOps(str(root))
        self.addCleanup(ops.tracks.preload_pool.shutdown, wait=True)
        return ops

    def test_read_only_flags_cannot_modify_source(self):
        source = self.root / "notes.txt"
        source.write_bytes(b"unchanged")
        for flags in (os.O_WRONLY, os.O_RDWR, os.O_TRUNC, os.O_CREAT, os.O_APPEND):
            with self.subTest(flags=flags), self.assertRaises(OSError) as raised:
                self.ops.open(str(source), flags)
            self.assertEqual(raised.exception.errno, errno.EROFS)
        self.assertEqual(source.read_bytes(), b"unchanged")

    def test_failed_track_open_releases_virtual_key_not_scratch_path(self):
        scratch = self.root / "scratch.flac"
        manager = self.ops.tracks
        manager.registry[self.key] = TrackInfo(scratch, duration=120)
        with patch.object(manager, "prepare_track", return_value=str(scratch)), \
                patch("trackfs.fuseops.os.open", side_effect=OSError(errno.EMFILE, "too many files")), \
                self.assertRaises(OSError) as raised:
            self.ops.open(self.key, os.O_RDONLY)
        self.assertEqual(raised.exception.errno, errno.EMFILE)
        self.assertEqual(manager[self.key].ref_count, 0)
        self.assertEqual(manager[self.key].duration, 120)
        self.assertEqual(self.ops._open_files, {})

    def test_failed_regular_open_preserves_errno_without_releasing_track(self):
        with patch.object(self.ops.tracks, "release_track") as release, self.assertRaises(OSError) as raised:
            self.ops.open(str(self.root / "missing.txt"), os.O_RDONLY)
        self.assertEqual(raised.exception.errno, errno.ENOENT)
        release.assert_not_called()
        self.assertEqual(self.ops._open_files, {})

    def test_release_missing_announced_and_closed_track_is_safe(self):
        manager = self.ops.tracks
        manager.release_track(self.key, self.fp)
        manager.registry[self.key] = None
        manager.release_track(self.key, self.fp)
        self.assertIsNone(manager.get(self.key))
        manager.registry[self.key] = TrackInfo(self.root / "scratch", duration=90)
        manager.release_track(self.key, self.fp)
        manager.release_track(self.key, self.fp)
        self.assertEqual(manager[self.key].ref_count, 0)
        self.assertEqual(manager[self.key].duration, 90)

    def test_absolute_links_under_canonical_root_stay_inside_alias_mount(self):
        source = self.root / "music"
        source.mkdir()
        alias = self.root / "alias"
        alias.symlink_to(source, target_is_directory=True)
        target = source / "notes.txt"
        target.write_bytes(b"notes")
        nested = source / "nested"
        nested.mkdir()
        (nested / "link").symlink_to(target)
        ops = self.make_ops(alias)
        self.assertEqual(ops.readlink(str(alias / "nested" / "link")), "../notes.txt")

    def test_external_absolute_links_are_not_rewritten(self):
        source = self.root / "music"
        source.mkdir()
        outside = self.root / "outside"
        outside.write_bytes(b"outside")
        link = source / "link"
        link.symlink_to(outside)
        self.assertEqual(self.make_ops(source).readlink(str(link)), str(outside))

    def test_relative_links_and_internal_directory_links_are_preserved(self):
        source = self.root / "music"
        source.mkdir()
        (source / "nested").mkdir()
        link = source / "link"
        link.symlink_to("nested", target_is_directory=True)
        ops = self.make_ops(source)
        self.assertEqual(ops.readlink(str(link)), "nested")
        self.assertTrue(stat.S_ISLNK(ops.getattr(str(link))["st_mode"]))

    def test_virtual_track_with_zero_source_link_count_reports_one(self):
        attributes = os.stat_result((stat.S_IFREG | 0o444, 1, 1, 0, 1000, 1000, 100, 0, 0, 0))
        with patch("trackfs.fuseops.os.lstat", return_value=attributes), \
                patch.object(self.ops.tracks, "estimate_track_file_size", return_value=42):
            result = self.ops.getattr(self.key)
        self.assertEqual(result["st_size"], 42)
        self.assertEqual(result["st_nlink"], 1)

    def test_duration_survives_reference_updates(self):
        manager = self.ops.tracks
        manager.registry[self.key] = TrackInfo(self.root / "scratch", duration=180)
        self.assertEqual(manager._change_usage(self.key, 1).duration, 180)
        manager.release_track(self.key, self.fp)
        self.assertEqual(manager[self.key].duration, 180)

    def test_cleanup_keeps_cache_for_twice_duration_and_minimum_ttl(self):
        manager = self.ops.tracks
        for duration, age in ((120, 150), (1, 30)):
            with self.subTest(duration=duration):
                scratch = self.root / "scratch"
                scratch.write_bytes(b"cached")
                with patch("trackfs.flactracks.Thread") as thread:
                    manager._add(self.key, scratch, duration)
                manager.registry[self.key] = replace(manager[self.key], ref_count=0, last_accessed=1000 - age)

                def wait(_seconds, scratch=scratch):
                    self.assertTrue(scratch.exists())
                    manager.registry[self.key] = replace(manager[self.key], last_accessed=0)

                with patch("trackfs.flactracks.time.time", return_value=1000), \
                        patch("trackfs.flactracks.time.sleep", side_effect=wait) as sleep:
                    thread.call_args.kwargs["target"]()
                sleep.assert_called_once()
                self.assertFalse(scratch.exists())
                self.assertNotIn(self.key, manager.registry)


if __name__ == "__main__":
    unittest.main()
