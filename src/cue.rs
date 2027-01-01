#![allow(dead_code)]
//! Pure-Rust CUE sheet parser, external CUE byte decoder, Vorbis comment tag
//! merger, exact 75 Hz CD-frame sample boundary planner, and sidecar freshness
//! signature helper matching `trackfs/cuesheet.py` and `trackfs/albuminfo.py`.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::time::UNIX_EPOCH;

use regex::Regex;

/// Default Vorbis tag exclusion pattern matching `trackfs/albuminfo.py`.
pub const DEFAULT_IGNORE_TAGS: &str = "CUE_TRACK.*";

/// Sidecar CUE file extensions checked next to an album file.
pub const CUE_FILE_EXTS: [&str; 2] = [".cue", ".CUE"];

const CD_FRAMES_PER_SECOND: u64 = 75;

/// Error returned when parsing a CUE sheet, planning boundaries, or merging tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueError {
    message: String,
}

impl CueError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CueError {}

/// Timestamp / duration with 75 Hz CD frame accuracy (`mm:ss:ff`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Time {
    pub mm: u64,
    pub ss: u64,
    pub ff: u64,
}

impl Time {
    pub const fn new(mm: u64, ss: u64, ff: u64) -> Self {
        Self { mm, ss, ff }
    }

    /// Construct a `Time` from an absolute count of 75 Hz CD frames.
    pub const fn from_frames(total_frames: u64) -> Self {
        let total_seconds = total_frames / CD_FRAMES_PER_SECOND;
        let ff = total_frames % CD_FRAMES_PER_SECOND;
        let mm = total_seconds / 60;
        let ss = total_seconds % 60;
        Self { mm, ss, ff }
    }

    /// Construct a `Time` from an exact integer number of seconds.
    pub const fn from_seconds_int(seconds: u64) -> Self {
        Self {
            mm: seconds / 60,
            ss: seconds % 60,
            ff: 0,
        }
    }

    /// Construct a `Time` from fractional seconds, matching `cuesheet.Time.create(float)`.
    pub fn from_seconds_f64(seconds: f64) -> Self {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Self::default();
        }
        let whole_secs = seconds.trunc() as u64;
        let frac = seconds - (whole_secs as f64);
        let ff = (frac * (CD_FRAMES_PER_SECOND as f64)) as u64;
        Self {
            mm: whole_secs / 60,
            ss: whole_secs % 60,
            ff,
        }
    }

    /// Total absolute 75 Hz frames from start of disc.
    pub fn abs_frames(&self) -> Result<u64, CueError> {
        let total_secs = self
            .mm
            .checked_mul(60)
            .and_then(|m| m.checked_add(self.ss))
            .ok_or_else(|| CueError::new("CUE timestamp seconds overflow"))?;
        total_secs
            .checked_mul(CD_FRAMES_PER_SECOND)
            .and_then(|f| f.checked_add(self.ff))
            .ok_or_else(|| CueError::new("CUE timestamp frames overflow"))
    }

    /// Duration in floating-point seconds.
    pub fn seconds(&self) -> f64 {
        (60.0 * (self.mm as f64))
            + (self.ss as f64)
            + ((self.ff as f64) / (CD_FRAMES_PER_SECOND as f64))
    }

    /// Floor a CD-frame boundary once using `u128` arithmetic:
    /// `floor(abs_frames * sample_rate / 75)`.
    pub fn samples(&self, sample_rate: u64) -> Result<u64, CueError> {
        let frames = self.abs_frames()?;
        let scaled = u128::from(frames)
            .checked_mul(u128::from(sample_rate))
            .ok_or_else(|| CueError::new("frame-to-sample multiplication overflow"))?;
        u64::try_from(scaled / u128::from(CD_FRAMES_PER_SECOND))
            .map_err(|_| CueError::new("sample count exceeds u64 range"))
    }

    /// Format as `"mm:ss.cc"` expected by FLAC `--cue` / metadata.
    pub fn flac_time(&self) -> String {
        let cc = ((100.0 / (CD_FRAMES_PER_SECOND as f64)) * (self.ff as f64)) as u64;
        format!("{:02}:{:02}.{:02}", self.mm, self.ss, cc)
    }

    pub fn checked_add(&self, other: &Self) -> Result<Self, CueError> {
        let a = self.abs_frames()?;
        let b = other.abs_frames()?;
        let sum = a
            .checked_add(b)
            .ok_or_else(|| CueError::new("CUE time addition overflow"))?;
        Ok(Self::from_frames(sum))
    }

    pub fn checked_sub(&self, other: &Self) -> Result<Self, CueError> {
        let a = self.abs_frames()?;
        let b = other.abs_frames()?;
        let diff = a
            .checked_sub(b)
            .ok_or_else(|| CueError::new("CUE time subtraction underflow"))?;
        Ok(Self::from_frames(diff))
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}{:02}{:02}", self.mm, self.ss, self.ff)
    }
}

/// Metadata extracted for a single track from a CUE sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub num: u32,
    pub track_type: String,
    pub artists: Option<Vec<String>>,
    pub composers: Option<Vec<String>>,
    pub title: Option<String>,
    pub isrc: Option<String>,
    pub replaygain_tags: BTreeMap<String, String>,
    pub start: Option<Time>,
    pub end: Option<Time>,
}

impl Track {
    fn new(num: u32, track_type: String) -> Self {
        Self {
            num,
            track_type,
            artists: None,
            composers: None,
            title: None,
            isrc: None,
            replaygain_tags: BTreeMap::new(),
            start: None,
            end: None,
        }
    }

    /// Track duration (`end - start`) if both endpoints are present.
    pub fn duration(&self) -> Result<Time, CueError> {
        match (self.start, self.end) {
            (Some(start), Some(end)) => end.checked_sub(&start),
            _ => Err(CueError::new("track start and end times are required")),
        }
    }

    /// Track-level Vorbis comments matching `cuesheet.Track.tags()`.
    pub fn tags(&self) -> BTreeMap<String, Vec<String>> {
        let mut tags = BTreeMap::new();
        if let Some(artists) = &self.artists {
            tags.insert("ARTIST".to_string(), artists.clone());
        }
        if let Some(composers) = &self.composers {
            tags.insert("COMPOSER".to_string(), composers.clone());
        }
        if let Some(title) = &self.title {
            tags.insert("TITLE".to_string(), vec![title.clone()]);
        }
        tags.insert("TRACKNUMBER".to_string(), vec![self.num.to_string()]);
        if let Some(isrc) = &self.isrc {
            tags.insert("ISRC".to_string(), vec![isrc.clone()]);
        }
        for (key, value) in &self.replaygain_tags {
            tags.insert(key.clone(), vec![value.clone()]);
        }
        tags
    }
}

