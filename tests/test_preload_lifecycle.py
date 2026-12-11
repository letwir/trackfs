"""Deterministic regressions for preloading while a FUSE handle closes."""

import os
import tempfile
import unittest
from threading import Event
from unittest.mock import patch

from trackfs.cuesheet import Time, Track
from trackfs.flactracks import FlacSplitException, TrackInfo, TrackManager
from trackfs.fusepath import FusePath


class PreloadLifecycleTests(unittest.TestCase):
    def setUp(self):
        self.manager = TrackManager()
        self.addCleanup(self.manager.preload_pool.shutdown, wait=True)
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.source_file = os.path.join(self.temp.name, "current.flac")
        with open(self.source_file, "wb") as stream:
            stream.write(b"flac")
        self.fp = FusePath("album", ".flac", True, 1, "First")
        self.path = self.fp.vpath
        self.manager.registry[self.path] = TrackInfo(self.source_file)
        first = Track(1, "A", start=Time(0, 0, 0), end=Time(0, 1, 0))
        second = Track(2, "A", start=Time(0, 1, 0), end=Time(0, 2, 0))
        album_patch = patch("trackfs.flactracks.albuminfo.get")
        album = album_patch.start().return_value
        self.addCleanup(album_patch.stop)
        album.tracks.return_value = [first, second]
        self.next_fp = self.fp.for_other_track(
            second.num, "", second.start, second.end,
        )

    def prepare(self, path, fp):
        # Avoid an encoder subprocess and cleanup thread, but preserve the
        # announced -> available lifecycle and initial reference ownership.
        self.manager._announce(path)
        self.manager.registry[path] = TrackInfo("unused-next.flac")
        return "unused-next.flac"

    def check(self):
        self.manager._do_check_next_track(self.path, self.fp, 4)

    def test_close_during_extraction_does_not_release_announced_track(self):
        announced = Event()
        finish = Event()
        self.addCleanup(finish.set)

        def slow_prepare(path, fp):
            self.manager._announce(path)
            announced.set()
            if not finish.wait(5):
                raise TimeoutError("test did not unblock extraction")
            self.manager.registry[path] = TrackInfo("unused-next.flac")
            return "unused-next.flac"

        with patch.object(self.manager, "prepare_track", side_effect=slow_prepare) as prepare:
            future = self.manager.preload_pool.submit(self.check)
            try:
                self.assertTrue(announced.wait(5))
                # A second worker must not acquire another reference.
                self.check()
                prepare.assert_called_once()
                self.manager.release_track(self.path, self.fp)
                self.assertNotIn(self.path, self.manager.preloaded_next_tracks)
                self.assertIsNone(self.manager.get(self.next_fp.vpath))
            finally:
                finish.set()
                future.result(timeout=5)
        self.assertEqual(self.manager[self.path].ref_count, 0)
        self.assertEqual(self.manager[self.next_fp.vpath].ref_count, 0)
        self.assertFalse(self.manager.preloaded_next_tracks)
        self.assertFalse(self.manager.pending_preloads)

    def test_successful_preload_released_only_after_last_handle_closes(self):
        self.manager._change_usage(self.path, 1)
        with patch.object(self.manager, "prepare_track", side_effect=self.prepare) as prepare:
            self.check()
            self.check()
            prepare.assert_called_once()
        self.manager.release_track(self.path, self.fp)
        self.assertEqual(self.manager[self.next_fp.vpath].ref_count, 1)
        self.manager.release_track(self.path, self.fp)
        self.assertEqual(self.manager[self.next_fp.vpath].ref_count, 0)
        self.assertFalse(self.manager.preloaded_next_tracks)

    def test_failed_preload_clears_pending_state_and_can_retry(self):
        with patch.object(self.manager, "prepare_track", side_effect=FlacSplitException("failed")):
            with self.assertLogs("trackfs.flactracks", level="ERROR"):
                with self.assertRaises(FlacSplitException):
                    self.check()
        self.assertFalse(self.manager.pending_preloads)
        self.assertFalse(self.manager.preloaded_next_tracks)
        with patch.object(self.manager, "prepare_track", side_effect=self.prepare):
            self.check()
        self.manager.release_track(self.path, self.fp)
        self.assertEqual(self.manager[self.next_fp.vpath].ref_count, 0)

    def test_queued_check_after_close_or_eviction_does_not_preload(self):
        self.manager.release_track(self.path, self.fp)
        with patch.object(self.manager, "prepare_track") as prepare:
            self.check()
            del self.manager[self.path]
            self.check()
            prepare.assert_not_called()


if __name__ == "__main__":
    unittest.main()
