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
    fn new(rate: u32, depth: u8, channels: u8, count: usize, seektable: bool, level: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("trackfs-splice-{}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&directory).unwrap();
        let source = directory.join("source.flac");
        let raw = directory.join("source.raw");
        let width = usize::from(depth / 8) * usize::from(channels);
        let mut pcm = Vec::with_capacity(count * width);
        let mut state = 0x12345678u32;
        for sample in 0..count {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            // Deterministic non-musical numeric fixture: correlated channels,
            // predictor-friendly regions and pseudo-random full-width samples.
            let value = if sample / 4096 % 3 == 0 { (sample as i32 * 17) & 4095 }
                else if sample / 4096 % 3 == 1 { (state >> 24) as i32 }
                else { state as i32 };
            for channel in 0..channels {
                let bytes = (value.wrapping_add(i32::from(channel) * 3)).to_le_bytes();
                pcm.extend_from_slice(&bytes[..usize::from(depth / 8)]);
            }
        }
        fs::write(&raw, &pcm).unwrap();
        let mut command = Command::new("flac");
        command.args(["--silent", "--force", "--force-raw-format", "--endian=little", "--sign=signed", "--blocksize=4096", level])
            .arg(format!("--channels={channels}")).arg(format!("--bps={depth}"))
            .arg(format!("--sample-rate={rate}"));
        if seektable { command.arg("--seekpoint=8192"); } else { command.arg("--no-seektable"); }
        let result = command.arg("-o").arg(&source).arg(&raw).output().unwrap();
        assert!(result.status.success(), "encode fixture: {}", String::from_utf8_lossy(&result.stderr));
        Self { directory, source, pcm, width }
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
    assert_eq!(process::cli_source(Path::new("-")), Path::new("./-"));
    assert_eq!(process::cli_source(Path::new("a.flac")), Path::new("a.flac"));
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
fn flac_is_available_not_silently_skipped() {
    assert!(Command::new("flac").arg("--version").stdout(Stdio::null()).status().unwrap().success());
}
