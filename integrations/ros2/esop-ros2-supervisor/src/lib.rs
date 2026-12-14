//! Nonblocking, hosted ROS adapter. Owns the single State reader and Command
//! writer. Invoke outside the activated cycle, on the host monotonic timeline.
//! No code in this crate enables a drive or grants an initial motion permit.
#![cfg(unix)]
#![forbid(unsafe_code)]

use esop_command_gateway::{CommandIngress, IngressError, IngressPolicy};
use esop_ipc::{
    EndpointError, UnixDatagramEndpoint,
    payloads::{
        CommandFrameIdentity, CommandPublicationError, ProcBufCommandFrameError, ProcBufProjector,
        ProjectionError, RobotId, prepare_procbuf_command_frame,
    },
};
use esop_procbuf::{JointStateQuality, ProcBuf, QualityFact};
use esop_proto::{
    Message,
    v1::{LifecycleState, MotionCommand, RobotState},
};
use std::{fmt, path::Path};

#[derive(Clone, Copy, Debug)]
pub struct AxisLimit {
    pub min_position: f64,
    pub max_position: f64,
    pub max_velocity: f64,
    pub max_torque: f64,
    /// Maximum absolute CSP position error relative to the latest feedback.
    pub max_step: f64,
}

impl AxisLimit {
    fn valid(self) -> bool {
        self.min_position.is_finite()
            && self.max_position.is_finite()
            && self.min_position < self.max_position
            && [self.max_velocity, self.max_torque, self.max_step]
                .into_iter()
                .all(|value| value.is_finite() && value > 0.0)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CommandPolicy<const A: usize> {
    pub source_id: u64,
    pub policy_version: u32,
    pub authority: u8,
    pub max_ttl_ns: u64,
    pub limits: [AxisLimit; A],
}

#[derive(Debug)]
pub enum Error {
    Configuration,
    Identity,
    Transport(EndpointError),
    Projection(ProjectionError),
    ReadOnly,
    NoActivePermit,
    Time,
    InvalidTarget,
    Limit(usize),
    Frame(ProcBufCommandFrameError),
    Ingress(IngressError),
    Publication(CommandPublicationError),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

struct Window<const A: usize> {
    since: u64,
    time: u64,
    epoch: u64,
    transition: u64,
    expires: u64,
    positions: [f64; A],
}

impl<const A: usize> Window<A> {
    fn from_state(state: &RobotState, previous: Option<&Self>, ttl: u64) -> Option<Self> {
        let life = state.lifecycle.as_ref()?;
        let op = state.operational.as_ref()?;
        let time = state.monotonic_time_ns;
        let required = JointStateQuality::CURRENT_INPUT
            | JointStateQuality::POSITION_VALID
            | JointStateQuality::OPERATION_ENABLED
            | JointStateQuality::MODE_CONFIRMED
            | JointStateQuality::FAULT_FREE;
        if life.state != LifecycleState::Active as i32
            || !life.motion_permit_current
            || life.permit_epoch == 0
            || life.permit_expires_at_ns <= time
            || life.first_blocking_code != 0
            || life.latched_fault_code != 0
            || life.required_gate_mask == 0
            || (life.ready_gate_mask
                & life.qualified_gate_mask
                & life.valid_gate_mask
                & life.required_gate_mask)
                != life.required_gate_mask
            || !op.link_up
            || !op.dc_locked
            || op.domains.is_empty()
            || op.domains.iter().enumerate().any(|(i, d)| {
                d.domain as usize != i
                    || !d.valid
                    || !d.complete
                    || d.expected_wkc == 0
                    || d.actual_wkc != d.expected_wkc
                    || d.consecutive_wkc_mismatches != 0
            })
            || op.fault_bitmap != 0
            || !matches!(op.al_state, 0 | 8)
            || state.joints.len() != A
            || state.joints.iter().enumerate().any(|(i, j)| {
                j.axis as usize != i
                    || j.quality & u32::from(required) != u32::from(required)
                    || j.actual_mode != 8
                    || j.drive_error_code != 0
                    || !j.position.is_finite()
            })
        {
            return None;
        }
        let since = previous
            .filter(|p| {
                p.epoch == life.permit_epoch
                    && p.transition == life.transition_sequence
                    && p.expires > time
                    && time.checked_sub(p.time).is_some_and(|age| age < ttl)
            })
            .map_or(time, |p| p.since);
        Some(Self {
            since,
            time,
            epoch: life.permit_epoch,
            transition: life.transition_sequence,
            expires: life.permit_expires_at_ns,
            positions: core::array::from_fn(|i| state.joints[i].position),
        })
    }
}

pub struct Supervisor<const A: usize> {
    endpoint: UnixDatagramEndpoint,
    projector: ProcBufProjector,
    robot: RobotId,
    identity: CommandFrameIdentity,
    state_source_id: u64,
    policy: Option<CommandPolicy<A>>,
    ingress: CommandIngress,
    window: Option<Window<A>>,
}

impl<const A: usize> Supervisor<A> {
    /// Bind exact local and peer socket paths. None means read-only.
    pub fn bind<const I: usize, const D: usize, const E: usize>(
        local: &Path,
        peer: &Path,
        robot_id: &str,
        state_source_id: u64,
        buffer: &ProcBuf<A, I, D, E>,
        commands: Option<CommandPolicy<A>>,
    ) -> Result<Self, Error> {
        if state_source_id == 0 || local == peer || !local.is_absolute() || !peer.is_absolute() {
            return Err(Error::Configuration);
        }
        let robot = RobotId::new(robot_id).map_err(|_| Error::Identity)?;
        let header = buffer.header();
        let identity =
            CommandFrameIdentity::for_procbuf(robot, buffer).map_err(|_| Error::Identity)?;
        let mut ingress = IngressPolicy::conservative(0, 0);
        if let Some(c) = commands {
            if !(1..=32).contains(&A)
                || c.source_id == 0
                || c.authority == 0
                || c.policy_version == 0
                || c.max_ttl_ns == 0
                || !c.limits.iter().all(|v| v.valid())
            {
                return Err(Error::Configuration);
            }
            ingress = IngressPolicy::conservative(c.source_id, u32::MAX >> (32 - A));
            ingress.minimum_authority = c.authority;
            ingress.permit_policy_version = c.policy_version;
            ingress.max_ttl_ns = c.max_ttl_ns;
        }
        Ok(Self {
            endpoint: UnixDatagramEndpoint::bind(local, peer).map_err(Error::Transport)?,
            projector: ProcBufProjector::new(robot, header.robot_id, header.boot_id),
            robot,
            identity,
            state_source_id,
            policy: commands,
            ingress: CommandIngress::new(header.boot_id, ingress),
            window: None,
        })
    }

    /// Consume one fresh State page. A missing or congested peer drops this
    /// sample. The endpoint never queues a state for retransmission.
    pub fn send_state<const I: usize, const D: usize, const E: usize>(
        &mut self,
        buffer: &ProcBuf<A, I, D, E>,
    ) -> Result<bool, Error> {
        let previous = self.window.take();
        if CommandFrameIdentity::for_procbuf(self.robot, buffer).ok() != Some(self.identity) {
            return Err(Error::Identity);
        }
        let Some(frame) = self
            .projector
            .read_state_frame(buffer, self.state_source_id)
            .map_err(Error::Projection)?
        else {
            return Ok(false);
        };
        let known = u64::from(QualityFact::ALL_MASK);
        if let Some(policy) = &self.policy
            && frame.header().quality_bits == (known | known << 16)
        {
            let state = RobotState::decode(frame.payload()).map_err(|_| Error::Identity)?;
            self.window = Window::from_state(&state, previous.as_ref(), policy.max_ttl_ns);
        }
        match self.endpoint.send(&frame) {
            Ok(_) => Ok(true),
            Err(EndpointError::WouldBlock) => Ok(false),
            // Darwin reports a full peer queue as ENOBUFS.
            Err(EndpointError::Io(e)) if e.raw_os_error() == Some(libc::ENOBUFS) => Ok(false),
            Err(EndpointError::PeerUnavailable) => {
                self.window = None;
                Ok(false)
            }
            Err(e) => {
                self.window = None;
                Err(Error::Transport(e))
            }
        }
    }

    /// Admit at most one fresh full-axis CSP setpoint. On success the RT owner
    /// still reads the Command page and rechecks its permit, time and limits.
    pub fn poll_command<const I: usize, const D: usize, const E: usize>(
        &mut self,
        buffer: &ProcBuf<A, I, D, E>,
        now_ns: u64,
    ) -> Result<Option<u64>, Error> {
        let frame = match self.endpoint.receive() {
            Ok(frame) => frame,
            Err(EndpointError::WouldBlock) => return Ok(None),
            Err(e) => return Err(Error::Transport(e)),
        };
        let policy = self.policy.as_ref().ok_or(Error::ReadOnly)?;
        if CommandFrameIdentity::for_procbuf(self.robot, buffer).ok() != Some(self.identity) {
            return Err(Error::Identity);
        }
        let prepared =
            prepare_procbuf_command_frame::<A, I>(self.identity, &frame, Some(policy.source_id))
                .map_err(Error::Frame)?;
        let command = prepared.policy_command();
        let window = self.window.as_ref().ok_or(Error::NoActivePermit)?;
        let sent = frame.header().monotonic_time_ns;
        if command.permit_epoch != window.epoch
            || command.authority != policy.authority
            || command.deadline_ns > window.expires
        {
            return Err(Error::NoActivePermit);
        }
        if sent < window.since
            || sent > now_ns
            || command.deadline_ns <= now_ns
            || command.deadline_ns - sent > policy.max_ttl_ns
            || !now_ns
                .checked_sub(window.time)
                .is_some_and(|age| age < policy.max_ttl_ns)
        {
            return Err(Error::Time);
        }
        let message = MotionCommand::decode(frame.payload()).map_err(|_| Error::InvalidTarget)?;
        if message.requested_mode != 8
            || message.joints.len() != A
            || frame.header().quality_bits != 0
        {
            return Err(Error::InvalidTarget);
        }
        // The strict IPC decoder established unique, complete in-range indices.
        for joint in &message.joints {
            let i = joint.axis as usize;
            let limit = policy.limits[i];
            if !(limit.min_position..=limit.max_position).contains(&joint.position)
                || (joint.position - window.positions[i]).abs() > limit.max_step
                || joint.velocity != 0.0
                || joint.torque != 0.0
                || joint.max_velocity <= 0.0
                || joint.max_velocity > limit.max_velocity
                || joint.max_torque <= 0.0
                || joint.max_torque > limit.max_torque
            {
                return Err(Error::Limit(i));
            }
        }
        let admitted = prepared
            .admit(&mut self.ingress, now_ns)
            .map_err(Error::Ingress)?;
        admitted.publish(buffer).map_err(Error::Publication)?;
        Ok(Some(command.sequence))
    }
}
