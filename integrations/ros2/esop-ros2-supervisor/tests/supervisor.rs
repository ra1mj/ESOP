#![cfg(unix)]

use esop_command_gateway::IngressError;
use esop_ipc::{
    UnixDatagramEndpoint,
    payloads::{CommandFrameIdentity, RobotId, encode_command_frame},
};
use esop_procbuf::{ProcBuf, QualityFact, StatePage};
use esop_proto::{
    Message,
    v1::{JointTarget, LifecycleState, MotionCommand, RobotState},
};
use esop_ros2_supervisor::{AxisLimit, CommandPolicy, Error, Supervisor};
use std::sync::atomic::{AtomicUsize, Ordering};

type Buffer = ProcBuf<1, 0, 1, 64>;

fn setup(enabled: bool) -> (Buffer, Supervisor<1>, UnixDatagramEndpoint) {
    static INDEX: AtomicUsize = AtomicUsize::new(0);
    let id = INDEX.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("esop-ros-{}-{id}", std::process::id()));
    let local = base.with_extension("esop");
    let remote = base.with_extension("ros");
    let buffer = Buffer::new(0xe501, 101);
    let policy = CommandPolicy {
        source_id: 1,
        authority: 1,
        policy_version: 1,
        max_ttl_ns: 100,
        limits: [AxisLimit {
            min_position: -1.0,
            max_position: 1.0,
            max_step: 0.02,
            max_velocity: 10.0,
            max_torque: 100.0,
        }],
    };
    let supervisor = Supervisor::bind(
        &local,
        &remote,
        "esop",
        17,
        &buffer,
        enabled.then_some(policy),
    )
    .unwrap();
    let peer = UnixDatagramEndpoint::bind(&remote, &local).unwrap();
    (buffer, supervisor, peer)
}

fn state(time: u64) -> StatePage<1, 0, 1> {
    let mut page = StatePage::new(101);
    page.sequence = time;
    page.monotonic_time_ns = time;
    page.quality.sequence = time;
    page.quality.cyclic.known_mask = QualityFact::ALL_MASK;
    page.quality.cyclic.good_mask = QualityFact::ALL_MASK;
    page.quality.domains[0].valid = 1;
    page.quality.domains[0].complete = 1;
    page.quality.domains[0].expected_wkc = 1;
    page.quality.domains[0].actual_wkc = 1;
    page.quality.link_up = 1;
    page.quality.dc_locked = 1;
    page.quality.al_state = 8;
    page.lifecycle.state = 2;
    page.lifecycle.motion_permit = 1;
    page.lifecycle.permit_epoch = 7;
    page.lifecycle.permit_expires_at_ns = 1000;
    page.lifecycle.required_gate_mask = 1;
    page.lifecycle.valid_gate_mask = 1;
    page.lifecycle.qualified_gate_mask = 1;
    page.lifecycle.ready_gate_mask = 1;
    page.axes[0].quality = 0xff;
    page.axes[0].actual_mode = 8;
    page.axes[0].position = 0.1;
    page
}

fn cmd() -> MotionCommand {
    MotionCommand {
        robot_id: "esop".into(),
        schema_version: 1,
        boot_id: 101,
        source_id: 1,
        permit_epoch: 7,
        sequence: 41,
        deadline_ns: 150,
        policy_version: 1,
        authority: 1,
        requested_mode: 8,
        axis_mask: 1,
        joints: vec![JointTarget {
            position: 0.11,
            max_velocity: 10.,
            max_torque: 100.,
            ..Default::default()
        }],
    }
}

fn send(buf: &Buffer, peer: &UnixDatagramEndpoint, command: MotionCommand, sent: u64) {
    let id = CommandFrameIdentity::for_procbuf(RobotId::new("esop").unwrap(), buf).unwrap();
    peer.send(&encode_command_frame(id, &command, sent).unwrap())
        .unwrap();
}

