"""Sample-exact FLAC extraction and lossless metadata regression tests.

Real CLI tests use generated nonmusical PCM only; no FUSE mount is required.
They skip when flac is unavailable, leaving the portable unit tests usable.
"""

import os
import re
import shlex
import shutil
import struct
import subprocess
import tempfile
import unittest
import zlib
from types import SimpleNamespace
from unittest.mock import patch

from mutagen.flac import FLAC, Picture

from trackfs import albuminfo, cuesheet, sizeindex
from trackfs.flactracks import FlacSplitException, TrackManager
from trackfs.fusepath import FusePath


CUE = '''PERFORMER "Album performer"
TITLE "Album title"
FILE "album.flac" WAVE
  TRACK 10 AUDIO
    TITLE "First 日本語"
    PERFORMER "First artist; Second artist"
    ISRC USABC2600001
    INDEX 01 00:00:00
  TRACK 20 AUDIO
    TITLE "Second"
    INDEX 01 00:00:01
  TRACK 30 AUDIO
    TITLE "Third"
    SONGWRITER "Actual writer"
    INDEX 01 00:00:04
  TRACK 40 AUDIO
    TITLE "Last"
    INDEX 01 00:01:01
'''


def tiny_png():
    def chunk(name, data):
        return (struct.pack(">I", len(data)) + name + data
                + struct.pack(">I", zlib.crc32(name + data) & 0xffffffff))

    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"\x00\xff\x00\x00"))
            + chunk(b"IEND", b""))


def make_picture(kind, description):
    picture = Picture()
    picture.type = kind
    picture.mime = "image/png"
    picture.desc = description
    picture.width = picture.height = 1
    picture.depth = 24
    picture.colors = 0
    picture.data = tiny_png()
    return picture