/// Parsed disc and track metadata from a CUE sheet.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CueSheet {
    pub tracks: Vec<Track>,
    pub albumartists: Option<Vec<String>>,
    pub album: Option<String>,
    pub composers: Option<Vec<String>>,
    pub catalog: Option<String>,
    pub discid: Option<String>,
    pub year: Option<String>,
    pub discnumber: Option<String>,
    pub totaldiscs: Option<String>,
}

impl CueSheet {
    /// Parse a CUE sheet string (without populating track `end` times).
    pub fn parse(input: &str) -> Result<Self, CueError> {
        let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
        let mut sheet = CueSheet::default();
        let mut current_track: Option<Track> = None;

        for (line_idx, raw_line) in input.lines().enumerate() {
            let line_no = line_idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (keyword, rest) = split_keyword(trimmed);
            let upper_kw = keyword.to_ascii_uppercase();

            match upper_kw.as_str() {
                "TRACK" => {
                    if let Some(track) = current_track.take() {
                        sheet.tracks.push(track);
                    }
                    let (num_str, after_num) = parse_token(rest).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected track number"))
                    })?;
                    let num: u32 = num_str.parse().map_err(|_| {
                        CueError::new(format!("line {line_no}: invalid track number '{num_str}'"))
                    })?;
                    let (track_type, trailing) = parse_token(after_num).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected track type"))
                    })?;
                    if !is_valid_track_type(track_type) {
                        return Err(CueError::new(format!(
                            "line {line_no}: unsupported track type '{track_type}'"
                        )));
                    }
                    ensure_empty(trailing, line_no)?;
                    current_track = Some(Track::new(num, track_type.to_ascii_uppercase()));
                }
                "PERFORMER" => {
                    let (val, trailing) = parse_cue_string(rest, line_no)?;
                    ensure_empty(trailing, line_no)?;
                    match &mut current_track {
                        Some(track) => extend_semicolon_list(&mut track.artists, &val),
                        None => extend_semicolon_list(&mut sheet.albumartists, &val),
                    }
                }
                "SONGWRITER" => {
                    let (val, trailing) = parse_cue_string(rest, line_no)?;
                    ensure_empty(trailing, line_no)?;
                    match &mut current_track {
                        Some(track) => extend_semicolon_list(&mut track.composers, &val),
                        None => extend_semicolon_list(&mut sheet.composers, &val),
                    }
                }
                "TITLE" => {
                    let (val, trailing) = parse_cue_string(rest, line_no)?;
                    ensure_empty(trailing, line_no)?;
                    match &mut current_track {
                        Some(track) => track.title = Some(val),
                        None => sheet.album = Some(val),
                    }
                }
                "CATALOG" => {
                    if current_track.is_some() {
                        return Err(CueError::new(format!(
                            "line {line_no}: CATALOG is only allowed at disc level"
                        )));
                    }
                    let (val, trailing) = parse_token(rest).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected CATALOG value"))
                    })?;
                    if !(12..=13).contains(&val.len()) || !val.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(CueError::new(format!(
                            "line {line_no}: invalid CATALOG '{val}'"
                        )));
                    }
                    ensure_empty(trailing, line_no)?;
                    sheet.catalog = Some(val.to_string());
                }
                "REM" => {
                    let rest_trimmed = rest.trim_start_matches([' ', '\t']);
                    if let Some((rem_key, rem_val)) =
                        rest_trimmed.split_once(|c: char| c.is_ascii_whitespace())
                    {
                        let rem_val = rem_val.trim();
                        if let Some(track) = current_track.as_mut() {
                            let key_upper = rem_key.to_ascii_uppercase();
                            if key_upper.starts_with("REPLAYGAIN_TRACK_") {
                                let unquoted = rem_val
                                    .strip_prefix('"')
                                    .and_then(|s| s.strip_suffix('"'))
                                    .unwrap_or(rem_val)
                                    .trim();
                                if !unquoted.is_empty() {
                                    track.replaygain_tags.insert(key_upper, unquoted.to_string());
                                }
                            }
                        } else {
                            match rem_key.to_ascii_lowercase().as_str() {
                                "discid" => sheet.discid = Some(rem_val.to_string()),
                                "date" => sheet.year = Some(rem_val.to_string()),
                                "discnumber" => sheet.discnumber = Some(rem_val.to_string()),
                                "totaldiscs" => sheet.totaldiscs = Some(rem_val.to_string()),
                                _ => {}
                            }
                        }
                    }
                }
                "FILE" => {
                    let (_, after_name) = parse_cue_string(rest, line_no)?;
                    let (file_type, trailing) = parse_token(after_name).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected FILE type"))
                    })?;
                    if !is_valid_file_type(file_type) {
                        return Err(CueError::new(format!(
                            "line {line_no}: unsupported FILE type '{file_type}'"
                        )));
                    }
                    ensure_empty(trailing, line_no)?;
                }
                "ISRC" => {
                    let track = current_track.as_mut().ok_or_else(|| {
                        CueError::new(format!("line {line_no}: ISRC outside TRACK"))
                    })?;
                    let (val, trailing) = parse_token(rest).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected ISRC code"))
                    })?;
                    if !is_valid_isrc(val) {
                        return Err(CueError::new(format!(
                            "line {line_no}: invalid ISRC '{val}'"
                        )));
                    }
                    ensure_empty(trailing, line_no)?;
                    track.isrc = Some(val.to_string());
                }
                "INDEX" => {
                    let track = current_track.as_mut().ok_or_else(|| {
                        CueError::new(format!("line {line_no}: INDEX outside TRACK"))
                    })?;
                    let (idx_str, after_idx) = parse_token(rest).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected INDEX number"))
                    })?;
                    if idx_str.is_empty()
                        || idx_str.len() > 2
                        || !idx_str.bytes().all(|b| b.is_ascii_digit())
                    {
                        return Err(CueError::new(format!(
                            "line {line_no}: invalid INDEX number '{idx_str}'"
                        )));
                    }
                    let idx: u32 = idx_str.parse().map_err(|_| {
                        CueError::new(format!("line {line_no}: invalid INDEX number '{idx_str}'"))
                    })?;
                    let (time_str, trailing) = parse_token(after_idx).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected mm:ss:ff timestamp"))
                    })?;
                    let time = parse_mmssff(time_str, line_no)?;
                    ensure_empty(trailing, line_no)?;
                    if idx == 1 {
                        track.start = Some(time);
                    }
                }
                "PREGAP" | "POSTGAP" => {
                    if current_track.is_none() {
                        return Err(CueError::new(format!(
                            "line {line_no}: {upper_kw} outside TRACK"
                        )));
                    }
                    let (time_str, trailing) = parse_token(rest).ok_or_else(|| {
                        CueError::new(format!("line {line_no}: expected mm:ss:ff timestamp"))
                    })?;
                    let _ = parse_mmssff(time_str, line_no)?;
                    ensure_empty(trailing, line_no)?;
                }
                "FLAGS" => {
                    if current_track.is_none() {
                        return Err(CueError::new(format!(
                            "line {line_no}: FLAGS outside TRACK"
                        )));
                    }
                    let mut remaining = rest;
                    let mut count = 0usize;
                    while let Some((flag, next)) = parse_token(remaining) {
                        if !is_valid_flag(flag) {
                            return Err(CueError::new(format!(
                                "line {line_no}: invalid FLAGS token '{flag}'"
                            )));
                        }
                        count += 1;
                        remaining = next;
                    }
                    if count == 0 {
                        return Err(CueError::new(format!(
                            "line {line_no}: expected at least one FLAG"
                        )));
                    }
                }
                _ => {
                    return Err(CueError::new(format!(
                        "line {line_no}: unknown CUE command '{keyword}'"
                    )));
                }
            }
        }

        if let Some(track) = current_track.take() {
            sheet.tracks.push(track);
        }

        Ok(sheet)
    }

    /// Parse a CUE sheet and populate track `end` times from `disc_duration_secs`.
    pub fn parse_with_duration_secs(
        input: &str,
        disc_duration_secs: f64,
    ) -> Result<Self, CueError> {
        let mut sheet = Self::parse(input)?;
        sheet.calc_track_times(Time::from_seconds_f64(disc_duration_secs));
        Ok(sheet)
    }

    /// Populate each track's `end` time from the next track's `start`, using
    /// `disc_duration` for the final track.
    pub fn calc_track_times(&mut self, disc_duration: Time) {
        if self.tracks.is_empty() {
            return;
        }
        for i in 0..self.tracks.len() - 1 {
            self.tracks[i].end = self.tracks[i + 1].start;
        }
        if let Some(last) = self.tracks.last_mut() {
            last.end = Some(disc_duration);
        }
    }

    /// Compute exact exclusive `[start, end)` sample boundaries for all tracks.
    /// Intermediate boundaries are floored once via `u128` arithmetic and the
    /// final track ends at `total_samples`.
    pub fn sample_boundaries(
        &self,
        sample_rate: u64,
        total_samples: u64,
    ) -> Result<Vec<(u64, u64)>, CueError> {
        if sample_rate == 0 || total_samples == 0 {
            return Err(CueError::new(
                "sample_rate and total_samples must be positive",
            ));
        }
        if self.tracks.is_empty() {
            return Err(CueError::new("CUE sheet contains no tracks"));
        }

        let mut starts = Vec::with_capacity(self.tracks.len());
        let mut previous_frame: Option<u64> = None;
        for track in &self.tracks {
            let start_time = track.start.ok_or_else(|| {
                CueError::new(format!("track {} is missing INDEX 01", track.num))
            })?;
            let frame = start_time.abs_frames()?;
            if previous_frame.is_some_and(|prev| frame <= prev) {
                return Err(CueError::new("CUE track INDEX 01 frames must strictly increase"));
            }
            let sample = start_time.samples(sample_rate)?;
            if sample >= total_samples {
                return Err(CueError::new(
                    "track sample start must be strictly below total_samples",
                ));
            }
            if starts.last().is_some_and(|&prev| sample <= prev) {
                return Err(CueError::new(
                    "track sample starts must strictly increase after rounding",
                ));
            }
            starts.push(sample);
            previous_frame = Some(frame);
        }

        let ends = starts
            .iter()
            .copied()
            .skip(1)
            .chain(std::iter::once(total_samples));
        Ok(starts.iter().copied().zip(ends).collect())
    }

    pub fn track(&self, num: u32) -> Option<&Track> {
        self.tracks.iter().find(|t| t.num == num)
    }

    /// Album-level Vorbis comments matching `cuesheet.CueSheet.tags()`.
    pub fn tags(&self) -> BTreeMap<String, Vec<String>> {
        let mut tags = BTreeMap::new();
        if let Some(albumartists) = &self.albumartists {
            tags.insert("ALBUMARTIST".to_string(), albumartists.clone());
        }
        if let Some(album) = &self.album {
            tags.insert("ALBUM".to_string(), vec![album.clone()]);
        }
        if let Some(composers) = &self.composers {
            tags.insert("COMPOSER".to_string(), composers.clone());
        }
        if let Some(catalog) = &self.catalog {
            tags.insert("CATALOG".to_string(), vec![catalog.clone()]);
        }
        if let Some(discid) = &self.discid {
            tags.insert("DISCID".to_string(), vec![discid.clone()]);
        }
        if let Some(year) = &self.year {
            tags.insert("YEAR".to_string(), vec![year.clone()]);
        }
        if let Some(discnumber) = &self.discnumber {
            tags.insert("DISCNUMBER".to_string(), vec![discnumber.clone()]);
        }
        if let Some(totaldiscs) = &self.totaldiscs {
            tags.insert("TOTALDISCS".to_string(), vec![totaldiscs.clone()]);
        }
        tags
    }
}

