//! Hosted, simulation-only ROS command consumer. The bridge cannot grant or
//! renew a lifecycle permit. Its shorter deadlines apply to setpoints only.
use esop_lifecycle_guard::{LifecycleGuard, LifecycleState, MotionPermit};
use esop_master_runtime::CycleInputs;
use esop_procbuf::{CommandPage, ControlMode};
use esop_product_config::ProductAxisConfig;
use esop_profile_cia402::{Cia402Target, OperatingMode};
use esop_ros2_supervisor::{AxisLimit, CommandPolicy};

pub fn policy<const A: usize>(
    axes: &[ProductAxisConfig; A],
    policy_version: u32,
) -> CommandPolicy<A> {
    CommandPolicy {
        source_id: 1,
        policy_version,
        authority: 1,
        max_ttl_ns: 100_000_000,
        limits: axes.map(|axis| {
            let p = axis.policy;
            AxisLimit {
                min_position: p.min_position_radians,
                max_position: p.max_position_radians,
                max_velocity: p.max_velocity_radians_per_second,
                max_torque: p.max_torque_newton_metres,
                max_step: p.max_position_step_radians,
            }
        }),
    }
}

pub struct Targets<const A: usize> {
    // Both supported simulator products start at raw position zero.
    position: [i32; A],
    desired: [i32; A],
    step: [i32; A],
    permit: Option<MotionPermit>,
    valid_until: u64,
}

impl<const A: usize> Targets<A> {
    pub fn new() -> Self {
        Self {
            position: [0; A],
            desired: [0; A],
            step: [0; A],
            permit: None,
            valid_until: 0,
        }
    }

    pub fn accept<const IO: usize>(
        &mut self,
        page: &CommandPage<A, IO>,
        guard: &LifecycleGuard,
        axes: &[ProductAxisConfig; A],
        now: u64,
        period: u64,
    ) -> Result<(), &'static str> {
        let permit = guard.permit().ok_or("no active permit")?;
        if guard.state() != LifecycleState::Active
            || !page.is_well_formed()
            || page.motion_enable_request != 1
            || page.requested_mode != ControlMode::Csp
            || page.permit_epoch != permit.permit_epoch
            || page.boot_id != permit.boot_id
            || page.authority != permit.authority
            || page.source_id != permit.source_id
            || page.policy_version != permit.policy_version
            || page.axis_mask != permit.axis_mask
            || page.deadline_ns > permit.expires_at_ns
            || page.deadline_ns <= now
            || page.permit_expires_at_ns != page.deadline_ns
        {
            return Err("setpoint is outside the active permit");
        }
        let mut desired = [0; A];
        let mut step = [0; A];
        for (i, axis) in axes.iter().enumerate() {
            let cmd = page.axes[i];
            let p = axis.policy;
            let raw =
                (cmd.position * p.position_units_per_radian + f64::from(p.position_offset)).round();
            let speed_step = cmd.max_velocity * period as f64 / 1e9;
            let increment = (speed_step.min(p.max_position_step_radians)
                * p.position_units_per_radian.abs())
            .floor();
            if axis.mode != OperatingMode::Csp
                || !(p.min_position_radians..=p.max_position_radians).contains(&cmd.position)
                || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&raw)
                || cmd.max_velocity > p.max_velocity_radians_per_second
                || cmd.max_torque > p.max_torque_newton_metres
                || !(1.0..=f64::from(i32::MAX)).contains(&increment)
            {
                return Err("invalid CSP scale, position or step limit");
            }
            desired[i] = raw as i32;
            step[i] = increment as i32;
        }
        self.desired = desired;
        self.step = step;
        self.permit = Some(permit);
        self.valid_until = page.deadline_ns;
        Ok(())
    }

    pub fn next(&mut self, guard: &LifecycleGuard, now: u64) -> CycleInputs<A> {
        if let Some(permit) = self.permit
            && (guard.state() != LifecycleState::Active
                || guard.permit() != Some(permit)
                || now >= self.valid_until)
        {
            return CycleInputs::inhibited();
        }
        let targets = core::array::from_fn(|i| {
            self.position[i] = self.desired[i].clamp(
                self.position[i].saturating_sub(self.step[i]),
                self.position[i].saturating_add(self.step[i]),
            );
            Some(Cia402Target::Position(self.position[i]))
        });
        CycleInputs::nominal(targets, true)
    }
}
