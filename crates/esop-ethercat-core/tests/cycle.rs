use esop_ethercat_core::wire::{
    Command, DATAGRAM_HEADER_LEN, DatagramHeader, ETHERCAT_FRAME_HEADER_LEN, ETHERNET_HEADER_LEN,
    FrameBuilder, FrameView, MAX_ETHERNET_FRAME_LEN,
};
use esop_ethercat_core::{
    AlStatus, CanopenDataType, ControlRequestPool, ControlRxConsumer, DatagramPlan, DcClockConfig,
    DcClockController, DcClockProgress, DcTopology, DmaDescriptorRing, DmaOwner, DmaTxHandle,
    Domain, DomainSegment, ESC_FEATURE_DC_SUPPORTED, EscDcRange, EthercatDmaTxPort, EthercatMaster,
    EthercatPort, EthercatState, EventCode, ExpectedSlave, FrameHandle, FramePlan, LinkState,
    MAX_MAILBOX_BYTES, MailboxConfig, MailboxController, MailboxProtocol, MasterConfig,
    NoopDmaCache, PortError, RegisterOperation, RxDatagramConsumer, RxExpectation, RxMatch, RxPoll,
    RxSlotState, RxWorkingCounterMismatch, RxWorkingCounterPolicy, ScanDcCapabilities,
    ScanPortLink, ScanRecord, SdoAccess, SdoAccessPolicy, SdoInformationExpectation,
    SdoInformationPolicy, SdoInformationRequiredAccess, SdoInformationVerifier,
    SdoInformationVerifierProgress, SdoProgress, SdoTransfer, SlaveIdentity, StartupConfig,
    StartupController, StartupProgress,
};

const MTU: usize = MAX_ETHERNET_FRAME_LEN;

struct MockPort {
    rx: [u8; MTU],
    rx_len: usize,
    pending: bool,
    now_ns: u64,
    response_wkc: u16,
    response_payload: [u8; MTU],
    response_payload_len: usize,
    tx_len: usize,
    fail_tx: bool,
    transit_count: u16,
}

impl MockPort {
    fn new(response_wkc: u16) -> Self {
        Self {
            rx: [0; MTU],
            rx_len: 0,
            pending: false,
            now_ns: 0,
            response_wkc,
            response_payload: [0; MTU],
            response_payload_len: 0,
            tx_len: 0,
            fail_tx: false,
            transit_count: 0,
        }
    }

    fn with_response(response_wkc: u16, payload: &[u8]) -> Self {
        let mut port = Self::new(response_wkc);
        port.set_response(payload);
        port
    }

    fn with_time(response_wkc: u16, now_ns: u64) -> Self {
        let mut port = Self::new(response_wkc);
        port.now_ns = now_ns;
        port
    }

    fn set_response(&mut self, payload: &[u8]) {
        self.response_payload.fill(0);
        self.response_payload[..payload.len()].copy_from_slice(payload);
        self.response_payload_len = payload.len();
    }
}

impl EthercatPort for MockPort {
    type Error = PortError;

    fn link_state(&self) -> LinkState {
        LinkState::Up
    }

    fn now_ns(&self) -> u64 {
        self.now_ns
    }

    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        if self.fail_tx {
            return Err(PortError::HardwareFault);
        }
        self.tx_len = frame.len();
        self.rx[..frame.len()].copy_from_slice(frame);

        let view = FrameView::parse(frame).map_err(|_| PortError::HardwareFault)?;
        let datagram = view
            .datagrams()
            .next()
            .ok_or(PortError::HardwareFault)?
            .map_err(|_| PortError::HardwareFault)?;
        let wkc_offset = ETHERNET_HEADER_LEN
            + ETHERCAT_FRAME_HEADER_LEN
            + DATAGRAM_HEADER_LEN
            + datagram.payload.len();
        if self.response_payload_len != 0 {
            if self.response_payload_len != datagram.payload.len() {
                return Err(PortError::HardwareFault);
            }
            let payload_offset =
                ETHERNET_HEADER_LEN + ETHERCAT_FRAME_HEADER_LEN + DATAGRAM_HEADER_LEN;
            self.rx[payload_offset..payload_offset + datagram.payload.len()]
                .copy_from_slice(&self.response_payload[..self.response_payload_len]);
        }
        if matches!(
            datagram.header.command,
            Command::Aprd
                | Command::Apwr
                | Command::Aprw
                | Command::Armw
                | Command::Brd
                | Command::Bwr
                | Command::Brw
        ) {
            let returned_position =
                (datagram.header.address as u16).wrapping_add(self.transit_count);
            self.rx[18..20].copy_from_slice(&returned_position.to_le_bytes());
        }
        self.rx[wkc_offset..wkc_offset + 2].copy_from_slice(&self.response_wkc.to_le_bytes());
        self.rx_len = frame.len();
        self.pending = true;
        Ok(())
    }

    fn rx_poll(
        &mut self,
        destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
    ) -> Result<RxPoll, Self::Error> {
        if !self.pending {
            return Ok(RxPoll::Empty);
        }
        destination[..self.rx_len].copy_from_slice(&self.rx[..self.rx_len]);
        self.pending = false;
        Ok(RxPoll::Frame(self.rx_len))
    }
}

struct QueuedPort {
    frames: [([u8; MTU], usize); 2],
    next: usize,
    now_ns: u64,
    poll_delay_ns: u64,
}

impl EthercatPort for QueuedPort {
    type Error = PortError;

    fn link_state(&self) -> LinkState {
        LinkState::Up
    }

    fn now_ns(&self) -> u64 {
        self.now_ns
    }

    fn tx_submit(&mut self, _: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    fn rx_poll(&mut self, destination: &mut [u8; MTU]) -> Result<RxPoll, Self::Error> {
        self.now_ns += self.poll_delay_ns;
        if self.next >= self.frames.len() {
            return Ok(RxPoll::Empty);
        }
        let (frame, len) = &self.frames[self.next];
        if *len == 0 {
            return Ok(RxPoll::Empty);
        }
        destination[..*len].copy_from_slice(&frame[..*len]);
        self.next += 1;
        Ok(RxPoll::Frame(*len))
    }
}

struct BadFramePort {
    polls: usize,
}

#[derive(Default)]
struct WkcObserver {
    observed: Option<(u64, u64, RxWorkingCounterMismatch, DatagramHeader)>,
}

impl RxDatagramConsumer for WkcObserver {
    fn observe_working_counter_mismatch(
        &mut self,
        cycle: u64,
        received_at_ns: u64,
        mismatch: RxWorkingCounterMismatch,
        header: DatagramHeader,
    ) {
        assert!(self.observed.is_none());
        self.observed = Some((cycle, received_at_ns, mismatch, header));
    }

    fn accept(&mut self, _: u64, _: u64, _: RxMatch, _: DatagramHeader, _: &[u8]) -> bool {
        true
    }
}

impl EthercatPort for BadFramePort {
    type Error = PortError;

    fn link_state(&self) -> LinkState {
        LinkState::Up
    }

    fn now_ns(&self) -> u64 {
        0
    }

