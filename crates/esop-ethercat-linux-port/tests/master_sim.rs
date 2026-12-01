use esop_ethercat_core::wire::{Command, MAX_ETHERNET_FRAME_LEN};
use esop_ethercat_core::{
    DatagramPlan, DmaDescriptorRing, DmaOwner, EthercatMaster, FramePlan, MasterConfig,
    NoopDmaCache, RxSlotState,
};
#[path = "support/sim.rs"]
mod sim;

use esop_lifecycle_guard::{
    AxisDirective, AxisStopPolicy, GateId, GuardPolicy, LifecycleError, LifecycleGuard,
    LifecycleState, MotionPermit, StopAction,
    cia402::{step_axis_bank, stop_feedback_from_cia402},
};
use esop_profile_cia402::{
    CONTROLWORD_DISABLE_VOLTAGE, CONTROLWORD_ENABLE_OPERATION, CONTROLWORD_QUICK_STOP,
    Cia402AxisBank, Cia402MotionGate, Cia402PdoCommand, Cia402PdoField, Cia402PdoMap, Cia402Target,
    DriveRequest, OperatingMode,
};
use sim::{Cia402DriveSimulator, SimulatedPort};

#[test]
fn public_simulator_runs_a_preplanned_multi_datagram_cycle() {
    let mut master = EthercatMaster::<2, MAX_ETHERNET_FRAME_LEN>::new(MasterConfig::new(
        [0xFF; 6],
        [1, 2, 3, 4, 5, 6],
    ));
    let mut plan = FramePlan::<2>::new();
    plan.push(DatagramPlan {
        command: Command::Lrw,
        index: 10,
        address: 0x1000,
        payload_offset: 0,
        payload_len: 2,
        expected_wkc: 1,
    })
    .unwrap();
    plan.push(DatagramPlan {
        command: Command::Fprd,
        index: 11,
        address: 0x2000,
        payload_offset: 2,
        payload_len: 2,
        expected_wkc: 1,
    })
    .unwrap();

    let frame = master.acquire_frame(9, 100_000).unwrap();
    master
        .build_and_arm_frame_from_plan(frame, &plan, &[0x10, 0x11, 0x20, 0x21])
        .unwrap();
    assert_eq!(master.rx_entry(10).state, RxSlotState::Armed);
    assert_eq!(master.rx_entry(11).state, RxSlotState::Armed);

    let mut port = SimulatedPort::new(1);
    master.submit_frame(&mut port, frame).unwrap();
    let mut scratch = [0u8; MAX_ETHERNET_FRAME_LEN];
    let report = master.cycle_receive(&mut port, &mut scratch, 9).unwrap();

    assert_eq!(report.received_frames, 1);
    assert_eq!(report.parsed_datagrams, 2);
    assert_eq!(report.wkc_mismatches, 0);
    assert_eq!(master.rx_entry(10).state, RxSlotState::Empty);
    assert_eq!(master.rx_entry(11).state, RxSlotState::Empty);
    assert_eq!(port.tx_frames(), 1);
    assert_eq!(port.rx_frames(), 1);
}

#[test]
fn public_simulator_runs_the_dma_tx_hot_path() {
    let mut master = EthercatMaster::<2, MAX_ETHERNET_FRAME_LEN>::new(MasterConfig::new(
        [0xFF; 6],
        [1, 2, 3, 4, 5, 6],
    ));
    let mut plan = FramePlan::<1>::new();
    plan.push(DatagramPlan {
        command: Command::Lrw,
        index: 30,
        address: 0x3000,
        payload_offset: 0,
        payload_len: 3,
        expected_wkc: 1,
    })
    .unwrap();
    let mut ring = DmaDescriptorRing::<1, 0, MAX_ETHERNET_FRAME_LEN>::new();
    let (handle, length) = master
        .build_and_arm_dma_frame_from_plan(&mut ring, &plan, &[0x31, 0x32, 0x33], 9, 100_000)
        .unwrap();
    let mut port = SimulatedPort::new(1);
    let mut cache = NoopDmaCache;
    master
        .submit_dma_frame(&mut port, &mut ring, handle, length, &mut cache)
        .unwrap();
    assert_eq!(ring.tx_owner(handle), Ok(DmaOwner::DmaOwned));

    let mut scratch = [0u8; MAX_ETHERNET_FRAME_LEN];
    let report = master.cycle_receive(&mut port, &mut scratch, 9).unwrap();
    assert_eq!(report.received_frames, 1);
    assert_eq!(report.parsed_datagrams, 1);
    assert_eq!(master.rx_entry(30).state, RxSlotState::Empty);

    ring.tx_complete(handle, &mut cache).unwrap();
    ring.tx_reclaim(handle).unwrap();
    assert_eq!(ring.tx_owner(handle), Ok(DmaOwner::Free));
}