fn split_keyword(line: &str) -> (&str, &str) {
    match line.find(|c: char| c.is_ascii_whitespace()) {
        Some(idx) => (&line[..idx], &line[idx..]),
        None => (line, ""),
    }
}

fn parse_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(|c: char| c.is_ascii_whitespace()) {
        Some(idx) => Some((&trimmed[..idx], &trimmed[idx..])),
        None => Some((trimmed, "")),
    }
}

fn parse_cue_string(input: &str, line_no: usize) -> Result<(String, &str), CueError> {
    let trimmed = input.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end = after_quote
            .find('"')
            .ok_or_else(|| CueError::new(format!("line {line_no}: unterminated quoted string")))?;
        Ok((after_quote[..end].to_string(), &after_quote[end + 1..]))
    } else {
        let (tok, rest) = parse_token(trimmed)
            .ok_or_else(|| CueError::new(format!("line {line_no}: expected string")))?;
        Ok((tok.to_string(), rest))
    }
}

fn ensure_empty(trailing: &str, line_no: usize) -> Result<(), CueError> {
    if trailing.trim().is_empty() {
        Ok(())
    } else {
        Err(CueError::new(format!(
            "line {line_no}: unexpected trailing tokens '{}'",
            trailing.trim()
        )))
    }
}

fn extend_semicolon_list(slot: &mut Option<Vec<String>>, value: &str) {
    let parts = value.split(';').map(|p| p.trim().to_string());
    slot.get_or_insert_with(Vec::new).extend(parts);
}