    fn tx_submit(&mut self, _: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    fn rx_poll(&mut self, _: &mut [u8; MTU]) -> Result<RxPoll, Self::Error> {
        self.polls += 1;
        Ok(RxPoll::Frame(0))
    }
}

fn response_frame(index: u8, payload: &[u8]) -> ([u8; MTU], usize) {
    let mut bytes = [0; MTU];
    let mut builder = FrameBuilder::new(&mut bytes, [0xFF; 6], [1, 2, 3, 4, 5, 6]).unwrap();
    builder.push(Command::Lrd, index, 0x1000, payload).unwrap();
    let len = builder.finish().unwrap();
    let wkc_offset =
        ETHERNET_HEADER_LEN + ETHERCAT_FRAME_HEADER_LEN + DATAGRAM_HEADER_LEN + payload.len();
    bytes[wkc_offset..wkc_offset + 2].copy_from_slice(&1u16.to_le_bytes());
    (bytes, len)
}

fn arm_response(master: &mut EthercatMaster<2, MTU>, index: u8, generation: u16, len: usize) {
    master
        .arm_rx(
            index,
            0,
            RxExpectation {
                generation,
                deadline_ns: 100_000,
                expected_address: 0x1000,
                expected_size: len as u16,
                expected_type: Command::Lrd as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();
}

struct MockDmaTxPort {
    frame: [u8; MTU],
    frame_len: usize,
    handle: Option<DmaTxHandle>,
    fail: bool,
}

impl MockDmaTxPort {
    fn new() -> Self {
        Self {
            frame: [0; MTU],
            frame_len: 0,
            handle: None,
            fail: false,
        }
    }
}

impl EthercatDmaTxPort for MockDmaTxPort {
    type Error = PortError;

    fn tx_submit(&mut self, handle: DmaTxHandle, frame: &[u8]) -> Result<(), Self::Error> {
        if self.fail {
            return Err(PortError::HardwareFault);
        }
        self.frame[..frame.len()].copy_from_slice(frame);
        self.frame_len = frame.len();
        self.handle = Some(handle);
        Ok(())
    }
}

fn build_one_datagram(master: &mut EthercatMaster<2, MTU>) -> (u8, FrameHandle) {
    let handle = master.acquire_frame(42, 100_000).unwrap();
    let index = 7;
    let length = {
        let mut builder = master.frame_builder(handle).unwrap();
        builder
            .push(Command::Lrw, index, 0x1000, &[0x11, 0x22, 0x33])
            .unwrap();
        builder.finish().unwrap()
    };
    master.finish_frame(handle, length).unwrap();
    (index, handle)
}

fn mailbox_coe_round_trip(
    master: &mut EthercatMaster<2, MTU>,
    pool: &mut ControlRequestPool<2>,
    generation: u16,
    request_payload: &[u8],
    response_payload: &[u8],
) -> ([u8; MAX_MAILBOX_BYTES], usize) {
    use esop_ethercat_core::{MailboxPhase, MailboxProgress};
    let mut mailbox = MailboxController::new();
    mailbox
        .start(
            MailboxConfig::new(0x1000, 32, 0x1100, 32),
            1,
            generation,
            0,
            MailboxProtocol::CoE,
            request_payload,
        )
        .unwrap();
    // Independent mailbox header: length WORD, address WORD, priority BYTE,
    // then counter 1 in bits 4..6 and CoE protocol 3 in bits 0..3.
    let mut response = [0u8; 32];
    response[..6].copy_from_slice(&[response_payload.len() as u8, 0, 0, 0, 0, 0x13]);
    response[6..6 + response_payload.len()].copy_from_slice(response_payload);
    let mut scratch = [0; MTU];
    let mut port = MockPort::new(1);
    for (step, (phase, command, address, length)) in [
        (
            MailboxPhase::CheckingSendStatus,
            Command::Fprd,
            0x0805_0001,
            1,
        ),
        (MailboxPhase::Sending, Command::Fpwr, 0x1000_0001, 32),
        (MailboxPhase::CheckingStatus, Command::Fprd, 0x080d_0001, 1),
        (MailboxPhase::Polling, Command::Fprd, 0x1100_0001, 32),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(mailbox.phase(), phase);
        let now_ns = step as u64 * 2 + 1;
        let action = mailbox.next_action(now_ns).unwrap().unwrap();
        assert_eq!(action.address, address);
        assert_eq!(action.datagram_len(), length);
        let request = mailbox.enqueue_pending(pool).unwrap();
        let wire_index = pool.get(request).unwrap().datagram_index;
        assert_eq!(
            pool.get(request).unwrap().action_datagram_index(),
            action.datagram_index
        );
        let frame = master
            .acquire_frame(generation, action.deadline_ns)
            .unwrap();
        master.build_control_request(pool, request, frame).unwrap();
        {
            let slot = master.frame_slot_mut(frame).unwrap();
            let sent = FrameView::parse(&slot.bytes[..slot.len]).unwrap();
            let datagram = sent.datagrams().next().unwrap().unwrap();
            assert_eq!(datagram.header.index, wire_index);
            assert_eq!(datagram.header.command, command);
            assert_eq!(datagram.header.address, address);
            assert_eq!(datagram.payload.len(), length);
            if phase == MailboxPhase::Sending {
                assert_eq!(
                    &datagram.payload[..6],
                    &[request_payload.len() as u8, 0, 0, 0, 0, 0x13]
                );
                assert_eq!(
                    &datagram.payload[6..6 + request_payload.len()],
                    request_payload
                );
                assert!(
                    datagram.payload[6 + request_payload.len()..]
                        .iter()
                        .all(|byte| *byte == 0)
                );
            }
        }
        match phase {
            MailboxPhase::CheckingSendStatus => port.set_response(&[0]),
            MailboxPhase::Sending => port.set_response(&[0; 32]),
            MailboxPhase::CheckingStatus => port.set_response(&[0x08]),
            MailboxPhase::Polling => port.set_response(&response),
            _ => unreachable!(),
        }
        master.submit_frame(&mut port, frame).unwrap();
        {
            let mut consumer = ControlRxConsumer::new(pool);
            let report = master
                .cycle_receive_with_consumer(&mut port, &mut scratch, generation, &mut consumer)
                .unwrap();
            assert_eq!(report.parsed_datagrams, 1);
            assert_eq!(report.unmatched_datagrams, 0);
            assert_eq!(report.consumer_rejections, 0);
            assert_eq!(consumer.rejected(), 0);
        }
        assert_eq!(
            mailbox.accept_completed(pool, request, now_ns + 1),
            Ok(if phase == MailboxPhase::Polling {
                MailboxProgress::Complete
            } else {
                MailboxProgress::Advanced
            })
        );
        assert_eq!(pool.in_use(), 0);
    }
    let payload = mailbox.response().unwrap().1;
    let mut copied = [0; MAX_MAILBOX_BYTES];
    copied[..payload.len()].copy_from_slice(payload);
    (copied, payload.len())
}

#[test]
fn cycle_round_trip_commits_and_releases_rx_slot() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let (index, handle) = build_one_datagram(&mut master);
    master
        .arm_rx_for_frame(
            handle,
            index,
            RxExpectation {
                generation: 42,
                deadline_ns: 100_000,
                expected_address: 0x1000,
                expected_size: 3,
                expected_type: Command::Lrw as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();

    let mut port = MockPort::new(1);
    master.submit_frame(&mut port, handle).unwrap();
    assert_eq!(port.tx_len, 64);

    let mut scratch = [0; MTU];
    let report = master.cycle_receive(&mut port, &mut scratch, 42).unwrap();
    assert_eq!(report.received_frames, 1);
    assert_eq!(report.parsed_datagrams, 1);
    assert_eq!(report.unmatched_datagrams, 0);
    assert_eq!(report.corrupt_frames, 0);
    assert_eq!(report.wkc_mismatches, 0);
    assert!(!report.budget_exhausted);
    assert_eq!(master.rx_entry(index).state, RxSlotState::Empty);
}

#[test]
fn dma_plan_builds_in_ring_and_observes_ownership_edges() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut plan = FramePlan::<2>::new();
    plan.push(DatagramPlan {
        command: Command::Lrw,
        index: 21,
        address: 0x1000,
        payload_offset: 0,
        payload_len: 2,
        expected_wkc: 1,
    })
    .unwrap();
    plan.push(DatagramPlan {
        command: Command::Fprd,
        index: 22,
        address: 0x2000,
        payload_offset: 2,
        payload_len: 2,
        expected_wkc: 1,
    })
    .unwrap();

    let mut ring = DmaDescriptorRing::<1, 0, MTU>::new();
    let (handle, length) = master
        .build_and_arm_dma_frame_from_plan(&mut ring, &plan, &[0xA0, 0xA1, 0xB0, 0xB1], 7, 100_000)
        .unwrap();
    assert_eq!(ring.tx_owner(handle), Ok(DmaOwner::CpuOwned));
    let expected_frame = {
        let frame = ring.tx_buffer_mut(handle).unwrap();
        let view = FrameView::parse(&frame[..length]).unwrap();
        assert_eq!(view.datagram_count(), 2);
        assert_eq!(
            view.datagrams().next().unwrap().unwrap().payload,
            &[0xA0, 0xA1]
        );
        let mut expected = [0; MTU];
        expected[..length].copy_from_slice(&frame[..length]);
        expected
    };
    assert_eq!(master.rx_entry(21).state, RxSlotState::Armed);
    assert_eq!(master.rx_entry(21).generation, 7);
    assert_eq!(master.rx_entry(21).slot_id, handle.index() as u16);

    let mut cache = NoopDmaCache;
    let mut port = MockDmaTxPort::new();
    master
        .submit_dma_frame(&mut port, &mut ring, handle, length, &mut cache)
        .unwrap();
    assert_eq!(ring.tx_owner(handle), Ok(DmaOwner::DmaOwned));
    assert_eq!(ring.tx_length(handle), Ok(length));
    assert_eq!(ring.tx_buffer(handle).unwrap().len(), length);
    assert_eq!(port.handle, Some(handle));
    assert_eq!(&port.frame[..port.frame_len], &expected_frame[..length]);
}

#[test]
fn dma_plan_failure_releases_cpu_descriptor_and_rx_expectations() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: Command::Lwr,
        index: 31,
        address: 0x3000,
        payload_offset: 2,
        payload_len: 2,
        expected_wkc: 1,
    })
    .unwrap();
    let mut ring = DmaDescriptorRing::<1, 0, MTU>::new();