#[test]
fn unix_state_to_authorized_procbuf_and_no_replay() {
    let (buffer, mut supervisor, peer) = setup(true);
    assert_eq!(buffer.header().layout_hash, 0x09a8ab13ca90c1ee);
    assert!(!supervisor.send_state(&buffer).unwrap());
    assert_eq!(supervisor.poll_command(&buffer, 100).unwrap(), None);
    buffer.publish_state(state(100)).unwrap();
    assert!(supervisor.send_state(&buffer).unwrap());
    let frame = peer.receive().unwrap();
    assert_eq!(frame.header().source_id, 17);
    let projected = RobotState::decode(frame.payload()).unwrap();
    assert_eq!(
        projected.lifecycle.unwrap().state,
        LifecycleState::Active as i32
    );
    assert_eq!(projected.joints[0].position, 0.1);
    send(&buffer, &peer, cmd(), 101);
    assert_eq!(supervisor.poll_command(&buffer, 102).unwrap(), Some(41));
    let mut floor = 0;
    let page = buffer.read_command(102, &mut floor).unwrap().command;
    assert_eq!(page.source_id, 1);
    assert_eq!(page.axes[0].position, 0.11);
    assert_eq!(page.permit_epoch, 7);
    assert_eq!(page.deadline_ns, 150);
    send(&buffer, &peer, cmd(), 101);
    assert!(matches!(
        supervisor.poll_command(&buffer, 103),
        Err(Error::Ingress(IngressError::SequenceReplayed))
    ));
    assert!(buffer.read_command(103, &mut floor).is_err());
}

#[test]
fn reject_stale_untrusted_or_out_of_policy_without_consuming_floor() {
    let (buffer, mut supervisor, peer) = setup(true);
    buffer.publish_state(state(100)).unwrap();
    supervisor.send_state(&buffer).unwrap();
    for (i, sent) in [
        101, 101, 101, 101, 101, 101, 101, 101, 99, 104, 101, 101, 101,
    ]
    .into_iter()
    .enumerate()
    {
        let mut command = cmd();
        match i {
            0 => command.source_id = 55,
            1 => command.permit_epoch = 8,
            2 => command.authority = 2,
            3 => command.deadline_ns = 102,
            4 => command.deadline_ns = 202,
            5 => command.requested_mode = 9,
            6 => command.joints[0].position = 0.21,
            7 => command.joints[0].max_velocity = 11.,
            8 | 9 => {}
            10 => command.joints[0].torque = 1.,
            11 => command.joints[0].max_torque = 101.,
            _ => command.joints[0].position = f64::NAN,
        }
        send(&buffer, &peer, command, sent);
        assert!(supervisor.poll_command(&buffer, 102).is_err(), "case {i}");
        assert!(buffer.read_command(102, &mut 0).is_err());
    }
    send(&buffer, &peer, cmd(), 101);
    assert_eq!(supervisor.poll_command(&buffer, 102).unwrap(), Some(41));
}

#[test]
fn readonly_fault_and_old_queue_after_recovery_cannot_write() {
    let (buffer, mut supervisor, peer) = setup(false);
    buffer.publish_state(state(100)).unwrap();
    supervisor.send_state(&buffer).unwrap();
    send(&buffer, &peer, cmd(), 101);
    assert!(matches!(
        supervisor.poll_command(&buffer, 102),
        Err(Error::ReadOnly)
    ));
    assert!(buffer.read_command(102, &mut 0).is_err());

    let (buffer, mut supervisor, peer) = setup(true);
    for t in 100..106 {
        let mut page = state(t);
        match t {
            101 => page.lifecycle.motion_permit = 0,
            102 => page.quality.cyclic.good_mask &= !QualityFact::Wkc.bit(),
            103 => page.lifecycle.latched_fault_code = 1,
            104 => page.quality.domains[0].actual_wkc = 0,
            _ => {}
        }
        buffer.publish_state(page).unwrap();
        supervisor.send_state(&buffer).unwrap();
        peer.receive().unwrap();
        if t == 100 {
            continue;
        }
        send(&buffer, &peer, cmd(), 101);
        assert!(supervisor.poll_command(&buffer, 105).is_err());
        assert!(buffer.read_command(105, &mut 0).is_err());
    }
    send(&buffer, &peer, cmd(), 105);
    assert_eq!(supervisor.poll_command(&buffer, 106).unwrap(), Some(41));
}
