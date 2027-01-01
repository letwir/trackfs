use super::*;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture { directory: PathBuf, source: PathBuf, pcm: Vec<u8>, width: usize }
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.directory).expect("remove synthetic FLAC fixture");
    }
}
impl Fixture {
    fn from_pcm(
        rate: u32,
        depth: u8,
        channels: u8,
        pcm: Vec<u8>,
        seektable: bool,
        level: &str,
    ) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "trackfs-splice-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let source = directory.join("source.flac");
        let raw = directory.join("source.raw");
        let width = usize::from(depth / 8) * usize::from(channels);
        fs::write(&raw, &pcm).unwrap();
        let mut command = Command::new("flac");
        command
            .args([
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
            command.arg("--seekpoint=8192");
        } else {
            command.arg("--no-seektable");
        }
        let result = command.arg("-o").arg(&source).arg(&raw).output().unwrap();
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
        }
    }
    fn new(rate: u32, depth: u8, channels: u8, count: usize, seektable: bool, level: &str) -> Self {
        let width = usize::from(depth / 8) * usize::from(channels);
        let mut pcm = Vec::with_capacity(count * width);
        let mut state = 0x12345678u32;
        for sample in 0..count {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            // Deterministic non-musical numeric fixture: correlated channels,
            // predictor-friendly regions and pseudo-random full-width samples.
            let value = if sample / 4096 % 3 == 0 {
                (sample as i32 * 17) & 4095
            } else if sample / 4096 % 3 == 1 {
                (state >> 24) as i32
            } else {
                state as i32
            };
            for channel in 0..channels {
                let bytes = (value.wrapping_add(i32::from(channel) * 3)).to_le_bytes();
                pcm.extend_from_slice(&bytes[..usize::from(depth / 8)]);
            }
        }
        Self::from_pcm(rate, depth, channels, pcm, seektable, level)
    }
    fn check(&self, start: u64, end: u64) -> Vec<u8> {
        let mut output = Vec::new();
        assert_eq!(splice(&self.source, start, end, &mut output), Ok(true));
        assert_eq!(&output[..8], b"fLaC\x80\0\0\x22");
        assert!(output[26..42].iter().all(|b| *b == 0));
        let path = self.directory.join(format!("out-{start}-{end}.flac"));
        fs::write(&path, &output).unwrap();
        let decoded = Command::new("flac").args(["--decode", "--stdout", "--silent", "--force-raw-format", "--endian=little", "--sign=signed"])
            .arg(&path).output().unwrap();
        assert!(decoded.status.success(), "decode output: {}", String::from_utf8_lossy(&decoded.stderr));
        assert_eq!(decoded.stdout, self.pcm[start as usize * self.width..end as usize * self.width]);
        output
    }
    fn frames(&self) -> (Stream, Vec<(u64, Frame)>) {
        let mut reader = BufReader::new(File::open(&self.source).unwrap());
        let stream = Stream::read(&mut reader, 0).unwrap();
        let mut frames = Vec::new();
        while reader.stream_position().unwrap() < stream.file_len {
            let offset = reader.stream_position().unwrap();
            frames.push((offset, Frame::read(&mut reader, &stream, frames.is_empty()).unwrap()));
        }
        (stream, frames)
    }
}

#[test]
fn cli_pcm_equality_and_compressed_interior_reuse() {
    for (rate, depth, channels, seek, level) in [
        (44100, 16, 2, true, "-8"), (96000, 24, 2, false, "-8"),
        (44100, 24, 1, true, "-0"), (96000, 16, 1, false, "-0"),
    ] {
        let count = 4096 * 12 + 1234;
        let fixture = Fixture::new(rate, depth, channels, count, seek, level);
        let start = u64::from(rate / 75);
        let end = u64::from(rate / 75) * 27;
        let output = fixture.check(start, end);
        let (_, frames) = fixture.frames();
        let mut reused = 0;
        for (_, frame) in &frames {
            if frame.sample >= start && frame.sample + u64::from(frame.block) <= end {
                let payload = &frame.bytes[frame.payload..frame.bytes.len() - 2];
                assert!(output.windows(payload.len()).any(|window| window == payload), "missing original compressed payload");
                reused += 1;
            }
        }
        assert!(reused >= 2);
        fixture.check(4096, count as u64); // original final short frame
        fixture.check(4096 * 9 + 91, count as u64 - 31); // two decoded boundaries
        fixture.check(4096 * 12 + 25, count as u64 - 17); // entirely inside final frame
        fixture.check(8192, 12288); // aligned: zero boundary processes
    }
}

#[test]
fn seek_without_table_late_in_stream() {
    let fixture = Fixture::new(96000, 24, 2, 4096 * 180 + 1024, false, "-8");
    fixture.check(4096 * 163 + 1280, 4096 * 176 + 2560);
}

