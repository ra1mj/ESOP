use super::*;
fn binding() -> CaptureBinding {
    CaptureBinding::new("42".repeat(32), "test".into(), 1000, 2)
}
#[test]
fn exact_tx_and_timestamped_rx_never_patch_recorded_bytes() {
    let mut trace = CaptureTrace::new_observed(binding(), 4).unwrap();
    trace.record(0, Direction::Tx, &[1, 2]);
    trace.record(10, Direction::Rx, &[3, 0]);
    let mut port = ReplayPort::new(trace);
    let mut bytes = [0; MAX_ETHERNET_FRAME_LEN];
    assert_eq!(
        port.tx_submit(&[1, 9]),
        Err(ReplayError::TxMismatch {
            frame_number: 1,
            expected_len: 2,
            actual_len: 2,
            offset: 1,
            expected_byte: Some(2),
            actual_byte: Some(9)
        })
    );
    assert_eq!(port.tx_submit(&[1, 2]), Ok(()));
    assert_eq!(port.rx_poll(&mut bytes), Ok(RxPoll::Empty));
    assert_eq!(
        port.finish(),
        Err(ReplayError::UnconsumedRecords {
            frame_number: 2,
            remaining: 1
        })
    );
    port.advance_to(10).unwrap();
    assert_eq!(port.rx_poll(&mut bytes), Ok(RxPoll::Frame(2)));
    assert_eq!(&bytes[..2], &[3, 0]);
    assert_eq!(port.finish(), Ok(()));
}
#[test]
fn preallocated_overflow_is_counted_and_time_regression_rejected() {
    let mut trace = CaptureTrace::new_observed(binding(), 1).unwrap();
    trace.record(4, Direction::Tx, &[1]);
    trace.record(3, Direction::Rx, &[2]);
    assert_eq!(trace.frames.len(), 1);
    assert_eq!(trace.lost_records(), 1);
}
#[test]
fn full_stream_digest_and_count_survive_bounded_capture_overflow() {
    let mut prefix = CaptureTrace::new_observed(binding(), 1).unwrap();
    let mut full = CaptureTrace::new_observed(binding(), 4).unwrap();
    for (time, direction, bytes) in [
        (0, Direction::Tx, &[1u8, 2][..]),
        (1, Direction::Rx, &[3u8, 4][..]),
        (2, Direction::Tx, &[5u8, 6][..]),
    ] {
        prefix.record(time, direction, bytes);
        full.record(time, direction, bytes);
    }
    assert_eq!(prefix.frames().len(), 1);
    assert_eq!(prefix.lost_records(), 2);
    assert_eq!(prefix.total_records(), 3);
    assert_eq!(prefix.digest_bytes(), full.digest_bytes());
    // v1 direction flag, little-endian u64 time and length, then frame bytes.
    assert_eq!(
        hex(&prefix.digest_bytes().unwrap()),
        "e52ff7d96c10c22da2c3c49478dd12ca80d55673be55adc17b11a59d564c4bb6"
    );
}
#[test]
fn pcap_roundtrip_rejects_binding_tamper_and_loss() {
    let directory = std::env::temp_dir().join(format!("esop-pcap-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let pcap = directory.join("trace.pcap");
    let sidecar = directory.join("trace.json");
    let mut trace = CaptureTrace::new_observed(binding(), 4).unwrap();
    trace.record(0, Direction::Tx, &[0, 1]);
    trace.record(1, Direction::Rx, &[2, 3]);
    trace.write(&pcap, &sidecar).unwrap();
    let loaded = CaptureTrace::load_observed(&pcap, &sidecar, &binding()).unwrap();
    assert_eq!(
        loaded.digest_bytes().unwrap(),
        trace.digest_bytes().unwrap()
    );
    let mut wrong = binding();
    wrong.cycles += 1;
    assert!(matches!(
        CaptureTrace::load(&pcap, &sidecar, &wrong),
        Err(CaptureError::Binding)
    ));
    let mut bytes = fs::read(&pcap).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&pcap, bytes).unwrap();
    assert!(matches!(
        CaptureTrace::load(&pcap, &sidecar, &binding()),
        Err(CaptureError::HashMismatch)
    ));
    fs::remove_dir_all(directory).unwrap();
}
fn literal_datagram(index: u8) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    bytes[..30].copy_from_slice(&[
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1, 2, 3, 4, 5, 6, 0x88, 0xa4, 0x0e, 0x10, 0x0a, index,
        0, 0x10, 0, 0, 2, 0, 0, 0, 0xaa, 0xbb, 1, 0,
    ]);
    bytes
}

