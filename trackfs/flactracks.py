#!/usr/bin/env python3
#
# Copyright 2020-2021 by Andreas Schmidt
# All rights reserved.
# This file is part of the trackfs project
# and licensed under the terms of the GNU Lesser General Public License v3.0.
# See https://github.com/andresch/trackfs for details.
#

# Keep typing aliases compatible with the supported Python 3.8 runtime.
# ruff: noqa: UP006, UP007, UP035, UP045
import errno
import hashlib
import logging
import os
import shlex
import time
import wave
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field, replace
from math import trunc
from subprocess import DEVNULL, PIPE, Popen, SubprocessError, run
from tempfile import mkstemp
from threading import Condition, RLock, Thread
from typing import Dict, Optional, Tuple, Union

import psutil
import mutagen
from mutagen.flac import FLAC

from . import albuminfo, sizeindex
from .cuesheet import Track
from .fusepath import FusePath

FilePath = Union[str, os.PathLike]

log = logging.getLogger(__name__)
# CPU論理コア数の格納。
cpu_cores = str(max(1, psutil.cpu_count() or 1))

class FlacSplitException(Exception):
    pass


@dataclass(frozen=True)
class TrackInfo:
    temp_file_path: FilePath
    ref_count: int = 1
    last_accessed: float = field(default_factory=time.time)
    duration: float = 0.0
    size_bytes: int = 0
    generation: Optional[str] = None
    source_fp: Optional[FusePath] = None


