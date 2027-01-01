"""Portable exact-size, freshness and failure-path tests (no FUSE/audio)."""

from contextlib import closing
import errno
import hashlib
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import subprocess
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, create_autospec, patch

from mutagen.flac import FLAC

from trackfs import albuminfo, sizeindex
from trackfs.cuesheet import Time, Track
from trackfs.flactracks import FlacSplitException, TrackInfo, TrackManager
from trackfs.fusepath import FusePath


class SizeIndexTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.database = self.root / 'sizes ?#.db'
        self.key = 'a' * 64
        self.generation = 'b' * 64

    def index(self):
        with patch('trackfs.sizeindex.run') as run:
            index = sizeindex.SizeIndex(self.database, 'helper')
        self.addCleanup(index.close)
        run.assert_called_once()
        self.assertEqual(run.call_args[0][0], ['helper', 'index-init', str(self.database)])
        return index

    def create_database(self, size=123):
        with closing(sqlite3.connect(str(self.database))) as connection:
            with connection:
                connection.execute('PRAGMA journal_mode=WAL')
                connection.execute('CREATE TABLE track_sizes (key TEXT, generation TEXT, size INTEGER)')
                connection.execute('INSERT INTO track_sizes VALUES (?, ?, ?)',
                                   (self.key, self.generation, size))

    def test_wal_hit_reuses_readonly_connection_and_close_releases_it(self):
        self.create_database()
        index = self.index()
        real_connect = sqlite3.connect
        connections = []

        def connect(*args, **kwargs):
            self.assertIn('mode=ro', args[0])
            self.assertTrue(kwargs['uri'])
            self.assertLessEqual(kwargs['timeout'], 0.25)
            connection = real_connect(*args, **kwargs)
            connections.append(connection)
            return connection

        with patch('trackfs.sizeindex.sqlite3.connect', side_effect=connect), \
                patch('trackfs.sizeindex.run') as run:
            self.assertEqual(index.get(self.key, self.generation), 123)
            self.assertIsNone(index.get(self.key, 'c' * 64))
            run.assert_not_called()
        self.assertEqual(len(connections), 1)
        index.close()
        with self.assertRaises(sqlite3.ProgrammingError):
            connections[0].execute('SELECT 1')

    def test_two_threads_use_separate_readonly_connections_and_close_releases_both(self):
        self.create_database()
        index = self.index()
        real_connect = sqlite3.connect
        lock = threading.Lock()
        connections = []
        thread_connections = {}
        barrier = threading.Barrier(2)
        errors = []

        def connect(*args, **kwargs):
            connection = real_connect(*args, **kwargs)
            with lock:
                connections.append(connection)
                thread_connections[threading.get_ident()] = (connection, args[0], kwargs)
            return connection

        def worker():
            try:
                self.assertEqual(index.get(self.key, self.generation), 123)
                barrier.wait(timeout=5)
                self.assertIsNone(index.get(self.key, 'c' * 64))
            except BaseException as exc:
                with lock:
                    errors.append(exc)

        with patch('trackfs.sizeindex.sqlite3.connect', side_effect=connect), \
                patch('trackfs.sizeindex.run') as run:
            threads = [threading.Thread(target=worker) for _ in range(2)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(timeout=5)
            run.assert_not_called()

        for thread in threads:
            self.assertFalse(thread.is_alive())
        self.assertEqual(errors, [])
        self.assertEqual(len(connections), 2)
        self.assertEqual(len(thread_connections), 2)
        self.assertIsNot(connections[0], connections[1])
        for connection, uri, kwargs in thread_connections.values():
            self.assertIn('mode=ro', uri)
            self.assertTrue(kwargs['uri'])
            self.assertLessEqual(kwargs['timeout'], 0.25)

        index.close()
        for connection in connections:
            with self.assertRaises(sqlite3.ProgrammingError):
                connection.execute('SELECT 1')

    def test_read_error_closes_and_discards_connection_and_recovers_after_repair(self):
        self.create_database(size=-1)
        index = self.index()
        real_connect = sqlite3.connect
        connections = []

        def connect(*args, **kwargs):
            connection = real_connect(*args, **kwargs)
            connections.append(connection)
            return connection

        with patch('trackfs.sizeindex.sqlite3.connect', side_effect=connect):
            with self.assertLogs('trackfs.sizeindex', level='ERROR'):
                self.assertIsNone(index.get(self.key, self.generation))
        self.assertEqual(len(connections), 1)
        with self.assertRaises(sqlite3.ProgrammingError):
            connections[0].execute('SELECT 1')

        for suffix in ('', '-wal', '-shm'):
            candidate = Path(str(self.database) + suffix)
            if candidate.exists():
                candidate.unlink()
        self.create_database(size=456)
        with patch('trackfs.sizeindex.sqlite3.connect', side_effect=connect):
            self.assertEqual(index.get(self.key, self.generation), 456)

        self.assertEqual(len(connections), 2)
        self.assertIsNot(connections[0], connections[1])
        index.close()
        with self.assertRaises(sqlite3.ProgrammingError):
            connections[1].execute('SELECT 1')

    def test_invalid_size_and_corrupt_database_log_and_miss(self):
        self.create_database(size=-1)
        index = self.index()
        with self.assertLogs('trackfs.sizeindex', level='ERROR'):
            self.assertIsNone(index.get(self.key, self.generation))
        self.database.write_bytes(b'not sqlite')
        with self.assertLogs('trackfs.sizeindex', level='ERROR'):
            self.assertIsNone(index.get(self.key, self.generation))

    def test_missing_database_does_not_create_it(self):
        index = self.index()
        with self.assertLogs('trackfs.sizeindex', level='ERROR'):
            self.assertIsNone(index.get(self.key, self.generation))
        self.assertFalse(self.database.exists())

    def test_init_failure_disables_reads_and_writes(self):
        with patch('trackfs.sizeindex.run', side_effect=OSError('helper failed')), \
                self.assertLogs('trackfs.sizeindex', level='ERROR'):
            index = sizeindex.SizeIndex(self.database, 'helper')
        self.addCleanup(index.close)
        with patch('trackfs.sizeindex.run') as run, patch('trackfs.sizeindex.sqlite3.connect') as connect:
            self.assertIsNone(index.get(self.key, self.generation))
            index.put(self.key, self.generation, 123)
        run.assert_not_called()
        connect.assert_not_called()

    def test_put_fixed_argv_and_failure_is_logged(self):
        index = self.index()
        with patch('trackfs.sizeindex.run') as run:
            index.put(self.key, self.generation, 123)
        self.assertEqual(run.call_args[0][0],
                         ['helper', 'index-put', str(self.database), self.key, self.generation, '123'])
        self.assertNotIn('shell', run.call_args[1])
        with patch('trackfs.sizeindex.run', side_effect=subprocess.TimeoutExpired('helper', 10)), \
                self.assertLogs('trackfs.sizeindex', level='ERROR'):
            index.put(self.key, self.generation, 123)

    def test_source_mount_and_network_database_paths_rejected(self):
        source = self.root / 'source'
        source.mkdir()
        mount = self.root / 'mount'
        mount.mkdir()
        for path in (source / 'sizes.db', mount / 'sizes.db', '//server/share/sizes.db'):
            with self.subTest(path=path), self.assertRaises(ValueError):
                sizeindex.validate_index_path(str(path), str(source), str(mount))
        self.assertEqual(sizeindex.validate_index_path(str(self.database), str(source), str(mount)),
                         os.path.realpath(str(self.database)))

    def test_validate_index_path_rejects_missing_parent_and_non_regular_file(self):
        missing_parent = self.root / 'missing-parent' / 'sizes.db'
        with self.assertRaises(ValueError):
            sizeindex.validate_index_path(str(missing_parent))
        directory_db = self.root / 'directory-as-db'
        directory_db.mkdir()
        with self.assertRaises(ValueError):
            sizeindex.validate_index_path(str(directory_db))

    @unittest.skipUnless(os.name == 'posix', 'POSIX permission checks require POSIX os.stat semantics')
    def test_validate_index_path_rejects_nonprivate_posix_permissions(self):
        private_dir = self.root / 'private'
        private_dir.mkdir()
        os.chmod(private_dir, 0o700)
        self.addCleanup(os.chmod, private_dir, 0o700)
        database = private_dir / 'sizes.db'
        database.write_bytes(b'')
        os.chmod(database, 0o600)
        self.assertEqual(sizeindex.validate_index_path(str(database)),
                         os.path.realpath(str(database)))
        for bad_mode in (0o644, 0o640, 0o604):
            with self.subTest(db_mode=oct(bad_mode)):
                os.chmod(database, bad_mode)
                with self.assertRaises(ValueError):
                    sizeindex.validate_index_path(str(database))
        os.chmod(database, 0o600)
        for bad_mode in (0o755, 0o770, 0o705):
            with self.subTest(dir_mode=oct(bad_mode)):
                os.chmod(private_dir, bad_mode)
                with self.assertRaises(ValueError):
                    sizeindex.validate_index_path(str(database))


class FreshnessTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.source = self.root / 'album.flac'
        self.source.write_bytes(b'not audio; stat only')
        self.fp = FusePath(str(self.source.with_suffix('')), '.flac', True, 1)
        self.path = self.fp.vpath
        albuminfo.get.cache_clear()
        self.addCleanup(albuminfo.get.cache_clear)

    def manager(self, **kwargs):
        with patch('trackfs.sizeindex.resolve_helper', return_value='helper'), \
                patch('trackfs.sizeindex.command_version', return_value='v1'), \
                patch('trackfs.sizeindex.SizeIndex'):
            manager = TrackManager(**kwargs)
        self.addCleanup(manager.preload_pool.shutdown, wait=True)
        return manager

    def test_disabled_options_never_resolve_or_spawn(self):
        with patch('trackfs.sizeindex.resolve_helper') as resolve, \
                patch('trackfs.sizeindex.run') as run:
            manager = self.manager()
        resolve.assert_not_called()
        run.assert_not_called()
        self.assertIsNone(manager.size_index)
        self.assertIsNone(manager._generation(self.fp))

    def test_lru_refreshes_source_cue_art_changes_and_absence(self):
        self.assertEqual(albuminfo.get.cache_info().maxsize, 256)
        initial = albuminfo.get(str(self.source))
        self.assertIs(initial, albuminfo.get(str(self.source)))
        for path in (self.source, self.root / 'album.cue', self.root / 'album.flac.CUE',
                     self.root / 'folder.jpg', self.root / 'album.jpg'):
            with self.subTest(path=path):
                previous = albuminfo.get(str(self.source))
                path.write_bytes(b'changed and a different length')
                current = albuminfo.get(str(self.source))
                self.assertIsNot(previous, current)
                if path != self.source:
                    path.unlink()
                    self.assertIsNot(current, albuminfo.get(str(self.source)))

    def test_key_is_raw_sha256_and_generations_cover_config_strategy_versions(self):
        exact = self.manager(index_db='private.db')
        reuse = self.manager(reuse_frames=True)
        expected = hashlib.sha256(os.fsencode(sizeindex.canonical_path(self.path))).hexdigest()
        self.assertEqual(exact._index_key(self.path), expected)
        first = exact._generation(self.fp)
        self.assertRegex(first, '^[0-9a-f]{64}$')
        self.assertNotEqual(first, reuse._generation(self.fp))
        with patch.object(albuminfo.AlbumInfo, 'IGNORE_TAGS_REX', re.compile('COMMENT')):
            self.assertNotEqual(first, exact._generation(self.fp))
        exact._versions = ('changed',)
        self.assertNotEqual(first, exact._generation(self.fp))

    def test_missing_helper_index_falls_back_but_reuse_fails_closed(self):
        with patch('trackfs.sizeindex.resolve_helper', return_value=None), \
                self.assertLogs('trackfs.flactracks', level='WARNING'):
            manager = TrackManager(index_db='private.db')
        self.addCleanup(manager.preload_pool.shutdown, wait=True)
        self.assertIsNone(manager.size_index)
        with patch('trackfs.sizeindex.resolve_helper', return_value=None), \
                self.assertRaises(FlacSplitException):
            TrackManager(reuse_frames=True)

    def test_index_hit_needs_no_audio_or_process_and_rechecks_signature(self):
        manager = self.manager(index_db='private.db')
        manager.size_index.get.return_value = 123
        with patch('trackfs.flactracks.albuminfo.get') as meta, \
                patch.object(manager, 'prepare_track') as prepare, \
                patch('trackfs.flactracks.run') as run:
            self.assertEqual(manager.estimate_track_file_size(self.path, self.fp), 123)
        meta.assert_not_called()
        prepare.assert_not_called()
        run.assert_not_called()
        with patch.object(manager, '_generation', side_effect=['before', 'after']), \
                self.assertRaises(BlockingIOError) as error:
            manager.estimate_track_file_size(self.path, self.fp)
        self.assertEqual(error.exception.errno, errno.EAGAIN)

    def test_index_read_failure_uses_measured_file_and_releases_reference(self):
        manager = self.manager(index_db='private.db')
        manager.size_index.get.return_value = None
        output = self.root / 'generated'
        output.write_bytes(b'exactly measured')
        with patch.object(manager, 'prepare_track', return_value=str(output)) as prepare, \
                patch.object(manager, 'release_track') as release:
            self.assertEqual(manager.estimate_track_file_size(self.path, self.fp), output.stat().st_size)
        prepare.assert_called_once_with(self.path, self.fp)
        release.assert_called_once_with(self.path, self.fp)

    def test_stale_active_protected_until_release_then_idle_evicted(self):
        manager = self.manager(index_db='private.db')
        output = self.root / 'old-output'
        output.write_bytes(b'old bytes')
        generation = manager._generation(self.fp)
        manager.registry[self.path] = TrackInfo(str(output), generation=generation, source_fp=self.fp)
        descriptor = os.open(str(output), os.O_RDONLY)
        self.addCleanup(os.close, descriptor)
        self.source.write_bytes(b'new source generation')
        for operation in (manager.prepare_track, manager.estimate_track_file_size):
            with self.assertRaises(BlockingIOError) as error:
                operation(self.path, self.fp)
            self.assertEqual(error.exception.errno, errno.EAGAIN)
        self.assertEqual(os.read(descriptor, 100), b'old bytes')
        self.assertTrue(output.exists())
        # Windows cannot unlink an open file, unlike Linux: close before the
        # reference release so this test covers portable registry semantics.
        os.close(descriptor)
        self._cleanups.pop()  # The descriptor is already closed.
        manager.release_track(self.path, self.fp)
        self.assertNotIn(self.path, manager.registry)
        self.assertFalse(output.exists())

    def test_source_change_during_publication_rejects_and_does_not_index(self):
        manager = self.manager(index_db='private.db')
        output = self.root / 'unpublished'
        output.write_bytes(b'output')
        manager._pending_generations[self.path] = (self.fp, manager._generation(self.fp))
        manager._announce(self.path)
        self.source.write_bytes(b'changed during conversion')
        with patch('trackfs.flactracks.Thread'), self.assertRaises(BlockingIOError):
            manager._add(self.path, str(output))
        manager.size_index.put.assert_not_called()
        self.assertIsNone(manager.registry[self.path])

    def _make_flac_album(self, tags=None, pictures=None):
        album = create_autospec(albuminfo.AlbumInfo, instance=True)
        album.format.return_value = 'FLAC'
        track = Track(1, 'AUDIO', start=Time(0, 0, 0), end=Time(0, 1, 0))
        album.track.return_value = track
        album.tracks.return_value = [track]
        album.meta = SimpleNamespace(
            info=SimpleNamespace(sample_rate=44100, channels=2, bits_per_sample=16, total_samples=44100),
            pictures=[] if pictures is None else pictures,
        )
        album.track_tags.return_value = {'TITLE': ['Track']} if tags is None else tags
        return album

    def _mock_encoded_flac(self):
        encoded = create_autospec(FLAC, instance=True)
        encoded.info = SimpleNamespace(total_samples=44100, sample_rate=44100, channels=2, bits_per_sample=16)
        return encoded

    def test_cleanup_cache_evicts_stale_idle_but_keeps_fresh_and_active(self):
        manager = self.manager(index_db='private.db')
        manager.temp_file_ttl = 3600
        manager.cache_max_bytes = 1024 * 1024
        output = self.root / 'cached.flac'
        output.write_bytes(b'cached')
        generation = manager._generation(self.fp)
        manager.registry[self.path] = TrackInfo(
            str(output), ref_count=0, last_accessed=time.time(),
            duration=1.0, size_bytes=6, generation=generation, source_fp=self.fp)
        manager._cleanup_cache()
        self.assertIn(self.path, manager.registry)
        self.assertTrue(output.exists())
        # Mutate the source so the entry becomes stale while active.
        manager.registry[self.path] = TrackInfo(
            str(output), ref_count=1, last_accessed=time.time(),
            duration=1.0, size_bytes=6, generation=generation, source_fp=self.fp)
        self.source.write_bytes(b'new source content with different size')
        manager._cleanup_cache()
        self.assertIn(self.path, manager.registry)
        self.assertTrue(output.exists())
        # Once idle, stale entry is evicted even before TTL or byte budget.
        manager.registry[self.path] = TrackInfo(
            str(output), ref_count=0, last_accessed=time.time(),
            duration=1.0, size_bytes=6, generation=generation, source_fp=self.fp)
        manager._cleanup_cache()
        self.assertNotIn(self.path, manager.registry)
        self.assertFalse(output.exists())

    def test_extract_flac_track_reuse_frames_exit_0_reuses_without_decode(self):
        manager = self.manager(reuse_frames=True)
        album = self._make_flac_album()
        temporary = self.root / 'reused.flac'
        temporary.touch()
        encoded = self._mock_encoded_flac()
        with patch.object(manager, '_new_temp_filename', return_value=str(temporary)), \
                patch.object(manager, '_find_album_art', return_value=None), \
                patch.object(manager, '_add') as publish, \
                patch('trackfs.flactracks.FLAC', return_value=encoded), \
                patch('trackfs.flactracks.Popen') as popen, \
                patch('trackfs.flactracks.run', return_value=subprocess.CompletedProcess([], 0)) as run:
            result = manager._extract_flac_track(self.path, self.fp, album)
        self.assertEqual(result, str(temporary))
        self.assertTrue(temporary.exists())
        popen.assert_not_called()
        run.assert_called_once()
        self.assertEqual(run.call_args[0][0], [manager.helper, 'splice', self.fp.source, '0', '44100'])
        self.assertFalse(run.call_args[1].get('shell', False))
        encoded.clear.assert_called_once_with()
        encoded.save.assert_called_once_with()
        publish.assert_called_once_with(self.path, str(temporary), 1.0)

    def test_extract_flac_track_reuse_frames_exit_3_falls_back(self):
        manager = self.manager(reuse_frames=True)
        album = self._make_flac_album()
        temporary = self.root / 'fallback.flac'
        temporary.touch()
        encoded = self._mock_encoded_flac()
        with patch.object(manager, '_new_temp_filename', return_value=str(temporary)), \
                patch.object(manager, '_find_album_art', return_value=None), \
                patch.object(manager, '_add') as publish, \
                patch('trackfs.flactracks.FLAC', return_value=encoded), \
                patch('trackfs.flactracks.Popen') as popen, \
                patch('trackfs.flactracks.run', side_effect=[
                    subprocess.CompletedProcess([], 3),
                    subprocess.CompletedProcess([], 0),
                ]) as run:
            decoder = popen.return_value.__enter__.return_value
            decoder.wait.return_value = 0
            result = manager._extract_flac_track(self.path, self.fp, album)
        self.assertEqual(result, str(temporary))
        self.assertTrue(temporary.exists())
        self.assertEqual(run.call_count, 2)
        self.assertEqual(run.call_args_list[0][0][0], [manager.helper, 'splice', self.fp.source, '0', '44100'])
        self.assertEqual(run.call_args_list[1][0][0][0], 'flac')
        popen.assert_called_once()
        publish.assert_called_once_with(self.path, str(temporary), 1.0)

    def test_extract_flac_track_reuse_frames_error_cleans_up(self):
        manager = self.manager(reuse_frames=True)
        album = self._make_flac_album()
        cases = (
            (subprocess.CompletedProcess([], 1), 'exit 1'),
            (subprocess.CompletedProcess([], 2), 'exit 2'),
            (subprocess.TimeoutExpired('helper', 120), 'failed or timed out'),
        )
        for outcome, message in cases:
            with self.subTest(outcome=outcome):
                temporary = self.root / 'failed-splice.flac'
                temporary.touch()
                run_kwargs = {'side_effect': outcome} if isinstance(outcome, BaseException) else {'return_value': outcome}
                with patch.object(manager, '_new_temp_filename', return_value=str(temporary)), \
                        patch.object(manager, '_find_album_art', return_value=None), \
                        patch.object(manager, '_add') as publish, \
                        patch('trackfs.flactracks.FLAC') as metadata, \
                        patch('trackfs.flactracks.Popen') as popen, \
                        patch('trackfs.flactracks.run', **run_kwargs):
                    with self.assertRaisesRegex(FlacSplitException, message):
                        manager._extract_flac_track(self.path, self.fp, album)
                self.assertFalse(temporary.exists())
                popen.assert_not_called()
                metadata.assert_not_called()
                publish.assert_not_called()

    def test_extract_flac_track_reuse_frames_local_art_bypasses_splice(self):
        manager = self.manager(reuse_frames=True)
        album = self._make_flac_album(pictures=[])
        art = self.root / 'folder.jpg'
        art.write_bytes(b'art')
        temporary = self.root / 'art-fallback.flac'
        temporary.touch()
        encoded = self._mock_encoded_flac()
        with patch.object(manager, '_new_temp_filename', return_value=str(temporary)), \
                patch.object(manager, '_find_album_art', return_value=str(art)), \
                patch.object(manager, '_add') as publish, \
                patch('trackfs.flactracks.FLAC', return_value=encoded), \
                patch('trackfs.flactracks.Popen') as popen, \
                patch('trackfs.flactracks.run', return_value=subprocess.CompletedProcess([], 0)) as run:
            decoder = popen.return_value.__enter__.return_value
            decoder.wait.return_value = 0
            result = manager._extract_flac_track(self.path, self.fp, album)
        self.assertEqual(result, str(temporary))
        run.assert_called_once()
        encode_args = run.call_args[0][0]
        self.assertEqual(encode_args[0], 'flac')
        self.assertNotIn('splice', encode_args)
        self.assertIn(f'--picture={art}', encode_args)
        popen.assert_called_once()
        publish.assert_called_once_with(self.path, str(temporary), 1.0)


@unittest.skipUnless(sizeindex.resolve_helper() is not None, 'trackfs-plan helper is not installed')
class SizeIndexHelperIntegrationTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix='trackfs-sizeindex-')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.index_dir = self.root / 'index'
        self.index_dir.mkdir()
        if os.name == 'posix':
            os.chmod(self.index_dir, 0o700)
        self.db_path = self.index_dir / 'sizes.db'
        self.helper = sizeindex.resolve_helper()
        albuminfo.get.cache_clear()
        self.addCleanup(albuminfo.get.cache_clear)

    def _cleanup_manager(self, manager):
        manager.preload_pool.shutdown(wait=True)
        if getattr(manager, 'size_index', None) is not None:
            manager.size_index.close()
        for info in list(manager.registry.values()):
            if info is not None:
                TrackManager._remove_temp_file(info.temp_file_path)

    def test_helper_index_init_put_get_wal_schema_and_permissions(self):
        self.assertEqual(sizeindex.validate_index_path(str(self.db_path)),
                         os.path.realpath(str(self.db_path)))
        index = sizeindex.SizeIndex(self.db_path, self.helper)
        self.addCleanup(index.close)
        self.assertTrue(index.enabled)
        self.assertTrue(self.db_path.is_file())
        if os.name == 'posix':
            self.assertEqual(stat.S_IMODE(os.stat(self.db_path).st_mode), 0o600)
        uri = self.db_path.absolute().as_uri() + '?mode=ro'
        with closing(sqlite3.connect(uri, uri=True, timeout=0.25)) as connection:
            self.assertEqual(connection.execute('PRAGMA journal_mode').fetchone()[0], 'wal')
            self.assertEqual(connection.execute('PRAGMA application_id').fetchone()[0], 0x54524653)
            self.assertEqual(connection.execute('PRAGMA user_version').fetchone()[0], 1)
            tables = connection.execute(
                "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name"
            ).fetchall()
            self.assertEqual(tables, [('track_sizes',)])
        key = 'a' * 64
        gen1 = 'b' * 64
        gen2 = 'c' * 64
        self.assertIsNone(index.get(key, gen1))
        index.put(key, gen1, 4096)
        self.assertEqual(index.get(key, gen1), 4096)
        self.assertIsNone(index.get(key, gen2))
        index.put(key, gen2, 8192)
        self.assertIsNone(index.get(key, gen1))
        self.assertEqual(index.get(key, gen2), 8192)
        with closing(sqlite3.connect(uri, uri=True, timeout=0.25)) as connection:
            self.assertEqual(connection.execute('SELECT COUNT(*) FROM track_sizes').fetchone()[0], 1)

    @unittest.skipUnless(shutil.which('flac'), 'flac CLI is not installed')
    def test_restart_hit_without_decode_or_helper_and_mutation_invalidation(self):
        source_dir = self.root / 'music'
        source_dir.mkdir()
        tmp_dir = self.root / 'tmp'
        tmp_dir.mkdir()
        source = source_dir / 'album.flac'
        rate = 44100
        total = rate * 2
        pcm = b''.join(((i * 7919 + channel * 104729) % 65536 - 32768).to_bytes(2, 'little', signed=True)
                       for i in range(total) for channel in range(2))
        subprocess.run(
            ['flac', '-sf0', '--blocksize=4096', '--force-raw-format', '--endian=little',
             '--sign=signed', '--channels=2', '--bps=16', f'--sample-rate={rate}',
             '-o', str(source), '-'],
            input=pcm, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True,
        )
        cue = source_dir / 'album.cue'
        cue.write_text(
            'TITLE "Album"\nFILE "album.flac" WAVE\n'
            '  TRACK 01 AUDIO\n    TITLE "First"\n    PERFORMER "Artist A"\n    INDEX 01 00:00:00\n'
            '  TRACK 02 AUDIO\n    TITLE "Second"\n    INDEX 01 00:01:00\n',
            encoding='utf-8',
        )
        validated_db = sizeindex.validate_index_path(str(self.db_path), str(source_dir))
        fp = FusePath(str(source.with_suffix('')), '.flac', True, 1, 'First')

        def new_temp():
            fd, name = tempfile.mkstemp(dir=str(tmp_dir))
            os.close(fd)
            return name

        cold = TrackManager(index_db=validated_db)
        self.addCleanup(self._cleanup_manager, cold)
        with patch.object(cold, '_new_temp_filename', side_effect=new_temp):
            cold_size = cold.estimate_track_file_size(fp.vpath, fp)
        self.assertGreater(cold_size, 0)
        key = cold._index_key(fp.vpath)
        initial_gen = cold._generation(fp)
        self.assertEqual(cold.size_index.get(key, initial_gen), cold_size)

        # Restart manager: stat/estimate_track_file_size must hit DB without decoding or spawning helper.
        warm = TrackManager(index_db=validated_db)
        self.addCleanup(self._cleanup_manager, warm)
        with patch('trackfs.flactracks.albuminfo.get') as meta_get, \
                patch('trackfs.flactracks.Popen') as popen, \
                patch('trackfs.flactracks.run') as ft_run, \
                patch('trackfs.sizeindex.run') as si_run, \
                patch.object(warm, 'prepare_track') as prepare:
            self.assertEqual(warm.estimate_track_file_size(fp.vpath, fp), cold_size)
        meta_get.assert_not_called()
        popen.assert_not_called()
        ft_run.assert_not_called()
        si_run.assert_not_called()
        prepare.assert_not_called()

        try:
            from trackfs.fuseops import TrackFSOps
        except ImportError:
            TrackFSOps = None
        if TrackFSOps is not None:
            ops = TrackFSOps(str(source_dir), index_db=validated_db)
            self.addCleanup(self._cleanup_manager, ops.tracks)
            with patch('trackfs.flactracks.albuminfo.get') as meta_get, \
                    patch('trackfs.flactracks.Popen') as popen, \
                    patch('trackfs.flactracks.run') as ft_run, \
                    patch('trackfs.sizeindex.run') as si_run, \
                    patch.object(ops.tracks, 'prepare_track') as prepare:
                self.assertEqual(ops.getattr(fp.vpath)['st_size'], cold_size)
            meta_get.assert_not_called()
            popen.assert_not_called()
            ft_run.assert_not_called()
            si_run.assert_not_called()
            prepare.assert_not_called()

        # Art mutation invalidates persisted generation.
        art = source_dir / 'folder.jpg'
        art.write_bytes(b'fake-jpeg-art')
        gen_art = warm._generation(fp)
        self.assertNotEqual(gen_art, initial_gen)
        self.assertIsNone(warm.size_index.get(key, gen_art))
        art.unlink()

        # CUE mutation invalidates persisted generation and produces a refreshed size.
        cue.write_text(
            'TITLE "Album"\nFILE "album.flac" WAVE\n'
            '  TRACK 01 AUDIO\n    TITLE "First"\n    PERFORMER "Updated Artist Name"\n    INDEX 01 00:00:00\n'
            '  TRACK 02 AUDIO\n    TITLE "Second"\n    INDEX 01 00:01:00\n',
            encoding='utf-8',
        )
        gen_cue = warm._generation(fp)
        self.assertNotEqual(gen_cue, initial_gen)
        self.assertIsNone(warm.size_index.get(key, gen_cue))
        with patch.object(warm, '_new_temp_filename', side_effect=new_temp), \
                patch.object(warm, '_extract_flac_track', wraps=warm._extract_flac_track) as extract:
            refreshed_size = warm.estimate_track_file_size(fp.vpath, fp)
        extract.assert_called_once()
        self.assertGreater(refreshed_size, 0)
        self.assertEqual(warm.size_index.get(key, gen_cue), refreshed_size)
        refreshed_file = warm.registry[fp.vpath].temp_file_path
        self.assertEqual(FLAC(str(refreshed_file))['artist'], ['Updated Artist Name'])

        # Source FLAC mutation invalidates persisted generation.
        meta = FLAC(str(source))
        meta['COMMENT'] = ['Mutated source tag']
        meta.save()
        gen_src = warm._generation(fp)
        self.assertNotEqual(gen_src, gen_cue)
        self.assertIsNone(warm.size_index.get(key, gen_src))


if __name__ == '__main__':
    unittest.main()