#[test]
fn cia402_drive_simulator_closes_the_cyclic_feedback_loop() {
    let map = Cia402PdoMap::new()
        .with_entry(
            Cia402PdoField::Controlword,
            entry(Cia402PdoField::Controlword, 0),
        )
        .with_entry(
            Cia402PdoField::ModeOfOperation,
            entry(Cia402PdoField::ModeOfOperation, 16),
        )
        .with_entry(
            Cia402PdoField::TargetPosition,
            entry(Cia402PdoField::TargetPosition, 24),
        )
        .with_entry(
            Cia402PdoField::Statusword,
            entry(Cia402PdoField::Statusword, 128),
        )
        .with_entry(
            Cia402PdoField::ModeDisplay,
            entry(Cia402PdoField::ModeDisplay, 144),
        )
        .with_entry(
            Cia402PdoField::ErrorCode,
            entry(Cia402PdoField::ErrorCode, 152),
        )
        .with_entry(
            Cia402PdoField::ActualPosition,
            entry(Cia402PdoField::ActualPosition, 168),
        );
    let mut drive = Cia402DriveSimulator::new(map);
    let inputs = drive
        .step(
            Cia402PdoCommand {
                controlword: CONTROLWORD_ENABLE_OPERATION,
                mode: OperatingMode::Csp,
                target: Cia402Target::Position(42),
            },
            Cia402MotionGate {
                lifecycle_permit: true,
                mode_confirmed: true,
                operation_enabled: true,
                setpoint_valid: true,
            },
        )
        .unwrap();
    assert_eq!(inputs.actual_position, Some(42));
    assert_eq!(inputs.actual_mode, OperatingMode::Csp);
    assert_eq!(inputs.statusword, 0x0027);
    assert_eq!(drive.process_image().len(), 64);
    assert_eq!(drive.read_inputs(OperatingMode::Csp).unwrap(), inputs);
    drive.set_error_code(0x2310);
    drive.set_statusword(0x0008);
    assert_eq!(
        drive.step(
            Cia402PdoCommand {
                controlword: CONTROLWORD_ENABLE_OPERATION,
                mode: OperatingMode::Csp,
                target: Cia402Target::Position(43),
            },
            Cia402MotionGate {
                lifecycle_permit: true,
                mode_confirmed: true,
                operation_enabled: true,
                setpoint_valid: true,
            },
        ),
        Err(esop_profile_cia402::Cia402PdoError::MotionNotAllowed)
    );
    drive.set_statusword(0x0027);
    let fault = drive
        .step(
            Cia402PdoCommand {
                controlword: CONTROLWORD_ENABLE_OPERATION,
                mode: OperatingMode::Csp,
                target: Cia402Target::Position(43),
            },
            Cia402MotionGate {
                lifecycle_permit: true,
                mode_confirmed: true,
                operation_enabled: true,
                setpoint_valid: true,
            },
        )
        .unwrap();
    assert_eq!(fault.error_code, 0x2310);
    assert_eq!(fault.statusword, 0x0027);
    assert_eq!(drive.statusword(), 0x0027);
    drive.clear_fault();
    assert_eq!(drive.error_code(), 0);
}

