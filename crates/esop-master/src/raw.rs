//! Inhibited Linux development port. Both physical interfaces in a pair
//! must be independently usable in the same topology order.
use super::{PortBackendError, realtime};
use esop_ethercat_core::{
    EthercatPort, LinkState, RedundantPort, RxPoll, wire::MAX_ETHERNET_FRAME_LEN,
};
use esop_ethercat_linux_port::LinuxRawPort;
use serde_json::{Value, json};

enum Links {
    Single(LinuxRawPort),
    Pair(Box<RedundantPort<LinuxRawPort>>),
}

pub(super) struct Raw {
    links: Links,
    clock_origin: u64,
}

impl Raw {
    pub fn open(primary: &str, backup: Option<&str>, period: u64) -> Result<Self, String> {
        let first = LinuxRawPort::open(primary).map_err(|e| format!("open {primary}: {e}"))?;
        // Align the primary's process-relative clock with CLOCK_MONOTONIC
        // once. Subsequent sleeps use absolute targets on that same clock.
        let clock_origin = realtime::now_ns()
            .map_err(|e| e.to_string())?
            .saturating_sub(first.now_ns());
        let links = if let Some(name) = backup {
            let second = LinuxRawPort::open(name).map_err(|e| format!("open {name}: {e}"))?;
            if first.interface_index() == second.interface_index() {
                return Err("redundant paths must use distinct interfaces".into());
            }
            let first_sequence = 1 + (clock_origin & ((1 << 45) - 1));
            let pair = RedundantPort::new_with_sequence(
                first,
                second,
                period.saturating_mul(2).max(20_000_000),
                first_sequence,
            )
            .map_err(|e| format!("invalid backup port configuration: {e:?}"))?;
            Links::Pair(Box::new(pair))
        } else {
            Links::Single(first)
        };
        Ok(Self {
            links,
            clock_origin,
        })
    }

    pub fn advance_to(&mut self, target: u64) -> Result<(), PortBackendError> {
        if target > self.now_ns() {
            realtime::sleep_until(self.clock_origin.saturating_add(target))
                .map_err(PortBackendError::Raw)?;
        }
        match &mut self.links {
            Links::Single(port) => {
                port.refresh_link_state().map_err(PortBackendError::Raw)?;
            }
            Links::Pair(pair) => {
                // A failed refresh marks that device Down. Refresh both
                // before allowing the adapter to choose a remaining path.
                let (primary, backup) = pair.ports_mut();
                let a = primary.refresh_link_state();
                let b = backup.refresh_link_state();
                pair.refresh_links();
                if let (Err(error), Err(_)) = (a, b) {
                    return Err(PortBackendError::Raw(error));
                }
            }
        }
        Ok(())
    }

    pub fn diagnostics(&self) -> Value {
        let Links::Pair(pair) = &self.links else {
            return Value::Null;
        };
        let stats = pair.snapshot();
        let mut events = Vec::new();
        while let Some(event) = pair.pop_event() {
            events.push(
                json!({"timestamp_ns": event.timestamp_ns, "path": format!("{:?}", event.path),
                "kind": format!("{:?}",event.kind)}),
            );
        }
        json!({
            "active": stats.active.map(|p|format!("{p:?}")),
            "primary_up": stats.primary_link == LinkState::Up,
            "backup_up": stats.backup_link == LinkState::Up,
            "pending": stats.pending, "failovers": stats.failovers, "recoveries": stats.recoveries,
            "expired": stats.expired, "invalidated": stats.invalidated, "rejected": stats.rejected,
            "tx_errors": stats.tx_errors, "rx_errors": stats.rx_errors,
            "backup_faulted": stats.backup_faulted,
            "last_event": stats.last_event.map(|event|json!({"timestamp_ns":event.timestamp_ns,
                "path":format!("{:?}",event.path),"kind":format!("{:?}",event.kind)})),
            "lost_events": stats.lost_events, "events": events,
        })
    }
}

impl EthercatPort for Raw {
    type Error = PortBackendError;
    fn link_state(&self) -> LinkState {
        match &self.links {
            Links::Single(p) => p.link_state(),
            Links::Pair(p) => p.link_state(),
        }
    }
    fn now_ns(&self) -> u64 {
        match &self.links {
            Links::Single(p) => p.now_ns(),
            Links::Pair(p) => p.now_ns(),
        }
    }
    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        match &mut self.links {
            Links::Single(p) => p.tx_submit(frame).map_err(PortBackendError::Raw),
            Links::Pair(p) => p.tx_submit(frame).map_err(PortBackendError::Redundant),
        }
    }
    fn rx_poll(&mut self, dst: &mut [u8; MAX_ETHERNET_FRAME_LEN]) -> Result<RxPoll, Self::Error> {
        match &mut self.links {
            Links::Single(p) => p.rx_poll(dst).map_err(PortBackendError::Raw),
            Links::Pair(p) => p.rx_poll(dst).map_err(PortBackendError::Redundant),
        }
    }
}
