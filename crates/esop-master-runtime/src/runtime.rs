//! Activated `no_std` cyclic runtime (`MasterRuntime`) with bounded SDO,
//! state-request, rescan, single-slave reconfigure, snapshot/event, and
//! verified-stop shutdown APIs.

use crate::startup::{MasterDomainStorage, MasterReady};
use crate::{
    DC_IMAGE_LEN, DEFAULT_EMERGENCY_EVENTS, DEFAULT_RECOVERY_EVENTS,
    DEFAULT_REGISTER_DATAGRAM_INDEX, DriveIdentityCheck, DriveIdentityError,
    DriveIdentityStartError, build_cyclic_dc, configure_dc_window, select_control_pool,
};
use esop_ethercat_core::wire::MAX_ETHERNET_FRAME_LEN;
use esop_ethercat_core::{
    CoeEmergencyEvent, ControlError, ControlRequestPool, DcCyclicError, DcCyclicSync,
    DomainQuality, EscRegisterRequestController, EscRegisterRequestError, EscRegisterRequestHandle,
    EscRegisterRequestStatus, EthercatMaster, EthercatPort, EthercatState,
    ExplicitRecoveryDiagnosticEvent, ExplicitRecoveryDiagnostics, ExplicitRecoveryKind,
    ExplicitRecoveryResult, ExplicitRecoveryStatus, FramePlan, MAX_ESC_FMMUS,
    MAX_ESC_SYNC_MANAGERS, MailboxError, PdoDirection, PdoEntry, PdoError,
    ReconfigureSlaveController, ReconfigureSlaveError, ReconfigureSlaveHandle,
    ReconfigureSlavePhase, RescanError, RescanHandle, ScheduledDomainBank, ScheduledDomainError,
    ScheduledProcessFrameError, ScheduledProcessImageDomainEntry, ScheduledProcessInputEntry,
    ScheduledProcessInputPlanError, ScheduledProcessInputs, ScheduledProcessTxError,
    ScheduledProductionServiceCycleError, ScheduledProductionServiceCycleReport,
    ScheduledProductionServiceScheduler, ScheduledProductionServices, SdoAccess, SdoRequestBank,
    SdoRequestError, SdoRequestHandle, SdoRequestPhase, SdoRequestStatus, SlaveCopyProcessImage,
    SlaveMonitorConfig, SlaveMonitorController, SlaveMonitorError, SlaveMonitorEvent, SpscRing,
    StartupController, StartupPhase, StateRequestController, StateRequestError, StateRequestHandle,
};
use esop_lifecycle_guard::cia402::ControlledStopLimits;
use esop_lifecycle_guard::ethercat::OtherCycleFacts;
use esop_lifecycle_guard::maintenance::{
    FaultResetController, FaultResetError, FaultResetPhase, FaultResetRequest, FaultResetStatus,
};
use esop_lifecycle_guard::procbuf::LifecycleEventCursor;
use esop_lifecycle_guard::stop_cycle::{
    AuxiliaryOutputPlanError, ControlledStopCycleState, ScheduledAuxiliaryOutputs,
    ScheduledProductionCycleError, ScheduledProductionCycleOwner, SharedAuxiliaryOutputEntry,
    StopCycleContext, StopCycleError, StopCycleOutcome,
};
use esop_lifecycle_guard::{
    GateId, GuardPolicy, LifecycleAction, LifecycleError, LifecycleGuard, LifecycleState,
    MotionPermit,
};
use esop_procbuf::{ProcBuf, ProcBufEvent, StatePage, StateSnapshot};
use esop_product_config::{
    ActivatedProduct, MAX_PRODUCT_SLAVE_COPIES, ProductMappingError, ProductReconfigurePlanError,
    ProductSdoAccessPolicyError, ProductStartupError, StaticProductConfig,
};
use esop_profile_cia402::{
    Cia402AxisBank, Cia402Target, CyclicLimits, CyclicSetpointGuard, DriveState, OperatingMode,
};

#[derive(Clone, Copy, Debug)]
pub struct MasterRuntimeConfig<const AXES: usize> {
    pub guard_policy: GuardPolicy,
    pub cyclic_limits: [CyclicLimits; AXES],
    pub max_stationary_velocities: [u32; AXES],
    pub controlled_stop_limits: Option<[ControlledStopLimits; AXES]>,
    pub fault_reset_max_pulses: u8,
    pub monitor_interval_ticks: u64,
}

impl<const AXES: usize> MasterRuntimeConfig<AXES> {
    pub const fn standard() -> Self {
        let axis_mask = if AXES == 0 {
            0
        } else if AXES >= 32 {
            u32::MAX
        } else {
            (1u32 << AXES) - 1
        };
        let mut guard_policy = GuardPolicy::conservative();
        guard_policy.enter_good_cycles = 3;
        guard_policy.allowed_axis_mask = axis_mask;
        guard_policy.max_age_cycles = 4;
        Self {
            guard_policy,
            cyclic_limits: [CyclicLimits {
                max_position_step: 1000.0,
                max_velocity: 1000.0,
                max_torque: 1000.0,
            }; AXES],
            max_stationary_velocities: [1; AXES],
            controlled_stop_limits: None,
            fault_reset_max_pulses: 3,
            monitor_interval_ticks: 4,
        }
    }
}

