//! Bounded PCAP + JSON sidecar (`esop.capture.v1`) recorder and exact replay port.
use esop_ethercat_core::{EthercatPort, LinkState, RxPoll, wire::MAX_ETHERNET_FRAME_LEN};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const PCAP_HEADER: usize = 24;
const RECORD_HEADER: usize = 16;
const MAX_CAPTURE_RECORDS: usize = 500_000;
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

pub struct CaptureTrace {
    binding: CaptureBinding,
    frames: Vec<CapturedFrame>,
    limit: usize,
    lost: u64,
}

impl CaptureTrace {
    pub fn new(binding: CaptureBinding, limit: usize) -> Result<Self, CaptureError> {
        binding.validate()?;
        if limit == 0 || limit > MAX_CAPTURE_RECORDS {
            return Err(CaptureError::Capacity);
        }
        Ok(Self {
            binding,
            frames: Vec::with_capacity(limit),
            limit,
            lost: 0,
        })
    }

    pub fn record(&mut self, timestamp_ns: u64, direction: Direction, bytes: &[u8]) {
        if bytes.len() > MAX_ETHERNET_FRAME_LEN
            || self.frames.len() == self.limit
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

    pub fn write(&self, pcap: &Path, sidecar: &Path) -> Result<(), CaptureError> {
        let mut bytes = Vec::with_capacity(
            PCAP_HEADER
                + self
                    .frames
                    .iter()
                    .map(|f| RECORD_HEADER + f.len)
                    .sum::<usize>(),
        );
        bytes.extend_from_slice(&0xa1b23c4du32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&(MAX_ETHERNET_FRAME_LEN as u32).to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        for frame in &self.frames {
            let relative = frame
                .timestamp_ns
                .checked_sub(self.binding.clock_origin_ns)
                .ok_or(CaptureError::TimeRegression)?;
            let seconds =
                u32::try_from(relative / 1_000_000_000).map_err(|_| CaptureError::Container)?;
            bytes.extend_from_slice(&seconds.to_le_bytes());
            bytes.extend_from_slice(&((relative % 1_000_000_000) as u32).to_le_bytes());
            bytes.extend_from_slice(&(frame.len as u32).to_le_bytes());
            bytes.extend_from_slice(&(frame.len as u32).to_le_bytes());
            bytes.extend_from_slice(frame.bytes());
        }
        let metadata = Sidecar {
            binding: self.binding.clone(),
            pcap_sha256: hash(&bytes),
            record_count: self.frames.len(),
            lost_records: self.lost,
            directions: self.frames.iter().map(|f| f.direction).collect(),
        };
        fs::write(pcap, &bytes)?;
        fs::write(sidecar, serde_json::to_vec_pretty(&metadata)?)?;
        Ok(())
    }

    pub fn load(
        pcap: &Path,
        sidecar: &Path,
        expected: &CaptureBinding,
    ) -> Result<Self, CaptureError> {
        if fs::metadata(sidecar)?.len() > MAX_SIDECAR_BYTES {
            return Err(CaptureError::Capacity);
        }
        let metadata: Sidecar = serde_json::from_slice(&fs::read(sidecar)?)?;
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
        let maximum_bytes =
            PCAP_HEADER + metadata.record_count * (RECORD_HEADER + MAX_ETHERNET_FRAME_LEN);
        if fs::metadata(pcap)?.len() > maximum_bytes as u64 {
            return Err(CaptureError::Container);
        }
        let bytes = fs::read(pcap)?;
        if hash(&bytes) != metadata.pcap_sha256 {
            return Err(CaptureError::HashMismatch);
        }
        if bytes.len() < PCAP_HEADER
            || bytes[..4] != 0xa1b23c4du32.to_le_bytes()
            || read_u16(&bytes, 4)? != 2
            || read_u16(&bytes, 6)? != 4
            || read_u32(&bytes, 8)? != 0
            || read_u32(&bytes, 12)? != 0
            || read_u32(&bytes, 16)? != MAX_ETHERNET_FRAME_LEN as u32
            || read_u32(&bytes, 20)? != 1
        {
            return Err(CaptureError::Container);
        }
        let mut trace = Self::new(metadata.binding, metadata.record_count)?;
        let mut offset = PCAP_HEADER;
        for direction in metadata.directions {
            let seconds = read_u32(&bytes, offset)?;
            let nanos = read_u32(&bytes, offset + 4)?;
            let len = read_u32(&bytes, offset + 8)? as usize;
            if nanos >= 1_000_000_000
                || len > MAX_ETHERNET_FRAME_LEN
                || len != read_u32(&bytes, offset + 12)? as usize
            {
                return Err(CaptureError::Container);
            }
            offset = offset
                .checked_add(RECORD_HEADER)
                .ok_or(CaptureError::Container)?;
            let end = offset.checked_add(len).ok_or(CaptureError::Container)?;
            let payload = bytes.get(offset..end).ok_or(CaptureError::Container)?;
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
            offset = end;
        }
        if offset != bytes.len() {
            return Err(CaptureError::Container);
        }
        Ok(trace)
    }
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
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
    TimeRegression,
    UnexpectedTx,
    TxMismatch,
    TxTimeMismatch,
    UnconsumedRecords,
}

pub struct ReplayPort {
    trace: CaptureTrace,
    cursor: usize,
    now_ns: u64,
}

impl ReplayPort {
    pub fn new(trace: CaptureTrace) -> Self {
        let now_ns = trace.binding.clock_origin_ns;
        Self {
            trace,
            cursor: 0,
            now_ns,
        }
    }

    pub fn advance_to(&mut self, now_ns: u64) -> Result<(), ReplayError> {
        if now_ns < self.now_ns {
            return Err(ReplayError::TimeRegression);
        }
        self.now_ns = now_ns;
        Ok(())
    }

    pub fn finish(&self) -> Result<(), ReplayError> {
        if self.cursor == self.trace.frames.len() {
            Ok(())
        } else {
            Err(ReplayError::UnconsumedRecords)
        }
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
        let frame = self
            .trace
            .frames
            .get(self.cursor)
            .ok_or(ReplayError::UnexpectedTx)?;
        if frame.direction != Direction::Tx {
            return Err(ReplayError::UnexpectedTx);
        }
        if frame.timestamp_ns != self.now_ns {
            return Err(ReplayError::TxTimeMismatch);
        }
        if frame.bytes() != bytes {
            return Err(ReplayError::TxMismatch);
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
        self.cursor += 1;
        Ok(RxPoll::Frame(frame.len))
    }
}