#[test]
fn literal_rtt_matches_indices_not_poll_count_or_previous_rx() {
    let mut trace = CaptureTrace::new_observed(binding(), 16).unwrap();
    trace.record(100, Direction::Tx, &literal_datagram(7));
    trace.record(110, Direction::Tx, &literal_datagram(9));
    trace.record(125, Direction::Rx, &literal_datagram(8)); // no TX for index8
    assert_eq!(trace.observed_round_trip_ns(), None);
    trace.record(150, Direction::Rx, &literal_datagram(7));
    assert_eq!(trace.observed_round_trip_ns(), Some(50));
    trace.record(160, Direction::Rx, &literal_datagram(7)); // duplicate cannot match twice
    assert_eq!(trace.observer.as_ref().unwrap().round_trip.samples, 1);
    trace.record(200, Direction::Rx, &literal_datagram(9));
    assert_eq!(trace.observed_round_trip_ns(), Some(90));
    trace.record(210, Direction::Tx, &literal_datagram(3));
    trace.reset_round_trip(); // retain a prior-cycle transmitted PDO timestamp
    assert_eq!(trace.observed_round_trip_ns(), None);
    trace.record(250, Direction::Rx, &literal_datagram(3));
    assert_eq!(trace.observed_round_trip_ns(), Some(40));
}

#[test]
fn reused_wire_index_cannot_shorten_an_old_responses_round_trip() {
    let old = literal_datagram(7);
    let mut new = literal_datagram(7);
    new[18..22].copy_from_slice(&0x2000u32.to_le_bytes());
    let mut trace = CaptureTrace::new_observed(binding(), 8).unwrap();
    for (time, direction, bytes) in [
        (0, Direction::Tx, &old),
        (5, Direction::Tx, &new),
        (10, Direction::Rx, &old),
        (15, Direction::Rx, &new),
    ] {
        trace.record(time, direction, bytes);
    }
    let recorded_round_trip = trace.observed_round_trip_ns();
    let mut replay = ReplayPort::new(trace);
    let mut bytes = [0; MAX_ETHERNET_FRAME_LEN];
    replay.tx_submit(&old).unwrap();
    replay.advance_to(5).unwrap();
    replay.tx_submit(&new).unwrap();
    replay.advance_to(10).unwrap();
    assert_eq!(replay.rx_poll(&mut bytes), Ok(RxPoll::Frame(64)));
    assert_eq!(&bytes[..64], &old);
    replay.advance_to(15).unwrap();
    assert_eq!(replay.rx_poll(&mut bytes), Ok(RxPoll::Frame(64)));
    assert_eq!(&bytes[..64], &new);
    assert_eq!(replay.finish(), Ok(()));
    assert_eq!(replay.observed_round_trip_ns(), recorded_round_trip);
    // Each pair takes ten ns, but the bounded index-only observer cannot
    // establish ownership after overlap. It must not invent a five-ns RTT.
    assert_eq!(recorded_round_trip, None);
}