fn parse_mmssff(token: &str, line_no: usize) -> Result<Time, CueError> {
    let mut parts = token.split(':');
    let (Some(mm_s), Some(ss_s), Some(ff_s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(CueError::new(format!(
            "line {line_no}: expected mm:ss:ff timestamp, got '{token}'"
        )));
    };
    if mm_s.len() < 2
        || ss_s.len() != 2
        || ff_s.len() != 2
        || !mm_s.bytes().all(|b| b.is_ascii_digit())
        || !ss_s.bytes().all(|b| b.is_ascii_digit())
        || !ff_s.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(CueError::new(format!(
            "line {line_no}: invalid mm:ss:ff timestamp '{token}'"
        )));
    }
    let mm: u64 = mm_s
        .parse()
        .map_err(|_| CueError::new(format!("line {line_no}: invalid minutes '{mm_s}'")))?;
    let ss: u64 = ss_s
        .parse()
        .map_err(|_| CueError::new(format!("line {line_no}: invalid seconds '{ss_s}'")))?;
    let ff: u64 = ff_s
        .parse()
        .map_err(|_| CueError::new(format!("line {line_no}: invalid frames '{ff_s}'")))?;
    if ss >= 60 || ff >= CD_FRAMES_PER_SECOND {
        return Err(CueError::new(format!(
            "line {line_no}: out-of-range mm:ss:ff timestamp '{token}'"
        )));
    }
    Ok(Time::new(mm, ss, ff))
}

fn is_valid_track_type(token: &str) -> bool {
    matches!(
        token.to_ascii_uppercase().as_str(),
        "AUDIO"
            | "CDG"
            | "MODE1/2048"
            | "MODE1/2352"
            | "MODE2/2336"
            | "MODE2/2352"
            | "CDI/2336"
            | "CDI/2352"
    )
}

fn is_valid_file_type(token: &str) -> bool {
    matches!(
        token.to_ascii_uppercase().as_str(),
        "BINARY" | "MOTOROLA" | "AIFF" | "WAVE" | "MP3"
    )
}

fn is_valid_flag(token: &str) -> bool {
    matches!(
        token.to_ascii_uppercase().as_str(),
        "DCP" | "4CH" | "PRE" | "SCMS" | "DATA"
    )
}

fn is_valid_isrc(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() == 12
        && bytes[0].is_ascii_alphabetic()
        && bytes[1].is_ascii_alphabetic()
        && bytes[2..].iter().all(|b| b.is_ascii_alphanumeric())
}

fn has_iso2022_jp_escape(bytes: &[u8]) -> bool {
    bytes
        .windows(3)
        .any(|w| w == [0x1B, 0x24, 0x42] || w == [0x1B, 0x24, 0x40])
}

fn has_sjis_japanese_bytes(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if (0x81..=0x9F).contains(&b) || (0xE0..=0xEF).contains(&b) {
            if i + 1 < bytes.len() {
                let b2 = bytes[i + 1];
                if (0x40..=0x7E).contains(&b2) || (0x80..=0xFC).contains(&b2) {
                    if matches!(b, 0x81..=0x84 | 0x88..=0x9F | 0xE0..=0xEA) {
                        return true;
                    }
                    i += 2;
                    continue;
                }
            }
        } else if (0xA1..=0xDF).contains(&b)
            && i + 1 < bytes.len()
            && (0xA1..=0xDF).contains(&bytes[i + 1])
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Decode external CUE bytes in pure Rust:
/// 1. UTF-8 BOM, UTF-16 LE / BE with BOM
/// 2. Strict UTF-8 (stripping leading U+FEFF if present)
/// 3. ISO-2022-JP when `ESC $ B` (`0x1B 0x24 0x42`) or `ESC $ @` (`0x1B 0x24 0x40`) is present
/// 4. Shift-JIS (when valid without replacement errors and containing Japanese kana/kanji
///    or half-width katakana byte ranges), else EUC-JP (when valid without replacement errors)
/// 5. Windows-1252 single-byte fallback.
pub fn decode_cue_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(rest) {
            return s.to_string();
        }
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if rest.len() % 2 == 0 {
            let units = rest
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]));
            let decoded: String = char::decode_utf16(units)
                .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect();
            return decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded).to_string();
        }
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        if rest.len() % 2 == 0 {
            let units = rest
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]));
            let decoded: String = char::decode_utf16(units)
                .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect();
            return decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded).to_string();
        }
    }
    if has_iso2022_jp_escape(bytes) {
        let (decoded, _had_errors) = encoding_rs::ISO_2022_JP.decode_without_bom_handling(bytes);
        return decoded.into_owned();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.strip_prefix('\u{FEFF}').unwrap_or(s).to_string();
    }
    if has_sjis_japanese_bytes(bytes) {
        let (decoded, had_errors) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(bytes);
        if !had_errors {
            return decoded.into_owned();
        }
    }
    {
        let (decoded, had_errors) = encoding_rs::EUC_JP.decode_without_bom_handling(bytes);
        if !had_errors {
            return decoded.into_owned();
        }
    }
    let (decoded, _had_errors) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(bytes);
    decoded.into_owned()
}

