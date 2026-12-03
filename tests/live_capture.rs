#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use runtime_profiler::live_capture::{CpuEvidenceState, LiveEvidence, Trigger};
use runtime_profiler::{build_agent_evidence_reference, validate_bundle};
use rustix::process::{Pid, Signal, kill_process};

fn profiler() -> Command {
    Command::new(env!("CARGO_BIN_EXE_runtime-profiler"))
}

#[test]
fn live_cli_publishes_private_immutable_evidence_for_both_trigger_paths() {
    let directory = tempfile::tempdir().unwrap();
    for trigger in [Trigger::Caller, Trigger::Manual] {
        let bundle = directory.path().join(if trigger == Trigger::Caller {
            "caller"
        } else {
            "manual"
        });
        let mut command = profiler();
        command
            .args([
                "live-capture",
                "--interval-ms",
                "100",
                "--post-trigger-ms",
                "200",
                "--capture-timeout-seconds",
                "6",
                "--no-cpu-stacks",
                "--output",
            ])
            .arg(&bundle)
            .env("LIVE_PRIVATE_ENV", "UNSHARED_ENVIRONMENT_VALUE");
        if trigger == Trigger::Caller {
            command.args(["--mark-after-ms", "200"]);
        }
        let mut child = command
            .args([
                "--",
                "sh",
                "-c",
                r#"printf '%s\n' PRIVATE_STDOUT "$LIVE_PRIVATE_ENV" "$0"; exec sleep 10"#,
                "PRIVATE_ARGUMENT",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if trigger == Trigger::Manual {
            let stderr = child.stderr.take().unwrap();
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("Send SIGUSR1"));
            kill_process(
                Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap(),
                Signal::USR1,
            )
            .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let path = bundle.join("live-capture.json");
        let evidence: LiveEvidence = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(evidence.trigger, trigger);
        assert_eq!(evidence.post_trigger_cpu, CpuEvidenceState::Disabled);
        assert!(!evidence.pre_trigger.is_empty());
        assert!(validate_bundle(&bundle).unwrap().valid);
        build_agent_evidence_reference(&bundle, "local/live-capture").unwrap();
        for entry in fs::read_dir(&bundle).unwrap() {
            let entry = entry.unwrap();
            let body = fs::read_to_string(entry.path()).unwrap();
            for secret in [
                "PRIVATE_STDOUT",
                "PRIVATE_ARGUMENT",
                "UNSHARED_ENVIRONMENT_VALUE",
                "LIVE_PRIVATE_ENV",
            ] {
                assert!(!body.contains(secret));
            }
        }
        let earlier = fs::read(bundle.join("manifest.json")).unwrap();
        assert!(
            !profiler()
                .args(["live-capture", "--output"])
                .arg(&bundle)
                .args(["--", "true"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(fs::read(bundle.join("manifest.json")).unwrap(), earlier);
        let extra = bundle.join("application.log");
        fs::write(&extra, "private local log").unwrap();
        assert!(validate_bundle(&bundle).is_err());
        fs::remove_file(extra).unwrap();
        let mut tampered = evidence;
        tampered.pre_trigger[0].rss_kib = Some(999);
        fs::write(path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let rejected = validate_bundle(&bundle).unwrap();
        assert!(!rejected.valid);
        assert!(
            rejected
                .diagnostics
                .iter()
                .any(|message| message == "digest mismatch: live-capture.json")
        );
    }
}

#[test]
fn interrupted_live_cli_publishes_no_bundle() {
    let directory = tempfile::tempdir().unwrap();
    let bundle = directory.path().join("interrupted");
    let mut child = profiler()
        .args(["live-capture", "--output"])
        .arg(&bundle)
        .args(["--", "sleep", "60"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("Send SIGUSR1"));
    kill_process(
        Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap(),
        Signal::INT,
    )
    .unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(!bundle.exists());
}
