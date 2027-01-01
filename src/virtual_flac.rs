//! Pure-Rust FLAC metadata reader/writer and zero-copy on-demand `VirtualFlacPlan`.
//!
//! `VirtualFlacPlan` constructs a virtual byte layout for a track range `[start_sample, end_sample)`
//! from a fixed-block 16/24-bit mono/stereo FLAC file without creating any temporary files and
//! without copying interior compressed audio payloads into memory.
//!
//! Virtual byte layout:
//! - `[0 .. prefix.len())`: `fLaC` + `STREAMINFO` + `VORBIS_COMMENT` + `PICTURE` blocks, plus an
//!   optional decoded/re-encoded verbatim `head_frame` when `start_sample` is not frame-aligned
//!   (or when the cut lies within a single partial frame).
//! - `[prefix.len() .. tail_offset)`: zero or more `InteriorFrame` entries, each consisting of a
//!   small in-memory variable-block header, a direct file slice reference `(source_payload_offset,
//!   payload_len)` served on demand from the source `File`, and a precomputed 2-byte CRC16.
//! - `[tail_offset .. total_len)`: an optional decoded/re-encoded verbatim `tail_frame` when
//!   `end_sample` cuts inside the final frame.

use crate::splice::decode;
use crate::splice::format::{self, Frame, Stream, MAX_METADATA};
use crate::splice::{invalid, io as splice_io, locate, Failure};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const VENDOR_STRING: &str = "trackfs-plan";
const MAX_METADATA_BLOCK_LEN: usize = 0x00ff_ffff;
const PICTURE_TYPE_FRONT_COVER: u32 = 3;

/// Parsed metadata from a source FLAC file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacSourceMeta {
    pub rate: u32,
    pub channels: u8,
    pub depth: u8,
    pub total_samples: u64,
    pub min_block: u16,
    pub max_block: u16,
    pub audio_offset: u64,
    pub file_len: u64,
    pub vendor: String,
    pub comments: Vec<(String, String)>,
    pub cuesheet_tag: Option<String>,
    pub pictures: Vec<Vec<u8>>,
}

impl FlacSourceMeta {
    /// Read FLAC metadata (`STREAMINFO`, `VORBIS_COMMENT`, and raw `PICTURE` blocks) from `path`.
    pub fn read_path(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|error| format!("open FLAC {}: {error}", path.display()))?;
        let file_len = file
            .metadata()
            .map_err(|error| format!("stat FLAC {}: {error}", path.display()))?
            .len();
        let mut reader = BufReader::new(file);
        Self::read_from(&mut reader, file_len)
    }

    /// Read FLAC metadata from a seekable reader with known total `file_len`.
    pub fn read_from<R: Read + Seek>(reader: &mut R, file_len: u64) -> Result<Self, String> {
        let mut magic = [0u8; 4];
        reader
            .read_exact(&mut magic)
            .map_err(|error| format!("read FLAC magic: {error}"))?;
        if &magic != b"fLaC" {
            return Err("not a FLAC stream (missing fLaC signature)".into());
        }

        let mut header = [0u8; 4];
        reader
            .read_exact(&mut header)
            .map_err(|error| format!("read STREAMINFO header: {error}"))?;
        if (header[0] & 0x7f) != 0 || header[1..] != [0, 0, 34] {
            return Err("FLAC must begin with a 34-byte STREAMINFO block".into());
        }

        let mut info = [0u8; 34];
        reader
            .read_exact(&mut info)
            .map_err(|error| format!("read STREAMINFO payload: {error}"))?;

        let min_block = u16::from_be_bytes([info[0], info[1]]);
        let max_block = u16::from_be_bytes([info[2], info[3]]);
        let min_frame = u32::from_be_bytes([0, info[4], info[5], info[6]]);
        let max_frame = u32::from_be_bytes([0, info[7], info[8], info[9]]);
        let packed = u64::from_be_bytes(
            info[10..18]
                .try_into()
                .map_err(|_| "invalid STREAMINFO packed field")?,
        );
        let rate = (packed >> 44) as u32;
        let channels = ((packed >> 41) & 7) as u8 + 1;
        let depth = ((packed >> 36) & 31) as u8 + 1;
        let total_samples = packed & ((1u64 << 36) - 1);

        if min_block < 16
            || max_block < min_block
            || rate == 0
            || rate > 655_350
            || depth < 4
            || (min_frame != 0 && max_frame != 0 && min_frame > max_frame)
        {
            return Err("invalid FLAC STREAMINFO limits".into());
        }

        let mut vendor = String::new();
        let mut comments = Vec::new();
        let mut cuesheet_tag = None;
        let mut pictures = Vec::new();
        let mut seen_vorbis_comment = false;

        while (header[0] & 0x80) == 0 {
            reader
                .read_exact(&mut header)
                .map_err(|error| format!("read FLAC metadata block header: {error}"))?;
            let kind = header[0] & 0x7f;
            let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as u64;
            let position = reader
                .stream_position()
                .map_err(|error| format!("FLAC metadata position: {error}"))?;
            let next = position
                .checked_add(length)
                .ok_or_else(|| "FLAC metadata block size overflow".to_owned())?;
            if next > file_len {
                return Err("truncated FLAC metadata block".into());
            }
            if next > MAX_METADATA {
                return Err("FLAC metadata exceeds maximum supported size".into());
            }
            if kind == 0 || kind == 127 {
                return Err("duplicate STREAMINFO or invalid metadata block type".into());
            }

            match kind {
                4 => {
                    if seen_vorbis_comment {
                        return Err("duplicate VORBIS_COMMENT metadata block".into());
                    }
                    seen_vorbis_comment = true;
                    let mut payload = vec![0u8; length as usize];
                    reader
                        .read_exact(&mut payload)
                        .map_err(|error| format!("read VORBIS_COMMENT payload: {error}"))?;
                    let (parsed_vendor, parsed_comments, parsed_cuesheet) =
                        parse_vorbis_comment(&payload)?;
                    vendor = parsed_vendor;
                    comments = parsed_comments;
                    cuesheet_tag = parsed_cuesheet;
                }
                6 => {
                    let mut payload = vec![0u8; length as usize];
                    reader
                        .read_exact(&mut payload)
                        .map_err(|error| format!("read PICTURE payload: {error}"))?;
                    pictures.push(payload);
                }
                _ => {
                    reader
                        .seek(SeekFrom::Start(next))
                        .map_err(|error| format!("skip FLAC metadata block: {error}"))?;
                }
            }
        }

        let audio_offset = reader
            .stream_position()
            .map_err(|error| format!("FLAC audio offset: {error}"))?;

        Ok(Self {
            rate,
            channels,
            depth,
            total_samples,
            min_block,
            max_block,
            audio_offset,
            file_len,
            vendor,
            comments,
            cuesheet_tag,
            pictures,
        })
    }

    /// Return the embedded `CUESHEET` Vorbis comment value if present.
    pub fn cuesheet(&self) -> Option<&str> {
        self.cuesheet_tag.as_deref()
    }
}

