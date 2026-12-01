//! Caller-owned R0-R2 composition built on `esop-master-runtime`.
//! Device simulation remains behind raw frames.
use super::evidence::{CycleTiming, RunEvidenceCollector};
use esop_ethercat_core::{EthercatPort, SdoAccess, SdoRequestHandle, SdoRequestPhase};
use esop_ethercat_sim::Fault;
use esop_lifecycle_guard::maintenance::{FaultResetPhase, FaultResetRequest};
use esop_lifecycle_guard::{LifecycleState, MotionPermit};
use esop_master_runtime::{
    CycleInputs, MasterRuntime, MasterRuntimeConfig, MasterStartup, MasterStartupConfig,
};
use esop_procbuf::{ProcBuf, StatePage};
use esop_profile_cia402::Cia402Target;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub mod generated {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-r0-r2/expected/csp/esop_product_config.rs"
    ));
}
mod generated_csv {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-r0-r2/expected/csv/esop_product_config.rs"
    ));
}
mod generated_cst {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-r0-r2/expected/cst/esop_product_config.rs"
    ));
}
pub fn product(
    mode: &str,
) -> Result<&'static esop_product_config::StaticProductConfig<'static, 3, 2, 2>, String> {
    let _ = [
        generated::PRODUCT_RUNTIME_SDO_REQUESTS,
        generated::PRODUCT_MAX_SDO_OBJECT_BYTES,
        generated_csv::PRODUCT_RUNTIME_SDO_REQUESTS,
        generated_csv::PRODUCT_MAX_SDO_OBJECT_BYTES,
        generated_cst::PRODUCT_RUNTIME_SDO_REQUESTS,
        generated_cst::PRODUCT_MAX_SDO_OBJECT_BYTES,
    ];
    match mode {
        "csp" => Ok(&generated::PRODUCT_CONFIG),
        "csv" => Ok(&generated_csv::PRODUCT_CONFIG),
        "cst" => Ok(&generated_cst::PRODUCT_CONFIG),
        _ => Err("mode must be csp, csv or cst".into()),
    }
}
const BOOT: u64 = 0xe502_2026;

mod load_q1 {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-r0-r2-load/q1/expected/esop_product_config.rs"
    ));
}
mod load_q2 {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-r0-r2-load/q2/expected/esop_product_config.rs"
    ));
}
mod load_q4 {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-r0-r2-load/q4/expected/esop_product_config.rs"
    ));
}

pub struct ScenarioShape {
    pub metadata: esop_product_config::ProductMetadata,
    pub topology: super::evidence::TopologyMeasurements,
    pub procbuf_bytes: u64,
    pub config_bytes: &'static [u8],
}
fn shape_for<const SLAVES: usize, const AXES: usize, const DOMAINS: usize>(
    p: &esop_product_config::StaticProductConfig<SLAVES, DOMAINS, AXES>,
    config_bytes: &'static [u8],
) -> ScenarioShape {
    ScenarioShape {
        metadata: p.metadata,
        topology: super::evidence::TopologyMeasurements {
            slave_count: SLAVES as u64,
            axis_count: AXES as u64,
            io_channels: 16,
            pdo_bytes: p
                .domains
                .iter()
                .map(|d| d.config.process_image_len as u64)
                .sum(),
            frame_count: DOMAINS as u64,
            dc_enabled: p.slaves.iter().any(|s| s.dc_required),
        },
        procbuf_bytes: core::mem::size_of::<ProcBuf<AXES, 16, DOMAINS, 64>>() as u64,
        config_bytes,
    }
}
pub fn canonical_scenario(name: &str) -> Result<&'static str, String> {
    match name {
        "full" => Ok("full"),
        "Q1" | "q1" => Ok("Q1"),
        "Q2" | "q2" => Ok("Q2"),
        "Q4" | "q4" => Ok("Q4"),
        "Q4-baseline" | "q4-baseline" => Ok("Q4-baseline"),
        "command_expiry" => Ok("command_expiry"),
        "dc_fault" => Ok("dc_fault"),
        "wkc_fault" => Ok("wkc_fault"),
        "link_fault" => Ok("link_fault"),
        "drive_fault" => Ok("drive_fault"),
        "supervisor_restart" => Ok("supervisor_restart"),
        _ => Err(format!(
            "unsupported scenario {name}; use --help for supported scenarios"
        )),
    }
}

