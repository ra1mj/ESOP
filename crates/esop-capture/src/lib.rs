//! Hosted classic PCAP and `esop.capture.v1` JSON sidecar recording and exact replay.
//! [CaptureTrace::new] preallocates the frame buffer, and recording never grows it.
//! Only [CaptureTrace::new_observed] and [CaptureTrace::load_observed] enable
//! continuous wire hashing and datagram round-trip observations for evidence runs.
#![forbid(unsafe_code)]
mod paths;
pub mod pcapng;
pub use paths::same_path;

use esop_ethercat_core::{
    EthercatPort, LinkState, RxPoll,
    wire::{FrameView, MAX_ETHERNET_FRAME_LEN},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::Path,
};

const PCAP_HEADER: usize = 24;
const RECORD_HEADER: usize = 16;
pub const MAX_CAPTURE_RECORDS: usize = 500_000;
const MAX_SIDECAR_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Tx,
    Rx,
}

#[derive(Clone)]
pub struct CapturedFrame {
    pub timestamp_ns: u64,
    pub direction: Direction,
    len: usize,
    bytes: [u8; MAX_ETHERNET_FRAME_LEN],
}

impl CapturedFrame {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureBinding {
    pub schema_version: String,
    pub product_sha256: String,
    pub scenario: String,
    pub clock_origin_ns: u64,
    pub period_ns: u64,
    pub cycles: u64,
}

impl CaptureBinding {
    pub fn new(product_sha256: String, scenario: String, period_ns: u64, cycles: u64) -> Self {
        Self {
            schema_version: "esop.capture.v1".into(),
            product_sha256,
            scenario,
            clock_origin_ns: 0,
            period_ns,
            cycles,
        }
    }
    fn validate(&self) -> Result<(), CaptureError> {
        if self.schema_version != "esop.capture.v1"
            || self.period_ns == 0
            || self.cycles == 0
            || self.scenario.is_empty()
            || self.scenario.len() > 128
            || self.product_sha256.len() != 64
            || !self
                .product_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(CaptureError::Binding);
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sidecar {
    binding: CaptureBinding,
    pcap_sha256: String,
    record_count: usize,
    lost_records: u64,
    directions: Vec<Direction>,
}

#[derive(Debug)]
pub enum CaptureError {
    Io(std::io::Error),
    Json(serde_json::Error),
    Binding,
    Capacity,
    Container,
    HashMismatch,
    DirectionMismatch,
    TimeRegression,
    IncompleteCapture,
}
impl From<std::io::Error> for CaptureError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<serde_json::Error> for CaptureError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}
impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io: {e}"),
            Self::Json(e) => write!(f, "json: {e}"),
            other => write!(f, "{other:?}"),
        }
    }
}
impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

pub struct CaptureTrace {
    binding: CaptureBinding,
    frames: Vec<CapturedFrame>,
    limit: usize,
    lost: u64,
    total_records: u64,
    observer: Option<Box<WireObserver>>,
}

struct WireObserver {
    streaming: Sha256,
    round_trip: RoundTripObserver,
}

struct RoundTripObserver {
    transmitted_at: [Option<u64>; 256],
    // The wire index carries no generation. Once two unanswered TXs share an
    // index, no later RX can establish which TX it answered. Keep that index
    // unavailable for the rest of this observer/session, including cycle reset.
    tainted: [bool; 256],
    max_ns: u64,
    samples: u64,
}
impl RoundTripObserver {
    const fn new() -> Self {
        Self {
            transmitted_at: [None; 256],
            tainted: [false; 256],
            max_ns: 0,
            samples: 0,
        }
    }
    fn record(&mut self, is_tx: bool, now_ns: u64, bytes: &[u8]) {
        let Ok(frame) = FrameView::parse(bytes) else {
            return;
        };
        for datagram in frame.datagrams() {
            let Ok(datagram) = datagram else {
                break;
            };
            let index = usize::from(datagram.header.index);
            if self.tainted[index] {
                continue;
            }
            let slot = &mut self.transmitted_at[index];
            if is_tx {
                if slot.is_some() {
                    self.tainted[index] = true;
                    *slot = None;
                } else {
                    *slot = Some(now_ns);
                }
            } else if let Some(sent) = slot.take()
                && let Some(elapsed) = now_ns.checked_sub(sent)
            {
                self.max_ns = self.max_ns.max(elapsed);
                self.samples = self.samples.saturating_add(1);
            }
        }
    }
    fn reset(&mut self) {
        self.max_ns = 0;
        self.samples = 0;
    }
    fn observed(&self) -> Option<u64> {
        (self.samples != 0).then_some(self.max_ns)
    }
}
impl CaptureTrace {
    /// Store at most `limit` frames. Overflow is reported by [Self::lost_records].
    pub fn new(binding: CaptureBinding, limit: usize) -> Result<Self, CaptureError> {
        binding.validate()?;
        if limit == 0 || limit > MAX_CAPTURE_RECORDS {
            return Err(CaptureError::Capacity);
        }
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(limit)
            .map_err(|_| CaptureError::Capacity)?;
        Ok(Self {
            binding,
            frames,
            limit,
            lost: 0,
            total_records: 0,
            observer: None,
        })
    }
    /// Also track the full wire stream, even after the stored prefix fills up.
    pub fn new_observed(binding: CaptureBinding, limit: usize) -> Result<Self, CaptureError> {
        let mut trace = Self::new(binding, limit)?;
        trace.observer = Some(Box::new(WireObserver {
            streaming: Sha256::new(),
            round_trip: RoundTripObserver::new(),
        }));
        Ok(trace)
    }