    assert!(matches!(
        master.build_and_arm_dma_frame_from_plan(&mut ring, &plan, &[0x01], 9, 100_000),
        Err(esop_ethercat_core::CycleError::Plan(
            esop_ethercat_core::PlanError::ProcessImageOutOfBounds
        ))
    ));
    assert_eq!(ring.tx_acquire().unwrap().index(), 0);
    assert_eq!(master.rx_entry(31).state, RxSlotState::Empty);
}

#[test]
fn dma_port_failure_aborts_descriptor_and_owned_expectations() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: Command::Lrw,
        index: 41,
        address: 0x4000,
        payload_offset: 0,
        payload_len: 1,
        expected_wkc: 1,
    })
    .unwrap();
    let mut ring = DmaDescriptorRing::<1, 0, MTU>::new();
    let (handle, length) = master
        .build_and_arm_dma_frame_from_plan(&mut ring, &plan, &[0x5A], 11, 100_000)
        .unwrap();
    let mut port = MockDmaTxPort::new();
    port.fail = true;
    let mut cache = NoopDmaCache;

    assert!(matches!(
        master.submit_dma_frame(&mut port, &mut ring, handle, length, &mut cache),
        Err(esop_ethercat_core::CycleError::Port(
            PortError::HardwareFault
        ))
    ));
    assert_eq!(ring.tx_owner(handle), Ok(DmaOwner::Free));
    assert_eq!(master.rx_entry(41).state, RxSlotState::Empty);
}

#[test]
fn dma_failure_after_descriptor_reuse_preserves_previous_rx_expectation() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut ring = DmaDescriptorRing::<1, 0, MTU>::new();
    let mut cache = NoopDmaCache;
    let mut port = MockDmaTxPort::new();
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: Command::Lrw,
        index: 42,
        address: 0x4000,
        payload_offset: 0,
        payload_len: 1,
        expected_wkc: 1,
    })
    .unwrap();
    let (first, length) = master
        .build_and_arm_dma_frame_from_plan(&mut ring, &plan, &[1], 17, 100_000)
        .unwrap();
    master
        .submit_dma_frame(&mut port, &mut ring, first, length, &mut cache)
        .unwrap();
    ring.tx_complete(first, &mut cache).unwrap();
    ring.tx_reclaim(first).unwrap();

    let mut next_plan = FramePlan::<1>::new();
    next_plan
        .push(DatagramPlan {
            command: Command::Lrw,
            index: 43,
            address: 0x4100,
            payload_offset: 0,
            payload_len: 1,
            expected_wkc: 1,
        })
        .unwrap();
    let (second, length) = master
        .build_and_arm_dma_frame_from_plan(&mut ring, &next_plan, &[2], 17, 100_000)
        .unwrap();
    assert_eq!(first.index(), second.index());
    port.fail = true;
    assert!(matches!(
        master.submit_dma_frame(&mut port, &mut ring, second, length, &mut cache),
        Err(esop_ethercat_core::CycleError::Port(
            PortError::HardwareFault
        ))
    ));
    assert_eq!(master.rx_entry(42).state, RxSlotState::Armed);
    assert_eq!(master.rx_entry(43).state, RxSlotState::Empty);
}