pub fn shape(scenario: &str, mode: &str) -> Result<ScenarioShape, String> {
    let scenario = canonical_scenario(scenario)?;
    let _ = [
        load_q1::PRODUCT_RUNTIME_SDO_REQUESTS,
        load_q1::PRODUCT_MAX_SDO_OBJECT_BYTES,
        load_q2::PRODUCT_RUNTIME_SDO_REQUESTS,
        load_q2::PRODUCT_MAX_SDO_OBJECT_BYTES,
        load_q4::PRODUCT_RUNTIME_SDO_REQUESTS,
        load_q4::PRODUCT_MAX_SDO_OBJECT_BYTES,
    ];
    if matches!(
        scenario,
        "Q1" | "q1" | "Q2" | "q2" | "Q4" | "q4" | "Q4-baseline" | "q4-baseline"
    ) && mode != "csp"
    {
        return Err("Q workload fixtures use their frozen CSP product".into());
    }
    Ok(match scenario {
        "Q1" | "q1" => shape_for(
            &load_q1::PRODUCT_CONFIG,
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../config/examples/sim-r0-r2-load/q1/expected/product_config.json"
            )),
        ),
        "Q2" | "q2" => shape_for(
            &load_q2::PRODUCT_CONFIG,
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../config/examples/sim-r0-r2-load/q2/expected/product_config.json"
            )),
        ),
        "Q4" | "q4" | "Q4-baseline" | "q4-baseline" => shape_for(
            &load_q4::PRODUCT_CONFIG,
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../config/examples/sim-r0-r2-load/q4/expected/product_config.json"
            )),
        ),
        _ => shape_for(
            product(mode)?,
            match mode {
                "csp" => include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../config/examples/sim-r0-r2/expected/csp/product_config.json"
                )),
                "csv" => include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../config/examples/sim-r0-r2/expected/csv/product_config.json"
                )),
                _ => include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../config/examples/sim-r0-r2/expected/cst/product_config.json"
                )),
            },
        ),
    })
}

pub trait ScenarioPort: EthercatPort {
    fn advance_to(&mut self, now: u64) -> Result<(), String>;
    fn advance_port_by(&mut self, dt_ns: u64) -> Result<(), Self::Error>;
    fn fault(&mut self, fault: Fault) -> Result<(), String>;
    fn motion_allowed(&self) -> bool {
        true
    }
    fn emergency(&mut self) -> Result<(), String>;
    fn begin_cycle(&mut self) {}
    fn observed_round_trip_ns(&self) -> Option<u64> {
        None
    }
}

#[derive(Debug, Serialize)]
pub struct ScenarioResult {
    pub schema_version: &'static str,
    pub scenario: String,
    pub slave_count: usize,
    pub axis_count: usize,
    pub domain_count: usize,
    pub cycles: u64,
    pub period_ns: u64,
    pub startup_wire_actions: u64,
    pub startup_ready: bool,
    pub confirmed_stops: u64,
    pub explicit_rearm: bool,
    pub injected_fault_observed: bool,
    pub implicit_rearm: bool,
    pub fault_reset_complete: bool,
    pub domain_complete_cycles: u64,
    pub dc_good_cycles: u64,
    pub active_cycles: u64,
    pub stopping_cycles: u64,
    pub sdo_completed: u64,
    pub sdo_outstanding: u64,
    pub sdo_verified: u64,
    pub emergencies_consumed: u64,
    pub transitions: u64,
    pub final_state: u8,
    pub state_sha256: String,
    pub event_sha256: String,
    pub software_scenario_passed: bool,
    pub hardware_qualified: bool,
}

fn check<T, E: core::fmt::Debug>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|e| format!("{e:?}"))
}

