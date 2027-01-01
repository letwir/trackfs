//! Lossless, audio-only native FLAC splicing with pure-Rust RFC 9639 boundary
//! frame decoding and zero external `flac` subprocesses. Only the two cut frames
//! are decoded in memory; complete interior subframe bytes are copied, with new
//! sample-number headers.
//!
//! Fixed-block 16/24-bit mono/stereo only. Unsupported profiles and output blocks
//! below 16 samples return `false`; callers must discard output on false/error.
//! Memory is bounded by a frame (2 MiB), a 256 KiB seek window, and the decoded
//! boundary frame channels/PCM slice. Seeking uses a nearby seek point or
//! validated byte bisection, not an album-wide index. Bisection can read up to
//! ~64 seek windows per call. No caching across tracks is attempted. CRC checks
//! cover frames actually used, not the unrequested remainder of an album. MD5 is
//! deliberately unset, not verified.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

#[path = "splice/decode.rs"]
pub(crate) mod decode;
#[path = "splice/format.rs"]
pub(crate) mod format;
use format::{Frame, Stream};

pub(crate) type Result<T> = std::result::Result<T, Failure>;
#[derive(Debug)]
pub(crate) enum Failure {
    Unsupported,
    Invalid(String),
}
pub(crate) fn invalid(message: impl Into<String>) -> Failure {
    Failure::Invalid(message.into())
}
pub(crate) fn io(error: std::io::Error) -> Failure {
    invalid(format!("FLAC I/O: {error}"))
}

/// Splice zero-based samples `[start, end)` into an audio-only FLAC stream.
/// `Ok(false)` requests the legacy decoder/encoder; partial output is disposable.
pub fn splice(
    source: &Path,
    start: u64,
    end: u64,
    output: &mut impl Write,
) -> std::result::Result<bool, String> {
    match splice_inner(source, start, end, output) {
        Ok(()) => Ok(true),
        Err(Failure::Unsupported) => Ok(false),
        Err(Failure::Invalid(message)) => Err(message),
    }
}