#[test]
fn dma_receive_cycle_parses_completed_descriptor_buffer_in_place() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    master
        .arm_rx(
            51,
            0,
            RxExpectation {
                generation: 13,
                deadline_ns: 100_000,
                expected_address: 0x5000,
                expected_size: 3,
                expected_type: Command::Lrw as u8,
                expected_wkc: 0,
            },
        )
        .unwrap();

    let mut ring = DmaDescriptorRing::<0, 1, MTU>::new();
    let rx_handle = ring.rx_acquire().unwrap();
    let length = {
        let buffer = ring.rx_buffer_mut(rx_handle).unwrap();
        let mut builder = FrameBuilder::new(buffer, [0xFF; 6], [1, 2, 3, 4, 5, 6]).unwrap();
        builder
            .push(Command::Lrw, 51, 0x5000, &[0x61, 0x62, 0x63])
            .unwrap();
        builder.finish().unwrap()
    };
    let mut cache = NoopDmaCache;
    ring.rx_submit(rx_handle, &mut cache).unwrap();
    ring.rx_complete(rx_handle, length).unwrap();
    let completed = ring.rx_poll(&mut cache).unwrap().unwrap();

    let mut receive = master.begin_dma_receive_cycle(0, 13);
    assert!(receive.can_consume(1));
    {
        let frame = ring.rx_buffer(completed).unwrap();
        receive.consume_frame(frame, 10, &mut ());
    }
    let report = receive.finish(10);

    assert_eq!(report.received_frames, 1);
    assert_eq!(report.parsed_datagrams, 1);
    assert_eq!(report.wkc_mismatches, 0);
    assert_eq!(report.corrupt_frames, 0);
    assert_eq!(master.rx_entry(51).state, RxSlotState::Empty);
    ring.rx_rearm(completed, &mut cache).unwrap();
    assert_eq!(ring.rx_owner(completed), Ok(DmaOwner::DmaOwned));
}

#[test]
fn polled_receive_drops_a_frame_that_would_cross_the_byte_budget() {
    let mut config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    config.rx_budget_bytes = 90;
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut domain = Domain::<4, 2>::new(0x1000);
    for (index, offset) in [(61, 0), (62, 2)] {
        domain
            .add_segment(DomainSegment {
                datagram_index: index,
                input_offset: offset,
                len: 2,
                expected_wkc: 1,
            })
            .unwrap();
    }
    domain.begin_receive(1).unwrap();
    for (index, payload) in [(61, [9, 8]), (62, [7, 6])] {
        domain
            .stage_datagram(
                1,
                DatagramHeader {
                    command: Command::Lrd,
                    index,
                    address: 0x1000,
                    length: 2,
                    last: true,
                },
                &payload,
                1,
            )
            .unwrap();
    }
    assert!(domain.finish_receive(1, 1).unwrap());
    let frames = [response_frame(61, &[1, 2]), response_frame(62, &[3, 4])];
    assert_eq!(frames[0].1, 64);
    arm_response(&mut master, 61, 42, 2);
    arm_response(&mut master, 62, 42, 2);
    domain.begin_receive(42).unwrap();
    let mut port = QueuedPort {
        frames,
        next: 0,
        now_ns: 0,
        poll_delay_ns: 0,
    };
    let mut scratch = [0; MTU];
    let report = master
        .cycle_receive_with_consumer(&mut port, &mut scratch, 42, &mut domain)
        .unwrap();
    assert_eq!(port.next, 2);
    assert_eq!(report.received_frames, 1);
    assert_eq!(report.received_bytes, 64);
    assert_eq!(report.parsed_datagrams, 1);
    assert!(report.budget_exhausted);
    assert_eq!(
        master.diagnostics().pop().unwrap().code,
        EventCode::RxBudgetExhausted
    );
    assert!(!domain.finish_receive(42, report.cycle).unwrap());
    assert_eq!(domain.input(), &[9, 8, 7, 6]);
}

