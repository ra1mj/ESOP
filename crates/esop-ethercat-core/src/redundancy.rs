//! Single-active, same-direction path redundancy for dedicated EtherCAT links.
//!
//! Each transmission gets a unique locally administered source MAC. Both
//! paths must preserve that MAC, return to the sending port, and reach the
//! same configured stations in the same order. Cross-port returns latch a
//! fault. This adapter does not merge partial ring responses or retry writes.

use crate::wire::{Command, DatagramHeader, FrameView, MAX_ETHERNET_FRAME_LEN, WireError};
use crate::{DcTopology, EthercatPort, LinkState, RxPoll, SlaveMonitorSnapshot, SpscRing};

const MAX_SEQUENCE: u64 = (1 << 46) - 1;
const ACTIVE_POLLS: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RedundantPath {
    Primary,
    Backup,
}

impl RedundantPath {
    fn other(self) -> Self {
        match self {
            Self::Primary => Self::Backup,
            Self::Backup => Self::Primary,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RedundancyConfigError {
    InvalidCapacity,
    InvalidTimeout,
    InvalidSequence,
}

#[derive(Debug, Eq, PartialEq)]
pub enum RedundancyError<E> {
    NoActivePath,
    LinkDown(RedundantPath),
    OutstandingFrames,
    Capacity,
    InvalidFrame(WireError),
    DuplicateIndex(u8),
    SequenceExhausted,
    DeadlineOverflow,
    UnexpectedReturnPath,
    Tx(RedundantPath, E),
    Rx(RedundantPath, E),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RedundancyEventKind {
    LinkDown,
    LinkUp,
    Failover,
    Stopped,
    Recovered,
    Expired,
    Superseded,
    Unmatched,
    Malformed,
    UnexpectedReturnPath,
    TxError,
    RxError,
    ClockRegression,
    SequenceExhausted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RedundancyEvent {
    pub timestamp_ns: u64,
    pub path: RedundantPath,
    pub kind: RedundancyEventKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RedundancySnapshot {
    pub active: Option<RedundantPath>,
    pub primary_link: LinkState,
    pub backup_link: LinkState,
    /// A standby receive error disqualifies this path until maintenance.
    pub backup_faulted: bool,
    pub pending: usize,
    pub failovers: u64,
    pub recoveries: u64,
    pub expired: u64,
    pub invalidated: u64,
    pub rejected: u64,
    pub tx_errors: u64,
    pub rx_errors: u64,
    pub lost_events: u64,
    pub last_event: Option<RedundancyEvent>,
}

#[derive(Clone, Copy)]
struct Pending {
    tag: [u8; 6],
    source: [u8; 6],
    destination: [u8; 6],
    deadline_ns: u64,
    indices: [u64; 4],
    count: usize,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity {
    ordinal: usize,
    command: Command,
    address: u32,
    length: u16,
}

impl Identity {
    fn new(ordinal: usize, header: DatagramHeader) -> Self {
        // AP and broadcast ADP change on every traversed ESC. The master's
        // response policy checks the actual transit count, WKC and deadline.
        let address = match header.command {
            Command::Aprd
            | Command::Apwr
            | Command::Aprw
            | Command::Armw
            | Command::Brd
            | Command::Bwr
            | Command::Brw => header.address & 0xffff_0000,
            _ => header.address,
        };
        Self {
            ordinal,
            command: header.command,
            address,
            length: header.length,
        }
    }
}

/// An allocation-free adapter with room for N simultaneous Ethernet frames.
/// The primary clock remains authoritative across both paths. The caller
/// must refresh any hardware link caches before calling [Self::refresh_links].
pub struct RedundantPort<P, const N: usize = 16> {
    ports: [P; 2],
    timeout_ns: u64,
    sequence: u64,
    now: u64,
    pending: [Option<Pending>; N],
    by_index: [Option<Identity>; 256],
    stats: RedundancySnapshot,
    events: SpscRing<RedundancyEvent, 16>,
}

impl<P: EthercatPort, const N: usize> RedundantPort<P, N> {
    /// For new, drained ports. Use [Self::new_with_sequence] if delayed
    /// replies can survive an adapter restart.
    pub fn new(
        primary: P,
        backup: P,
        response_timeout_ns: u64,
    ) -> Result<Self, RedundancyConfigError> {
        Self::new_with_sequence(primary, backup, response_timeout_ns, 1 << 40)
    }

    /// Supply a non-overlapping 46-bit sequence range across restarts.
    /// A sequence is consumed even on a failed or ambiguous TX.
    pub fn new_with_sequence(
        primary: P,
        backup: P,
        response_timeout_ns: u64,
        first_sequence: u64,
    ) -> Result<Self, RedundancyConfigError> {
        if N == 0 || N > 256 {
            return Err(RedundancyConfigError::InvalidCapacity);
        }
        if response_timeout_ns == 0 {
            return Err(RedundancyConfigError::InvalidTimeout);
        }
        if !(1..=MAX_SEQUENCE).contains(&first_sequence) {
            return Err(RedundancyConfigError::InvalidSequence);
        }
        let primary_link = primary.link_state();
        let backup_link = backup.link_state();
        let active = match (primary_link, backup_link) {
            (LinkState::Up, _) => Some(RedundantPath::Primary),
            (_, LinkState::Up) => Some(RedundantPath::Backup),
            _ => None,
        };
        Ok(Self {
            now: primary.now_ns(),
            ports: [primary, backup],
            timeout_ns: response_timeout_ns,
            sequence: first_sequence,
            pending: [None; N],
            by_index: [None; 256],
            stats: RedundancySnapshot {
                active,
                primary_link,
                backup_link,
                backup_faulted: false,
                pending: 0,
                failovers: 0,
                recoveries: 0,
                expired: 0,
                invalidated: 0,
                rejected: 0,
                tx_errors: 0,
                rx_errors: 0,
                lost_events: 0,
                last_event: None,
            },
            events: SpscRing::new(),
        })
    }

    /// For link refresh and platform maintenance. Do not bypass the adapter
    /// to send frames or replace a port while the adapter owns requests.
    pub fn ports_mut(&mut self) -> (&mut P, &mut P) {
        let [primary, backup] = &mut self.ports;
        (primary, backup)
    }

    pub const fn snapshot(&self) -> RedundancySnapshot {
        self.stats
    }

    pub fn pop_event(&self) -> Option<RedundancyEvent> {
        self.events.split().1.pop()
    }

    fn record(&mut self, path: RedundantPath, kind: RedundancyEventKind) {
        let event = RedundancyEvent {
            timestamp_ns: self.now,
            path,
            kind,
        };
        self.stats.last_event = Some(event);
        if self.events.split().0.push(event).is_err() {
            self.stats.lost_events = self.stats.lost_events.saturating_add(1);
        }
    }

    fn stop(&mut self, path: RedundantPath, kind: RedundancyEventKind) {
        self.stats.active = None;
        self.stats.invalidated = self
            .stats
            .invalidated
            .saturating_add(self.stats.pending as u64);
        self.pending.fill(None);
        self.stats.pending = 0;
        self.record(path, kind);
    }

    fn lose_path(&mut self, path: RedundantPath) {
        if self.stats.active != Some(path) {
            if path == RedundantPath::Backup {
                self.stats.backup_faulted = true;
            }
            return;
        }
        if path == RedundantPath::Primary
            && self.stats.backup_link == LinkState::Up
            && !self.stats.backup_faulted
        {
            self.stop(path, RedundancyEventKind::Failover);
            self.stats.active = Some(RedundantPath::Backup);
            self.stats.failovers = self.stats.failovers.saturating_add(1);
        } else {
            self.stop(path, RedundancyEventKind::Stopped);
        }
    }

    fn retire(&mut self, i: usize) {
        self.pending[i] = None;
        self.stats.pending -= 1;
    }

    fn update_time(&mut self) {
        let now = self.now_ns();
        if now < self.now {
            if let Some(active) = self.stats.active {
                self.stop(active, RedundancyEventKind::ClockRegression);
            }
            return;
        }
        self.now = now;
        let Some(active) = self.stats.active else {
            return;
        };
        for i in 0..N {
            if self.pending[i].is_some_and(|p| now >= p.deadline_ns) {
                self.retire(i);
                self.stats.expired = self.stats.expired.saturating_add(1);
                self.record(active, RedundancyEventKind::Expired);
            }
        }
    }

    /// Observe carrier changes, retire expired frames and fail over once
    /// from primary to backup. Returning carrier never re-arms a path.
    pub fn refresh_links(&mut self) {
        self.update_time();
        for path in [RedundantPath::Primary, RedundantPath::Backup] {
            let state = self.ports[path as usize].link_state();
            let previous = match path {
                RedundantPath::Primary => &mut self.stats.primary_link,
                RedundantPath::Backup => &mut self.stats.backup_link,
            };
            if *previous != state {
                *previous = state;
                self.record(
                    path,
                    match state {
                        LinkState::Down => RedundancyEventKind::LinkDown,
                        LinkState::Up => RedundancyEventKind::LinkUp,
                    },
                );
            }
        }
        if let Some(active) = self.stats.active
            && self.ports[active as usize].link_state() == LinkState::Down
        {
            self.lose_path(active);
        }
    }

    /// Explicit maintenance handover. The caller must inhibit motion, verify
    /// path equivalence, and reconstruct startup state as required. This
    /// operation cannot grant motion permission or replay earlier writes.
    pub fn recover(&mut self, path: RedundantPath) -> Result<(), RedundancyError<P::Error>> {
        self.refresh_links();
        if self.stats.pending != 0 {
            return Err(RedundancyError::OutstandingFrames);
        }
        if self.ports[path as usize].link_state() != LinkState::Up {
            return Err(RedundancyError::LinkDown(path));
        }
        if self.sequence > MAX_SEQUENCE {
            return Err(RedundancyError::SequenceExhausted);
        }
        if self.now_ns() < self.now {
            return Err(RedundancyError::NoActivePath);
        }
        self.stats.backup_faulted = false;
        self.stats.active = Some(path);
        self.stats.recoveries = self.stats.recoveries.saturating_add(1);
        self.record(path, RedundancyEventKind::Recovered);
        Ok(())
    }

    fn reject(&mut self, path: RedundantPath, kind: RedundancyEventKind) {
        self.stats.rejected = self.stats.rejected.saturating_add(1);
        self.record(path, kind);
    }

    fn matches_frame(&self, p: Pending, frame: FrameView<'_>) -> bool {
        if p.destination != frame.destination || p.count != frame.datagram_count() {
            return false;
        }
        frame.datagrams().enumerate().all(|(order, d)| {
            let Ok(d) = d else { return false };
            let index = d.header.index as usize;
            p.indices[index / 64] & (1 << (index % 64)) != 0
                && self.by_index[index] == Some(Identity::new(order, d.header))
        })
    }

    fn accept(
        &mut self,
        path: RedundantPath,
        bytes: &mut [u8],
    ) -> Result<bool, RedundancyError<P::Error>> {
        let Ok(frame) = FrameView::parse(bytes) else {
            self.reject(path, RedundancyEventKind::Malformed);
            return Ok(false);
        };
        let Some((i, pending)) = self
            .pending
            .iter()
            .enumerate()
            .find_map(|(i, slot)| slot.filter(|p| p.tag == frame.source).map(|p| (i, p)))
        else {
            self.reject(path, RedundancyEventKind::Unmatched);
            return Ok(false);
        };
        if !self.matches_frame(pending, frame) {
            self.reject(path, RedundancyEventKind::Malformed);
            return Ok(false);
        }
        if self.stats.active != Some(path) {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            self.stop(path, RedundancyEventKind::UnexpectedReturnPath);
            return Err(RedundancyError::UnexpectedReturnPath);
        }
        bytes[6..12].copy_from_slice(&pending.source);
        self.retire(i);
        Ok(true)
    }
}

impl<P: EthercatPort, const N: usize> EthercatPort for RedundantPort<P, N> {
    type Error = RedundancyError<P::Error>;

    fn link_state(&self) -> LinkState {
        self.stats.active.map_or(LinkState::Down, |path| {
            self.ports[path as usize].link_state()
        })
    }

    fn now_ns(&self) -> u64 {
        self.ports[0].now_ns()
    }

    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        self.refresh_links();
        let path = self.stats.active.ok_or(RedundancyError::NoActivePath)?;
        let view = FrameView::parse(frame).map_err(RedundancyError::InvalidFrame)?;
        let deadline_ns = self
            .now
            .checked_add(self.timeout_ns)
            .ok_or(RedundancyError::DeadlineOverflow)?;
        if self.sequence > MAX_SEQUENCE {
            self.stop(path, RedundancyEventKind::SequenceExhausted);
            return Err(RedundancyError::SequenceExhausted);
        }
        let mut indices = [0u64; 4];
        for d in view.datagrams() {
            let index = d.map_err(RedundancyError::InvalidFrame)?.header.index;
            let word = &mut indices[index as usize / 64];
            let bit = 1 << (index % 64);
            if *word & bit != 0 {
                return Err(RedundancyError::DuplicateIndex(index));
            }
            *word |= bit;
        }
        // The upper layer owns index leases. A new request for the same
        // index retires the entire earlier frame, including its other PDUs.
        for i in 0..N {
            if self.pending[i]
                .is_some_and(|p| p.indices.iter().zip(indices).any(|(a, b)| a & b != 0))
            {
                self.retire(i);
                self.stats.invalidated = self.stats.invalidated.saturating_add(1);
                self.record(path, RedundancyEventKind::Superseded);
            }
        }
        let slot = self
            .pending
            .iter()
            .position(Option::is_none)
            .ok_or(RedundancyError::Capacity)?;
        let seq = self.sequence.to_be_bytes();
        let tag = [(seq[2] << 2) | 2, seq[3], seq[4], seq[5], seq[6], seq[7]];
        self.sequence += 1;
        let mut bytes = [0; MAX_ETHERNET_FRAME_LEN];
        bytes[..frame.len()].copy_from_slice(frame);
        bytes[6..12].copy_from_slice(&tag);
        if let Err(error) = self.ports[path as usize].tx_submit(&bytes[..frame.len()]) {
            self.stats.tx_errors = self.stats.tx_errors.saturating_add(1);
            self.record(path, RedundancyEventKind::TxError);
            self.lose_path(path);
            return Err(RedundancyError::Tx(path, error));
        }
        for (ordinal, d) in view.datagrams().enumerate() {
            let header = d.map_err(RedundancyError::InvalidFrame)?.header;
            self.by_index[header.index as usize] = Some(Identity::new(ordinal, header));
        }
        self.pending[slot] = Some(Pending {
            tag,
            source: view.source,
            destination: view.destination,
            deadline_ns,
            indices,
            count: view.datagram_count(),
        });
        self.stats.pending += 1;
        Ok(())
    }

    fn rx_poll(
        &mut self,
        destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
    ) -> Result<RxPoll, Self::Error> {
        let previous = self.stats.active;
        self.refresh_links();
        let Some(active) = self.stats.active else {
            return Ok(RxPoll::LinkDown);
        };
        if previous != Some(active) {
            return Ok(RxPoll::LinkDown);
        }

        // Inspect the standby once for accidental ring closure. The active
        // side gets one extra read for a stale duplicate, even on a frozen clock.
        for path in [active.other(), active] {
            if self.ports[path as usize].link_state() == LinkState::Down
                || (path == RedundantPath::Backup && self.stats.backup_faulted)
            {
                continue;
            }
            let budget = if path == active { ACTIVE_POLLS } else { 1 };
            for _ in 0..budget {
                let result = self.ports[path as usize].rx_poll(destination);
                self.update_time();
                if self.stats.active.is_none() {
                    return Ok(RxPoll::LinkDown);
                }
                match result {
                    Ok(RxPoll::Empty) => break,
                    Ok(RxPoll::LinkDown) => {
                        match path {
                            RedundantPath::Primary => self.stats.primary_link = LinkState::Down,
                            RedundantPath::Backup => self.stats.backup_link = LinkState::Down,
                        }
                        self.record(path, RedundancyEventKind::LinkDown);
                        self.lose_path(path);
                        if path == active {
                            return Ok(RxPoll::LinkDown);
                        }
                        break;
                    }
                    Err(error) => {
                        self.stats.rx_errors = self.stats.rx_errors.saturating_add(1);
                        self.record(path, RedundancyEventKind::RxError);
                        self.lose_path(path);
                        if path == active {
                            return Err(RedundancyError::Rx(path, error));
                        }
                        break;
                    }
                    Ok(RxPoll::Frame(length)) => {
                        let Some(bytes) = destination.get_mut(..length) else {
                            self.reject(path, RedundancyEventKind::Malformed);
                            continue;
                        };
                        if self.accept(path, bytes)? {
                            return Ok(RxPoll::Frame(length));
                        }
                    }
                }
            }
        }
        Ok(RxPoll::Empty)
    }
}

/// A candidate lost physical segment supported by two fresh DL observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkFaultLocation {
    pub upstream_position: u16,
    pub downstream_position: u16,
    pub upstream_port: u8,
    pub downstream_port: u8,
}

/// Find one unambiguous missing segment in the startup physical tree.
/// Inspect this outside the cyclic thread. Missing, duplicated, stale, or
/// future observations cannot establish a cable fault.
pub fn locate_link_fault<const S: usize>(
    topology: &DcTopology<S>,
    samples: &[SlaveMonitorSnapshot],
    now_ns: u64,
    max_age_ns: u64,
) -> Option<LinkFaultLocation> {
    if samples.len() != topology.len() {
        return None;
    }
    let fresh = |position: u16, station_address: u16| {
        let mut matches = samples.iter().filter(|s| s.position == position);
        let snapshot = matches.next()?;
        (matches.next().is_none()
            && snapshot.station_address == station_address
            && snapshot.error.is_none()
            && snapshot.sample_sequence != 0
            && snapshot.observed_at_ns <= snapshot.completed_at_ns
            && snapshot.completed_at_ns <= now_ns
            && snapshot.age_ns(now_ns).is_some_and(|age| age <= max_age_ns))
        .then_some(snapshot.dl_status)
    };
    let mut found = None;
    for parent in topology.slaves() {
        for (port, edge) in parent.ports.iter().enumerate().skip(1) {
            let Some(child) = edge.next_slave_position.and_then(|p| topology.slave(p)) else {
                continue;
            };
            if !edge.link.link_up || !child.ports[0].link.link_up {
                continue;
            }
            let Some(upstream) = fresh(parent.position, parent.station_address) else {
                continue;
            };
            let Some(downstream) = fresh(child.position, child.station_address) else {
                continue;
            };
            if upstream & (1 << (4 + port)) == 0 && downstream & (1 << 4) == 0 {
                if found.is_some() {
                    return None;
                }
                found = Some(LinkFaultLocation {
                    upstream_position: parent.position,
                    downstream_position: child.position,
                    upstream_port: port as u8,
                    downstream_port: 0,
                });
            }
        }
    }
    found
}