fn path_stem_without_ext(path: &Path) -> PathBuf {
    match (path.parent(), path.file_stem()) {
        (Some(parent), Some(stem)) => parent.join(stem),
        (None, Some(stem)) => PathBuf::from(stem),
        _ => path.to_path_buf(),
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Find an accompanying external CUE file in the exact search order of
/// `AlbumInfo._find_accompanying_cue_file`:
/// `<path>.cue`, `<path>.CUE`, `<stem>.cue`, `<stem>.CUE`.
pub fn find_accompanying_cue(source_path: &Path) -> Option<PathBuf> {
    let stem = path_stem_without_ext(source_path);
    for base in [source_path, stem.as_path()] {
        for ext in CUE_FILE_EXTS {
            let candidate = append_suffix(base, ext);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Read and parse an accompanying external CUE file, if one exists.
pub fn load_external_cue(source_path: &Path) -> Result<Option<CueSheet>, CueError> {
    let Some(cue_path) = find_accompanying_cue(source_path) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    File::open(&cue_path)
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .map_err(|e| CueError::new(format!("failed to read '{}': {e}", cue_path.display())))?;
    let text = decode_cue_bytes(&bytes);
    CueSheet::parse(&text).map(Some)
}

/// Compile an `ignore_tags` regex anchored at the start of the tag key,
/// matching Python `re.compile(pattern).match(tag_key)`.
pub fn compile_ignore_tags_regex(pattern: &str) -> Result<Regex, regex::Error> {
    Regex::new(&format!(r"\A(?:{pattern})"))
}

fn is_ignored_tag(key_upper: &str, ignore_tags: &Regex) -> bool {
    key_upper == "CUESHEET" || ignore_tags.is_match(key_upper)
}

/// Merge album Vorbis comments, CUE album tags, and CUE track tags matching
/// `AlbumInfo._album_tags` and `AlbumInfo.track_tags`.
pub fn merge_track_tags(
    album_comments: &[(String, String)],
    cue: Option<&CueSheet>,
    track_num: u32,
    ignore_tags: &Regex,
) -> Result<BTreeMap<String, Vec<String>>, CueError> {
    let mut tags: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (raw_key, value) in album_comments {
        let key = raw_key.to_ascii_uppercase();
        if is_ignored_tag(&key, ignore_tags) || key.starts_with("REPLAYGAIN_TRACK_") {
            continue;
        }
        tags.entry(key).or_default().push(value.clone());
    }

    // Album fallbacks when ALBUMARTIST / ALBUM are absent from album tags.
    if !tags.contains_key("ALBUMARTIST") {
        if let Some(artist) = tags.get("ARTIST").cloned() {
            tags.insert("ALBUMARTIST".to_string(), artist);
        }
    }
    if !tags.contains_key("ALBUM") {
        if let Some(title) = tags.get("TITLE").cloned() {
            tags.insert("ALBUM".to_string(), title);
        }
    }

    // Fill missing album-level tags from CUE.
    if let Some(cue_sheet) = cue {
        for (key, values) in cue_sheet.tags() {
            tags.entry(key).or_insert(values);
        }
    }

    let cue_sheet = cue.ok_or_else(|| CueError::new(format!("track {track_num} not found")))?;
    let track = cue_sheet
        .track(track_num)
        .ok_or_else(|| CueError::new(format!("track {track_num} not found")))?;

    for (key, values) in track.tags() {
        tags.insert(key, values);
    }

    if !tags.contains_key("TRACKTOTAL") {
        tags.insert(
            "TRACKTOTAL".to_string(),
            vec![cue_sheet.tracks.len().to_string()],
        );
    }

    tags.retain(|key, _| !is_ignored_tag(key, ignore_tags));
    Ok(tags)
}

/// Platform-normalized stat fields used in `FreshnessSignature`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileStatSignature {
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

impl FileStatSignature {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                size: meta.size(),
                dev: meta.dev(),
                ino: meta.ino(),
                mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
                ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
            }
        }
        #[cfg(not(unix))]
        {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX))
                .unwrap_or(0);
            let ctime_ns = meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX))
                .unwrap_or(0);
            Self {
                size: meta.len(),
                dev: 0,
                ino: 0,
                mtime_ns,
                ctime_ns,
            }
        }
    }
}

/// Deterministic freshness signature covering the album file and every
/// potential CUE/artwork sidecar (present or absent).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FreshnessSignature {
    pub entries: Vec<(PathBuf, Option<FileStatSignature>)>,
}

impl FreshnessSignature {
    /// Compute a deterministic SHA-256 hex digest over all candidate paths and stats.
    pub fn digest_hex(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(&(self.entries.len() as u64).to_le_bytes());
        for (path, stat) in &self.entries {
            let path_bytes = path.to_string_lossy();
            hasher.update(&(path_bytes.len() as u64).to_le_bytes());
            hasher.update(path_bytes.as_bytes());
            match stat {
                None => hasher.update(&[0u8]),
                Some(s) => {
                    hasher.update(&[1u8]);
                    hasher.update(&s.size.to_le_bytes());
                    hasher.update(&s.dev.to_le_bytes());
                    hasher.update(&s.ino.to_le_bytes());
                    hasher.update(&s.mtime_ns.to_le_bytes());
                    hasher.update(&s.ctime_ns.to_le_bytes());
                }
            }
        }
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

/// Stat `source_path` along with `.cue`/`.CUE` (both `<path>` and `<stem>`),
/// `<stem>.jpg`, and `folder.jpg` in the parent directory.
pub fn freshness_signature(source_path: &Path) -> io::Result<FreshnessSignature> {
    let abs = if source_path.is_absolute() {
        source_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(source_path)
    };
    let stem = path_stem_without_ext(&abs);
    let folder_jpg = abs
        .parent()
        .map(|p| p.join("folder.jpg"))
        .unwrap_or_else(|| PathBuf::from("folder.jpg"));

    let mut candidates = Vec::with_capacity(7);
    candidates.push(abs.clone());
    for base in [&abs, &stem] {
        for ext in CUE_FILE_EXTS {
            candidates.push(append_suffix(base, ext));
        }
    }
    candidates.push(append_suffix(&stem, ".jpg"));
    candidates.push(folder_jpg);

    let mut seen = HashSet::new();
    let mut entries = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let dedup_key = if cfg!(windows) {
            PathBuf::from(candidate.to_string_lossy().to_ascii_lowercase())
        } else {
            candidate.clone()
        };
        if !seen.insert(dedup_key) {
            continue;
        }
        match fs::metadata(&candidate) {
            Ok(meta) => entries.push((candidate, Some(FileStatSignature::from_metadata(&meta)))),
            Err(err) if err.kind() == io::ErrorKind::NotFound && candidate != abs => {
                entries.push((candidate, None));
            }
            Err(err) => return Err(err),
        }
    }

    Ok(FreshnessSignature { entries })
}

// Compact pure-Rust SHA-256 so FreshnessSignature can emit a 64-char hex digest
// without adding extra crates to Cargo.toml.
struct Sha256 {
    state: [u32; 8],
    len_bits: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            len_bits: 0,
            buf: [0; 64],
            buf_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self.len_bits.wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let len_bits = self.len_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&len_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let delta = [a, b, c, d, e, f, g, h];
        for (s, x) in self.state.iter_mut().zip(delta) {
            *s = s.wrapping_add(x);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const SAMPLE_CUE: &str = r#"PERFORMER "Album performer"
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
"#;

    #[test]
    fn parses_disc_and_track_metadata_including_semicolon_and_repeated_performers() {
        let cue = r#"REM DISCID A10A2E0D
PERFORMER "Zaz"
TITLE "Paris"
CATALOG 5054196339524
REM DATE 2014
REM DISCNUMBER 1
REM TOTALDISCS 1
REM COMMENT "CUERipper v2.1.4 Copyright (C) 2008-12 Grigory Chudov"
FILE "Zaz - Paris.flac" WAVE
  TRACK 01 AUDIO
    PERFORMER Zaz
    PERFORMER Zazo
    TITLE "Paris sera toujours Paris"
    ISRC FR2PY1403200
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PERFORMER "Zaz; Zazo"
    TITLE "Sous le ciel de Paris"
    ISRC FR2PY1403250
    INDEX 01 02:58:68
"#;
        let parsed = CueSheet::parse_with_duration_secs(cue, 240.0).unwrap();
        assert_eq!(parsed.album.as_deref(), Some("Paris"));
        assert_eq!(parsed.albumartists, Some(vec!["Zaz".into()]));
        assert_eq!(parsed.catalog.as_deref(), Some("5054196339524"));
        assert_eq!(parsed.discid.as_deref(), Some("A10A2E0D"));
        assert_eq!(parsed.year.as_deref(), Some("2014"));
        assert_eq!(parsed.discnumber.as_deref(), Some("1"));
        assert_eq!(parsed.totaldiscs.as_deref(), Some("1"));
        assert_eq!(parsed.tracks.len(), 2);
        assert_eq!(
            parsed.tracks[0].artists,
            Some(vec!["Zaz".into(), "Zazo".into()])
        );
        assert_eq!(
            parsed.tracks[1].artists,
            Some(vec!["Zaz".into(), "Zazo".into()])
        );
        assert_eq!(parsed.tracks[0].end, Some(Time::new(2, 58, 68)));
        assert_eq!(parsed.tracks[1].start, Some(Time::new(2, 58, 68)));
        assert_eq!(parsed.tracks[1].end, Some(Time::new(4, 0, 0)));
    }

    #[test]
    fn decodes_utf8_bom_utf16_and_windows_1252() {
        let with_bom = "\u{FEFF}TITLE \"シンデレラNo.1\"\n".as_bytes();
        assert_eq!(decode_cue_bytes(with_bom), "TITLE \"シンデレラNo.1\"\n");

        // Windows-1252 bytes: 0xE9 = é, 0x80 = €, 0x97 = —
        let cp1252 = b"TITLE \"Caf\xe9 \x80 \x97\"\n";
        assert_eq!(decode_cue_bytes(cp1252), "TITLE \"Café € —\"\n");

        // UTF-16 LE with BOM
        let mut utf16 = vec![0xFFu8, 0xFE];
        for unit in "TITLE \"日本語\"".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_cue_bytes(&utf16), "TITLE \"日本語\"");
    }

