use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::{
    CALL_GRAPH_REPORT_MODE, LIVE_SYMBOLIZATION, PERF_EVENT, PERF_SAMPLE_PERIOD, attach_call_paths,
    parse_folded_call_paths, parse_perf_rows, redact_live_symbol,
};
use crate::capture::{ensure_not_interrupted, terminate_process};
use crate::contract::HotspotsDocument;
use crate::live_capture::CpuEvidenceState;

const PERF_WAIT_LIMIT: Duration = Duration::from_secs(2);
const MAX_LIVE_REPORT_BYTES: usize = 1024 * 1024;
const MAX_RAW_PERF_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) struct LivePerf {
    process: PerfProcess,
    diagnostics: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    scratch: tempfile::TempDir,
    stop: Instant,
}

impl LivePerf {
    pub(crate) fn start(pid: u32, duration: Duration) -> Result<Self, CpuEvidenceState> {
        let scratch = tempfile::tempdir().map_err(|_| CpuEvidenceState::ScratchUnavailable)?;
        let mut command = perf_command();
        command.args([
            "record",
            "--quiet",
            "--no-buildid-cache",
            "--period",
            "--no-inherit",
            "--max-size=2M",
            "--call-graph=fp",
            "--event",
            PERF_EVENT,
            "--count",
        ]);
        command
            .arg(PERF_SAMPLE_PERIOD.to_string())
            .arg("--pid")
            .arg(pid.to_string())
            .arg("--output")
            .arg(scratch.path().join("perf.data"))
            .arg("--")
            .args(["sleep", &format!("{:.3}", duration.as_secs_f64())]);
        let mut process = PerfProcess(command.stderr(Stdio::piped()).spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CpuEvidenceState::ToolUnavailable
            } else {
                CpuEvidenceState::RecordFailed
            }
        })?);
        let stderr = process
            .0
            .stderr
            .take()
            .ok_or(CpuEvidenceState::RecordFailed)?;
        Ok(Self {
            process,
            diagnostics: Some(read_at_most(stderr, 4_096)),
            scratch,
            stop: Instant::now() + duration + PERF_WAIT_LIMIT,
        })
    }

    pub(crate) fn finish(mut self) -> Result<(HotspotsDocument, Option<u64>), CpuEvidenceState> {
        let status = self
            .process
            .wait_until(self.stop)
            .map_err(|_| CpuEvidenceState::InterruptedOrTimedOut)?;
        if !status.success() {
            let diagnostics = self
                .diagnostics
                .take()
                .and_then(|reader| reader.join().ok())
                .and_then(Result::ok)
                .unwrap_or_default();
            return Err(record_failure(&String::from_utf8_lossy(&diagnostics)));
        }
        self.report()
            .map_err(|_| CpuEvidenceState::ReportUnavailable)
    }

    fn report(&self) -> Result<(HotspotsDocument, Option<u64>)> {
        let data = self.scratch.path().join("perf.data");
        ensure!(
            std::fs::metadata(&data)?.len() <= MAX_RAW_PERF_BYTES,
            "perf capture exceeds live size limit"
        );
        let version = run_report(perf_command().arg("--version"), 128)?;
        let version = version.trim();
        ensure!(
            version.starts_with("perf version ")
                && version.bytes().all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b' ' | b'.' | b'-' | b'+')),
            "invalid perf version"
        );

        let mut main = perf_command();
        main.args(["report", "--stdio", "--quiet", "--header", "--input"])
            .arg(&data)
            .args([
                "--percent-limit=0",
                "--sort=srcline,symbol,dso",
                "--fields=sample,period,srcline,symbol,dso",
                "--field-separator=\t",
                "--call-graph=none",
            ]);
        let flat = run_report(&mut main, MAX_LIVE_REPORT_BYTES)?;

        let mut stacks = perf_command();
        stacks
            .args(["report", "--stdio", "--quiet", "--no-children", "--input"])
            .arg(&data)
            .args(["--percent-limit=0", "--sort=symbol", "--max-stack=32"])
            .arg(format!("--call-graph={CALL_GRAPH_REPORT_MODE}"));
        let stacks = run_report(&mut stacks, MAX_LIVE_REPORT_BYTES)?;
        normalize_live_report(&flat, &stacks, version)
    }
}

