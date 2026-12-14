//! Exercise the single-active adapter against the independent ESC byte model.
use esop_ethercat_core::wire::{Command, FrameBuilder, FrameView, MAX_ETHERNET_FRAME_LEN as MTU};
use esop_ethercat_core::{
    DatagramPlan, EthercatMaster, EthercatPort, FramePlan, LinkState, MasterConfig,
    RedundantPath::{Backup, Primary},
    RedundantPort, RxPoll, fixed_address,
};
use esop_ethercat_sim::{Fault, SimError, VirtualBus, fixtures};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

fn frame(command: Command, address: u32, value: u16) -> Vec<u8> {
    let mut data = [0; MTU];
    let mut builder = FrameBuilder::new(&mut data, [0xff; 6], [2, 0, 0, 0, 0, 1]).unwrap();
    builder
        .push(command, 7, address, &value.to_le_bytes())
        .unwrap();
    let length = builder.finish().unwrap();
    data[..length].to_vec()
}

// Test fixture for two mutually exclusive paths into the SAME chain. The ESC
// executes the write before returning a response to that path's private queue.
struct Path {
    chain: Rc<RefCell<VirtualBus<3>>>,
    link: LinkState,
    replies: VecDeque<Vec<u8>>,
}

impl EthercatPort for Path {
    type Error = SimError;
    fn link_state(&self) -> LinkState {
        self.link
    }
    fn now_ns(&self) -> u64 {
        self.chain.borrow().now_ns()
    }
    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        assert_eq!(self.link, LinkState::Up);
        let mut bus = self.chain.borrow_mut();
        bus.tx_submit(frame)?;
        let mut reply = [0; MTU];
        while let RxPoll::Frame(n) = bus.rx_poll(&mut reply)? {
            self.replies.push_back(reply[..n].to_vec());
        }
        Ok(())
    }
    fn rx_poll(&mut self, dst: &mut [u8; MTU]) -> Result<RxPoll, Self::Error> {
        if let Some(reply) = self.replies.pop_front() {
            dst[..reply.len()].copy_from_slice(&reply);
            Ok(RxPoll::Frame(reply.len()))
        } else {
            Ok(RxPoll::Empty)
        }
    }
}

#[test]
fn cable_loss_after_processed_write_preserves_esc_state_without_retransmission() {
    let chain = Rc::new(RefCell::new(
        VirtualBus::<3>::new(fixtures::dual_axis_io()).unwrap(),
    ));
    let path = || Path {
        chain: chain.clone(),
        link: LinkState::Up,
        replies: VecDeque::new(),
    };
    let mut pair = RedundantPort::<_, 4>::new(path(), path(), 100).unwrap();
    let write = frame(Command::Apwr, fixed_address(0, 0x10), 0x1001);
    pair.tx_submit(&write).unwrap();
    assert_eq!(chain.borrow().slave(0).unwrap().station_address, 0x1001);
    pair.ports_mut().0.link = LinkState::Down;
    pair.refresh_links();
    assert_eq!(pair.snapshot().active, Some(Backup));
    assert_eq!(pair.snapshot().invalidated, 1);
    assert_eq!(chain.borrow().statistics().transmitted, 1);

    let read = frame(Command::Fprd, fixed_address(0x1001, 0x10), 0);
    pair.tx_submit(&read).unwrap();
    pair.ports_mut().0.link = LinkState::Up;
    pair.refresh_links();
    assert_eq!(pair.snapshot().active, Some(Backup));
    let mut bytes = [0; MTU];
    let RxPoll::Frame(n) = pair.rx_poll(&mut bytes).unwrap() else {
        panic!("missing backup reply")
    };
    let reply = FrameView::parse(&bytes[..n]).unwrap();
    let datagram = reply.datagrams().next().unwrap().unwrap();
    assert_eq!(datagram.header.command, Command::Fprd);
    assert_eq!(datagram.working_counter, 1);
    assert_eq!(datagram.payload, 0x1001u16.to_le_bytes());
    assert_eq!(chain.borrow().statistics().transmitted, 2);
    assert_eq!(pair.snapshot().rejected, 1);
    pair.recover(Primary).unwrap();
    assert_eq!(pair.snapshot().active, Some(Primary));
}

#[test]
fn delayed_duplicate_or_expired_response_never_completes_a_reused_index() {
    let bus = || VirtualBus::<1>::new([fixtures::io()]).unwrap();
    let mut pair = RedundantPort::<_, 2>::new(bus(), bus(), 100).unwrap();
    let request = frame(Command::Brd, fixed_address(0, 0x10), 0);
    pair.ports_mut()
        .0
        .inject(Fault::DelayNextResponse(200))
        .unwrap();
    pair.tx_submit(&request).unwrap();
    pair.ports_mut().0.advance_to(200).unwrap();
    pair.ports_mut()
        .0
        .inject(Fault::DuplicateNextResponse)
        .unwrap();
    pair.tx_submit(&request).unwrap();
    let mut bytes = [0; MTU];
    assert_eq!(
        pair.rx_poll(&mut bytes).unwrap(),
        RxPoll::Frame(request.len())
    );
    assert_eq!(pair.snapshot().expired, 1);
    assert_eq!(pair.snapshot().rejected, 1);
    // Leave the duplicate queued while issuing an identical third request.
    pair.ports_mut().0.inject(Fault::DropNextResponse).unwrap();
    pair.tx_submit(&request).unwrap();
    assert_eq!(pair.rx_poll(&mut bytes).unwrap(), RxPoll::Empty);
    assert_eq!(pair.snapshot().pending, 1);
    assert_eq!(pair.snapshot().rejected, 2);
    pair.ports_mut().0.advance_to(300).unwrap();
    pair.refresh_links();
    assert_eq!(pair.snapshot().expired, 2);
    assert_eq!(pair.snapshot().pending, 0);
    assert_eq!(pair.snapshot().active, Some(Primary));
}

#[test]
fn master_still_validates_transit_and_wkc_before_and_after_failover() {
    let bus = || VirtualBus::<3>::new(fixtures::dual_axis_io()).unwrap();
    let mut pair = RedundantPort::<_, 2>::new(bus(), bus(), 100).unwrap();
    let config = MasterConfig::new([0xff; 6], [2, 0, 0, 0, 0, 1]);
    let mut master = EthercatMaster::<2, MTU>::new_with_bus_transit_count(config, 3);
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: Command::Brd,
        index: 255,
        address: fixed_address(0, 0x110),
        payload_offset: 0,
        payload_len: 2,
        expected_wkc: 3,
    })
    .unwrap();
    for generation in 1..=3 {
        if generation == 2 {
            pair.ports_mut().0.inject(Fault::Link(false)).unwrap();
            pair.refresh_links();
            pair.ports_mut()
                .1
                .inject(Fault::WorkingCounterNextResponse {
                    datagram: 0,
                    value: 2,
                })
                .unwrap();
        }
        let handle = master.acquire_frame(generation, 100).unwrap();
        master
            .build_and_arm_frame_from_plan(handle, &plan, &[0; 2])
            .unwrap();
        master.submit_frame(&mut pair, handle).unwrap();
        let rx = master
            .cycle_receive(&mut pair, &mut [0; MTU], generation)
            .unwrap();
        assert_eq!(rx.received_frames, 1);
        assert_eq!(rx.corrupt_frames, 0);
        assert_eq!(rx.wkc_mismatches, usize::from(generation == 2));
    }
    assert_eq!(pair.snapshot().failovers, 1);
    assert_eq!(pair.ports_mut().0.statistics().transmitted, 1);
    assert_eq!(pair.ports_mut().1.statistics().transmitted, 2);
}