#[test]
fn polled_receive_drops_a_frame_returned_after_the_deadline() {
    let mut config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    config.rx_budget_ns = 100;
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut port = QueuedPort {
        frames: [response_frame(63, &[1, 2]), ([0; MTU], 0)],
        next: 0,
        now_ns: 0,
        poll_delay_ns: 101,
    };
    master
        .arm_rx(
            63,
            0,
            RxExpectation {
                generation: 42,
                deadline_ns: 100,
                expected_address: 0x1000,
                expected_size: 2,
                expected_type: Command::Lrd as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();
    let mut scratch = [0; MTU];
    let report = master.cycle_receive(&mut port, &mut scratch, 42).unwrap();
    assert_eq!(report.received_frames, 0);
    assert_eq!(report.received_bytes, 0);
    assert_eq!(report.parsed_datagrams, 0);
    assert!(report.budget_exhausted);
    assert!(report.timed_out_datagrams > 0);
}

#[test]
fn absolute_rx_cap_is_single_use_and_preserves_outstanding_leases() {
    let mut master = EthercatMaster::<2, MTU>::new(MasterConfig::new([0xff; 6], [0; 6]));
    arm_response(&mut master, 63, 42, 2);
    let mut port = QueuedPort {
        frames: [response_frame(63, &[1, 2]), ([0; MTU], 0)],
        next: 0,
        now_ns: 100,
        poll_delay_ns: 1,
    };
    master.limit_next_polled_rx(100);
    master.limit_next_polled_rx(101);
    let first = master.cycle_receive(&mut port, &mut [0; MTU], 42).unwrap();
    assert!(first.budget_exhausted);
    assert_eq!(port.next, 0);
    assert_eq!(master.rx_entry(63).state, RxSlotState::Armed);
    let second = master.cycle_receive(&mut port, &mut [0; MTU], 42).unwrap();
    assert_eq!(second.parsed_datagrams, 1);
    assert!(!second.budget_exhausted);
    assert_eq!(master.rx_entry(63).state, RxSlotState::Empty);
}

#[test]
fn polled_receive_bounds_repeated_bad_frames_even_with_a_frozen_clock() {
    let mut config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    config.rx_budget_frames = 3;
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut port = BadFramePort { polls: 0 };
    let mut scratch = [0; MTU];
    let report = master.cycle_receive(&mut port, &mut scratch, 42).unwrap();
    assert_eq!(port.polls, 3);
    assert_eq!(report.received_frames, 0);
    assert_eq!(report.corrupt_frames, 3);
    assert_eq!(report.received_bytes, 0);
    assert!(report.budget_exhausted);
    for _ in 0..3 {
        assert_eq!(
            master.diagnostics().pop().unwrap().code,
            EventCode::FrameCorrupt
        );
    }
    assert_eq!(
        master.diagnostics().pop().unwrap().code,
        EventCode::RxBudgetExhausted
    );
}

#[test]
fn dma_receive_charges_invalid_descriptors_even_when_time_stands_still() {
    let mut config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    config.rx_budget_frames = 2;
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut receive = master.begin_dma_receive_cycle(0, 42);
    receive.consume_frame(&[], 0, &mut ());
    assert!(receive.can_consume(0));
    receive.consume_frame(&[0; MAX_ETHERNET_FRAME_LEN + 1], 0, &mut ());
    assert!(!receive.can_consume(0));
    let report = receive.finish(0);
    assert_eq!(report.corrupt_frames, 2);
    assert_eq!((report.received_frames, report.received_bytes), (0, 0));
    assert!(report.budget_exhausted);
    for code in [
        EventCode::FrameCorrupt,
        EventCode::FrameCorrupt,
        EventCode::RxBudgetExhausted,
    ] {
        assert_eq!(master.diagnostics().pop().unwrap().code, code);
    }
    assert!(master.begin_dma_receive_cycle(0, 43).can_consume(0));
}

#[test]
fn dma_receive_never_parses_past_its_byte_budget() {
    let mut config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    config.rx_budget_bytes = 90;
    let mut master = EthercatMaster::<2, MTU>::new(config);
    arm_response(&mut master, 64, 42, 2);
    arm_response(&mut master, 65, 42, 2);
    let frames = [response_frame(64, &[1, 2]), response_frame(65, &[3, 4])];
    let mut receive = master.begin_dma_receive_cycle(0, 42);
    receive.consume_frame(&frames[0].0[..frames[0].1], 1, &mut ());
    receive.consume_frame(&frames[1].0[..frames[1].1], 2, &mut ());
    assert!(!receive.can_consume(2));
    receive.consume_frame(&[0; 8], 2, &mut ());
    let report = receive.finish(2);
    assert_eq!(report.received_frames, 1);
    assert_eq!(report.received_bytes, 64);
    assert_eq!(report.parsed_datagrams, 1);
    assert!(report.budget_exhausted);
    assert_eq!(
        master.diagnostics().pop().unwrap().code,
        EventCode::RxBudgetExhausted
    );
}

#[test]
fn tx_failure_releases_frame_and_owned_rx_expectations() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let (index, handle) = build_one_datagram(&mut master);
    master
        .arm_rx_for_frame(
            handle,
            index,
            RxExpectation {
                generation: 42,
                deadline_ns: 100_000,
                expected_address: 0x1000,
                expected_size: 3,
                expected_type: Command::Lrw as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();

    let mut port = MockPort::new(1);
    port.fail_tx = true;
    assert!(matches!(
        master.submit_frame(&mut port, handle),
        Err(esop_ethercat_core::CycleError::Port(
            PortError::HardwareFault
        ))
    ));
    assert_eq!(master.rx_entry(index).state, RxSlotState::Empty);
    assert_eq!(
        master.acquire_frame(43, 100_000).unwrap().index(),
        handle.index()
    );
}

#[test]
fn wkc_failure_is_reported_and_index_can_be_rearmed() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let (index, handle) = build_one_datagram(&mut master);
    master
        .arm_rx_for_frame(
            handle,
            index,
            RxExpectation {
                generation: 42,
                deadline_ns: 100_000,
                expected_address: 0x1000,
                expected_size: 3,
                expected_type: Command::Lrw as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();

    let mut port = MockPort::new(0);
    master.submit_frame(&mut port, handle).unwrap();
    let mut scratch = [0; MTU];
    let mut observer = WkcObserver::default();
    let report = master
        .cycle_receive_with_consumer(&mut port, &mut scratch, 42, &mut observer)
        .unwrap();

    assert_eq!(report.wkc_mismatches, 1);
    assert_eq!(
        observer.observed,
        Some((
            1,
            0,
            RxWorkingCounterMismatch {
                slot_id: handle.index() as u16,
                generation: 42,
                expected_wkc: 1,
                actual_wkc: 0,
            },
            DatagramHeader {
                command: Command::Lrw,
                index,
                address: 0x1000,
                length: 3,
                last: true,
            },
        ))
    );
    assert_eq!(master.rx_entry(index).state, RxSlotState::Empty);
    let event = master.diagnostics().pop().unwrap();
    assert_eq!(event.code, EventCode::WorkingCounterMismatch);
    assert_eq!(event.index, index);
    assert_eq!(event.value, 1);
    assert_eq!(event.aux, 0);
    master
        .arm_rx(
            index,
            handle.index() as u16,
            RxExpectation {
                generation: 43,
                deadline_ns: 100_000,
                expected_address: 0x1000,
                expected_size: 3,
                expected_type: Command::Lrw as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();
}

#[test]
fn non_wkc_validation_failure_does_not_emit_wkc_observation() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    arm_response(&mut master, 64, 42, 2);

    let mut bytes = [0; MTU];
    let mut builder = FrameBuilder::new(&mut bytes, [0xFF; 6], [1, 2, 3, 4, 5, 6]).unwrap();
    builder.push(Command::Lrd, 64, 0x1001, &[1, 2]).unwrap();
    let len = builder.finish().unwrap();
    let wkc_offset = ETHERNET_HEADER_LEN + ETHERCAT_FRAME_HEADER_LEN + DATAGRAM_HEADER_LEN + 2;
    bytes[wkc_offset..wkc_offset + 2].copy_from_slice(&0u16.to_le_bytes());

    let mut observer = WkcObserver::default();
    let mut receive = master.begin_dma_receive_cycle(0, 42);
    receive.consume_frame(&bytes[..len], 1, &mut observer);
    let report = receive.finish(1);

    assert_eq!(report.wkc_mismatches, 0);
    assert_eq!(report.corrupt_frames, 1);
    assert_eq!(observer.observed, None);
}

#[test]
fn missing_response_expires_rx_index_and_records_timeout() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    master
        .arm_rx(
            17,
            0,
            RxExpectation {
                generation: 7,
                deadline_ns: 10,
                expected_address: 0x1000,
                expected_size: 3,
                expected_type: Command::Lrw as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();

    let mut port = MockPort::with_time(1, 11);
    let mut scratch = [0; MTU];
    let report = master.cycle_receive(&mut port, &mut scratch, 7).unwrap();

    assert_eq!(report.timed_out_datagrams, 1);
    assert_eq!(master.rx_entry(17).state, RxSlotState::Empty);
    let event = master.diagnostics().pop().unwrap();
    assert_eq!(event.code, EventCode::RxTimeout);
    assert_eq!(event.index, 17);
}

#[test]
fn datagram_header_can_be_decoded_from_the_response() {
    let mut bytes = [0u8; MTU];
    let mut builder = FrameBuilder::new(&mut bytes, [0xFF; 6], [1, 2, 3, 4, 5, 6]).unwrap();
    builder.push(Command::Lrd, 3, 0x2000, &[9, 8]).unwrap();
    let length = builder.finish().unwrap();
    let frame = FrameView::parse(&bytes[..length]).unwrap();
    let datagram = frame.datagrams().next().unwrap().unwrap();
    assert_eq!(
        datagram.header,
        DatagramHeader {
            command: Command::Lrd,
            index: 3,
            address: 0x2000,
            length: 2,
            last: true,
        }
    );
}

#[test]
fn master_builds_a_frame_from_a_precomputed_plan() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let handle = master.acquire_frame(7, 100_000).unwrap();
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: esop_ethercat_core::wire::Command::Lwr,
        index: 4,
        address: 0x3000,
        payload_offset: 1,
        payload_len: 2,
        expected_wkc: 1,
    })
    .unwrap();

    let length = master
        .build_frame_from_plan(handle, &plan, &[0x00, 0x55, 0x66])
        .unwrap();
    let slot = master.frame_slot_mut(handle).unwrap();
    let view = esop_ethercat_core::wire::FrameView::parse(&slot.bytes[..length]).unwrap();
    let datagram = view.datagrams().next().unwrap().unwrap();
    assert_eq!(datagram.payload, &[0x55, 0x66]);
}

#[test]
fn planned_frame_is_armed_and_consumed_by_domain() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let frame = master.acquire_frame(23, 100_000).unwrap();
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: Command::Lrw,
        index: 12,
        address: 0x1000,
        payload_offset: 0,
        payload_len: 3,
        expected_wkc: 1,
    })
    .unwrap();

    let length = master
        .build_and_arm_frame_from_plan(frame, &plan, &[0x31, 0x32, 0x33])
        .unwrap();
    assert_eq!(length, 64);
    assert_eq!(master.rx_entry(12).state, RxSlotState::Armed);

    let mut domain = Domain::<3, 1>::new(0x1000);
    domain
        .add_segment(DomainSegment {
            datagram_index: 12,
            input_offset: 0,
            len: 3,
            expected_wkc: 1,
        })
        .unwrap();
    domain.begin_receive(23).unwrap();

    let mut port = MockPort::new(1);
    master.submit_frame(&mut port, frame).unwrap();
    let mut scratch = [0; MTU];
    let report = master
        .cycle_receive_with_consumer(&mut port, &mut scratch, 23, &mut domain)
        .unwrap();

    assert_eq!(report.parsed_datagrams, 1);
    assert!(domain.finish_receive(23, report.cycle).unwrap());
    assert_eq!(domain.input(), &[0x31, 0x32, 0x33]);
}

