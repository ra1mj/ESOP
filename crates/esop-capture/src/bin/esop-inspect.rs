//! Passive, read-only compatibility check against independent EtherCAT captures.
//! No network device, motion authority or ESOP replay binding is created.
#![forbid(unsafe_code)]
use esop_capture::{
    Direction, hex,
    pcapng::{self, Packet},
};
use esop_ethercat_core::{
    EEPROM_BUSY, EEPROM_ERROR_MASK, EEPROM_READ_COMMAND, ESC_DC_SYSTEM_TIME, ESC_EEPROM_ADDRESS,
    ESC_EEPROM_CONTROL, ESC_EEPROM_DATA, SII_SERIAL_WORD, SII_VENDOR_ID_WORD,
    register_from_address, station_from_address,
    wire::{Command, Datagram, FrameView},
};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{self, Read, Write},
    process::ExitCode,
};

const HELP: &str = "Usage: esop-inspect FILE.pcapng [--tx-source MAC --rx-source MAC | --tx-interface N --rx-interface N]
Offline Ethernet EPB inspection. MAC format: aa:bb:cc:dd:ee:ff. Interfaces are zero-based.
Without direction selectors only structural frame statistics are available.
Exit 0: all observed EtherCAT frames decoded; 1: no usable traffic, rejected frames or incomplete pairing; 2: invalid input.";
const MAX_DEVICES: usize = 256;

#[derive(Clone, Copy)]
enum Select {
    Structure,
    Mac([u8; 6], [u8; 6]),
    Interface(u32, u32),
}
impl Select {
    fn direction(self, packet: &Packet<'_>, frame: &FrameView<'_>) -> Option<Direction> {
        let (tx, rx) = match self {
            Self::Structure => return None,
            Self::Mac(a, b) => (frame.source == a, frame.source == b),
            Self::Interface(a, b) => (packet.interface == a, packet.interface == b),
        };
        if tx {
            Some(Direction::Tx)
        } else if rx {
            Some(Direction::Rx)
        } else {
            None
        }
    }
    fn parse(args: &[String]) -> Result<Self, String> {
        fn mac(value: &str) -> Result<[u8; 6], String> {
            let mut bytes = [0; 6];
            let mut parts = value.split(':');
            for b in &mut bytes {
                let Some(part) = parts
                    .next()
                    .filter(|s| s.len() == 2 && s.bytes().all(|c| c.is_ascii_hexdigit()))
                else {
                    return Err("invalid source MAC".into());
                };
                *b = u8::from_str_radix(part, 16).map_err(|_| "invalid MAC")?;
            }
            if parts.next().is_some() {
                return Err("invalid source MAC".into());
            }
            Ok(bytes)
        }
        if args.is_empty() {
            return Ok(Self::Structure);
        }
        let [first, a, second, b] = args else {
            return Err(HELP.into());
        };
        let ((tx, x), (rx, y)) = if first.starts_with("--tx-") {
            ((first, a), (second, b))
        } else {
            ((second, b), (first, a))
        };
        match (tx.as_str(), rx.as_str()) {
            ("--tx-source", "--rx-source") if mac(x)? != mac(y)? => Ok(Self::Mac(mac(x)?, mac(y)?)),
            ("--tx-interface", "--rx-interface") => {
                let a = x.parse().map_err(|_| "invalid TX interface")?;
                let b = y.parse().map_err(|_| "invalid RX interface")?;
                if a == b {
                    return Err("TX and RX interfaces must differ".into());
                }
                Ok(Self::Interface(a, b))
            }
            _ => Err("specify two distinct source MACs or two distinct interfaces".into()),
        }
    }
}

// Do not merge observations across stations, addressing modes, interfaces or sections.
#[derive(Ord, PartialOrd, Eq, PartialEq, Clone, Copy, Serialize)]
struct Station {
    section: u32,
    tx_interface: u32,
    rx_interface: u32,
    addressing: &'static str,
    address: u16,
}

#[derive(Default, Serialize)]
struct Identity {
    // In SII word order: vendor, product, revision, serial. Keep the first
    // contributing EPB and flag any conflicting repeat instead of replacing it.
    values: [Option<u32>; 4],
    packets: [Option<u64>; 4],
    conflicts: u64,
}

#[derive(Default)]
struct ReaderState {
    observations: Identity,
    word: Option<u32>,
    busy: bool,
    width: Option<usize>,
}
impl ReaderState {
    fn reset(&mut self) {
        self.word = None;
        self.busy = false;
        self.width = None;
    }