    pub fn record(&mut self, timestamp_ns: u64, direction: Direction, bytes: &[u8]) {
        if bytes.len() > MAX_ETHERNET_FRAME_LEN {
            self.lost = self.lost.saturating_add(1);
            return;
        }
        self.total_records = self.total_records.saturating_add(1);
        if let Some(observer) = &mut self.observer {
            observer
                .streaming
                .update([u8::from(direction == Direction::Tx)]);
            observer.streaming.update(timestamp_ns.to_le_bytes());
            observer
                .streaming
                .update((bytes.len() as u64).to_le_bytes());
            observer.streaming.update(bytes);
            observer
                .round_trip
                .record(direction == Direction::Tx, timestamp_ns, bytes);
        }
        if self.frames.len() == self.limit
            || self
                .frames
                .last()
                .is_some_and(|f| f.timestamp_ns > timestamp_ns)
        {
            self.lost = self.lost.saturating_add(1);
            return;
        }
        let mut frame = CapturedFrame {
            timestamp_ns,
            direction,
            len: bytes.len(),
            bytes: [0; MAX_ETHERNET_FRAME_LEN],
        };
        frame.bytes[..bytes.len()].copy_from_slice(bytes);
        self.frames.push(frame);
    }
    pub const fn binding(&self) -> &CaptureBinding {
        &self.binding
    }

    /// Bind a finite recording to the number of cycles actually run, e.g.
    /// when a stop request arrived before the planned final cycle.
    pub fn set_cycles(&mut self, cycles: u64) -> Result<(), CaptureError> {
        if cycles == 0 {
            return Err(CaptureError::Binding);
        }
        self.binding.cycles = cycles;
        Ok(())
    }

    pub fn frames(&self) -> &[CapturedFrame] {
        &self.frames
    }
    pub const fn lost_records(&self) -> u64 {
        self.lost
    }
    pub const fn total_records(&self) -> u64 {
        self.total_records
    }
    /// SHA-256 of direction, nanoseconds, length and bytes of each observed frame.
    /// This differs from the file hash and is absent for ordinary recordings.
    pub fn digest_bytes(&self) -> Option<[u8; 32]> {
        Some(self.observer.as_ref()?.streaming.clone().finalize().into())
    }
    pub fn reset_round_trip(&mut self) {
        if let Some(observer) = &mut self.observer {
            observer.round_trip.reset();
        }
    }
    pub fn observed_round_trip_ns(&self) -> Option<u64> {
        self.observer.as_ref()?.round_trip.observed()
    }

