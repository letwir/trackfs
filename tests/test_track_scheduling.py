"""Regressions for extraction wakeups and bounded speculative work."""

import unittest
from concurrent.futures import ThreadPoolExecutor
from threading import Event
from unittest.mock import Mock, patch

from trackfs.flactracks import FlacSplitException, TrackManager
from trackfs.fusepath import FusePath


class TrackSchedulingTests(unittest.TestCase):
    def setUp(self):
        self.manager = TrackManager()
        self.addCleanup(self.manager.preload_pool.shutdown, wait=True)
        self.fp = FusePath("album", ".flac", True, 1, "First")
        self.path = self.fp.vpath

    def extract(self, path, fp, album):
        # No converter or cleanup thread is needed, but use the real publish
        # operation so waiters receive exactly the production notification.
        with patch("trackfs.flactracks.Thread"), patch("trackfs.flactracks.os.stat", return_value=Mock(st_size=4)):
            self.manager._add(path, "generated.flac")
        return "generated.flac"

    def test_first_open_never_polls_or_sleeps(self):
        album = Mock()
        album.format.return_value = "FLAC"
        with patch("trackfs.flactracks.albuminfo.get", return_value=album), patch.object(
            self.manager, "_extract_flac_track", side_effect=self.extract
        ), patch("trackfs.flactracks.time.sleep") as sleep:
            self.assertEqual(self.manager.prepare_track(self.path, self.fp), "generated.flac")
            sleep.assert_not_called()
        self.assertEqual(self.manager[self.path].ref_count, 1)

    def concurrent_open(self, fail_first=False):
        entered = Event()
        waiting = Event()
        finish = Event()
        album = Mock()
        album.format.return_value = "FLAC"
        attempts = []
        original_wait = self.manager.track_ready.wait

        def wait():
            waiting.set()
            notified = original_wait(timeout=5)
            self.assertTrue(notified, "waiter was not notified")
            return notified

        def extract(path, fp, info):
            attempts.append(path)
            if len(attempts) == 1:
                entered.set()
                if not finish.wait(5):
                    raise TimeoutError("extraction not unblocked")
                if fail_first:
                    raise FlacSplitException("converter failed")
            return self.extract(path, fp, info)

        with patch("trackfs.flactracks.albuminfo.get", return_value=album), patch.object(
            self.manager, "_extract_flac_track", side_effect=extract
        ), patch.object(self.manager.track_ready, "wait", side_effect=wait), ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(self.manager.prepare_track, self.path, self.fp)
            try:
                self.assertTrue(entered.wait(5))
                second = pool.submit(self.manager.prepare_track, self.path, self.fp)
                self.assertTrue(waiting.wait(5))
            finally:
                finish.set()
            if fail_first:
                with self.assertRaises(FlacSplitException):
                    first.result(timeout=5)
            else:
                self.assertEqual(first.result(timeout=5), "generated.flac")
            self.assertEqual(second.result(timeout=5), "generated.flac")
        self.assertEqual(len(attempts), 2 if fail_first else 1)
        self.assertEqual(self.manager[self.path].ref_count, 1 if fail_first else 2)

    def test_concurrent_open_shares_extraction_and_wakes_on_success(self):
        self.concurrent_open()

    def test_failed_extraction_wakes_waiter_to_retry(self):
        self.concurrent_open(fail_first=True)

    def test_duplicate_checks_are_coalesced_and_retry_after_completion(self):
        with patch.object(self.manager.preload_pool, "submit") as submit, patch.object(
            self.manager, "_do_check_next_track"
        ) as check:
            for offset in range(1000):
                self.manager.check_next_track(self.path, self.fp, offset)
            submit.assert_called_once()
            submit.call_args.args[0]()
            check.assert_called_once_with(self.path, self.fp, 0)
            self.assertFalse(self.manager.queued_preload_checks)
            self.manager.check_next_track(self.path, self.fp, 1000)
            self.assertEqual(submit.call_count, 2)

    def test_total_queued_work_is_bounded_across_distinct_paths(self):
        with patch.object(self.manager.preload_pool, "submit") as submit, patch.object(self.manager, "_do_check_next_track"):
            for number in range(1000):
                self.manager.check_next_track(str(number), self.fp, 0)
            self.assertEqual(submit.call_count, self.manager.MAX_PRELOAD_CHECKS)
            self.assertEqual(len(self.manager.queued_preload_checks), self.manager.MAX_PRELOAD_CHECKS)
            submit.call_args_list[0].args[0]()
            self.manager.check_next_track("retry", self.fp, 0)
            self.assertEqual(submit.call_count, self.manager.MAX_PRELOAD_CHECKS + 1)

    def test_worker_failure_does_not_leak_queue_reservation(self):
        with patch.object(self.manager.preload_pool, "submit") as submit, patch.object(
            self.manager, "_do_check_next_track", side_effect=OSError("storage unavailable")
        ):
            self.manager.check_next_track(self.path, self.fp, 0)
            with self.assertRaises(OSError):
                submit.call_args.args[0]()
            self.assertFalse(self.manager.queued_preload_checks)

    def test_submit_failure_does_not_leak_queue_reservation(self):
        with patch.object(self.manager.preload_pool, "submit", side_effect=RuntimeError("shutdown")), self.assertRaises(RuntimeError):
            self.manager.check_next_track(self.path, self.fp, 0)
        self.assertFalse(self.manager.queued_preload_checks)


if __name__ == "__main__":
    unittest.main()
