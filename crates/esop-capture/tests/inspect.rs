//! Pass literal frames through the command-line inspector. No external files or sockets.
use serde_json::Value;
use std::{
    fs,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

fn block(file: &mut Vec<u8>, kind: u32, mut body: Vec<u8>) {
    body.resize(body.len().next_multiple_of(4), 0);
    let size = (body.len() as u32 + 12).to_le_bytes();
    file.extend(kind.to_le_bytes());
    file.extend(size);
    file.extend(body);
    file.extend(size);
}

fn section() -> Vec<u8> {
    let mut out = Vec::new();
    block(
        &mut out,
        0x0a0d0d0a,
        vec![
            0x4d, 0x3c, 0x2b, 0x1a, 1, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255,
        ],
    );
    for _ in 0..2 {
        block(&mut out, 1, vec![1, 0, 0, 0, 0xff, 0xff, 0, 0]);
    }
    out
}

fn packet(file: &mut Vec<u8>, iface: u32, data: &[u8]) {
    let mut body = iface.to_le_bytes().to_vec();
    body.extend([0; 8]);
    body.extend((data.len() as u32).to_le_bytes());
    body.extend((data.len() as u32).to_le_bytes());
    body.extend(data);
    block(file, 6, body);
}

fn frame(command: u8, index: u8, ado: u16, data: &[u8], response: bool, wkc: u16) -> Vec<u8> {
    let mut bytes = vec![0xff; 6];
    bytes.extend([if response { 0x12 } else { 0x10 }, 0, 0, 0, 0, 0]);
    bytes.extend([0x88, 0xa4, 12 + data.len() as u8, 0x10, command, index]);
    let adp = if command <= 3 {
        u16::from(response)
    } else {
        0x1001
    };
    bytes.extend(adp.to_le_bytes());
    bytes.extend(ado.to_le_bytes());
    bytes.extend([data.len() as u8, 0, 0, 0]);
    bytes.extend(data);
    bytes.extend(wkc.to_le_bytes());
    bytes.resize(60, 0);
    bytes
}

fn pair(file: &mut Vec<u8>, command: u8, index: u8, ado: u16, data: &[u8], wkc: u16) {
    let request = if matches!(command, 2 | 5) {
        data.to_vec()
    } else {
        vec![0; data.len()]
    };
    packet(file, 0, &frame(command, index, ado, &request, false, 0));
    packet(file, 1, &frame(command, index, ado, data, true, wkc));
}

const SPLIT: &[&str] = &["--tx-interface", "0", "--rx-interface", "1"];

fn inspect(input: &[u8], opts: &[&str], code: i32) -> Value {
    static N: AtomicUsize = AtomicUsize::new(0);
    let file = std::env::temp_dir().join(format!(
        "esop-offline-{}-{}.pcapng",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&file, input).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_esop-inspect"))
        .arg(&file)
        .args(opts)
        .output()
        .unwrap();
    fs::remove_file(file).unwrap();
    assert_eq!(
        result.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    if code == 2 {
        assert!(result.stdout.is_empty());
        return Value::Null;
    }
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["hardware_qualified"], false);
    report
}

#[test]
fn fixed_station_reads_wait_for_ready_and_keep_both_words() {
    let mut file = section();
    pair(&mut file, 5, 0, 0x502, &[0, 1, 8, 0, 0, 0], 1);
    pair(&mut file, 4, 1, 0x502, &[0x40, 0x81], 1);
    pair(&mut file, 4, 2, 0x508, &[0xff; 8], 1); // still busy
    pair(&mut file, 4, 3, 0x502, &[0x40, 0], 1);
    pair(
        &mut file,
        4,
        4,
        0x508,
        &[2, 0, 0, 0, 0x52, 0x2c, 0x4c, 4],
        1,
    );
    let report = inspect(&file, SPLIT, 0);
    assert_eq!(report["counts"]["matched_pairs"], 5);
    let row = &report["identity_observations"][0];
    assert_eq!(row["device"]["address"], 0x1001);
    assert_eq!(
        row["sii"]["values"],
        serde_json::json!([2, 0x044c2c52u32, null, null])
    );
    assert_eq!(
        row["sii"]["packets"],
        serde_json::json!([10, 10, null, null])
    );
    let report = inspect(&file, &[], 0);
    assert_eq!(report["direction"], "unspecified");
    assert_eq!(report["identity_observations"], serde_json::json!([]));
}

#[test]
fn auto_increment_combined_read_and_conflict_are_kept_separate_from_status_bytes() {
    let mut file = section();
    for vendor in [0x6a, 0x6b] {
        pair(&mut file, 2, 250, 0x502, &[0, 1, 8, 0, 0, 0], 1);
        pair(
            &mut file,
            1,
            250,
            0x502,
            &[0x20, 0, 8, 0, 0, 0, vendor, 0, 0, 0, 0, 0, 0, 0],
            1,
        );
    }
    let report = inspect(&file, SPLIT, 1);
    let row = &report["identity_observations"][0];
    assert_eq!(row["device"]["addressing"], "position");
    assert_eq!(row["device"]["address"], 0);
    assert_eq!(
        row["sii"]["values"],
        serde_json::json!([106, null, null, null])
    );
    assert_eq!(row["sii"]["conflicts"], 1);
}

#[test]
fn no_device_claim_after_missing_wkc_wrong_word_or_section_change() {
    let mut file = section();
    pair(&mut file, 2, 2, 0x502, &[0, 1, 8, 0, 0, 0], 1);
    pair(&mut file, 1, 2, 0x502, &[0, 0, 10, 0, 0, 0, 1, 2, 3, 4], 1);
    pair(&mut file, 5, 3, 0x502, &[0, 1, 8, 0, 0, 0], 0);
    pair(&mut file, 4, 3, 0x508, &[1, 2, 3, 4], 1);
    pair(&mut file, 5, 4, 0x502, &[0, 1, 8, 0, 0, 0], 1);
    file.extend(section());
    pair(&mut file, 4, 5, 0x508, &[1, 2, 3, 4], 1);
    let report = inspect(&file, SPLIT, 0);
    assert_eq!(report["identity_observations"], serde_json::json!([]));
}

#[test]
fn pipelined_requests_use_index_and_full_datagram_identity() {
    let mut file = section();
    for idx in [1, 2, 3] {
        packet(&mut file, 0, &frame(14, idx, 0x910, &[0; 8], false, 0));
    }
    for idx in [3, 1, 2] {
        packet(&mut file, 0, &frame(14, idx, 0x910, &[42; 8], true, 1));
    }
    let opts = [
        "--tx-source",
        "10:00:00:00:00:00",
        "--rx-source",
        "12:00:00:00:00:00",
    ];
    let report = inspect(&file, &opts, 0);
    assert_eq!(report["counts"]["matched_pairs"], 3);
    assert_eq!(report["counts"]["dc_time_datagrams"], 6);
    packet(&mut file, 0, &frame(14, 3, 0x910, &[0; 8], false, 0));
    packet(&mut file, 0, &frame(14, 3, 0x920, &[0; 8], true, 1));
    let report = inspect(&file, &opts, 1);
    assert_eq!(report["counts"]["matched_pairs"], 3);
    assert_eq!(report["counts"]["unmatched_tx"], 1);
    assert_eq!(report["counts"]["unmatched_rx"], 1);
}

#[test]
fn reports_first_bad_frame_by_file_ordinal_without_exposing_non_bus_payloads() {
    let mut file = section();
    packet(&mut file, 0, &[0; 60]);
    let mut bad = frame(8, 64, 0x101, &[1], true, 1);
    bad[14] = 14; // declares one extra byte after the final WKC
    packet(&mut file, 0, &bad);
    let report = inspect(&file, &[], 1);
    assert_eq!(report["packets"], 2);
    assert_eq!(report["ethercat_packets"], 1);
    assert_eq!(
        report["counts"]["first_rejection"],
        serde_json::json!([2, "DatagramLengthOutOfBounds"])
    );
    inspect(&file, &["--tx-interface", "1", "--rx-interface", "1"], 2);
    file.pop();
    inspect(&file, &[], 2);
}