#[test]
fn overlapping_index_taint_survives_cycle_reset_and_later_rx_drain() {
    let reused = literal_datagram(7);
    let other = literal_datagram(9);
    let mut trace = CaptureTrace::new_observed(binding(), 16).unwrap();
    trace.record(0, Direction::Tx, &reused);
    trace.record(5, Direction::Tx, &reused);
    trace.reset_round_trip();
    trace.record(10, Direction::Rx, &reused);
    trace.record(15, Direction::Rx, &reused);
    trace.record(20, Direction::Tx, &reused);
    trace.record(25, Direction::Rx, &reused);
    assert_eq!(trace.observed_round_trip_ns(), None);
    trace.record(30, Direction::Tx, &other);
    trace.record(40, Direction::Rx, &other);
    assert_eq!(trace.observed_round_trip_ns(), Some(10));
    trace.reset_round_trip();
    trace.record(50, Direction::Tx, &reused);
    trace.record(60, Direction::Rx, &reused);
    assert_eq!(trace.observed_round_trip_ns(), None);

    let mut replay = ReplayPort::new(trace);
    let mut bytes = [0; MAX_ETHERNET_FRAME_LEN];
    replay.tx_submit(&reused).unwrap();
    replay.advance_to(5).unwrap();
    replay.tx_submit(&reused).unwrap();
    replay.reset_round_trip();
    for time in [10, 15] {
        replay.advance_to(time).unwrap();
        assert_eq!(replay.rx_poll(&mut bytes), Ok(RxPoll::Frame(64)));
    }
    replay.advance_to(20).unwrap();
    replay.tx_submit(&reused).unwrap();
    replay.advance_to(25).unwrap();
    replay.rx_poll(&mut bytes).unwrap();
    assert_eq!(replay.observed_round_trip_ns(), None);
    replay.advance_to(30).unwrap();
    replay.tx_submit(&other).unwrap();
    replay.advance_to(40).unwrap();
    replay.rx_poll(&mut bytes).unwrap();
    assert_eq!(replay.observed_round_trip_ns(), Some(10));
    replay.reset_round_trip();
    replay.advance_to(50).unwrap();
    replay.tx_submit(&reused).unwrap();
    replay.advance_to(60).unwrap();
    replay.rx_poll(&mut bytes).unwrap();
    assert_eq!(replay.observed_round_trip_ns(), None);
    assert_eq!(replay.finish(), Ok(()));

    let mut fresh = CaptureTrace::new_observed(binding(), 2).unwrap();
    fresh.record(0, Direction::Tx, &reused);
    fresh.record(10, Direction::Rx, &reused);
    assert_eq!(fresh.observed_round_trip_ns(), Some(10));
}

#[test]
fn recording_port_uses_actual_post_operation_timestamps_and_rejects_oversize_rx_without_panicking()
{
    struct TimedPort {
        now: u64,
        pending: bool,
        oversize: bool,
    }
    impl EthercatPort for TimedPort {
        type Error = core::convert::Infallible;
        fn now_ns(&self) -> u64 {
            self.now
        }
        fn link_state(&self) -> LinkState {
            LinkState::Up
        }
        fn tx_submit(&mut self, _: &[u8]) -> Result<(), Self::Error> {
            self.now += 10;
            self.pending = true;
            Ok(())
        }
        fn rx_poll(
            &mut self,
            destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
        ) -> Result<RxPoll, Self::Error> {
            if !self.pending {
                return Ok(RxPoll::Empty);
            }
            self.now += 30;
            self.pending = false;
            if self.oversize {
                return Ok(RxPoll::Frame(MAX_ETHERNET_FRAME_LEN + 1));
            }
            destination[..64].copy_from_slice(&literal_datagram(7));
            Ok(RxPoll::Frame(64))
        }
    }
    let mut port = RecordingPort {
        port: TimedPort {
            now: 0,
            pending: false,
            oversize: false,
        },
        trace: Some(CaptureTrace::new_observed(binding(), 4).unwrap()),
    };
    port.tx_submit(&literal_datagram(7)).unwrap();
    let mut scratch = [0; MAX_ETHERNET_FRAME_LEN];
    assert_eq!(port.rx_poll(&mut scratch), Ok(RxPoll::Frame(64)));
    assert_eq!(port.trace.as_ref().unwrap().frames()[0].timestamp_ns, 10);
    assert_eq!(port.trace.as_ref().unwrap().frames()[1].timestamp_ns, 40);
    assert_eq!(
        port.trace.as_ref().unwrap().observed_round_trip_ns(),
        Some(30)
    );
    port.port.oversize = true;
    port.tx_submit(&literal_datagram(8)).unwrap();
    assert_eq!(
        port.rx_poll(&mut scratch),
        Ok(RxPoll::Frame(MAX_ETHERNET_FRAME_LEN + 1))
    );
    assert_eq!(port.trace.as_ref().unwrap().lost_records(), 1);
    assert_eq!(port.trace.as_ref().unwrap().frames().len(), 3);
}