#[test]
fn rejects_corruption_and_invalid_coverage() {
    let fixture = Fixture::new(44100, 16, 2, 4096 * 6 + 1024, false, "-8");
    let original = fs::read(&fixture.source).unwrap();
    let (_, frames) = fixture.frames();
    for (index, relative) in [(0, 4usize), (1, frames[1].1.payload + 3)] {
        let mut bytes = original.clone();
        bytes[frames[index].0 as usize + relative] ^= 64;
        fs::write(&fixture.source, &bytes).unwrap();
        assert!(splice(&fixture.source, 588, 18000, &mut Vec::new()).is_err());
    }
    // Ordered coverage matters even with intact CRCs: duplicate frame 1 at frame 2.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&original[..frames[2].0 as usize]);
    bytes.extend_from_slice(&frames[1].1.bytes);
    bytes.extend_from_slice(&original[frames[3].0 as usize..]);
    fs::write(&fixture.source, bytes).unwrap();
    assert!(splice(&fixture.source, 0, 18000, &mut Vec::new()).is_err());
    fs::write(&fixture.source, &original).unwrap();
    let shortened = &original[..original.len() - 3];
    fs::write(&fixture.source, shortened).unwrap();
    assert!(splice(&fixture.source, 0, 4096 * 6 + 1024, &mut Vec::new()).is_err());
}

#[test]
fn deterministic_fallback_and_operational_errors() {
    let fixture = Fixture::new(44100, 16, 2, 4096 * 4 + 1024, false, "-0");
    for (start, end) in [(0, 15), (4090, 9000), (0, 8193), (4096, 4100)] {
        assert_eq!(splice(&fixture.source, start, end, &mut Vec::new()), Ok(false));
    }
    for (start, end) in [(1, 1), (2, 1), (0, u64::MAX)] {
        assert!(splice(&fixture.source, start, end, &mut Vec::new()).is_err());
    }
    assert!(splice(&fixture.directory.join("missing"), 0, 1000, &mut Vec::new()).is_err());
    let mut source = fs::read(&fixture.source).unwrap();
    source[18] = 0; source[19] = 0; // invalidate STREAMINFO sample rate
    fs::write(&fixture.source, &source).unwrap();
    assert!(splice(&fixture.source, 0, 1000, &mut Vec::new()).is_err());
    let unsupported = Fixture::new(44100, 8, 1, 10000, false, "-0");
    assert_eq!(splice(&unsupported.source, 0, 8000, &mut Vec::new()), Ok(false));
}

