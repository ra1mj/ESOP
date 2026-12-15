use esop_ethercat_core::wire::{Command, FrameBuilder, MAX_ETHERNET_FRAME_LEN as MTU};
use esop_ethercat_core::{
    AlStatus, DcTopology, EthercatPort, LinkFaultLocation, LinkState, PortError,
    RedundancyConfigError, RedundancyError, RedundancyEventKind,
    RedundantPath::{Backup, Primary},
    RedundantPort, RxPoll, ScanDcCapabilities, ScanPortLink, ScanRecord, SlaveMonitorSnapshot,
    locate_link_fault,
};
use std::collections::VecDeque;

#[derive(Default)]
struct TestPort {
    now: u64,
    down: bool,
    fail_tx: bool,
    fail_rx: bool,
    carrier_loss_on_poll: bool,
    poll_ns: u64,
    polls: usize,
    submitted: Vec<Vec<u8>>,
    queued: VecDeque<Vec<u8>>,
}

impl EthercatPort for TestPort {
    type Error = PortError;
    fn link_state(&self) -> LinkState {
        if self.down {
            LinkState::Down
        } else {
            LinkState::Up
        }
    }
    fn now_ns(&self) -> u64 {
        self.now
    }
    fn tx_submit(&mut self, bytes: &[u8]) -> Result<(), PortError> {
        self.submitted.push(bytes.to_vec());
        if self.fail_tx {
            Err(PortError::TxUnavailable)
        } else {
            Ok(())
        }
    }
    fn rx_poll(&mut self, bytes: &mut [u8; MTU]) -> Result<RxPoll, PortError> {
        self.polls += 1;
        self.now += self.poll_ns;
        if self.fail_rx {
            return Err(PortError::RxUnavailable);
        }
        if self.carrier_loss_on_poll {
            self.down = true;
            return Ok(RxPoll::LinkDown);
        }
        if let Some(next) = self.queued.pop_front() {
            if next.len() <= MTU {
                bytes[..next.len()].copy_from_slice(&next);
            }
            return Ok(RxPoll::Frame(next.len()));
        }
        Ok(RxPoll::Empty)
    }
}

fn port() -> RedundantPort<TestPort, 2> {
    RedundantPort::new(TestPort::default(), TestPort::default(), 100).unwrap()
}

fn request(indices: &[u8]) -> Vec<u8> {
    let mut buf = [0; MTU];
    let mut frame = FrameBuilder::new(&mut buf, [0xff; 6], [2, 1, 2, 3, 4, 5]).unwrap();
    for &index in indices {
        frame
            .push(Command::Fpwr, index, 0x1201_0001, &[1, 2])
            .unwrap();
    }
    let length = frame.finish().unwrap();
    buf[..length].to_vec()
}

#[test]
fn ambiguous_tx_is_never_resent_and_recovery_requires_an_idle_live_path() {
    let mut pair = port();
    let request = request(&[10]);
    pair.ports_mut().0.fail_tx = true;
    assert_eq!(
        pair.tx_submit(&request),
        Err(RedundancyError::Tx(Primary, PortError::TxUnavailable))
    );
    assert_eq!(pair.snapshot().active, Some(Backup));
    assert_eq!(pair.snapshot().tx_errors, 1);
    assert_eq!(pair.ports_mut().0.submitted.len(), 1);
    assert!(pair.ports_mut().1.submitted.is_empty());

    // A later explicit request succeeds, even if the ambiguous TX also returned.
    pair.tx_submit(&request).unwrap();
    assert_eq!(
        pair.recover(Primary),
        Err(RedundancyError::OutstandingFrames)
    );
    let (primary, backup) = pair.ports_mut();
    primary.queued.push_back(primary.submitted[0].clone());
    backup.queued.push_back(backup.submitted[0].clone());
    assert_ne!(primary.submitted[0][6..12], backup.submitted[0][6..12]);
    let mut rx = [0; MTU];
    assert_eq!(pair.rx_poll(&mut rx), Ok(RxPoll::Frame(request.len())));
    assert_eq!(&rx[..request.len()], request);
    assert_eq!(pair.snapshot().rejected, 1);
    assert_eq!(pair.snapshot().pending, 0);

    pair.ports_mut().0.down = true;
    pair.ports_mut().1.down = true;
    pair.refresh_links();
    assert_eq!(
        pair.recover(Primary),
        Err(RedundancyError::LinkDown(Primary))
    );
    pair.ports_mut().0.down = false;
    pair.refresh_links();
    assert_eq!(pair.link_state(), LinkState::Down);
    assert_eq!(pair.tx_submit(&request), Err(RedundancyError::NoActivePath));
    pair.recover(Primary).unwrap();
    assert_eq!(pair.link_state(), LinkState::Up);
    assert_eq!(pair.snapshot().recoveries, 1);
    assert_eq!(pair.snapshot().failovers, 1);
    assert_eq!(pair.pop_event().unwrap().kind, RedundancyEventKind::TxError);
    assert_eq!(
        pair.pop_event().unwrap().kind,
        RedundancyEventKind::Failover
    );
}