#[test]
fn verified_response_is_staged_then_committed_to_domain() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let (index, handle) = build_one_datagram(&mut master);
    master
        .arm_rx(
            index,
            handle.index() as u16,
            RxExpectation {
                generation: 42,
                deadline_ns: 100_000,
                expected_address: 0x1000,
                expected_size: 3,
                expected_type: Command::Lrw as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();
    let mut domain = Domain::<3, 1>::new(0x1000);
    domain
        .add_segment(DomainSegment {
            datagram_index: index,
            input_offset: 0,
            len: 3,
            expected_wkc: 1,
        })
        .unwrap();
    domain.begin_receive(42).unwrap();

    let mut port = MockPort::new(1);
    master.submit_frame(&mut port, handle).unwrap();
    let mut scratch = [0; MTU];
    let report = master
        .cycle_receive_with_consumer(&mut port, &mut scratch, 42, &mut domain)
        .unwrap();

    assert_eq!(report.consumer_rejections, 0);
    assert!(domain.finish_receive(42, report.cycle).unwrap());
    assert_eq!(domain.input(), &[0x11, 0x22, 0x33]);
    assert!(domain.quality().valid);
}

#[test]
fn control_request_is_built_armed_and_completed_by_the_master() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut requests = ControlRequestPool::<2>::new();
    let request = requests
        .acquire(19, 51, 0x0130_1000, RegisterOperation::Read, &[], 100_000)
        .unwrap();
    let frame = master.acquire_frame(51, 100_000).unwrap();
    let length = master
        .build_control_request(&mut requests, request, frame)
        .unwrap();
    assert_eq!(length, 64);
    assert_eq!(master.rx_entry(19).slot_id, request.index() as u16);

    let mut port = MockPort::new(1);
    master.submit_frame(&mut port, frame).unwrap();
    let mut scratch = [0; MTU];
    let mut consumer = ControlRxConsumer::new(&mut requests);
    let report = master
        .cycle_receive_with_consumer(&mut port, &mut scratch, 51, &mut consumer)
        .unwrap();

    assert_eq!(report.parsed_datagrams, 1);
    assert_eq!(consumer.rejected(), 0);
    assert_eq!(
        requests.get(request).unwrap().state,
        esop_ethercat_core::RequestState::Complete
    );
}

#[test]
fn zero_or_one_control_request_accepts_zero_wkc_through_master_receive() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut requests = ControlRequestPool::<2>::new();
    let request = requests
        .acquire_with_response_len_and_wkc_policy(
            20,
            52,
            0x0910_1000,
            RegisterOperation::Read,
            &[],
            4,
            100_000,
            RxWorkingCounterPolicy::ZeroOrOne,
        )
        .unwrap();
    let frame = master.acquire_frame(52, 100_000).unwrap();
    master
        .build_control_request(&mut requests, request, frame)
        .unwrap();

    let mut port = MockPort::with_response(0, &[0; 4]);
    master.submit_frame(&mut port, frame).unwrap();
    let mut scratch = [0; MTU];
    let report = {
        let mut consumer = ControlRxConsumer::new(&mut requests);
        let report = master
            .cycle_receive_with_consumer(&mut port, &mut scratch, 52, &mut consumer)
            .unwrap();
        assert_eq!(consumer.rejected(), 0);
        report
    };

    assert_eq!(report.parsed_datagrams, 1);
    assert_eq!(report.wkc_mismatches, 0);
    let completed = requests.get(request).unwrap();
    assert_eq!(completed.state, esop_ethercat_core::RequestState::Complete);
    assert_eq!(completed.actual_wkc, 0);
}

#[test]
fn startup_control_request_round_trips_through_master_and_rx_consumer() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let expected = [ExpectedSlave {
        position: 0,
        station_address: 0x1000,
        identity: SlaveIdentity::EMPTY,
    }];
    let mut startup = StartupController::<2>::new(0x1000);
    startup
        .start(12, 0, StartupConfig::new(EthercatState::PreOp), &expected)
        .unwrap();
    let action = startup.next_action(1).unwrap().unwrap();

    let mut requests = ControlRequestPool::<1>::new_with_datagram_indices(&[220, 221]).unwrap();
    let request = startup.enqueue_pending(&mut requests).unwrap();
    let frame = master
        .acquire_frame(action.generation(), action.deadline_ns())
        .unwrap();
    master
        .build_control_request(&mut requests, request, frame)
        .unwrap();

    assert_eq!(action.operation(), RegisterOperation::BroadcastRead);
    let mut port = MockPort::with_response(1, &[0x88, 0x02]);
    port.transit_count = 1;
    master.submit_frame(&mut port, frame).unwrap();
    // BRD returns ADP=1 and unchanged ADO=0, independently from its data.
    assert_eq!(&port.rx[18..22], &[1, 0, 0, 0]);
    let mut scratch = [0; MTU];
    let report = {
        let mut consumer = ControlRxConsumer::new(&mut requests);
        master
            .cycle_receive_with_consumer(
                &mut port,
                &mut scratch,
                action.generation(),
                &mut consumer,
            )
            .unwrap()
    };
    assert_eq!(report.parsed_datagrams, 1);
    assert_eq!(report.consumer_rejections, 0);

    assert_eq!(
        startup.accept_completed(&mut requests, request, 2),
        Ok(StartupProgress::Advanced)
    );
    assert_eq!(requests.in_use(), 0);
}