#[test]
fn sink_error_is_propagated() {
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> { Err(std::io::Error::other("synthetic sink failure")) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let fixture = Fixture::new(44100, 16, 1, 10000, false, "-0");
    assert!(splice(&fixture.source, 0, 8192, &mut Broken).unwrap_err().contains("synthetic sink failure"));
}

#[test]
fn checksum_vectors_and_number_limits() {
    assert_eq!(format::crc8(b"123456789"), 0xf4);
    assert_eq!(format::crc16(b"123456789"), 0xfee8);
    // A synthetically valid fixed header with a sample-size mismatch must fail.
    let fixture = Fixture::new(44100, 16, 1, 10000, false, "-0");
    let (stream, frames) = fixture.frames();
    let mut bytes = frames[0].1.bytes.clone();
    bytes[3] = (bytes[3] & !14) | 12; // 24-bit against 16-bit STREAMINFO
    assert!(Frame::read(&mut Cursor::new(bytes), &stream, false).is_err());
}

#[test]
fn bisection_handles_frames_larger_than_256kib_and_end_minus_one_sync() {
    let directory = std::env::temp_dir().join(format!(
        "trackfs-splice-large-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&directory).unwrap();
    let block: usize = 50_000;
    let count = block * 6 + 2000;
    let width = 6usize; // 24-bit stereo
    let mut pcm = Vec::with_capacity(count * width);
    let mut state = 0x9e37_79b9u32;
    for _ in 0..(count * 2) {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        pcm.extend_from_slice(&state.to_le_bytes()[..3]);
    }
    let raw = directory.join("large.raw");
    let source = directory.join("large.flac");
    fs::write(&raw, &pcm).unwrap();
    let result = Command::new("flac")
        .args([
            "--silent",
            "--force",
            "--lax",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
            "--blocksize=50000",
            "--channels=2",
            "--bps=24",
            "--sample-rate=96000",
            "--no-seektable",
            "-0",
        ])
        .arg("-o")
        .arg(&source)
        .arg(&raw)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "encode large-frame fixture: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let fixture = Fixture {
        directory,
        source,
        pcm,
        width,
    };
    let (stream, frames) = fixture.frames();
    assert!(frames.len() >= 7);
    assert!(
        frames[..6].iter().all(|(_, f)| f.bytes.len() > 256 * 1024),
        "expected full frames to exceed 256 KiB"
    );
    // Verify scan() finds a 2-byte sync starting at end - 1.
    let mut reader = BufReader::new(File::open(&fixture.source).unwrap());
    let pos = frames[2].0;
    let found = scan(&mut reader, &stream, pos, pos + 1).unwrap().unwrap();
    assert_eq!(found.0, pos);
    assert_eq!(found.1.sample, frames[2].1.sample);

    // Exercise bisection across multiple >256 KiB frame targets (aligned and unaligned).
    let b = block as u64;
    fixture.check(b, b * 2);
    fixture.check(b * 3, b * 5);
    fixture.check(b * 4 + 123, b * 5 + 456);
    fixture.check(b * 5, count as u64);
}

#[test]
fn mid_stream_0xfff9_and_negative_lpc_shift_return_error() {
    let fixture = Fixture::new(44100, 16, 2, 4096 * 4, false, "-8");
    let original = fs::read(&fixture.source).unwrap();
    let (_, frames) = fixture.frames();

    // Mid-stream 0xFFF9 corruption must return Err (exit 1), not Ok(false) (exit 3).
    let mut mid_corrupt = original.clone();
    mid_corrupt[frames[1].0 as usize + 1] = 0xf9;
    let mid_path = fixture.directory.join("mid-fff9.flac");
    fs::write(&mid_path, &mid_corrupt).unwrap();
    assert!(splice(&mid_path, 0, 4096 * 3, &mut Vec::new()).is_err());

    // Frame 0 with 0xFFF9 remains unsupported (Ok(false), exit 3).
    let mut first_var = original.clone();
    first_var[frames[0].0 as usize + 1] = 0xf9;
    let first_path = fixture.directory.join("first-fff9.flac");
    fs::write(&first_path, &first_var).unwrap();
    assert_eq!(splice(&first_path, 0, 4096 * 2, &mut Vec::new()), Ok(false));

    // Negative 5-bit LPC quantization shift (>= 16) must be rejected as Invalid.
    let stream = Stream {
        rate: 44100,
        channels: 1,
        depth: 16,
        total: 192,
        block: 192,
        audio: 0,
        file_len: 100,
        seekpoint: None,
    };
    let mut raw_frame = vec![0xff, 0xf8, 0x19, 0x08, 0x00];
    raw_frame.push(format::crc8(&raw_frame));
    // Subframe header: zero=0, kind=32 (LPC order 1), wasted=0 -> 0x40.
    // Warm-up sample (16 bits) = 0x00, 0x00.
    // Precision (4 bits) = 7 (8-bit), shift (5 bits) = 16 (0b10000, negative) -> 0x78, 0x00.
    raw_frame.extend_from_slice(&[0x40, 0x00, 0x00, 0x78, 0x00]);
    match Frame::read(&mut Cursor::new(raw_frame), &stream, false) {
        Err(Failure::Invalid(msg)) => {
            assert!(msg.contains("negative LPC quantization shift"), "{msg}")
        }
        Err(Failure::Unsupported) => {
            panic!("expected Invalid for negative LPC shift, got Unsupported")
        }
        Ok(_) => panic!("expected Invalid for negative LPC shift, got Ok"),
    }
}

#[test]
fn fallback_on_non_flac_magic_and_multichannel() {
    let fixture = Fixture::new(44100, 16, 3, 10000, false, "-0");
    assert_eq!(
        splice(&fixture.source, 0, 8000, &mut Vec::new()),
        Ok(false)
    );
    let non_flac = fixture.directory.join("not-flac.bin");
    fs::write(&non_flac, b"OggS\0\0\0\0not a flac stream").unwrap();
    assert_eq!(splice(&non_flac, 0, 1000, &mut Vec::new()), Ok(false));
}

#[test]
fn seektable_gap_over_64_blocks_falls_back_to_bisection() {
    let fixture = Fixture::new(44100, 16, 2, 4096 * 90 + 1024, true, "-0");
    let target = 4096 * 75;
    let mut reader = BufReader::new(File::open(&fixture.source).unwrap());
    let stream = Stream::read(&mut reader, target).unwrap();
    let (seek_sample, _) = stream.seekpoint.expect("expected SEEKTABLE entry");
    assert!(
        target - seek_sample > u64::from(stream.block) * 64,
        "expected SEEKTABLE gap > 64 blocks"
    );
    fixture.check(target + 123, 4096 * 85 + 456);
}

#[test]
fn boundary_decode_constant_and_wasted_bits_parity() {
    let count = 4096 * 3 + 512;
    // CONSTANT subframes: silence (0) and nonzero signed constant tone.
    for &(depth, channels, level, left_val, right_val) in &[
        (16u8, 1u8, "-0", 0i32, 0i32),
        (16, 2, "-8", -12_345, 23_456),
        (24, 1, "-8", -2_345_678, 0),
        (24, 2, "-0", 0, 0),
        (24, 2, "-8", -5_555_555, 6_666_666),
    ] {
        let bytes_per_sample = usize::from(depth / 8);
        let mut pcm = Vec::with_capacity(count * usize::from(channels) * bytes_per_sample);
        for _ in 0..count {
            pcm.extend_from_slice(&left_val.to_le_bytes()[..bytes_per_sample]);
            if channels == 2 {
                pcm.extend_from_slice(&right_val.to_le_bytes()[..bytes_per_sample]);
            }
        }
        let fixture = Fixture::from_pcm(44100, depth, channels, pcm, false, level);
        let (_, frames) = fixture.frames();
        let kind = (frames[0].1.bytes[frames[0].1.payload] >> 1) & 0x3f;
        assert_eq!(kind, 0, "expected CONSTANT subframe for constant fixture");
        fixture.check(321, 4096 * 2 + 654);
        fixture.check(100, 1900);
    }

    // Wasted-bits PCM: every sample shifted left by 4 bits (positive & negative).
    for &(depth, channels, level) in &[
        (16u8, 1u8, "-0"),
        (16, 2, "-8"),
        (24, 1, "-0"),
        (24, 2, "-8"),
    ] {
        let bytes_per_sample = usize::from(depth / 8);
        let mask = if depth == 16 { 0x07ff } else { 0x7_ffff };
        let bias = if depth == 16 { 0x0400 } else { 0x4_0000 };
        let mut pcm = Vec::with_capacity(count * usize::from(channels) * bytes_per_sample);
        let mut state = 0x5a17_c3b1u32;
        for sample in 0..count {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let base = if sample < 4096 {
                (((sample as i32 * 13) & mask) - bias) << 4
            } else {
                (((state as i32) & mask) - bias) << 4
            };
            pcm.extend_from_slice(&base.to_le_bytes()[..bytes_per_sample]);
            if channels == 2 {
                let right = (((base >> 4) ^ 0x15) - 7) << 4;
                pcm.extend_from_slice(&right.to_le_bytes()[..bytes_per_sample]);
            }
        }
        let fixture = Fixture::from_pcm(48000, depth, channels, pcm, false, level);
        let (_, frames) = fixture.frames();
        assert_eq!(
            frames[0].1.bytes[frames[0].1.payload] & 1,
            1,
            "expected wasted-bits flag on shifted PCM fixture"
        );
        fixture.check(333, 4096 * 2 + 777);
        fixture.check(4096 + 50, 4096 + 1500);
    }
}

#[test]
fn boundary_decode_fixed_lpc_and_stereo_decorrelation_parity() {
    let block = 4096usize;
    let count = block * 5 + 900;
    for &(depth, channels, level) in &[
        (16u8, 1u8, "-0"),
        (16, 1, "-8"),
        (16, 2, "-0"),
        (16, 2, "-8"),
        (24, 1, "-0"),
        (24, 1, "-8"),
        (24, 2, "-0"),
        (24, 2, "-8"),
    ] {
        let bytes_per_sample = usize::from(depth / 8);
        let min_v = -(1i32 << (depth - 1));
        let max_v = (1i32 << (depth - 1)) - 1;
        let mut pcm = Vec::with_capacity(count * usize::from(channels) * bytes_per_sample);
        let mut state = 0x243f_6a88u32;
        for i in 0..count {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let frame_idx = i / block;
            let pos = (i % block) as i32;
            let (left, right) = match frame_idx {
                // Correlated stereo with even and odd side differences (mid-side).
                0 => {
                    let base = ((pos * 29) & 0x3fff) - 0x2000;
                    let delta = (pos % 7) - 3;
                    (base, base + delta)
                }
                // Simple left, complex right (encourages left-side).
                1 => {
                    let l = (pos & 63) - 32;
                    let r = l + (((state >> 20) as i32 & 0x7ff) - 0x400);
                    (l, r)
                }
                // Complex left, simple right (encourages right-side).
                2 => {
                    let r = ((pos * 3) & 127) - 64;
                    let l = r + (((state >> 20) as i32 & 0x7ff) - 0x400);
                    (l, r)
                }
                // Full-scale extremes (tests exact bit-depth boundary & 17/25-bit side).
                3 => {
                    if i % 2 == 0 {
                        (min_v, max_v)
                    } else {
                        (max_v, min_v)
                    }
                }
                // Incompressible pseudo-random noise (encourages VERBATIM/LPC).
                4 => {
                    let l = ((state as i32) >> (32 - depth)).clamp(min_v, max_v);
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    let r = ((state as i32) >> (32 - depth)).clamp(min_v, max_v);
                    (l, r)
                }
                // Short final frame ramp.
                _ => {
                    let v = (pos * 19 - 5000).clamp(min_v, max_v);
                    (v, (-v).clamp(min_v, max_v))
                }
            };
            pcm.extend_from_slice(&left.to_le_bytes()[..bytes_per_sample]);
            if channels == 2 {
                pcm.extend_from_slice(&right.to_le_bytes()[..bytes_per_sample]);
            }
        }
        let fixture = Fixture::from_pcm(44100, depth, channels, pcm, false, level);
        fixture.check(137, (block * 2 + 511) as u64);
        fixture.check((block * 2 + 73) as u64, (block * 4 + 219) as u64);
        fixture.check((block * 3 + 17) as u64, (block * 3 + 999) as u64);
        fixture.check((block * 4 + 400) as u64, (count - 33) as u64);
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    acc: u8,
    used: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            acc: 0,
            used: 0,
        }
    }

    fn write_bits(&mut self, value: u64, count: u32) {
        for bit in (0..count).rev() {
            self.acc = (self.acc << 1) | (((value >> bit) & 1) as u8);
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.acc);
                self.acc = 0;
                self.used = 0;
            }
        }
    }

    fn write_signed(&mut self, value: i64, count: u32) {
        let mask = if count == 64 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        self.write_bits((value as u64) & mask, count);
    }

    fn write_unary(&mut self, zeros: u64) {
        for _ in 0..zeros {
            self.write_bits(0, 1);
        }
        self.write_bits(1, 1);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used > 0 {
            self.acc <<= 8 - self.used;
            self.bytes.push(self.acc);
        }
        self.bytes
    }
}

