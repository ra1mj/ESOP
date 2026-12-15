//! C-callable board bring-up probe for an isolated, otherwise idle EtherCAT bus.
//! One BRD of AL Status. No station assignment, AL transition or output write.
#![cfg_attr(target_os = "none", no_std)]

use esop_ethercat_core::{
    ESC_AL_STATUS, EthercatPort, LinkState, RxPoll,
    wire::{Command, FrameBuilder, FrameView, MAX_ETHERNET_FRAME_LEN, MIN_ETHERNET_FRAME_LEN},
};
use esop_mcu_port::McuPort;

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Returns the working counter or a negative diagnostic code.
///
/// # Safety
/// Supply six readable MAC bytes and satisfy `McuPort::attach`'s requirements.
/// Use once after initialization with an empty receive ring.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn esop_mcu_probe(mac: *const [u8; 6]) -> i32 {
    // SAFETY: the caller guarantees validity and exclusive access to the port.
    let Some(&mac) = (unsafe { mac.as_ref() }) else {
        return -1;
    };
    // SAFETY: see function contract.
    let Ok(mut port) = (unsafe { McuPort::attach() }) else {
        return -1;
    };
    if port.refresh_link() != Ok(LinkState::Up) {
        return -2;
    }
    let mut tx = [0; MIN_ETHERNET_FRAME_LEN];
    let address = u32::from(ESC_AL_STATUS) << 16;
    let packet = FrameBuilder::new(&mut tx, [0xff; 6], mac).and_then(|mut builder| {
        builder.push(Command::Brd, 1, address, &[0; 2])?;
        builder.finish()
    });
    let start = port.now_ns();
    if packet.is_err() || port.tx_submit(&tx).is_err() {
        return -3;
    }
    let mut rx = [0; MAX_ETHERNET_FRAME_LEN];
    // Independent poll ceiling prevents a frozen peripheral clock from hanging boot.
    for _ in 0..1_000_000 {
        let poll = port.rx_poll(&mut rx);
        if port.now_ns() - start >= 20_000_000 {
            break;
        }
        let n = match poll {
            Ok(RxPoll::Frame(n)) => n,
            Ok(RxPoll::Empty) => continue,
            _ => return -4,
        };
        let Ok(frame) = FrameView::parse(&rx[..n]) else {
            return -5;
        };
        let Some(Ok(d)) = frame.datagrams().next() else {
            return -5;
        };
        // Broadcast addressing increments the low word as the frame travels.
        if frame.datagram_count() != 1
            || d.header.command != Command::Brd
            || d.header.index != 1
            || d.header.address >> 16 != u32::from(ESC_AL_STATUS)
            || d.header.length != 2
            || d.working_counter == 0
        {
            return -5;
        }
        return i32::from(d.working_counter);
    }
    -6
}
