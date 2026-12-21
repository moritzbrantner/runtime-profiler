#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use serde_json::Value;

#[test]
fn oversized_reports_keep_bounded_evidence_and_full_flat_totals() {
    let dir = tempfile::tempdir().unwrap();
    let perf = dir.path().join("perf");
    fs::write(&perf, r#"#!/bin/sh
case "$1" in
  --version) echo 'perf version fixture' ;;
  record) exit 0 ;;
  report)
    case "$*" in
      *--no-children*) awk 'BEGIN { for (i=0;i<10000;i++) printf "1 main%d;work%1000s\n",i,"" }' ;;
      *) awk 'BEGIN { for (i=0;i<10000;i++) printf "2\t200\tsrc/main.rs:1\twork\tapp%1000s\n","" }' ;;
    esac ;;
  *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&perf, fs::Permissions::from_mode(0o755)).unwrap();
    let scenario = dir.path().join("scenario.yaml");
    fs::write(
        &scenario,
        r#"schema_version: runtime-profiler/scenario/v1
id: large-reports
target:
  type: command
  program: "true"
run:
  warmup_iterations: 0
  measurement_iterations: 1
  timeout_seconds: 10
collectors: [process, native-perf]
"#,
    )
    .unwrap();
    let bundle = dir.path().join("bundle");
    let path = std::env::join_paths(
        std::iter::once(dir.path().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_runtime-profiler");
    let result = Command::new(binary)
        .env("PATH", path)
        .arg("capture")
        .arg("--scenario")
        .arg(scenario)
        .arg("--output")
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        Command::new(binary)
            .args(["validate", "--bundle"])
            .arg(&bundle)
            .status()
            .unwrap()
            .success()
    );
    let data: Value =
        serde_json::from_slice(&fs::read(bundle.join("hotspots.json")).unwrap()).unwrap();
    assert_eq!(data["truncated"], true);
    assert_eq!(data["total_samples"], 20000);
    assert_eq!(data["total_weight"], 2000000);
    assert_eq!(data["hotspots"][0]["call_paths_truncated"], true);
    assert_eq!(
        data["hotspots"][0]["call_paths"].as_array().unwrap().len(),
        8
    );
    let raw = fs::read_to_string(bundle.join("native-perf-report.tsv")).unwrap();
    assert!(raw.len() < 17 * 1024 * 1024);
    assert!(raw.contains("# runtime-profiler flat report truncated"));
    assert!(raw.contains("# runtime-profiler folded report truncated"));
    let comparison = Command::new(binary)
        .args(["compare-hotspots", "--reference"])
        .arg(&bundle)
        .arg("--candidate")
        .arg(&bundle)
        .arg("--json")
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&comparison.stdout).unwrap();
    assert_eq!(report["status"], "insufficient-evidence");
}