fn parse_vorbis_comment(
    payload: &[u8],
) -> Result<(String, Vec<(String, String)>, Option<String>), String> {
    let mut pos = 0usize;
    let vendor_len = read_u32_le(payload, &mut pos, "VORBIS_COMMENT vendor length")? as usize;
    let vendor_bytes = read_slice(payload, &mut pos, vendor_len, "VORBIS_COMMENT vendor string")?;
    let vendor = String::from_utf8(vendor_bytes.to_vec())
        .map_err(|_| "VORBIS_COMMENT vendor string is not valid UTF-8".to_owned())?;

    let count = read_u32_le(payload, &mut pos, "VORBIS_COMMENT comment count")? as usize;
    let remaining = payload.len().saturating_sub(pos);
    if count
        .checked_mul(4)
        .map_or(true, |min_bytes| min_bytes > remaining)
    {
        return Err("VORBIS_COMMENT comment count exceeds block length".into());
    }

    let mut comments = Vec::with_capacity(count);
    let mut cuesheet_tag = None;
    for _ in 0..count {
        let len = read_u32_le(payload, &mut pos, "VORBIS_COMMENT entry length")? as usize;
        let entry_bytes = read_slice(payload, &mut pos, len, "VORBIS_COMMENT entry")?;
        let entry = std::str::from_utf8(entry_bytes)
            .map_err(|_| "VORBIS_COMMENT entry is not valid UTF-8".to_owned())?;
        let Some((key, value)) = entry.split_once('=') else {
            return Err("VORBIS_COMMENT entry missing '=' separator".into());
        };
        if key.is_empty() {
            return Err("VORBIS_COMMENT entry has empty field name".into());
        }
        if cuesheet_tag.is_none() && key.eq_ignore_ascii_case("CUESHEET") {
            cuesheet_tag = Some(value.to_owned());
        }
        comments.push((key.to_owned(), value.to_owned()));
    }
    if pos != payload.len() {
        return Err("trailing bytes in VORBIS_COMMENT block".into());
    }
    Ok((vendor, comments, cuesheet_tag))
}

fn read_u32_le(bytes: &[u8], pos: &mut usize, context: &str) -> Result<u32, String> {
    let slice = read_slice(bytes, pos, 4, context)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_slice<'a>(
    bytes: &'a [u8],
    pos: &mut usize,
    len: usize,
    context: &str,
) -> Result<&'a [u8], String> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| format!("{context}: length overflow"))?;
    if end > bytes.len() {
        return Err(format!("truncated {context}"));
    }
    let slice = &bytes[*pos..end];
    *pos = end;
    Ok(slice)
}

/// Parameters required to encode an output FLAC `STREAMINFO` metadata block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfoParams {
    pub rate: u32,
    pub channels: u8,
    pub depth: u8,
    pub total_samples: u64,
    pub min_block: u16,
    pub max_block: u16,
}

/// Build the complete FLAC metadata prefix:
/// `fLaC` + `STREAMINFO` (with unset MD5) + `VORBIS_COMMENT` (vendor `"trackfs-plan"`)
/// + any `PICTURE` blocks, with the last-metadata-block flag (`0x80`) set on the final block.
pub fn build_metadata_prefix(
    info: StreamInfoParams,
    tags: &[(String, String)],
    picture_blocks: &[Vec<u8>],
) -> Result<Vec<u8>, String> {
    if info.min_block < 16 || info.max_block < info.min_block {
        return Err("invalid output FLAC block size limits".into());
    }
    if info.rate == 0 || info.rate > 655_350 {
        return Err("invalid output FLAC sample rate".into());
    }
    if info.channels == 0 || info.channels > 8 {
        return Err("invalid output FLAC channel count".into());
    }
    if info.depth < 4 || info.depth > 32 {
        return Err("invalid output FLAC bit depth".into());
    }
    if info.total_samples >= (1u64 << 36) {
        return Err("output FLAC sample count exceeds 36-bit STREAMINFO limit".into());
    }

    let vorbis_payload = encode_vorbis_comment_payload(tags)?;
    if vorbis_payload.len() > MAX_METADATA_BLOCK_LEN {
        return Err("VORBIS_COMMENT block exceeds 24-bit FLAC metadata size limit".into());
    }
    for picture in picture_blocks {
        if picture.len() < 32 || picture.len() > MAX_METADATA_BLOCK_LEN {
            return Err("invalid PICTURE metadata block payload length".into());
        }
    }

    let pictures_total: usize = picture_blocks.iter().map(|p| 4 + p.len()).sum();
    let mut out = Vec::with_capacity(4 + 38 + 4 + vorbis_payload.len() + pictures_total);

    // FLAC stream marker.
    out.extend_from_slice(b"fLaC");

    // STREAMINFO (type 0, length 34, never last because VORBIS_COMMENT always follows).
    let mut streaminfo = [0u8; 38];
    streaminfo[..4].copy_from_slice(&[0x00, 0x00, 0x00, 0x22]);
    streaminfo[4..6].copy_from_slice(&info.min_block.to_be_bytes());
    streaminfo[6..8].copy_from_slice(&info.max_block.to_be_bytes());
    // min/max frame size bytes [8..14] stay 0 (unknown).
    let packed = (u64::from(info.rate) << 44)
        | (u64::from(info.channels - 1) << 41)
        | (u64::from(info.depth - 1) << 36)
        | info.total_samples;
    streaminfo[14..22].copy_from_slice(&packed.to_be_bytes());
    // MD5 bytes [22..38] remain all zeros (unset).
    out.extend_from_slice(&streaminfo);

    // VORBIS_COMMENT (type 4).
    let vc_is_last = picture_blocks.is_empty();
    write_metadata_header(&mut out, 4, vorbis_payload.len(), vc_is_last)?;
    out.extend_from_slice(&vorbis_payload);

    // PICTURE blocks (type 6).
    for (idx, payload) in picture_blocks.iter().enumerate() {
        let is_last = idx + 1 == picture_blocks.len();
        write_metadata_header(&mut out, 6, payload.len(), is_last)?;
        out.extend_from_slice(payload);
    }

    Ok(out)
}

fn write_metadata_header(
    out: &mut Vec<u8>,
    block_type: u8,
    payload_len: usize,
    is_last: bool,
) -> Result<(), String> {
    if payload_len > MAX_METADATA_BLOCK_LEN {
        return Err("FLAC metadata block exceeds 24-bit size limit".into());
    }
    let len_bytes = (payload_len as u32).to_be_bytes();
    let flag = if is_last {
        0x80 | (block_type & 0x7f)
    } else {
        block_type & 0x7f
    };
    out.extend_from_slice(&[flag, len_bytes[1], len_bytes[2], len_bytes[3]]);
    Ok(())
}