#[test]
fn cia402_fault_injection_blocks_cyclic_output() {
    let map = Cia402PdoMap::new()
        .with_entry(
            Cia402PdoField::Controlword,
            entry(Cia402PdoField::Controlword, 0),
        )
        .with_entry(
            Cia402PdoField::ModeOfOperation,
            entry(Cia402PdoField::ModeOfOperation, 16),
        )
        .with_entry(
            Cia402PdoField::TargetPosition,
            entry(Cia402PdoField::TargetPosition, 24),
        )
        .with_entry(
            Cia402PdoField::Statusword,
            entry(Cia402PdoField::Statusword, 128),
        )
        .with_entry(
            Cia402PdoField::ModeDisplay,
            entry(Cia402PdoField::ModeDisplay, 144),
        )
        .with_entry(
            Cia402PdoField::ErrorCode,
            entry(Cia402PdoField::ErrorCode, 152),
        )
        .with_entry(
            Cia402PdoField::ActualPosition,
            entry(Cia402PdoField::ActualPosition, 168),
        );
    let mut drive = Cia402DriveSimulator::new(map);
    drive.set_statusword(0x0008);
    let result = drive.step(
        Cia402PdoCommand {
            controlword: CONTROLWORD_ENABLE_OPERATION,
            mode: OperatingMode::Csp,
            target: Cia402Target::Position(1),
        },
        Cia402MotionGate {
            lifecycle_permit: true,
            mode_confirmed: true,
            operation_enabled: true,
            setpoint_valid: true,
        },
    );
    assert_eq!(
        result,
        Err(esop_profile_cia402::Cia402PdoError::MotionNotAllowed)
    );
}