#[test]
fn dc_clock_offset_delay_round_trips_through_master_and_rx_consumer() {
    let record = ScanRecord {
        position: 0,
        station_address: 0x1000,
        esc_type: 0,
        revision: 0,
        build: 0,
        fmmu_count: 0,
        sync_manager_count: 0,
        ram_size: 0,
        port_descriptor: 0,
        dl_status: 0,
        port_links: [ScanPortLink {
            link_up: false,
            loop_closed: true,
            signal_detected: false,
        }; 4],
        dc: ScanDcCapabilities {
            raw_features: ESC_FEATURE_DC_SUPPORTED,
            fmmu_bit_operation: false,
            supported: true,
            range: EscDcRange::Bits64,
            has_system_time: true,
            system_time: Some(0),
            receive_times: Some([0; 4]),
        },
        device_emulation: false,
        al_status: AlStatus::new(EthercatState::Init as u16, 0),
        online: true,
    };
    let topology = DcTopology::<1>::build(&[record], Some(0)).unwrap();
    let mut controller = DcClockController::new();
    controller
        .start(DcClockConfig::new(), &topology, 61, 1_000, 0)
        .unwrap();
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut requests = ControlRequestPool::<1>::new();
    let mut scratch = [0; MTU];

    let read = controller.next_action(1).unwrap().unwrap();
    assert_eq!(read.datagram_len(), 24);
    let read_request = controller.enqueue_pending(&mut requests).unwrap();
    let read_frame = master
        .acquire_frame(read.generation, read.deadline_ns)
        .unwrap();
    master
        .build_control_request(&mut requests, read_request, read_frame)
        .unwrap();
    let mut sample = [0; 24];
    sample[..8].copy_from_slice(&900u64.to_le_bytes());
    sample[16..24].copy_from_slice(&5u64.to_le_bytes());
    let mut port = MockPort::with_response(1, &sample);
    master.submit_frame(&mut port, read_frame).unwrap();
    {
        let mut consumer = ControlRxConsumer::new(&mut requests);
        let report = master
            .cycle_receive_with_consumer(&mut port, &mut scratch, read.generation, &mut consumer)
            .unwrap();
        assert_eq!(report.consumer_rejections, 0);
    }
    assert_eq!(
        controller.accept_completed(&mut requests, read_request, 2),
        Ok(DcClockProgress::Advanced)
    );

    let write = controller.next_action(3).unwrap().unwrap();
    assert_eq!(write.datagram_len(), 12);
    assert_eq!(
        u64::from_le_bytes(write.payload()[..8].try_into().unwrap()),
        107
    );
    assert_eq!(
        u32::from_le_bytes(write.payload()[8..12].try_into().unwrap()),
        0
    );
    let write_request = controller.enqueue_pending(&mut requests).unwrap();
    let write_frame = master
        .acquire_frame(write.generation, write.deadline_ns)
        .unwrap();
    master
        .build_control_request(&mut requests, write_request, write_frame)
        .unwrap();
    port.set_response(write.payload());
    master.submit_frame(&mut port, write_frame).unwrap();
    {
        let mut consumer = ControlRxConsumer::new(&mut requests);
        let report = master
            .cycle_receive_with_consumer(&mut port, &mut scratch, write.generation, &mut consumer)
            .unwrap();
        assert_eq!(report.consumer_rejections, 0);
    }
    assert_eq!(
        controller.accept_completed(&mut requests, write_request, 4),
        Ok(DcClockProgress::Complete)
    );
    assert_eq!(controller.programmed_slaves().len(), 1);
    assert_eq!(controller.programmed_slaves()[0].new_offset, 107);
    assert_eq!(requests.in_use(), 0);
}

