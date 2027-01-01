#!/usr/bin/env python3
#
# Copyright 2020-2021 by Andreas Schmidt
# All rights reserved.
# This file is part of the trackfs project
# and licensed under the terms of the GNU Lesser General Public License v3.0.
# See https://github.com/andresch/trackfs for details.
#
# This file is derived work of the FLACCue project.
# See https://github.com/acenko/FLACCue for details
#

from __future__ import print_function, absolute_import, division

import errno
import os
from dataclasses import dataclass, field
from threading import RLock
from typing import Dict, Optional

from fuse import Operations, FuseOSError

from . import fusepath
from . import albuminfo
from .flactracks import FlacSplitException, TrackManager

import logging

log = logging.getLogger(__name__)

_STAT_KEYS = (
    'st_atime', 'st_ctime', 'st_gid', 'st_mode', 'st_mtime',
    'st_nlink', 'st_size', 'st_uid',
)
_SOURCE_STAT_KEYS = (
    'st_atime', 'st_ctime', 'st_gid', 'st_mode', 'st_mtime',
    'st_nlink', 'st_uid',
)


@dataclass
class OpenFileInfo:
    position: int = 0
    lock: RLock = field(default_factory=RLock)
    source_stat: Optional[Dict[str, object]] = None


class TrackFSOps(Operations):

    def __init__(self,
                 root,
                 keep_album=fusepath.DEFAULT_KEEP_ALBUM,
                 separator=fusepath.DEFAULT_TRACK_SEPARATOR,
                 album_extension=fusepath.DEFAULT_ALBUM_EXTENSION,
                 title_length=fusepath.DEFAULT_MAX_TITLE_LEN,
                 tags_ignored=albuminfo.DEFAULT_IGNORE_TAGS_REX,
                 index_db=None,
                 reuse_frames=False
                 ):
        self.root = os.path.abspath(root)
        self.keep_flac = keep_album
        if index_db is not None:
            from .sizeindex import validate_index_path
            index_db = validate_index_path(index_db, self.root)
        self.tracks = TrackManager(index_db=index_db, reuse_frames=reuse_frames)
        self._open_files = {}
        self._open_files_lock = RLock()
        self._fusepath_factory = fusepath.Factory(
            track_separator=separator,
            max_title_len=title_length,
            album_extension=album_extension,
            keep_album=keep_album
        )
        # TODO: avoid global init function
        albuminfo.init(tags_ignored)

    def __call__(self, op, path, *args):
        source_path = os.path.join(self.root, path.lstrip(os.sep))
        return super(TrackFSOps, self).__call__(op, source_path, *args)

    def _fusepath(self, path):
        return self._fusepath_factory.from_vpath(path)

    def _stat_source(self, source):
        # The mounted root must be a directory, even when its source is a link.
        # Preserve ordinary directory symlinks below it for normal readlink behavior.
        if os.path.abspath(source) == self.root:
            return os.stat(source)
        return os.lstat(source)

    def _snapshot_source_stat(self, source):
        st = self._stat_source(source)
        result = {key: getattr(st, key) for key in _SOURCE_STAT_KEYS}
        # This is a workaround for a bug in FUSE that causes
        # the file to be reported as non-existent if the link count is 0.
        if result['st_nlink'] == 0:
            result['st_nlink'] = 1
        return result

    def getattr(self, path, fh=None):
        log.info(f"getattr for ({path}) [{fh}]")
        if fh is not None:
            with self._open_files_lock:
                open_file_info = self._open_files.get(fh)
                if open_file_info is not None:
                    try:
                        # Existing handles retain their old inode after source replacement.
                        st = os.fstat(fh)
                    except OSError as error:
                        if error.errno != errno.EBADF:
                            raise
                    else:
                        if open_file_info.source_stat is not None:
                            result = dict(open_file_info.source_stat)
                            result['st_size'] = st.st_size
                            return result
                        return {key: getattr(st, key) for key in _STAT_KEYS}
        fp = self._fusepath(path)
        log.debug(fp)
        st = self._stat_source(fp.source)
        result = {key: getattr(st, key) for key in _STAT_KEYS}

        if (fp.is_track):
            # If it's one of the FlacTrackFS track paths,
            # Report the exact generated size so kernel reads cannot be truncated.
            try:
                result['st_size'] = self.tracks.estimate_track_file_size(path, fp)
            except FlacSplitException as error:
                raise FuseOSError(errno.EIO) from error
            # This is a workaround for a bug in FUSE that causes
            # the file to be reported as non-existent if the link count is 0.
            if result['st_nlink'] == 0:
                result['st_nlink'] = 1

        return result

    getxattr = None

    listxattr = None

    def open(self, path, flags, *args, **pargs):
        log.info(f'open file "{path}"')
        # We don't want FlacTrackFS messing with actual data.
        # Only allow Read-Only access.
        if flags & (os.O_ACCMODE | os.O_CREAT | os.O_TRUNC | os.O_APPEND):
            raise FuseOSError(errno.EROFS)
        fp = self._fusepath(path)
        if fp.is_track:
            try:
                open_path = self.tracks.prepare_track(path, fp)
            except FlacSplitException as error:
                raise FuseOSError(errno.EIO) from error
        else:
            open_path = path
        log.debug(f'file to open = "{open_path}"')
        try:
            fh = os.open(open_path, flags, *args, **pargs)
        except OSError as error:
            if fp.is_track:
                # The registry is keyed by the virtual path, not the scratch file.
                self.tracks.release_track(path, fp)
            raise FuseOSError(error.errno or errno.EIO) from error
        try:
            source_stat = self._snapshot_source_stat(fp.source) if fp.is_track else None
        except OSError as error:
            try:
                if fp.is_track:
                    self.tracks.release_track(path, fp)
            finally:
                os.close(fh)
            raise FuseOSError(error.errno or errno.EIO) from error
        with self._open_files_lock:
            self._open_files[fh] = OpenFileInfo(source_stat=source_stat)
        log.debug(f'opened file file to open = "{path}" with fh [{fh}]')
        return fh

    def read(self, path, size, offset, fh):
        log.info(f"read from [{fh}] {offset} until {offset + size}")
        with self._open_files_lock:
            open_file_info = self._open_files.get(fh)
        if open_file_info is None:
            raise FuseOSError(errno.EBADF)
        # make sure that only one concurrent read per file handle is possible
        with open_file_info.lock:
            if open_file_info.position != offset:
                log.debug(f"out of band read; seek file to offset {offset}")
                os.lseek(fh, offset, 0)
            else:
                # we do preload-checks only on consecutive reads
                fp = self._fusepath(path)
                if fp.is_track:
                    self.tracks.check_next_track(path, fp, offset)
            data = os.read(fh, size)
            open_file_info.position = offset + len(data)
            return data

    def release(self, path, fh):
        log.info(f'release [{fh}] ({path})')
        with self._open_files_lock:
            open_file_info = self._open_files.pop(fh, None)
        if open_file_info is None:
            return
        fp = self._fusepath(path)
        try:
            if fp.is_track:
                self.tracks.release_track(path, fp)
        finally:
            os.close(fh)

    def readdir(self, path, fh):
        log.info(f'readdir [{fh}] ({path})')
        return self._fusepath(path).readdir()

    # fusepy's ENOENT-only placeholder is inferred as NoReturn, not a contract.
    def readlink(self, path, *args, **pargs):  # pyright: ignore[reportIncompatibleMethodOverride]
        log.info(f'readlink ({path})')
        path = self._fusepath(path).source
        target = os.readlink(path, *args, **pargs)

        if os.path.isabs(target):
            target_relative = self._relative_source_path(target)
            parent_relative = self._relative_source_path(os.path.dirname(path))
            if target_relative is not None and parent_relative is not None:
                # Compare in the virtual root namespace, not between an alias
                # root and its canonical target (which would escape the mount).
                return os.path.relpath(target_relative, parent_relative)

        return target

    def _relative_source_path(self, path):
        resolved = os.path.abspath(path)
        for candidate in (self.root, os.path.realpath(self.root)):
            if os.path.commonpath((candidate, resolved)) == candidate:
                return os.path.relpath(resolved, candidate)
        return None

    def statfs(self, path):
        log.info(f'statfs ({path})')
        path = self._fusepath(path).source
        stv = os.statvfs(path)
        return dict((key, getattr(stv, key)) for key in (
            'f_bavail', 'f_bfree', 'f_blocks', 'f_bsize', 'f_favail',
            'f_ffree', 'f_files', 'f_flag', 'f_frsize', 'f_namemax')
                    )
