//! Bounded command-mode perf output. Keep reading after the retention limit:
//! perf must finish normally and the flat totals must cover the whole capture.
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use super::{
    MAX_CALL_PATH_FRAMES, MAX_FIELD_BYTES, MAX_REPORT_BYTES, MAX_REPORT_LINES,
    REQUESTED_REPORT_FIELDS, flat_fields, parse_u64_field,
};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Flat,
    Folded,
}

#[derive(Default, Debug)]
pub(super) struct Report {
    pub text: String,
    pub truncated: bool,
    pub omitted_samples: u64,
    pub omitted_weight: u64,
}

pub(super) fn run(command: &mut Command, kind: Kind) -> Result<Report> {
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("failed to run perf report")?;
    let result = child
        .stdout
        .take()
        .context("perf report stdout was not piped")
        .and_then(|stdout| read(BufReader::new(stdout), kind));
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().context("failed to wait for perf report")?;
    let report = result?;
    ensure!(status.success(), "perf report failed with status {status}");
    Ok(report)
}

fn read(mut input: impl BufRead, kind: Kind) -> Result<Report> {
    let max_line = MAX_FIELD_BYTES
        * match kind {
            Kind::Flat => REQUESTED_REPORT_FIELDS + 1,
            Kind::Folded => MAX_CALL_PATH_FRAMES,
        };
    let mut report = Report::default();
    let mut line = String::new();
    let mut retained = 0;
    loop {
        line.clear();
        // Bound the allocation even when the producer never sends a newline.
        let bytes = input
            .by_ref()
            .take((max_line + 3) as u64)
            .read_line(&mut line)
            .context("failed to read UTF-8 perf report")?;
        if bytes == 0 {
            break;
        }
        let row = line.strip_suffix('\n').unwrap_or(&line);
        let row = row.strip_suffix('\r').unwrap_or(row);
        ensure!(
            row.len() <= max_line,
            "perf report line exceeds the safety limit"
        );
        if !report.truncated
            && retained < MAX_REPORT_LINES
            && report.text.len() + bytes <= MAX_REPORT_BYTES
        {
            report.text.push_str(&line);
            retained += 1;
            continue;
        }
        report.truncated = true;
        if matches!(kind, Kind::Flat)
            && !row.trim().is_empty()
            && !row.trim_start().starts_with('#')
        {
            let fields = flat_fields(row)?;
            report.omitted_samples = report
                .omitted_samples
                .saturating_add(parse_u64_field(fields[0], "sample")?);
            report.omitted_weight = report
                .omitted_weight
                .saturating_add(parse_u64_field(fields[1], "period")?);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn exact_byte_limit_preserves_rows_and_never_splits_utf8() {
        let row = format!("#{}\r\n", "x".repeat(1021));
        let mut input = row.repeat(MAX_REPORT_BYTES / row.len());
        let exact = read(Cursor::new(&input), Kind::Folded).unwrap();
        assert_eq!(exact.text, input);
        assert!(!exact.truncated);
        input.truncate(MAX_REPORT_BYTES - 2);
        input.push('\n');
        input.push_str("é;leaf 1\n");
        let partial = read(Cursor::new(&input), Kind::Folded).unwrap();
        assert_eq!(partial.text, &input[..MAX_REPORT_BYTES - 1]);
        assert!(partial.truncated);
    }

    #[test]
    fn line_cap_counts_omitted_data_and_rejects_bad_totals() {
        let mut input = "\n".repeat(MAX_REPORT_LINES);
        assert!(!read(Cursor::new(&input), Kind::Flat).unwrap().truncated);
        input.push_str("# comment\n2\t10\t??:0\twork\tapp\tIPC\n3\t20\t??:0\tidle\tapp");
        let partial = read(Cursor::new(&input), Kind::Flat).unwrap();
        assert!(partial.truncated);
        assert_eq!(partial.text.len(), MAX_REPORT_LINES);
        assert_eq!((partial.omitted_samples, partial.omitted_weight), (5, 30));
        input.push_str("\nwrong\t20\t??:0\twork\tapp\n");
        assert!(read(Cursor::new(input), Kind::Flat).is_err());
    }

    #[test]
    fn invalid_encoding_and_unbounded_lines_remain_errors() {
        for kind in [Kind::Flat, Kind::Folded] {
            assert!(read(Cursor::new([0xff]), kind).is_err());
            assert!(read(BufReader::new(std::io::repeat(b'x')), kind).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn successful_read_does_not_hide_producer_failure() {
        let error = run(
            Command::new("sh").args(["-c", "echo '1 main;work'; exit 7"]),
            Kind::Folded,
        )
        .unwrap_err();
        assert!(error.to_string().contains("failed with status"));
    }
}
