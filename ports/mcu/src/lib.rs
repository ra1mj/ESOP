//! Bare-metal polling port. Link exactly one board implementation of
//! `boards/esop_mcu.h`. The board owns all DMA memory, never a Rust slice.
#![no_std]

use core::{cell::Cell, marker::PhantomData, num::NonZeroU32};
use esop_ethercat_core::{
    EthercatPort, LinkState, PortError, RxPoll,
    wire::{
        ETHERCAT_ETHERTYPE, ETHERNET_HEADER_LEN, MAX_ETHERNET_FRAME_LEN, MIN_ETHERNET_FRAME_LEN,
    },
};

// Standard, untagged Ethernet without the four-byte FCS.
pub const MAX_FRAME: usize = ETHERNET_HEADER_LEN + 1500;
pub const LINK_TTL_NS: u64 = 100_000_000;

unsafe extern "C" {
    fn esop_mcu_timer_hz() -> u32;
    fn esop_mcu_ticks() -> u32;
    fn esop_mcu_phy_100fd() -> i32;
    fn esop_mcu_tx(frame: *const u8, len: u32) -> i32;
    fn esop_mcu_rx(dst: *mut u8, capacity: u32) -> i32;
}

/// A single polling owner, bound to the CPU that initialized the MAC.
/// Calls to `refresh_link` may perform MDIO transactions. Schedule them outside
/// the cyclic deadline and more frequently than [LINK_TTL_NS].
pub struct McuPort {
    hz: NonZeroU32,
    last: Cell<u32>,
    elapsed: Cell<u64>,
    remainder: Cell<u32>,
    bad_clock: Cell<bool>,
    link_sample: Option<u64>,
    _single_core: PhantomData<*mut ()>,
}

impl McuPort {
    /// Attach after board initialization. Starts with link down until sampled.
    ///
    /// # Safety
    /// Link the matching SDK adapter, initialize it once, and ensure exclusive
    /// use on one core. No other task, interrupt or C caller may touch the MAC,
    /// its clock, callbacks or DMA storage while the port exists. The counter
    /// must advance at a constant rate and be sampled at least every half-wrap.
    pub unsafe fn attach() -> Result<Self, PortError> {
        // SAFETY: required by the caller's initialization and ownership contract.
        let hz = NonZeroU32::new(unsafe { esop_mcu_timer_hz() }).ok_or(PortError::HardwareFault)?;
        // SAFETY: the initialized timer can be sampled without a DMA operation.
        let last = unsafe { esop_mcu_ticks() };
        Ok(Self {
            hz,
            last: Cell::new(last),
            elapsed: Cell::new(0),
            remainder: Cell::new(0),
            bad_clock: Cell::new(false),
            link_sample: None,
            _single_core: PhantomData,
        })
    }

    /// Invalidate previous evidence before reading the PHY. Missing or failed
    /// reads never extend a previously valid link.
    pub fn refresh_link(&mut self) -> Result<LinkState, PortError> {
        self.link_sample = None;
        let sampled_at = self.now_ns();
        if self.bad_clock.get() {
            return Err(PortError::HardwareFault);
        }
        // SAFETY: attach established exclusive ownership, including MDIO.
        match unsafe { esop_mcu_phy_100fd() } {
            1 => self.link_sample = Some(sampled_at),
            0 => (),
            _ => return Err(PortError::HardwareFault),
        }
        Ok(self.link_state())
    }

    pub fn clock_faulted(&self) -> bool {
        self.bad_clock.get()
    }
}

impl EthercatPort for McuPort {
    type Error = PortError;

    fn link_state(&self) -> LinkState {
        let now = self.now_ns();
        if !self.bad_clock.get() && self.link_sample.is_some_and(|at| now - at < LINK_TTL_NS) {
            LinkState::Up
        } else {
            LinkState::Down
        }
    }

    fn now_ns(&self) -> u64 {
        // SAFETY: attach established the lifetime of the board timer.
        let delta = unsafe { esop_mcu_ticks() }.wrapping_sub(self.last.get());
        if delta > i32::MAX as u32 {
            self.bad_clock.set(true);
        }
        if self.bad_clock.get() || delta == 0 {
            return self.elapsed.get();
        }
        self.last.set(self.last.get().wrapping_add(delta));
        // Retain the fractional tick so polling frequency cannot induce drift.
        let scaled = u64::from(delta) * 1_000_000_000 + u64::from(self.remainder.get());
        let hz = u64::from(self.hz.get());
        self.remainder.set((scaled % hz) as u32);
        self.elapsed
            .set(self.elapsed.get().saturating_add(scaled / hz));
        self.elapsed.get()
    }

    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), PortError> {
        if self.link_state() != LinkState::Up {
            return Err(PortError::LinkDown);
        }
        if !(MIN_ETHERNET_FRAME_LEN..=MAX_FRAME).contains(&frame.len()) {
            return Err(PortError::BufferTooSmall);
        }
        if frame[12..14] != ETHERCAT_ETHERTYPE.to_be_bytes() {
            return Err(PortError::TxUnavailable);
        }
        // SAFETY: synchronous copy into a CPU-owned DMA slot, no retained borrow.
        match unsafe { esop_mcu_tx(frame.as_ptr(), frame.len() as u32) } {
            0 => Ok(()),
            1 => Err(PortError::TxUnavailable),
            _ => Err(PortError::HardwareFault),
        }
    }

    fn rx_poll(&mut self, dst: &mut [u8; MAX_ETHERNET_FRAME_LEN]) -> Result<RxPoll, PortError> {
        if self.link_state() != LinkState::Up {
            return Ok(RxPoll::LinkDown);
        }
        // SAFETY: the SDK adapter copies at most capacity bytes before returning.
        let len = unsafe { esop_mcu_rx(dst.as_mut_ptr(), MAX_FRAME as u32) };
        match len {
            0 => Ok(RxPoll::Empty),
            -2 => Err(PortError::RxUnavailable),
            n if n >= ETHERNET_HEADER_LEN as i32 && n as usize <= MAX_FRAME => {
                if dst[12..14] == ETHERCAT_ETHERTYPE.to_be_bytes() {
                    Ok(RxPoll::Frame(n as usize))
                } else {
                    // One descriptor per call, even with unrelated traffic.
                    Ok(RxPoll::Empty)
                }
            }
            _ => Err(PortError::HardwareFault),
        }
    }
}
