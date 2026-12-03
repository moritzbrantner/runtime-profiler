use std::fs::{File, read_dir};
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::{CpuTicks, LiveWindow, MAX_LIVE_THREADS, ThreadCpu};

pub(crate) fn resident_memory_kib(pid: u32) -> Option<u64> {
    let status =
        std::fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("status")).ok()?;
    status_number(&status, "VmRSS:")
}

pub(super) fn read_window(process: &Path, window: u64, elapsed_ms: u64) -> Result<LiveWindow> {
    let stat = read_bounded(&process.join("stat"))?;
    let (state, process_cpu) =
        parse_cpu_stat(&stat).context("procfs stat lacks valid CPU ticks")?;
    ensure!(state != "Z" && state != "X", "live workload has exited");
    let status = read_bounded(&process.join("status"))?;
    let rss_kib = status_number(&status, "VmRSS:");
    let kernel_peak_rss_kib = status_number(&status, "VmHWM:");
    let expected_threads = status_number(&status, "Threads:")
        .and_then(|count| u32::try_from(count).ok())
        .context("procfs did not report a thread count")?;
    let mut threads = Vec::new();
    for entry in read_dir(process.join("task"))
        .context("cannot read procfs thread directory")?
        .take(MAX_LIVE_THREADS)
    {
        let Ok(thread) = entry else { continue };
        let Some(thread_id) = thread
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A worker can exit between reading the directory and reading stat.
        if let Ok(cpu) = read_cpu(&thread.path().join("stat")) {
            threads.push(ThreadCpu { thread_id, cpu });
        }
    }
    threads.sort_unstable_by_key(|thread| thread.thread_id);
    let omitted_threads = expected_threads.saturating_sub(threads.len() as u32);
    Ok(LiveWindow {
        window,
        elapsed_ms,
        process_cpu,
        rss_kib,
        kernel_peak_rss_kib,
        threads,
        omitted_threads,
        counters: Vec::new(),
        collector_ns: 0,
    })
}

fn read_bounded(path: &Path) -> Result<String> {
    const MAX_STATUS_BYTES: u64 = 16 * 1024;
    let mut bytes = Vec::new();
    File::open(path)
        .context("cannot open procfs observations")?
        .take(MAX_STATUS_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("cannot read procfs observations")?;
    ensure!(
        bytes.len() as u64 <= MAX_STATUS_BYTES,
        "procfs record exceeds limit"
    );
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

fn status_number(status: &str, name: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn read_cpu(path: &Path) -> Result<CpuTicks> {
    let stat = read_bounded(path)?;
    let (_, cpu) = parse_cpu_stat(&stat).context("procfs stat lacks valid CPU ticks")?;
    Ok(cpu)
}

fn parse_cpu_stat(stat: &str) -> Option<(&str, CpuTicks)> {
    // comm can include spaces, newlines and parentheses. Skip it using its final delimiter.
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace();
    let state = fields.next()?;
    Some((
        state,
        CpuTicks {
            user: fields.nth(10)?.parse().ok()?,
            system: fields.next()?.parse().ok()?,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_cpu_fields_after_unusual_process_names() {
        let line = "25 (private ) task\nname) R 1 2 3 4 5 6 7 8 9 10 501 604 9";
        assert_eq!(
            parse_cpu_stat(line),
            Some((
                "R",
                CpuTicks {
                    user: 501,
                    system: 604
                }
            ))
        );
    }

    #[test]
    fn keeps_current_rss_and_kernel_high_water_separate() {
        let sample = "Name:\tprivate-name\nVmHWM:\t16000 kB\nVmRSS:\t1000 kB";
        assert_eq!(status_number(sample, "VmRSS:"), Some(1_000));
        assert_eq!(status_number(sample, "VmHWM:"), Some(16_000));
        assert_eq!(status_number(sample, "Threads:"), None);
    }
}
