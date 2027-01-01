#![allow(dead_code)]
//! Virtual track filename generation, sanitization, reverse path parsing,
//! and symlink target rewriting matching `trackfs/fusepath.py` and
//! `trackfs/fuseops.py`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub const DEFAULT_TRACK_SEPARATOR: &str = ".#-#.";
pub const DEFAULT_MAX_TITLE_LEN: usize = 20;
pub const DEFAULT_ALBUM_EXTENSION: &str = r"(?i:\.flac|\.wav)";
pub const DEFAULT_TRACK_EXTENSION: &str = ".flac";
pub const DEFAULT_KEEP_ALBUM: bool = false;

/// Configuration for virtual track naming and reverse path parsing,
/// matching `trackfs.fusepath.Factory`.
#[derive(Debug, Clone)]
pub struct NamingConfig {
    pub track_separator: String,
    pub max_title_len: usize,
    pub album_extension: String,
    pub keep_album: bool,
    pub track_extension: String,
    track_file_regex: Regex,
    album_ext_regex: Regex,
}

impl Default for NamingConfig {
    fn default() -> Self {
        Self::new(
            DEFAULT_TRACK_SEPARATOR,
            DEFAULT_MAX_TITLE_LEN,
            DEFAULT_ALBUM_EXTENSION,
            DEFAULT_KEEP_ALBUM,
            DEFAULT_TRACK_EXTENSION,
        )
        .expect("default NamingConfig regexes must compile")
    }
}

impl NamingConfig {
    pub fn new(
        track_separator: impl Into<String>,
        max_title_len: usize,
        album_extension: impl Into<String>,
        keep_album: bool,
        track_extension: impl Into<String>,
    ) -> Result<Self, regex::Error> {
        let track_separator = track_separator.into();
        let album_extension = album_extension.into();
        let track_extension = track_extension.into();

        let separator_rex = regex::escape(&track_separator);
        let track_extension_rex = regex::escape(&track_extension);
        let track_pattern = format!(
            r"\A(?P<basename>.*)(?P<extension>(?:{album_extension})){separator_rex}(?P<num>\d+)(?P<title>(?:\.[^/]{{0,{max_title_len}}}?)?){track_extension_rex}\z"
        );
        let track_file_regex = Regex::new(&track_pattern)?;
        let album_ext_regex = Regex::new(&format!(r"\A(?:{album_extension})\z"))?;

        Ok(Self {
            track_separator,
            max_title_len,
            album_extension,
            keep_album,
            track_extension,
            track_file_regex,
            album_ext_regex,
        })
    }

    /// Return true when `ext` (including leading dot, e.g. `.flac`) matches `album_extension`.
    pub fn is_album_extension(&self, ext: &str) -> bool {
        self.album_ext_regex.is_match(ext)
    }

    /// Sanitize a track title into its filename-safe component (without leading `.`):
    /// Unicode NFC, truncate to `max_title_len` chars, replace unsafe characters
    /// with `_`, and neutralize any occurrence of `track_separator`.
    pub fn sanitize_title(&self, title: &str) -> String {
        let mut clean: String = title
            .nfc()
            .take(self.max_title_len)
            .map(|c| if is_unsafe_title_char(c) { '_' } else { c })
            .collect();

        if !self.track_separator.is_empty() && clean.contains(&self.track_separator) {
            let reserved = self
                .track_separator
                .chars()
                .find(|&c| c != '.')
                .unwrap_or('.');
            let replacement = if reserved == '_' { '-' } else { '_' };
            clean = clean
                .chars()
                .map(|c| if c == reserved { replacement } else { c })
                .collect();
        }
        clean
    }

    /// Format the `.title` fragment inserted before `track_extension`.
    /// Empty or absent titles yield `""`.
    pub fn title_fragment(&self, title: Option<&str>) -> String {
        match title {
            None | Some("") => String::new(),
            Some(raw) => format!(".{}", self.sanitize_title(raw)),
        }
    }

    /// Build the virtual track path `<source_root><extension><separator><03d num><title_fragment><track_extension>`.
    pub fn track_filename(
        &self,
        source_root: &str,
        extension: &str,
        num: u32,
        title: Option<&str>,
    ) -> String {
        format!(
            "{source_root}{extension}{}{num:03}{}{}",
            self.track_separator,
            self.title_fragment(title),
            self.track_extension
        )
    }