    /// Export without allocating a second full-size copy of the captured bytes.
    pub fn write(&self, pcap: &Path, sidecar: &Path) -> Result<(), CaptureError> {
        if same_path(pcap, sidecar)? {
            return Err(CaptureError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "PCAP and sidecar paths must differ",
            )));
        }
        // Accepted timestamps are monotonic. Check both endpoints before
        // opening a file so invalid captures cannot truncate a previous run.
        let origin = self.binding.clock_origin_ns;
        if self.frames.first().is_some_and(|f| f.timestamp_ns < origin) {
            return Err(CaptureError::TimeRegression);
        }
        if self
            .frames
            .last()
            .is_some_and(|f| (f.timestamp_ns - origin) / 1_000_000_000 > u64::from(u32::MAX))
        {
            return Err(CaptureError::Container);
        }

        // Open both destinations before truncating either one. A bad sidecar
        // path must not destroy an existing PCAP. Recheck the actual files
        // since filesystem normalization can alias previously absent names.
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        let pcap_file = options.open(pcap)?;
        let mut sidecar_file = options.open(sidecar)?;
        if same_path(pcap, sidecar)? {
            return Err(CaptureError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "PCAP and sidecar resolve to the same file",
            )));
        }
        pcap_file.set_len(0)?;
        let mut file = BufWriter::new(pcap_file);
        let mut digest = Sha256::new();
        let mut emit = |bytes: &[u8]| -> std::io::Result<()> {
            file.write_all(bytes)?;
            digest.update(bytes);
            Ok(())
        };
        // Nanosecond-resolution little-endian classic Ethernet PCAP.
        let mut header = [0; PCAP_HEADER];
        header[..4].copy_from_slice(&0xa1b23c4du32.to_le_bytes());
        header[4..6].copy_from_slice(&2u16.to_le_bytes());
        header[6..8].copy_from_slice(&4u16.to_le_bytes());
        header[16..20].copy_from_slice(&(MAX_ETHERNET_FRAME_LEN as u32).to_le_bytes());
        header[20..].copy_from_slice(&1u32.to_le_bytes());
        emit(&header)?;
        for frame in &self.frames {
            let relative = frame.timestamp_ns - origin;
            let mut record = [0; RECORD_HEADER];
            record[..4].copy_from_slice(&((relative / 1_000_000_000) as u32).to_le_bytes());
            record[4..8].copy_from_slice(&((relative % 1_000_000_000) as u32).to_le_bytes());
            record[8..12].copy_from_slice(&(frame.len as u32).to_le_bytes());
            record[12..].copy_from_slice(&(frame.len as u32).to_le_bytes());
            emit(&record)?;
            emit(frame.bytes())?;
        }
        file.flush()?;
        let metadata = Sidecar {
            binding: self.binding.clone(),
            pcap_sha256: hex(&digest.finalize()),
            record_count: self.frames.len(),
            lost_records: self.lost,
            directions: self.frames.iter().map(|f| f.direction).collect(),
        };
        let json = serde_json::to_vec_pretty(&metadata)?;
        sidecar_file.set_len(0)?;
        sidecar_file.write_all(&json)?;
        Ok(())
    }
    pub fn load(
        pcap: &Path,
        sidecar: &Path,
        expected: &CaptureBinding,
    ) -> Result<Self, CaptureError> {
        Self::load_with(pcap, sidecar, expected, Self::new)
    }

    /// Rebuild the full wire digest while validating and loading a complete capture.
    pub fn load_observed(
        pcap: &Path,
        sidecar: &Path,
        expected: &CaptureBinding,
    ) -> Result<Self, CaptureError> {
        Self::load_with(pcap, sidecar, expected, Self::new_observed)
    }

    fn load_with(
        pcap: &Path,
        sidecar: &Path,
        expected: &CaptureBinding,
        new_trace: fn(CaptureBinding, usize) -> Result<Self, CaptureError>,
    ) -> Result<Self, CaptureError> {
        let file = fs::File::open(sidecar)?;
        let len = file.metadata()?.len();
        if len > MAX_SIDECAR_BYTES {
            return Err(CaptureError::Capacity);
        }
        // Bound the read even if the file grew after the metadata check.
        let mut json = Vec::with_capacity(len as usize);
        file.take(MAX_SIDECAR_BYTES + 1).read_to_end(&mut json)?;
        if json.len() as u64 > MAX_SIDECAR_BYTES {
            return Err(CaptureError::Capacity);
        }
        let metadata: Sidecar = serde_json::from_slice(&json)?;
        drop(json);
        metadata.binding.validate()?;
        if &metadata.binding != expected {
            return Err(CaptureError::Binding);
        }
        if metadata.lost_records != 0 {
            return Err(CaptureError::IncompleteCapture);
        }
        if metadata.record_count == 0
            || metadata.record_count > MAX_CAPTURE_RECORDS
            || metadata.directions.len() != metadata.record_count
        {
            return Err(CaptureError::DirectionMismatch);
        }
        let file = fs::File::open(pcap)?;
        let min = PCAP_HEADER + metadata.record_count * RECORD_HEADER;
        let max = min + metadata.record_count * MAX_ETHERNET_FRAME_LEN;
        if !(min as u64..=max as u64).contains(&file.metadata()?.len()) {
            return Err(CaptureError::Container);
        }
        // Hash exactly the bytes used to build the trace. No partially
        // validated capture escapes, and there is no second full PCAP buffer.
        let mut file = BufReader::new(file);
        let mut digest = Sha256::new();
        let mut read = |bytes: &mut [u8]| -> Result<(), CaptureError> {
            file.read_exact(bytes).map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    CaptureError::Container
                } else {
                    CaptureError::Io(e)
                }
            })?;
            digest.update(bytes);
            Ok(())
        };
        let mut header = [0; PCAP_HEADER];
        read(&mut header)?;
        if header[..4] != 0xa1b23c4du32.to_le_bytes()
            || read_u16(&header, 4)? != 2
            || read_u16(&header, 6)? != 4
            || read_u32(&header, 8)? != 0
            || read_u32(&header, 12)? != 0
            || read_u32(&header, 16)? != MAX_ETHERNET_FRAME_LEN as u32
            || read_u32(&header, 20)? != 1
        {
            return Err(CaptureError::Container);
        }
        let mut trace = new_trace(metadata.binding, metadata.record_count)?;
        let mut bytes = [0; MAX_ETHERNET_FRAME_LEN];
        let mut record = [0; RECORD_HEADER];
        for direction in metadata.directions {
            read(&mut record)?;
            let seconds = read_u32(&record, 0)?;
            let nanos = read_u32(&record, 4)?;
            let len = read_u32(&record, 8)? as usize;
            if nanos >= 1_000_000_000 || len != read_u32(&record, 12)? as usize {
                return Err(CaptureError::Container);
            }
            let payload = bytes.get_mut(..len).ok_or(CaptureError::Container)?;
            read(payload)?;
            let timestamp = trace
                .binding
                .clock_origin_ns
                .checked_add(u64::from(seconds) * 1_000_000_000)
                .and_then(|n| n.checked_add(u64::from(nanos)))
                .ok_or(CaptureError::Container)?;
            if trace
                .frames
                .last()
                .is_some_and(|f| f.timestamp_ns > timestamp)
            {
                return Err(CaptureError::TimeRegression);
            }
            trace.record(timestamp, direction, payload);
        }
        if !file.fill_buf()?.is_empty() {
            return Err(CaptureError::Container);
        }
        if hex(&digest.finalize()) != metadata.pcap_sha256 {
            return Err(CaptureError::HashMismatch);
        }
        Ok(trace)
    }
}
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}
fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, CaptureError> {
    Ok(u16::from_le_bytes(
        bytes
            .get(offset..offset + 2)
            .ok_or(CaptureError::Container)?
            .try_into()
            .map_err(|_| CaptureError::Container)?,
    ))
}
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, CaptureError> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .ok_or(CaptureError::Container)?
            .try_into()
            .map_err(|_| CaptureError::Container)?,
    ))
}