fn encode_vorbis_comment_payload(tags: &[(String, String)]) -> Result<Vec<u8>, String> {
    let count = u32::try_from(tags.len())
        .map_err(|_| "VORBIS_COMMENT tag count exceeds u32 range".to_owned())?;
    let mut payload = Vec::new();
    payload.extend_from_slice(&(VENDOR_STRING.len() as u32).to_le_bytes());
    payload.extend_from_slice(VENDOR_STRING.as_bytes());
    payload.extend_from_slice(&count.to_le_bytes());

    for (key, value) in tags {
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| (0x20..=0x7d).contains(&byte) && byte != b'=')
        {
            return Err(format!("invalid VORBIS_COMMENT field name: {key:?}"));
        }
        let entry_len = key
            .len()
            .checked_add(1)
            .and_then(|n| n.checked_add(value.len()))
            .ok_or_else(|| "VORBIS_COMMENT entry length overflow".to_owned())?;
        let entry_len_u32 = u32::try_from(entry_len)
            .map_err(|_| "VORBIS_COMMENT entry exceeds u32 length".to_owned())?;
        payload.extend_from_slice(&entry_len_u32.to_le_bytes());
        payload.extend_from_slice(key.as_bytes());
        payload.push(b'=');
        payload.extend_from_slice(value.as_bytes());
    }

    Ok(payload)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedImageInfo {
    mime: &'static str,
    width: u32,
    height: u32,
    color_depth: u32,
    indexed_colors: u32,
}

/// Read an external JPEG or PNG file and wrap it in an RFC 9639 `PICTURE` metadata block payload
/// (picture type 3 = Front Cover, empty description, parsed MIME/width/height/color depth).
pub fn picture_block_from_path(path: &Path) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|error| format!("open picture {}: {error}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|error| format!("stat picture {}: {error}", path.display()))?
        .len();
    if len > MAX_METADATA_BLOCK_LEN as u64 {
        return Err(format!(
            "picture {} exceeds 24-bit FLAC PICTURE metadata block limit",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    let mut reader = file.take(MAX_METADATA_BLOCK_LEN as u64 + 1);
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read picture {}: {error}", path.display()))?;
    if bytes.len() > MAX_METADATA_BLOCK_LEN {
        return Err(format!(
            "picture {} exceeds 24-bit FLAC PICTURE metadata block limit",
            path.display()
        ));
    }
    picture_block_from_image_bytes(&bytes)
}

/// Wrap raw JPEG or PNG bytes into an RFC 9639 `PICTURE` metadata block payload.
pub fn picture_block_from_image_bytes(image_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let info = parse_jpeg_or_png(image_bytes)?;
    let mime_bytes = info.mime.as_bytes();
    let total_len = 32usize
        .checked_add(mime_bytes.len())
        .and_then(|n| n.checked_add(image_bytes.len()))
        .ok_or_else(|| "PICTURE metadata block length overflow".to_owned())?;
    if total_len > MAX_METADATA_BLOCK_LEN {
        return Err("image exceeds 24-bit FLAC PICTURE metadata block limit".into());
    }

    let mut payload = Vec::with_capacity(total_len);
    payload.extend_from_slice(&PICTURE_TYPE_FRONT_COVER.to_be_bytes());
    payload.extend_from_slice(&(mime_bytes.len() as u32).to_be_bytes());
    payload.extend_from_slice(mime_bytes);
    payload.extend_from_slice(&0u32.to_be_bytes()); // empty description
    payload.extend_from_slice(&info.width.to_be_bytes());
    payload.extend_from_slice(&info.height.to_be_bytes());
    payload.extend_from_slice(&info.color_depth.to_be_bytes());
    payload.extend_from_slice(&info.indexed_colors.to_be_bytes());
    payload.extend_from_slice(&(image_bytes.len() as u32).to_be_bytes());
    payload.extend_from_slice(image_bytes);
    Ok(payload)
}

fn parse_jpeg_or_png(bytes: &[u8]) -> Result<ParsedImageInfo, String> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        parse_png(bytes)
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        parse_jpeg(bytes)
    } else {
        Err("unsupported picture format (expected JPEG or PNG)".into())
    }
}

fn parse_png(bytes: &[u8]) -> Result<ParsedImageInfo, String> {
    // 8-byte signature + 4-byte length + 4-byte "IHDR" + 13-byte IHDR + 4-byte CRC = 33 bytes.
    if bytes.len() < 33 {
        return Err("truncated PNG header".into());
    }
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if ihdr_len != 13 || &bytes[12..16] != b"IHDR" {
        return Err("invalid PNG IHDR chunk".into());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err("PNG dimensions must be positive".into());
    }
    let bit_depth = bytes[24];
    let color_type = bytes[25];

    let (color_depth, indexed_colors) = match color_type {
        0 => {
            if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) {
                return Err("invalid PNG grayscale bit depth".into());
            }
            (u32::from(bit_depth), 0)
        }
        2 => {
            if !matches!(bit_depth, 8 | 16) {
                return Err("invalid PNG RGB bit depth".into());
            }
            (u32::from(bit_depth) * 3, 0)
        }
        3 => {
            if !matches!(bit_depth, 1 | 2 | 4 | 8) {
                return Err("invalid PNG indexed bit depth".into());
            }
            let (plte_colors, has_trns) = find_png_palette_info(bytes)?;
            let depth = if has_trns { 32 } else { 24 };
            (depth, plte_colors.unwrap_or(1u32 << bit_depth))
        }
        4 => {
            if !matches!(bit_depth, 8 | 16) {
                return Err("invalid PNG grayscale+alpha bit depth".into());
            }
            (u32::from(bit_depth) * 2, 0)
        }
        6 => {
            if !matches!(bit_depth, 8 | 16) {
                return Err("invalid PNG RGBA bit depth".into());
            }
            (u32::from(bit_depth) * 4, 0)
        }
        _ => return Err("unsupported PNG color type".into()),
    };

    Ok(ParsedImageInfo {
        mime: "image/png",
        width,
        height,
        color_depth,
        indexed_colors,
    })
}

fn find_png_palette_info(bytes: &[u8]) -> Result<(Option<u32>, bool), String> {
    let mut pos = 33usize; // immediately after IHDR chunk
    let mut plte_colors = None;
    let mut has_trns = false;
    while pos + 12 <= bytes.len() {
        let chunk_len =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let next = pos
            .checked_add(12)
            .and_then(|n| n.checked_add(chunk_len))
            .ok_or_else(|| "PNG chunk length overflow".to_owned())?;
        if next > bytes.len() {
            return Err("truncated PNG chunk".into());
        }
        if chunk_type == b"PLTE" {
            if chunk_len == 0 || chunk_len % 3 != 0 || chunk_len > 256 * 3 {
                return Err("invalid PNG PLTE chunk length".into());
            }
            plte_colors = Some((chunk_len / 3) as u32);
        } else if chunk_type == b"tRNS" {
            has_trns = true;
        } else if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            break;
        }
        pos = next;
    }
    Ok((plte_colors, has_trns))
}

