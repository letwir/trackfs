#!/usr/bin/env python3
#
# Copyright 2020-2021 by Andreas Schmidt
# All rights reserved.
# This file is part of the trackfs project
# and licensed under the terms of the GNU Lesser General Public License v3.0.
# See https://github.com/andresch/trackfs for details.
#

import os
import shlex
import time
import wave
import psutil

from dataclasses import dataclass, field
from math import trunc
from tempfile import mkstemp
from subprocess import DEVNULL, run
from concurrent.futures import ThreadPoolExecutor
from typing import Tuple, Dict, Optional, Union
from threading import RLock, Thread

from . import albuminfo
from .fusepath import FusePath
from .cuesheet import Track

import logging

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


class TrackManager:
    """Keeps track of all individual tracks that currently get processed

    Each track has a unique key (usually the path of the virtual track file).

    The registry distinguishes three states for a track:
    * Unregistered: The track is not (yet) known to the registry
    * Announced: The track is known, but not yet available yet (processing still ongoing)
    * Available: The information about the track is available.

    """

    DEFAULT_TEMP_FILE_TTL = 60
    # We should keep the lead time big enough, as the calculation of the
    # remaining track time is based on percentage of file-size
    DEFAULT_PRELOAD_LEAD_TIME = DEFAULT_TEMP_FILE_TTL // 2

    def __init__(self) -> None:
        self.rwlock: RLock = RLock()
        self.registry: Dict[FilePath, Optional[TrackInfo]] = {}
        self.preload_pool: ThreadPoolExecutor = ThreadPoolExecutor(max_workers=2, thread_name_prefix="preload")
        self.preloaded_next_tracks: Dict[FilePath, FusePath] = {}
        self.pending_preloads = set()
        self.preload_lead_time: int = TrackManager.DEFAULT_PRELOAD_LEAD_TIME
        self.temp_file_ttl: int = TrackManager.DEFAULT_TEMP_FILE_TTL

    def _add(self, key: FilePath, track_file: FilePath) -> None:
        with self.rwlock:
            self.registry[key] = TrackInfo(track_file)

        def cleanup():
            while True:
                with self.rwlock:
                    info = self.registry.get(key)
                    if info is None:
                        return
                    if info.ref_count <= 0 and (time.time() - info.last_accessed > self.temp_file_ttl):
                        # Check and remove atomically: a reopen must not acquire
                        # a reference between the expiry check and deletion.
                        log.debug(f'delete track "{key}"')
                        self.registry.pop(key, None)
                        try:
                            os.remove(info.temp_file_path)
                        except FileNotFoundError:
                            pass
                        return
                time.sleep(self.temp_file_ttl / 2)

        Thread(target=cleanup, daemon=True).start()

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
            info = TrackInfo(info.temp_file_path, info.ref_count + delta, time.time())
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

    @staticmethod
    def _tag_as_flac_arg(tag_name, tag_value):
        # for whatever weird reason quote has a problem with some values if
        # not casted into str before
        # embedded tag were found to contain leading/trailing whitespace, so we strip them here too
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
    def _find_album_art(fp: FusePath) -> Optional[FilePath]:
        for fn in [
            fp.source_root+".jpg",
            os.path.join(os.path.dirname(fp.source_root), 'folder.jpg')
        ]:
            if os.path.exists(fn): return fn
        return None

    def _extract_flac_track(self, path: FilePath, fp: FusePath, album_info: albuminfo.AlbumInfo) -> FilePath:
        """creates a real file for a given virtual track file

        extracts the track from the underlying FLAC+CUE file into
        a temporary file and then opens the temporary file"""
        log.info(f'open track "{path}"')

        track = album_info.track(fp.num)
        if track is None or track.start is None or track.end is None:
            raise FlacSplitException(f'missing track or timestamps for "{path}"')
        track_file = self._new_temp_filename()

        # extract picture from flac if available
        picture_file = self._new_temp_filename()
        metaflac_cmd = f'metaflac --export-picture-to="{picture_file}" "{fp.source}"'
        log.debug(f'extracting picture with command: "{metaflac_cmd}"')
        rc = run(metaflac_cmd, shell=True, stdout=None, stderr=DEVNULL).returncode
        picture_arg = ""
        if rc == 0:
            # The temporary file has no extension, so flac 1.5.0 cannot infer
            # its MIME type from the path. Pass the MIME type from the source
            # FLAC explicitly using flac's pipe-delimited picture syntax.
            pictures = getattr(album_info.meta, "pictures", [])
            picture = pictures[0] if pictures else None
            if picture is not None:
                picture_info = (
                    f"{picture.width}x{picture.height}x{picture.depth}/{picture.colors}"
                )
                picture_arg = (
                    f' --picture="|{picture.mime}|{picture.desc}|'
                    f'{picture_info}|{picture_file}"'
                )
            else:
                log.warning(f'could not determine embedded picture MIME type for "{fp.source}"')
        else:
            local_album_art = self._find_album_art(fp)
            if local_album_art:
                picture_arg = f' --picture="{local_album_art}"'

        #  flac1.5.0に最適化
        #  decodeに" --cue=[#.#][-[#.#]] " //Set the beginning and ending cuepoints to decodeを利用したい
        #  encodeにマルチスレッド機能を仮実装 " -j XX "
        #  論理コアをpsutilで取得して使っている。
        flac_cmd = (
            f'flac -dscF --skip={track.start.flac_time()}'
            f'  --until={track.end.flac_time()} "{fp.source}" '
            f'| flac -sf0j {cpu_cores}'
            f'  {self.track_tags_as_flac_args(album_info,fp.num)}{picture_arg} -o {track_file} -'
        )
        log.debug(f'extracting track with command: "{flac_cmd}"')
        rc = run(flac_cmd, shell=True, stdout=None, stderr=DEVNULL).returncode
        os.remove(picture_file)
        with self.rwlock:
            if rc != 0:
                err_msg = f'failed to extract track #{fp.num} from file "{fp.source}"'
                log.error(err_msg)
                os.remove(track_file)
                del self[path]
                raise FlacSplitException(err_msg)
            else:
                self._add(path, track_file)

        return track_file

    def _extract_wave_track(self, path: FilePath, fp: FusePath, album_info: albuminfo.AlbumInfo) -> FilePath:
        """creates a real file for a given virtual track file

        extracts the track from the underlying WAVE  file and associated CUE-Sheet into
        a temporary file and then opens the temporary file"""
        log.info(f'open track "{path}"')

        track = album_info.track(fp.num)
        if track is None or track.start is None or track.end is None:
            raise FlacSplitException(f'missing track or timestamps for "{path}"')
        track_file = self._new_temp_filename()

        # search for album-art in same directory
        local_album_art = self._find_album_art(fp)
        if local_album_art:
            picture_arg = f' --picture="{local_album_art}"'
        else:
            picture_arg = ""

        wave_track_file = self._new_temp_filename()
        with wave.open(fp.source, 'r') as wav_in:
            params = wav_in.getparams()
            wav_in.setpos(trunc(track.start.seconds() * params.framerate))
            nframes = trunc(track.duration.seconds() * params.framerate)
            with wave.open(wave_track_file, 'w') as wav_out:
                out_params = (params.nchannels, params.sampwidth, params.framerate,
                                nframes, params.comptype, params.compname)
                wav_out.setparams(out_params)
                chunk_size = 512*1025
                while nframes > 0:
                    frames = min(nframes, chunk_size)
                    wav_out.writeframes(wav_in.readframes(frames))
                    nframes -= frames

        flac_cmd = (
            f'flac -sf0j {cpu_cores}'
            f'  {self.track_tags_as_flac_args(album_info, fp.num)}{picture_arg} -o "{track_file}" "{wave_track_file}"'
        )
        log.debug(f'extracting track with command: "{flac_cmd}"')
        rc = run(flac_cmd, shell=True, stdout=None, stderr=DEVNULL).returncode
        with self.rwlock:
            if rc != 0:
                err_msg = f'failed to extract track #{fp.num} from file "{fp.source}"'
                log.error(err_msg)
                os.remove(track_file)
                del self[path]
                raise FlacSplitException(err_msg)
            else:
                self._add(path, track_file)

        return track_file

    def prepare_track(self, path: FilePath, fp: FusePath) -> FilePath:
        log.info(f'prepare track "{path}"')
        assert fp.is_track
        ready_to_process = False
        while not ready_to_process:
            with self.rwlock:
                if self._is_unregistered(path):
                    ready_to_process = True
                    self._announce(path)
                elif self._is_registered(path):
                    # we already have cached that track =>
                    # register additional usage
                    return self._change_usage(path, +1).temp_file_path

            # give other thread time to finish processing
            time.sleep(0.5)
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
                    del self[path]
            raise

    def release_track(self, path: FilePath, fp: FusePath):
        log.info(f'release track "{path}"')
        assert fp.is_track
        with self.rwlock:
            if self._change_usage(path, -1).ref_count == 0:
                next_track = self.preloaded_next_tracks.pop(path, None)
                if next_track is not None:
                    log.debug(f'release preloaded next track of "{next_track.vpath}"')
                    self.release_track(next_track.vpath, next_track)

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
            file_size = os.stat(info.temp_file_path).st_size
        if track is None or file_size <= 0:
            return
        remaining_seconds = (1.0 - (float(offset) / float(file_size))) * track.duration.seconds()
        if remaining_seconds > self.preload_lead_time:
            log.debug(f'more than ~{self.preload_lead_time} seconds to play; no preload')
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
            if path in self.preloaded_next_tracks or path in self.pending_preloads:
                log.debug(f'next track already preloaded or pending "{path}"')
                return
        log.info(f'enqueue next track check of "{path}" [{offset}]')
        self.preload_pool.submit(self._do_check_next_track, path, fp, offset)

    def estimate_track_file_size(self, path: FilePath, fp: FusePath) -> int:
        # Retain the method name for compatibility, but never estimate st_size:
        # a size smaller than the real FLAC makes the kernel truncate reads.
        # Hold a temporary reference while statting so TTL cleanup cannot race.
        track_file = self.prepare_track(path, fp)
        try:
            return os.stat(track_file).st_size
        finally:
            self.release_track(path, fp)