#[derive(Clone, Copy)]
enum ResidualMode {
    Rice(u32),
    Rice2(u32),
    RiceEscapeZero,
    RiceEscapeRaw(u32),
    Rice2EscapeZero,
    Rice2EscapeRaw(u32),
}

fn write_subframe_header(bw: &mut BitWriter, kind: u32, wasted: u32) {
    bw.write_bits(0, 1);
    bw.write_bits(u64::from(kind), 6);
    if wasted == 0 {
        bw.write_bits(0, 1);
    } else {
        bw.write_bits(1, 1);
        bw.write_unary(u64::from(wasted - 1));
    }
}

fn write_residuals(bw: &mut BitWriter, residuals: &[i64], mode: ResidualMode) {
    match mode {
        ResidualMode::Rice(param) => {
            bw.write_bits(0, 2); // Rice
            bw.write_bits(0, 4); // partition_order = 0
            bw.write_bits(u64::from(param), 4);
            let mask = (1u64 << param) - 1;
            for &r in residuals {
                let folded = if r >= 0 {
                    (r as u64) << 1
                } else {
                    ((-r - 1) as u64) << 1 | 1
                };
                bw.write_unary(folded >> param);
                if param > 0 {
                    bw.write_bits(folded & mask, param);
                }
            }
        }
        ResidualMode::Rice2(param) => {
            bw.write_bits(1, 2); // Rice2
            bw.write_bits(0, 4);
            bw.write_bits(u64::from(param), 5);
            let mask = (1u64 << param) - 1;
            for &r in residuals {
                let folded = if r >= 0 {
                    (r as u64) << 1
                } else {
                    ((-r - 1) as u64) << 1 | 1
                };
                bw.write_unary(folded >> param);
                if param > 0 {
                    bw.write_bits(folded & mask, param);
                }
            }
        }
        ResidualMode::RiceEscapeZero => {
            bw.write_bits(0, 2);
            bw.write_bits(0, 4);
            bw.write_bits(15, 4);
            bw.write_bits(0, 5);
            assert!(residuals.iter().all(|&r| r == 0));
        }
        ResidualMode::RiceEscapeRaw(raw) => {
            let min_r = -(1i64 << (raw - 1));
            let max_r = (1i64 << (raw - 1)) - 1;
            bw.write_bits(0, 2);
            bw.write_bits(0, 4);
            bw.write_bits(15, 4);
            bw.write_bits(u64::from(raw), 5);
            for &r in residuals {
                assert!((min_r..=max_r).contains(&r), "residual {r} overflows {raw}-bit raw");
                bw.write_signed(r, raw);
            }
        }
        ResidualMode::Rice2EscapeZero => {
            bw.write_bits(1, 2);
            bw.write_bits(0, 4);
            bw.write_bits(31, 5);
            bw.write_bits(0, 5);
            assert!(residuals.iter().all(|&r| r == 0));
        }
        ResidualMode::Rice2EscapeRaw(raw) => {
            let min_r = -(1i64 << (raw - 1));
            let max_r = (1i64 << (raw - 1)) - 1;
            bw.write_bits(1, 2);
            bw.write_bits(0, 4);
            bw.write_bits(31, 5);
            bw.write_bits(u64::from(raw), 5);
            for &r in residuals {
                assert!((min_r..=max_r).contains(&r), "residual {r} overflows {raw}-bit raw");
                bw.write_signed(r, raw);
            }
        }
    }
}