pub struct RecordingPort<P> {
    pub port: P,
    pub trace: Option<CaptureTrace>,
}

impl<P: EthercatPort> EthercatPort for RecordingPort<P> {
    type Error = P::Error;

    fn link_state(&self) -> LinkState {
        self.port.link_state()
    }

    fn now_ns(&self) -> u64 {
        self.port.now_ns()
    }

    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        self.port.tx_submit(frame)?;
        if let Some(trace) = self.trace.as_mut() {
            trace.record(self.port.now_ns(), Direction::Tx, frame);
        }
        Ok(())
    }

    fn rx_poll(
        &mut self,
        destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
    ) -> Result<RxPoll, Self::Error> {
        let result = self.port.rx_poll(destination)?;
        if let RxPoll::Frame(len) = result
            && let Some(trace) = self.trace.as_mut()
        {
            if let Some(bytes) = destination.get(..len) {
                trace.record(self.port.now_ns(), Direction::Rx, bytes);
            } else {
                trace.lost = trace.lost.saturating_add(1);
            }
        }
        Ok(result)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayError {
    IncompleteCapture {
        lost_records: u64,
    },
    TimeRegression {
        current_ns: u64,
        requested_ns: u64,
    },
    UnexpectedTx {
        frame_number: usize,
        expected: Option<Direction>,
    },
    /// Frame numbers start at one as in Wireshark. The Ethernet byte offset
    /// starts at zero. A missing byte indicates the end of the shorter frame.
    TxMismatch {
        frame_number: usize,
        expected_len: usize,
        actual_len: usize,
        offset: usize,
        expected_byte: Option<u8>,
        actual_byte: Option<u8>,
    },
    TxTimeMismatch {
        frame_number: usize,
        expected_ns: u64,
        actual_ns: u64,
    },
    UnconsumedRecords {
        frame_number: usize,
        remaining: usize,
    },
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ReplayError {}

pub struct ReplayPort {
    trace: CaptureTrace,
    cursor: usize,
    now_ns: u64,
    first_error: Option<ReplayError>,
}
impl ReplayPort {
    pub fn new(mut trace: CaptureTrace) -> Self {
        let now_ns = trace.binding.clock_origin_ns;
        if let Some(observer) = &mut trace.observer {
            // Re-measure the actual poll times, retaining the loaded wire digest.
            observer.round_trip = RoundTripObserver::new();
        }
        Self {
            trace,
            cursor: 0,
            now_ns,
            first_error: None,
        }
    }
    /// Preserve the earliest divergence even if an upper layer retries or
    /// translates the port error into a generic communication failure.
    pub const fn first_error(&self) -> Option<ReplayError> {
        self.first_error
    }

    fn reject(&mut self, error: ReplayError) -> Result<(), ReplayError> {
        self.first_error.get_or_insert(error);
        Err(error)
    }

    pub fn advance_to(&mut self, now_ns: u64) -> Result<(), ReplayError> {
        if now_ns < self.now_ns {
            return self.reject(ReplayError::TimeRegression {
                current_ns: self.now_ns,
                requested_ns: now_ns,
            });
        }
        self.now_ns = now_ns;
        Ok(())
    }
    /// Check for leftover records. A rejected TX does not consume a record,
    /// so a retry can still drain the trace. Check [Self::first_error] as well
    /// when certifying that the entire run was error-free.
    pub fn finish(&self) -> Result<(), ReplayError> {
        if self.trace.lost_records() != 0 {
            return Err(ReplayError::IncompleteCapture {
                lost_records: self.trace.lost_records(),
            });
        }
        if self.cursor == self.trace.frames.len() {
            Ok(())
        } else {
            Err(ReplayError::UnconsumedRecords {
                frame_number: self.cursor + 1,
                remaining: self.trace.frames.len() - self.cursor,
            })
        }
    }
    pub const fn trace(&self) -> &CaptureTrace {
        &self.trace
    }
    pub fn reset_round_trip(&mut self) {
        self.trace.reset_round_trip();
    }
    pub fn observed_round_trip_ns(&self) -> Option<u64> {
        self.trace.observed_round_trip_ns()
    }
}
impl EthercatPort for ReplayPort {
    type Error = ReplayError;
    fn link_state(&self) -> LinkState {
        LinkState::Up
    }
    fn now_ns(&self) -> u64 {
        self.now_ns
    }
    fn tx_submit(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        let frame_number = self.cursor + 1;
        let next = self.trace.frames.get(self.cursor);
        let Some(frame) = next.filter(|frame| frame.direction == Direction::Tx) else {
            return self.reject(ReplayError::UnexpectedTx {
                frame_number,
                expected: next.map(|frame| frame.direction),
            });
        };
        if frame.timestamp_ns != self.now_ns {
            return self.reject(ReplayError::TxTimeMismatch {
                frame_number,
                expected_ns: frame.timestamp_ns,
                actual_ns: self.now_ns,
            });
        }
        let expected = frame.bytes();
        if expected != bytes {
            let offset = expected
                .iter()
                .zip(bytes)
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| expected.len().min(bytes.len()));
            return self.reject(ReplayError::TxMismatch {
                frame_number,
                expected_len: expected.len(),
                actual_len: bytes.len(),
                offset,
                expected_byte: expected.get(offset).copied(),
                actual_byte: bytes.get(offset).copied(),
            });
        }
        if let Some(observer) = &mut self.trace.observer {
            observer.round_trip.record(true, self.now_ns, bytes);
        }
        self.cursor += 1;
        Ok(())
    }
    fn rx_poll(
        &mut self,
        destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
    ) -> Result<RxPoll, Self::Error> {
        let Some(frame) = self.trace.frames.get(self.cursor) else {
            return Ok(RxPoll::Empty);
        };
        if frame.direction != Direction::Rx || frame.timestamp_ns > self.now_ns {
            return Ok(RxPoll::Empty);
        }
        destination[..frame.len].copy_from_slice(frame.bytes());
        if let Some(observer) = &mut self.trace.observer {
            observer
                .round_trip
                .record(false, self.now_ns, frame.bytes());
        }
        self.cursor += 1;
        Ok(RxPoll::Frame(frame.len))
    }
}

#[cfg(test)]
mod tests;