fn record_failure(diagnostics: &str) -> CpuEvidenceState {
    if [
        "perf_event_paranoid",
        "Operation not permitted",
        "Permission denied",
        "limited access",
    ]
    .iter()
    .any(|message| diagnostics.contains(message))
    {
        CpuEvidenceState::PermissionDenied
    } else {
        CpuEvidenceState::RecordFailed
    }
}

fn normalize_live_report(
    flat: &str,
    stacks: &str,
    version: &str,
) -> Result<(HotspotsDocument, Option<u64>)> {
    let mut hotspots = parse_perf_rows(flat, None, version.to_owned(), None)?;
    let paths = parse_folded_call_paths(stacks)?;
    attach_call_paths(&mut hotspots, &paths);
    for hotspot in &mut hotspots.hotspots {
        for path in &mut hotspot.call_paths {
            for frame in &mut path.frames {
                frame.symbol = redact_live_symbol(std::mem::take(&mut frame.symbol));
            }
        }
    }
    hotspots.symbolization_mode = Some(LIVE_SYMBOLIZATION.to_owned());
    // Older perf versions omit this counter from the report header.
    let lost = flat.lines().find_map(|line| {
        line.strip_prefix("# Total Lost Samples:")?
            .trim()
            .parse::<u64>()
            .ok()
    });
    Ok((hotspots, lost))
}

fn perf_command() -> Command {
    let mut command = Command::new("perf");
    command
        .process_group(0)
        .env_remove("DEBUGINFOD_URLS")
        .env_remove("PERF_CONFIG")
        .env("PERF_CONFIG_NOGLOBAL", "1")
        .env("PERF_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

struct PerfProcess(Child);

impl PerfProcess {
    fn wait_until(&mut self, deadline: Instant) -> Result<ExitStatus> {
        loop {
            ensure_not_interrupted()?;
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            ensure!(Instant::now() < deadline, "perf operation timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for PerfProcess {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = terminate_process(&mut self.0);
            let _ = self.0.wait();
        }
    }
}

fn run_report(command: &mut Command, limit: usize) -> Result<String> {
    let mut process = PerfProcess(command.stdout(Stdio::piped()).spawn()?);
    let stdout = process
        .0
        .stdout
        .take()
        .context("missing perf output pipe")?;
    let reader = read_at_most(stdout, limit);
    let status = process.wait_until(Instant::now() + PERF_WAIT_LIMIT);
    drop(process);
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("perf output reader failed"))??;
    ensure!(status?.success(), "perf report failed");
    ensure!(
        bytes.len() <= limit,
        "perf report exceeded the live size limit"
    );
    Ok(String::from_utf8(bytes)?)
}

fn read_at_most(
    input: impl Read + Send + 'static,
    limit: usize,
) -> JoinHandle<std::io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        input.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_live_stacks_without_file_names_or_raw_headers() {
        let flat = concat!(
            "# cmdline : PRIVATE_ARGV\n# Total Lost Samples: 7\n",
            "4\t400000\t/home/private/game.rs:55\tgame::cpu_burst\t/private/binary\n",
        );
        let folded = "4 /private/runner;game::handle_work;game::cpu_burst\n";
        let (output, lost) = normalize_live_report(flat, folded, "perf version 7.0.14").unwrap();
        assert_eq!(lost, Some(7));
        assert_eq!(output.total_samples, 4);
        assert_eq!(output.hotspots[0].symbol, "game::cpu_burst");
        assert_eq!(output.hotspots[0].call_paths[0].samples, 4);
        assert_eq!(
            output.hotspots[0].call_paths[0].frames[0].symbol,
            "[unknown]"
        );
        assert_eq!(
            output.hotspots[0].call_paths[0].frames[1].symbol,
            "game::handle_work"
        );
        assert!(
            !serde_json::to_string(&output)
                .unwrap()
                .to_lowercase()
                .contains("private")
        );
    }

    #[test]
    fn reports_permission_failure_without_persisting_diagnostic_text() {
        assert_eq!(
            record_failure("perf_event_paranoid; PRIVATE_COMMAND"),
            CpuEvidenceState::PermissionDenied
        );
        assert_eq!(
            record_failure("no such event"),
            CpuEvidenceState::RecordFailed
        );
    }

    #[test]
    fn a_cancelled_recorder_reaps_its_subprocess() {
        let child = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        drop(PerfProcess(child));
        assert!(!std::path::Path::new("/proc").join(pid.to_string()).exists());
    }
}