fn write_fixed_subframe(
    bw: &mut BitWriter,
    subframe_depth: u32,
    wasted: u32,
    order: usize,
    samples: &[i64],
    mode: ResidualMode,
) {
    let eff = subframe_depth - wasted;
    write_subframe_header(bw, 8 + order as u32, wasted);
    let shifted: Vec<i64> = samples.iter().map(|&s| s >> wasted).collect();
    for &s in &shifted[..order] {
        bw.write_signed(s, eff);
    }
    let mut residuals = Vec::with_capacity(shifted.len() - order);
    for i in order..shifted.len() {
        let pred = match order {
            0 => 0,
            1 => shifted[i - 1],
            2 => 2 * shifted[i - 1] - shifted[i - 2],
            3 => 3 * shifted[i - 1] - 3 * shifted[i - 2] + shifted[i - 3],
            4 => 4 * shifted[i - 1] - 6 * shifted[i - 2] + 4 * shifted[i - 3] - shifted[i - 4],
            _ => unreachable!(),
        };
        residuals.push(shifted[i] - pred);
    }
    write_residuals(bw, &residuals, mode);
}

fn write_lpc_subframe(
    bw: &mut BitWriter,
    subframe_depth: u32,
    wasted: u32,
    coeffs: &[i64],
    precision: u32,
    shift: u32,
    samples: &[i64],
    mode: ResidualMode,
) {
    let order = coeffs.len();
    let eff = subframe_depth - wasted;
    write_subframe_header(bw, 31 + order as u32, wasted);
    let shifted: Vec<i64> = samples.iter().map(|&s| s >> wasted).collect();
    for &s in &shifted[..order] {
        bw.write_signed(s, eff);
    }
    bw.write_bits(u64::from(precision - 1), 4);
    bw.write_bits(u64::from(shift), 5);
    for &c in coeffs {
        bw.write_signed(c, precision);
    }
    let mut residuals = Vec::with_capacity(shifted.len() - order);
    for i in order..shifted.len() {
        let mut sum = 0i64;
        for (j, &c) in coeffs.iter().enumerate() {
            sum += c * shifted[i - 1 - j];
        }
        residuals.push(shifted[i] - (sum >> shift));
    }
    write_residuals(bw, &residuals, mode);
}

