mod cue;
#[cfg(unix)]
mod fuse_fs;
mod index;
mod naming;
mod splice;
#[cfg_attr(not(unix), allow(dead_code))]
mod virtual_flac;

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountConfig {
    pub source: PathBuf,
    pub mountpoint: PathBuf,
    pub separator: String,
    pub extension: String,
    pub ignore_tags: String,
    pub keep_album: bool,
    pub title_length: usize,
    pub root_allowed: bool,
    pub index_db: Option<PathBuf>,
    pub reuse_frames: bool,
    pub allow_other: bool,
    pub verbose: bool,
    pub debug: bool,
}

const HELP: &str = "Usage: trackfs-plan RATE TOTAL_SAMPLES START_FRAME...\n\
Plan sample boundaries from absolute CUE frames (75 frames/second).\n\
All values must be unsigned decimal u64 integers; RATE and TOTAL_SAMPLES must be positive.\n\
Starts must increase strictly in both frames and samples and be below TOTAL_SAMPLES.\n\
Sample starts are floor(START_FRAME * RATE / 75).\n\
Output: START<TAB>END per track, END exclusive; last END is TOTAL_SAMPLES.\n\
Options: --help, -h; --version, -V\n\
\n\
trackfs-plan index-init DB\n\
  Initialize a private trusted local SQLite WAL measured-size index (no audio).\n\
trackfs-plan index-put DB KEY GENERATION SIZE\n\
  Atomically store a positive measured byte size; KEY and GENERATION are 64 lowercase SHA-256 hex characters.\n\
  SIZE must fit a positive SQLite signed 64-bit integer. DB must be outside the media root.\n\
  Use a trusted private directory (on Windows, restrict its inherited ACL).\n\
trackfs-plan splice SOURCE START END\n\
  Write raw FLAC for the exclusive sample range [START, END) to stdout.\n\
  Exit: 0 success, 3 unsupported (caller may fall back), 1 operational failure.\n\
trackfs-plan mount [options] SOURCE MOUNT\n\
  Mount a read-only native FUSE filesystem mapping FLAC/WAVE+CUE albums to virtual FLAC tracks.\n\
  Options:\n\
    -s, --separator SEP       Track filename separator (default: \".#-#.\")\n\
    -e, --extension REGEX     Album extension regex (default: \"(?i:\\.flac|\\.wav)\")\n\
    -i, --ignore-tags REGEX   Vorbis tags excluded from tracks (default: \"CUE_TRACK.*\")\n\
    -k, --keep-album          Keep original album files alongside virtual tracks\n\
    -t, --title-length N      Max characters of track title in filename (default: 20)\n\
    --root-allowed            Allow mounting as root (euid 0)\n\
    --index-db DB             Opt-in private SQLite WAL exact-size index outside SOURCE/MOUNT\n\
    --reuse-frames            Accept frame-reuse mode (native zero-copy default)\n\
    --no-allow-other          Do not pass allow_other / auto_unmount FUSE mount options\n\
    -v, --verbose             Enable verbose diagnostic logging\n\
    -d, --debug               Enable debug diagnostic logging\n";

fn decimal(value: &str, name: &str) -> Result<u64, String> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{name} must be an unsigned decimal u64 integer"));
    }
    value
        .parse()
        .map_err(|_| format!("{name} exceeds the u64 range"))
}

fn plan(rate: u64, total: u64, frames: &[u64]) -> Result<Vec<(u64, u64)>, String> {
    if rate == 0 || total == 0 {
        return Err("RATE and TOTAL_SAMPLES must be positive".into());
    }
    if frames.is_empty() {
        return Err("at least one START_FRAME is required".into());
    }

    let mut starts = Vec::with_capacity(frames.len());
    let mut previous_frame = None;
    for &frame in frames {
        if previous_frame.is_some_and(|previous| frame <= previous) {
            return Err("START_FRAME values must be strictly increasing".into());
        }
        // Widen before multiplying so valid u64 inputs do not overflow on 32-bit hosts.
        let samples = u128::from(frame)
            .checked_mul(u128::from(rate))
            .ok_or("frame-to-sample multiplication overflow")?
            / 75;
        let start = u64::try_from(samples).map_err(|_| "sample start exceeds the u64 range")?;
        if start >= total {
            return Err("sample starts must be below TOTAL_SAMPLES".into());
        }
        if starts.last().is_some_and(|&previous| start <= previous) {
            return Err("sample starts must be strictly increasing after rounding".into());
        }
        starts.push(start);
        previous_frame = Some(frame);
    }

    let ends = starts.iter().copied().skip(1).chain(std::iter::once(total));
    Ok(starts.iter().copied().zip(ends).collect())
}