#[test]
fn crossed_return_latches_instead_of_treating_a_ring_as_interchangeable_paths() {
    let mut pair = port();
    pair.tx_submit(&request(&[3])).unwrap();
    let (a, b) = pair.ports_mut();
    b.queued.push_back(a.submitted[0].clone());
    assert_eq!(
        pair.rx_poll(&mut [0; MTU]),
        Err(RedundancyError::UnexpectedReturnPath)
    );
    assert_eq!(pair.snapshot().active, None);
    assert_eq!(pair.snapshot().invalidated, 1);
    assert_eq!(pair.snapshot().failovers, 0);
    assert_eq!(pair.rx_poll(&mut [0; MTU]), Ok(RxPoll::LinkDown));
    assert!(pair.ports_mut().1.submitted.is_empty());
}

#[test]
fn malformed_and_stale_replies_do_not_consume_the_live_request() {
    let mut pair = port();
    let composite = request(&[0, 255]);
    pair.tx_submit(&composite).unwrap();
    pair.tx_submit(&composite).unwrap();
    assert_eq!(pair.snapshot().invalidated, 1);
    let (a, _) = pair.ports_mut();
    let mut wrong_second = a.submitted[1].clone();
    wrong_second[16 + 14 + 2] ^= 0x40;
    a.queued.push_back(a.submitted[0].clone());
    a.queued.push_back(wrong_second);
    a.queued.push_back(a.submitted[1].clone());
    let mut rx = [0; MTU];
    assert_eq!(pair.rx_poll(&mut rx), Ok(RxPoll::Empty));
    assert_eq!(pair.snapshot().pending, 1);
    assert_eq!(pair.snapshot().rejected, 2);
    assert_eq!(pair.rx_poll(&mut rx), Ok(RxPoll::Frame(composite.len())));
    assert_eq!(&rx[..composite.len()], composite);
}

#[test]
fn processing_is_bounded_on_a_frozen_clock_even_when_the_event_ring_fills() {
    let mut pair = port();
    let (a, b) = pair.ports_mut();
    for _ in 0..20 {
        a.queued.push_back(Vec::new());
        a.queued.push_back(vec![0; MTU + 1]);
        b.queued.push_back(request(&[12]));
    }
    for _ in 0..20 {
        assert_eq!(pair.rx_poll(&mut [0; MTU]), Ok(RxPoll::Empty));
    }
    assert_eq!(pair.ports_mut().0.polls, 40);
    assert_eq!(pair.ports_mut().1.polls, 20);
    assert_eq!(pair.snapshot().rejected, 60);
    assert_eq!(pair.snapshot().lost_events, 44);
    assert_eq!(std::iter::from_fn(|| pair.pop_event()).count(), 16);
}

#[test]
fn expiry_checked_after_poll_and_primary_clock_preserved_through_failure() {
    let mut pair = port();
    let msg = request(&[1]);
    pair.tx_submit(&msg).unwrap();
    let (a, b) = pair.ports_mut();
    a.poll_ns = 100;
    a.queued.push_back(a.submitted[0].clone());
    b.now = 99_000;
    assert_eq!(pair.rx_poll(&mut [0; MTU]), Ok(RxPoll::Empty));
    assert_eq!(pair.snapshot().expired, 1);
    pair.ports_mut().0.poll_ns = 0;
    pair.tx_submit(&msg).unwrap();
    pair.ports_mut().0.carrier_loss_on_poll = true;
    assert_eq!(pair.rx_poll(&mut [0; MTU]), Ok(RxPoll::LinkDown));
    assert_eq!(pair.snapshot().active, Some(Backup));
    assert_eq!(pair.snapshot().invalidated, 1);
    assert_eq!(pair.now_ns(), 200);
    pair.ports_mut().0.now = 1;
    assert_eq!(pair.tx_submit(&msg), Err(RedundancyError::NoActivePath));
    assert_eq!(
        pair.snapshot().last_event.unwrap().kind,
        RedundancyEventKind::ClockRegression
    );
}

#[test]
fn independent_rx_errors_never_switch_to_a_failed_standby() {
    let mut pair = port();
    pair.ports_mut().1.fail_rx = true;
    assert_eq!(pair.rx_poll(&mut [0; MTU]), Ok(RxPoll::Empty));
    assert!(pair.snapshot().backup_faulted);
    assert_eq!(pair.snapshot().active, Some(Primary));
    pair.ports_mut().0.fail_rx = true;
    assert_eq!(
        pair.rx_poll(&mut [0; MTU]),
        Err(RedundancyError::Rx(Primary, PortError::RxUnavailable))
    );
    assert_eq!(pair.snapshot().active, None);
    assert_eq!(pair.snapshot().rx_errors, 2);
}