    #[test]
    fn decodes_japanese_shift_jis_euc_jp_iso_2022_jp_utf8_and_utf16le_cue_sheets() {
        let cue_text = concat!(
            "PERFORMER \"坂本龍一; 久石譲\"\n",
            "TITLE \"東京の夜とひらがなカタカナ漢字\"\n",
            "FILE \"album.flac\" WAVE\n",
            "  TRACK 01 AUDIO\n",
            "    TITLE \"さくら、ひらひら・シンデレラ\"\n",
            "    PERFORMER \"宇多田ヒカル\"\n",
            "    INDEX 01 00:00:00\n",
            "  TRACK 02 AUDIO\n",
            "    TITLE \"風の通り道（オーケストラ版）\"\n",
            "    PERFORMER \"東京交響楽団\"\n",
            "    INDEX 01 03:45:12\n",
        );

        let assert_roundtrip = |bytes: &[u8], label: &str| {
            let decoded = decode_cue_bytes(bytes);
            assert_eq!(decoded, cue_text, "{label} decoded text mismatch");
            let parsed = CueSheet::parse(&decoded).expect(label);
            assert_eq!(
                parsed.album.as_deref(),
                Some("東京の夜とひらがなカタカナ漢字"),
                "{label} album"
            );
            assert_eq!(
                parsed.albumartists.as_deref(),
                Some(&["坂本龍一".to_string(), "久石譲".to_string()][..]),
                "{label} albumartists"
            );
            assert_eq!(
                parsed.tracks[0].title.as_deref(),
                Some("さくら、ひらひら・シンデレラ"),
                "{label} track 1 title"
            );
            assert_eq!(
                parsed.tracks[0].artists.as_deref(),
                Some(&["宇多田ヒカル".to_string()][..]),
                "{label} track 1 artists"
            );
            assert_eq!(
                parsed.tracks[1].title.as_deref(),
                Some("風の通り道（オーケストラ版）"),
                "{label} track 2 title"
            );
            assert_eq!(
                parsed.tracks[1].artists.as_deref(),
                Some(&["東京交響楽団".to_string()][..]),
                "{label} track 2 artists"
            );
        };

        // 1. Shift-JIS
        let (sjis_bytes, _, sjis_unmappable) = encoding_rs::SHIFT_JIS.encode(cue_text);
        assert!(!sjis_unmappable);
        assert_roundtrip(&sjis_bytes, "Shift-JIS");

        // 2. EUC-JP
        let (euc_bytes, _, euc_unmappable) = encoding_rs::EUC_JP.encode(cue_text);
        assert!(!euc_unmappable);
        assert_roundtrip(&euc_bytes, "EUC-JP");

        // 3. ISO-2022-JP (ESC $ B and ESC $ @)
        let (iso_bytes, _, iso_unmappable) = encoding_rs::ISO_2022_JP.encode(cue_text);
        assert!(!iso_unmappable);
        assert_roundtrip(&iso_bytes, "ISO-2022-JP (ESC $ B)");

        let mut iso_1978_bytes = iso_bytes.to_vec();
        for i in 0..iso_1978_bytes.len().saturating_sub(2) {
            if &iso_1978_bytes[i..i + 3] == [0x1B, 0x24, 0x42] {
                iso_1978_bytes[i + 2] = 0x40;
            }
        }
        assert_roundtrip(&iso_1978_bytes, "ISO-2022-JP (ESC $ @)");

        // 4. UTF-8 (with and without BOM)
        assert_roundtrip(cue_text.as_bytes(), "UTF-8");
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(cue_text.as_bytes());
        assert_roundtrip(&utf8_bom, "UTF-8 BOM");

        // 5. UTF-16 LE with BOM
        let mut utf16_le = vec![0xFFu8, 0xFE];
        for unit in cue_text.encode_utf16() {
            utf16_le.extend_from_slice(&unit.to_le_bytes());
        }
        assert_roundtrip(&utf16_le, "UTF-16LE");
    }