fn build_synthetic_flac(
    rate: u32,
    depth: u8,
    channels: u8,
    block: u16,
    frames: &[(u8, Vec<u8>)],
) -> Vec<u8> {
    let total = (frames.len() as u64) * u64::from(block);
    let mut out = Vec::new();
    let stream = Stream {
        rate,
        channels,
        depth,
        total,
        block,
        audio: 42,
        file_len: 0,
        seekpoint: None,
    };
    stream.write_info(&mut out, total, block, block).unwrap();
    for (idx, (assignment, payload)) in frames.iter().enumerate() {
        assert!(idx < 128 && block <= 256);
        let mut frame = vec![0xff, 0xf8, 0x60, assignment << 4, idx as u8, (block - 1) as u8];
        frame.push(format::crc8(&frame));
        frame.extend_from_slice(payload);
        let crc = format::crc16(&frame);
        frame.extend_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&frame);
    }
    out
}

#[test]
fn synthetic_rfc9639_frames_all_modes_parity_and_validation() {
    let directory = std::env::temp_dir().join(format!(
        "trackfs-splice-synth-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&directory).unwrap();
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("remove synthetic test directory");
        }
    }
    let _guard = Guard(directory.clone());

    let block = 64usize;
    let verify_flac_parity = |name: &str, flac_bytes: &[u8], depth: u8, channels: u8| {
        let src = directory.join(format!("{name}.flac"));
        fs::write(&src, flac_bytes).unwrap();
        let ref_pcm = Command::new("flac")
            .args([
                "--decode",
                "--stdout",
                "--silent",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
            ])
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            ref_pcm.status.success(),
            "flac decode input {name}: {}",
            String::from_utf8_lossy(&ref_pcm.stderr)
        );
        let mut spliced = Vec::new();
        assert_eq!(
            splice(&src, 7, 55, &mut spliced),
            Ok(true),
            "splice failed for {name}"
        );
        let dst = directory.join(format!("{name}-spliced.flac"));
        fs::write(&dst, &spliced).unwrap();
        let got_pcm = Command::new("flac")
            .args([
                "--decode",
                "--stdout",
                "--silent",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
            ])
            .arg(&dst)
            .output()
            .unwrap();
        assert!(
            got_pcm.status.success(),
            "flac decode spliced {name}: {}",
            String::from_utf8_lossy(&got_pcm.stderr)
        );
        let width = usize::from(depth / 8) * usize::from(channels);
        assert_eq!(
            got_pcm.stdout,
            ref_pcm.stdout[7 * width..55 * width],
            "PCM mismatch on synthetic case {name}"
        );
    };

    // 1. Mono 16-bit: CONSTANT (with wasted bits), VERBATIM, FIXED orders 0..=4,
    //    Rice, Rice2, Rice escape raw=0 and raw>0, Rice2 escape raw=0 and raw>0.
    {
        let mut bw = BitWriter::new();
        write_subframe_header(&mut bw, 0, 4);
        bw.write_signed(-321, 12);
        let flac = build_synthetic_flac(44100, 16, 1, block as u16, &[(0, bw.finish())]);
        verify_flac_parity("mono16-const-wasted", &flac, 16, 1);
    }
    {
        let mut bw = BitWriter::new();
        write_subframe_header(&mut bw, 1, 0);
        for i in 0..block {
            bw.write_signed((i as i64 * 997) - 30_000, 16);
        }
        let flac = build_synthetic_flac(44100, 16, 1, block as u16, &[(0, bw.finish())]);
        verify_flac_parity("mono16-verbatim", &flac, 16, 1);
    }
    let mono_signal: Vec<i64> = (0..block)
        .map(|i| {
            let x = i as i64;
            ((x * x * 3 - x * 41 + 120) % 2000) - 1000
        })
        .collect();
    for (order, mode, name) in [
        (0, ResidualMode::Rice(0), "fixed0-rice0"),
        (1, ResidualMode::Rice(3), "fixed1-rice3"),
        (2, ResidualMode::Rice2(5), "fixed2-rice2"),
        (3, ResidualMode::RiceEscapeRaw(15), "fixed3-rice-esc-raw"),
        (4, ResidualMode::Rice2EscapeRaw(16), "fixed4-rice2-esc-raw"),
    ] {
        let mut bw = BitWriter::new();
        write_fixed_subframe(&mut bw, 16, 0, order, &mono_signal, mode);
        let flac = build_synthetic_flac(44100, 16, 1, block as u16, &[(0, bw.finish())]);
        verify_flac_parity(name, &flac, 16, 1);
    }
    // Rice escape raw=0 and Rice2 escape raw=0 (exact zero residuals on linear ramp).
    let ramp: Vec<i64> = (0..block).map(|i| -1000 + (i as i64) * 37).collect();
    for (order, mode, name) in [
        (2, ResidualMode::RiceEscapeZero, "fixed2-rice-esc-zero"),
        (3, ResidualMode::Rice2EscapeZero, "fixed3-rice2-esc-zero"),
    ] {
        let mut bw = BitWriter::new();
        write_fixed_subframe(&mut bw, 16, 0, order, &ramp, mode);
        let flac = build_synthetic_flac(44100, 16, 1, block as u16, &[(0, bw.finish())]);
        verify_flac_parity(name, &flac, 16, 1);
    }

    // 2. Mono 24-bit: LPC with wasted bits (positive & negative) and Rice2.
    {
        let samples24: Vec<i64> = (0..block)
            .map(|i| {
                (((((i as i64) * 1009 - 25_000) ^ ((i as i64) * 37)) & 0x3_ffff) - 0x2_0000) << 4
            })
            .collect();
        let mut bw = BitWriter::new();
        write_lpc_subframe(
            &mut bw,
            24,
            4,
            &[3, -2, 1],
            4,
            1,
            &samples24,
            ResidualMode::Rice2(12),
        );
        let flac = build_synthetic_flac(96000, 24, 1, block as u16, &[(0, bw.finish())]);
        verify_flac_parity("mono24-lpc-wasted-rice2", &flac, 24, 1);
    }

    // 3. Stereo 16-bit & 24-bit across independent (1), left-side (8),
    //    right-side (9), and mid-side (10), including full-scale extremes.
    for &(depth, min_v, max_v, esc_bits) in &[
        (16u8, -32_768i64, 32_767i64, 18u32),
        (24u8, -8_388_608i64, 8_388_607i64, 26u32),
    ] {
        let mut left = Vec::with_capacity(block);
        let mut right = Vec::with_capacity(block);
        for i in 0..block {
            let (l, r) = match i % 5 {
                0 => (min_v, max_v),
                1 => (max_v, min_v),
                2 => (min_v + (i as i64) * 17, min_v + (i as i64) * 17 + 1),
                3 => (-1000 + (i as i64) * 23, -1000 + (i as i64) * 23 - 2),
                _ => ((i as i64) * 131 - 4000, -(i as i64) * 97 + 2500),
            };
            left.push(l);
            right.push(r);
        }
        let side: Vec<i64> = left.iter().zip(&right).map(|(&l, &r)| l - r).collect();
        let mid: Vec<i64> = left.iter().zip(&right).map(|(&l, &r)| (l + r) >> 1).collect();
        let d = u32::from(depth);

        // Assignment 1: independent stereo (LPC + FIXED)
        {
            let mut bw = BitWriter::new();
            write_lpc_subframe(
                &mut bw,
                d,
                0,
                &[2, -1],
                4,
                1,
                &left,
                ResidualMode::Rice2EscapeRaw(esc_bits),
            );
            write_fixed_subframe(
                &mut bw,
                d,
                0,
                1,
                &right,
                ResidualMode::Rice2EscapeRaw(esc_bits),
            );
            let flac = build_synthetic_flac(44100, depth, 2, block as u16, &[(1, bw.finish())]);
            verify_flac_parity(&format!("stereo{depth}-indep"), &flac, depth, 2);
        }
        // Assignment 8: left-side (ch0 = left, ch1 = side with depth + 1)
        {
            let mut bw = BitWriter::new();
            write_lpc_subframe(
                &mut bw,
                d,
                0,
                &[1, 1],
                4,
                1,
                &left,
                ResidualMode::Rice2EscapeRaw(esc_bits),
            );
            write_fixed_subframe(
                &mut bw,
                d + 1,
                0,
                1,
                &side,
                ResidualMode::Rice2EscapeRaw(esc_bits + 1),
            );
            let flac = build_synthetic_flac(44100, depth, 2, block as u16, &[(8, bw.finish())]);
            verify_flac_parity(&format!("stereo{depth}-left-side"), &flac, depth, 2);
        }
        // Assignment 9: right-side (ch0 = side with depth + 1, ch1 = right)
        {
            let mut bw = BitWriter::new();
            write_fixed_subframe(
                &mut bw,
                d + 1,
                0,
                1,
                &side,
                ResidualMode::Rice2EscapeRaw(esc_bits + 1),
            );
            write_lpc_subframe(
                &mut bw,
                d,
                0,
                &[3, -1],
                4,
                1,
                &right,
                ResidualMode::Rice2EscapeRaw(esc_bits),
            );
            let flac = build_synthetic_flac(44100, depth, 2, block as u16, &[(9, bw.finish())]);
            verify_flac_parity(&format!("stereo{depth}-right-side"), &flac, depth, 2);
        }
        // Assignment 10: mid-side (ch0 = mid, ch1 = side with depth + 1)
        {
            let mut bw = BitWriter::new();
            write_lpc_subframe(
                &mut bw,
                d,
                0,
                &[2, -1],
                4,
                1,
                &mid,
                ResidualMode::Rice2EscapeRaw(esc_bits),
            );
            write_fixed_subframe(
                &mut bw,
                d + 1,
                0,
                1,
                &side,
                ResidualMode::Rice2EscapeRaw(esc_bits + 1),
            );
            let flac = build_synthetic_flac(44100, depth, 2, block as u16, &[(10, bw.finish())]);
            verify_flac_parity(&format!("stereo{depth}-mid-side"), &flac, depth, 2);
        }
    }

    // 4. Out-of-range decorrelated sample rejection:
    //    16-bit left-side with left = -32768 and side = 1 => right = -32769 (overflows 16-bit).
    {
        let mut bw = BitWriter::new();
        write_subframe_header(&mut bw, 0, 0);
        bw.write_signed(-32_768, 16);
        write_subframe_header(&mut bw, 0, 0);
        bw.write_signed(1, 17);
        let flac = build_synthetic_flac(44100, 16, 2, block as u16, &[(8, bw.finish())]);
        let path = directory.join("overflow-right.flac");
        fs::write(&path, &flac).unwrap();
        let err = splice(&path, 0, 32, &mut Vec::new()).unwrap_err();
        assert!(
            err.contains("exceeds stream bit depth"),
            "unexpected error for out-of-range sample: {err}"
        );
    }
}