fn fill_load<const SLAVES: usize, const DOMAINS: usize, const AXES: usize, const IMAGE: usize>(
    runtime: &mut MasterRuntime<SLAVES, DOMAINS, AXES, IMAGE, 4, 16, 64, 8, 1024, 512, 16>,
    slave_positions: &[u16; 8],
    handles: &mut [Option<SdoRequestHandle>; 8],
    upload: bool,
    now: u64,
    deadline: u64,
) -> Result<(), String> {
    for (i, handle) in handles.iter_mut().enumerate() {
        *handle = Some(if upload {
            check(runtime.submit_sdo_upload(
                slave_positions[i],
                0x2000 + i as u16,
                0,
                SdoAccess::Single,
                now,
                deadline,
            ))?
        } else {
            let bytes = core::array::from_fn::<_, 1024, _>(|n| (n as u8).wrapping_add(i as u8));
            check(runtime.submit_sdo_download(
                slave_positions[i],
                0x2000 + i as u16,
                0,
                &bytes,
                SdoAccess::Single,
                now,
                deadline,
            ))?
        });
    }
    Ok(())
}

// Canonical little-endian State encoding excludes Rust padding and preserves
// every public observation, including chronological lifecycle history.
fn state_record<const AXES: usize, const DOMAINS: usize>(
    state: &StatePage<AXES, 16, DOMAINS>,
) -> ([u8; 4096], usize) {
    let mut bytes = [0; 4096];
    let mut cursor = 0;
    macro_rules! add {
        ($value:expr) => {{
            let v = $value.to_le_bytes();
            bytes[cursor..cursor + v.len()].copy_from_slice(&v);
            cursor += v.len();
        }};
    }
    add!(state.boot_id);
    add!(state.sequence);
    add!(state.ecat_time_ns);
    add!(state.monotonic_time_ns);
    for a in state.axes {
        add!(a.position.to_bits());
        add!(a.velocity.to_bits());
        add!(a.torque.to_bits());
        add!(a.following_error.to_bits());
        add!(a.statusword);
        add!(a.controlword);
        add!(a.error_code);
        add!(a.drive_state);
        add!(a.actual_mode);
        add!(a.quality);
    }
    for io in state.io {
        add!(io.input_bits);
        add!(io.quality);
    }
    let q = state.quality;
    add!(q.sequence);
    add!(q.link_up);
    add!(q.al_state);
    add!(q.dc_locked);
    add!(q.fault_bitmap);
    add!(q.command_age_cycles);
    add!(q.deadline_misses);
    add!(q.dc_offset_ns);
    add!(q.cyclic.known_mask);
    add!(q.cyclic.good_mask);
    for d in q.domains {
        add!(d.expected_wkc);
        add!(d.actual_wkc);
        add!(d.valid);
        add!(d.complete);
        add!(d.consecutive_wkc_mismatches);
        add!(d.last_valid_cycle);
        add!(d.input_age_cycles);
    }
    let l = state.lifecycle;
    add!(l.state);
    add!(l.stop_action);
    add!(l.gates_ready);
    add!(l.motion_permit);
    add!(l.required_gate_mask);
    add!(l.valid_gate_mask);
    add!(l.qualified_gate_mask);
    add!(l.ready_gate_mask);
    add!(l.first_blocking_code);
    add!(l.latched_fault_code);
    add!(l.permit_epoch);
    add!(l.permit_expires_at_ns);
    add!(l.transition_sequence);
    add!(l.transition_cycle);
    add!(l.transition_time_ns);
    add!(l.recovery_count);
    add!(l.permit_audit_sequence);
    for stop in state.axis_stops {
        add!(stop.request_cycle);
        add!(stop.feedback_cycle);
        add!(stop.requested_action);
        add!(stop.issued_action);
        add!(stop.feedback_valid);
        add!(stop.stationary);
        add!(stop.non_enabled);
    }
    add!(state.lifecycle_history.len() as u64);
    for index in 0..state.lifecycle_history.len() {
        if let Some(h) = state.lifecycle_history.get(index) {
            add!(h.sequence);
            add!(h.timestamp_ns);
            add!(h.from_state);
            add!(h.to_state);
            add!(h.fault_code);
        }
    }
    let r = state.runtime_observation;
    add!(r.latest_incident_id);
    add!(r.agent_epoch);
    add!(r.observed_at_ns);
    add!(r.observation_window_ns);
    add!(r.lost_events);
    add!(r.incident_count);
    add!(r.health);
    (bytes, cursor)
}
fn event_record(event: esop_procbuf::ProcBufEvent) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&event.sequence.to_le_bytes());
    bytes[8..16].copy_from_slice(&event.timestamp_ns.to_le_bytes());
    bytes[16..18].copy_from_slice(&event.source.to_le_bytes());
    bytes[18] = event.severity as u8;
    bytes[19..21].copy_from_slice(&event.code.to_le_bytes());
    bytes[21..23].copy_from_slice(&event.axis_or_device.to_le_bytes());
    bytes[23..27].copy_from_slice(&event.value.to_le_bytes());
    bytes[27..31].copy_from_slice(&event.aux.to_le_bytes());
    bytes
}

