use esop_ethercat_core::{
    EthercatPort, LinkState, PortError, RxPoll, wire::MAX_ETHERNET_FRAME_LEN,
};
use esop_ethercat_sim::{Fault, VirtualBus, fixtures};
use esop_mcu_port::{MAX_FRAME, McuPort};
use std::cell::{Cell, RefCell};

#[path = "../examples/bus_probe.rs"]
mod example;

// Supply the same ABI as the two C implementations. Each test owns its own
// state, including the independent wire-level simulator used for the probe.
thread_local! {
    static TICKS: Cell<u32> = const { Cell::new(0) };
    static HZ: Cell<u32> = const { Cell::new(1_000_000) };
    static PHY: Cell<i32> = const { Cell::new(1) };
    static TX_STATUS: Cell<i32> = const { Cell::new(0) };
    static LAST_TX: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static RX_STATUS: Cell<Option<i32>> = const { Cell::new(None) };
    static BUS: RefCell<Option<VirtualBus<3>>> = const { RefCell::new(None) };
}

#[unsafe(no_mangle)]
extern "C" fn esop_mcu_timer_hz() -> u32 {
    HZ.get()
}
#[unsafe(no_mangle)]
extern "C" fn esop_mcu_ticks() -> u32 {
    TICKS.get()
}
#[unsafe(no_mangle)]
extern "C" fn esop_mcu_phy_100fd() -> i32 {
    PHY.get()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn esop_mcu_tx(ptr: *const u8, len: u32) -> i32 {
    if TX_STATUS.get() != 0 {
        return TX_STATUS.get();
    }
    // SAFETY: the ABI guarantees a readable frame slice during the call.
    let frame = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    LAST_TX.with_borrow_mut(|last| *last = frame.to_vec());
    BUS.with_borrow_mut(|bus| match bus {
        Some(sim) => {
            if sim.tx_submit(frame).is_ok() {
                0
            } else {
                -1
            }
        }
        None => 0,
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn esop_mcu_rx(ptr: *mut u8, capacity: u32) -> i32 {
    if let Some(result) = RX_STATUS.get() {
        return result;
    }
    BUS.with_borrow_mut(|bus| {
        let Some(sim) = bus else { return 0 };
        TICKS.set(TICKS.get().wrapping_add(10));
        if sim.advance_by(10_000).is_err() {
            return -1;
        }
        let mut rx = [0; MAX_ETHERNET_FRAME_LEN];
        match sim.rx_poll(&mut rx) {
            Ok(RxPoll::Frame(n)) if n <= capacity as usize => {
                // SAFETY: bounded by caller capacity, separate temporary buffer.
                unsafe { ptr.copy_from_nonoverlapping(rx.as_ptr(), n) };
                n as i32
            }
            Ok(RxPoll::Empty) => 0,
            _ => -1,
        }
    })
}

fn attach() -> McuPort {
    // SAFETY: all driver state is thread-local and initialized for this test.
    unsafe { McuPort::attach().unwrap() }
}

#[test]
fn time_extends_wrap_and_carries_sub_nanosecond_remainder() {
    HZ.set(24_000_000);
    TICKS.set(u32::MAX - 11);
    let port = attach();
    for i in 1..=24 {
        TICKS.set(TICKS.get().wrapping_add(1));
        assert_eq!(port.now_ns(), i * 1000 / 24);
    }
    assert_eq!(port.now_ns(), 1000);
    assert!(!port.clock_faulted());
}

#[test]
fn missing_or_regressed_clock_fails_closed() {
    HZ.set(0);
    // SAFETY: the test adapter reports an uninitialized board.
    assert!(matches!(
        unsafe { McuPort::attach() },
        Err(PortError::HardwareFault)
    ));
    HZ.set(1_000_000);
    TICKS.set(70);
    let mut port = attach();
    assert_eq!(port.refresh_link(), Ok(LinkState::Up));
    TICKS.set(60);
    assert_eq!(port.link_state(), LinkState::Down);
    TICKS.set(80);
    assert!(port.clock_faulted());
    assert_eq!(port.refresh_link(), Err(PortError::HardwareFault));
    assert_eq!(port.now_ns(), 0);
}

#[test]
fn link_samples_expire_and_failed_refresh_revokes_admission() {
    let mut port = attach();
    let mut out = [0; MAX_ETHERNET_FRAME_LEN];
    assert_eq!(port.rx_poll(&mut out), Ok(RxPoll::LinkDown));
    assert_eq!(port.refresh_link(), Ok(LinkState::Up));
    TICKS.set(99_999);
    assert_eq!(port.rx_poll(&mut out), Ok(RxPoll::Empty));
    TICKS.set(100_000);
    assert_eq!(port.tx_submit(&[0; 64]), Err(PortError::LinkDown));
    assert_eq!(port.refresh_link(), Ok(LinkState::Up));
    PHY.set(-1);
    assert_eq!(port.refresh_link(), Err(PortError::HardwareFault));
    assert_eq!(port.link_state(), LinkState::Down);
    PHY.set(0);
    assert_eq!(port.refresh_link(), Ok(LinkState::Down));
}

#[test]
fn tx_copy_is_independent_and_busy_does_not_overwrite_the_slot() {
    let mut port = attach();
    port.refresh_link().unwrap();
    let mut frame = [0; MAX_ETHERNET_FRAME_LEN];
    assert!(port.tx_submit(&frame[..64]).is_err());
    frame[12..14].copy_from_slice(&[0x88, 0xa4]);
    assert!(port.tx_submit(&frame[..63]).is_err());
    assert!(port.tx_submit(&frame[..MAX_FRAME + 1]).is_err());
    assert_eq!(port.tx_submit(&frame[..MAX_FRAME]), Ok(()));
    frame[0] = 42;
    TX_STATUS.set(1);
    assert_eq!(port.tx_submit(&frame[..64]), Err(PortError::TxUnavailable));
    TX_STATUS.set(-1);
    assert_eq!(port.tx_submit(&frame[..64]), Err(PortError::HardwareFault));
    LAST_TX.with_borrow(|saved| {
        assert_eq!(saved.len(), MAX_FRAME);
        assert_eq!(saved[0], 0);
    });
}

#[test]
fn rx_checks_bounds_and_filters_foreign_traffic() {
    let mut port = attach();
    port.refresh_link().unwrap();
    let mut out = [0; MAX_ETHERNET_FRAME_LEN];
    RX_STATUS.set(Some(64));
    assert_eq!(port.rx_poll(&mut out), Ok(RxPoll::Empty));
    out[12..14].copy_from_slice(&[0x88, 0xa4]);
    assert_eq!(port.rx_poll(&mut out), Ok(RxPoll::Frame(64)));
    for n in [-1, 1, 13, MAX_FRAME as i32 + 1, i32::MAX] {
        RX_STATUS.set(Some(n));
        assert_eq!(port.rx_poll(&mut out), Err(PortError::HardwareFault));
    }
    RX_STATUS.set(Some(-2));
    assert_eq!(port.rx_poll(&mut out), Err(PortError::RxUnavailable));
}

#[test]
fn board_probe_reads_three_simulated_escs_and_rejects_lost_or_zero_wkc() {
    let mac = [2, 0, 0, 0, 0, 1];
    for (fault, expected) in [
        (None, 3),
        (Some(Fault::DropNextResponse), -6),
        (
            Some(Fault::WorkingCounterNextResponse {
                datagram: 0,
                value: 0,
            }),
            -5,
        ),
    ] {
        let mut sim = VirtualBus::new(fixtures::dual_axis_io()).unwrap();
        if let Some(fault) = fault {
            sim.inject(fault).unwrap();
        }
        BUS.with_borrow_mut(|slot| *slot = Some(sim));
        // SAFETY: the MAC and test board outlive the exclusive probe.
        assert_eq!(unsafe { example::esop_mcu_probe(&mac) }, expected);
        LAST_TX.with_borrow(|tx| {
            assert_eq!(tx[16], 7); // BRD only
            assert_eq!(&tx[20..22], &[0x30, 0x01]); // AL Status
        });
    }
}