#[test]
fn configuration_and_capacity_checks_precede_submission() {
    let invalid = RedundantPort::<_, 0>::new(TestPort::default(), TestPort::default(), 100);
    assert_eq!(invalid.err(), Some(RedundancyConfigError::InvalidCapacity));
    let invalid = RedundantPort::<_, 1>::new(TestPort::default(), TestPort::default(), 0);
    assert_eq!(invalid.err(), Some(RedundancyConfigError::InvalidTimeout));
    let mut pair = port();
    assert!(matches!(
        pair.tx_submit(&[]),
        Err(RedundancyError::InvalidFrame(_))
    ));
    assert_eq!(
        pair.tx_submit(&request(&[9, 9])),
        Err(RedundancyError::DuplicateIndex(9))
    );
    pair.tx_submit(&request(&[0])).unwrap();
    pair.tx_submit(&request(&[64, 130])).unwrap();
    assert_eq!(
        pair.tx_submit(&request(&[255])),
        Err(RedundancyError::Capacity)
    );
    assert_eq!(pair.ports_mut().0.submitted.len(), 2);
    let (a, _) = pair.ports_mut();
    a.queued.extend(a.submitted.iter().rev().cloned());
    for expected in [64, 0] {
        let mut rx = [0; MTU];
        assert!(matches!(pair.rx_poll(&mut rx), Ok(RxPoll::Frame(_))));
        assert_eq!(rx[17], expected);
    }
    let mut exhausted = RedundantPort::<_, 1>::new_with_sequence(
        TestPort::default(),
        TestPort::default(),
        100,
        (1 << 46) - 1,
    )
    .unwrap();
    exhausted.tx_submit(&request(&[1])).unwrap();
    assert_eq!(
        exhausted.tx_submit(&request(&[2])),
        Err(RedundancyError::SequenceExhausted)
    );
    assert_eq!(
        exhausted.recover(Primary),
        Err(RedundancyError::SequenceExhausted)
    );
}

fn station(position: u16) -> ScanRecord {
    let mut port_links = [ScanPortLink {
        loop_closed: true,
        ..ScanPortLink::NONE
    }; 4];
    port_links[0] = ScanPortLink {
        link_up: true,
        loop_closed: false,
        signal_detected: true,
    };
    if position < 2 {
        port_links[3] = port_links[0];
    }
    ScanRecord {
        position,
        station_address: position + 1,
        esc_type: 1,
        revision: 1,
        build: 1,
        fmmu_count: 0,
        sync_manager_count: 0,
        ram_size: 0,
        port_descriptor: 0,
        dl_status: 0,
        port_links,
        dc: ScanDcCapabilities::NONE,
        device_emulation: false,
        al_status: AlStatus::new(8, 0),
        online: true,
    }
}

fn sample(position: u16, dl_status: u16) -> SlaveMonitorSnapshot {
    SlaveMonitorSnapshot {
        position,
        station_address: position + 1,
        sample_sequence: 1,
        known: true,
        observed_at_ns: 100,
        completed_at_ns: 110,
        al_status: AlStatus::new(8, 0),
        dl_status,
        al_generation: 1,
        dl_generation: 2,
        error: None,
    }
}

#[test]
fn localization_requires_fresh_both_ends_and_respects_startup_ports() {
    let topology = DcTopology::<3>::build(&[station(0), station(1), station(2)], None).unwrap();
    let samples = [sample(0, 0x10), sample(1, 0x80), sample(2, 0x10)];
    assert_eq!(
        locate_link_fault(&topology, &samples, 120, 20),
        Some(LinkFaultLocation {
            upstream_position: 0,
            downstream_position: 1,
            upstream_port: 3,
            downstream_port: 0,
        })
    );
    assert_eq!(locate_link_fault(&topology, &samples, 121, 20), None);
    assert_eq!(locate_link_fault(&topology, &samples, 109, 20), None);
    for replacement in [
        sample(1, 0x90),
        SlaveMonitorSnapshot {
            known: false,
            ..samples[1]
        },
        SlaveMonitorSnapshot {
            station_address: 4,
            ..samples[1]
        },
        samples[0],
    ] {
        assert_eq!(
            locate_link_fault(&topology, &[samples[0], replacement, samples[2]], 120, 20),
            None
        );
    }
    assert_eq!(
        locate_link_fault(
            &topology,
            &[sample(0, 0), sample(1, 0), sample(2, 0)],
            120,
            20
        ),
        None
    );
}