fn output(args: &[String]) -> Result<String, String> {
    if args.len() == 1 {
        match args[0].as_str() {
            "--help" | "-h" => return Ok(HELP.into()),
            "--version" | "-V" => {
                return Ok(format!("trackfs-plan {}\n", env!("CARGO_PKG_VERSION")));
            }
            _ => {}
        }
    }
    if args.len() < 3 {
        return Err("expected RATE TOTAL_SAMPLES START_FRAME... (see --help)".into());
    }
    let rate = decimal(&args[0], "RATE")?;
    let total = decimal(&args[1], "TOTAL_SAMPLES")?;
    let frames = args[2..]
        .iter()
        .map(|value| decimal(value, "START_FRAME"))
        .collect::<Result<Vec<_>, _>>()?;
    let pairs = plan(rate, total, &frames)?;
    let mut text = String::new();
    for (start, end) in pairs {
        writeln!(text, "{start}\t{end}").map_err(|_| "cannot format sample boundaries")?;
    }
    Ok(text)
}

fn run(args: &[String], stdout: &mut impl Write) -> Result<(), String> {
    // No bytes reach stdout until every argument and boundary has been validated.
    let text = output(args)?;
    stdout
        .write_all(text.as_bytes())
        .map_err(|error| format!("cannot write stdout: {error}"))
}

#[derive(Debug)]
struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }

    fn operation(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }
}

fn text<'a>(argument: &'a OsStr, name: &str) -> Result<&'a str, CliError> {
    argument
        .to_str()
        .ok_or_else(|| CliError::usage(format!("{name} must be UTF-8")))
}

fn parse_usize_decimal(value: &str, name: &str) -> Result<usize, CliError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CliError::usage(format!(
            "{name} must be an unsigned decimal integer"
        )));
    }
    value
        .parse::<usize>()
        .map_err(|_| CliError::usage(format!("{name} exceeds the usize range")))
}

fn next_option_value<'a>(
    args: &'a [OsString],
    idx: &mut usize,
    opt: &str,
) -> Result<&'a OsStr, CliError> {
    *idx += 1;
    args.get(*idx)
        .map(OsString::as_os_str)
        .ok_or_else(|| CliError::usage(format!("option {opt} requires a value")))
}

enum MountParse {
    Help,
    Run(MountConfig),
}