    fn observe(&mut self, tx: Datagram<'_>, rx: Datagram<'_>, packet: u64) {
        let reg = register_from_address(tx.header.address);
        let adp = station_from_address(tx.header.address);
        let inaccessible = matches!(tx.header.command, Command::Apwr | Command::Aprd)
            && station_from_address(rx.header.address).wrapping_sub(adp) <= adp.wrapping_neg();
        if inaccessible || rx.working_counter != 1 || tx.working_counter != 0 {
            self.reset();
            return;
        }
        if matches!(tx.header.command, Command::Apwr | Command::Fpwr) {
            self.reset();
            if reg == ESC_EEPROM_CONTROL
                && let [lo, hi, a, b, c, d] = tx.payload
                && u16::from_le_bytes([*lo, *hi]) & 0x0700 == EEPROM_READ_COMMAND
                && tx.payload == rx.payload
            {
                self.word = Some(u32::from_le_bytes([*a, *b, *c, *d]));
            }
            return;
        }
        let Some(word) = self.word else { return };
        let data = match reg {
            ESC_EEPROM_CONTROL if rx.payload.len() >= 2 => {
                let status = u16::from_le_bytes([rx.payload[0], rx.payload[1]]);
                if status & EEPROM_ERROR_MASK != 0 {
                    self.reset();
                    return;
                }
                self.busy = status & EEPROM_BUSY != 0;
                self.width = Some(if status & 0x40 != 0 { 8 } else { 4 });
                // Some masters read status, word address and data together.
                if rx.payload.len() >= 6 && rx.payload[2..6] != word.to_le_bytes() {
                    self.reset();
                    return;
                }
                if self.busy || rx.payload.len() <= 6 {
                    return;
                }
                &rx.payload[6..]
            }
            ESC_EEPROM_DATA if !self.busy => rx.payload,
            _ => return,
        };
        if !matches!(data.len(), 4 | 8) {
            self.reset();
            return;
        }
        let width = self.width.unwrap_or(data.len()).min(data.len());
        self.reset();
        for (i, chunk) in data[..width].as_chunks::<4>().0.iter().enumerate() {
            let Some(addr) = word.checked_add(2 * i as u32) else {
                break;
            };
            if !(u32::from(SII_VENDOR_ID_WORD)..=u32::from(SII_SERIAL_WORD)).contains(&addr)
                || addr % 2 != 0
            {
                continue;
            }
            let field = (addr as usize - SII_VENDOR_ID_WORD as usize) / 2;
            let value = u32::from_le_bytes(*chunk);
            let record = &mut self.observations;
            match record.values[field] {
                Some(v) if v != value => record.conflicts += 1,
                None => {
                    record.values[field] = Some(value);
                    record.packets[field] = Some(packet);
                }
                _ => {}
            }
        }
    }
}

fn paired(tx: &FrameView<'_>, rx: &FrameView<'_>) -> bool {
    if tx.datagram_count() != rx.datagram_count() || tx.destination != rx.destination {
        return false;
    }
    tx.datagrams()
        .zip(rx.datagrams())
        .all(|(request, response)| {
            let (Ok(request), Ok(response)) = (request, response) else {
                return false;
            };
            let (a, b) = (request.header, response.header);
            let increments = matches!(
                a.command,
                Command::Aprd
                    | Command::Apwr
                    | Command::Aprw
                    | Command::Armw
                    | Command::Brd
                    | Command::Bwr
                    | Command::Brw
            );
            a.index == b.index
                && a.command == b.command
                && a.length == b.length
                && (a.address == b.address
                    || (increments
                        && register_from_address(a.address) == register_from_address(b.address)))
        })
}

#[derive(Default, Serialize)]
struct Counts {
    decoded: u64,
    rejected: u64,
    first_rejection: Option<(u64, String)>,
    datagrams: u64,
    dc_time_datagrams: u64,
    frames_with_process_data: u64,
    tx: u64,
    rx: u64,
    unselected: u64,
    matched_pairs: u64,
    unmatched_tx: u64,
    unmatched_rx: u64,
}

#[derive(Default)]
struct Audit {
    counts: Counts,
    // One outstanding request per first datagram index, scoped to a
    // section and TX interface. The full datagram chain must still match.
    pending: BTreeMap<(u32, u32, u8), Vec<u8>>,
    stations: BTreeMap<Station, ReaderState>,
    capacity_exceeded: bool,
}