#[test]
fn malformed_container_with_matching_digest_cannot_bypass_structural_validation() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!(
        "esop-pcap-container-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).unwrap();
    let pcap = directory.join("trace.pcap");
    let sidecar = directory.join("trace.json");
    let mut trace = CaptureTrace::new_observed(binding(), 4).unwrap();
    trace.record(0, Direction::Tx, &literal_datagram(7));
    trace.record(1, Direction::Rx, &literal_datagram(7));
    trace.write(&pcap, &sidecar).unwrap();
    let original = fs::read(&pcap).unwrap();
    for case in 0..5 {
        let mut bytes = original.clone();
        match case {
            0 => bytes[20..24].copy_from_slice(&0u32.to_le_bytes()), // non-Ethernet network type
            1 => bytes[28..32].copy_from_slice(&1_000_000_000u32.to_le_bytes()), // invalid nanos
            2 => bytes[32..36].copy_from_slice(&65u32.to_le_bytes()), // incl_len != orig_len
            3 => {
                bytes.pop();
            }          // truncated captured payload
            _ => bytes.push(0), // bytes after the declared final record
        }
        fs::write(&pcap, &bytes).unwrap();
        let metadata = Sidecar {
            binding: binding(),
            pcap_sha256: hex(&Sha256::digest(&bytes)),
            record_count: 2,
            lost_records: 0,
            directions: vec![Direction::Tx, Direction::Rx],
        };
        fs::write(&sidecar, serde_json::to_vec(&metadata).unwrap()).unwrap();
        assert!(
            matches!(
                CaptureTrace::load(&pcap, &sidecar, &binding()),
                Err(CaptureError::Container)
            ),
            "container case {case}"
        );
    }
    trace.write(&pcap, &sidecar).unwrap();
    let mut metadata: Sidecar = serde_json::from_slice(&fs::read(&sidecar).unwrap()).unwrap();
    metadata.lost_records = 1;
    fs::write(&sidecar, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(matches!(
        CaptureTrace::load(&pcap, &sidecar, &binding()),
        Err(CaptureError::IncompleteCapture)
    ));
    metadata.lost_records = 0;
    metadata.directions.pop();
    fs::write(&sidecar, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(matches!(
        CaptureTrace::load(&pcap, &sidecar, &binding()),
        Err(CaptureError::DirectionMismatch)
    ));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn replay_enforces_tx_time_and_cannot_retime_late_rx() {
    let tx = literal_datagram(7);
    let rx = literal_datagram(7);
    let mut trace = CaptureTrace::new_observed(binding(), 4).unwrap();
    trace.record(0, Direction::Tx, &tx);
    trace.record(10, Direction::Rx, &rx);
    let mut replay = ReplayPort::new(trace);
    replay.advance_to(1).unwrap();
    assert_eq!(
        replay.tx_submit(&tx),
        Err(ReplayError::TxTimeMismatch {
            frame_number: 1,
            expected_ns: 0,
            actual_ns: 1
        })
    );
    assert_eq!(
        replay.advance_to(0),
        Err(ReplayError::TimeRegression {
            current_ns: 1,
            requested_ns: 0
        })
    );
    let mut trace = CaptureTrace::new_observed(binding(), 4).unwrap();
    trace.record(0, Direction::Tx, &tx);
    trace.record(10, Direction::Rx, &rx);
    let mut replay = ReplayPort::new(trace);
    replay.tx_submit(&tx).unwrap();
    replay.advance_to(100).unwrap();
    let mut scratch = [0; MAX_ETHERNET_FRAME_LEN];
    assert_eq!(replay.rx_poll(&mut scratch), Ok(RxPoll::Frame(64)));
    assert_eq!(replay.now_ns(), 100); // late data is not backdated into a valid deadline
    assert_eq!(&scratch[..64], &rx);
    assert_eq!(replay.observed_round_trip_ns(), Some(100));
}

#[test]
fn late_replayed_rx_reaches_master_validation_at_the_actual_poll_time() {
    use esop_ethercat_core::{
        DatagramPlan, Domain, DomainSegment, EthercatMaster, FramePlan, MasterConfig, wire::Command,
    };
    let rx = literal_datagram(7);
    let mut tx = rx;
    tx[26..30].fill(0); // transmitted read payload and WKC are initially zero
    let mut trace = CaptureTrace::new_observed(binding(), 4).unwrap();
    trace.record(0, Direction::Tx, &tx);
    trace.record(100, Direction::Rx, &rx);
    let mut replay = ReplayPort::new(trace);
    let mut master = EthercatMaster::<1, MAX_ETHERNET_FRAME_LEN>::new(MasterConfig::new(
        [0xff; 6],
        [1, 2, 3, 4, 5, 6],
    ));
    let mut domain = Domain::<2, 1>::new(0x1000);
    domain
        .add_segment(DomainSegment {
            datagram_index: 7,
            input_offset: 0,
            len: 2,
            expected_wkc: 1,
        })
        .unwrap();
    domain.begin_receive(1).unwrap();
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: Command::Lrd,
        index: 7,
        address: 0x1000,
        payload_offset: 0,
        payload_len: 2,
        expected_wkc: 1,
    })
    .unwrap();
    let frame = master.acquire_frame(1, 50).unwrap();
    master
        .build_and_arm_frame_from_plan(frame, &plan, &[0, 0])
        .unwrap();
    master.submit_frame(&mut replay, frame).unwrap();
    replay.advance_to(100).unwrap();
    let mut bytes = [0; MAX_ETHERNET_FRAME_LEN];
    let report = master
        .cycle_receive_with_consumer(&mut replay, &mut bytes, 1, &mut domain)
        .unwrap();
    assert_eq!(report.timed_out_datagrams, 1);
    assert_eq!(report.unmatched_datagrams, 1);
    assert!(!domain.finish_receive(1, report.cycle).unwrap());
    assert_eq!(domain.input(), &[0, 0]);
    assert_eq!(replay.finish(), Ok(()));
}

#[test]
fn preload_bounds_are_enforced_before_json_or_container_allocation() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("esop-pcap-bounds-{}-{unique}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let pcap = directory.join("trace.pcap");
    let sidecar = directory.join("trace.json");
    let maximum = PCAP_HEADER + 2 * (RECORD_HEADER + MAX_ETHERNET_FRAME_LEN);
    let bytes = vec![0u8; maximum + 1];
    fs::write(&pcap, &bytes).unwrap();
    let metadata = Sidecar {
        binding: binding(),
        pcap_sha256: hex(&Sha256::digest(&bytes)),
        record_count: 2,
        lost_records: 0,
        directions: vec![Direction::Tx, Direction::Rx],
    };
    fs::write(&sidecar, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(matches!(
        CaptureTrace::load(&pcap, &sidecar, &binding()),
        Err(CaptureError::Container)
    ));
    // A sparse oversize sidecar should fail its size bound, before the
    // zero-filled content can be read and reported as a JSON parse error.
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&sidecar)
        .unwrap()
        .set_len(MAX_SIDECAR_BYTES + 1)
        .unwrap();
    assert!(matches!(
        CaptureTrace::load(&pcap, &sidecar, &binding()),
        Err(CaptureError::Capacity)
    ));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn replay_locates_first_difference_and_preserves_earliest_error_across_retries() {
    let mut trace = CaptureTrace::new(binding(), 3).unwrap();
    trace.record(0, Direction::Tx, &[11]);
    trace.record(1, Direction::Rx, &[22]);
    trace.record(1, Direction::Tx, &[33, 44, 55]);
    let mut port = ReplayPort::new(trace);
    port.tx_submit(&[11]).unwrap();
    port.advance_to(1).unwrap();
    port.rx_poll(&mut [0; MAX_ETHERNET_FRAME_LEN]).unwrap();
    assert_eq!(port.first_error(), None);
    let first = ReplayError::TxMismatch {
        frame_number: 3,
        expected_len: 3,
        actual_len: 2,
        offset: 2,
        expected_byte: Some(55),
        actual_byte: None,
    };
    assert_eq!(port.tx_submit(&[33, 44]), Err(first));
    assert_eq!(
        port.tx_submit(&[33, 44, 55, 66]),
        Err(ReplayError::TxMismatch {
            frame_number: 3,
            expected_len: 3,
            actual_len: 4,
            offset: 3,
            expected_byte: None,
            actual_byte: Some(66),
        })
    );
    assert_eq!(
        port.tx_submit(&[33, 12, 13, 66]),
        Err(ReplayError::TxMismatch {
            frame_number: 3,
            expected_len: 3,
            actual_len: 4,
            offset: 1,
            expected_byte: Some(44),
            actual_byte: Some(12),
        })
    );
    assert_eq!(port.tx_submit(&[33, 44, 55]), Ok(()));
    assert_eq!(port.finish(), Ok(()));
    assert_eq!(
        port.tx_submit(&[99]),
        Err(ReplayError::UnexpectedTx {
            frame_number: 4,
            expected: None
        })
    );
    assert_eq!(port.first_error(), Some(first));
}

#[test]
fn unexpected_tx_reports_pending_rx_without_consuming_it() {
    let mut trace = CaptureTrace::new(binding(), 1).unwrap();
    trace.record(0, Direction::Rx, &[42]);
    let mut port = ReplayPort::new(trace);
    let error = ReplayError::UnexpectedTx {
        frame_number: 1,
        expected: Some(Direction::Rx),
    };
    assert_eq!(port.tx_submit(&[42]), Err(error));
    assert_eq!(port.first_error(), Some(error));
    assert_eq!(
        port.rx_poll(&mut [0; MAX_ETHERNET_FRAME_LEN]),
        Ok(RxPoll::Frame(1))
    );
    port.finish().unwrap();
}

#[test]
fn ordinary_and_observed_traces_share_v1_bytes_and_stop_early_binding() {
    let dir = std::env::temp_dir().join(format!("esop-capture-v1-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let pcap = dir.join("trace.pcap");
    let json = dir.join("trace.json");
    let mut config = binding();
    config.clock_origin_ns = 123;
    let mut plain = CaptureTrace::new(config.clone(), 2).unwrap();
    let mut observed = CaptureTrace::new_observed(config.clone(), 2).unwrap();
    for trace in [&mut plain, &mut observed] {
        assert!(matches!(trace.set_cycles(0), Err(CaptureError::Binding)));
        assert_eq!(trace.binding(), &config);
        trace.record(123, Direction::Tx, &literal_datagram(7));
        trace.record(135, Direction::Rx, &literal_datagram(7));
        trace.set_cycles(1).unwrap();
    }
    assert!(plain.observer.is_none());
    assert_eq!(plain.digest_bytes(), None);
    assert_eq!(plain.observed_round_trip_ns(), None);
    assert_eq!(observed.observed_round_trip_ns(), Some(12));
    plain.write(&pcap, &json).unwrap();
    assert!(matches!(
        CaptureTrace::load(&pcap, &json, &config),
        Err(CaptureError::Binding)
    ));
    config.cycles = 1;
    let verified = CaptureTrace::load_observed(&pcap, &json, &config).unwrap();
    assert_eq!(verified.digest_bytes(), observed.digest_bytes());
    let raw = fs::read(&pcap).unwrap();
    let sidecar = fs::read(&json).unwrap();
    observed.write(&pcap, &json).unwrap();
    assert_eq!(raw, fs::read(&pcap).unwrap());
    assert_eq!(sidecar, fs::read(&json).unwrap());
    let reloaded = CaptureTrace::load(&pcap, &json, &config).unwrap();
    assert_eq!(reloaded.digest_bytes(), None);
    assert_eq!(reloaded.frames()[1].timestamp_ns, 135);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exported_v1_pcap_matches_known_bytes_and_bad_times_do_not_truncate_it() {
    let dir = std::env::temp_dir().join(format!("esop-capture-bytes-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let pcap = dir.join("trace.pcap");
    let json = dir.join("trace.json");
    let mut config = binding();
    config.clock_origin_ns = 100;
    let mut trace = CaptureTrace::new(config.clone(), 2).unwrap();
    trace.record(100, Direction::Tx, &[1, 2]);
    trace.record(1_000_000_111, Direction::Rx, &[3]);
    trace.write(&pcap, &json).unwrap();
    let orig = fs::read(&pcap).unwrap();
    assert_eq!(
        hex(&orig),
        concat!(
            "4d3cb2a1020004000000000000000000ee05000001000000",
            "000000000000000002000000020000000102",
            "010000000b000000010000000100000003"
        )
    );
    let sidecar: Sidecar = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(
        sidecar.pcap_sha256,
        "d3cd2a0e156ef797cb08918fee610198f5ce668d6a1b7e9fb7fa1e9e16123d5c"
    );
    assert_eq!(sidecar.directions, [Direction::Tx, Direction::Rx]);
    assert!(trace.write(&pcap, &pcap).is_err());
    let mut early = CaptureTrace::new(config.clone(), 1).unwrap();
    early.record(99, Direction::Tx, &[1, 2]);
    assert!(matches!(
        early.write(&pcap, &json),
        Err(CaptureError::TimeRegression)
    ));
    let mut late = CaptureTrace::new(config, 1).unwrap();
    late.record(
        100 + (1 + u64::from(u32::MAX)) * 1_000_000_000,
        Direction::Tx,
        &[1, 2],
    );
    assert!(matches!(
        late.write(&pcap, &json),
        Err(CaptureError::Container)
    ));
    assert_eq!(fs::read(&pcap).unwrap(), orig);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn in_memory_replay_cannot_certify_a_truncated_prefix() {
    let mut trace = CaptureTrace::new(binding(), 1).unwrap();
    trace.record(0, Direction::Tx, &[12]);
    trace.record(1, Direction::Rx, &[34]);
    let mut replay = ReplayPort::new(trace);
    replay.tx_submit(&[12]).unwrap();
    assert_eq!(
        replay.finish(),
        Err(ReplayError::IncompleteCapture { lost_records: 1 })
    );
}

#[test]
fn missing_output_directories_can_be_checked_before_creation() {
    let dir = std::env::temp_dir().join(format!("esop-missing-{}", std::process::id()));
    assert!(same_path(&dir.join("child/../trace"), &dir.join("trace")).unwrap());
    assert!(!same_path(&dir.join("trace.pcap"), &dir.join("trace.json")).unwrap());
    #[cfg(any(target_os = "macos", windows))]
    assert!(same_path(&dir.join("trace"), &dir.join("TRACE")).unwrap());
    assert!(!dir.exists());
}

#[cfg(unix)]
#[test]
fn capture_does_not_overwrite_aliased_output_files() {
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("esop-output-alias-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target");
    let alias = dir.join("alias");
    let hard = dir.join("hard");
    symlink("target", &alias).unwrap();
    let mut trace = CaptureTrace::new(binding(), 1).unwrap();
    trace.record(0, Direction::Tx, &[42]);
    assert!(trace.write(&target, &alias).is_err());
    assert!(!target.exists());
    fs::write(&target, b"keep me").unwrap();
    fs::hard_link(&target, &hard).unwrap();
    for path in [alias, hard] {
        assert!(same_path(&target, &path).unwrap());
        assert!(trace.write(&target, &path).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep me");
    }
    let directory_link = dir.join("directory-link");
    symlink(&dir, &directory_link).unwrap();
    assert!(same_path(&dir.join("new"), &directory_link.join("new")).unwrap());
    fs::remove_dir_all(dir).unwrap();
}
