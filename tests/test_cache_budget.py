"""Bounded cache regressions for large metadata scans on tmpfs."""

import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch

from trackfs.flactracks import FlacSplitException, TrackManager
from trackfs.fusepath import FusePath


class CacheBudgetTests(unittest.TestCase):
    def setUp(self):
        self.manager = TrackManager()
        self.addCleanup(self.manager.preload_pool.shutdown, wait=True)
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        clock = patch("trackfs.flactracks.time.time", return_value=100)
        clock.start()
        self.addCleanup(clock.stop)

    def add(self, key, size=4, idle=True, accessed=100):
        path = self.root / key
        path.write_bytes(b"x" * size)
        with patch("trackfs.flactracks.Thread"):
            self.manager._add(key, path)
        info = self.manager[key]
        self.manager.registry[key] = replace(info, ref_count=0 if idle else 1, last_accessed=accessed)
        return path

    def test_budget_evicts_oldest_idle_file_before_its_ttl(self):
        oldest = self.add("oldest", accessed=90)
        newest = self.add("newest", accessed=99)
        self.manager.cache_max_bytes = 4
        with patch("trackfs.flactracks.time.time", return_value=100):
            self.manager._cleanup_cache()
        self.assertFalse(oldest.exists())
        self.assertTrue(newest.exists())
        self.assertNotIn("oldest", self.manager.registry)
        self.assertEqual(self.manager["newest"].size_bytes, 4)

    def test_active_track_survives_even_if_larger_than_budget(self):
        active = self.add("active", size=8, idle=False)
        idle = self.add("idle")
        self.manager.cache_max_bytes = 4
        self.manager._cleanup_cache()
        self.assertTrue(active.exists())
        self.assertFalse(idle.exists())
        self.assertEqual(self.manager["active"].ref_count, 1)

    def test_release_immediately_enforces_budget(self):
        fp = FusePath(str(self.root / "album"), ".flac", True, 1, "First")
        path = self.add("active", size=8, idle=False)
        self.manager.registry[fp.vpath] = self.manager.registry.pop("active")
        self.manager.cache_max_bytes = 4
        self.manager.release_track(fp.vpath, fp)
        self.assertFalse(path.exists())
        self.assertFalse(self.manager.registry)

    def test_many_published_tracks_start_only_one_cleanup_worker(self):
        # Simulate fast stat-driven generation; no real worker is started.
        with patch("trackfs.flactracks.Thread") as thread:
            for number in range(200):
                path = self.root / str(number)
                path.write_bytes(b"flac")
                self.manager._add(str(number), path)
            thread.assert_called_once()
            thread.return_value.start.assert_called_once()

    def test_metadata_scan_remains_bounded_after_hundreds_of_releases(self):
        fp = FusePath("album", ".flac", True, 1, "First")
        self.manager.cache_max_bytes = 32
        with patch("trackfs.flactracks.Thread") as thread:
            for number in range(300):
                key = str(number)
                path = self.root / key
                path.write_bytes(b"flac")
                self.manager._add(key, path, duration=600)
                self.manager.release_track(key, fp)
                self.assertLessEqual(sum(info.size_bytes for info in self.manager.registry.values() if info is not None), 32)
            thread.assert_called_once()
        self.assertLessEqual(len(list(self.root.iterdir())), 8)

    def test_missing_temp_file_is_still_removed_from_registry(self):
        path = self.add("missing")
        path.unlink()
        self.manager.cache_max_bytes = 0
        self.manager._cleanup_cache()
        self.assertFalse(self.manager.registry)

    def test_unlink_failure_retains_entry_for_retry(self):
        path = self.add("retry")
        self.manager.cache_max_bytes = 0
        with patch("trackfs.flactracks.os.remove", side_effect=PermissionError("busy")), self.assertLogs("trackfs.flactracks", level="ERROR"):
            self.manager._cleanup_cache()
        self.assertIn("retry", self.manager.registry)
        self.assertTrue(path.exists())
        self.manager._cleanup_cache()
        self.assertFalse(path.exists())
        self.assertFalse(self.manager.registry)

    def test_cache_worker_exits_after_expiration_and_can_restart(self):
        path = self.add("expire", accessed=0)
        self.manager._cleanup()
        self.assertFalse(path.exists())
        self.assertIsNone(self.manager._cleanup_thread)
        next_path = self.root / "next"
        next_path.write_bytes(b"flac")
        with patch("trackfs.flactracks.Thread") as thread:
            self.manager._add("next", next_path)
            thread.return_value.start.assert_called_once()

    def test_live_worker_wakes_and_drains_expired_cache(self):
        path = self.root / "live"
        path.write_bytes(b"flac")
        self.manager._add("live", path)
        worker = self.manager._cleanup_thread
        assert worker is not None
        try:
            with self.manager.track_ready:
                self.manager.registry["live"] = replace(self.manager["live"], ref_count=0, last_accessed=0)
                self.manager.track_ready.notify_all()
            worker.join(timeout=5)
            self.assertFalse(worker.is_alive())
            self.assertFalse(path.exists())
            self.assertIsNone(self.manager._cleanup_thread)
        finally:
            with self.manager.track_ready:
                self.manager.registry.clear()
                self.manager.track_ready.notify_all()
            worker.join(timeout=5)

    def test_missing_output_fails_without_publishing(self):
        with self.assertRaises(FlacSplitException):
            self.manager._add("missing", self.root / "absent")
        self.assertFalse(self.manager.registry)


if __name__ == "__main__":
    unittest.main()
