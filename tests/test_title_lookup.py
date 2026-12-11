"""Round-trip the names emitted by readdir back to their source and track."""

import unittest
from types import SimpleNamespace
from unittest.mock import patch

from trackfs.fusepath import Factory


class TitleLookupTests(unittest.TestCase):
    def assert_lookup(self, title, factory=None, source="/music/A.B/album.v1", extension=".flac"):
        factory = factory or Factory()
        track = SimpleNamespace(num=1, title=title)
        generated = factory.from_track(source, extension, track)
        parsed = factory.from_vpath(generated.vpath)
        self.assertTrue(parsed.is_track, generated.vpath)
        self.assertEqual(parsed.source, generated.source, generated.vpath)
        self.assertEqual(parsed.num, track.num, generated.vpath)
        return generated

    def test_dots_in_titles_remain_visible_and_resolve(self):
        titles = ["シンデレラNo.1", "A.B", "...", ".Hidden", "End.", "Song.flac", "Version 1.2.3"]
        for extension in [".flac", ".wav", ".FLAC", ".WAV"]:
            for title in titles:
                with self.subTest(title=title, extension=extension):
                    generated = self.assert_lookup(title, extension=extension)
                    self.assertEqual(generated.title_fragment, "." + title)

    def test_title_cannot_be_mistaken_for_another_source_and_track(self):
        for title in ["mix.flac.#-#.002", "mix.wav.#-#.002", "x.FLAC.#-#.999", ".flac.#-#.123", ".#-#..#-#."]:
            with self.subTest(title=title):
                generated = self.assert_lookup(title)
                self.assertNotIn(generated.track_separator, generated.title_fragment)
                # Only the filename changes, not the title/tag metadata.
                self.assertEqual(generated.title, title)
        self.assertEqual(self.assert_lookup("mix.flac.#-#.002").title_fragment, ".mix.flac._-_.002")

    def test_album_names_with_track_like_segments_still_resolve(self):
        for source in ["/music/album.flac.#-#.001.mix", "/music/album.wav.#-#.002.mix", "/music/folder.flac.#-#.123/album"]:
            for title in ["First", "シンデレラNo.1", "mix.flac.#-#.002"]:
                with self.subTest(source=source, title=title):
                    self.assert_lookup(title, source=source)

    def test_custom_separators_do_not_reappear_in_titles(self):
        # '_' is a special case: it is also the normal replacement for
        # characters that cannot appear in filenames, so use '-' instead.
        for separator in ["_", "-", ".", "__", "_-", "aba", ".+", ".+."]:
            factory = Factory(track_separator=separator, track_extension=".out", max_title_len=100)
            for title in ["mix.flac" + separator + "002", "a/b.c", "prefix" + separator * 3 + "suffix"]:
                with self.subTest(separator=separator, title=title):
                    generated = self.assert_lookup(title, factory=factory)
                    # title_fragment's initial '.' is a formatting prefix,
                    # not part of the sanitized title itself.
                    self.assertNotIn(separator, generated.title_fragment[1:])

    def test_title_length_limits_and_unicode_normalization(self):
        for limit in [0, 1, 5, 20, 100]:
            for title in ["e\u0301.test", "mix.flac.#-#.002", "x." * 30]:
                with self.subTest(limit=limit, title=title):
                    generated = self.assert_lookup(title, factory=Factory(max_title_len=limit))
                    self.assertLessEqual(len(generated.title_fragment[1:]), limit)
        self.assertEqual(self.assert_lookup("e\u0301.test").title_fragment, ".é.test")

    def test_ordinary_and_sanitized_titles_still_resolve(self):
        for title in [None, "", "Title", "Beyoncé 日本語", "a/b.c", "a\\b.c", 'a:b?c*"d', "a\nb.c", "A#1"]:
            with self.subTest(title=title):
                self.assert_lookup(title)
        self.assertEqual(self.assert_lookup("A#1").title_fragment, ".A#1")

    def test_invalid_paths_are_not_tracks(self):
        factory = Factory()
        for path in ["album.flac", "album.flac.#-#.abc.Title.flac", "album.flac.#-#.001.a/b.flac", "album.flac.#-#.001." + "x" * 21 + ".flac"]:
            with self.subTest(path=path):
                self.assertFalse(factory.from_vpath(path).is_track)

    def test_readdir_with_ambiguous_title_resolves_to_the_original_album(self):
        factory = Factory()
        directory = factory.from_vpath("/music")
        album = SimpleNamespace(tracks=lambda: [SimpleNamespace(num=1, title="mix.flac.#-#.002")])
        with patch("trackfs.fusepath.os.listdir", return_value=["album.flac"]), patch("trackfs.fusepath.os.path.isfile", return_value=True), patch("trackfs.fusepath.albuminfo.get", return_value=album):
            names = directory.readdir()
        virtual = next(name for name in names if name not in [".", ".."])
        parsed = factory.from_vpath("/music/" + virtual)
        self.assertTrue(parsed.is_track)
        self.assertEqual(parsed.source, "/music/album.flac")
        self.assertEqual(parsed.num, 1)


if __name__ == "__main__":
    unittest.main()