#[test]
fn lifecycle_guard_denial_cannot_reach_cyclic_output() {
    let map = Cia402PdoMap::new()
        .with_entry(
            Cia402PdoField::Controlword,
            entry(Cia402PdoField::Controlword, 0),
        )
        .with_entry(
            Cia402PdoField::ModeOfOperation,
            entry(Cia402PdoField::ModeOfOperation, 16),
        )
        .with_entry(
            Cia402PdoField::TargetPosition,
            entry(Cia402PdoField::TargetPosition, 24),
        )
        .with_entry(
            Cia402PdoField::Statusword,
            entry(Cia402PdoField::Statusword, 128),
        )
        .with_entry(
            Cia402PdoField::ModeDisplay,
            entry(Cia402PdoField::ModeDisplay, 144),
        )
        .with_entry(
            Cia402PdoField::ErrorCode,
            entry(Cia402PdoField::ErrorCode, 152),
        )
        .with_entry(
            Cia402PdoField::ActualPosition,
            entry(Cia402PdoField::ActualPosition, 168),
        )
        .with_entry(
            Cia402PdoField::ActualVelocity,
            entry(Cia402PdoField::ActualVelocity, 200),
        );
    let mut drive = Cia402DriveSimulator::new(map);
    let mut guard = LifecycleGuard::new(
        GateId::Link.bit(),
        7,
        GuardPolicy {
            allowed_axis_mask: 1,
            ..GuardPolicy::conservative()
        },
    );
    for cycle in 1..=3 {
        guard.update_gate(GateId::Link, true, cycle, 0);
    }
    guard
        .accept_permit(
            MotionPermit {
                boot_id: 7,
                source_id: 1,
                permit_epoch: 1,
                sequence: 1,
                axis_mask: 1,
                expires_at_ns: 100,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            0,
        )
        .unwrap();
    guard
        .request_rearm(
            MotionPermit {
                boot_id: 7,
                source_id: 1,
                permit_epoch: 1,
                sequence: 2,
                axis_mask: 1,
                expires_at_ns: 100,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            3,
            3,
        )
        .unwrap();
    let command = Cia402PdoCommand {
        controlword: CONTROLWORD_ENABLE_OPERATION,
        mode: OperatingMode::Csp,
        target: Cia402Target::Position(42),
    };
    drive
        .step_with_lifecycle(&mut guard, 3, 3, command)
        .unwrap();
    drive.set_actual_velocity(20).unwrap();
    let moving = drive
        .step_with_lifecycle(&mut guard, 4, 101, command)
        .unwrap();
    assert_eq!(guard.state(), LifecycleState::Stopping);
    assert!(guard.permit().is_none());
    assert_eq!(
        guard.acknowledge_stopped(4, stop_feedback_from_cia402(4, 0, moving, 0).unwrap()),
        Err(LifecycleError::InvalidStopFeedback)
    );
    assert_eq!(
        drive
            .map()
            .entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(drive.process_image()),
        Ok(esop_profile_cia402::CONTROLWORD_QUICK_STOP as u64)
    );

    guard.set_maintenance(true, 5);
    drive
        .step_with_lifecycle(&mut guard, 5, 5, command)
        .unwrap();
    assert_eq!(
        drive
            .map()
            .entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(drive.process_image()),
        Ok(esop_profile_cia402::CONTROLWORD_DISABLE_VOLTAGE as u64)
    );
    guard.set_maintenance(false, 6);
    assert_eq!(
        guard.request_rearm(
            MotionPermit {
                boot_id: 7,
                source_id: 1,
                permit_epoch: 2,
                sequence: 1,
                axis_mask: 1,
                expires_at_ns: 200,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            6,
            6,
        ),
        Err(LifecycleError::InvalidState)
    );
    drive
        .step_with_lifecycle(&mut guard, 6, 6, command)
        .unwrap();
    drive.set_statusword(0x0040);
    drive.set_actual_velocity(0).unwrap();
    let stopped = drive
        .step_with_lifecycle(&mut guard, 7, 7, command)
        .unwrap();
    guard
        .acknowledge_stopped(7, stop_feedback_from_cia402(7, 0, stopped, 0).unwrap())
        .unwrap();
    assert_eq!(
        guard.request_rearm(
            MotionPermit {
                boot_id: 7,
                source_id: 1,
                permit_epoch: 4,
                sequence: 1,
                axis_mask: 1,
                expires_at_ns: 200,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            7,
            7,
        ),
        Err(LifecycleError::NotReady)
    );
    drive
        .step_with_lifecycle(&mut guard, 7, 7, command)
        .unwrap();
    assert_eq!(
        drive
            .map()
            .entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(drive.process_image()),
        Ok(esop_profile_cia402::CONTROLWORD_DISABLE_VOLTAGE as u64)
    );
    for cycle in 7..=9 {
        guard.update_gate(GateId::Link, true, cycle, 0);
    }
    guard
        .request_rearm(
            MotionPermit {
                boot_id: 7,
                source_id: 1,
                permit_epoch: 4,
                sequence: 2,
                axis_mask: 1,
                expires_at_ns: 200,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            9,
            9,
        )
        .unwrap();
    drive.set_statusword(0x0027);
    drive
        .step_with_lifecycle(&mut guard, 9, 9, command)
        .unwrap();
    assert_eq!(
        drive
            .map()
            .entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(drive.process_image()),
        Ok(CONTROLWORD_ENABLE_OPERATION as u64)
    );

    guard.latch_fault(0xBEEF, 10);
    assert_eq!(guard.state(), LifecycleState::Stopping);
    assert_eq!(guard.clear_fault(10), Err(LifecycleError::InvalidState));
    drive.set_actual_velocity(20).unwrap();
    let still_moving = drive
        .step_with_lifecycle(&mut guard, 10, 10, command)
        .unwrap();
    assert_eq!(
        drive
            .map()
            .entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(drive.process_image()),
        Ok(esop_profile_cia402::CONTROLWORD_QUICK_STOP as u64)
    );
    assert_eq!(
        guard.acknowledge_stopped(
            11,
            stop_feedback_from_cia402(10, 0, still_moving, 0).unwrap()
        ),
        Err(LifecycleError::InvalidStopFeedback)
    );
    drive.set_statusword(0x0040);
    drive.set_actual_velocity(0).unwrap();
    let stopped = drive
        .step_with_lifecycle(&mut guard, 11, 11, command)
        .unwrap();
    guard
        .acknowledge_stopped(11, stop_feedback_from_cia402(11, 0, stopped, 0).unwrap())
        .unwrap();
    assert_eq!(guard.state(), LifecycleState::FaultLatched);
    assert_eq!(guard.latched_fault_code(), 0xBEEF);
    drive
        .step_with_lifecycle(&mut guard, 12, 12, command)
        .unwrap();
    assert_eq!(
        drive
            .map()
            .entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(drive.process_image()),
        Ok(esop_profile_cia402::CONTROLWORD_DISABLE_VOLTAGE as u64)
    );
}

#[test]
fn per_axis_stop_plan_drives_independent_controlwords_and_maintenance_override() {
    let policy = GuardPolicy {
        enter_good_cycles: 1,
        allowed_axis_mask: 0b11,
        ..GuardPolicy::conservative()
    };
    let permit = MotionPermit {
        boot_id: 7,
        source_id: 1,
        permit_epoch: 1,
        sequence: 1,
        axis_mask: 0b11,
        expires_at_ns: 100,
        authority: 1,
        reserved: [0; 3],
        policy_version: 1,
    };
    let actions = AxisStopPolicy::uniform(StopAction::QuickStop)
        .with_action(1, StopAction::Disable)
        .unwrap();
    let mut guard =
        LifecycleGuard::new_with_axis_stop_policy(GateId::Link.bit(), 7, policy, actions);
    let mut bank = Cia402AxisBank::<3>::new();
    guard.update_gate(GateId::Link, true, 1, 0);
    guard.request_rearm(permit, 1, 1).unwrap();
    {
        let decision = guard.cycle_axes(1, 1);
        let outputs = step_axis_bank(&mut bank, &decision, [0x0027; 3], [DriveRequest::Enable; 3]);
        assert_eq!(outputs[0].controlword, CONTROLWORD_ENABLE_OPERATION);
        assert_eq!(outputs[1].controlword, CONTROLWORD_ENABLE_OPERATION);
        assert_eq!(outputs[2].controlword, CONTROLWORD_DISABLE_VOLTAGE);
    }

    guard.update_gate(GateId::Link, false, 2, 0xCAFE);
    {
        let decision = guard.cycle_axes(2, 2);
        assert_eq!(decision.stopping_axis_mask(), 0b11);
        let outputs = step_axis_bank(&mut bank, &decision, [0x0027; 3], [DriveRequest::Enable; 3]);
        assert_eq!(outputs[0].controlword, CONTROLWORD_QUICK_STOP);
        assert_eq!(outputs[1].controlword, CONTROLWORD_DISABLE_VOLTAGE);
        assert_eq!(outputs[2].controlword, CONTROLWORD_DISABLE_VOLTAGE);
        assert!(outputs.iter().all(|output| !output.motion_allowed));
    }

    guard.set_maintenance(true, 3);
    let decision = guard.cycle_axes(3, 3);
    let outputs = step_axis_bank(&mut bank, &decision, [0x0027; 3], [DriveRequest::Enable; 3]);
    assert!(
        outputs
            .iter()
            .all(|output| output.controlword == CONTROLWORD_DISABLE_VOLTAGE)
    );

    let timeout_policy = GuardPolicy {
        stop_timeout_cycles: 2,
        ..policy
    };
    let mut timed_out =
        LifecycleGuard::new_with_axis_stop_policy(GateId::Link.bit(), 7, timeout_policy, actions);
    timed_out.update_gate(GateId::Link, true, 1, 0);
    timed_out.request_rearm(permit, 1, 1).unwrap();
    timed_out.update_gate(GateId::Link, false, 2, 0xCAFE);
    assert_eq!(timed_out.cycle_axes(2, 2).stopping_axis_mask(), 0b11);
    let decision = timed_out.cycle_axes(4, 4);
    assert_eq!(decision.axis(0), AxisDirective::Inhibit);
    assert_eq!(decision.axis(1), AxisDirective::Inhibit);
    let outputs = step_axis_bank(&mut bank, &decision, [0x0027; 3], [DriveRequest::Enable; 3]);
    assert!(
        outputs
            .iter()
            .all(|output| output.controlword == CONTROLWORD_DISABLE_VOLTAGE)
    );

    let controlled = AxisStopPolicy::uniform(StopAction::Hold)
        .with_action(1, StopAction::RampToZero)
        .unwrap();
    let mut guard =
        LifecycleGuard::new_with_axis_stop_policy(GateId::Link.bit(), 7, policy, controlled);
    guard.update_gate(GateId::Link, true, 1, 0);
    guard.request_rearm(permit, 1, 1).unwrap();
    guard.update_gate(GateId::Link, false, 2, 0xCAFE);
    let decision = guard.cycle_axes(2, 2);
    assert_eq!(decision.axis(0), AxisDirective::Stop(StopAction::Hold));
    assert_eq!(
        decision.axis(1),
        AxisDirective::Stop(StopAction::RampToZero)
    );
    let outputs = step_axis_bank(&mut bank, &decision, [0x0027; 3], [DriveRequest::Enable; 3]);
    assert!(
        outputs
            .iter()
            .all(|output| output.controlword == CONTROLWORD_DISABLE_VOLTAGE)
    );
}

#[test]
fn single_drive_simulator_uses_axis_zero_stop_policy() {
    let map = Cia402PdoMap::new()
        .with_entry(
            Cia402PdoField::Controlword,
            entry(Cia402PdoField::Controlword, 0),
        )
        .with_entry(
            Cia402PdoField::ModeOfOperation,
            entry(Cia402PdoField::ModeOfOperation, 16),
        )
        .with_entry(
            Cia402PdoField::TargetPosition,
            entry(Cia402PdoField::TargetPosition, 24),
        )
        .with_entry(
            Cia402PdoField::Statusword,
            entry(Cia402PdoField::Statusword, 128),
        )
        .with_entry(
            Cia402PdoField::ModeDisplay,
            entry(Cia402PdoField::ModeDisplay, 144),
        )
        .with_entry(
            Cia402PdoField::ErrorCode,
            entry(Cia402PdoField::ErrorCode, 152),
        )
        .with_entry(
            Cia402PdoField::ActualPosition,
            entry(Cia402PdoField::ActualPosition, 168),
        );
    let mut drive = Cia402DriveSimulator::new(map);
    let mut guard = LifecycleGuard::new_with_axis_stop_policy(
        GateId::Link.bit(),
        7,
        GuardPolicy {
            enter_good_cycles: 1,
            allowed_axis_mask: 1,
            ..GuardPolicy::conservative()
        },
        AxisStopPolicy::uniform(StopAction::Disable),
    );
    guard.update_gate(GateId::Link, true, 1, 0);
    guard
        .request_rearm(
            MotionPermit {
                boot_id: 7,
                source_id: 1,
                permit_epoch: 1,
                sequence: 1,
                axis_mask: 1,
                expires_at_ns: 2,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            1,
            1,
        )
        .unwrap();
    let command = Cia402PdoCommand {
        controlword: CONTROLWORD_ENABLE_OPERATION,
        mode: OperatingMode::Csp,
        target: Cia402Target::Position(42),
    };
    drive
        .step_with_lifecycle(&mut guard, 1, 1, command)
        .unwrap();
    drive
        .step_with_lifecycle(&mut guard, 2, 2, command)
        .unwrap();
    assert_eq!(guard.state(), LifecycleState::Stopping);
    assert_eq!(
        map.entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(drive.process_image()),
        Ok(CONTROLWORD_DISABLE_VOLTAGE as u64)
    );

    let mut other_guard = LifecycleGuard::new(
        0,
        7,
        GuardPolicy {
            allowed_axis_mask: 0b10,
            ..GuardPolicy::conservative()
        },
    );
    other_guard
        .request_rearm(
            MotionPermit {
                boot_id: 7,
                source_id: 1,
                permit_epoch: 1,
                sequence: 1,
                axis_mask: 0b10,
                expires_at_ns: 100,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            1,
            1,
        )
        .unwrap();
    let mut other_drive = Cia402DriveSimulator::new(map);
    other_drive
        .step_with_lifecycle(&mut other_guard, 1, 1, command)
        .unwrap();
    assert_eq!(other_guard.state(), LifecycleState::Active);
    assert_eq!(
        map.entry(Cia402PdoField::Controlword)
            .unwrap()
            .read_unsigned(other_drive.process_image()),
        Ok(CONTROLWORD_DISABLE_VOLTAGE as u64)
    );
}

fn entry(field: Cia402PdoField, bit_offset: usize) -> esop_ethercat_core::PdoEntry {
    let (bit_length, signed) = match field {
        Cia402PdoField::Controlword | Cia402PdoField::Statusword | Cia402PdoField::ErrorCode => {
            (16, false)
        }
        Cia402PdoField::ModeOfOperation | Cia402PdoField::ModeDisplay => (8, true),
        _ => (32, true),
    };
    esop_ethercat_core::PdoEntry {
        index: field.object_index(),
        subindex: 0,
        bit_offset,
        bit_length,
        signed,
        direction: field.direction(),
    }
}