    #[test]
    fn exact_sample_boundaries_floor_with_u128_and_end_at_total_samples() {
        let cue = CueSheet::parse(SAMPLE_CUE).unwrap();
        for rate in [8000u64, 22050, 32000, 44100, 48000, 96000] {
            let total = rate * 2 + 137;
            let bounds = cue.sample_boundaries(rate, total).unwrap();
            let b0 = 0;
            let b1 = (1 * rate) / 75;
            let b2 = (4 * rate) / 75;
            let b3 = (76 * rate) / 75;
            assert_eq!(bounds, vec![(b0, b1), (b1, b2), (b2, b3), (b3, total)]);
        }
        assert_eq!(
            Time::new(1, 2, 3).samples(32000).unwrap(),
            (62 * 75 + 3) * 32000 / 75
        );
        // Large u64 values do not overflow u128 intermediate multiplication.
        assert_eq!(
            Time::from_frames(u64::MAX - 1).samples(75).unwrap(),
            u64::MAX - 1
        );
    }

    #[test]
    fn tag_merge_preserves_multiline_unicode_fallbacks_and_overrides() {
        let cue = CueSheet::parse(SAMPLE_CUE).unwrap();
        let ignore = compile_ignore_tags_regex(DEFAULT_IGNORE_TAGS).unwrap();
        let comments = vec![
            ("CUESHEET".into(), SAMPLE_CUE.into()),
            ("TITLE".into(), "Whole album".into()),
            ("ARTIST".into(), " Source artist ".into()),
            ("ARTIST".into(), "別の演奏者".into()),
            ("COMMENT".into(), " First line\n second line\r\n".into()),
            ("COMMENT".into(), String::new()),
            ("CUSTOM".into(), "  Unicode café 日本語  ".into()),
            ("CUE_TRACK01_TITLE".into(), "stale track".into()),
            ("TRACKNUMBER".into(), "99".into()),
        ];

        let t10 = merge_track_tags(&comments, Some(&cue), 10, &ignore).unwrap();
        assert_eq!(
            t10.get("COMMENT").unwrap(),
            &vec![" First line\n second line\r\n".to_string(), String::new()]
        );
        assert_eq!(
            t10.get("CUSTOM").unwrap(),
            &vec!["  Unicode café 日本語  ".to_string()]
        );
        assert_eq!(
            t10.get("ALBUMARTIST").unwrap(),
            &vec![" Source artist ".to_string(), "別の演奏者".to_string()]
        );
        assert_eq!(t10.get("ALBUM").unwrap(), &vec!["Whole album".to_string()]);
        assert_eq!(
            t10.get("ARTIST").unwrap(),
            &vec!["First artist".to_string(), "Second artist".to_string()]
        );
        assert_eq!(t10.get("TITLE").unwrap(), &vec!["First 日本語".to_string()]);
        assert_eq!(t10.get("TRACKNUMBER").unwrap(), &vec!["10".to_string()]);
        assert_eq!(t10.get("ISRC").unwrap(), &vec!["USABC2600001".to_string()]);
        assert_eq!(t10.get("TRACKTOTAL").unwrap(), &vec!["4".to_string()]);
        assert!(!t10.contains_key("COMPOSER"));
        assert!(!t10.contains_key("CUESHEET"));
        assert!(!t10.contains_key("CUE_TRACK01_TITLE"));

        let t20 = merge_track_tags(&comments, Some(&cue), 20, &ignore).unwrap();
        assert_eq!(
            t20.get("ARTIST").unwrap(),
            &vec![" Source artist ".to_string(), "別の演奏者".to_string()]
        );
        let t30 = merge_track_tags(&comments, Some(&cue), 30, &ignore).unwrap();
        assert_eq!(
            t30.get("COMPOSER").unwrap(),
            &vec!["Actual writer".to_string()]
        );
    }

    #[test]
    fn cue_album_tags_fill_when_vorbis_album_tags_absent() {
        let cue = CueSheet::parse(SAMPLE_CUE).unwrap();
        let ignore = compile_ignore_tags_regex(DEFAULT_IGNORE_TAGS).unwrap();
        let t20 = merge_track_tags(&[], Some(&cue), 20, &ignore).unwrap();
        assert_eq!(
            t20.get("ALBUMARTIST").unwrap(),
            &vec!["Album performer".to_string()]
        );
        assert_eq!(t20.get("ALBUM").unwrap(), &vec!["Album title".to_string()]);
        assert_eq!(t20.get("TITLE").unwrap(), &vec!["Second".to_string()]);
        assert!(!t20.contains_key("ARTIST"));
        assert!(!t20.contains_key("COMPOSER"));
    }

    #[test]
    fn user_ignore_applies_after_cue_overrides_and_fallbacks() {
        let cue = CueSheet::parse(SAMPLE_CUE).unwrap();
        let comments = vec![
            ("CUESHEET".into(), SAMPLE_CUE.into()),
            ("TITLE".into(), "Whole album".into()),
            ("ARTIST".into(), "Source artist".into()),
            ("COMMENT".into(), "notes".into()),
            ("CUSTOM".into(), "keep".into()),
        ];

        let ignore =
            compile_ignore_tags_regex("COMMENT|ARTIST|TITLE|COMPOSER|TRACKNUMBER").unwrap();
        for num in [10, 30] {
            let tags = merge_track_tags(&comments, Some(&cue), num, &ignore).unwrap();
            for dropped in ["COMMENT", "ARTIST", "TITLE", "COMPOSER", "TRACKNUMBER"] {
                assert!(!tags.contains_key(dropped), "{dropped} should be ignored");
            }
            // Anchored match must NOT drop ALBUMARTIST when ignoring ARTIST.
            assert!(tags.contains_key("ALBUMARTIST"));
            assert!(tags.contains_key("CUSTOM"));
        }

        let empty_ignore = compile_ignore_tags_regex("^$").unwrap();
        let tags = merge_track_tags(&comments, Some(&cue), 10, &empty_ignore).unwrap();
        assert!(!tags.contains_key("CUESHEET"));
    }

    #[test]
    fn freshness_signature_detects_sidecar_creation_modification_and_deletion() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("trackfs-cue-sig-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let flac = dir.join("album.flac");
        fs::write(&flac, b"audio-bytes").unwrap();
        let sig0 = freshness_signature(&flac).unwrap();
        assert_eq!(sig0, freshness_signature(&flac).unwrap());
        assert_eq!(sig0.digest_hex().len(), 64);

        for sidecar in [
            dir.join("album.cue"),
            dir.join("album.flac.CUE"),
            dir.join("album.jpg"),
            dir.join("folder.jpg"),
        ] {
            let before = freshness_signature(&flac).unwrap();
            fs::write(&sidecar, b"sidecar-v1").unwrap();
            let created = freshness_signature(&flac).unwrap();
            assert_ne!(before, created, "creating {}", sidecar.display());
            assert_ne!(before.digest_hex(), created.digest_hex());

            fs::write(&sidecar, b"sidecar-v2-longer").unwrap();
            let modified = freshness_signature(&flac).unwrap();
            assert_ne!(created, modified, "modifying {}", sidecar.display());

            fs::remove_file(&sidecar).unwrap();
            let removed = freshness_signature(&flac).unwrap();
            assert_ne!(modified, removed, "removing {}", sidecar.display());
        }
    }