    /// Construct a `VirtualPath` for a known track.
    pub fn from_track(
        &self,
        source_root: impl Into<String>,
        extension: impl Into<String>,
        num: u32,
        title: Option<&str>,
    ) -> VirtualPath {
        VirtualPath {
            source_root: source_root.into(),
            extension: extension.into(),
            is_track: true,
            num: Some(num),
            title: title.map(str::to_string),
        }
    }

    /// Reverse-parse a virtual path back into its source album path and optional track number/title.
    pub fn from_vpath(&self, path: &str) -> VirtualPath {
        if let Some(caps) = self.track_file_regex.captures(path) {
            if let Ok(num) = caps["num"].parse::<u32>() {
                let raw_title = caps.name("title").map(|m| m.as_str()).unwrap_or("");
                let title = if raw_title.is_empty() {
                    None
                } else {
                    Some(raw_title.strip_prefix('.').unwrap_or(raw_title).to_string())
                };
                return VirtualPath {
                    source_root: caps["basename"].to_string(),
                    extension: caps["extension"].to_string(),
                    is_track: true,
                    num: Some(num),
                    title,
                };
            }
        }

        let (root, ext) = split_ext(path);
        VirtualPath {
            source_root: root.to_string(),
            extension: ext.to_string(),
            is_track: false,
            num: None,
            title: None,
        }
    }
}

/// Represents a virtual filesystem path mapped back to its underlying source entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualPath {
    pub source_root: String,
    pub extension: String,
    pub is_track: bool,
    pub num: Option<u32>,
    pub title: Option<String>,
}

impl VirtualPath {
    /// Underlying source path (`source_root + extension`).
    pub fn source(&self) -> String {
        format!("{}{}", self.source_root, self.extension)
    }

    /// Virtual path rendered according to `config`.
    pub fn vpath(&self, config: &NamingConfig) -> String {
        if self.is_track {
            let num = self.num.unwrap_or(0);
            config.track_filename(&self.source_root, &self.extension, num, self.title.as_deref())
        } else {
            self.source()
        }
    }
}

fn is_unsafe_title_char(c: char) -> bool {
    matches!(
        c,
        '[' | ']'
            | '\\'
            | '/'
            | ':'
            | '*'
            | '?'
            | '%'
            | '&'
            | '$'
            | '\''
            | '`'
            | '"'
            | '<'
            | '>'
            | '|'
            | '+'
            | '\0'
    )
}

/// Split `path` into `(root, ext)` matching Python `os.path.splitext`.
pub fn split_ext(path: &str) -> (&str, &str) {
    let sep_idx = path.rfind(['/', '\\']);
    let filename_start = sep_idx.map_or(0, |i| i + 1);
    let filename = &path[filename_start..];
    let Some(dot_rel) = filename.rfind('.') else {
        return (path, "");
    };
    // Leading dots (e.g., ".hidden" or "..hidden") do not start an extension.
    if filename[..dot_rel].bytes().all(|b| b == b'.') {
        return (path, "");
    }
    let split_at = filename_start + dot_rel;
    (&path[..split_at], &path[split_at..])
}

/// Rewrite an absolute symlink `target` inside `source_root` (or its canonical
/// realpath) to a relative path inside the mount; relative and external targets
/// are returned unchanged.
pub fn rewrite_symlink_target(source_root: &Path, link_path: &Path, target: &Path) -> PathBuf {
    let canonical = fs::canonicalize(source_root).ok();
    rewrite_symlink_target_with_canonical(source_root, canonical.as_deref(), link_path, target)
}

/// Pure variant of `rewrite_symlink_target` accepting an explicit optional
/// canonical realpath for `source_root`.
pub fn rewrite_symlink_target_with_canonical(
    source_root: &Path,
    canonical_root: Option<&Path>,
    link_path: &Path,
    target: &Path,
) -> PathBuf {
    if !target.is_absolute() {
        return target.to_path_buf();
    }

    let link_parent = link_path.parent().unwrap_or_else(|| Path::new(""));
    let Some(target_rel) = relative_source_path(source_root, canonical_root, target) else {
        return target.to_path_buf();
    };
    let Some(parent_rel) = relative_source_path(source_root, canonical_root, link_parent) else {
        return target.to_path_buf();
    };

    relative_path(&target_rel, &parent_rel)
}