pub fn run<P: ScenarioPort>(
    port: &mut P,
    scenario: &str,
    cycles: u64,
    mode: &str,
    evidence: &mut RunEvidenceCollector,
) -> Result<ScenarioResult, String>
where
    P::Error: core::fmt::Debug,
{
    let scenario = canonical_scenario(scenario)?;
    match scenario {
        "Q1" | "q1" => run_product::<P, 32, 32, 1, 1024>(
            port,
            &load_q1::PRODUCT_CONFIG,
            scenario,
            cycles,
            evidence,
        ),
        "Q2" | "q2" => run_product::<P, 17, 16, 2, 2048>(
            port,
            &load_q2::PRODUCT_CONFIG,
            scenario,
            cycles,
            evidence,
        ),
        "Q4" | "q4" | "Q4-baseline" | "q4-baseline" => run_product::<P, 17, 16, 2, 2048>(
            port,
            &load_q4::PRODUCT_CONFIG,
            scenario,
            cycles,
            evidence,
        ),
        _ => run_product::<P, 3, 2, 2, 128>(port, product(mode)?, scenario, cycles, evidence),
    }
}

pub fn run_product<
    P: ScenarioPort,
    const SLAVES: usize,
    const AXES: usize,
    const DOMAINS: usize,
    const IMAGE: usize,