impl<const AXES: usize> Default for MasterRuntimeConfig<AXES> {
    fn default() -> Self {
        Self::standard()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CycleInputs<const AXES: usize> {
    pub targets: [Option<Cia402Target>; AXES],
    pub platform_ready: bool,
    pub command_current: bool,
    pub supervisor_healthy: bool,
    pub external_safety_clear: bool,
    pub deadline_met: bool,
}

impl<const AXES: usize> CycleInputs<AXES> {
    pub const fn nominal(targets: [Option<Cia402Target>; AXES], command_current: bool) -> Self {
        Self {
            targets,
            platform_ready: true,
            command_current,
            supervisor_healthy: true,
            external_safety_clear: true,
            deadline_met: true,
        }
    }

    pub const fn standby() -> Self {
        Self::nominal([None; AXES], true)
    }

    pub const fn inhibited() -> Self {
        Self::nominal([None; AXES], false)
    }
}

#[derive(Debug)]
pub enum MasterRuntimeError<E> {
    ProductStartup(ProductStartupError),
    DcCyclic(DcCyclicError),
    Control(ControlError),
    ScheduledDomain(ScheduledDomainError),
    ProcessInputPlan(ScheduledProcessInputPlanError),
    ProcessTx(ScheduledProcessTxError),
    AuxiliaryOutputs(AuxiliaryOutputPlanError),
    CycleOwner(ScheduledProductionCycleError),
    Monitor(SlaveMonitorError),
    FaultReset(FaultResetError),
    PrimingFailed(ScheduledProcessFrameError<E>),
}

#[derive(Debug)]
pub enum MasterCycleError<E, const DOMAINS: usize = 1> {
    /// No frame was submitted and the armed generation was not consumed.
    InvalidRelease {
        release_ns: u64,
        observed_ns: u64,
        deadline_ns: u64,
    },
    MissingPrimaryDomain,
    Service(ScheduledProductionServiceCycleError<E, DOMAINS>),
    CycleOwner(ScheduledProductionCycleError),
    StopCycle(StopCycleError),
    MailboxReturn(SdoRequestError),
    MailboxRelease(MailboxError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MasterSdoError {
    Policy(ProductSdoAccessPolicyError),
    Request(SdoRequestError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MasterReconfigureError {
    Busy,
    UnknownPosition(u16),
    Mapping(ProductMappingError),
    Plan(ProductReconfigurePlanError),
    SdoTransport(SdoRequestError),
    Mailbox(MailboxError),
    Reconfigure(ReconfigureSlaveError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MasterIoError {
    MotionAxesPresent,
    SlaveCopiesActive,
    InvalidPdoIndex(usize),
    NotOutputPdo(usize),
    DomainNotFound(u8),
    Pdo(PdoError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidShutdownDeadline;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MasterShutdownStatus {
    Settled,
    Stopping { state: LifecycleState },
}

#[derive(Debug)]
pub enum MasterShutdownError<E, const DOMAINS: usize = 1> {
    NotStarted,
    DeadlineElapsed {
        state: LifecycleState,
    },
    FaultedWithoutVerifiedStop {
        state: LifecycleState,
        fault_code: u32,
    },
    Cycle(MasterCycleError<E, DOMAINS>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MasterRuntimeSnapshot<const DOMAINS: usize> {
    pub cycle: u64,
    pub lifecycle_state: LifecycleState,
    pub gates_ready: bool,
    pub motion_permit_active: bool,
    pub latched_fault_code: u32,
    pub transition_sequence: u64,
    pub startup_phase: StartupPhase,
    pub all_slaves_configured: bool,
    pub dc_enabled: bool,
    pub dc_locked: bool,
    pub domains: [DomainQuality; DOMAINS],
    pub sdo_outstanding: usize,
    pub emergencies_consumed: u64,
    pub lost_recovery_events: usize,
    pub shutdown_active: bool,
}

#[derive(Debug)]
pub struct MasterCycleOutcome<E, const DOMAINS: usize> {
    pub cycle: u64,
    pub generation: u16,
    pub service_report: ScheduledProductionServiceCycleReport<E, DOMAINS>,
    pub stop_outcome: StopCycleOutcome<E>,
}

impl<
    'p,
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const SDO_REQUESTS: usize,
    const SDO_BYTES: usize,
    const PDOS: usize,
    const DATAGRAMS: usize,
    const SLOTS: usize,
    const FRAMES: usize,
    const PLAN: usize,
    const PDO_OPS: usize,
    const SMS: usize,
    const FMMUS: usize,
>
    MasterReady<
        'p,
        SLAVES,
        DOMAINS,
        AXES,
        SDO_REQUESTS,
        SDO_BYTES,
        PDOS,
        DATAGRAMS,
        SLOTS,
        FRAMES,
        PLAN,
        PDO_OPS,
        SMS,
        FMMUS,
    >
{
    pub fn bind<
        'r,
        P: EthercatPort,
        const IMAGE: usize,
        const SEGMENTS: usize,
        const IO: usize,
        const EVENTS: usize,
    >(
        &'r mut self,
        storage: &'r mut MasterDomainStorage<DOMAINS, IMAGE, SEGMENTS>,
        procbuf: &'r ProcBuf<AXES, IO, DOMAINS, EVENTS>,
        port: &mut P,
        origin_ns: u64,
        config: MasterRuntimeConfig<AXES>,
    ) -> Result<
        MasterRuntime<
            'r,
            SLAVES,
            DOMAINS,
            AXES,
            IMAGE,
            SEGMENTS,
            IO,
            EVENTS,
            SDO_REQUESTS,
            SDO_BYTES,
            PDOS,
            DATAGRAMS,
            SLOTS,
            FRAMES,
            PLAN,
            PDO_OPS,
            SMS,
            FMMUS,
        >,
        MasterRuntimeError<P::Error>,
    >
    where
        'p: 'r,
    {
        let product = self.product;
        let boot_id = self.boot_id;
        let startup_config = self.startup_config;
        let primary_domain_id = self.primary_domain_id;
        let motion_plan = self.motion_plan;
        let dc_enabled = self.dc_enabled;
        let active = &self.active;
        let startup = &mut self.startup;
        let sdo_bank = &mut self.sdo_bank;

        let schedule = active.schedule();
        let plans = active.frame_plans();
        let mut idx = 0usize;
        let entries = storage.domains.each_mut().map(|domain| {
            let d = product.domains[idx].config;
            idx += 1;
            ScheduledProcessImageDomainEntry {
                id: d.id,
                process_image_offset: d.process_image_offset,
                domain,
            }
        });
        let domains = ScheduledDomainBank::new_with_process_image_offsets(schedule, entries)
            .map_err(MasterRuntimeError::ScheduledDomain)?;

        let copy_image = SlaveCopyProcessImage::new(storage.initial_image);
        let outputs = ScheduledAuxiliaryOutputs::new_with_shared_process_image(
            &domains,
            schedule,
            primary_domain_id,
            &motion_plan,
            &copy_image,
            core::array::from_fn(|i| {
                if product.domains[i].config.id == primary_domain_id {
                    None
                } else {
                    Some(SharedAuxiliaryOutputEntry {
                        id: product.domains[i].config.id,
                        plans: &plans[i],
                    })
                }
            }),
        )
        .map_err(MasterRuntimeError::AuxiliaryOutputs)?;

        let mut owner = ScheduledProductionCycleOwner::with_slave_copies(
            &outputs,
            active.slave_copy_plans(),
            &copy_image,
        )
        .map_err(MasterRuntimeError::CycleOwner)?;

        let mut master = EthercatMaster::<8, MAX_ETHERNET_FRAME_LEN>::new_with_bus_transit_count(
            startup_config.engine_config(),
            SLAVES as u16,
        );
        let (dc, _) = build_cyclic_dc(product, startup_config.dc_datagram_index)
            .map_err(MasterRuntimeError::ProductStartup)?;
        let dc = configure_dc_window(dc, startup_config.dc_sync_window)
            .map_err(MasterRuntimeError::DcCyclic)?;
        let controls = select_control_pool(product, &dc, startup_config.monitor_datagram_index)
            .map_err(MasterRuntimeError::Control)?;

        let mut required_gates = GateId::Domain.bit()
            | GateId::Link.bit()
            | GateId::Configuration.bit()
            | GateId::Topology.bit()
            | GateId::Platform.bit()
            | GateId::ExternalSafety.bit()
            | GateId::Budget.bit()
            | GateId::Command.bit()
            | GateId::Supervisor.bit();
        if AXES > 0 {
            required_gates |= GateId::Drive.bit();
        }
        if dc_enabled {
            required_gates |= GateId::DistributedClock.bit();
        }
        let guard = LifecycleGuard::new(required_gates, boot_id, config.guard_policy);
        let event_cursor = LifecycleEventCursor::new(&guard);

        let period = product.metadata.base_period_ns;
        let budget = product.metadata.deadline_ns;
        let priming = ScheduledProcessInputs::new(
            &domains,
            schedule,
            core::array::from_fn(|i| ScheduledProcessInputEntry {
                id: product.domains[i].config.id,
                image: &storage.initial_image,
                plans: &plans[i],
            }),
        )
        .map_err(MasterRuntimeError::ProcessInputPlan)?;
        let first = domains
            .submit_due_process_inputs(
                &priming,
                &mut master,
                port,
                1,
                origin_ns + 2 * period,
                origin_ns + budget,
            )
            .map_err(MasterRuntimeError::ProcessTx)?;
        if let Some(failure) = first.failure {
            return Err(MasterRuntimeError::PrimingFailed(failure.error));
        }
        owner
            .arm_priming(&domains, &priming, &first, 1, origin_ns + 2 * period)
            .map_err(MasterRuntimeError::CycleOwner)?;

        let monitor_configs = core::array::from_fn::<_, SLAVES, _>(|i| SlaveMonitorConfig {
            position: startup.records()[i].position,
            station_address: startup.records()[i].station_address,
            required_al_state: EthercatState::Op,
            required_dl_mask: startup.scan_records()[i].dl_status & 0xf0,
        });
        let interval_ticks = config.monitor_interval_ticks.max(1);
        let monitor_interval = interval_ticks * period;
        let monitor_max_age = ((SLAVES as u64 * 4 * (interval_ticks + 2) + 32).max(64)) * period;
        let monitor = SlaveMonitorController::<SLAVES>::new(
            startup_config.monitor_datagram_index,
            &monitor_configs,
            monitor_interval,
            monitor_max_age,
            period,
            origin_ns,
        )
        .map_err(MasterRuntimeError::Monitor)?;

        let fault_reset = FaultResetController::new(boot_id, config.fault_reset_max_pulses)
            .map_err(MasterRuntimeError::FaultReset)?;

        Ok(MasterRuntime {
            product,
            active,
            procbuf,
            startup,
            sdo_bank,
            domains,
            outputs,
            owner,
            copy_image,
            io_output_image: storage.initial_image,
            motion_plan,
            primary_domain_id,
            dc_enabled,
            master,
            dc,
            dc_image: [0u8; DC_IMAGE_LEN],
            scratch: [0u8; MAX_ETHERNET_FRAME_LEN],
            controls,
            scheduler: ScheduledProductionServiceScheduler::new(),
            guard,
            event_cursor,
            axes: Cia402AxisBank::new(),
            state_page: StatePage::new(boot_id),
            setpoint_guards: [CyclicSetpointGuard::new(); AXES],
            cyclic_limits: config.cyclic_limits,
            controlled_stop: config
                .controlled_stop_limits
                .map(ControlledStopCycleState::new),
            max_stationary_velocities: config.max_stationary_velocities,
            fault_reset,
            monitor,
            state_request: StateRequestController::new(),
            reconfigure: ReconfigureSlaveController::new(),
            reconfigure_borrowed_station: None,
            recovery_diagnostics: ExplicitRecoveryDiagnostics::new(),
            register_requests: EscRegisterRequestController::new(DEFAULT_REGISTER_DATAGRAM_INDEX),
            emergencies: SpscRing::new(),
            emergencies_consumed: 0,
            emergency_overflows: 0,
            sdo_occupied: 0,
            identity_check: None,
            shutdown_deadline_ns: None,
            next_generation: 1,
            next_service_generation: 500,
        })
    }
}

pub struct MasterRuntime<
    'r,
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const IMAGE: usize = 2048,
    const SEGMENTS: usize = 4,
    const IO: usize = 16,
    const EVENTS: usize = 64,
    const SDO_REQUESTS: usize = 8,
    const SDO_BYTES: usize = 1024,
    const PDOS: usize = 512,
    const DATAGRAMS: usize = 16,
    const SLOTS: usize = 8,
    const FRAMES: usize = 4,
    const PLAN: usize = 16,
    const PDO_OPS: usize = 64,
    const SMS: usize = MAX_ESC_SYNC_MANAGERS,
    const FMMUS: usize = MAX_ESC_FMMUS,
> {
    product: &'r StaticProductConfig<'r, SLAVES, DOMAINS, AXES>,
    active: &'r ActivatedProduct<DOMAINS, PDOS, DATAGRAMS, SLOTS, FRAMES, PLAN, AXES>,
    procbuf: &'r ProcBuf<AXES, IO, DOMAINS, EVENTS>,
    startup: &'r mut StartupController<SLAVES>,
    sdo_bank: &'r mut SdoRequestBank<SLAVES, SDO_REQUESTS, SDO_BYTES>,
    domains: ScheduledDomainBank<'r, DOMAINS, SLOTS>,
    outputs: ScheduledAuxiliaryOutputs<'r, DOMAINS, SLOTS, FRAMES, PLAN>,
    owner: ScheduledProductionCycleOwner<'r, DOMAINS, SLOTS, MAX_PRODUCT_SLAVE_COPIES>,
    copy_image: SlaveCopyProcessImage<IMAGE>,
    io_output_image: [u8; IMAGE],
    motion_plan: FramePlan<PLAN>,
    primary_domain_id: u8,
    dc_enabled: bool,
    master: EthercatMaster<8, MAX_ETHERNET_FRAME_LEN>,
    dc: DcCyclicSync,
    dc_image: [u8; DC_IMAGE_LEN],
    scratch: [u8; MAX_ETHERNET_FRAME_LEN],
    controls: ControlRequestPool<8>,
    scheduler: ScheduledProductionServiceScheduler,
    guard: LifecycleGuard,
    event_cursor: LifecycleEventCursor,
    axes: Cia402AxisBank<AXES>,
    state_page: StatePage<AXES, IO, DOMAINS>,
    setpoint_guards: [CyclicSetpointGuard; AXES],
    cyclic_limits: [CyclicLimits; AXES],
    controlled_stop: Option<ControlledStopCycleState<AXES>>,
    max_stationary_velocities: [u32; AXES],
    fault_reset: FaultResetController,
    monitor: SlaveMonitorController<SLAVES>,
    state_request: StateRequestController,
    reconfigure: ReconfigureSlaveController<SLAVES, SMS, FMMUS, PDO_OPS>,
    reconfigure_borrowed_station: Option<u16>,
    recovery_diagnostics: ExplicitRecoveryDiagnostics<DEFAULT_RECOVERY_EVENTS>,
    register_requests: EscRegisterRequestController<8>,
    emergencies: SpscRing<CoeEmergencyEvent, DEFAULT_EMERGENCY_EVENTS>,
    emergencies_consumed: u64,
    emergency_overflows: u64,
    sdo_occupied: usize,
    identity_check: Option<DriveIdentityCheck<SLAVES>>,
    shutdown_deadline_ns: Option<u64>,
    next_generation: u16,
    next_service_generation: u16,
}

impl<
    'r,
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const IMAGE: usize,
    const SEGMENTS: usize,
    const IO: usize,
    const EVENTS: usize,
    const SDO_REQUESTS: usize,
    const SDO_BYTES: usize,
    const PDOS: usize,
    const DATAGRAMS: usize,
    const SLOTS: usize,
    const FRAMES: usize,
    const PLAN: usize,
    const PDO_OPS: usize,
    const SMS: usize,
    const FMMUS: usize,
>
    MasterRuntime<
        'r,
        SLAVES,
        DOMAINS,
        AXES,
        IMAGE,
        SEGMENTS,
        IO,
        EVENTS,
        SDO_REQUESTS,
        SDO_BYTES,
        PDOS,
        DATAGRAMS,
        SLOTS,
        FRAMES,
        PLAN,
        PDO_OPS,
        SMS,
        FMMUS,
    >
{
    fn alloc_service_generation(&mut self) -> u16 {
        let g = self.next_service_generation;
        self.next_service_generation = if self.next_service_generation == u16::MAX {
            1
        } else {
            self.next_service_generation + 1
        };
        g
    }

    pub const fn product(&self) -> &'r StaticProductConfig<'r, SLAVES, DOMAINS, AXES> {
        self.product
    }

    pub const fn active(
        &self,
    ) -> &'r ActivatedProduct<DOMAINS, PDOS, DATAGRAMS, SLOTS, FRAMES, PLAN, AXES> {
        self.active
    }

    pub const fn guard(&self) -> &LifecycleGuard {
        &self.guard
    }

    pub const fn startup(&self) -> &StartupController<SLAVES> {
        self.startup
    }

    pub const fn dc(&self) -> &DcCyclicSync {
        &self.dc
    }

    pub const fn dc_enabled(&self) -> bool {
        self.dc_enabled
    }

    pub const fn procbuf(&self) -> &'r ProcBuf<AXES, IO, DOMAINS, EVENTS> {
        self.procbuf
    }

    pub fn domain_input(&self, domain_id: u8) -> Option<&[u8]> {
        self.domains
            .domain::<IMAGE, SEGMENTS>(domain_id)
            .map(|d| d.input().as_slice())
    }

    pub fn domain_quality(&self, domain_id: u8) -> Option<DomainQuality> {
        self.domains
            .domain::<IMAGE, SEGMENTS>(domain_id)
            .map(|d| d.quality())
    }

    /// Read an unsigned TxPDO value from the committed Domain input image.
    pub fn read_input_pdo_unsigned(&self, pdo_index: usize) -> Result<u64, MasterIoError> {
        let pdo = self
            .product
            .pdos
            .get(pdo_index)
            .copied()
            .ok_or(MasterIoError::InvalidPdoIndex(pdo_index))?;
        let domain = self
            .domains
            .domain::<IMAGE, SEGMENTS>(pdo.domain_id)
            .ok_or(MasterIoError::DomainNotFound(pdo.domain_id))?;
        let entry = PdoEntry {
            index: pdo.request.index,
            subindex: pdo.request.subindex,
            bit_offset: pdo.bit_offset,
            bit_length: pdo.request.bit_length,
            signed: pdo.request.signed,
            direction: pdo.request.direction,
        };
        entry
            .read_unsigned(domain.input())
            .map_err(MasterIoError::Pdo)
    }

    /// Stage an unsigned RxPDO value on a pure-IO (`AXES == 0`) network without slave copies.
    pub fn write_io_output_pdo_unsigned(
        &mut self,
        pdo_index: usize,
        value: u64,
    ) -> Result<(), MasterIoError> {
        if AXES != 0 {
            return Err(MasterIoError::MotionAxesPresent);
        }
        if !self.active.slave_copy_plans().is_empty() {
            return Err(MasterIoError::SlaveCopiesActive);
        }
        let pdo = self
            .product
            .pdos
            .get(pdo_index)
            .copied()
            .ok_or(MasterIoError::InvalidPdoIndex(pdo_index))?;
        if pdo.request.direction != PdoDirection::Rx {
            return Err(MasterIoError::NotOutputPdo(pdo_index));
        }
        let domain_cfg = self
            .product
            .domains
            .iter()
            .find(|d| d.config.id == pdo.domain_id)
            .ok_or(MasterIoError::DomainNotFound(pdo.domain_id))?
            .config;
        let end = domain_cfg
            .process_image_offset
            .checked_add(domain_cfg.process_image_len)
            .ok_or(MasterIoError::DomainNotFound(pdo.domain_id))?;
        let slice = self
            .io_output_image
            .get_mut(domain_cfg.process_image_offset..end)
            .ok_or(MasterIoError::DomainNotFound(pdo.domain_id))?;
        let entry = PdoEntry {
            index: pdo.request.index,
            subindex: pdo.request.subindex,
            bit_offset: pdo.bit_offset,
            bit_length: pdo.request.bit_length,
            signed: false,
            direction: pdo.request.direction,
        };
        entry
            .write_unsigned(slice, value)
            .map_err(MasterIoError::Pdo)?;
        self.copy_image = SlaveCopyProcessImage::new(self.io_output_image);
        Ok(())
    }

    /// Gate desired CiA 402 targets against each axis's current verified PDS state:
    /// - `SwitchedOn`: seeds target from actual feedback (`actual_position`/`actual_velocity`/`actual_torque`)
    /// - `OperationEnabled`: forwards `desired[axis]`
    /// - any non-enabled state: returns `None` so controlword progression never injects a target jump
    pub fn stage_axis_targets(
        &self,
        desired: [Option<Cia402Target>; AXES],
    ) -> [Option<Cia402Target>; AXES] {
        let Some(domain) = self
            .domains
            .domain::<IMAGE, SEGMENTS>(self.primary_domain_id)
        else {
            return [None; AXES];
        };
        if !domain.quality().valid || !domain.quality().complete {
            return [None; AXES];
        }
        let image = domain.input();
        core::array::from_fn(|axis| {
            let mode = self.active.axis_modes()[axis];
            let input = self.active.axis_pdo_maps()[axis]
                .read_inputs_for(image, mode)
                .ok()?;
            match DriveState::from_statusword(input.statusword) {
                DriveState::SwitchedOn if desired[axis].is_some() => match mode {
                    OperatingMode::Csp => Some(Cia402Target::Position(input.actual_position?)),
                    OperatingMode::Csv => Some(Cia402Target::Velocity(input.actual_velocity?)),
                    OperatingMode::Cst => Some(Cia402Target::Torque(input.actual_torque?)),
                    OperatingMode::Unknown => None,
                },
                DriveState::OperationEnabled => desired[axis],
                _ => None,
            }
        })
    }

    /// Execute one complete bounded EtherCAT cycle (`RX -> services -> slave copies -> MLG/TX -> ProcBuf`).
    pub fn run_cycle<P: EthercatPort>(
        &mut self,
        port: &mut P,
        now_ns: u64,
        inputs: CycleInputs<AXES>,
    ) -> Result<MasterCycleOutcome<P::Error, DOMAINS>, MasterCycleError<P::Error, DOMAINS>> {
        self.run_cycle_at(port, now_ns, now_ns, inputs)
    }

    /// Anchor phase deadlines to the scheduled release. A late wakeup must
    /// not move the deadline forward. DC samples still use actual port time.
    pub fn run_cycle_at<P: EthercatPort>(
        &mut self,
        port: &mut P,
        release_ns: u64,
        now_ns: u64,
        mut inputs: CycleInputs<AXES>,
    ) -> Result<MasterCycleOutcome<P::Error, DOMAINS>, MasterCycleError<P::Error, DOMAINS>> {
        if self.shutdown_deadline_ns.is_some() || self.identity_check.is_some() {
            inputs.command_current = false;
            inputs.targets = [None; AXES];
        }
        let period = self.product.metadata.base_period_ns;
        let deadline = release_ns.saturating_add(self.product.metadata.deadline_ns);
        let observed_ns = now_ns.max(port.now_ns());
        if now_ns < release_ns || observed_ns >= deadline {
            const BUDGET_FAULT: u32 = 0x4255_0001;
            let cycle = self.master.cycle_number();
            self.guard
                .update_gate(GateId::Budget, false, cycle, BUDGET_FAULT);
            if self.guard.state() == LifecycleState::Active {
                let _ = self.guard.abort_active_cycle(cycle, BUDGET_FAULT);
            }
            self.guard.revoke_permit();
            return Err(MasterCycleError::InvalidRelease {
                release_ns,
                observed_ns,
                deadline_ns: deadline,
            });
        }
        let generation = self.next_generation;
        // Cyclic generations span all 16 bits, including zero. The next
        // receive must use precisely the generation armed by this TX.
        let next_generation = generation.wrapping_add(1);

        if self.shutdown_deadline_ns.is_none() && self.checking_identity() {
            self.submit_identity_field(observed_ns);
        }

        let report = {
            let mut services =
                ScheduledProductionServices::<SLAVES, SMS, FMMUS, PDO_OPS, SLAVES>::new(
                    Some(&mut *self.startup),
                    None,
                    None,
                    None,
                )
                .with_reconfigure_slave(&mut self.reconfigure)
                .with_state_request(&mut self.state_request)
                .with_runtime_sdo(&mut *self.sdo_bank)
                .with_slave_monitor(&mut self.monitor)
                .with_register_requests(&mut self.register_requests);
            self.scheduler
                .run_cycle(
                    &mut self.domains,
                    &mut self.master,
                    port,
                    &mut self.scratch,
                    &mut self.dc,
                    if self.dc_enabled {
                        &mut self.dc_image
                    } else {
                        &mut []
                    },
                    now_ns,
                    &mut self.controls,
                    &mut services,
                    generation,
                    deadline,
                    deadline,
                )
                .map_err(MasterCycleError::Service)?
        };

        self.next_generation = next_generation;
        if self.checking_identity() {
            self.poll_identity_field(port.now_ns(), report.received().report.wkc_mismatches);
        }

        // Return borrowed mailbox transport once reconfigure reaches a terminal state.
        if let Some(station) = self.reconfigure_borrowed_station
            && matches!(
                self.reconfigure.phase(),
                ReconfigureSlavePhase::Complete | ReconfigureSlavePhase::Faulted
            )
        {
            let state = self
                .reconfigure
                .take_mailbox_transport()
                .map_err(MasterCycleError::MailboxRelease)?;
            self.sdo_bank
                .return_transport_state(station, state)
                .map_err(MasterCycleError::MailboxReturn)?;
            self.reconfigure_borrowed_station = None;
        }

        if let Some(handle) = self.state_request.active_handle()
            && let Ok(status) = self.state_request.status(handle)
        {
            let _ = self.recovery_diagnostics.observe(
                report.received().report.cycle,
                now_ns,
                ExplicitRecoveryStatus::from(status),
            );
        }
        if let Some(handle) = self.startup.active_rescan_handle()
            && let Ok(status) = self.startup.rescan_status(handle)
        {
            let _ = self.recovery_diagnostics.observe(
                report.received().report.cycle,
                now_ns,
                ExplicitRecoveryStatus::from(status),
            );
        }
        if let Some(handle) = self.reconfigure.active_handle()
            && let Ok(status) = self.reconfigure.status(handle)
        {
            let _ = self.recovery_diagnostics.observe(
                report.received().report.cycle,
                now_ns,
                ExplicitRecoveryStatus::from(status),
            );
        }

        self.owner
            .complete_service_cycle_with_slave_copies(&self.domains, &report, &mut self.copy_image)
            .map_err(MasterCycleError::CycleOwner)?;

        if inputs.targets.iter().any(Option::is_some) {
            inputs.targets = self.stage_axis_targets(inputs.targets);
        }

        let cycle = report.received().report.cycle;
        self.state_page.sequence = cycle;
        let all_configured = self.startup.records().iter().all(|r| {
            r.online && r.configured && r.al_status.state == EthercatState::Op && !r.al_status.error
        });
        let drive_ready = if AXES == 0 {
            true
        } else {
            self.domains
                .domain::<IMAGE, SEGMENTS>(self.primary_domain_id)
                .is_some_and(|domain| {
                    domain.quality().valid
                        && domain.quality().complete
                        && self
                            .active
                            .axis_pdo_maps()
                            .iter()
                            .enumerate()
                            .all(|(axis, map)| {
                                map.read_inputs_for(domain.input(), self.active.axis_modes()[axis])
                                    .is_ok_and(|input| {
                                        !matches!(
                                            DriveState::from_statusword(input.statusword),
                                            DriveState::Fault
                                                | DriveState::FaultReactionActive
                                                | DriveState::Unknown
                                        ) && input.error_code == 0
                                            && input.actual_mode == self.active.axis_modes()[axis]
                                    })
                            })
                })
        };

        let other = OtherCycleFacts {
            platform_ready: inputs.platform_ready,
            coe_ready: self.startup.phase() == StartupPhase::Ready && all_configured,
            topology_valid: self.startup.phase() == StartupPhase::Ready && all_configured,
            drive_ready,
            command_current: inputs.command_current,
            supervisor_healthy: inputs.supervisor_healthy,
            external_safety_clear: inputs.external_safety_clear,
            deadline_met: inputs.deadline_met,
        };

        let primary_domain = self
            .domains
            .domain::<IMAGE, SEGMENTS>(self.primary_domain_id)
            .ok_or(MasterCycleError::MissingPrimaryDomain)?;

        let mut context = StopCycleContext {
            guard: &mut self.guard,
            bank: &mut self.axes,
            master: &mut self.master,
            port,
            domain: primary_domain,
            dc: &self.dc,
            buffer: self.procbuf,
            event_cursor: &mut self.event_cursor,
            state: &mut self.state_page,
            report: report.received().report,
            other,
            maps: self.active.axis_pdo_maps(),
            modes: self.active.axis_modes(),
            axis_policies: self.active.axis_policies(),
            max_stationary_velocities: &self.max_stationary_velocities,
            safe_process_image: self.copy_image.published(),
            shared_process_image: Some(self.copy_image.published_image()),
            plan: &self.motion_plan,
            next_generation: self.next_generation,
            deadline_ns: now_ns + 2 * period,
            now_ns,
            transition_time_ns: now_ns,
        };

        let stop_outcome = if matches!(
            self.fault_reset.status().phase,
            FaultResetPhase::Pending | FaultResetPhase::ZeroRequired
        ) {
            context
                .run_service_cycle_with_fault_reset_until(
                    &self.owner,
                    &self.domains,
                    &report,
                    self.primary_domain_id,
                    &self.outputs,
                    &mut self.fault_reset,
                    deadline,
                )
                .map_err(MasterCycleError::StopCycle)?
        } else if let Some(controlled) = self.controlled_stop.as_mut() {
            context
                .run_service_cycle_with_controlled_stop_until(
                    &self.domains,
                    &report,
                    self.primary_domain_id,
                    &self.outputs,
                    &inputs.targets,
                    &mut self.setpoint_guards,
                    &self.cyclic_limits,
                    controlled,
                    deadline,
                )
                .map_err(MasterCycleError::StopCycle)?
        } else {
            context
                .run_service_cycle_with_outputs_until(
                    &self.domains,
                    &report,
                    self.primary_domain_id,
                    &self.outputs,
                    &inputs.targets,
                    &mut self.setpoint_guards,
                    &self.cyclic_limits,
                    deadline,
                )
                .map_err(MasterCycleError::StopCycle)?
        };

        self.owner
            .settle_output(&self.outputs, &stop_outcome, now_ns + 2 * period)
            .map_err(MasterCycleError::CycleOwner)?;

        let (emergency_producer, _) = self.emergencies.split();
        for slave in self.product.slaves {
            if let Some(mailbox) = self.sdo_bank.mailbox(slave.station_address) {
                while let Some(event) = mailbox.pop_emergency() {
                    self.emergencies_consumed = self.emergencies_consumed.saturating_add(1);
                    if emergency_producer.push(event).is_err() {
                        self.emergency_overflows = self.emergency_overflows.saturating_add(1);
                    }
                }
            }
        }

        Ok(MasterCycleOutcome {
            cycle,
            generation,
            service_report: report,
            stop_outcome,
        })
    }

    // --- Lifecycle, Permit, Fault Reset, and Bounded Shutdown APIs ---

    pub fn request_motion_permit(
        &mut self,
        permit: MotionPermit,
        now_ns: u64,
    ) -> Result<LifecycleAction, LifecycleError> {
        if self.shutdown_deadline_ns.is_some() || self.identity_check.is_some() {
            return Err(LifecycleError::InvalidState);
        }
        self.guard
            .request_rearm(permit, self.master.cycle_number(), now_ns)
    }

    pub fn clear_lifecycle_fault(&mut self) -> Result<(), LifecycleError> {
        self.guard.clear_fault(self.master.cycle_number())
    }

    pub fn submit_fault_reset(
        &mut self,
        request: FaultResetRequest,
        now_ns: u64,
    ) -> Result<(), FaultResetError> {
        self.fault_reset.submit(&self.guard, request, now_ns)
    }

    pub fn fault_reset_status(&self) -> FaultResetStatus {
        self.fault_reset.status()
    }

    /// Revoke active motion command authority and begin bounded verified-stop shutdown.
    pub fn begin_shutdown(
        &mut self,
        now_ns: u64,
        deadline_ns: u64,
    ) -> Result<(), InvalidShutdownDeadline> {
        if deadline_ns <= now_ns {
            return Err(InvalidShutdownDeadline);
        }
        self.shutdown_deadline_ns = Some(deadline_ns);
        Ok(())
    }

    /// Advance one shutdown cycle and report whether verified stop has settled.
    pub fn step_shutdown<P: EthercatPort>(
        &mut self,
        port: &mut P,
        now_ns: u64,
    ) -> Result<MasterShutdownStatus, MasterShutdownError<P::Error, DOMAINS>> {
        let Some(deadline_ns) = self.shutdown_deadline_ns else {
            return Err(MasterShutdownError::NotStarted);
        };
        let _ = self
            .run_cycle(port, now_ns, CycleInputs::inhibited())
            .map_err(MasterShutdownError::Cycle)?;
        let state = self.guard.state();
        if !matches!(state, LifecycleState::Active | LifecycleState::Stopping) {
            if state == LifecycleState::FaultLatched
                && self.guard.latched_fault_code() == 0x5354_0001
            {
                return Err(MasterShutdownError::FaultedWithoutVerifiedStop {
                    state,
                    fault_code: self.guard.latched_fault_code(),
                });
            }
            return Ok(MasterShutdownStatus::Settled);
        }
        if now_ns >= deadline_ns {
            return Err(MasterShutdownError::DeadlineElapsed { state });
        }
        Ok(MasterShutdownStatus::Stopping { state })
    }

    // --- Bounded SDO APIs ---

    /// Opt into a diagnostic-only run. The timeout applies to each single
    /// 0x1018 upload. Motion permits stay disabled for the rest of this
    /// binding, including after a successful comparison. No requests are
    /// submitted until the next regular cycle.
    pub fn start_drive_identity_check(
        &mut self,
        timeout_ns: u64,
    ) -> Result<(), DriveIdentityStartError> {
        if self.identity_check.is_some() {
            return Err(DriveIdentityStartError::AlreadyStarted);
        }
        if self.shutdown_deadline_ns.is_some()
            || self.guard.permit().is_some()
            || !matches!(
                self.guard.state(),
                LifecycleState::Ready | LifecycleState::Qualifying
            )
            || self.startup.phase() != StartupPhase::Ready
            || self.reconfigure_borrowed_station.is_some()
            || self.state_request.active_handle().is_some()
        {
            return Err(DriveIdentityStartError::InvalidState);
        }
        self.identity_check = Some(DriveIdentityCheck::new(
            &self.product.slaves,
            self.startup.records(),
            timeout_ns,
        )?);
        Ok(())
    }

    pub const fn drive_identity_check(&self) -> Option<&DriveIdentityCheck<SLAVES>> {
        self.identity_check.as_ref()
    }

    fn checking_identity(&self) -> bool {
        self.identity_check
            .as_ref()
            .is_some_and(|check| !check.is_complete())
    }

    fn submit_identity_field(&mut self, now_ns: u64) {
        let Some(upload) = self
            .identity_check
            .as_mut()
            .and_then(|check| check.next(now_ns))
        else {
            return;
        };
        let result = self.submit_sdo_upload(
            upload.position,
            0x1018,
            upload.subindex,
            SdoAccess::Single,
            now_ns,
            upload.deadline_ns,
        );
        if let Some(check) = &mut self.identity_check {
            check.submitted(upload, result);
        }
    }

    fn poll_identity_field(&mut self, now_ns: u64, wkc_mismatches: usize) {
        let Some(pending) = self
            .identity_check
            .as_mut()
            .and_then(|check| check.poll(now_ns, wkc_mismatches))
        else {
            return;
        };
        let result = match self.sdo_status(pending.handle) {
            Err(error) => Err(DriveIdentityError::from(error)),
            Ok(status)
                if status.station_address != pending.station_address
                    || status.deadline_ns != pending.deadline_ns =>
            {
                Err(DriveIdentityError::Request(SdoRequestError::InvalidHandle))
            }
            Ok(status)
                if matches!(
                    status.phase,
                    SdoRequestPhase::Queued | SdoRequestPhase::Active
                ) =>
            {
                return;
            }
            Ok(_) => {
                let result = self
                    .sdo_result(pending.handle)
                    .map_err(DriveIdentityError::from)
                    .and_then(crate::identity::decode_upload);
                self.release_sdo(pending.handle)
                    .map_err(DriveIdentityError::Release)
                    .and(result)
            }
        };
        if let Some(check) = &mut self.identity_check {
            check.finish_field(result);
        }
    }

    pub fn submit_sdo_upload(
        &mut self,
        slave_position: u16,
        index: u16,
        subindex: u8,
        access: SdoAccess,
        now_ns: u64,
        deadline_ns: u64,
    ) -> Result<SdoRequestHandle, MasterSdoError> {
        let policy = self
            .product
            .sdo_access_policy(slave_position)
            .map_err(MasterSdoError::Policy)?;
        let station = self.product.slaves[usize::from(slave_position)].station_address;
        let handle = self
            .sdo_bank
            .submit_upload(
                station,
                index,
                subindex,
                access,
                policy,
                now_ns,
                deadline_ns,
            )
            .map_err(MasterSdoError::Request)?;
        self.sdo_occupied += 1;
        Ok(handle)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_sdo_download(
        &mut self,
        slave_position: u16,
        index: u16,
        subindex: u8,
        payload: &[u8],
        access: SdoAccess,
        now_ns: u64,
        deadline_ns: u64,
    ) -> Result<SdoRequestHandle, MasterSdoError> {
        let policy = self
            .product
            .sdo_access_policy(slave_position)
            .map_err(MasterSdoError::Policy)?;
        let station = self.product.slaves[usize::from(slave_position)].station_address;
        let handle = self
            .sdo_bank
            .submit_download(
                station,
                index,
                subindex,
                payload,
                access,
                policy,
                now_ns,
                deadline_ns,
            )
            .map_err(MasterSdoError::Request)?;
        self.sdo_occupied += 1;
        Ok(handle)
    }

    pub fn sdo_status(
        &self,
        handle: SdoRequestHandle,
    ) -> Result<SdoRequestStatus, SdoRequestError> {
        self.sdo_bank.status(handle)
    }

    pub fn sdo_result(&self, handle: SdoRequestHandle) -> Result<&[u8], SdoRequestError> {
        self.sdo_bank.result(handle)
    }

    pub fn release_sdo(&mut self, handle: SdoRequestHandle) -> Result<(), SdoRequestError> {
        self.sdo_bank.release(handle)?;
        self.sdo_occupied = self.sdo_occupied.saturating_sub(1);
        Ok(())
    }

    // --- Bounded State, Rescan, Reconfigure, and Register APIs ---

    pub fn request_slave_state(
        &mut self,
        position: u16,
        target: EthercatState,
        now_ns: u64,
        deadline_ns: u64,
    ) -> Result<StateRequestHandle, StateRequestError> {
        if self.checking_identity() {
            return Err(StateRequestError::Busy);
        }
        let generation = self.alloc_service_generation();
        self.startup.start_state_request(
            &mut self.state_request,
            position,
            target,
            generation,
            now_ns,
            deadline_ns,
        )
    }

    pub fn request_rescan(
        &mut self,
        now_ns: u64,
        deadline_ns: u64,
    ) -> Result<RescanHandle, RescanError> {
        if self.checking_identity() {
            return Err(RescanError::Busy);
        }
        let generation = self.alloc_service_generation();
        self.startup.start_rescan(generation, now_ns, deadline_ns)
    }

    pub fn request_reconfigure_slave(
        &mut self,
        position: u16,
        now_ns: u64,
        deadline_ns: u64,
        application_time_ns: u64,
    ) -> Result<ReconfigureSlaveHandle, MasterReconfigureError> {
        if self.checking_identity()
            || self.reconfigure_borrowed_station.is_some()
            || !matches!(
                self.reconfigure.phase(),
                ReconfigureSlavePhase::Idle
                    | ReconfigureSlavePhase::Complete
                    | ReconfigureSlavePhase::Faulted
            )
        {
            return Err(MasterReconfigureError::Busy);
        }
        let slave = self
            .product
            .slaves
            .iter()
            .copied()
            .find(|s| s.position == position)
            .ok_or(MasterReconfigureError::UnknownPosition(position))?;
        let mapping = self
            .product
            .build_mapping_for_slave::<SMS, FMMUS>(position, self.startup)
            .map_err(MasterReconfigureError::Mapping)?;
        let plan = self
            .product
            .build_reconfigure_slave_plan::<SMS, FMMUS, PDO_OPS>(position, slave.identity, mapping)
            .map_err(MasterReconfigureError::Plan)?;
        let need_mailbox = plan.mailbox.is_some();
        if need_mailbox {
            let token = self
                .sdo_bank
                .take_transport_state(slave.station_address)
                .map_err(MasterReconfigureError::SdoTransport)?;
            if let Err(err) = self
                .reconfigure
                .adopt_mailbox_transport(slave.station_address, token)
            {
                return Err(MasterReconfigureError::Mailbox(err));
            }
        }
        let generation = self.alloc_service_generation();
        match self.startup.start_reconfigure_slave(
            &mut self.reconfigure,
            plan,
            generation,
            now_ns,
            deadline_ns,
            application_time_ns,
        ) {
            Ok(handle) => {
                if need_mailbox {
                    self.reconfigure_borrowed_station = Some(slave.station_address);
                }
                Ok(handle)
            }
            Err(err) => {
                if need_mailbox && let Ok(token) = self.reconfigure.take_mailbox_transport() {
                    let _ = self
                        .sdo_bank
                        .return_transport_state(slave.station_address, token);
                }
                Err(MasterReconfigureError::Reconfigure(err))
            }
        }
    }

    pub fn recovery_status(&self, kind: ExplicitRecoveryKind) -> Option<ExplicitRecoveryStatus> {
        match kind {
            ExplicitRecoveryKind::StateRequest => self
                .state_request
                .active_handle()
                .and_then(|h| self.state_request.status(h).ok())
                .map(ExplicitRecoveryStatus::from),
            ExplicitRecoveryKind::Rescan => self
                .startup
                .active_rescan_handle()
                .and_then(|h| self.startup.rescan_status(h).ok())
                .map(ExplicitRecoveryStatus::from),
            ExplicitRecoveryKind::ReconfigureSlave => self
                .reconfigure
                .active_handle()
                .and_then(|h| self.reconfigure.status(h).ok())
                .map(ExplicitRecoveryStatus::from),
        }
    }

    pub fn recovery_result(&self, kind: ExplicitRecoveryKind) -> Option<ExplicitRecoveryResult> {
        match kind {
            ExplicitRecoveryKind::StateRequest => self
                .state_request
                .active_handle()
                .and_then(|h| self.state_request.result(h).ok())
                .map(ExplicitRecoveryResult::from),
            ExplicitRecoveryKind::Rescan => self
                .startup
                .active_rescan_handle()
                .and_then(|h| self.startup.rescan_result(h).ok())
                .map(ExplicitRecoveryResult::from),
            ExplicitRecoveryKind::ReconfigureSlave => self
                .reconfigure
                .active_handle()
                .and_then(|h| self.reconfigure.result(h).ok())
                .map(ExplicitRecoveryResult::from),
        }
    }

    pub fn submit_register_read(
        &mut self,
        station_address: u16,
        register_address: u16,
        length: usize,
        now_ns: u64,
        timeout_ns: u64,
    ) -> Result<EscRegisterRequestHandle, EscRegisterRequestError> {
        self.register_requests.submit_read(
            station_address,
            register_address,
            length,
            now_ns,
            timeout_ns,
        )
    }

    pub fn submit_register_write(
        &mut self,
        station_address: u16,
        register_address: u16,
        data: &[u8],
        now_ns: u64,
        timeout_ns: u64,
    ) -> Result<EscRegisterRequestHandle, EscRegisterRequestError> {
        self.register_requests.submit_write(
            station_address,
            register_address,
            data,
            now_ns,
            timeout_ns,
        )
    }

    pub fn register_request_status(
        &self,
        handle: EscRegisterRequestHandle,
    ) -> Result<EscRegisterRequestStatus, EscRegisterRequestError> {
        self.register_requests.status(handle)
    }

    pub fn register_request_data(
        &self,
        handle: EscRegisterRequestHandle,
    ) -> Result<&[u8], EscRegisterRequestError> {
        self.register_requests.data(handle)
    }

    pub fn release_register_request(
        &mut self,
        handle: EscRegisterRequestHandle,
    ) -> Result<(), EscRegisterRequestError> {
        self.register_requests.release(handle)
    }

    // --- Allocation-free Snapshot & Event Observation APIs ---

    pub fn snapshot(&self) -> MasterRuntimeSnapshot<DOMAINS> {
        let cycle = self.master.cycle_number();
        let all_slaves_configured = self.startup.records().iter().all(|r| {
            r.online && r.configured && r.al_status.state == EthercatState::Op && !r.al_status.error
        });
        let domains = core::array::from_fn(|i| {
            let id = self.product.domains[i].config.id;
            self.domain_quality(id).unwrap_or(DomainQuality::EMPTY)
        });
        MasterRuntimeSnapshot {
            cycle,
            lifecycle_state: self.guard.state(),
            gates_ready: self.guard.ready_gate_mask(cycle) & self.guard.required_mask()
                == self.guard.required_mask(),
            motion_permit_active: self.guard.permit().is_some(),
            latched_fault_code: self.guard.latched_fault_code(),
            transition_sequence: self.guard.transition_sequence(),
            startup_phase: self.startup.phase(),
            all_slaves_configured,
            dc_enabled: self.dc_enabled,
            dc_locked: self.dc.is_locked_for_cycle(cycle),
            domains,
            sdo_outstanding: self.sdo_occupied,
            emergencies_consumed: self.emergencies_consumed,
            lost_recovery_events: self.recovery_diagnostics.lost_events(),
            shutdown_active: self.shutdown_deadline_ns.is_some(),
        }
    }

    pub fn read_procbuf_state(&self) -> Option<StateSnapshot<AXES, IO, DOMAINS>> {
        self.procbuf.read_state()
    }

    pub fn pop_procbuf_event(&self) -> Option<ProcBufEvent> {
        self.procbuf.pop_event()
    }

    /// Drain one cyclic RX diagnostic, including the index and WKC evidence.
    pub fn pop_wire_event(&self) -> Option<esop_ethercat_core::EventRecord> {
        self.master.diagnostics().pop()
    }

    pub fn lost_wire_events(&self) -> usize {
        self.master.diagnostics().lost_events()
    }

    /// Latest paired AL/DL observations, separate from startup state.
    pub fn monitor_snapshots(&self) -> &[esop_ethercat_core::SlaveMonitorSnapshot] {
        self.monitor.snapshots()
    }

    pub const fn lost_monitor_events(&self) -> u64 {
        self.monitor.lost_events()
    }

    /// Overflow at the runtime's shared emergency queue, after mailbox delivery.
    pub const fn emergency_overflows(&self) -> u64 {
        self.emergency_overflows
    }

    pub fn pop_emergency(&self) -> Option<CoeEmergencyEvent> {
        let (_, consumer) = self.emergencies.split();
        consumer.pop()
    }

    pub const fn emergencies_consumed(&self) -> u64 {
        self.emergencies_consumed
    }

    pub fn pop_monitor_event(&mut self) -> Option<SlaveMonitorEvent> {
        self.monitor.pop_event()
    }

    pub fn pop_recovery_event(&self) -> Option<ExplicitRecoveryDiagnosticEvent> {
        self.recovery_diagnostics.pop()
    }
}

impl<
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const IMAGE: usize,
    const SEGMENTS: usize,
    const IO: usize,
    const EVENTS: usize,
    const SDO_REQUESTS: usize,
    const SDO_BYTES: usize,
    const PDOS: usize,
    const DATAGRAMS: usize,
    const SLOTS: usize,
    const FRAMES: usize,
    const PLAN: usize,
    const PDO_OPS: usize,
    const SMS: usize,
    const FMMUS: usize,
>
    MasterRuntime<
        '_,
        SLAVES,
        DOMAINS,
        AXES,
        IMAGE,
        SEGMENTS,
        IO,
        EVENTS,
        SDO_REQUESTS,
        SDO_BYTES,
        PDOS,
        DATAGRAMS,
        SLOTS,
        FRAMES,
        PLAN,
        PDO_OPS,
        SMS,
        FMMUS,
    >
{
    pub fn count_outstanding_sdo(&self, handles: &[Option<SdoRequestHandle>]) -> usize {
        handles
            .iter()
            .flatten()
            .filter(|h| {
                self.sdo_bank.status(**h).is_ok_and(|s| {
                    matches!(s.phase, SdoRequestPhase::Queued | SdoRequestPhase::Active)
                })
            })
            .count()
    }
}