#[test]
fn splice_uses_zero_external_subprocesses() {
    // Non-test splice modules must not reference std::process or spawn any Command.
    for (name, src) in [
        ("src/splice.rs", include_str!("../splice.rs")),
        ("src/splice/format.rs", include_str!("format.rs")),
        ("src/splice/decode.rs", include_str!("decode.rs")),
    ] {
        assert!(
            !src.contains("std::process") && !src.contains("Command::new"),
            "{name} must not invoke external subprocesses"
        );
    }

    // End-to-end splice of a 3-frame mid-side 24-bit stereo FLAC built purely in Rust
    // (zero external `flac` invocations for encoding, splicing, or verification).
    let directory = std::env::temp_dir().join(format!(
        "trackfs-splice-noproc-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&directory).unwrap();
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("remove noproc test directory");
        }
    }
    let _guard = Guard(directory.clone());

    let block = 64usize;
    let mut frames = Vec::new();
    let mut expected_pcm = Vec::new();
    for f in 0..3usize {
        let mut left = Vec::with_capacity(block);
        let mut right = Vec::with_capacity(block);
        for i in 0..block {
            let t = (f * block + i) as i64;
            let l = (t * 4099 - 200_000) << 2;
            let r = l - ((t % 9) - 4);
            left.push(l);
            right.push(r);
            expected_pcm.extend_from_slice(&(l as i32).to_le_bytes()[..3]);
            expected_pcm.extend_from_slice(&(r as i32).to_le_bytes()[..3]);
        }
        let mid: Vec<i64> = left.iter().zip(&right).map(|(&l, &r)| (l + r) >> 1).collect();
        let side: Vec<i64> = left.iter().zip(&right).map(|(&l, &r)| l - r).collect();
        let mut bw = BitWriter::new();
        write_lpc_subframe(&mut bw, 24, 0, &[2, -1], 4, 1, &mid, ResidualMode::Rice2(12));
        write_fixed_subframe(&mut bw, 25, 0, 1, &side, ResidualMode::Rice(3));
        frames.push((10u8, bw.finish()));
    }
    let flac = build_synthetic_flac(96000, 24, 2, block as u16, &frames);
    let src_path = directory.join("pure.flac");
    fs::write(&src_path, &flac).unwrap();

    // Unaligned cut [10..180] exercises head boundary decode (54 samples),
    // interior frame copy (64 samples), and tail boundary decode (52 samples)
    // completely in-process with zero external subprocesses.
    let mut output = Vec::new();
    assert_eq!(splice(&src_path, 10, 180, &mut output), Ok(true));

    // Reconstruct the exact expected FLAC bytes from ground-truth PCM and
    // source frame 1, verifying STREAMINFO, both boundary frames, and the
    // copied interior frame byte-for-byte without invoking `flac`.
    let width = 6usize;
    let mut in_reader = BufReader::new(File::open(&src_path).unwrap());
    let in_stream = Stream::read(&mut in_reader, 0).unwrap();
    let f0 = Frame::read(&mut in_reader, &in_stream, true).unwrap();
    let f1 = Frame::read(&mut in_reader, &in_stream, false).unwrap();
    let f2 = Frame::read(&mut in_reader, &in_stream, false).unwrap();

    assert_eq!(
        decode::decode_slice(&f0, &in_stream, 10, 54).unwrap(),
        expected_pcm[10 * width..64 * width]
    );
    assert_eq!(
        decode::decode_slice(&f2, &in_stream, 0, 52).unwrap(),
        expected_pcm[128 * width..180 * width]
    );

    let mut expected_output = Vec::new();
    in_stream.write_info(&mut expected_output, 170, 52, 64).unwrap();
    format::write_verbatim(
        &mut expected_output,
        &in_stream,
        0,
        54,
        &expected_pcm[10 * width..64 * width],
    )
    .unwrap();
    f1.write(&mut expected_output, 54).unwrap();
    format::write_verbatim(
        &mut expected_output,
        &in_stream,
        118,
        52,
        &expected_pcm[128 * width..180 * width],
    )
    .unwrap();
    assert_eq!(output, expected_output);
}

#[test]
fn flac_is_available_not_silently_skipped() {
    assert!(Command::new("flac").arg("--version").stdout(Stdio::null()).status().unwrap().success());
}