fn parse_jpeg(bytes: &[u8]) -> Result<ParsedImageInfo, String> {
    let mut pos = 2usize; // skip SOI (0xFF, 0xD8)
    while pos < bytes.len() {
        if bytes[pos] != 0xff {
            return Err("invalid JPEG marker alignment".into());
        }
        while pos < bytes.len() && bytes[pos] == 0xff {
            pos += 1;
        }
        if pos >= bytes.len() {
            return Err("truncated JPEG before SOF marker".into());
        }
        let marker = bytes[pos];
        pos += 1;

        match marker {
            // Standalone markers with no length field.
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            // EOI or SOS reached without seeing a SOF frame header.
            0xd9 | 0xda => {
                return Err("JPEG contains no SOF dimension header before image data".into());
            }
            _ => {}
        }

        if pos + 2 > bytes.len() {
            return Err("truncated JPEG segment length".into());
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2
            || pos
                .checked_add(seg_len)
                .map_or(true, |end| end > bytes.len())
        {
            return Err("truncated JPEG marker segment".into());
        }

        if matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        ) {
            if seg_len < 8 {
                return Err("truncated JPEG SOF segment".into());
            }
            let precision = bytes[pos + 2];
            let height = u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
            let components = bytes[pos + 7];
            if width == 0 || height == 0 || precision == 0 || components == 0 {
                return Err("invalid JPEG SOF dimensions or precision".into());
            }
            return Ok(ParsedImageInfo {
                mime: "image/jpeg",
                width,
                height,
                color_depth: u32::from(precision) * u32::from(components),
                indexed_colors: 0,
            });
        }

        pos += seg_len;
    }

    Err("JPEG ended without SOF dimension header".into())
}

/// Zero-copy interior FLAC frame descriptor inside a `VirtualFlacPlan`.
///
/// Holds only the rewritten variable-block frame header, the source file slice for the
/// compressed subframe payload, and the precomputed 2-byte frame CRC16.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteriorFrame {
    pub virtual_offset: u64,
    pub header: Vec<u8>,
    pub source_payload_offset: u64,
    pub payload_len: usize,
    pub crc16: [u8; 2],
}

impl InteriorFrame {
    /// Total byte length of this frame in the virtual FLAC stream.
    pub fn byte_len(&self) -> u64 {
        self.header.len() as u64 + self.payload_len as u64 + 2
    }

    /// Exclusive virtual byte offset immediately after this frame.
    pub fn virtual_end(&self) -> u64 {
        self.virtual_offset + self.byte_len()
    }
}

/// On-demand zero-copy virtual FLAC layout for a single track slice `[start_sample, end_sample)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualFlacPlan {
    pub prefix: Vec<u8>,
    pub interior: Vec<InteriorFrame>,
    pub tail: Vec<u8>,
    pub tail_offset: u64,
    pub total_len: u64,
}

impl VirtualFlacPlan {
    /// Build a zero-copy virtual FLAC plan for `[start_sample, end_sample)` from `source_path`.
    ///
    /// Returns:
    /// - `Ok(Some(plan))` on success.
    /// - `Ok(None)` when the source profile or cut geometry is unsupported (e.g. non-FLAC,
    ///   variable-block, 8-bit, >2 channels, or <16-sample boundary cut), so the caller can
    ///   fall back to full decode/encode.
    /// - `Err(message)` on invalid arguments, corrupt FLAC frames, or I/O failure.
    pub fn build(
        source_path: &Path,
        start_sample: u64,
        end_sample: u64,
        tags: &[(String, String)],
        picture_blocks: &[Vec<u8>],
    ) -> Result<Option<Self>, String> {
        match build_inner(source_path, start_sample, end_sample, tags, picture_blocks) {
            Ok(plan) => Ok(Some(plan)),
            Err(Failure::Unsupported) => Ok(None),
            Err(Failure::Invalid(message)) => Err(message),
        }
    }

    /// Exact total byte length of the virtual FLAC file.
    pub fn len(&self) -> u64 {
        self.total_len
    }

    /// Returns `true` if the virtual FLAC plan has zero length.
    pub fn is_empty(&self) -> bool {
        self.total_len == 0
    }

    /// Length in bytes of the in-memory prefix (metadata blocks + optional head frame).
    pub fn prefix_len(&self) -> usize {
        self.prefix.len()
    }

    /// Read bytes starting at virtual `offset` into `buf`.
    ///
    /// Serves metadata, optional head/tail verbatim frames, rewritten frame headers, and CRC16
    /// trailers from memory, while reading interior compressed audio payloads directly from `file`
    /// without temporary files. Reading within `[0 .. prefix.len()]` performs zero reads on `file`.
    pub fn read_at(&self, file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.total_len || buf.is_empty() {
            return Ok(0);
        }
        let max_read = (self.total_len - offset).min(buf.len() as u64) as usize;
        let prefix_len = self.prefix.len() as u64;
        let mut written = 0usize;

        while written < max_read {
            let pos = offset + written as u64;
            let remaining = max_read - written;

            if pos < prefix_len {
                let start = pos as usize;
                let take = (self.prefix.len() - start).min(remaining);
                buf[written..written + take].copy_from_slice(&self.prefix[start..start + take]);
                written += take;
            } else if pos < self.tail_offset {
                let idx = self
                    .interior
                    .partition_point(|frame| frame.virtual_end() <= pos);
                let frame = self.interior.get(idx).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "virtual FLAC interior frame table mismatch",
                    )
                })?;
                let rel = (pos - frame.virtual_offset) as usize;
                let header_len = frame.header.len();
                let payload_end = header_len + frame.payload_len;

                if rel < header_len {
                    let take = (header_len - rel).min(remaining);
                    buf[written..written + take]
                        .copy_from_slice(&frame.header[rel..rel + take]);
                    written += take;
                } else if rel < payload_end {
                    let payload_rel = rel - header_len;
                    let take = (frame.payload_len - payload_rel).min(remaining);
                    let src_offset = frame
                        .source_payload_offset
                        .checked_add(payload_rel as u64)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "source payload offset overflow",
                            )
                        })?;
                    read_exact_at(file, src_offset, &mut buf[written..written + take])?;
                    written += take;
                } else {
                    let crc_rel = rel - payload_end;
                    let take = (2 - crc_rel).min(remaining);
                    buf[written..written + take]
                        .copy_from_slice(&frame.crc16[crc_rel..crc_rel + take]);
                    written += take;
                }
            } else {
                let start = (pos - self.tail_offset) as usize;
                let take = (self.tail.len() - start).min(remaining);
                buf[written..written + take].copy_from_slice(&self.tail[start..start + take]);
                written += take;
            }
        }

        Ok(written)
    }
}