#[test]
fn startup_dc_receive_times_round_trip_through_master_and_rx_consumer() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let expected = [ExpectedSlave {
        position: 0,
        station_address: 0x1000,
        identity: SlaveIdentity::EMPTY,
    }];
    let mut startup = StartupController::<2>::new(0x1000);
    startup
        .start(53, 0, StartupConfig::new(EthercatState::PreOp), &expected)
        .unwrap();

    let count = startup.next_action(0).unwrap().unwrap();
    assert_eq!(count.operation(), RegisterOperation::BroadcastRead);
    startup
        .accept(count, count.generation(), &[0x88, 0x02], 1, 0)
        .unwrap();
    let probe = startup.next_action(1).unwrap().unwrap();
    startup
        .accept(probe, probe.generation(), &[0x88, 0x02], 1, 2)
        .unwrap();
    let basic = startup.next_action(3).unwrap().unwrap();
    let mut basic_payload = [0u8; esop_ethercat_core::BASIC_ESC_INFO_LEN as usize];
    basic_payload[8..10]
        .copy_from_slice(&esop_ethercat_core::ESC_FEATURE_DC_SUPPORTED.to_le_bytes());
    startup
        .accept(basic, basic.generation(), &basic_payload, 1, 4)
        .unwrap();
    let assign = startup.next_action(5).unwrap().unwrap();
    startup
        .accept(assign, assign.generation(), &[], 1, 6)
        .unwrap();
    let system_time = startup.next_action(7).unwrap().unwrap();
    startup
        .accept(
            system_time,
            system_time.generation(),
            &123u32.to_le_bytes(),
            1,
            8,
        )
        .unwrap();

    let receive_times = startup.next_action(9).unwrap().unwrap();
    assert_eq!(
        receive_times.address(),
        esop_ethercat_core::fixed_address(0x1000, esop_ethercat_core::ESC_DC_TIME0)
    );
    assert_eq!(
        receive_times.response_len(),
        esop_ethercat_core::ESC_DC_RECEIVE_TIME_LEN as usize
    );
    assert_eq!(
        receive_times.working_counter_policy(),
        RxWorkingCounterPolicy::Exact
    );

    let mut response = [0u8; esop_ethercat_core::ESC_DC_RECEIVE_TIME_LEN as usize];
    for (port, value) in [10u32, 20, 30, 40].iter().copied().enumerate() {
        response[port * 4..port * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut requests = ControlRequestPool::<1>::new_with_datagram_indices(&[220, 221]).unwrap();
    let request = startup.enqueue_pending(&mut requests).unwrap();
    let frame = master
        .acquire_frame(receive_times.generation(), receive_times.deadline_ns())
        .unwrap();
    master
        .build_control_request(&mut requests, request, frame)
        .unwrap();
    let mut port = MockPort::with_response(1, &response);
    master.submit_frame(&mut port, frame).unwrap();
    let mut scratch = [0; MTU];
    let report = {
        let mut consumer = ControlRxConsumer::new(&mut requests);
        master
            .cycle_receive_with_consumer(
                &mut port,
                &mut scratch,
                receive_times.generation(),
                &mut consumer,
            )
            .unwrap()
    };
    assert_eq!(report.parsed_datagrams, 1);
    assert_eq!(report.wkc_mismatches, 0);
    assert_eq!(
        startup.accept_completed(&mut requests, request, 10),
        Ok(StartupProgress::Advanced)
    );

    let dl_status = startup.next_action(11).unwrap().unwrap();
    startup
        .accept(
            dl_status,
            dl_status.generation(),
            &0x5500u16.to_le_bytes(),
            1,
            12,
        )
        .unwrap();
    let esc_configuration = startup.next_action(13).unwrap().unwrap();
    startup
        .accept(
            esc_configuration,
            esc_configuration.generation(),
            &[0],
            1,
            14,
        )
        .unwrap();
    let al_status = startup.next_action(15).unwrap().unwrap();
    startup
        .accept(
            al_status,
            al_status.generation(),
            &[1, 0, 0, 0, 0, 0],
            1,
            16,
        )
        .unwrap();
    let end_probe = startup.next_action(17).unwrap().unwrap();
    startup
        .accept(end_probe, end_probe.generation(), &[0; 2], 0, 18)
        .unwrap();

    assert_eq!(
        startup.dc_capabilities(0).unwrap().receive_times,
        Some([10, 20, 30, 40])
    );
    assert_eq!(
        startup.dc_topology().unwrap().transmission_delay_ns(0),
        Some(0)
    );
}

#[test]
fn complete_access_sdo_round_trips_through_mailbox_control_and_master() {
    let config = MasterConfig::new([0xff; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut pool = ControlRequestPool::<2>::new_with_datagram_indices(&[220, 221]).unwrap();
    let mut sdo = SdoTransfer::with_policy(SdoAccessPolicy::new(true));
    sdo.start_download(0x6040, 0, &[0x06, 0x00], SdoAccess::Complete)
        .unwrap();
    // CoE SDO request + expedited CA download command is a literal standard fixture.
    assert_eq!(
        &sdo.request().unwrap()[..6],
        &[0, 0x20, 0x3b, 0x40, 0x60, 0]
    );
    let (response, length) = mailbox_coe_round_trip(
        &mut master,
        &mut pool,
        7,
        sdo.request().unwrap(),
        &[0, 0x30, 0x60, 0x40, 0x60, 0],
    );
    assert_eq!(
        sdo.accept_response(&response[..length]),
        Ok(SdoProgress::Complete)
    );
    assert_eq!(sdo.phase(), esop_ethercat_core::SdoPhase::Complete);
}

#[test]
fn sdo_information_verification_round_trips_through_mailbox_and_master() {
    let expectations = [SdoInformationExpectation {
        slave_position: 0,
        index: 0x6040,
        subindex: 0,
        data_type: CanopenDataType::Unsigned16,
        bit_length: 16,
        required_access: SdoInformationRequiredAccess::RX_PDO_ENTRY,
    }];
    let mut verifier = SdoInformationVerifier::<0>::new(SdoInformationPolicy::new(true));
    verifier.start(0, &expectations).unwrap();
    assert_eq!(
        verifier.pending_payload(),
        &[0, 0x80, 0x03, 0, 0, 0, 0x40, 0x60]
    );

    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut pool = ControlRequestPool::<2>::new_with_datagram_indices(&[220, 221]).unwrap();
    let object_response = [0, 0x80, 0x04, 0, 0, 0, 0x40, 0x60, 0, 0, 0, 0x07];
    let request = verifier.pending_payload();
    let (response, response_len) =
        mailbox_coe_round_trip(&mut master, &mut pool, 7, request, &object_response);
    assert_eq!(
        verifier.accept_response(&response[..response_len]),
        Ok(SdoInformationVerifierProgress::RequestReady)
    );
    assert_eq!(
        verifier.pending_payload(),
        &[0, 0x80, 0x05, 0, 0, 0, 0x40, 0x60, 0, 1]
    );
    assert_eq!(verifier.verified_count(), 0);

    let entry_response = [
        0, 0x80, 0x06, 0, 0, 0, 0x40, 0x60, 0, 1, 0x06, 0, 16, 0, 0x48, 0,
    ];
    let request = verifier.pending_payload();
    let (response, response_len) =
        mailbox_coe_round_trip(&mut master, &mut pool, 8, request, &entry_response);
    assert_eq!(
        verifier.accept_response(&response[..response_len]),
        Ok(SdoInformationVerifierProgress::Complete)
    );
    assert_eq!(verifier.verified_count(), expectations.len());
}

#[test]
fn control_request_index_conflict_does_not_mutate_request_or_frame() {
    let config = MasterConfig::new([0xFF; 6], [1, 2, 3, 4, 5, 6]);
    let mut master = EthercatMaster::<2, MTU>::new(config);
    let mut requests = ControlRequestPool::<1>::new();
    let request = requests
        .acquire(21, 61, 0x0130_1000, RegisterOperation::Read, &[], 100_000)
        .unwrap();
    let frame = master.acquire_frame(61, 100_000).unwrap();
    master
        .arm_rx(
            21,
            99,
            RxExpectation {
                generation: 61,
                deadline_ns: 100_000,
                expected_address: 0x0130_1000,
                expected_size: 0,
                expected_type: Command::Fprd as u8,
                expected_wkc: 1,
            },
        )
        .unwrap();

    assert_eq!(
        master.build_control_request(&mut requests, request, frame),
        Err(esop_ethercat_core::CycleError::RxIndex(
            esop_ethercat_core::RxIndexError::AlreadyArmed
        ))
    );
    assert_eq!(
        requests.get(request).unwrap().state,
        esop_ethercat_core::RequestState::Prepared
    );
    assert_eq!(master.frame_slot_mut(frame).unwrap().len, 0);
}

#[test]
fn expired_receive_can_reuse_index_only_after_deadline_and_emits_diagnostic() {
    let mut master = EthercatMaster::<1, MTU>::new(MasterConfig::new([0xFF; 6], [1; 6]));
    let expectation = RxExpectation {
        generation: 1,
        deadline_ns: 100,
        expected_address: 0x1000,
        expected_size: 2,
        expected_type: Command::Lrd as u8,
        expected_wkc: 1,
    };
    master.arm_rx(12, 0, expectation).unwrap();

    assert_eq!(master.reap_expired_rx_before_tx(100), 0);
    assert_eq!(master.rx_entry(12).state, RxSlotState::Armed);
    assert_eq!(master.diagnostics().pending(), 0);
    assert_eq!(master.reap_expired_rx_before_tx(101), 1);
    assert_eq!(master.rx_entry(12).state, RxSlotState::Empty);
    let event = master.diagnostics().pop().unwrap();
    assert_eq!(event.code, EventCode::RxTimeout);
    assert_eq!(event.index, 12);
    assert_eq!(event.timestamp_ns, 101);
    assert_eq!(master.reap_expired_rx_before_tx(101), 0);
    assert_eq!(master.diagnostics().pending(), 0);

    master
        .arm_rx(
            12,
            0,
            RxExpectation {
                generation: 2,
                deadline_ns: 200,
                ..expectation
            },
        )
        .unwrap();
    assert_eq!(master.rx_entry(12).generation, 2);
}

#[test]
fn cyclic_empty_poll_retry_is_generation_scoped_and_bounded_on_a_frozen_clock() {
    struct LatePort {
        polls: usize,
        ready_on: usize,
    }
    impl EthercatPort for LatePort {
        type Error = PortError;
        fn link_state(&self) -> LinkState {
            LinkState::Up
        }
        fn now_ns(&self) -> u64 {
            0
        }
        fn tx_submit(&mut self, _: &[u8]) -> Result<(), PortError> {
            Ok(())
        }
        fn rx_poll(&mut self, dst: &mut [u8; MTU]) -> Result<RxPoll, PortError> {
            self.polls += 1;
            if self.polls != self.ready_on {
                return Ok(RxPoll::Empty);
            }
            let (frame, len) = response_frame(64, &[1, 2]);
            dst[..len].copy_from_slice(&frame[..len]);
            Ok(RxPoll::Frame(len))
        }
    }
    for (gen_id, ready_on, polls, frames) in [(42, 3, 4, 1), (42, 10, 5, 0), (41, 3, 1, 0)] {
        let mut config = MasterConfig::new([0xff; 6], [0; 6]);
        config.rx_empty_retries = 4;
        let mut master = EthercatMaster::<2, MTU>::new(config);
        arm_response(&mut master, 64, gen_id, 2);
        let mut port = LatePort { polls: 0, ready_on };
        let report = master.cycle_receive(&mut port, &mut [0; MTU], 42).unwrap();
        assert_eq!(port.polls, polls);
        assert_eq!(report.parsed_datagrams, frames);
        assert_eq!(report.received_frames, frames);
        assert!(!report.budget_exhausted);
    }
}