    #[test]
    fn external_cue_discovery_and_error_cases() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("trackfs-cue-ext-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let flac = dir.join("album.flac");
        fs::write(&flac, b"audio").unwrap();
        assert!(load_external_cue(&flac).unwrap().is_none());

        // <stem>.cue is discovered and Windows-1252 title is decoded cleanly.
        let stem_cue = dir.join("album.cue");
        let mut bytes = b"TITLE \"Caf\xe9\"\nFILE \"album.flac\" WAVE\nTRACK 01 AUDIO\nTITLE \"Track 1\"\nINDEX 01 00:00:00\n".to_vec();
        fs::write(&stem_cue, &bytes).unwrap();
        let loaded = load_external_cue(&flac).unwrap().unwrap();
        assert_eq!(loaded.album.as_deref(), Some("Café"));

        // <path>.cue takes priority over <stem>.cue.
        let path_cue = dir.join("album.flac.cue");
        bytes = b"\xEF\xBB\xBFTITLE \"Override \xE6\x97\xA5\xE6\x9C\xAC\xE8\xAA\x9E\"\nFILE \"album.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n".to_vec();
        fs::write(&path_cue, &bytes).unwrap();
        assert_eq!(find_accompanying_cue(&flac).as_deref(), Some(path_cue.as_path()));
        let loaded_override = load_external_cue(&flac).unwrap().unwrap();
        assert_eq!(loaded_override.album.as_deref(), Some("Override 日本語"));

        // Boundary validation rejects empty, non-monotonic, and out-of-range starts.
        let bad_cue = CueSheet::parse("TRACK 01 AUDIO\nINDEX 01 00:02:00\n").unwrap();
        assert!(bad_cue.sample_boundaries(44100, 44100).is_err());
        let non_mono = CueSheet::parse(
            "TRACK 01 AUDIO\nINDEX 01 00:01:00\nTRACK 02 AUDIO\nINDEX 01 00:01:00\n",
        )
        .unwrap();
        assert!(non_mono.sample_boundaries(44100, 88200).is_err());
        let missing_idx = CueSheet::parse("TRACK 01 AUDIO\nTITLE \"No Index\"\n").unwrap();
        assert!(missing_idx.sample_boundaries(44100, 44100).is_err());
    }

    #[test]
    fn decodes_half_width_katakana_shift_jis_and_preserves_french_windows_1252() {
        let half_width_cue = concat!(
            "TITLE \"ｶﾀｶﾅ\"\n",
            "FILE \"album.flac\" WAVE\n",
            "  TRACK 01 AUDIO\n",
            "    TITLE \"ﾃｽﾄﾄﾗｯｸ\"\n",
            "    INDEX 01 00:00:00\n",
        );
        let (sjis_bytes, _, sjis_unmappable) = encoding_rs::SHIFT_JIS.encode(half_width_cue);
        assert!(!sjis_unmappable);
        let decoded_sjis = decode_cue_bytes(&sjis_bytes);
        assert_eq!(decoded_sjis, half_width_cue);
        let parsed_sjis = CueSheet::parse(&decoded_sjis).unwrap();
        assert_eq!(parsed_sjis.album.as_deref(), Some("ｶﾀｶﾅ"));
        assert_eq!(parsed_sjis.tracks[0].title.as_deref(), Some("ﾃｽﾄﾄﾗｯｸ"));

        let french_cp1252 = b"TITLE \"caf\xe9\"\nFILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Th\xe9 \xe0 la menthe\"\n    INDEX 01 00:00:00\n";
        let decoded_cp1252 = decode_cue_bytes(french_cp1252);
        assert_eq!(
            decoded_cp1252,
            "TITLE \"café\"\nFILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Thé à la menthe\"\n    INDEX 01 00:00:00\n"
        );
        let parsed_cp1252 = CueSheet::parse(&decoded_cp1252).unwrap();
        assert_eq!(parsed_cp1252.album.as_deref(), Some("café"));
        assert_eq!(
            parsed_cp1252.tracks[0].title.as_deref(),
            Some("Thé à la menthe")
        );
    }

    #[test]
    fn merge_track_tags_excludes_album_replaygain_track_tags_unless_on_track() {
        let cue_text = concat!(
            "TITLE \"Album\"\n",
            "FILE \"album.flac\" WAVE\n",
            "  TRACK 01 AUDIO\n",
            "    TITLE \"Track One\"\n",
            "    INDEX 01 00:00:00\n",
            "  TRACK 02 AUDIO\n",
            "    TITLE \"Track Two\"\n",
            "    REM REPLAYGAIN_TRACK_GAIN -4.20 dB\n",
            "    REM REPLAYGAIN_TRACK_PEAK 0.912345\n",
            "    INDEX 01 03:00:00\n",
        );
        let cue = CueSheet::parse(cue_text).unwrap();
        let ignore = compile_ignore_tags_regex(DEFAULT_IGNORE_TAGS).unwrap();
        let comments = vec![
            ("REPLAYGAIN_ALBUM_GAIN".into(), "-7.50 dB".into()),
            ("REPLAYGAIN_ALBUM_PEAK".into(), "0.988888".into()),
            ("REPLAYGAIN_TRACK_GAIN".into(), "-7.50 dB".into()),
            ("REPLAYGAIN_TRACK_PEAK".into(), "0.988888".into()),
        ];

        let t1 = merge_track_tags(&comments, Some(&cue), 1, &ignore).unwrap();
        assert_eq!(
            t1.get("REPLAYGAIN_ALBUM_GAIN").unwrap(),
            &vec!["-7.50 dB".to_string()]
        );
        assert_eq!(
            t1.get("REPLAYGAIN_ALBUM_PEAK").unwrap(),
            &vec!["0.988888".to_string()]
        );
        assert!(!t1.contains_key("REPLAYGAIN_TRACK_GAIN"));
        assert!(!t1.contains_key("REPLAYGAIN_TRACK_PEAK"));

        let t2 = merge_track_tags(&comments, Some(&cue), 2, &ignore).unwrap();
        assert_eq!(
            t2.get("REPLAYGAIN_ALBUM_GAIN").unwrap(),
            &vec!["-7.50 dB".to_string()]
        );
        assert_eq!(
            t2.get("REPLAYGAIN_TRACK_GAIN").unwrap(),
            &vec!["-4.20 dB".to_string()]
        );
        assert_eq!(
            t2.get("REPLAYGAIN_TRACK_PEAK").unwrap(),
            &vec!["0.912345".to_string()]
        );
    }
}