fn parse_mount_args(args: &[OsString]) -> Result<MountParse, CliError> {
    let mut separator = naming::DEFAULT_TRACK_SEPARATOR.to_string();
    let mut extension = naming::DEFAULT_ALBUM_EXTENSION.to_string();
    let mut ignore_tags = cue::DEFAULT_IGNORE_TAGS.to_string();
    let mut keep_album = naming::DEFAULT_KEEP_ALBUM;
    let mut title_length = naming::DEFAULT_MAX_TITLE_LEN;
    let mut root_allowed = false;
    let mut index_db: Option<PathBuf> = None;
    let mut reuse_frames = false;
    let mut allow_other = true;
    let mut verbose = false;
    let mut debug = false;
    let mut positionals: Vec<PathBuf> = Vec::new();
    let mut end_of_options = false;

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = &args[idx];
        if !end_of_options {
            if let Some(s) = arg.to_str() {
                if s == "--" {
                    end_of_options = true;
                    idx += 1;
                    continue;
                }
                if s == "-h" || s == "--help" {
                    return Ok(MountParse::Help);
                }
                if s == "-k" || s == "--keep-album" {
                    keep_album = true;
                    idx += 1;
                    continue;
                }
                if s == "--root-allowed" {
                    root_allowed = true;
                    idx += 1;
                    continue;
                }
                if s == "--reuse-frames" {
                    reuse_frames = true;
                    idx += 1;
                    continue;
                }
                if s == "--no-allow-other" {
                    allow_other = false;
                    idx += 1;
                    continue;
                }
                if s == "-v" || s == "--verbose" {
                    verbose = true;
                    idx += 1;
                    continue;
                }
                if s == "-d" || s == "--debug" {
                    debug = true;
                    idx += 1;
                    continue;
                }
                if s == "-s" || s == "--separator" {
                    let val = next_option_value(args, &mut idx, s)?;
                    separator = text(val, s)?.to_string();
                    idx += 1;
                    continue;
                }
                if let Some(val) = s.strip_prefix("--separator=") {
                    separator = val.to_string();
                    idx += 1;
                    continue;
                }
                if s == "-e" || s == "--extension" {
                    let val = next_option_value(args, &mut idx, s)?;
                    extension = text(val, s)?.to_string();
                    idx += 1;
                    continue;
                }
                if let Some(val) = s.strip_prefix("--extension=") {
                    extension = val.to_string();
                    idx += 1;
                    continue;
                }
                if s == "-i" || s == "--ignore-tags" {
                    let val = next_option_value(args, &mut idx, s)?;
                    ignore_tags = text(val, s)?.to_string();
                    idx += 1;
                    continue;
                }
                if let Some(val) = s.strip_prefix("--ignore-tags=") {
                    ignore_tags = val.to_string();
                    idx += 1;
                    continue;
                }
                if s == "-t" || s == "--title-length" {
                    let val = next_option_value(args, &mut idx, s)?;
                    title_length = parse_usize_decimal(text(val, s)?, "--title-length")?;
                    idx += 1;
                    continue;
                }
                if let Some(val) = s.strip_prefix("--title-length=") {
                    title_length = parse_usize_decimal(val, "--title-length")?;
                    idx += 1;
                    continue;
                }
                if s == "--index-db" {
                    let val = next_option_value(args, &mut idx, s)?;
                    index_db = Some(PathBuf::from(val));
                    idx += 1;
                    continue;
                }
                if let Some(val) = s.strip_prefix("--index-db=") {
                    index_db = Some(PathBuf::from(val));
                    idx += 1;
                    continue;
                }
                if s.starts_with('-') && s.len() > 1 {
                    return Err(CliError::usage(format!(
                        "unknown mount option '{s}' (see --help)"
                    )));
                }
            }
        }
        positionals.push(PathBuf::from(arg));
        idx += 1;
    }

    if positionals.len() != 2 {
        return Err(CliError::usage(
            "expected mount [options] SOURCE MOUNT (see --help)",
        ));
    }

    // Validate regular expressions up front so bad patterns fail with usage exit code 2.
    naming::NamingConfig::new(
        &separator,
        title_length,
        &extension,
        keep_album,
        naming::DEFAULT_TRACK_EXTENSION,
    )
    .map_err(|e| CliError::usage(format!("invalid --extension regex: {e}")))?;
    cue::compile_ignore_tags_regex(&ignore_tags)
        .map_err(|e| CliError::usage(format!("invalid --ignore-tags regex: {e}")))?;

    let mut pos_iter = positionals.into_iter();
    let source = pos_iter.next().expect("checked 2 positionals");
    let mountpoint = pos_iter.next().expect("checked 2 positionals");

    Ok(MountParse::Run(MountConfig {
        source,
        mountpoint,
        separator,
        extension,
        ignore_tags,
        keep_album,
        title_length,
        root_allowed,
        index_db,
        reuse_frames,
        allow_other,
        verbose,
        debug,
    }))
}

