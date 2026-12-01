#[path = "../examples/support/probe.rs"]
mod discovery;

use esop_ethercat_core::{
    EthercatPort, LinkState, RxPoll,
    wire::{Command, FrameView, MAX_ETHERNET_FRAME_LEN},
};
use esop_ethercat_sim::{Fault, SimError, VirtualBus, fixtures};

struct ObservedBus<const N: usize> {
    bus: VirtualBus<N>,
    writes: Vec<(Command, u16, Vec<u8>)>,
    tx_count: usize,
    fault_at: Option<(usize, Fault)>,
    eeprom_busy: bool,
}

impl<const N: usize> ObservedBus<N> {
    fn new(configs: [esop_ethercat_sim::SlaveConfig; N]) -> Self {
        Self {
            bus: VirtualBus::new(configs).unwrap(),
            writes: Vec::new(),
            tx_count: 0,
            fault_at: None,
            eeprom_busy: false,
        }
    }
}

impl<const N: usize> EthercatPort for ObservedBus<N> {
    type Error = SimError;
    fn now_ns(&self) -> u64 {
        self.bus.now_ns()
    }
    fn link_state(&self) -> LinkState {
        self.bus.link_state()
    }
    fn tx_submit(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        self.tx_count += 1;
        if let Some((at, fault)) = self.fault_at
            && at == self.tx_count
        {
            self.bus.inject(fault)?;
        }
        let frame = FrameView::parse(bytes).unwrap();
        for datagram in frame.datagrams() {
            let datagram = datagram.unwrap();
            let command = datagram.header.command;
            if self.eeprom_busy
                && command == Command::Fprd
                && (datagram.header.address >> 16) == 0x0502
            {
                // Preserve the real response's ownership and WKC; hold only
                // the EEPROM BUSY bit high in its status payload.
                self.bus.inject(Fault::CorruptNextResponse {
                    offset: 27,
                    xor: 0x80,
                })?;
            }
            if matches!(command, Command::Apwr | Command::Fpwr) {
                self.writes.push((
                    command,
                    (datagram.header.address >> 16) as u16,
                    datagram.payload.to_vec(),
                ));
            } else {
                assert!(matches!(
                    command,
                    Command::Aprd | Command::Fprd | Command::Brd
                ));
            }
        }
        self.bus.tx_submit(bytes)
    }
    fn rx_poll(&mut self, bytes: &mut [u8; MAX_ETHERNET_FRAME_LEN]) -> Result<RxPoll, Self::Error> {
        self.bus.rx_poll(bytes)
    }
}

fn probe<const N: usize>(
    bus: &mut ObservedBus<N>,
    timeout: u64,
) -> Result<discovery::ProbeReport, String> {
    discovery::probe(
        bus,
        |bus| {
            bus.bus
                .advance_by(50_000)
                .map_err(|error| format!("{error:?}"))
        },
        timeout,
    )
}

#[test]
fn unknown_single_drive_reports_actual_identity_without_product_configuration() {
    let mut bus = ObservedBus::new([fixtures::drive(0x1234_abcd, 0)]);
    let before = bus.bus.slave(0).unwrap();
    let report = probe(&mut bus, 1_000_000_000).unwrap();
    assert_eq!(report.schema_version, "esop.hardware-probe.v1");
    assert!(!report.hardware_qualified);
    assert_eq!(report.slaves.len(), 1);
    let slave = &report.slaves[0];
    assert_eq!(
        (
            slave.vendor_id,
            slave.product_code,
            slave.revision,
            slave.serial
        ),
        (0xe500, 0x4020, 1, 0x1234_abcd)
    );
    assert_eq!(slave.station_address, 0x1001);
    assert!(slave.dc_supported);
    assert!(slave.dc_system_time.is_some());
    assert_eq!(
        (slave.mailbox_receive_address, slave.mailbox_receive_bytes),
        (0x1000, 64)
    );
    assert_eq!(
        (slave.mailbox_send_address, slave.mailbox_send_bytes),
        (0x1100, 64)
    );
    assert_eq!(slave.mailbox_protocols, 4);
    let mut after = bus.bus.slave(0).unwrap();
    assert_eq!(after.station_address, 0x1001);
    after.station_address = before.station_address;
    assert_eq!(
        after, before,
        "discovery must preserve drive/AL/DC/IO state"
    );
    for (command, register, payload) in &bus.writes {
        match (*command, *register) {
            (Command::Apwr, 0x0010) => assert_eq!(payload, &[1, 0x10]),
            (Command::Fpwr, 0x0504) => assert_eq!(payload.len(), 4),
            (Command::Fpwr, 0x0502) => assert_eq!(payload, &[0, 1], "EEPROM read only"),
            other => panic!("unexpected probe write {other:?}"),
        }
    }
    assert_eq!(report.slaves[0].al_status & 0xf, u16::from(before.al_state));
    assert!(report.elapsed_port_ns > 0);
}