class TrackManager:
    """Keeps track of all individual tracks that currently get processed

    Each track has a unique key (usually the path of the virtual track file).

    The registry distinguishes three states for a track:
    * Unregistered: The track is not (yet) known to the registry
    * Announced: The track is known, but not yet available yet (processing still ongoing)
    * Available: The information about the track is available.

    """

    DEFAULT_TEMP_FILE_TTL = 60
    DEFAULT_CACHE_MAX_BYTES = 1024 * 1024 * 1024
    # Include running checks in the limit; never let read traffic build an
    # unbounded ThreadPoolExecutor queue while converters or storage are slow.
    MAX_PRELOAD_CHECKS = 64
    # We should keep the lead time big enough, as the calculation of the
    # remaining track time is based on percentage of file-size
    DEFAULT_PRELOAD_LEAD_TIME = DEFAULT_TEMP_FILE_TTL // 2

    def __init__(self, index_db=None, reuse_frames=False) -> None:
        self.reuse_frames = reuse_frames
        self._freshness_enabled = index_db is not None or reuse_frames
        self._pending_generations = {}
        self.size_index = None
        self.helper = None
        self._versions = None
        if self._freshness_enabled:
            self.helper = sizeindex.resolve_helper()
            if self.helper is None:
                if reuse_frames:
                    raise FlacSplitException('--reuse-frames requires trackfs-plan')
                log.warning('trackfs-plan unavailable; size index disabled, using exact generation')
            else:
                try:
                    self._versions = (mutagen.version_string,
                                      sizeindex.command_version('flac'),
                                      sizeindex.command_version(self.helper))
                except (OSError, ValueError, UnicodeError, SubprocessError):
                    log.exception('cannot identify encoder/helper versions; persistent size index disabled')
                if index_db is not None and self._versions is not None:
                    self.size_index = sizeindex.SizeIndex(index_db, self.helper)
        self.rwlock: RLock = RLock()
        self.track_ready = Condition(self.rwlock)
        self.registry: Dict[FilePath, Optional[TrackInfo]] = {}
        self.preload_pool: ThreadPoolExecutor = ThreadPoolExecutor(max_workers=2, thread_name_prefix="preload")
        self.preloaded_next_tracks: Dict[FilePath, FusePath] = {}
        self.pending_preloads = set()
        self.queued_preload_checks = set()
        # Default to half the track duration; allow an explicit legacy override.
        self.preload_lead_time: Optional[float] = None
        self.temp_file_ttl: int = TrackManager.DEFAULT_TEMP_FILE_TTL
        self.cache_max_bytes = self.DEFAULT_CACHE_MAX_BYTES
        self._cleanup_thread = None

    def _publish_track(
        self,
        key: FilePath,
        track_file: FilePath,
        duration: float,
        size: int,
        generation: Optional[str],
        fp: Optional[FusePath],
    ) -> None:
        self.registry[key] = TrackInfo(
            track_file, duration=duration, size_bytes=size,
            generation=generation, source_fp=fp,
        )
        self._cleanup_cache()
        self._pending_generations.pop(key, None)
        self.track_ready.notify_all()
        if self._cleanup_thread is None:
            self._cleanup_thread = Thread(target=self._cleanup, name="track-cache", daemon=True)
            self._cleanup_thread.start()

    def _add(self, key: FilePath, track_file: FilePath, duration: float = 0.0) -> None:
        try:
            size = os.stat(track_file).st_size
        except OSError as exc:
            raise FlacSplitException(f'cannot cache generated track "{key}"') from exc
        with self.rwlock:
            pending = self._pending_generations.get(key)
            fp, generation = pending if pending is not None else (None, None)
            if fp is not None and self._generation(fp) != generation:
                raise BlockingIOError(errno.EAGAIN, 'source or sidecar changed during extraction')
            size_index = self.size_index
            if size_index is None or generation is None:
                self._publish_track(key, track_file, duration, size, generation, fp)
                return
        size_index.put(self._index_key(key), generation, size)
        with self.rwlock:
            # A helper write can take time; never publish audio from an
            # obsolete snapshot, even if an obsolete DB row was inserted.
            if (self._pending_generations.get(key) != (fp, generation)
                    or (fp is not None and self._generation(fp) != generation)):
                raise BlockingIOError(errno.EAGAIN, 'source changed during size publication')
            self._publish_track(key, track_file, duration, size, generation, fp)

    def _cleanup_cache(self) -> None:
        """Expire idle files and enforce the byte budget, never evicting a user.

        The budget covers published cache files. Active tracks and converter
        scratch files can temporarily exceed it. Idle files are LRU victims
        even before their normal TTL when a metadata scan fills the cache.
        """
        with self.rwlock:
            available = [(key, info) for key, info in self.registry.items() if info is not None]
            total = sum(info.size_bytes for _, info in available)
            now = time.time()
            idle = sorted((item for item in available if item[1].ref_count <= 0),
                          key=lambda item: item[1].last_accessed)
            for key, info in idle:
                expired = now - info.last_accessed > max(self.temp_file_ttl, 2 * info.duration)
                stale = False
                if info.source_fp is not None:
                    try:
                        stale = self._generation(info.source_fp) != info.generation
                    except OSError:
                        log.exception('cannot check cached source freshness; evicting idle output')
                        stale = True
                if not expired and not stale and total <= self.cache_max_bytes:
                    continue
                # Keep deletion atomic with reference acquisition. Remove the
                # registry entry only after unlink succeeds, so errors can retry.
                try:
                    self._remove_temp_file(info.temp_file_path)
                except OSError:
                    log.exception(f'could not delete cached track "{key}"')
                    continue
                del self.registry[key]
                total -= info.size_bytes

    def _cleanup(self) -> None:
        # One lazy worker per manager, rather than one sleeping thread for each
        # track produced during a large library scan. Exit when the cache drains.
        with self.track_ready:
            try:
                while self.registry:
                    self._cleanup_cache()
                    if not self.registry:
                        break
                    self.track_ready.wait(timeout=max(0.01, self.temp_file_ttl / 2))
            finally:
                self._cleanup_thread = None

    def _is_unregistered(self, key: FilePath) -> bool:
        """Is the track at the given key not yet registered?"""
        with self.rwlock:
            return key not in self.registry

    def _announce(self, key: FilePath) -> None:
        """Announce that a new track will get processed soon"""
        with self.rwlock:
            self.registry[key] = None

    def _is_announced(self, key: FilePath) -> bool:
        """Is the track registered, but not yet processed?"""
        with self.rwlock:
            # default value "" for get ensures that we don't
            # treat unknown tracks as announced
            return self.registry.get(key, "") is None

    def _is_registered(self, key: FilePath) -> bool:
        with self.rwlock:
            return isinstance(self.registry.get(key), TrackInfo)

    def _change_usage(self, key: FilePath, delta: int) -> TrackInfo:
        with self.rwlock:
            info = self[key]
            info = replace(info, ref_count=info.ref_count + delta, last_accessed=time.time())
            self.registry[key] = info
        return info

    def __getitem__(self, key: FilePath) -> TrackInfo:
        with self.rwlock:
            info = self.registry[key]
            if info is None:
                raise RuntimeError(f'track "{key}" is not ready')
            return info

    def get(self, key: FilePath, default: Optional[TrackInfo] = None) -> Optional[TrackInfo]:
        with self.rwlock:
            return self.registry.get(key, default)

    def __delitem__(self, key: FilePath) -> None:
        with self.rwlock:
            del self.registry[key]
            self.track_ready.notify_all()

    @staticmethod
    def _index_key(path):
        return hashlib.sha256(os.fsencode(sizeindex.canonical_path(path))).hexdigest()

    def _generation(self, fp):
        if not self._freshness_enabled:
            return None
        ignore = albuminfo.AlbumInfo.IGNORE_TAGS_REX
        return sizeindex.digest({
            'schema': 'trackfs-exact-v2',
            'source': sizeindex.canonical_path(fp.source),
            'track': fp.num,
            'signature': albuminfo.freshness_signature(fp.source),
            'ignore': (ignore.pattern, ignore.flags),
            'versions': self._versions,
            'mode': 'reuse-frames-or-exact' if self.reuse_frames else 'exact',
            'encoder': ('flac-level0', cpu_cores),
        })

    def _check_cached_generation(self, path, generation):
        """Old active handles survive, but no new access may reuse their bytes."""
        info = self.get(path)
        if info is None or info.generation == generation:
            return
        if info.ref_count > 0:
            raise BlockingIOError(errno.EAGAIN, 'stale track still has active handles')
        self._remove_temp_file(info.temp_file_path)
        del self[path]

    @staticmethod
    def _tag_as_flac_arg(tag_name, tag_value):
        # for whatever weird reason quote has a problem with some values if
        # not casted into str before
        # Preserve the WAVE encoder's existing command-line tag normalization.
        return f"--tag={shlex.quote(str(tag_name).strip())}={shlex.quote(str(tag_value).strip())}"

    @staticmethod
    def track_tags_as_flac_args(album_info, num):
        tags = album_info.track_tags(num)

        log.debug(f"tags for current track: {tags}")
        return ' '.join([TrackManager._tag_as_flac_arg(k, v) for k, vs in tags.items() for v in vs])

    @staticmethod
    def _new_temp_filename() -> str:
        (fh, temp_file) = mkstemp()
        # we don't want to process the file in python; just want a unique filename
        # that we let flac write the track into
        # => close right away
        os.close(fh)
        return temp_file

    @staticmethod
    def _remove_temp_file(path: FilePath) -> None:
        try:
            os.remove(path)
        except FileNotFoundError:
            log.debug(f'temporary file already removed: "{path}"')

    @staticmethod
    def _find_album_art(fp: FusePath) -> Optional[FilePath]:
        for fn in [
            fp.source_root+".jpg",
            os.path.join(os.path.dirname(fp.source_root), 'folder.jpg')
        ]:
            if os.path.exists(fn):
                return fn
        return None

    def _extract_flac_track(self, path: FilePath, fp: FusePath, album_info: albuminfo.AlbumInfo) -> FilePath:
        """Extract and encode a track without interpreting filenames as shell code."""
        log.info(f'open track "{path}"')
        track = album_info.track(fp.num)
        if track is None or track.start is None or track.end is None:
            raise FlacSplitException(f'missing track or timestamps for "{path}"')
        source_info = album_info.meta.info
        start = track.start.samples(source_info.sample_rate)
        # The final end is STREAMINFO's sample count, not a CD-frame-rounded
        # duration. Floor intermediate absolute boundaries, never durations.
        end = (source_info.total_samples if track is album_info.tracks()[-1]
               else track.end.samples(source_info.sample_rate))
        if not 0 <= start < end <= source_info.total_samples:
            raise FlacSplitException(f'invalid sample boundaries for "{path}": {start}..{end}')
        track_file = self._new_temp_filename()
        try:
            pictures = album_info.meta.pictures
            local_art = self._find_album_art(fp) if not pictures else None
            picture_args = [f'--picture={local_art}'] if local_art else []
            reused = False
            # External art needs the existing encoder import path; a raw splice
            # deliberately has no artwork decoder or format guessing.
            if self.reuse_frames and local_art is None:
                try:
                    with open(track_file, 'wb') as destination:
                        result = run([self.helper, 'splice', fp.source, str(start), str(end)],
                                     stdout=destination, stderr=PIPE, timeout=120)
                except (OSError, SubprocessError) as exc:
                    raise FlacSplitException('frame splice failed or timed out') from exc
                if result.returncode == 0:
                    reused = True
                elif result.returncode != 3:
                    raise FlacSplitException(f'frame splice failed with exit {result.returncode}')
                else:
                    log.info('frame splice unsupported; using exact decode/encode')
            if not reused:
                # Do not use -F (decode through errors): damaged input must fail.
                decode_cmd = ['flac', '-dsc', f'--skip={start}', f'--until={end}', fp.source]
                encode_cmd = ['flac', '-sf0j', cpu_cores, *picture_args, '-o', track_file, '-']
                log.debug(f'extracting track with commands: {decode_cmd!r} | {encode_cmd!r}')
                with Popen(decode_cmd, stdout=PIPE, stderr=DEVNULL) as decoder:
                    assert decoder.stdout is not None
                    try:
                        encoded = run(encode_cmd, stdin=decoder.stdout, stdout=None, stderr=DEVNULL)
                    finally:
                        # Closing our copy also prevents a blocked decoder if encoding fails.
                        decoder.stdout.close()
                    decode_rc = decoder.wait()
                if encoded.returncode != 0 or decode_rc != 0:
                    raise FlacSplitException(f'failed to extract track #{fp.num} from file "{fp.source}"')
            # Vorbis comments are not command-line strings: preserve duplicate
            # values, newlines, whitespace and Unicode verbatim with mutagen.
            output = FLAC(track_file)
            if output.info.total_samples != end - start:
                raise FlacSplitException(
                    f'wrong sample count for track #{fp.num} from file "{fp.source}": '
                    f'expected {end - start}, got {output.info.total_samples}')
            for attribute in ('sample_rate', 'channels', 'bits_per_sample'):
                if getattr(output.info, attribute) != getattr(source_info, attribute):
                    raise FlacSplitException(f'wrong {attribute} in generated track #{fp.num}')
            output.clear()
            for name, values in album_info.track_tags(fp.num).items():
                output[name] = [str(value) for value in values]
            if pictures:
                output.clear_pictures()
                for picture in pictures:
                    output.add_picture(picture)
            output.save()
            self._add(path, track_file, (end - start) / source_info.sample_rate)
            return track_file
        except Exception:
            self._remove_temp_file(track_file)
            raise

    def _extract_wave_track(self, path: FilePath, fp: FusePath, album_info: albuminfo.AlbumInfo) -> FilePath:
        """Extract WAVE frames, encode them, and always remove the intermediate file."""
        log.info(f'open track "{path}"')
        track = album_info.track(fp.num)
        if track is None or track.start is None or track.end is None:
            raise FlacSplitException(f'missing track or timestamps for "{path}"')
        track_file = self._new_temp_filename()
        wave_track_file = None
        try:
            wave_track_file = self._new_temp_filename()
            with wave.open(fp.source, 'r') as wav_in:
                params = wav_in.getparams()
                wav_in.setpos(trunc(track.start.seconds() * params.framerate))
                nframes = trunc(track.duration.seconds() * params.framerate)
                with wave.open(wave_track_file, 'w') as wav_out:
                    wav_out.setparams((params.nchannels, params.sampwidth, params.framerate, nframes, params.comptype, params.compname))
                    while nframes > 0:
                        frames = min(nframes, 512 * 1025)
                        wav_out.writeframes(wav_in.readframes(frames))
                        nframes -= frames

            local_art = self._find_album_art(fp)
            picture_args = [f'--picture={local_art}'] if local_art else []
            flac_cmd = ['flac', '-sf0j', cpu_cores, *shlex.split(self.track_tags_as_flac_args(album_info, fp.num)), *picture_args, '-o', track_file, wave_track_file]
            log.debug(f'extracting track with command: {flac_cmd!r}')
            if run(flac_cmd, stdout=None, stderr=DEVNULL).returncode != 0:
                raise FlacSplitException(f'failed to extract track #{fp.num} from file "{fp.source}"')
            if self._freshness_enabled:
                output = FLAC(track_file)
                expected = trunc(track.duration.seconds() * params.framerate)
                if (output.info.total_samples != expected
                        or output.info.sample_rate != params.framerate
                        or output.info.channels != params.nchannels
                        or output.info.bits_per_sample != params.sampwidth * 8):
                    raise FlacSplitException('invalid generated WAVE track format or sample count')
            self._add(path, track_file, track.duration.seconds())
            return track_file
        except Exception:
            self._remove_temp_file(track_file)
            raise
        finally:
            if wave_track_file is not None:
                self._remove_temp_file(wave_track_file)

    def prepare_track(self, path: FilePath, fp: FusePath) -> FilePath:
        log.info(f'prepare track "{path}"')
        assert fp.is_track
        with self.track_ready:
            while True:
                generation = self._generation(fp)
                self._check_cached_generation(path, generation)
                if self._is_unregistered(path):
                    self._announce(path)
                    if self._freshness_enabled:
                        self._pending_generations[path] = (fp, generation)
                    break
                if self._is_registered(path):
                    # Acquire the reference before cleanup can expire the file.
                    return self._change_usage(path, +1).temp_file_path
                # Release rwlock while another opener extracts this track.
                # Completion and failure both notify, without polling latency.
                self.track_ready.wait()
        try:
            album_info = albuminfo.get(fp.source)
            audio_format = album_info.format()
            if audio_format == 'WAVE':
                return self._extract_wave_track(path, fp, album_info)
            elif audio_format == 'FLAC':
                return self._extract_flac_track(path, fp, album_info)
            else:
                err_msg = f'unexpected audio format "{audio_format}"; can\'t proceed'
                log.error(err_msg)
                raise FlacSplitException(err_msg)
        except Exception:
            with self.rwlock:
                if self._is_announced(path):
                    self._pending_generations.pop(path, None)
                    del self[path]
            raise

    def release_track(self, path: FilePath, fp: FusePath):
        log.info(f'release track "{path}"')
        assert fp.is_track
        with self.rwlock:
            info = self.get(path)
            if info is None or info.ref_count <= 0:
                # Failed opens / stale releases must not underflow references.
                return
            if self._change_usage(path, -1).ref_count == 0:
                next_track = self.preloaded_next_tracks.pop(path, None)
                if next_track is not None:
                    log.debug(f'release preloaded next track of "{next_track.vpath}"')
                    self.release_track(next_track.vpath, next_track)
            self._cleanup_cache()

    @staticmethod
    def _find_this_and_next_track(album_info: albuminfo.AlbumInfo, num: int) -> Tuple[Optional[Track], Optional[Track]]:  # noqa: UP006, UP045 - Python 3.8 compatibility
        log.info(f'checking for subsequent track of track "{num}"')
        tracks = album_info.tracks()
        if tracks is not None:
            for index, track in enumerate(tracks):
                if track.num == num:
                    return track, tracks[index + 1] if index + 1 < len(tracks) else None
            return None, None
        else:
            log.warning('could not find any tracks')
            return None, None

    def _do_check_next_track(self, path: FilePath, fp: FusePath, offset: int) -> None:
        log.info(f'_do_check_next_track: "{path}" [{offset}]')
        if fp.num is None:
            return

        album_info = albuminfo.get(fp.source)
        (track, next_track) = self._find_this_and_next_track(album_info, fp.num)
        if next_track is None:
            log.debug(f'got last track: "{fp.num}"; no preload')
            return

        with self.rwlock:
            info = self.get(path)
            # A queued check may run after the FUSE handle has been closed.
            if info is None or info.ref_count <= 0:
                return
            if info.source_fp is not None and self._generation(fp) != info.generation:
                return
            file_size = os.stat(info.temp_file_path).st_size
        if track is None or file_size <= 0:
            return
        remaining_seconds = (1.0 - (float(offset) / float(file_size))) * track.duration.seconds()
        lead_time = self.preload_lead_time
        if lead_time is None:
            lead_time = track.duration.seconds() / 2
        if remaining_seconds > lead_time:
            log.debug(f'more than ~{lead_time} seconds to play; no preload')
            return

        with self.rwlock:
            info = self.get(path)
            if info is None or info.ref_count <= 0:
                return
            if path in self.preloaded_next_tracks or path in self.pending_preloads:
                log.debug(f'next track of "{path}" already preloaded or pending')
                return
            log.debug(f'preloading next track "{next_track.num}"')
            next_fp = fp.for_other_track(
                next_track.num, next_track.title, next_track.start, next_track.end,
            )
            self.pending_preloads.add(path)

        try:
            # Only publish references actually acquired by prepare_track.
            # Extraction must not hold rwlock: it can wait on another worker.
            self.prepare_track(next_fp.vpath, next_fp)
            with self.rwlock:
                info = self.get(path)
                if info is not None and info.ref_count > 0:
                    self.preloaded_next_tracks[path] = next_fp
                else:
                    # The originating handle closed while extraction was running.
                    self.release_track(next_fp.vpath, next_fp)
        except Exception:
            log.exception(f'failed to preload next track of "{path}"')
            raise
        finally:
            with self.rwlock:
                self.pending_preloads.discard(path)

    def check_next_track(self, path: FilePath, fp: FusePath, offset: int) -> None:
        assert fp.is_track
        log.info(f'check_next_track for "{path}" [{offset}]')
        with self.rwlock:
            if (path in self.preloaded_next_tracks or path in self.pending_preloads
                    or path in self.queued_preload_checks
                    or len(self.queued_preload_checks) >= self.MAX_PRELOAD_CHECKS):
                return
            self.queued_preload_checks.add(path)

        def check():
            try:
                self._do_check_next_track(path, fp, offset)
            finally:
                with self.rwlock:
                    self.queued_preload_checks.discard(path)

        log.debug(f'enqueue next track check of "{path}" [{offset}]')
        try:
            self.preload_pool.submit(check)
        except Exception:
            with self.rwlock:
                self.queued_preload_checks.discard(path)
            raise

    def estimate_track_file_size(self, path: FilePath, fp: FusePath) -> int:
        # Retain the method name for compatibility, but never estimate st_size:
        # a size smaller than the real FLAC makes the kernel truncate reads.
        # Hold a temporary reference while statting so TTL cleanup cannot race.
        size_index = self.size_index
        if size_index is not None:
            with self.rwlock:
                generation = self._generation(fp)
                self._check_cached_generation(path, generation)
            size = size_index.get(self._index_key(path), generation)
            if size is not None:
                if self._generation(fp) != generation:
                    raise BlockingIOError(errno.EAGAIN, 'source changed during size lookup')
                return size
        track_file = self.prepare_track(path, fp)
        try:
            return os.stat(track_file).st_size
        finally:
            self.release_track(path, fp)
