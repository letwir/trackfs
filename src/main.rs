use std::fmt::Write as _;
use std::io::{self, Write};
use std::process::ExitCode;

const HELP: &str = "Usage: trackfs-plan RATE TOTAL_SAMPLES START_FRAME...\n\
Plan sample boundaries from absolute CUE frames (75 frames/second).\n\
All values must be unsigned decimal u64 integers; RATE and TOTAL_SAMPLES must be positive.\n\
Starts must increase strictly in both frames and samples and be below TOTAL_SAMPLES.\n\
Sample starts are floor(START_FRAME * RATE / 75).\n\
Output: START<TAB>END per track, END exclusive; last END is TOTAL_SAMPLES.\n\
Options: --help, -h; --version, -V\n";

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

fn main() -> ExitCode {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| "arguments must be UTF-8"))
        .collect::<Result<Vec<_>, _>>();
    let result = match args {
        Ok(args) => run(&args, &mut io::stdout().lock()),
        Err(error) => Err(error.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("trackfs-plan: {error}");
            ExitCode::from(2)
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
    fn reports_stdout_failures() {
        let mut stdout = io::Cursor::new([0u8; 1]);
        assert!(run(&args(&["75", "100", "0"]), &mut stdout).is_err());
    }
}