impl Audit {
    fn gap(&mut self) {
        self.counts.unmatched_tx += self.pending.len() as u64;
        self.pending.clear();
        for station in self.stations.values_mut() {
            station.reset();
        }
    }
    fn visit(&mut self, packet: Packet<'_>, select: Select) {
        let frame = match FrameView::parse(packet.bytes) {
            Ok(frame) => frame,
            Err(e) => {
                self.gap();
                self.counts.rejected += 1;
                self.counts
                    .first_rejection
                    .get_or_insert_with(|| (packet.number, format!("{e:?}")));
                return;
            }
        };
        self.counts.decoded += 1;
        self.counts.datagrams += frame.datagram_count() as u64;
        let mut process = false;
        for d in frame.datagrams().flatten() {
            process |= matches!(d.header.command, Command::Lrd | Command::Lwr | Command::Lrw);
            if matches!(d.header.command, Command::Armw | Command::Frmw)
                && register_from_address(d.header.address) == ESC_DC_SYSTEM_TIME
            {
                self.counts.dc_time_datagrams += 1;
            }
        }
        self.counts.frames_with_process_data += u64::from(process);
        if matches!(select, Select::Structure) {
            return;
        }
        let idx = frame
            .datagrams()
            .next()
            .expect("nonempty parsed frame")
            .expect("validated PDU")
            .header
            .index;
        let iface = match select {
            Select::Interface(tx, _) => tx,
            _ => packet.interface,
        };
        let section = packet.section;
        let key = (section, iface, idx);
        match select.direction(&packet, &frame) {
            None => {
                self.counts.unselected += 1;
                self.gap();
            }
            Some(Direction::Tx) => {
                self.counts.tx += 1;
                if self.pending.contains_key(&key) {
                    // Two live requests with the same key are ambiguous.
                    // Discard both instead of guessing which response won.
                    self.pending.remove(&key);
                    self.counts.unmatched_tx += 2;
                    for state in self.stations.values_mut() {
                        state.reset();
                    }
                } else if self.pending.len() < 256 {
                    self.pending.insert(key, packet.bytes.to_vec());
                } else {
                    self.capacity_exceeded = true;
                }
            }
            Some(Direction::Rx) => {
                self.counts.rx += 1;
                let Some(bytes) = self.pending.remove(&key) else {
                    self.counts.unmatched_rx += 1;
                    for state in self.stations.values_mut() {
                        state.reset();
                    }
                    return;
                };
                let request = FrameView::parse(&bytes).expect("stored validated TX");
                if !paired(&request, &frame) {
                    self.counts.unmatched_tx += 1;
                    self.counts.unmatched_rx += 1;
                    self.gap();
                    return;
                }
                self.counts.matched_pairs += 1;
                for (tx, rx) in request
                    .datagrams()
                    .flatten()
                    .zip(frame.datagrams().flatten())
                {
                    let adp = station_from_address(tx.header.address);
                    let (addressing, address) = match tx.header.command {
                        Command::Aprd | Command::Apwr => ("position", adp.wrapping_neg()),
                        Command::Fprd | Command::Fpwr => ("station", adp),
                        _ => continue,
                    };
                    if !matches!(
                        register_from_address(tx.header.address),
                        ESC_EEPROM_CONTROL | ESC_EEPROM_ADDRESS | ESC_EEPROM_DATA
                    ) {
                        continue;
                    }
                    let key = Station {
                        section,
                        tx_interface: iface,
                        rx_interface: packet.interface,
                        addressing,
                        address,
                    };
                    if self.stations.len() >= MAX_DEVICES && !self.stations.contains_key(&key) {
                        self.capacity_exceeded = true;
                        return;
                    }
                    self.stations
                        .entry(key)
                        .or_default()
                        .observe(tx, rx, packet.number);
                }
            }
        }
    }
}

struct Hashed<R> {
    inner: R,
    digest: Sha256,
}
impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(bytes)?;
        self.digest.update(&bytes[..n]);
        Ok(n)
    }
}

fn inspect(reader: impl Read, select: Select) -> Result<(serde_json::Value, bool), String> {
    let mut source = Hashed {
        inner: reader,
        digest: Sha256::new(),
    };
    let mut audit = Audit::default();
    let result = pcapng::read_ethercat(&mut source, |packet| audit.visit(packet, select))
        .map_err(|e| e.to_string())?;
    if audit.capacity_exceeded {
        return Err("more than 256 outstanding frames or SII address groups".into());
    }
    audit.gap();
    let c = &audit.counts;
    let identity: Vec<_> = audit
        .stations
        .iter()
        .filter(|(_, v)| v.observations.values.iter().any(Option::is_some))
        .map(|(k, v)| json!({"device":k,"sii":v.observations}))
        .collect();
    let clean = c.decoded > 0
        && c.rejected == 0
        && (matches!(select, Select::Structure)
            || (c.matched_pairs > 0
                && c.unmatched_tx == 0
                && c.unmatched_rx == 0
                && c.unselected == 0
                && audit
                    .stations
                    .values()
                    .all(|v| v.observations.conflicts == 0)));
    Ok((
        json!({
            "schema_version":"esop.pcapng-inspection.v1", "hardware_qualified":false,
            "sha256":hex(&source.digest.finalize()), "sections":result.sections,"interfaces":result.interfaces,
            "packets":result.packets, "ethercat_packets":result.ethercat_packets,
            "skipped_blocks":result.skipped_blocks, "counts":c,
            "direction":match select {Select::Structure=>"unspecified",Select::Mac(..)=>"source_mac",Select::Interface(..)=>"interface"},
            "sii_field_order":["vendor_id","product_code","revision","serial"],
            "identity_observations":identity,
        }),
        clean,
    ))
}

fn run() -> Result<ExitCode, String> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
        println!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    let Some((path, options)) = args.split_first() else {
        return Err(HELP.into());
    };
    let select = Select::parse(options)?;
    let input = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let (report, clean) = inspect(input, select)?;
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, &report).map_err(|e| e.to_string())?;
    out.write_all(b"\n").map_err(|e| e.to_string())?;
    Ok(if clean {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
fn main() -> ExitCode {
    run().unwrap_or_else(|err| {
        eprintln!("esop-inspect: {err}");
        ExitCode::from(2)
    })
}