fn relative_source_path(
    source_root: &Path,
    canonical_root: Option<&Path>,
    path: &Path,
) -> Option<PathBuf> {
    let resolved = normalize_lexical(path);
    for root in std::iter::once(source_root).chain(canonical_root) {
        let candidate = normalize_lexical(root);
        if let Ok(rel) = resolved.strip_prefix(&candidate) {
            return Some(rel.to_path_buf());
        }
    }
    None
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let stripped = strip_verbatim_prefix(path);
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in stripped.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                has_root = true;
                out.push(Component::RootDir.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !has_root {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    use std::path::Prefix;
    let mut comps = path.components();
    if let Some(Component::Prefix(prefix)) = comps.next() {
        if let Prefix::VerbatimDisk(drive) = prefix.kind() {
            let mut out = PathBuf::from(format!("{}:", char::from(drive)));
            for comp in comps {
                out.push(comp.as_os_str());
            }
            return out;
        }
    }
    path.to_path_buf()
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn relative_path(target_rel: &Path, base_rel: &Path) -> PathBuf {
    let target_comps: Vec<_> = target_rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let base_comps: Vec<_> = base_rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();

    let common = target_comps
        .iter()
        .zip(base_comps.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let mut result = PathBuf::new();
    for _ in common..base_comps.len() {
        result.push("..");
    }
    for comp in &target_comps[common..] {
        result.push(comp);
    }
    if result.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_lookup(
        config: &NamingConfig,
        source: &str,
        extension: &str,
        num: u32,
        title: Option<&str>,
    ) -> VirtualPath {
        let generated = config.from_track(source, extension, num, title);
        let vpath = generated.vpath(config);
        let parsed = config.from_vpath(&vpath);
        assert!(parsed.is_track, "expected track for {vpath}");
        assert_eq!(parsed.source(), generated.source(), "vpath={vpath}");
        assert_eq!(parsed.num, Some(num), "vpath={vpath}");
        generated
    }

    #[test]
    fn dots_and_japanese_in_titles_remain_visible_and_resolve() {
        let config = NamingConfig::default();
        let titles = [
            "シンデレラNo.1",
            "A.B",
            "...",
            ".Hidden",
            "End.",
            "Song.flac",
            "Version 1.2.3",
        ];
        for ext in [".flac", ".wav", ".FLAC", ".WAV"] {
            for title in titles {
                let generated = assert_lookup(&config, "/music/A.B/album.v1", ext, 1, Some(title));
                assert_eq!(config.title_fragment(Some(title)), format!(".{title}"));
                assert_eq!(generated.title.as_deref(), Some(title));
            }
        }
    }

    #[test]
    fn ambiguous_separator_in_title_is_neutralized_and_round_trips() {
        let config = NamingConfig::default();
        for title in [
            "mix.flac.#-#.002",
            "mix.wav.#-#.002",
            "x.FLAC.#-#.999",
            ".flac.#-#.123",
            ".#-#..#-#.",
        ] {
            let generated = assert_lookup(&config, "/music/A.B/album.v1", ".flac", 1, Some(title));
            let frag = config.title_fragment(Some(title));
            assert!(!frag.contains(&config.track_separator), "frag={frag}");
            assert_eq!(generated.title.as_deref(), Some(title));
        }
        assert_eq!(
            config.title_fragment(Some("mix.flac.#-#.002")),
            ".mix.flac._-_.002"
        );
    }

    #[test]
    fn album_names_with_track_like_segments_still_resolve() {
        let config = NamingConfig::default();
        for source in [
            "/music/album.flac.#-#.001.mix",
            "/music/album.wav.#-#.002.mix",
            "/music/folder.flac.#-#.123/album",
        ] {
            for title in ["First", "シンデレラNo.1", "mix.flac.#-#.002"] {
                assert_lookup(&config, source, ".flac", 1, Some(title));
            }
        }
    }

    #[test]
    fn custom_separators_including_all_dots_do_not_reappear_in_titles() {
        for separator in ["_", "-", ".", "..", "__", "_-", "aba", ".+", ".+."] {
            let config = NamingConfig::new(separator, 100, DEFAULT_ALBUM_EXTENSION, false, ".out")
                .unwrap();
            let t1 = format!("mix.flac{separator}002");
            let t2 = "a/b.c".to_string();
            let t3 = format!("prefix{separator}{separator}{separator}suffix");
            for title in [t1, t2, t3] {
                assert_lookup(&config, "/music/A.B/album.v1", ".flac", 1, Some(&title));
                let frag = config.title_fragment(Some(&title));
                let body = &frag[1..];
                assert!(
                    !body.contains(separator),
                    "separator {separator:?} leaked into {body:?}"
                );
            }
        }
    }

    #[test]
    fn title_length_limits_and_unicode_nfc_normalization() {
        for limit in [0usize, 1, 5, 20, 100] {
            let config = NamingConfig::new(
                DEFAULT_TRACK_SEPARATOR,
                limit,
                DEFAULT_ALBUM_EXTENSION,
                false,
                DEFAULT_TRACK_EXTENSION,
            )
            .unwrap();
            let long_dots = "x.".repeat(30);
            for title in ["e\u{0301}.test", "mix.flac.#-#.002", long_dots.as_str()] {
                assert_lookup(&config, "/music/album", ".flac", 1, Some(title));
                let frag = config.title_fragment(Some(title));
                assert!(frag[1..].chars().count() <= limit);
            }
        }
        let default_cfg = NamingConfig::default();
        assert_eq!(default_cfg.title_fragment(Some("e\u{0301}.test")), ".é.test");
    }

    #[test]
    fn ordinary_and_filesystem_unsafe_titles_resolve() {
        let config = NamingConfig::default();
        for title in [
            None,
            Some(""),
            Some("Title"),
            Some("Beyoncé 日本語"),
            Some("a/b.c"),
            Some("a\\b.c"),
            Some("a:b?c*\"d"),
            Some("a\nb.c"),
            Some("a\0b.c"),
            Some("A#1"),
        ] {
            assert_lookup(&config, "/music/album", ".flac", 1, title);
        }
        assert_eq!(config.title_fragment(Some("A#1")), ".A#1");
        assert_eq!(config.title_fragment(Some("a/\0b")), ".a__b");
    }

    #[test]
    fn invalid_paths_are_not_tracks() {
        let config = NamingConfig::default();
        let too_long = format!("album.flac.#-#.001.{}.flac", "x".repeat(21));
        for path in [
            "album.flac",
            "album.flac.#-#.abc.Title.flac",
            "album.flac.#-#.001.a/b.flac",
            too_long.as_str(),
        ] {
            assert!(!config.from_vpath(path).is_track, "path={path}");
        }
    }

    #[test]
    fn symlink_target_rewriting_handles_internal_alias_relative_and_external() {
        let root_dir = std::env::temp_dir().join("trackfs-naming-symlink-unit");
        let canonical = root_dir.join("real_music");
        let alias = root_dir.join("alias_music");
        let outside = root_dir.join("outside.txt");

        // Internal absolute target under source_root (top level)
        assert_eq!(
            rewrite_symlink_target_with_canonical(
                &alias,
                Some(&canonical),
                &alias.join("link.flac"),
                &alias.join("album.flac"),
            ),
            PathBuf::from("album.flac")
        );

        // Internal absolute target under canonical_root from nested directory under alias
        assert_eq!(
            rewrite_symlink_target_with_canonical(
                &alias,
                Some(&canonical),
                &alias.join("nested").join("abs-link"),
                &canonical.join("notes.txt"),
            ),
            PathBuf::from("..").join("notes.txt")
        );

        // Relative targets are preserved verbatim
        let rel = PathBuf::from("nested").join("song.flac");
        assert_eq!(
            rewrite_symlink_target_with_canonical(
                &alias,
                Some(&canonical),
                &alias.join("link"),
                &rel,
            ),
            rel
        );

        // External absolute targets are preserved verbatim
        assert_eq!(
            rewrite_symlink_target_with_canonical(
                &alias,
                Some(&canonical),
                &alias.join("link"),
                &outside,
            ),
            outside
        );
    }

    #[test]
    fn split_ext_and_album_extension_matching() {
        let config = NamingConfig::default();
        assert!(config.is_album_extension(".flac"));
        assert!(config.is_album_extension(".FLAC"));
        assert!(config.is_album_extension(".wav"));
        assert!(config.is_album_extension(".WAV"));
        assert!(!config.is_album_extension(".mp3"));

        assert_eq!(split_ext("/music/A.B/album.v1.flac"), ("/music/A.B/album.v1", ".flac"));
        assert_eq!(split_ext("/music/.hidden"), ("/music/.hidden", ""));
        assert_eq!(split_ext("/music/..hidden"), ("/music/..hidden", ""));
        assert_eq!(split_ext("/music/.hidden.flac"), ("/music/.hidden", ".flac"));
        assert_eq!(split_ext(r"C:\music\album.wav"), (r"C:\music\album", ".wav"));

        let regular = config.from_vpath("/music/notes.txt");
        assert!(!regular.is_track);
        assert_eq!(regular.source(), "/music/notes.txt");
        assert_eq!(regular.vpath(&config), "/music/notes.txt");
    }
}