fn build_inner(
    source_path: &Path,
    start_sample: u64,
    end_sample: u64,
    tags: &[(String, String)],
    picture_blocks: &[Vec<u8>],
) -> crate::splice::Result<VirtualFlacPlan> {
    if start_sample >= end_sample {
        return Err(invalid("empty or reversed FLAC sample range"));
    }
    let mut reader = BufReader::new(File::open(source_path).map_err(splice_io)?);
    let stream = Stream::read(&mut reader, start_sample)?;
    if end_sample > stream.total {
        return Err(invalid("FLAC sample range exceeds STREAMINFO total"));
    }

    // Validate the actual first frame even when seeking elsewhere in the file.
    let first = Frame::read(&mut reader, &stream, true)?;
    if first.sample != 0 {
        return Err(invalid("first FLAC frame does not start at sample zero"));
    }
    let aligned_start = start_sample / u64::from(stream.block) * u64::from(stream.block);
    let last_start = (end_sample - 1) / u64::from(stream.block) * u64::from(stream.block);
    let first_len = end_sample.min(aligned_start + u64::from(first.block)) - start_sample;
    if first_len < 16 || (end_sample - last_start < 16 && last_start != aligned_start) {
        return Err(Failure::Unsupported);
    }

    let mut frame = if aligned_start == 0 {
        first
    } else {
        locate(&mut reader, &stream, aligned_start)?
    };
    let mut frame_end_offset = reader.stream_position().map_err(splice_io)?;

    let mut minimum = stream.block;
    let mut maximum = 0u16;
    let head_end = end_sample.min(frame.sample + u64::from(frame.block));
    let head_len = head_end - start_sample;
    minimum = minimum.min(head_len as u16);
    maximum = maximum.max(head_len as u16);
    if head_end < end_sample {
        let tail_len = end_sample - last_start;
        if tail_len < 16 {
            return Err(Failure::Unsupported);
        }
        minimum = minimum.min(tail_len as u16);
        maximum = maximum.max(tail_len as u16);
        if last_start > aligned_start + u64::from(stream.block) {
            maximum = maximum.max(stream.block);
        }
    }
    if minimum < 16 {
        return Err(Failure::Unsupported);
    }

    let mut prefix = build_metadata_prefix(
        StreamInfoParams {
            rate: stream.rate,
            channels: stream.channels,
            depth: stream.depth,
            total_samples: end_sample - start_sample,
            min_block: minimum,
            max_block: maximum,
        },
        tags,
        picture_blocks,
    )
    .map_err(Failure::Invalid)?;

    let mut interior = Vec::new();
    let mut tail = Vec::new();
    let mut cursor = prefix.len() as u64;
    let mut expected = aligned_start;
    let mut emitted = 0u64;

    loop {
        if frame.sample != expected {
            return Err(invalid("FLAC frame coverage is not contiguous and ordered"));
        }
        let frame_end = frame
            .sample
            .checked_add(u64::from(frame.block))
            .ok_or_else(|| invalid("FLAC sample offset overflow"))?;
        if frame_end > stream.total || (frame.block != stream.block && frame_end != stream.total) {
            return Err(invalid("short/nonfixed FLAC frame before stream end"));
        }
        let from = start_sample.max(frame.sample);
        let until = end_sample.min(frame_end);
        let count = until
            .checked_sub(from)
            .ok_or_else(|| invalid("invalid FLAC coverage"))?;
        if count < 16 {
            return Err(Failure::Unsupported);
        }

        if from == frame.sample && until == frame_end {
            let frame_len = frame.bytes.len() as u64;
            let frame_start_offset = frame_end_offset
                .checked_sub(frame_len)
                .ok_or_else(|| invalid("FLAC frame offset underflow"))?;
            let payload_len = frame
                .bytes
                .len()
                .checked_sub(frame.payload + 2)
                .ok_or_else(|| invalid("truncated FLAC frame payload"))?;
            let source_payload_offset = frame_start_offset
                .checked_add(frame.payload as u64)
                .ok_or_else(|| invalid("FLAC payload offset overflow"))?;
            let header = format::make_header(emitted, frame.block, frame.assignment)?;
            let payload = &frame.bytes[frame.payload..frame.bytes.len() - 2];
            let crc16 = format::crc16_extend(format::crc16(&header), payload).to_be_bytes();
            let entry = InteriorFrame {
                virtual_offset: cursor,
                header,
                source_payload_offset,
                payload_len,
                crc16,
            };
            cursor = cursor
                .checked_add(entry.byte_len())
                .ok_or_else(|| invalid("virtual FLAC length overflow"))?;
            interior.push(entry);
        } else {
            let pcm = decode::decode_slice(
                &frame,
                &stream,
                (from - frame.sample) as usize,
                count as usize,
            )?;
            if emitted == 0 {
                format::write_verbatim(&mut prefix, &stream, emitted, count as u16, &pcm)?;
                cursor = prefix.len() as u64;
            } else {
                if !tail.is_empty() {
                    return Err(invalid("unexpected multiple FLAC tail frames"));
                }
                format::write_verbatim(&mut tail, &stream, emitted, count as u16, &pcm)?;
            }
        }

        emitted = emitted
            .checked_add(count)
            .ok_or_else(|| invalid("output sample overflow"))?;
        if until == end_sample {
            break;
        }
        expected = frame_end;
        frame = Frame::read(&mut reader, &stream, false)?;
        frame_end_offset = reader.stream_position().map_err(splice_io)?;
    }

    if emitted != end_sample - start_sample {
        return Err(invalid("incomplete FLAC output sample coverage"));
    }

    let tail_offset = cursor;
    let total_len = tail_offset
        .checked_add(tail.len() as u64)
        .ok_or_else(|| invalid("virtual FLAC total length overflow"))?;

    Ok(VirtualFlacPlan {
        prefix,
        interior,
        tail,
        tail_offset,
        total_len,
    })
}

fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = read_at_once(file, offset, buf)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source FLAC truncated during virtual read",
            ));
        }
        offset = offset.checked_add(n as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "source file offset overflow")
        })?;
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(unix)]
fn read_at_once(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    loop {
        match file.read_at(buf, offset) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(windows)]
fn read_at_once(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    loop {
        match file.seek_read(buf, offset) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn read_at_once(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut handle = file;
    handle.seek(SeekFrom::Start(offset))?;
    loop {
        match handle.read(buf) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        directory: PathBuf,
        source: PathBuf,
        pcm: Vec<u8>,
        width: usize,
        rate: u32,
        depth: u8,
        channels: u8,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.directory).expect("remove virtual_flac test directory");
        }
    }

    impl Fixture {
        fn new(
            rate: u32,
            depth: u8,
            channels: u8,
            samples: usize,
            seektable: bool,
            level: &str,
        ) -> Self {
            let directory = std::env::temp_dir().join(format!(
                "trackfs-vflac-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&directory).unwrap();
            let width = usize::from(depth / 8) * usize::from(channels);
            let mut pcm = Vec::with_capacity(samples * width);
            let mut state = 0x1357_9bdfu32;
            for sample in 0..samples {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let value = if sample / 4096 % 3 == 0 {
                    ((sample as i32 * 23) & 8191) - 4096
                } else if sample / 4096 % 3 == 1 {
                    (state >> 20) as i32 - 2048
                } else {
                    state as i32
                };
                for channel in 0..channels {
                    let v = value.wrapping_add(i32::from(channel) * 19);
                    pcm.extend_from_slice(&v.to_le_bytes()[..usize::from(depth / 8)]);
                }
            }
            let raw = directory.join("source.raw");
            let source = directory.join("source.flac");
            fs::write(&raw, &pcm).unwrap();
            let mut cmd = Command::new("flac");
            cmd.args([
                "--silent",
                "--force",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                "--blocksize=4096",
                level,
            ])
            .arg(format!("--channels={channels}"))
            .arg(format!("--bps={depth}"))
            .arg(format!("--sample-rate={rate}"));
            if seektable {
                cmd.arg("--seekpoint=8192");
            } else {
                cmd.arg("--no-seektable");
            }
            let result = cmd.arg("-o").arg(&source).arg(&raw).output().unwrap();
            assert!(
                result.status.success(),
                "encode fixture: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            Self {
                directory,
                source,
                pcm,
                width,
                rate,
                depth,
                channels,
            }
        }

        fn verify_plan(
            &self,
            name: &str,
            start: u64,
            end: u64,
            tags: &[(String, String)],
            picture_blocks: &[Vec<u8>],
        ) -> VirtualFlacPlan {
            let plan = VirtualFlacPlan::build(&self.source, start, end, tags, picture_blocks)
                .expect("plan build should succeed")
                .expect("plan should be supported");
            assert!(!plan.is_empty());
            assert_eq!(plan.len(), plan.total_len);
            let file = File::open(&self.source).unwrap();

            // 1. Full read in a single call.
            let mut full = vec![0u8; plan.len() as usize];
            assert_eq!(plan.read_at(&file, 0, &mut full).unwrap(), full.len());
            assert_eq!(plan.read_at(&file, plan.len(), &mut [0u8; 16]).unwrap(), 0);
            assert_eq!(
                plan.read_at(&file, plan.len() + 100, &mut [0u8; 16]).unwrap(),
                0
            );

            // 2. 17-byte unaligned sequential reads.
            let mut chunked = Vec::with_capacity(full.len());
            let mut pos = 0u64;
            let mut buf = [0u8; 17];
            loop {
                let n = plan.read_at(&file, pos, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                chunked.extend_from_slice(&buf[..n]);
                pos += n as u64;
            }
            assert_eq!(chunked, full, "{name}: 17-byte chunked read mismatch");

            // 3. Deterministic random mid-file seeks of varying sizes (including EOF overhang).
            let mut rng = 0xdead_beef_cafe_babe_u64;
            for _ in 0..256 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let off = rng % (plan.len() + 13);
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let size = ((rng >> 16) % 257) as usize;
                let mut slice_buf = vec![0xaa; size];
                let n = plan.read_at(&file, off, &mut slice_buf).unwrap();
                let expected_len = if off >= plan.len() {
                    0
                } else {
                    (plan.len() - off).min(size as u64) as usize
                };
                assert_eq!(n, expected_len, "{name}: seek len at {off}");
                if n > 0 {
                    assert_eq!(
                        &slice_buf[..n],
                        &full[off as usize..off as usize + n],
                        "{name}: seek content mismatch at {off}+{n}"
                    );
                }
            }

            // 4. Prefix-only read performs ZERO reads on `file` (verified against a 0-byte file).
            let empty_path = self.directory.join(format!("empty-{name}.bin"));
            fs::write(&empty_path, b"").unwrap();
            let empty_file = File::open(&empty_path).unwrap();
            let mut prefix_only = vec![0u8; plan.prefix_len()];
            assert_eq!(
                plan.read_at(&empty_file, 0, &mut prefix_only).unwrap(),
                plan.prefix_len()
            );
            assert_eq!(prefix_only, full[..plan.prefix_len()]);

            // 5. Verify virtual bytes with `flac --test` and `flac --decode` PCM equality.
            let out_path = self.directory.join(format!("virtual-{name}.flac"));
            fs::write(&out_path, &full).unwrap();

            let tested = Command::new("flac")
                .args(["--test", "--silent"])
                .arg(&out_path)
                .output()
                .unwrap();
            assert!(
                tested.status.success(),
                "{name}: flac --test failed: {}",
                String::from_utf8_lossy(&tested.stderr)
            );

            let decoded = Command::new("flac")
                .args([
                    "--decode",
                    "--stdout",
                    "--silent",
                    "--force-raw-format",
                    "--endian=little",
                    "--sign=signed",
                ])
                .arg(&out_path)
                .output()
                .unwrap();
            assert!(
                decoded.status.success(),
                "{name}: flac --decode failed: {}",
                String::from_utf8_lossy(&decoded.stderr)
            );
            let expected_pcm =
                &self.pcm[start as usize * self.width..end as usize * self.width];
            assert_eq!(decoded.stdout, expected_pcm, "{name}: PCM mismatch");

            // 6. Verify output metadata round-trip via FlacSourceMeta.
            let out_meta = FlacSourceMeta::read_path(&out_path).unwrap();
            assert_eq!(out_meta.rate, self.rate);
            assert_eq!(out_meta.channels, self.channels);
            assert_eq!(out_meta.depth, self.depth);
            assert_eq!(out_meta.total_samples, end - start);
            assert_eq!(out_meta.vendor, VENDOR_STRING);
            assert_eq!(out_meta.comments, tags);
            assert_eq!(out_meta.pictures, picture_blocks);

            plan
        }
    }

    fn crc32_png(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32_png(&out[4..]);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }

    /// Build a minimal syntactically valid PNG (1x1 RGB or indexed PLTE).
    fn sample_png(width: u32, height: u32, bit_depth: u8, color_type: u8, plte: Option<&[u8]>) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.push(bit_depth);
        ihdr.push(color_type);
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        if let Some(palette) = plte {
            out.extend_from_slice(&png_chunk(b"PLTE", palette));
        }
        // Minimal valid zlib stream for 1x1 24-bit RGB scanline [0x00, 0xff, 0x00, 0x80].
        // Adler-32: s1 = 1 + 0 + 255 + 0 + 128 = 384 (0x0180), s2 = 1 + 257 + 513 + 897 = 897 (0x0381).
        let idat: &[u8] = &[
            0x78, 0x01, 0x01, 0x04, 0x00, 0xfb, 0xff, 0x00, 0xff, 0x00, 0x80, 0x03, 0x81, 0x01,
            0x80,
        ];
        out.extend_from_slice(&png_chunk(b"IDAT", idat));
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
        out
    }

    /// Build a minimal JPEG header containing APP0 + SOF0/SOF2 + SOS + EOI.
    fn sample_jpeg(sof_marker: u8, width: u16, height: u16, components: u8) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];
        // APP0 JFIF segment (16 bytes including 2-byte length).
        out.extend_from_slice(&[
            0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x00,
        ]);
        // Extra 0xFF fill bytes before SOF marker.
        out.extend_from_slice(&[0xff, 0xff, sof_marker]);
        let seg_len = (8 + 3 * usize::from(components)) as u16;
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.push(8); // 8-bit sample precision
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.push(components);
        for c in 1..=components {
            out.extend_from_slice(&[c, 0x11, 0x00]);
        }
        // Minimal SOS + EOI.
        out.extend_from_slice(&[0xff, 0xda, 0x00, 0x06, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00]);
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    }

    #[test]
    fn metadata_reader_preserves_duplicate_keys_exact_values_cuesheet_and_pictures() {
        let fixture = Fixture::new(44100, 16, 2, 4096 * 4 + 500, true, "-8");
        let cue_text = "REM GENRE Classical\nPERFORMER \"Test = Artist\"\nFILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        let tags = vec![
            ("ARTIST".to_owned(), "First Artist".to_owned()),
            ("ARTIST".to_owned(), "Second Artist".to_owned()),
            (
                "TITLE".to_owned(),
                "  Spaces & = signs & 日本語 🎵  ".to_owned(),
            ),
            ("CUESHEET".to_owned(), cue_text.to_owned()),
        ];

        let png_bytes = sample_png(320, 240, 8, 2, None);
        let jpg_bytes = sample_jpeg(0xc0, 640, 480, 3);
        let png_block = picture_block_from_image_bytes(&png_bytes).unwrap();
        let jpg_block = picture_block_from_image_bytes(&jpg_bytes).unwrap();

        let source_meta = FlacSourceMeta::read_path(&fixture.source).unwrap();
        assert_eq!(source_meta.rate, 44100);
        assert_eq!(source_meta.channels, 2);
        assert_eq!(source_meta.depth, 16);
        assert_eq!(source_meta.total_samples, (4096 * 4 + 500) as u64);
        assert_eq!(source_meta.min_block, 4096);
        assert_eq!(source_meta.max_block, 4096);
        assert!(source_meta.audio_offset >= 42);
        assert_eq!(
            source_meta.file_len,
            fs::metadata(&fixture.source).unwrap().len()
        );
        assert!(source_meta.pictures.is_empty());
        assert_eq!(source_meta.cuesheet(), None);

        // Build a virtual FLAC with all tags + 2 pictures, then re-read with FlacSourceMeta & metaflac.
        let plan = fixture.verify_plan(
            "meta-roundtrip",
            588,
            4096 * 3 + 700,
            &tags,
            &[png_block.clone(), jpg_block.clone()],
        );
        assert_eq!(plan.interior.len(), 2);

        let out_path = fixture.directory.join("virtual-meta-roundtrip.flac");
        let parsed = FlacSourceMeta::read_path(&out_path).unwrap();
        assert_eq!(parsed.comments, tags);
        assert_eq!(parsed.cuesheet(), Some(cue_text));
        assert_eq!(parsed.pictures, vec![png_block, jpg_block]);

        // Cross-check with metaflac --list --block-type=PICTURE if installed.
        if let Ok(list) = Command::new("metaflac")
            .args(["--list", "--block-type=PICTURE"])
            .arg(&out_path)
            .output()
        {
            assert!(list.status.success());
            let stdout = String::from_utf8_lossy(&list.stdout);
            assert!(stdout.contains("MIME type: image/png"), "{stdout}");
            assert!(stdout.contains("width: 320"), "{stdout}");
            assert!(stdout.contains("height: 240"), "{stdout}");
            assert!(stdout.contains("depth: 24"), "{stdout}");
            assert!(stdout.contains("MIME type: image/jpeg"), "{stdout}");
            assert!(stdout.contains("width: 640"), "{stdout}");
            assert!(stdout.contains("height: 480"), "{stdout}");
        }
    }

    #[test]
    fn external_picture_path_wrappers_png_and_jpeg_variants() {
        let fixture = Fixture::new(48000, 24, 2, 4096 * 3, false, "-0");
        let png_path = fixture.directory.join("cover.png");
        let indexed_png_path = fixture.directory.join("indexed.png");
        let jpg_path = fixture.directory.join("folder.jpg");

        fs::write(&png_path, sample_png(128, 64, 8, 6, None)).unwrap();
        // 4-color indexed PNG palette (12 bytes).
        fs::write(
            &indexed_png_path,
            sample_png(16, 16, 4, 3, Some(&[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255])),
        )
        .unwrap();
        // Progressive JPEG (SOF2 = 0xC2), grayscale (1 component).
        fs::write(&jpg_path, sample_jpeg(0xc2, 512, 256, 1)).unwrap();

        let rgba_block = picture_block_from_path(&png_path).unwrap();
        let indexed_block = picture_block_from_path(&indexed_png_path).unwrap();
        let prog_jpg_block = picture_block_from_path(&jpg_path).unwrap();

        // Check RFC 9639 PICTURE fields directly.
        let check_pic = |block: &[u8], expected_mime: &str, w: u32, h: u32, depth: u32, colors: u32| {
            assert_eq!(u32::from_be_bytes(block[0..4].try_into().unwrap()), 3);
            let mlen = u32::from_be_bytes(block[4..8].try_into().unwrap()) as usize;
            assert_eq!(&block[8..8 + mlen], expected_mime.as_bytes());
            let base = 8 + mlen;
            assert_eq!(u32::from_be_bytes(block[base..base + 4].try_into().unwrap()), 0);
            assert_eq!(u32::from_be_bytes(block[base + 4..base + 8].try_into().unwrap()), w);
            assert_eq!(u32::from_be_bytes(block[base + 8..base + 12].try_into().unwrap()), h);
            assert_eq!(u32::from_be_bytes(block[base + 12..base + 16].try_into().unwrap()), depth);
            assert_eq!(u32::from_be_bytes(block[base + 16..base + 20].try_into().unwrap()), colors);
        };
        check_pic(&rgba_block, "image/png", 128, 64, 32, 0);
        check_pic(&indexed_block, "image/png", 16, 16, 24, 4);
        check_pic(&prog_jpg_block, "image/jpeg", 512, 256, 8, 0);

        let tags = vec![("ALBUM".to_owned(), "Cover Art Test".to_owned())];
        fixture.verify_plan(
            "external-art",
            0,
            4096 * 2,
            &tags,
            &[rgba_block, indexed_block, prog_jpg_block],
        );

        // Non-image file must fail cleanly.
        let bad = fixture.directory.join("bad.gif");
        fs::write(&bad, b"GIF89a").unwrap();
        assert!(picture_block_from_path(&bad).is_err());
    }

    #[test]
    fn virtual_flac_all_alignment_geometries_and_formats() {
        for &(rate, depth, channels, seektable, level) in &[
            (44100u32, 16u8, 2u8, true, "-8"),
            (96000, 24, 2, false, "-8"),
            (44100, 24, 1, true, "-0"),
            (48000, 16, 1, false, "-0"),
        ] {
            let count = 4096 * 6 + 1234;
            let fixture = Fixture::new(rate, depth, channels, count, seektable, level);
            let tags = vec![
                ("TITLE".to_owned(), format!("Track {rate}/{depth}/{channels}")),
                ("TRACKNUMBER".to_owned(), "01".to_owned()),
            ];

            // Aligned start & aligned end (all interior, no head/tail verbatim frames).
            let p_aligned = fixture.verify_plan("aligned", 4096, 4096 * 4, &tags, &[]);
            assert_eq!(p_aligned.interior.len(), 3);
            assert!(p_aligned.tail.is_empty());

            // Unaligned start & aligned end (head + interior).
            let p_head = fixture.verify_plan("head-only", 588, 4096 * 4, &tags, &[]);
            assert_eq!(p_head.interior.len(), 3);
            assert!(p_head.tail.is_empty());

            // Aligned start & unaligned end (interior + tail).
            let p_tail = fixture.verify_plan("tail-only", 4096, 4096 * 4 + 777, &tags, &[]);
            assert_eq!(p_tail.interior.len(), 3);
            assert!(!p_tail.tail.is_empty());

            // Unaligned start & unaligned end spanning >=3 frames (head + interior + tail).
            let p_both = fixture.verify_plan("head-and-tail", 588, 4096 * 4 + 777, &tags, &[]);
            assert_eq!(p_both.interior.len(), 3);
            assert!(!p_both.tail.is_empty());

            // Unaligned start & unaligned end spanning exactly 2 adjacent frames (0 interior).
            let p_two = fixture.verify_plan("two-adj", 4096 + 300, 4096 * 2 + 400, &tags, &[]);
            assert!(p_two.interior.is_empty());
            assert!(!p_two.tail.is_empty());

            // Partial single frame cut (head only, 0 interior, 0 tail).
            let p_single = fixture.verify_plan("single-partial", 4096 + 200, 4096 + 1800, &tags, &[]);
            assert!(p_single.interior.is_empty());
            assert!(p_single.tail.is_empty());
            assert_eq!(p_single.len(), p_single.prefix_len() as u64);

            // Includes original short final frame (aligned end == total_samples).
            let p_final = fixture.verify_plan("final-short", 4096 * 3 + 91, count as u64, &tags, &[]);
            assert_eq!(p_final.interior.len(), 3);
            assert!(p_final.tail.is_empty());

            // Inside short final frame only.
            let p_in_final = fixture.verify_plan(
                "inside-final",
                4096 * 6 + 25,
                count as u64 - 17,
                &tags,
                &[],
            );
            assert!(p_in_final.interior.is_empty());
            assert!(p_in_final.tail.is_empty());
        }
    }

    #[test]
    fn unsupported_profiles_return_ok_none_and_errors_return_err() {
        let fixture = Fixture::new(44100, 16, 2, 4096 * 3 + 500, false, "-0");

        // <16-sample head, tail, or single-frame cuts -> Ok(None).
        for (start, end) in [(0, 15), (4090, 9000), (0, 8193), (4096, 4100)] {
            assert_eq!(
                VirtualFlacPlan::build(&fixture.source, start, end, &[], &[]),
                Ok(None)
            );
        }

        // 8-bit -> Ok(None).
        let bit8 = Fixture::new(44100, 8, 1, 10000, false, "-0");
        assert_eq!(
            VirtualFlacPlan::build(&bit8.source, 0, 8000, &[], &[]),
            Ok(None)
        );
        // FlacSourceMeta still reads 8-bit metadata cleanly.
        let bit8_meta = FlacSourceMeta::read_path(&bit8.source).unwrap();
        assert_eq!(bit8_meta.depth, 8);

        // 3 channels -> Ok(None).
        let ch3 = Fixture::new(44100, 16, 3, 10000, false, "-0");
        assert_eq!(
            VirtualFlacPlan::build(&ch3.source, 0, 8000, &[], &[]),
            Ok(None)
        );
        assert_eq!(FlacSourceMeta::read_path(&ch3.source).unwrap().channels, 3);

        // Non-FLAC file -> Ok(None).
        let non_flac = fixture.directory.join("wave.wav");
        fs::write(&non_flac, b"RIFF\0\0\0\0WAVEfmt ").unwrap();
        assert_eq!(
            VirtualFlacPlan::build(&non_flac, 0, 1000, &[], &[]),
            Ok(None)
        );

        // Variable-block (first frame sync 0xFFF9) -> Ok(None).
        let mut var_bytes = fs::read(&fixture.source).unwrap();
        let meta = FlacSourceMeta::read_path(&fixture.source).unwrap();
        var_bytes[meta.audio_offset as usize + 1] = 0xf9;
        let var_path = fixture.directory.join("var.flac");
        fs::write(&var_path, &var_bytes).unwrap();
        assert_eq!(
            VirtualFlacPlan::build(&var_path, 0, 4096 * 2, &[], &[]),
            Ok(None)
        );

        // Operational errors -> Err.
        assert!(VirtualFlacPlan::build(&fixture.source, 100, 100, &[], &[]).is_err());
        assert!(VirtualFlacPlan::build(&fixture.source, 200, 100, &[], &[]).is_err());
        assert!(VirtualFlacPlan::build(&fixture.source, 0, u64::MAX, &[], &[]).is_err());
        assert!(
            VirtualFlacPlan::build(
                &fixture.source,
                0,
                4096,
                &[("BAD=KEY".to_owned(), "val".to_owned())],
                &[]
            )
            .is_err()
        );

        // Source truncation during read_at returns UnexpectedEof.
        let plan = VirtualFlacPlan::build(&fixture.source, 0, 4096 * 2, &[], &[])
            .unwrap()
            .unwrap();
        assert!(!plan.interior.is_empty());
        let short_path = fixture.directory.join("truncated.flac");
        fs::write(&short_path, b"fLaC").unwrap();
        let short_file = File::open(&short_path).unwrap();
        let mut buf = vec![0u8; plan.len() as usize];
        let err = plan.read_at(&short_file, 0, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn embedded_source_picture_imported_by_metaflac_is_preserved_verbatim() {
        let fixture = Fixture::new(44100, 16, 2, 4096 * 4, false, "-8");
        let cover_path = fixture.directory.join("cover.png");
        fs::write(&cover_path, sample_png(1, 1, 8, 2, None)).unwrap();

        let imported = Command::new("metaflac")
            .arg(format!("--import-picture-from={}", cover_path.display()))
            .arg("--set-tag=ARTIST=Alpha")
            .arg("--set-tag=ARTIST=Beta")
            .arg("--set-tag=CUESHEET=REM TEST\nFILE \"x.flac\" WAVE\n")
            .arg(&fixture.source)
            .output();

        let Ok(imported) = imported else {
            return;
        };
        assert!(
            imported.status.success(),
            "metaflac import failed: {}",
            String::from_utf8_lossy(&imported.stderr)
        );

        let src_meta = FlacSourceMeta::read_path(&fixture.source).unwrap();
        assert_eq!(src_meta.pictures.len(), 1);
        assert_eq!(
            src_meta.comments,
            vec![
                ("ARTIST".to_owned(), "Alpha".to_owned()),
                ("ARTIST".to_owned(), "Beta".to_owned()),
                (
                    "CUESHEET".to_owned(),
                    "REM TEST\nFILE \"x.flac\" WAVE\n".to_owned()
                ),
            ]
        );
        assert_eq!(src_meta.cuesheet(), Some("REM TEST\nFILE \"x.flac\" WAVE\n"));

        // Ensure pure-Rust picture block encoder matches metaflac's parsed dimensions/MIME.
        let our_block = picture_block_from_path(&cover_path).unwrap();
        assert_eq!(our_block, src_meta.pictures[0]);

        fixture.verify_plan(
            "metaflac-preserved",
            300,
            4096 * 3 + 200,
            &src_meta.comments,
            &src_meta.pictures,
        );
    }
}
