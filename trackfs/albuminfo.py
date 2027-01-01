#!/usr/bin/env python3
#
# Copyright 2020-2021 by Andreas Schmidt
# All rights reserved.
# This file is part of the trackfs project
# and licensed under the terms of the GNU Lesser General Public License v3.0.
# See https://github.com/andresch/trackfs for details.
#

import logging
import os
import re
from functools import cached_property, lru_cache
from typing import Any, List, Optional  # noqa: UP035 - Python 3.8 compatibility

import chardet
from mutagen import File

from . import cuesheet

log = logging.getLogger(__name__)

DEFAULT_IGNORE_TAGS_REX = re.compile('CUE_TRACK.*')


class AlbumInfo:
    IGNORE_TAGS_REX = DEFAULT_IGNORE_TAGS_REX
    CUE_FILE_EXTS = ['.cue', '.CUE']

    def __init__(self, path):
        assert os.path.isfile(path)
        self.path: str = path

    @cached_property
    def meta(self) -> Any:
        # Mutagen returns format-specific objects with different info/tags APIs.
        meta = File(self.path)
        if meta is None:
            raise ValueError(f'unsupported or invalid audio file "{self.path}"')
        return meta

    def format(self) -> str:
        return type(self.meta).__name__.upper()

    def _find_accompanying_cue_file(self) -> Optional[str]:  # noqa: UP045 - Python 3.8 compatibility
        for basename in [self.path, os.path.splitext(self.path)[0]]:
            for ext in self.CUE_FILE_EXTS:
                fn = basename + ext
                if os.path.exists(fn):
                    return fn
        return None

    def _cue_from_external_file(self) -> Optional[str]:
        cue_path = self._find_accompanying_cue_file()
        if cue_path is None:
            return None
        log.debug(f"found accompanying cue sheet")
        try:
            with open(cue_path, "rb") as fh:
                cue_bytes = fh.read()
            encoding = chardet.detect(cue_bytes)['encoding']
            if encoding is None:
                raise LookupError('no encoding detected')
            cue_str = cue_bytes.decode(encoding)
        except (OSError, LookupError, UnicodeDecodeError, TypeError) as exc:
            log.warning(f'could not detect/decode character set of cue sheet file "{cue_path}": {exc}')
            return None
        log.debug(f"cue-sheet:\n{cue_str}")
        return cue_str

    @cached_property
    def cue(self) -> Optional[cuesheet.CueSheet]:
        meta = self.meta
        raw_cue = meta.tags.get('CUESHEET', []) if meta.tags else []
        if len(raw_cue) == 0:
            log.debug(f"regular flac file without cue sheet")
            raw_cue = self._cue_from_external_file()
            if raw_cue is None:
                return None
        else:
            raw_cue = raw_cue[0]
            log.debug(f"raw cue sheet from FLAC file:\n{raw_cue}")
        try:
            result = cuesheet.parse(raw_cue, meta.info.length)
        except Exception as exc:
            log.warning(f'could not parse cue sheet; ignore cue sheet: {exc}')
            return None
        log.debug(f"parsed cue sheet:\n{result}")
        return result

    def tracks(self) -> List[cuesheet.Track]:
        return self.cue.tracks if self.cue is not None else []

    def track(self, num) -> Optional[cuesheet.Track]:
        trx = self.tracks()
        if len(trx) == 0:
            return None
        for t in trx:
            if t.num == num:
                return t
        return None

    def _album_tags(self):
        meta = self.meta
        tags = {}
        for (k, v) in (meta.tags if meta.tags else {}):
            k = k.upper()
            # An album's embedded cue sheet is invalid for an extracted track.
            if k == 'CUESHEET' or AlbumInfo.IGNORE_TAGS_REX.match(k):
                continue
            if k not in tags: tags[k] = []
            tags[k].append(v)

        # make sure ALBUMARTIST and ALBUM are set
        # in case ARTIST and TITLE have been used instead
        if 'ALBUMARTIST' not in tags and 'ARTIST' in tags:
            tags['ALBUMARTIST'] = tags['ARTIST']
        if 'ALBUM' not in tags and 'TITLE' in tags:
            tags['ALBUM'] = tags['TITLE']

        # add missing tags from cue sheet
        cue = self.cue
        if cue is not None:
            for (k, v) in cue.tags().items():
                if k not in tags:
                    tags[k] = v

        return tags

    def track_tags(self, num):
        tags = self._album_tags()
        track = self.track(num)
        if track is None:
            raise ValueError(f'track {num} not found in "{self.path}"')
        for (k, vs) in track.tags().items():
            tags[k] = vs

        if 'TRACKTOTAL' not in tags:
            tags['TRACKTOTAL'] = [str(len(self.tracks()))]
        # Apply user exclusions after CUE overrides and album fallbacks too.
        return {k: vs for k, vs in tags.items()
                if k != 'CUESHEET' and not AlbumInfo.IGNORE_TAGS_REX.match(k)}


def init(ignore):
    log.info(f'Tags to ignore: "{ignore}"')
    AlbumInfo.IGNORE_TAGS_REX = re.compile(ignore)


def freshness_signature(path):
    """Include every candidate, even absent ones and lower-priority sidecars.

    Directory mtimes alone miss in-place sidecar edits; stat each candidate
    rather than introducing a time window with stale metadata.
    """
    path = os.path.normcase(os.path.abspath(os.fspath(path)))
    stem = os.path.splitext(path)[0]
    candidates = [path]
    candidates.extend(base + ext for base in (path, stem)
                      for ext in AlbumInfo.CUE_FILE_EXTS)
    candidates.extend((stem + '.jpg', os.path.join(os.path.dirname(path), 'folder.jpg')))
    result = []
    for candidate in dict.fromkeys(candidates):
        try:
            info = os.stat(candidate)
        except FileNotFoundError:
            if candidate == path:
                raise
            result.append((candidate, None))
        else:
            result.append((candidate, (info.st_size, info.st_dev, info.st_ino,
                                       info.st_mtime_ns, info.st_ctime_ns)))
    return tuple(result)


@lru_cache(maxsize=256)
def _get(path, signature) -> AlbumInfo:
    return AlbumInfo(path)


def get(path) -> AlbumInfo:
    path = os.path.normcase(os.path.abspath(os.fspath(path)))
    return _get(path, freshness_signature(path))


# Preserve the public LRU maintenance hooks used by callers and tests.
get.cache_clear = _get.cache_clear
get.cache_info = _get.cache_info