fn dispatch(args: &[OsString], stdout: &mut impl Write) -> Result<u8, CliError> {
    match args.first().and_then(|argument| argument.to_str()) {
        Some("mount") => {
            match parse_mount_args(&args[1..])? {
                MountParse::Help => {
                    stdout
                        .write_all(HELP.as_bytes())
                        .map_err(|error| CliError::operation(format!("cannot write stdout: {error}")))?;
                    stdout
                        .flush()
                        .map_err(|error| CliError::operation(format!("cannot flush stdout: {error}")))?;
                    return Ok(0);
                }
                MountParse::Run(config) => {
                    #[cfg(unix)]
                    {
                        if unsafe { libc::geteuid() } == 0 && !config.root_allowed {
                            return Err(CliError::operation(
                                "refusing to run with root permissions without --root-allowed",
                            ));
                        }
                        fuse_fs::mount(config).map_err(CliError::operation)?;
                        return Ok(0);
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = config;
                        return Err(CliError::operation(
                            "mount subcommand is only supported on Unix systems",
                        ));
                    }
                }
            }
        }
        Some("index-init") => {
            if args.len() != 2 {
                return Err(CliError::usage("expected index-init DB (see --help)"));
            }
            index::init(Path::new(&args[1])).map_err(CliError::operation)?;
        }
        Some("index-put") => {
            if args.len() != 5 {
                return Err(CliError::usage(
                    "expected index-put DB KEY GENERATION SIZE (see --help)",
                ));
            }
            let key = text(&args[2], "KEY")?;
            let generation = text(&args[3], "GENERATION")?;
            let size = decimal(text(&args[4], "SIZE")?, "SIZE").map_err(CliError::usage)?;
            index::put(Path::new(&args[1]), key, generation, size).map_err(CliError::operation)?;
        }
        Some("splice") => {
            if args.len() != 4 {
                return Err(CliError::usage(
                    "expected splice SOURCE START END (see --help)",
                ));
            }
            let start = decimal(text(&args[2], "START")?, "START").map_err(CliError::usage)?;
            let end = decimal(text(&args[3], "END")?, "END").map_err(CliError::usage)?;
            return match splice::splice(Path::new(&args[1]), start, end, stdout)
                .map_err(CliError::operation)?
            {
                true => {
                    stdout.flush().map_err(|error| {
                        CliError::operation(format!("cannot flush stdout: {error}"))
                    })?;
                    Ok(0)
                }
                false => Ok(3),
            };
        }
        _ => {
            let args = args
                .iter()
                .map(|argument| text(argument, "arguments").map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()?;
            run(&args, stdout).map_err(CliError::usage)?;
            stdout
                .flush()
                .map_err(|error| CliError::usage(format!("cannot flush stdout: {error}")))?;
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    match dispatch(&args, &mut io::stdout().lock()) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("trackfs-plan: {}", error.message);
            ExitCode::from(error.code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn exact_sample_boundaries_and_final_remainder() {
        assert_eq!(
            output(&args(&["96000", "96001", "0", "2"])).unwrap(),
            "0\t2560\n2560\t96001\n"
        );
    }

    #[test]
    fn nonmultiple_rate_floors_absolute_frames_without_drift() {
        assert_eq!(
            plan(100, 200, &[0, 1, 2, 3, 75]).unwrap(),
            vec![(0, 1), (1, 2), (2, 4), (4, 100), (100, 200)]
        );
    }

    #[test]
    fn handles_more_than_32_bits_without_usize_sample_math() {
        assert_eq!(
            plan(4_800_000_000, 10_000_000_000, &[0, 75]).unwrap(),
            vec![(0, 4_800_000_000), (4_800_000_000, 10_000_000_000)]
        );
        assert_eq!(
            plan(75, u64::MAX, &[u64::MAX - 1]).unwrap(),
            vec![(u64::MAX - 1, u64::MAX)]
        );
    }

    #[test]
    fn widens_multiplication_before_division() {
        assert_eq!(
            plan(u64::MAX, u64::MAX, &[0, 74]).unwrap(),
            vec![
                (0, 18_200_787_486_060_090_926),
                (18_200_787_486_060_090_926, u64::MAX)
            ]
        );
        assert!(plan(u64::MAX, u64::MAX, &[u64::MAX]).is_err());
    }

    #[test]
    fn allows_nonzero_first_start() {
        assert_eq!(plan(75, 100, &[10]).unwrap(), vec![(10, 100)]);
    }

    #[test]
    fn rejects_empty_zero_nonmonotonic_and_out_of_bounds() {
        for (rate, total, frames) in [
            (0, 100, vec![0]),
            (75, 0, vec![0]),
            (75, 100, vec![]),
            (75, 100, vec![0, 0]),
            (75, 100, vec![2, 1]),
            (75, 100, vec![0, 100]),
            (75, 100, vec![101]),
            (1, 100, vec![0, 1]),
        ] {
            assert!(plan(rate, total, &frames).is_err());
        }
    }

    #[test]
    fn invalid_arguments_never_write_partial_output() {
        for values in [
            vec![],
            vec!["75", "100"],
            vec!["75", "100", "0", "100"],
            vec!["75", "100", "0", "2", "1"],
            vec!["75", "100", "0", "bad"],
            vec!["0", "100", "0"],
            vec!["75", "0", "0"],
            vec!["1", "100", "0", "1"],
            vec!["18446744073709551616", "100", "0"],
            vec!["75", "100", "-1"],
            vec!["75", "100", "+1"],
            vec!["75", "100", ""],
            vec!["75", "100", "1.5"],
            vec!["75", "100", " 1"],
            vec!["75", "100", "--help"],
            vec!["--help", "extra"],
        ] {
            let mut stdout = Vec::new();
            assert!(run(&args(&values), &mut stdout).is_err(), "{values:?}");
            assert!(stdout.is_empty(), "{values:?}");
        }
    }

    #[test]
    fn help_and_version_are_standalone_options() {
        for option in ["--help", "-h"] {
            assert!(output(&args(&[option])).unwrap().starts_with("Usage:"));
        }
        for option in ["--version", "-V"] {
            assert_eq!(
                output(&args(&[option])).unwrap(),
                format!("trackfs-plan {}\n", env!("CARGO_PKG_VERSION"))
            );
        }
    }

    #[test]
    fn command_dispatch_preserves_planner_help_and_usage_errors() {
        let mut stdout = Vec::new();
        let planner = ["75", "100", "0"].map(OsString::from);
        assert_eq!(dispatch(&planner, &mut stdout).unwrap(), 0);
        assert_eq!(stdout, b"0\t100\n");
        stdout.clear();
        assert_eq!(
            dispatch(&[OsString::from("--help")], &mut stdout).unwrap(),
            0
        );
        let help = String::from_utf8(stdout).unwrap();
        for command in [
            "index-init DB",
            "index-put DB KEY GENERATION SIZE",
            "splice SOURCE START END",
        ] {
            assert!(help.contains(command));
        }
        for values in [
            vec!["index-init"],
            vec!["index-init", "db", "extra"],
            vec!["index-put", "db", "key"],
            vec!["splice", "source", "0"],
            vec!["splice", "source", "-1", "2"],
            vec!["splice", "source", "0", "bad"],
        ] {
            let mut stdout = Vec::new();
            let arguments = values.iter().map(OsString::from).collect::<Vec<_>>();
            assert_eq!(dispatch(&arguments, &mut stdout).unwrap_err().code, 2);
            assert!(stdout.is_empty());
        }
    }

    #[test]
    fn index_dispatch_has_no_stdout_and_round_trips_os_paths() {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).expect("remove CLI test directory");
            }
        }
        let directory = Directory(std::env::temp_dir().join(format!(
            "trackfs-index-cli-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let name = OsString::from("measured 非ASCII.sqlite");
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStringExt;
            let mut bytes = name.into_vec();
            bytes.push(0xff);
            OsString::from_vec(bytes)
        };
        let path = directory.0.join(name).into_os_string();
        let mut stdout = Vec::new();
        assert_eq!(
            dispatch(&["index-init".into(), path.clone()], &mut stdout).unwrap(),
            0
        );
        let key = "a".repeat(64);
        let generation = "b".repeat(64);
        let mut arguments = vec![
            "index-put".into(),
            path.clone(),
            key.into(),
            generation.into(),
            "42".into(),
        ];
        assert_eq!(dispatch(&arguments, &mut stdout).unwrap(), 0);
        assert_eq!(
            dispatch(&["index-init".into(), path.clone()], &mut stdout).unwrap(),
            0
        );
        arguments[4] = "0".into();
        assert_eq!(dispatch(&arguments, &mut stdout).unwrap_err().code, 1);
        assert!(stdout.is_empty());
        let connection = rusqlite::Connection::open(Path::new(&path)).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT size FROM track_sizes", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            42
        );
    }

    #[test]
    fn splice_dispatch_exit_codes_zero_three_and_one() {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).expect("remove splice CLI test directory");
            }
        }
        let directory = Directory(std::env::temp_dir().join(format!(
            "trackfs-splice-cli-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
        std::fs::create_dir(&directory.0).unwrap();

        let raw = directory.0.join("sample.raw");
        let flac_path = directory.0.join("sample.flac");
        let pcm = vec![0u8; 4096 * 2 * 2]; // 8192 samples, 16-bit mono
        std::fs::write(&raw, &pcm).unwrap();
        let encoded = std::process::Command::new("flac")
            .args([
                "--silent",
                "--force",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                "--blocksize=4096",
                "--channels=1",
                "--bps=16",
                "--sample-rate=44100",
                "--no-seektable",
                "-0",
            ])
            .arg("-o")
            .arg(&flac_path)
            .arg(&raw)
            .output()
            .unwrap();
        assert!(
            encoded.status.success(),
            "encode CLI splice fixture: {}",
            String::from_utf8_lossy(&encoded.stderr)
        );

        // Exit 0: valid splice writes FLAC to stdout.
        let mut stdout = Vec::new();
        assert_eq!(
            dispatch(
                &[
                    "splice".into(),
                    flac_path.clone().into_os_string(),
                    "0".into(),
                    "4096".into(),
                ],
                &mut stdout,
            )
            .unwrap(),
            0
        );
        assert!(stdout.starts_with(b"fLaC"));

        // Exit 3: unsupported cut (<16 samples) and non-FLAC magic request fallback.
        stdout.clear();
        assert_eq!(
            dispatch(
                &[
                    "splice".into(),
                    flac_path.clone().into_os_string(),
                    "0".into(),
                    "10".into(),
                ],
                &mut stdout,
            )
            .unwrap(),
            3
        );
        let non_flac = directory.0.join("not-flac.bin");
        std::fs::write(&non_flac, b"RIFF\0\0\0\0WAVE").unwrap();
        stdout.clear();
        assert_eq!(
            dispatch(
                &[
                    "splice".into(),
                    non_flac.into_os_string(),
                    "0".into(),
                    "100".into(),
                ],
                &mut stdout,
            )
            .unwrap(),
            3
        );

        // Exit 1: operational failure (empty/reversed range, corrupt FLAC, missing file).
        stdout.clear();
        assert_eq!(
            dispatch(
                &[
                    "splice".into(),
                    flac_path.into_os_string(),
                    "100".into(),
                    "100".into(),
                ],
                &mut stdout,
            )
            .unwrap_err()
            .code,
            1
        );
        let corrupt = directory.0.join("corrupt.flac");
        std::fs::write(&corrupt, b"fLaC\x80\x00\x00\x22bad").unwrap();
        assert_eq!(
            dispatch(
                &[
                    "splice".into(),
                    corrupt.into_os_string(),
                    "0".into(),
                    "100".into(),
                ],
                &mut stdout,
            )
            .unwrap_err()
            .code,
            1
        );
        let missing = directory.0.join("missing.flac");
        assert_eq!(
            dispatch(
                &[
                    "splice".into(),
                    missing.into_os_string(),
                    "0".into(),
                    "100".into(),
                ],
                &mut stdout,
            )
            .unwrap_err()
            .code,
            1
        );
    }

    #[test]
    fn reports_stdout_failures() {
        let mut stdout = io::Cursor::new([0u8; 1]);
        assert!(run(&args(&["75", "100", "0"]), &mut stdout).is_err());
    }

    #[test]
    fn mount_cli_parsing_defaults_options_and_errors() {
        let parsed = match parse_mount_args(&[OsString::from("/src"), OsString::from("/mnt")]).unwrap() {
            MountParse::Run(cfg) => cfg,
            MountParse::Help => panic!("expected Run"),
        };
        assert_eq!(parsed.source, PathBuf::from("/src"));
        assert_eq!(parsed.mountpoint, PathBuf::from("/mnt"));
        assert_eq!(parsed.separator, naming::DEFAULT_TRACK_SEPARATOR);
        assert_eq!(parsed.extension, naming::DEFAULT_ALBUM_EXTENSION);
        assert_eq!(parsed.ignore_tags, cue::DEFAULT_IGNORE_TAGS);
        assert!(!parsed.keep_album);
        assert_eq!(parsed.title_length, naming::DEFAULT_MAX_TITLE_LEN);
        assert!(!parsed.root_allowed);
        assert_eq!(parsed.index_db, None);
        assert!(!parsed.reuse_frames);
        assert!(parsed.allow_other);
        assert!(!parsed.verbose);
        assert!(!parsed.debug);

        let full_args: Vec<OsString> = [
            "-s",
            "._.",
            "-e",
            r"(?i:\.flac)",
            "-i",
            "COMMENT|CUE_.*",
            "-k",
            "-t",
            "32",
            "--root-allowed",
            "--index-db",
            "/var/tmp/idx.db",
            "--reuse-frames",
            "--no-allow-other",
            "-v",
            "-d",
            "--",
            "-weird-src",
            "/mnt/out",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let cfg = match parse_mount_args(&full_args).unwrap() {
            MountParse::Run(cfg) => cfg,
            MountParse::Help => panic!("expected Run"),
        };
        assert_eq!(cfg.separator, "._.");
        assert_eq!(cfg.extension, r"(?i:\.flac)");
        assert_eq!(cfg.ignore_tags, "COMMENT|CUE_.*");
        assert!(cfg.keep_album);
        assert_eq!(cfg.title_length, 32);
        assert!(cfg.root_allowed);
        assert_eq!(cfg.index_db, Some(PathBuf::from("/var/tmp/idx.db")));
        assert!(cfg.reuse_frames);
        assert!(!cfg.allow_other);
        assert!(cfg.verbose);
        assert!(cfg.debug);
        assert_eq!(cfg.source, PathBuf::from("-weird-src"));
        assert_eq!(cfg.mountpoint, PathBuf::from("/mnt/out"));

        let eq_args: Vec<OsString> = [
            "--separator=--",
            "--extension=\\.wav",
            "--ignore-tags=FOO",
            "--title-length=0",
            "--index-db=/tmp/sizes.sqlite",
            "src",
            "mnt",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let eq_cfg = match parse_mount_args(&eq_args).unwrap() {
            MountParse::Run(cfg) => cfg,
            MountParse::Help => panic!("expected Run"),
        };
        assert_eq!(eq_cfg.separator, "--");
        assert_eq!(eq_cfg.extension, r"\.wav");
        assert_eq!(eq_cfg.ignore_tags, "FOO");
        assert_eq!(eq_cfg.title_length, 0);
        assert_eq!(eq_cfg.index_db, Some(PathBuf::from("/tmp/sizes.sqlite")));

        let mut stdout = Vec::new();
        assert_eq!(
            dispatch(&[OsString::from("mount"), OsString::from("--help")], &mut stdout).unwrap(),
            0
        );
        let help = String::from_utf8(stdout).unwrap();
        assert!(help.contains("trackfs-plan mount [options] SOURCE MOUNT"));
        assert!(help.contains("--no-allow-other"));

        for bad in [
            vec!["mount"],
            vec!["mount", "/only-source"],
            vec!["mount", "/a", "/b", "/c"],
            vec!["mount", "--unknown", "/a", "/b"],
            vec!["mount", "-t", "abc", "/a", "/b"],
            vec!["mount", "-t", "-1", "/a", "/b"],
            vec!["mount", "-s"],
            vec!["mount", "--index-db"],
            vec!["mount", "-e", "[invalid", "/a", "/b"],
            vec!["mount", "-i", "(invalid", "/a", "/b"],
        ] {
            let mut out = Vec::new();
            let argv: Vec<OsString> = bad.iter().map(OsString::from).collect();
            assert_eq!(
                dispatch(&argv, &mut out).unwrap_err().code,
                2,
                "expected usage error for {bad:?}"
            );
            assert!(out.is_empty());
        }
    }
}