class SampleBoundaryTests(unittest.TestCase):
    def test_wave_tag_argument_keeps_existing_trimming_contract(self):
        argument = TrackManager._tag_as_flac_arg(" TITLE ", "  café 日本語  ")
        self.assertEqual(shlex.split(argument), ["--tag=TITLE=café 日本語"])

    def test_absolute_boundaries_floor_for_nonintegral_rates(self):
        for rate in (8000, 22050, 32000, 44100, 48000, 96000):
            for frames in (0, 1, 2, 4, 74, 75, 76, 4501):
                with self.subTest(rate=rate, frames=frames):
                    self.assertEqual(cuesheet.Time(0, 0, frames).samples(rate),
                                     frames * rate // 75)
        self.assertEqual(cuesheet.Time(1, 2, 3).samples(32000),
                         (62 * 75 + 3) * 32000 // 75)


class MetadataTests(unittest.TestCase):
    def setUp(self):
        self.ignore = patch.object(albuminfo.AlbumInfo, "IGNORE_TAGS_REX",
                                   albuminfo.DEFAULT_IGNORE_TAGS_REX)
        self.ignore.start()
        self.addCleanup(self.ignore.stop)
        self.info = albuminfo.AlbumInfo(__file__)
        self.info.meta = SimpleNamespace(tags=[
            ("CUESHEET", CUE), ("TITLE", "Whole album"),
            ("ARTIST", " Source artist "), ("ARTIST", "別の演奏者"),
            ("COMMENT", " First line\n second line\r\n"),
            ("COMMENT", ""), ("CUSTOM", "  Unicode café 日本語  "),
            ("CUE_TRACK01_TITLE", "stale track"), ("TRACKNUMBER", "99")])
        self.info.cue = cuesheet.parse(CUE, 2.0)

    def test_values_survive_and_only_explicit_track_tags_override(self):
        tags = self.info.track_tags(10)
        self.assertEqual(tags["COMMENT"], [" First line\n second line\r\n", ""])
        self.assertEqual(tags["CUSTOM"], ["  Unicode café 日本語  "])
        self.assertEqual(tags["ALBUMARTIST"], [" Source artist ", "別の演奏者"])
        self.assertEqual(tags["ARTIST"], ["First artist", "Second artist"])
        self.assertEqual(tags["TITLE"], ["First 日本語"])
        self.assertEqual(tags["TRACKNUMBER"], [10])
        self.assertEqual(tags["ISRC"], ["USABC2600001"])
        self.assertEqual(tags["TRACKTOTAL"], ["4"])
        self.assertNotIn("COMPOSER", tags)
        self.assertNotIn("CUESHEET", tags)
        self.assertNotIn("CUE_TRACK01_TITLE", tags)
        self.assertEqual(self.info.track_tags(30)["COMPOSER"], ["Actual writer"])
        self.assertEqual(self.info.track_tags(20)["ARTIST"],
                         [" Source artist ", "別の演奏者"])

    def test_existing_composer_is_preserved_but_cue_writer_overrides(self):
        self.info.meta.tags.extend([("COMPOSER", " Composer one "),
                                    ("COMPOSER", "Composer two")])
        self.assertEqual(self.info.track_tags(10)["COMPOSER"],
                         [" Composer one ", "Composer two"])
        self.assertEqual(self.info.track_tags(30)["COMPOSER"], ["Actual writer"])

    def test_user_ignore_applies_after_cue_overrides_and_fallbacks(self):
        with patch.object(albuminfo.AlbumInfo, "IGNORE_TAGS_REX",
                          re.compile("COMMENT|ARTIST|TITLE|COMPOSER|TRACKNUMBER")):
            for number in (10, 30):
                tags = self.info.track_tags(number)
                for name in ("COMMENT", "ARTIST", "TITLE", "COMPOSER", "TRACKNUMBER"):
                    self.assertNotIn(name, tags)
                self.assertIn("CUSTOM", tags)
        with patch.object(albuminfo.AlbumInfo, "IGNORE_TAGS_REX", re.compile("^$")):
            self.assertNotIn("CUESHEET", self.info.track_tags(10))


@unittest.skipUnless(shutil.which("flac"), "flac CLI is not installed")
class FlacCLITests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="trackfs precision ")
        self.addCleanup(directory.cleanup)
        self.root = directory.name
        self.ignore = patch.object(albuminfo.AlbumInfo, "IGNORE_TAGS_REX",
                                   albuminfo.DEFAULT_IGNORE_TAGS_REX)
        self.ignore.start()
        self.addCleanup(self.ignore.stop)
        # Avoid launching one encoder thread per host core for tiny fixtures.
        cores = patch("trackfs.flactracks.cpu_cores", "1")
        cores.start()
        self.addCleanup(cores.stop)

    def cli(self, *args, **kwargs):
        return subprocess.run(["flac", *args], stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, check=True, **kwargs)

    def make_album(self, rate=44100, bits=16, channels=2, pictures=True):
        path = os.path.join(self.root, "album ' Unicode 日本語.flac")
        total = rate * 2 + 137  # Deliberately not a CD-frame-aligned EOF.
        width = bits // 8
        pcm = b"".join(((i * 7919 + channel * 104729) % (1 << bits)
                        - (1 << (bits - 1))).to_bytes(width, "little", signed=True)
                       for i in range(total) for channel in range(channels))
        self.cli("-sf0", "--force-raw-format", "--endian=little", "--sign=signed",
                 "--channels=" + str(channels), "--bps=" + str(bits),
                 "--sample-rate=" + str(rate), "-o", path, "-", input=pcm)
        meta = FLAC(path)
        meta["CUESHEET"] = [CUE]
        meta["TITLE"] = ["Whole album"]
        meta["ARTIST"] = [" Source artist ", "別の演奏者"]
        meta["ALBUMARTIST"] = [" Performer A ", "Performer B"]
        meta["COMMENT"] = ["  café 日本語\nsecond line\r\n  ", "", " another comment "]
        meta["CUSTOM"] = ["  tabs\tand whitespace  ", "a=b", "Unicode 🧪", " quote'; $(echo unsafe) \"quoted\" "]
        meta["TRACKNUMBER"] = ["99"]
        meta["CUE_TRACK01_TITLE"] = ["stale"]
        if pictures:
            meta.add_picture(make_picture(3, " Front 日本語 "))
            meta.add_picture(make_picture(4, "Back cover"))
        meta.save()
        return path, pcm, rate, bits, channels

    def extract(self, path, number, info=None):
        info = albuminfo.AlbumInfo(path) if info is None else info
        fp = FusePath(os.path.splitext(path)[0], ".flac", True, number)
        manager = TrackManager()
        self.addCleanup(manager.preload_pool.shutdown, wait=True)
        # Extraction is under test, not the unrelated cache/background worker.
        with patch.object(manager, "_add") as publish:
            result = manager._extract_flac_track(fp.vpath, fp, info)
        self.addCleanup(TrackManager._remove_temp_file, result)
        self.assertEqual(publish.call_count, 1)
        return result, publish.call_args[0][2]

    def decode(self, path):
        return self.cli("-dsc", "--force-raw-format", "--endian=little",
                        "--sign=signed", path).stdout

    def test_real_cli_pcm_segments_tags_and_all_pictures(self):
        for rate, bits, channels in ((44100, 16, 2), (32000, 24, 2), (48000, 24, 1), (96000, 24, 2)):
            with self.subTest(rate=rate, bits=bits, channels=channels):
                path, pcm, _, _, _ = self.make_album(rate, bits, channels)
                source = FLAC(path)
                width = channels * (bits // 8)
                boundaries = [frame * rate // 75 for frame in (0, 1, 4, 76)]
                boundaries.append(len(pcm) // width)
                segments = []
                for position, number in enumerate((10, 20, 30, 40)):
                    result, duration = self.extract(path, number)
                    start, end = boundaries[position:position + 2]
                    decoded = self.decode(result)
                    self.assertEqual(decoded, pcm[start * width:end * width])
                    segments.append(decoded)
                    self.assertEqual(duration, (end - start) / rate)
                    output = FLAC(result)
                    self.assertEqual(output.info.total_samples, end - start)
                    self.assertEqual(output.info.sample_rate, rate)
                    self.assertEqual(output.info.bits_per_sample, bits)
                    self.assertEqual(output.info.channels, channels)
                    self.assertEqual(output["COMMENT"], source["COMMENT"])
                    self.assertEqual(output["CUSTOM"], source["CUSTOM"])
                    self.assertEqual(output["ALBUMARTIST"], source["ALBUMARTIST"])
                    self.assertEqual(output["TRACKNUMBER"], [str(number)])
                    self.assertEqual(output["TRACKTOTAL"], ["4"])
                    self.assertNotIn("CUESHEET", output)
                    self.assertIsNone(output.cuesheet)
                    self.assertNotIn("CUE_TRACK01_TITLE", output)
                    self.assertEqual([p.write() for p in output.pictures],
                                     [p.write() for p in source.pictures])
                    if number == 10:
                        self.assertEqual(output["TITLE"], ["First 日本語"])
                        self.assertEqual(output["ARTIST"], ["First artist", "Second artist"])
                        self.assertEqual(output["ISRC"], ["USABC2600001"])
                    if number == 30:
                        self.assertEqual(output["COMPOSER"], ["Actual writer"])
                    else:
                        self.assertNotIn("COMPOSER", output)
                self.assertEqual(b"".join(segments), pcm)

    def test_user_ignore_is_respected_in_real_output(self):
        path, *_ = self.make_album()
        with patch.object(albuminfo.AlbumInfo, "IGNORE_TAGS_REX",
                          re.compile("COMMENT|CUSTOM|TITLE|ARTIST|COMPOSER")):
            result, _ = self.extract(path, 30)
        output = FLAC(result)
        for name in ("COMMENT", "CUSTOM", "TITLE", "ARTIST", "COMPOSER", "CUESHEET"):
            self.assertNotIn(name, output)
        self.assertEqual(len(output.pictures), 2)

    def test_local_picture_fallback_and_embedded_picture_priority(self):
        path, *_ = self.make_album(pictures=False)
        for art in (os.path.splitext(path)[0] + ".jpg", os.path.join(self.root, "folder.jpg")):
            with self.subTest(art=art):
                with open(art, "wb") as stream:
                    stream.write(tiny_png())
                result, _ = self.extract(path, 10)
                self.assertEqual([p.data for p in FLAC(result).pictures], [tiny_png()])
                os.remove(art)
        path, *_ = self.make_album(pictures=True)
        # An invalid local file must not affect valid embedded pictures.
        with open(os.path.splitext(path)[0] + ".jpg", "wb") as stream:
            stream.write(b"not an image")
        result, _ = self.extract(path, 10)
        self.assertEqual([p.write() for p in FLAC(result).pictures],
                         [p.write() for p in FLAC(path).pictures])

    def test_wrong_output_sample_count_is_rejected_before_publication(self):
        path, *_ = self.make_album(pictures=False)
        info = albuminfo.AlbumInfo(path)
        fp = FusePath(os.path.splitext(path)[0], ".flac", True, 10)
        manager = TrackManager()
        self.addCleanup(manager.preload_pool.shutdown, wait=True)
        output = os.path.join(self.root, "short-output.flac")

        def wrong_sample_count(filename):
            encoded = FLAC(filename)
            encoded.info.total_samples -= 1
            return encoded

        with patch.object(manager, "_new_temp_filename", return_value=output), \
                patch.object(manager, "_add") as publish, \
                patch("trackfs.flactracks.FLAC", side_effect=wrong_sample_count):
            with self.assertRaisesRegex(FlacSplitException, "wrong sample count"):
                manager._extract_flac_track(fp.vpath, fp, info)
        publish.assert_not_called()
        self.assertFalse(os.path.exists(output))

    def test_corrupt_input_fails_without_publishing_or_leaking_output(self):
        path, *_ = self.make_album(pictures=False)
        info = albuminfo.AlbumInfo(path)
        # Load valid metadata before simulating damage to the audio payload.
        info.tracks()
        audio_start = 4 + sum(4 + len(block.write()) for block in info.meta.metadata_blocks)
        with open(path, "r+b") as stream:
            stream.seek(audio_start)
            stream.write(b"\x00" * (os.path.getsize(path) - audio_start))
        fp = FusePath(os.path.splitext(path)[0], ".flac", True, 40)
        manager = TrackManager()
        self.addCleanup(manager.preload_pool.shutdown, wait=True)
        output = os.path.join(self.root, "failed-output.flac")
        with patch.object(manager, "_new_temp_filename", return_value=output), \
                patch.object(manager, "_add") as publish:
            with self.assertRaises(FlacSplitException):
                manager._extract_flac_track(fp.vpath, fp, info)
        publish.assert_not_called()
        self.assertFalse(os.path.exists(output))


@unittest.skipUnless(shutil.which("flac") and sizeindex.resolve_helper(),
                     "requires flac CLI and trackfs-plan helper")
class ReuseFramesIntegrationTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="trackfs reuse ")
        self.addCleanup(directory.cleanup)
        self.root = directory.name
        self.ignore = patch.object(albuminfo.AlbumInfo, "IGNORE_TAGS_REX",
                                   albuminfo.DEFAULT_IGNORE_TAGS_REX)
        self.ignore.start()
        self.addCleanup(self.ignore.stop)
        cores = patch("trackfs.flactracks.cpu_cores", "1")
        cores.start()
        self.addCleanup(cores.stop)

    def cli(self, *args, **kwargs):
        return subprocess.run(["flac", *args], stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, check=True, **kwargs)

    def decode(self, path):
        return self.cli("-dsc", "--force-raw-format", "--endian=little",
                        "--sign=signed", path).stdout

    def make_album(self, rate=44100, bits=16, channels=2, pictures=True,
                   total=None, cue_text=CUE, blocksize=4096):
        path = os.path.join(self.root, "album ' Unicode 日本語.flac")
        if total is None:
            total = rate * 2 + 137
        width = bits // 8
        pcm = b"".join(((i * 7919 + channel * 104729) % (1 << bits)
                        - (1 << (bits - 1))).to_bytes(width, "little", signed=True)
                       for i in range(total) for channel in range(channels))
        self.cli("-sf0", f"--blocksize={blocksize}", "--force-raw-format",
                 "--endian=little", "--sign=signed",
                 f"--channels={channels}", f"--bps={bits}",
                 f"--sample-rate={rate}", "-o", path, "-", input=pcm)
        meta = FLAC(path)
        meta["CUESHEET"] = [cue_text]
        meta["TITLE"] = ["Whole album"]
        meta["ARTIST"] = [" Source artist ", "別の演奏者"]
        meta["ALBUMARTIST"] = [" Performer A ", "Performer B"]
        meta["COMMENT"] = ["  café 日本語\nsecond line\r\n  ", "", " another comment "]
        meta["CUSTOM"] = ["  tabs\tand whitespace  ", "a=b", "Unicode 🧪", " quote'; $(echo unsafe) \"quoted\" "]
        meta["TRACKNUMBER"] = ["99"]
        meta["CUE_TRACK01_TITLE"] = ["stale"]
        if pictures:
            meta.add_picture(make_picture(3, " Front 日本語 "))
            meta.add_picture(make_picture(4, "Back cover"))
        meta.save()
        return path, pcm, rate, bits, channels

    def extract(self, path, number, reuse_frames=True, info=None):
        info = albuminfo.AlbumInfo(path) if info is None else info
        fp = FusePath(os.path.splitext(path)[0], ".flac", True, number)
        manager = TrackManager(reuse_frames=reuse_frames)
        self.addCleanup(manager.preload_pool.shutdown, wait=True)
        with patch.object(manager, "_add") as publish:
            result = manager._extract_flac_track(fp.vpath, fp, info)
        self.addCleanup(TrackManager._remove_temp_file, result)
        self.assertEqual(publish.call_count, 1)
        return result, publish.call_args[0][2]

    def test_reuse_frames_matches_exact_pcm_tags_and_pictures(self):
        for rate, bits, channels in ((44100, 16, 2), (48000, 24, 1)):
            with self.subTest(rate=rate, bits=bits, channels=channels):
                path, pcm, _, _, _ = self.make_album(rate, bits, channels, pictures=True)
                width = channels * (bits // 8)
                boundaries = [frame * rate // 75 for frame in (0, 1, 4, 76)]
                boundaries.append(len(pcm) // width)
                for position, number in enumerate((10, 20, 30, 40)):
                    with patch("trackfs.flactracks.Popen") as popen:
                        reused, reused_duration = self.extract(path, number, reuse_frames=True)
                    popen.assert_not_called()
                    exact, exact_duration = self.extract(path, number, reuse_frames=False)
                    self.cli("--silent", "--test", reused)
                    start, end = boundaries[position:position + 2]
                    reused_pcm = self.decode(reused)
                    exact_pcm = self.decode(exact)
                    self.assertEqual(reused_pcm, exact_pcm)
                    self.assertEqual(reused_pcm, pcm[start * width:end * width])
                    self.assertEqual(reused_duration, exact_duration)
                    reused_meta = FLAC(reused)
                    exact_meta = FLAC(exact)
                    for attribute in ("total_samples", "sample_rate", "bits_per_sample", "channels"):
                        self.assertEqual(getattr(reused_meta.info, attribute),
                                         getattr(exact_meta.info, attribute))
                    self.assertEqual(
                        sorted((k.upper(), v) for k, v in reused_meta.tags),
                        sorted((k.upper(), v) for k, v in exact_meta.tags),
                    )
                    self.assertNotIn("CUESHEET", reused_meta)
                    self.assertNotIn("CUE_TRACK01_TITLE", reused_meta)
                    self.assertEqual([p.write() for p in reused_meta.pictures],
                                     [p.write() for p in exact_meta.pictures])

    def test_unsupported_8bit_flac_falls_back_on_exit_3(self):
        path, pcm, rate, bits, channels = self.make_album(44100, 8, 2, pictures=False)
        width = channels * (bits // 8)
        splice_codes = []
        real_run = subprocess.run

        def spy_run(cmd, *args, **kwargs):
            result = real_run(cmd, *args, **kwargs)
            if len(cmd) >= 2 and cmd[1] == "splice":
                splice_codes.append(result.returncode)
            return result

        with patch("trackfs.flactracks.run", side_effect=spy_run), \
                patch("trackfs.flactracks.Popen", wraps=subprocess.Popen) as popen:
            result, _ = self.extract(path, 10, reuse_frames=True)
        self.assertEqual(splice_codes, [3])
        popen.assert_called_once()
        self.cli("--silent", "--test", result)
        end = rate // 75
        self.assertEqual(self.decode(result), pcm[:end * width])

    def test_short_cut_under_16_samples_falls_back_on_exit_3(self):
        short_cue = (
            'TITLE "Short"\nFILE "album.flac" WAVE\n'
            '  TRACK 01 AUDIO\n    TITLE "Main"\n    INDEX 01 00:00:00\n'
            '  TRACK 02 AUDIO\n    TITLE "Tiny"\n    INDEX 01 00:01:00\n'
        )
        path, pcm, rate, bits, channels = self.make_album(
            44100, 16, 2, pictures=False, total=44100 + 10, cue_text=short_cue,
        )
        width = channels * (bits // 8)
        splice_codes = []
        real_run = subprocess.run

        def spy_run(cmd, *args, **kwargs):
            result = real_run(cmd, *args, **kwargs)
            if len(cmd) >= 2 and cmd[1] == "splice":
                splice_codes.append(result.returncode)
            return result

        with patch("trackfs.flactracks.run", side_effect=spy_run), \
                patch("trackfs.flactracks.Popen", wraps=subprocess.Popen) as popen:
            result, _ = self.extract(path, 2, reuse_frames=True)
        self.assertEqual(splice_codes, [3])
        popen.assert_called_once()
        self.cli("--silent", "--test", result)
        self.assertEqual(FLAC(result).info.total_samples, 10)
        self.assertEqual(self.decode(result), pcm[rate * width:])

    def test_local_folder_jpg_bypasses_splice(self):
        path, pcm, rate, bits, channels = self.make_album(44100, 16, 2, pictures=False)
        width = channels * (bits // 8)
        art = os.path.join(self.root, "folder.jpg")
        with open(art, "wb") as stream:
            stream.write(tiny_png())
        calls = []
        real_run = subprocess.run

        def spy_run(cmd, *args, **kwargs):
            calls.append(cmd)
            return real_run(cmd, *args, **kwargs)

        with patch("trackfs.flactracks.run", side_effect=spy_run), \
                patch("trackfs.flactracks.Popen", wraps=subprocess.Popen) as popen:
            result, _ = self.extract(path, 10, reuse_frames=True)
        self.assertFalse(any(len(cmd) >= 2 and cmd[1] == "splice" for cmd in calls))
        popen.assert_called_once()
        self.cli("--silent", "--test", result)
        self.assertEqual([p.data for p in FLAC(result).pictures], [tiny_png()])
        self.assertEqual(self.decode(result), pcm[:(rate // 75) * width])


if __name__ == "__main__":
    unittest.main()