fn splice_inner(source: &Path, start: u64, end: u64, output: &mut impl Write) -> Result<()> {
    if start >= end {
        return Err(invalid("empty or reversed FLAC sample range"));
    }
    let mut reader = BufReader::new(File::open(source).map_err(io)?);
    let stream = Stream::read(&mut reader, start)?;
    if end > stream.total {
        return Err(invalid("FLAC sample range exceeds STREAMINFO total"));
    }
    // Validate the actual first frame even when seeking elsewhere in the file.
    let first = Frame::read(&mut reader, &stream, true)?;
    if first.sample != 0 {
        return Err(invalid("first FLAC frame does not start at sample zero"));
    }
    let aligned_start = start / u64::from(stream.block) * u64::from(stream.block);
    let last_start = (end - 1) / u64::from(stream.block) * u64::from(stream.block);
    let first_len = end.min(aligned_start + u64::from(first.block)) - start;
    // Nominally tiny cuts never reach the decoder, even if later checks would fail.
    if first_len < 16 || (end - last_start < 16 && last_start != aligned_start) {
        return Err(Failure::Unsupported);
    }
    let mut frame = if aligned_start == 0 {
        first
    } else {
        locate(&mut reader, &stream, aligned_start)?
    };
    let mut minimum = stream.block;
    let mut maximum = 0u16;
    let head_end = end.min(frame.sample + u64::from(frame.block));
    let head_len = head_end - start;
    minimum = minimum.min(head_len as u16);
    maximum = maximum.max(head_len as u16);
    // All following frames are nominal-sized except possibly the final block.
    if head_end < end {
        let tail_len = end - last_start;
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
    stream.write_info(output, end - start, minimum, maximum)?;
    let mut expected = aligned_start;
    let mut emitted = 0u64;
    loop {
        if frame.sample != expected {
            return Err(invalid("FLAC frame coverage is not contiguous and ordered"));
        }
        let frame_end = frame.sample.checked_add(u64::from(frame.block))
            .ok_or_else(|| invalid("FLAC sample offset overflow"))?;
        if frame_end > stream.total || (frame.block != stream.block && frame_end != stream.total) {
            return Err(invalid("short/nonfixed FLAC frame before stream end"));
        }
        let from = start.max(frame.sample);
        let until = end.min(frame_end);
        let count = until.checked_sub(from).ok_or_else(|| invalid("invalid FLAC coverage"))?;
        if count < 16 {
            return Err(Failure::Unsupported);
        }
        if from == frame.sample && until == frame_end {
            frame.write(output, emitted)?;
        } else {
            let pcm = decode::decode_slice(
                &frame,
                &stream,
                (from - frame.sample) as usize,
                count as usize,
            )?;
            format::write_verbatim(output, &stream, emitted, count as u16, &pcm)?;
        }
        emitted = emitted.checked_add(count).ok_or_else(|| invalid("output sample overflow"))?;
        if until == end {
            break;
        }
        expected = frame_end;
        frame = Frame::read(&mut reader, &stream, false)?;
    }
    if emitted != end - start {
        return Err(invalid("incomplete FLAC output sample coverage"));
    }
    Ok(())
}

pub(crate) fn locate(reader: &mut BufReader<File>, stream: &Stream, target: u64) -> Result<Frame> {
    if let Some((sample, offset)) = stream.seekpoint {
        if target - sample <= u64::from(stream.block) * 64 {
            reader.seek(SeekFrom::Start(offset)).map_err(io)?;
            let mut frame = Frame::read(reader, stream, false)?;
            if frame.sample != sample {
                return Err(invalid("SEEKTABLE sample/offset mismatch"));
            }
            loop {
                if frame.sample == target {
                    return Ok(frame);
                }
                let next = frame.sample + u64::from(frame.block);
                let following = Frame::read(reader, stream, false)?;
                if following.sample != next || following.sample > target {
                    return Err(invalid("invalid SEEKTABLE frame coverage"));
                }
                frame = following;
            }
        }
    }
    // A sync candidate is accepted only after complete subframe parsing and both
    // CRCs, plus matching STREAMINFO and fixed frame/sample geometry.
    let mut low = stream.audio;
    let mut high = stream.file_len;
    for _ in 0..64 {
        if low >= high {
            break;
        }
        let middle = low + (high - low) / 2;
        match scan(reader, stream, middle, high)? {
            Some((offset, frame)) if frame.sample == target => {
                reader.seek(SeekFrom::Start(offset + frame.bytes.len() as u64)).map_err(io)?;
                return Ok(frame);
            }
            Some((offset, frame)) if frame.sample < target => {
                low = offset + frame.bytes.len() as u64;
            }
            Some((_, _)) | None => high = middle,
        }
    }
    // Once bisection has narrowed to low, scan and walk forward if needed.
    if let Some((offset, mut frame)) = scan(reader, stream, low, stream.file_len)? {
        reader
            .seek(SeekFrom::Start(offset + frame.bytes.len() as u64))
            .map_err(io)?;
        for _ in 0..64 {
            if frame.sample == target {
                return Ok(frame);
            }
            if frame.sample > target {
                break;
            }
            let next = frame.sample + u64::from(frame.block);
            let following = Frame::read(reader, stream, false)?;
            if following.sample != next || following.sample > target {
                return Err(invalid("invalid FLAC frame coverage during seek"));
            }
            frame = following;
        }
        if frame.sample == target {
            return Ok(frame);
        }
    }
    Err(invalid("could not locate requested FLAC frame (corrupt or oversized seek gap)"))
}

fn scan(reader: &mut BufReader<File>, stream: &Stream, offset: u64, end: u64) -> Result<Option<(u64, Frame)>> {
    const CHUNK: usize = 256 * 1024;
    let stop = end
        .min(offset.saturating_add(format::MAX_FRAME as u64))
        .min(stream.file_len);
    let read_end = stop.saturating_add(1).min(stream.file_len);
    if read_end <= offset.saturating_add(1) {
        return Ok(None);
    }
    let mut cursor = offset;
    let mut bytes = Vec::new();
    while cursor < stop {
        let remaining = (read_end - cursor) as usize;
        if remaining < 2 {
            break;
        }
        let len = remaining.min(CHUNK);
        bytes.resize(len, 0);
        reader.seek(SeekFrom::Start(cursor)).map_err(io)?;
        reader.read_exact(&mut bytes).map_err(io)?;
        let last = ((stop - cursor) as usize).min(len - 1);
        for i in 0..last {
            if bytes[i] == 0xff && bytes[i + 1] == 0xf8 {
                let position = cursor + i as u64;
                reader.seek(SeekFrom::Start(position)).map_err(io)?;
                match Frame::read(reader, stream, false) {
                    Ok(frame) => return Ok(Some((position, frame))),
                    Err(Failure::Invalid(_) | Failure::Unsupported) => {} // False syncs in compressed data are normal.
                }
            }
        }
        if last == 0 {
            break;
        }
        cursor += last as u64;
    }
    Ok(None)
}

#[cfg(test)]
#[path = "splice/tests.rs"]
mod tests;
