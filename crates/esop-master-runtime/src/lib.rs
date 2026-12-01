#![no_std]
#![allow(clippy::result_large_err)]

//! Reusable allocation-free `no_std` EtherCAT software master composition.
//!
//! Ownership progresses through three explicit phases without self-referential
//! borrows or post-activation heap allocation:
//! 1. [`MasterStartup`] drives online discovery, SII/mailbox/register/DC
//!    verification, and the PREOP configuration barrier to `OP`.
//! 2. [`MasterReady`] freezes [`ActivatedProduct`](esop_product_config::ActivatedProduct)
//!    against observed slave records, `ProcBuf` layout headers, and unique
//!    CoE mailbox transport tokens.
//! 3. [`MasterRuntime`] binds caller-owned [`MasterDomainStorage`] with the
//!    frozen schedule, lifecycle guard, production service scheduler, bounded
//!    SDO/register/recovery controllers, and verified shutdown handling.

mod runtime;
mod startup;

pub use runtime::{
    CycleInputs, InvalidShutdownDeadline, MasterCycleError, MasterCycleOutcome, MasterIoError,
    MasterReconfigureError, MasterRuntime, MasterRuntimeConfig, MasterRuntimeError,
    MasterRuntimeSnapshot, MasterSdoError, MasterShutdownError, MasterShutdownStatus,
};
pub use startup::{
    DEFAULT_MAX_CONTROL_EXCLUSIONS, MasterDomainStorage, MasterReady, MasterStartup,
    MasterStartupConfig, MasterStartupError, MasterStartupPhase, MasterStartupStep,
};

use esop_ethercat_core::{
    ControlError, ControlRequestPool, DcCyclicConfig, DcCyclicSync, DcMonitor,
};
use esop_product_config::{ProductStartupError, StaticProductConfig};

pub const DEFAULT_STATION_BASE: u16 = 0x1001;
pub const DEFAULT_DC_DATAGRAM_INDEX: u8 = 250;
pub const DEFAULT_MONITOR_DATAGRAM_INDEX: u8 = 230;
pub const DEFAULT_REGISTER_DATAGRAM_INDEX: u8 = 231;
pub const DEFAULT_RECOVERY_EVENTS: usize = 16;
pub const DEFAULT_EMERGENCY_EVENTS: usize = 16;

pub(crate) fn select_control_pool<
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const REQUESTS: usize,
>(
    product: &StaticProductConfig<'_, SLAVES, DOMAINS, AXES>,
    dc_index: Option<u8>,
    monitor_index: Option<u8>,
) -> Result<ControlRequestPool<REQUESTS>, ControlError> {
    let mut used = [false; 256];
    let mut excluded = [0u8; DEFAULT_MAX_CONTROL_EXCLUSIONS];
    let mut excluded_len = 0usize;

    for datagram in product.datagrams {
        let idx = datagram.spec.index;
        if !used[usize::from(idx)] {
            used[usize::from(idx)] = true;
            if excluded_len >= excluded.len() {
                return Err(ControlError::DatagramIndicesExhausted);
            }
            excluded[excluded_len] = idx;
            excluded_len += 1;
        }
    }
    for extra in [dc_index, monitor_index].into_iter().flatten() {
        if !used[usize::from(extra)] {
            used[usize::from(extra)] = true;
            if excluded_len >= excluded.len() {
                return Err(ControlError::DatagramIndicesExhausted);
            }
            excluded[excluded_len] = extra;
            excluded_len += 1;
        }
    }

    let mut chosen = [0u8; REQUESTS];
    let mut found = 0usize;
    let mut candidate = 220u8;
    for _ in 0..=255u16 {
        if !used[usize::from(candidate)] {
            chosen[found] = candidate;
            found += 1;
            if found == REQUESTS {
                break;
            }
        }
        candidate = candidate.wrapping_add(1);
    }
    if found != REQUESTS {
        return Err(ControlError::DatagramIndicesExhausted);
    }
    ControlRequestPool::new_with_datagram_indices_excluding(&chosen, &excluded[..excluded_len])
}

pub(crate) fn build_cyclic_dc<const SLAVES: usize, const DOMAINS: usize, const AXES: usize>(
    product: &StaticProductConfig<'_, SLAVES, DOMAINS, AXES>,
    dc_datagram_index: u8,
) -> Result<(DcCyclicSync, bool), ProductStartupError> {
    let dc_count = product.slaves.iter().filter(|s| s.dc_required).count() as u16;
    if dc_count == 0 {
        if product.slaves.iter().any(|s| s.dc_reference_clock) {
            let bad = product
                .slaves
                .iter()
                .find(|s| s.dc_reference_clock)
                .map(|s| s.position)
                .unwrap_or(0);
            return Err(ProductStartupError::DcReferenceRequiresRequired { position: bad });
        }
        return Ok((DcCyclicSync::disabled(), false));
    }
    let reference = product
        .slaves
        .iter()
        .find(|s| s.dc_reference_clock)
        .ok_or(ProductStartupError::DcSyncReferenceRequired)?;
    let mut config = DcCyclicConfig::new(reference.station_address, dc_datagram_index, 0);
    config.expected_wkc = dc_count;
    Ok((
        DcCyclicSync::new_with_bus_transit_count(
            config,
            DcMonitor::new(5_000, 1_000, 3, 2),
            SLAVES as u16,
        ),
        true,
    ))
}
