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

fn read_json(path: impl AsRef<std::path::Path>) -> serde_json::Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn dual_axis_wkc_fault_replays_exactly_and_identifies_the_failed_domain() {
    let dir = temp_dir("wkc");
    let common = [
        "--product",
        "dual-axis",
        "--cycles",
        "100",
        "--dc-window-ns",
        "1000",
    ];
    let output = Command::new(bin())
        .args(common)
        .args(["--sim-wkc-fault-at", "40", "--output-dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = read_json(dir.join("summary.json"));
    assert_eq!(summary["post_activation_zero_allocations"], true);
    assert_eq!(summary["capture_lost_records"], 0);
    assert_eq!(summary["shutdown_settled"], true);
    assert!((1..40).contains(&summary["active_cycles"].as_u64().unwrap()));
    let mut report = read_json(dir.join("diagnostics.json"));
    // Reconstruct the independently observable trigger sequence from raw
    // PCAP bytes. The configuration and stop markers must not enter it.
    use esop_capture::{CaptureTrace, Direction, hex};
    use esop_ethercat_core::wire::{Command as WireCommand, FrameView};
    use sha2::{Digest, Sha256};
    let sidecar = dir.join("trace.json");
    let binding = serde_json::from_value(read_json(&sidecar)["binding"].clone()).unwrap();
    let trace = CaptureTrace::load(&dir.join("trace.pcap"), &sidecar, &binding).unwrap();
    let markers: Vec<_> = trace
        .frames()
        .iter()
        .filter(|f| f.direction == Direction::Tx)
        .filter_map(|frame| {
            let view = FrameView::parse(frame.bytes()).unwrap();
            let first = view.datagrams().next().unwrap().unwrap();
            (first.header.command == WireCommand::Frmw && first.header.index == 250)
                .then_some(first.payload)
        })
        .collect();
    let stop = markers.len() - summary["shutdown_cycles"].as_u64().unwrap() as usize;
    let start = stop - summary["executed_cycles"].as_u64().unwrap() as usize;
    assert!(start > 0);
    let mut digest = Sha256::new();
    for payload in &markers[start..stop] {
        assert_eq!(payload.len(), 8);
        digest.update(payload);
    }
    assert_eq!(report["frmw_application_sha256"], hex(&digest.finalize()));
    assert_eq!(report["schema_version"], "esop.master-diagnostics.v1");
    assert_eq!(report["clock"], "virtual");
    assert_eq!(report["hardware_qualified"], false);
    assert_eq!(report["final_state"]["sync_window"]["limit_ns"], 1000);
    assert_eq!(
        report["final_state"]["stations"].as_array().unwrap().len(),
        3
    );
    assert_eq!(report["cyclic"]["receive"]["wkc_mismatches"], 1);
    let first = &report["first_wire_error"];
    assert_eq!(first["code"], "WorkingCounterMismatch");
    assert_eq!(first["cycle"], 41);
    assert_eq!(first["expected_wkc"], 1);
    assert_eq!(first["actual_wkc"], 0);
    let domains = &report["cyclic"]["domains"];
    for domain in domains.as_array().unwrap() {
        assert_eq!(domain["last_actual_wkc"], domain["expected_wkc"]);
    }
    assert_eq!(domains[0]["committed_cycles"], 100);
    assert_eq!(domains[1]["due_cycles"], 25);
    assert_eq!(domains[1]["committed_cycles"], 24);
    assert_eq!(domains[1]["wkc_mismatch_cycles"], 1);
    assert_eq!(domains[1]["first_invalid_cycle"], 41);

    let replay = |ns: &str| {
        Command::new(bin())
            .args(&common[..5])
            .arg(ns)
            .args(["--backend", "replay", "--pcap"])
            .arg(dir.join("trace.pcap"))
            .arg("--sidecar")
            .arg(dir.join("trace.json"))
            .arg("--output-dir")
            .arg(dir.join("replay"))
            .output()
            .unwrap()
    };
    let mismatch = replay("1001");
    assert_eq!(mismatch.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("Binding"));
    let replayed = replay("1000");
    assert!(
        replayed.status.success(),
        "{}",
        String::from_utf8_lossy(&replayed.stderr)
    );
    report["backend"] = "replay".into();
    assert_eq!(read_json(dir.join("replay/diagnostics.json")), report);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recording_can_be_disabled_or_bounded_without_claiming_exact_replay() {
    let dir = temp_dir("limit");
    for limit in ["0", "10"] {
        let output = Command::new(bin())
            .args(["--cycles", "40", "--capture-limit", limit, "--output-dir"])
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let summary = read_json(dir.join("summary.json"));
        assert_eq!(summary["capture_records"], limit.parse::<u64>().unwrap());
        assert!(dir.join("diagnostics.json").exists());
        if limit == "0" {
            assert!(!dir.join("trace.pcap").exists());
            assert!(!dir.join("trace.json").exists());
        } else {
            assert!(summary["capture_lost_records"].as_u64().unwrap() > 0);
            assert!(String::from_utf8_lossy(&output.stderr).contains("incomplete"));
            let rejected = Command::new(bin())
                .args(["--backend", "replay", "--cycles", "40", "--pcap"])
                .arg(dir.join("trace.pcap"))
                .arg("--sidecar")
                .arg(dir.join("trace.json"))
                .output()
                .unwrap();
            assert_eq!(rejected.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&rejected.stderr).contains("IncompleteCapture"));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn report_paths_cannot_overwrite_capture_or_replay_inputs() {
    let dir = temp_dir("path-alias");
    let reserved = dir.join("diagnostics.json");
    fs::write(&reserved, "original input").unwrap();
    for backend in ["sim", "replay"] {
        let result = Command::new(bin())
            .args(["--backend", backend, "--pcap"])
            .arg(dir.join("other.pcap"))
            .arg("--sidecar")
            .arg(dir.join("./diagnostics.json"))
            .arg("--output-dir")
            .arg(&dir)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
        assert_eq!(fs::read(&reserved).unwrap(), b"original input");
        assert!(!dir.join("other.pcap").exists());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_options_cannot_start_transport_or_produce_a_success_report() {
    for args in [
        &["--dc-window-ns", "0"][..],
        &["--dc-window-ns", "2147483648"],
        &["--backend", "sim", "--backend", "raw"],
        &["--capture-limit", "500001", "--output-dir", "."],
        &["--sim-wkc-fault-at", "0"],
        &["--cycles", "50", "--sim-wkc-fault-at", "50"],
        &["--continuous", "--pcap", "p", "--sidecar", "s"],
        &[
            "--backend",
            "raw",
            "--iface",
            "invalid",
            "--sim-wkc-fault-at",
            "10",
        ],
    ] {
        let result = Command::new(bin()).args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(2), "{args:?}");
        assert!(result.stdout.is_empty());
    }
    let overflow = Command::new(bin())
        .args(["--cycles", "18446744073709551615"])
        .output()
        .unwrap();
    assert_eq!(overflow.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&overflow.stderr).contains("time range"));
}

#[cfg(unix)]
#[test]
fn paced_sim_records_host_latency_and_separates_the_virtual_bus_clock() {
    let dir = temp_dir("paced");
    let output = Command::new(bin())
        .args([
            "--paced",
            "--product",
            "mixed-vendor",
            "--cycles",
            "60",
            "--output-dir",
        ])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = read_json(dir.join("diagnostics.json"));
    assert_eq!(report["clock"], "virtual");
    assert_eq!(report["scheduling"]["timing_clock"], "host_monotonic");
    assert_eq!(report["startup_identity"][0]["serial"], 1);
    assert_eq!(report["startup_identity"][1]["vendor_id"], 0x5a17_e500u32);
    assert_eq!(report["cyclic"]["receive"]["wkc_mismatches"], 0);
    assert_eq!(report["cyclic"]["domains"][0]["committed_cycles"], 60);
    let latency = &report["host_or_virtual_latency"]["completion_from_target"];
    assert_eq!(latency["samples"], 60);
    assert!(latency["max_ns"].as_u64().unwrap() > 0);
    assert!(latency["p99_ns"].as_u64().unwrap() <= latency["max_ns"].as_u64().unwrap());
    assert!(!dir.join("trace.pcap").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn physical_and_host_modes_reject_ambiguous_or_partial_configuration() {
    for args in [
        &["--backup-iface", "abc"][..],
        &[
            "--backend",
            "raw",
            "--iface",
            "esop-missing",
            "--backup-iface",
            "esop-missing",
        ],
        &["--rt-priority", "22"],
        &["--rt-cpu", "0", "--rt-priority", "22"],
        &["--paced", "--rt-cpu", "0", "--rt-priority", "100"],
        &["--paced", "--pcap", "test", "--sidecar", "other"],
        &["--ros-commands"],
        &["--paced", "--ros-local", "/tmp/xx", "--ros-peer", "/tmp/xx"],
        &[
            "--backend",
            "raw",
            "--iface",
            "esop-missing",
            "--ros-local",
            "/tmp/q",
            "--ros-peer",
            "/tmp/p",
        ],
    ] {
        let result = Command::new(bin()).args(args).output().unwrap();
        assert_eq!(
            result.status.code(),
            Some(2),
            "{args:?} {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn paced_supervisor_admits_csp_command_then_stops_on_expiry() {
    use esop_ipc::{
        EndpointError, UnixDatagramEndpoint,
        payloads::{CommandFrameIdentity, RobotId, encode_command_frame},
    };
    use esop_proto::{
        Message,
        v1::{JointTarget, MotionCommand, RobotState},
    };
    let dir = temp_dir("ros");
    // Keep both absolute names below Darwin's sockaddr_un limit.
    let local = dir.join("m");
    let peer = dir.join("p");
    let endpoint = UnixDatagramEndpoint::bind(&peer, &local).unwrap();
    let mut child = Command::new(bin())
        .args([
            "--paced",
            "--product",
            "single-axis",
            "--cycles",
            "400",
            "--ros-commands",
            "--ros-local",
        ])
        .arg(&local)
        .arg("--ros-peer")
        .arg(&peer)
        .arg("--output-dir")
        .arg(&dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut sent = false;
    let mut moved = false;
    let mut revoked = false;
    let stop = std::time::Instant::now() + Duration::from_secs(8);
    while std::time::Instant::now() < stop {
        let frame = match endpoint.receive() {
            Ok(f) => f,
            Err(EndpointError::WouldBlock) => {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_micros(200));
                continue;
            }
            Err(e) => panic!("receive: {e:?}"),
        };
        let state = RobotState::decode(frame.payload()).unwrap();
        let life = state.lifecycle.unwrap();
        let joint = &state.joints[0];
        if sent {
            moved |= (joint.position - 0.001).abs() < 1e-6;
            revoked |= !life.motion_permit_current;
        } else if state.sequence > 25 && life.motion_permit_current && joint.quality & 64 != 0 {
            let h = frame.header();
            let id = CommandFrameIdentity::new(
                RobotId::new("esop").unwrap(),
                h.robot_id,
                h.boot_id,
                h.layout_hash,
            )
            .unwrap();
            let msg = MotionCommand {
                robot_id: "esop".into(),
                boot_id: h.boot_id,
                source_id: 1,
                permit_epoch: life.permit_epoch,
                sequence: 10,
                deadline_ns: h.monotonic_time_ns + 80_000_000,
                axis_mask: 1,
                authority: 1,
                policy_version: 1,
                requested_mode: 8,
                schema_version: 1,
                joints: vec![JointTarget {
                    axis: 0,
                    position: 0.001,
                    max_velocity: 2.0,
                    max_torque: 5.0,
                    ..Default::default()
                }],
            };
            endpoint
                .send(&encode_command_frame(id, &msg, h.monotonic_time_ns).unwrap())
                .unwrap();
            sent = true;
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        sent && moved && revoked,
        "sent={sent} moved={moved} revoked={revoked}"
    );
    let report = read_json(dir.join("diagnostics.json"));
    assert_eq!(report["ros2"]["last_command_sequence"], 10);
    assert_eq!(
        read_json(dir.join("summary.json"))["post_activation_zero_allocations"],
        true
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn drive_identity_scan_is_inhibited_and_bound_to_its_replay() {
    let dir = temp_dir("drive-id");
    let common = [
        "--product",
        "mixed-vendor",
        "--inhibit-motion",
        "--cycles",
        "300",
    ];
    let run = Command::new(bin())
        .args(common)
        .args(["--check-drive-identity", "--output-dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let summary = read_json(dir.join("summary.json"));
    assert_eq!(summary["active_cycles"], 0);
    assert_eq!(summary["post_activation_zero_allocations"], true);
    let report = read_json(dir.join("diagnostics.json"));
    let check = &report["drive_identity"];
    assert_eq!(check["complete"], true);
    assert_eq!(check["passed"], true);
    assert_eq!(check["drives"].as_array().unwrap().len(), 2);
    for (i, vendor) in [0xe500u32, 0x5a17e500].into_iter().enumerate() {
        let row = &check["drives"][i];
        assert_eq!(row["sii"], serde_json::json!([vendor, 0x4020u32, 1, i + 1]));
        assert_eq!(row["coe"], row["sii"]);
        assert_eq!(row["wkc_mismatches"], 0);
        assert_eq!(row["passed"], true);
    }
    for enabled in [true, false] {
        let mut command = Command::new(bin());
        command
            .args(common)
            .args(["--backend", "replay", "--pcap"])
            .arg(dir.join("trace.pcap"))
            .arg("--sidecar")
            .arg(dir.join("trace.json"))
            .arg("--output-dir")
            .arg(dir.join("replay"));
        if enabled {
            command.arg("--check-drive-identity");
        }
        let replay = command.output().unwrap();
        if enabled {
            assert!(
                replay.status.success(),
                "{}",
                String::from_utf8_lossy(&replay.stderr)
            );
            assert_eq!(
                &read_json(dir.join("replay/diagnostics.json"))["drive_identity"],
                check
            );
        } else {
            assert_eq!(replay.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&replay.stderr).contains("Binding"));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn drive_scan_rejects_motion_or_incomplete_evidence() {
    let dir = temp_dir("drive-id-rejected");
    let invalid = Command::new(bin())
        .args(["--check-drive-identity", "--output-dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(!dir.join("diagnostics.json").exists());
    let partial = Command::new(bin())
        .args([
            "--check-drive-identity",
            "--inhibit-motion",
            "--cycles",
            "1",
            "--output-dir",
        ])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(partial.status.code(), Some(1));
    assert!(!dir.join("summary.json").exists());
    let report = read_json(dir.join("diagnostics.json"));
    assert_eq!(report["drive_identity"]["complete"], false);
    assert_eq!(report["drive_identity"]["passed"], false);
    assert!(report["cycle_error"].as_str().unwrap().contains("0x1018"));
    fs::remove_dir_all(dir).unwrap();
}