#[test]
fn heterogeneous_bus_retains_non_dc_and_io_mailbox_facts() {
    let mut bus = ObservedBus::new(fixtures::dual_axis_io());
    let report = probe(&mut bus, 1_000_000_000).unwrap();
    assert_eq!(report.slaves.len(), 3);
    assert_eq!(report.slaves[1].serial, 2);
    let io = &report.slaves[2];
    assert_eq!(io.product_code, 0x7010);
    assert_eq!(io.station_address, 0x1003);
    assert!(!io.dc_supported);
    assert_eq!(io.dc_system_time, None);
    assert_eq!(
        (io.mailbox_receive_address, io.mailbox_receive_bytes),
        (0x1200, 32)
    );
    assert_eq!(bus.bus.slave(2).unwrap().digital_outputs, 0);
}

#[test]
fn invalid_and_missing_wire_responses_fail_without_an_inventory() {
    for (fault, expected) in [
        (Fault::DropNextResponse, "deadline"),
        (Fault::DelayNextResponse(200_000_000), "deadline"),
        (Fault::DuplicateNextResponse, "RX rejected"),
        (
            Fault::WorkingCounterNextResponse {
                datagram: 0,
                value: 33,
            },
            "RX rejected",
        ),
        (
            Fault::CorruptNextResponse {
                offset: 0x0e,
                xor: 0xff,
            },
            "RX rejected",
        ),
        (
            Fault::CorruptNextResponse {
                offset: 0x11,
                xor: 1,
            },
            "RX rejected",
        ),
        (Fault::Link(false), "LinkDown"),
    ] {
        let mut bus = ObservedBus::new([fixtures::drive(1, 0)]);
        bus.fault_at = Some((1, fault));
        let error = probe(&mut bus, 1_000_000_000).unwrap_err();
        assert!(error.contains(expected), "{fault:?}: {error}");
    }
}

#[test]
fn sii_failure_after_scan_cannot_publish_a_partial_inventory() {
    let mut bus = ObservedBus::new([fixtures::drive(1, 0)]);
    // Ten scan requests precede SII; request 13 is the first EEPROM status read.
    bus.fault_at = Some((13, Fault::DropNextResponse));
    let error = probe(&mut bus, 1_000_000_000).unwrap_err();
    assert!(error.contains("deadline"), "{error}");
    assert_eq!(bus.bus.slave(0).unwrap().station_address, 0x1001);
    assert_eq!(bus.bus.slave(0).unwrap().al_state, 1);
}

#[test]
fn overall_deadline_bounds_successful_individual_requests() {
    let mut bus = ObservedBus::new([fixtures::drive(1, 0)]);
    assert!(probe(&mut bus, 500_000).unwrap_err().contains("deadline"));
    assert!(bus.tx_count < 20);
}

#[test]
fn topology_over_capacity_is_rejected_before_address_writes() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let mut bus = ObservedBus::new([fixtures::drive(1, 0); 33]);
            assert!(probe(&mut bus, 1_000_000_000).is_err());
            assert!(bus.writes.is_empty());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn static_clock_and_lost_response_hit_the_poll_ceiling() {
    let mut bus = ObservedBus::new([fixtures::drive(1, 0)]);
    bus.fault_at = Some((1, Fault::DropNextResponse));
    let error = discovery::probe(&mut bus, |_| Ok(()), 1_000_000_000).unwrap_err();
    assert!(error.contains("poll capacity"), "{error}");
    assert_eq!(bus.tx_count, 1, "never retransmit an in-flight request");
}

#[test]
fn valid_zero_station_response_is_distinct_from_a_lost_response() {
    let mut bus = ObservedBus::new([fixtures::drive(1, 0)]);
    bus.bus
        .inject(Fault::SlaveLink {
            slave: 0,
            up: false,
        })
        .unwrap();
    let report = probe(&mut bus, 1_000_000_000).unwrap();
    assert!(report.slaves.is_empty());
    assert!(bus.writes.is_empty());
}

#[test]
fn static_clock_and_continuously_busy_eeprom_hit_the_action_ceiling() {
    let mut bus = ObservedBus::new([fixtures::drive(1, 0)]);
    bus.eeprom_busy = true;
    let error = discovery::probe(&mut bus, |_| Ok(()), 1_000_000_000).unwrap_err();
    assert!(error.contains("action capacity"), "{error}");
    assert_eq!(bus.tx_count, 32_768);
}