>(
    port: &mut P,
    product: &'static esop_product_config::StaticProductConfig<'static, SLAVES, DOMAINS, AXES>,
    scenario: &str,
    cycles: u64,
    evidence: &mut RunEvidenceCollector,
) -> Result<ScenarioResult, String>
where
    P::Error: core::fmt::Debug,
{
    if SLAVES == 0 || AXES == 0 || AXES > 32 {
        return Err("invalid scenario shape".into());
    }
    let period = product.metadata.base_period_ns;
    let axis_mask = if AXES == 32 {
        u32::MAX
    } else {
        (1u32 << AXES) - 1
    };

    let mut startup = MasterStartup::<SLAVES, DOMAINS, AXES, 2048, 64>::start::<P::Error>(
        product,
        BOOT,
        port.now_ns(),
        MasterStartupConfig::new(),
    )
    .map_err(|e| format!("startup init: {e:?}"))?;
    let startup_wire_actions = startup
        .run_until_ready(port, 120_000, |p, dt| p.advance_port_by(dt))
        .map_err(|e| format!("startup: {e:?}"))?;

    let buffer = ProcBuf::<AXES, 16, DOMAINS, 64>::new(product.metadata.robot_id, BOOT);
    let mut ready = startup
        .finish::<8, 1024, 16, 64, 512, 16>(&buffer)
        .map_err(|e| format!("activate: {e:?}"))?;
    let mut domain_storage = check(ready.build_domain_storage::<IMAGE, 4>())?;

    let origin = port.now_ns() + period;
    port.advance_to(origin)?;
    let mut runtime = check(ready.bind(
        &mut domain_storage,
        &buffer,
        port,
        origin,
        MasterRuntimeConfig::standard(),
    ))?;

    let mut result = ScenarioResult {
        schema_version: "esop.software-scenario.v1",
        scenario: scenario.into(),
        slave_count: SLAVES,
        axis_count: AXES,
        domain_count: DOMAINS,
        cycles,
        period_ns: period,
        startup_wire_actions,
        startup_ready: true,
        confirmed_stops: 0,
        explicit_rearm: false,
        injected_fault_observed: false,
        implicit_rearm: false,
        fault_reset_complete: false,
        domain_complete_cycles: 0,
        dc_good_cycles: 0,
        active_cycles: 0,
        stopping_cycles: 0,
        sdo_completed: 0,
        sdo_outstanding: 0,
        sdo_verified: 0,
        emergencies_consumed: 0,
        transitions: 0,
        final_state: 0,
        state_sha256: String::new(),
        event_sha256: String::new(),
        software_scenario_passed: false,
        hardware_qualified: false,
    };

    let load = matches!(scenario, "full" | "Q4" | "q4");
    let q4_baseline = matches!(scenario, "Q4-baseline" | "q4-baseline");
    let slave_positions: [u16; 8] = core::array::from_fn(|i| product.axes[i % AXES].slave_position);
    let mut handles = [None; 8];
    let mut load_phase = 0;
    let mut load_started = false;
    let mut accounted = [false; 8];

    let mut emergency_injected = false;
    let mut confirmed_stops = 0;
    let expiry_case = matches!(
        scenario,
        "full"
            | "Q1"
            | "q1"
            | "Q2"
            | "q2"
            | "Q4"
            | "q4"
            | "Q4-baseline"
            | "q4-baseline"
            | "command_expiry"
    );
    let mut armed = false;
    let mut rearmed = false;
    let mut state_digest = Sha256::new();
    let mut event_digest = Sha256::new();

    for tick in 0..cycles {
        if !emergency_injected
            && port.motion_allowed()
            && ((!load && !q4_baseline && tick >= cycles / 2)
                || ((load || q4_baseline) && !load_started))
        {
            port.emergency()?;
            emergency_injected = true;
        }
        if tick == cycles / 3 && port.motion_allowed() {
            match scenario {
                "dc_fault" => port.fault(Fault::DcOffset {
                    slave: 0,
                    nanoseconds: 100_000,
                })?,
                "wkc_fault" => port.fault(Fault::WorkingCounterNextResponse {
                    datagram: 0,
                    value: 0,
                })?,
                "link_fault" => port.fault(Fault::Link(false))?,
                "drive_fault" => port.fault(Fault::Drive {
                    slave: 0,
                    code: 0x2310,
                })?,
                _ => {}
            }
        }
        if tick == cycles / 3 + 3 && port.motion_allowed() {
            match scenario {
                "dc_fault" => port.fault(Fault::DcOffset {
                    slave: 0,
                    nanoseconds: 0,
                })?,
                "link_fault" => port.fault(Fault::Link(true))?,
                "drive_fault" => port.fault(Fault::Drive { slave: 0, code: 0 })?,
                _ => {}
            }
        }
        let now = origin + (tick + 1) * period;
        port.advance_to(now)?;
        let cycle_start = std::time::Instant::now();
        let jitter = port.now_ns().abs_diff(now);
        let _activated = crate::activation::enter();
        port.begin_cycle();

        if load && !load_started && tick >= 20 && result.emergencies_consumed != 0 {
            fill_load(
                &mut runtime,
                &slave_positions,
                &mut handles,
                false,
                now,
                origin + (cycles + 10) * period,
            )?;
            load_started = true;
            evidence.record_sdo(8, 0, 0, 8);
        }

        let pre_snap = runtime.snapshot();
        if !armed && tick >= 6 && port.motion_allowed() && pre_snap.gates_ready {
            check(runtime.request_motion_permit(
                MotionPermit {
                    boot_id: BOOT,
                    source_id: 1,
                    permit_epoch: 1,
                    sequence: 1,
                    expires_at_ns: origin
                        + (if expiry_case {
                            cycles / 3 + 1
                        } else {
                            cycles + 10
                        }) * period,
                    axis_mask,
                    authority: 1,
                    reserved: [0; 3],
                    policy_version: product.metadata.policy_version,
                },
                now,
            ))?;
            armed = true;
        }

        if tick >= cycles * 2 / 3
            && runtime.snapshot().lifecycle_state == LifecycleState::FaultLatched
            && runtime.snapshot().gates_ready
        {
            check(runtime.clear_lifecycle_fault())?;
        }
        if armed
            && !rearmed
            && tick >= cycles * 2 / 3
            && tick < cycles.saturating_sub(10)
            && runtime.snapshot().gates_ready
            && matches!(
                runtime.snapshot().lifecycle_state,
                LifecycleState::Ready | LifecycleState::Qualifying
            )
        {
            check(runtime.request_motion_permit(
                MotionPermit {
                    boot_id: BOOT,
                    source_id: 1,
                    permit_epoch: 100,
                    sequence: 1,
                    expires_at_ns: origin + (cycles + 10) * period,
                    axis_mask,
                    authority: 1,
                    reserved: [0; 3],
                    policy_version: product.metadata.policy_version,
                },
                now,
            ))?;
            rearmed = true;
        }

        if scenario == "drive_fault"
            && tick >= cycles / 3 + 10
            && runtime.fault_reset_status().phase == FaultResetPhase::Idle
            && runtime.snapshot().lifecycle_state == LifecycleState::FaultLatched
        {
            check(runtime.submit_fault_reset(
                FaultResetRequest {
                    boot_id: BOOT,
                    sequence: 1,
                    transition_sequence: runtime.snapshot().transition_sequence,
                    axis_mask: 1,
                    deadline_ns: now + 5 * period,
                },
                now,
            ))?;
        }

        let desired_targets =
            core::array::from_fn(|axis| match runtime.active().axis_modes()[axis] {
                esop_profile_cia402::OperatingMode::Csp => {
                    Some(Cia402Target::Position((tick % 100) as i32))
                }
                esop_profile_cia402::OperatingMode::Csv => Some(Cia402Target::Velocity(1000)),
                esop_profile_cia402::OperatingMode::Cst => Some(Cia402Target::Torque(10)),
                esop_profile_cia402::OperatingMode::Unknown => None,
            });
        let inputs = CycleInputs {
            targets: desired_targets,
            platform_ready: true,
            command_current: !(expiry_case && tick >= cycles / 3 && tick < cycles / 3 + 3)
                && tick < cycles.saturating_sub(5),
            supervisor_healthy: !(scenario == "supervisor_restart"
                && tick >= cycles / 3
                && tick < cycles / 3 + 3),
            external_safety_clear: true,
            deadline_met: true,
        };

        let outcome = check(runtime.run_cycle(port, now, inputs))?;
        if outcome
            .service_report
            .received()
            .qualities
            .iter()
            .all(|q| q.valid)
        {
            result.domain_complete_cycles += 1;
        }
        if outcome.service_report.received().dc_result.is_ok() {
            result.dc_good_cycles += 1;
        }
        let rx_elapsed = port.observed_round_trip_ns();

        if load && load_started {
            for (i, handle) in handles.iter().enumerate() {
                if let Some(h) = handle {
                    let status = check(runtime.sdo_status(*h))?;
                    if !accounted[i]
                        && matches!(
                            status.phase,
                            SdoRequestPhase::Complete | SdoRequestPhase::Failed
                        )
                    {
                        if status.phase != SdoRequestPhase::Complete {
                            return Err(format!("runtime SDO {status:?}"));
                        }
                        if load_phase % 2 == 1 {
                            let bytes = check(runtime.sdo_result(*h))?;
                            if bytes.len() != 1024
                                || bytes
                                    .iter()
                                    .enumerate()
                                    .any(|(n, v)| *v != (n as u8).wrapping_add(i as u8))
                            {
                                return Err("SDO object verification mismatch".into());
                            }
                            result.sdo_verified += 1;
                        }
                        accounted[i] = true;
                        result.sdo_completed += 1;
                        evidence.record_sdo(0, 1, 0, 0);
                    }
                }
            }
            if handles.iter().all(|h| h.is_some()) && accounted.iter().all(|done| *done) {
                for handle in &mut handles {
                    check(runtime.release_sdo(handle.take().ok_or("missing SDO")?))?;
                }
                load_phase += 1;
                if tick < cycles.saturating_sub(100) {
                    fill_load(
                        &mut runtime,
                        &slave_positions,
                        &mut handles,
                        load_phase % 2 == 1,
                        now,
                        origin + (cycles + 10) * period,
                    )?;
                    accounted.fill(false);
                    evidence.record_sdo(8, 0, 0, 8);
                }
            }
        }

        let snap = runtime.snapshot();
        if tick >= cycles / 3
            && tick < cycles / 3 + 12
            && matches!(
                snap.lifecycle_state,
                LifecycleState::Stopping | LifecycleState::FaultLatched
            )
        {
            result.injected_fault_observed = true;
        }
        if tick > cycles / 3 + 5
            && tick < cycles * 2 / 3
            && snap.lifecycle_state == LifecycleState::Active
        {
            result.implicit_rearm = true;
        }
        match snap.lifecycle_state {
            LifecycleState::Active => result.active_cycles += 1,
            LifecycleState::Stopping => result.stopping_cycles += 1,
            _ => {}
        }
        if outcome.stop_outcome.acknowledged {
            confirmed_stops += 1;
        }

        let published = runtime
            .read_procbuf_state()
            .ok_or("published State unavailable")?;
        let (record, len) = state_record(&published.state);
        state_digest.update((len as u64).to_le_bytes());
        state_digest.update(&record[..len]);
        evidence.record_state(&record[..len]);
        while let Some(event) = runtime.pop_procbuf_event() {
            let record = event_record(event);
            event_digest.update((record.len() as u64).to_le_bytes());
            event_digest.update(record);
            evidence.record_event(&record);
        }
        while runtime.pop_emergency().is_some() {}
        result.emergencies_consumed = runtime.emergencies_consumed();
        while runtime.pop_monitor_event().is_some() {}
        while runtime.pop_recovery_event().is_some() {}

        evidence.record_auxiliary_errors(
            0,
            u64::from(outcome.service_report.received().dc_result.is_err()),
            0,
        );
        let fast = cycle_start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        evidence.record_cycle(
            &outcome.service_report.received().report,
            CycleTiming {
                release_jitter_abs_ns: jitter,
                fast_path_ns: fast,
                rx_round_trip_ns: rx_elapsed,
            },
            outcome
                .stop_outcome
                .transmission
                .as_ref()
                .copied()
                .unwrap_or(0) as u64,
            outcome.service_report.received().report.received_bytes as u64,
            outcome.service_report.received().report.parsed_datagrams as u64,
        );
        if outcome.stop_outcome.post_tx_deadline_met != Some(true)
            || outcome.stop_outcome.post_publication_deadline_met != Some(true)
        {
            evidence.record_deadline_miss();
        }
        if outcome.stop_outcome.transmission.is_err() {
            evidence.record_tx_starvation();
        }
    }

    let final_snap = runtime.snapshot();
    result.fault_reset_complete = runtime.fault_reset_status().phase == FaultResetPhase::Complete;
    result.sdo_outstanding = runtime.count_outstanding_sdo(&handles) as u64;
    result.confirmed_stops = confirmed_stops;
    result.explicit_rearm = rearmed;
    result.transitions = final_snap.transition_sequence;
    result.final_state = final_snap.lifecycle_state as u8;
    result.state_sha256 = state_digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    result.event_sha256 = event_digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    result.software_scenario_passed = result.domain_complete_cycles >= cycles.saturating_sub(10)
        && result.dc_good_cycles >= cycles.saturating_sub(10)
        && !result.implicit_rearm
        && result.injected_fault_observed
        && (!port.motion_allowed()
            || (result.active_cycles > 0
                && confirmed_stops >= 2
                && rearmed
                && final_snap.lifecycle_state != LifecycleState::Active))
        && (!load || (result.sdo_completed >= 16 && result.sdo_verified >= 8))
        && (q4_baseline || !port.motion_allowed() || result.emergencies_consumed > 0)
        && (scenario != "drive_fault" || result.fault_reset_complete);
    Ok(result)
}
