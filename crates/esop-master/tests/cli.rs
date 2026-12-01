use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_esop-master")
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "esop-master-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn help_and_invalid_cli_combinations_follow_exit_contract() {
    let help = Command::new(bin())
        .arg("--help")
        .output()
        .expect("run --help");
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: esop-master"));

    // Unknown argument -> exit 2, empty stdout.
    let bad = Command::new(bin())
        .arg("--bogus")
        .output()
        .expect("run --bogus");
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());

    // Raw without --iface -> exit 2 before opening any socket.
    let raw_missing_iface = Command::new(bin())
        .args(["--backend", "raw"])
        .output()
        .expect("run raw without iface");
    assert_eq!(raw_missing_iface.status.code(), Some(2));
    assert!(raw_missing_iface.stdout.is_empty());

    // Sim with --iface -> exit 2.
    let sim_with_iface = Command::new(bin())
        .args(["--backend", "sim", "--iface", "eth0"])
        .output()
        .expect("run sim with iface");
    assert_eq!(sim_with_iface.status.code(), Some(2));
}

#[test]
fn default_single_axis_sim_records_replays_and_settles_verified_stop_with_zero_allocations() {
    let dir = temp_dir("single-axis-replay");
    let run = Command::new(bin())
        .args(["--cycles", "60", "--output-dir"])
        .arg(&dir)
        .output()
        .expect("run single-axis sim");
    assert_eq!(
        run.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    let summary: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("summary.json")).expect("read summary"))
            .expect("parse summary");
    assert_eq!(summary["schema_version"], "esop.master-run.v1");
    assert_eq!(summary["period_ns"], 1_000_000);
    assert_eq!(summary["slave_count"], 1);
    assert_eq!(summary["axis_count"], 1);
    assert_eq!(summary["executed_cycles"], 60);
    assert!(summary["active_cycles"].as_u64().unwrap_or(0) > 0);
    assert_eq!(summary["shutdown_settled"], true);
    assert_eq!(summary["post_activation_zero_allocations"], true);
    assert_eq!(summary["hardware_qualified"], false);

    // Exact replay of recorded PCAP + sidecar must produce identical cycle & shutdown counts.
    let replay_dir = dir.join("replay");
    let replay = Command::new(bin())
        .args(["--backend", "replay", "--cycles", "60", "--pcap"])
        .arg(dir.join("trace.pcap"))
        .arg("--sidecar")
        .arg(dir.join("trace.json"))
        .arg("--output-dir")
        .arg(&replay_dir)
        .output()
        .expect("run replay");
    assert_eq!(
        replay.status.code(),
        Some(0),
        "replay stderr: {}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let replay_summary: serde_json::Value =
        serde_json::from_slice(&fs::read(replay_dir.join("summary.json")).expect("replay summary"))
            .expect("parse replay summary");
    assert_eq!(
        replay_summary["executed_cycles"],
        summary["executed_cycles"]
    );
    assert_eq!(replay_summary["active_cycles"], summary["active_cycles"]);
    assert_eq!(replay_summary["shutdown_settled"], true);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dual_axis_inhibited_and_continuous_sigint_shutdown_succeed() {
    let inhibited = Command::new(bin())
        .args([
            "--product",
            "dual-axis",
            "--cycles",
            "40",
            "--inhibit-motion",
        ])
        .output()
        .expect("run dual-axis inhibited");
    assert_eq!(
        inhibited.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&inhibited.stderr)
    );
    let snap: serde_json::Value =
        serde_json::from_slice(&inhibited.stdout).expect("parse stdout summary");
    assert_eq!(snap["slave_count"], 3);
    assert_eq!(snap["axis_count"], 2);
    assert_eq!(snap["motion_inhibited"], true);
    assert_eq!(snap["active_cycles"], 0);
    assert_eq!(snap["shutdown_settled"], true);

    // Continuous run bounded by SIGINT (plus --max-cycles fallback) settles cleanly.
    let child = Command::new(bin())
        .args(["--product", "bound", "--continuous", "--max-cycles", "2000"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn continuous master");

    #[cfg(unix)]
    {
        std::thread::sleep(Duration::from_millis(25));
        // SAFETY: sending SIGINT to our own spawned child PID.
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGINT);
        }
    }

    let out = child.wait_with_output().expect("wait continuous master");
    assert_eq!(
        out.status.code(),
        Some(0),
        "continuous stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cont_summary: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse continuous stdout");
    assert_eq!(cont_summary["shutdown_settled"], true);
    assert_eq!(cont_summary["post_activation_zero_allocations"], true);
}
