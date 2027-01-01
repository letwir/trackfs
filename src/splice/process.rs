use super::format::Stream;
use super::{invalid, io, Result};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn cli_source(source: &Path) -> &Path {
    if source == Path::new("-") {
        Path::new("./-")
    } else {
        source
    }
}

// The decoder's output is capped before allocation; a timeout kills and reaps
// the child and joins its stdout reader on every return path. No shell, stdin,
// stderr buffering, or decode-through-errors flag is involved.
pub(super) fn decode(source: &Path, start: u64, end: u64, stream: &Stream) -> Result<Vec<u8>> {
    let expected = (end - start).checked_mul(u64::from(stream.channels))
        .and_then(|n| n.checked_mul(u64::from(stream.depth / 8)))
        .and_then(|n| usize::try_from(n).ok()).ok_or_else(|| invalid("boundary PCM size overflow"))?;
    if expected > 65535 * 2 * 3 {
        return Err(invalid("boundary decode exceeds one source block"));
    }
    let mut child = Command::new("flac")
        .args(["--decode", "--stdout", "--silent", "--force-raw-format", "--endian=little", "--sign=signed"])
        .arg(format!("--skip={start}"))
        .arg(format!("--until={end}"))
        .arg("--").arg(cli_source(source))
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|e| invalid(format!("spawn boundary FLAC decoder: {e}")))?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            stop(&mut child)?;
            return Err(invalid("boundary FLAC decoder stdout unavailable"));
        }
    };
    let handle = match thread::Builder::new().name("flac-boundary-stdout".into()).spawn(move || {
        let mut bytes = Vec::with_capacity(expected + 1);
        stdout.take((expected + 1) as u64).read_to_end(&mut bytes).map(|_| bytes)
    }) {
        Ok(handle) => handle,
        Err(error) => {
            stop(&mut child)?;
            return Err(invalid(format!("spawn boundary reader: {error}")));
        }
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => break stop(&mut child).and_then(|_| Err(invalid("boundary FLAC decoder timed out"))),
            Err(error) => break stop(&mut child).and_then(|_| Err(io(error))),
        }
    };
    let bytes = handle.join().map_err(|_| invalid("boundary reader panicked"))?.map_err(io)?;
    let status = status?;
    if !status.success() {
        return Err(invalid(format!("boundary FLAC decoder failed: {status}")));
    }
    if bytes.len() != expected {
        return Err(invalid("boundary FLAC decoder returned an unexpected PCM length"));
    }
    Ok(bytes)
}

fn stop(child: &mut Child) -> Result<()> {
    // A concurrent exit can race kill; always wait before reporting kill errors.
    let killed = child.kill();
    let status = child.wait().map_err(io)?;
    if let Err(error) = killed {
        if !status.success() {
            return Err(invalid(format!("terminate boundary decoder: {error}; {status}")));
        }
    }
    Ok(())
}
