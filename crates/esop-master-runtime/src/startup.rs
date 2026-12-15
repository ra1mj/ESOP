//! Phased allocation-free master startup (`MasterStartup` -> `MasterReady`).

use crate::{
    DC_IMAGE_LEN, DEFAULT_DC_DATAGRAM_INDEX, DEFAULT_MONITOR_DATAGRAM_INDEX, DEFAULT_STATION_BASE,
    MasterDcSyncWindow, build_cyclic_dc, configure_dc_window, select_control_pool,
};
use esop_ethercat_core::wire::MAX_ETHERNET_FRAME_LEN;
use esop_ethercat_core::{
    ControlError, ControlRequestPool, ControlRxConsumer, CycleError, CycleReport, DatagramPlan,
    DcClockConfig, DcClockController, DcClockError, DcCyclicError, DcCyclicSync, DcSyncConfig,
    DcSyncController, DcSyncError, Domain, DomainError, DomainRegistryError, DomainSegment,
    EthercatMaster, EthercatPort, EthercatState, FramePlan, FramePlanSet, FramePlanSetError,
    FramePoolError, MAX_ESC_FMMUS, MAX_ESC_SYNC_MANAGERS, MappingConfigController,
    MappingConfigPhase, MasterConfig, PdoConfigBatch, PdoConfigBatchError, PlanError, RequestState,
    RxSlotState, ScheduleDomain, ScheduleError, ScheduleTable, ScheduledDomainBank,
    ScheduledDomainError, ScheduledPdoConfiguration, ScheduledProcessImageDomainEntry,
    ScheduledProcessInputEntry, ScheduledProcessInputPlanError, ScheduledProcessInputs,
    ScheduledProcessTxError, ScheduledProductionServiceCycleError, ScheduledProductionServiceFault,
    ScheduledProductionServiceScheduler, ScheduledProductionServices, SdoRequestBank,
    SdoRequestError, SlaveCopyProcessImage, StartupConfig, StartupConfigurationServices,
    StartupController, StartupError, StartupPhase, WatchdogController, WatchdogControllerConfig,
    WatchdogError,
};
use esop_procbuf::ProcBuf;
use esop_product_config::{
    ActivatedProduct, ProductActivationError, ProductMappingError, ProductPdoBatchError,
    ProductStartupError, StaticProductConfig,
};

pub const DEFAULT_MAX_CONTROL_EXCLUSIONS: usize = 96;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MasterStartupConfig {
    pub station_base: u16,
    pub destination_mac: [u8; 6],
    pub source_mac: [u8; 6],
    pub dc_datagram_index: u8,
    /// When enabled, both the reference clock and the broadcast difference
    /// must lock before the lifecycle guard admits motion. Requires a DC product.
    pub dc_sync_window: Option<MasterDcSyncWindow>,
    pub monitor_datagram_index: u8,
    pub configuration_timeout_ns: u64,
    pub request_timeout_ns: u64,
    pub rx_poll_limit: u16,
    /// Extra non-blocking polls while a cyclic response is still on the wire.
    pub rx_empty_retries: u16,
    /// Extra empty polls during PREOP configuration. Nonzero opts into a
    /// bounded wait for all same-generation process and DC responses up to
    /// the existing configuration step deadline. No request is retransmitted.
    pub configuration_rx_empty_retries: u16,
}

impl MasterStartupConfig {
    pub(crate) fn engine_config(self) -> MasterConfig {
        MasterConfig {
            rx_empty_retries: self.rx_empty_retries,
            ..MasterConfig::new(self.destination_mac, self.source_mac)
        }
    }

    pub const fn new() -> Self {
        Self {
            station_base: DEFAULT_STATION_BASE,
            destination_mac: [0xff; 6],
            source_mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
            dc_datagram_index: DEFAULT_DC_DATAGRAM_INDEX,
            dc_sync_window: None,
            monitor_datagram_index: DEFAULT_MONITOR_DATAGRAM_INDEX,
            configuration_timeout_ns: 10_000_000_000,
            request_timeout_ns: 20_000_000,
            rx_poll_limit: 128,
            rx_empty_retries: 0,
            configuration_rx_empty_retries: 0,
        }
    }

    /// Non-blocking AF_PACKET defaults. Configuration receives have their
    /// own retry limit, independent of the shorter active-cycle RX budget.
    pub const fn linux_raw() -> Self {
        Self {
            rx_empty_retries: 128,
            configuration_rx_empty_retries: 4096,
            ..Self::new()
        }
    }
}

impl Default for MasterStartupConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MasterStartupPhase {
    PreConfiguration,
    Configuring,
    Ready,
    Faulted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MasterStartupStep {
    Idle,
    ActionCompleted,
    ConfigurationCycle,
    Ready,
}

#[derive(Debug)]
pub enum MasterStartupError<E, const DOMAINS: usize = 1> {
    InvalidProductShape,
    MissingPrimaryDomain,
    ProductStartup(ProductStartupError),
    Startup(StartupError),
    Control(ControlError),
    BuildControl(CycleError<core::convert::Infallible>),
    Engine(CycleError<E>),
    FramePool(FramePoolError),
    Plan(PlanError),
    FramePlanSet(FramePlanSetError),
    Domain(DomainError),
    DomainRegistry(DomainRegistryError),
    Schedule(ScheduleError),
    ScheduledDomain(ScheduledDomainError),
    ProcessInputPlan(ScheduledProcessInputPlanError),
    ProcessTx(ScheduledProcessTxError),
    PdoBatchPlan(ProductPdoBatchError),
    PdoBatch(PdoConfigBatchError),
    Watchdog(WatchdogError),
    DcClock(DcClockError),
    DcSync(DcSyncError),
    DcCyclic(DcCyclicError),
    DcWindowTopologyMismatch {
        position: u16,
    },
    MissingDcTopology,
    Mapping(ProductMappingError),
    RxValidation(CycleReport),
    Port(E),
    ConfigurationService(ScheduledProductionServiceCycleError<E, DOMAINS>),
    ConfigurationFault(ScheduledProductionServiceFault),
    ConfigurationInhibitedTx,
    ConfigurationRx {
        generation: u16,
        pending_index: Option<u8>,
        deadline_ns: u64,
        finished_ns: u64,
        report: CycleReport,
        dc_error: Option<DcCyclicError>,
    },
    NotReady(StartupPhase),
    LeftControlInFlight(usize),
    Activation(ProductActivationError),
    SdoBinding(SdoRequestError),
    Stalled {
        startup_phase: StartupPhase,
        mapping_phase: MappingConfigPhase,
    },
}

pub struct MasterStartup<
    'p,
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const IMAGE: usize = 2048,
    const PDO_OPS: usize = 64,
    const SLOTS: usize = 8,
    const FRAMES: usize = 4,
    const PLAN: usize = 16,
    const SEGMENTS: usize = 4,
    const SMS: usize = MAX_ESC_SYNC_MANAGERS,
    const FMMUS: usize = MAX_ESC_FMMUS,
> {
    product: &'p StaticProductConfig<'p, SLAVES, DOMAINS, AXES>,
    boot_id: u64,
    config: MasterStartupConfig,
    startup: StartupController<SLAVES>,
    master: EthercatMaster<8, MAX_ETHERNET_FRAME_LEN>,
    controls: ControlRequestPool<8>,
    scheduler: ScheduledProductionServiceScheduler,
    dc: DcCyclicSync,
    dc_enabled: bool,
    has_pdo_service: bool,
    has_watchdog_service: bool,
    configuration_initialized: bool,
    pdo: PdoConfigBatch<SLAVES, PDO_OPS>,
    watchdog: WatchdogController<SLAVES>,
    clocks: DcClockController<SLAVES>,
    sync: DcSyncController<SLAVES>,
    mapping_controller: MappingConfigController<SMS, FMMUS>,
    mapping_index: usize,
    next_generation: u16,
    wire_actions: u64,
    faulted: bool,
}

impl<
    'p,
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const IMAGE: usize,
    const PDO_OPS: usize,
    const SLOTS: usize,
    const FRAMES: usize,
    const PLAN: usize,
    const SEGMENTS: usize,
    const SMS: usize,
    const FMMUS: usize,
>
    MasterStartup<
        'p,
        SLAVES,
        DOMAINS,
        AXES,
        IMAGE,
        PDO_OPS,
        SLOTS,
        FRAMES,
        PLAN,
        SEGMENTS,
        SMS,
        FMMUS,
    >
{
    pub fn start<E>(
        product: &'p StaticProductConfig<'p, SLAVES, DOMAINS, AXES>,
        boot_id: u64,
        now_ns: u64,
        config: MasterStartupConfig,
    ) -> Result<Self, MasterStartupError<E, DOMAINS>> {
        if SLAVES == 0 || SLAVES > u16::MAX as usize || DOMAINS == 0 || AXES > 32 || boot_id == 0 {
            return Err(MasterStartupError::InvalidProductShape);
        }
        let (dc, dc_enabled) = build_cyclic_dc(product, config.dc_datagram_index)
            .map_err(MasterStartupError::ProductStartup)?;
        let dc =
            configure_dc_window(dc, config.dc_sync_window).map_err(MasterStartupError::DcCyclic)?;
        let pdo_plan = product
            .build_generated_pdo_configuration_batch::<SLAVES, PDO_OPS>()
            .map_err(MasterStartupError::PdoBatchPlan)?;
        let watchdog_plan = product
            .watchdog_plan()
            .map_err(MasterStartupError::ProductStartup)?;
        let has_pdo_service = !pdo_plan.is_empty();
        let has_watchdog_service = !watchdog_plan.is_empty();

        let mut services = StartupConfigurationServices::new().with_mapping();
        if has_pdo_service {
            services = services.with_pdo_configuration();
        }
        if has_watchdog_service {
            services = services.with_watchdog_configuration();
        }
        if dc_enabled {
            services = services
                .with_dc_clock_configuration()
                .with_dc_sync_configuration();
        }

        let mut startup = StartupController::<SLAVES>::new(config.station_base);
        let mut startup_cfg =
            StartupConfig::new(EthercatState::Op).with_configuration_services(services);
        startup_cfg.request_timeout_ns = config.request_timeout_ns;
        product
            .start_startup(&mut startup, 1, now_ns, startup_cfg)
            .map_err(MasterStartupError::ProductStartup)?;

        let controls = select_control_pool(product, &dc, config.monitor_datagram_index)
            .map_err(MasterStartupError::Control)?;

        let master = EthercatMaster::<8, MAX_ETHERNET_FRAME_LEN>::new_with_bus_transit_count(
            config.engine_config(),
            SLAVES as u16,
        );

        Ok(Self {
            product,
            boot_id,
            config,
            startup,
            master,
            controls,
            scheduler: ScheduledProductionServiceScheduler::new(),
            dc,
            dc_enabled,
            has_pdo_service,
            has_watchdog_service,
            configuration_initialized: false,
            pdo: PdoConfigBatch::new(),
            watchdog: WatchdogController::new(),
            clocks: DcClockController::new(),
            sync: DcSyncController::new(),
            mapping_controller: MappingConfigController::new(),
            mapping_index: 0,
            next_generation: 1,
            wire_actions: 0,
            faulted: false,
        })
    }

    pub fn phase(&self) -> MasterStartupPhase {
        if self.faulted || self.startup.phase() == StartupPhase::Faulted {
            MasterStartupPhase::Faulted
        } else if self.startup.phase() == StartupPhase::Ready {
            MasterStartupPhase::Ready
        } else if self.configuration_initialized
            || self.startup.phase() == StartupPhase::AwaitingConfiguration
        {
            MasterStartupPhase::Configuring
        } else {
            MasterStartupPhase::PreConfiguration
        }
    }

    pub const fn wire_actions(&self) -> u64 {
        self.wire_actions
    }

    pub const fn startup_controller(&self) -> &StartupController<SLAVES> {
        &self.startup
    }

    /// Drive startup to `Ready` using caller-controlled virtual or wall-clock advancement.
    pub fn run_until_ready<P: EthercatPort>(
        &mut self,
        port: &mut P,
        max_steps: u32,
        mut advance_ns: impl FnMut(&mut P, u64) -> Result<(), P::Error>,
    ) -> Result<u64, MasterStartupError<P::Error, DOMAINS>> {
        if self.faulted {
            return Err(MasterStartupError::NotReady(StartupPhase::Faulted));
        }
        let mut used_steps = 0u32;
        while used_steps < max_steps
            && !self.configuration_initialized
            && self.startup.phase() != StartupPhase::AwaitingConfiguration
        {
            if self.startup.phase() == StartupPhase::Ready {
                return Ok(self.wire_actions);
            }
            advance_ns(port, 10_000).map_err(MasterStartupError::Port)?;
            let _ = self.step_pre_configuration(port, &mut advance_ns)?;
            used_steps += 1;
        }
        if self.startup.phase() == StartupPhase::Ready {
            return Ok(self.wire_actions);
        }
        if !self.configuration_initialized
            && self.startup.phase() != StartupPhase::AwaitingConfiguration
        {
            return Err(MasterStartupError::Stalled {
                startup_phase: self.startup.phase(),
                mapping_phase: self.mapping_controller.phase(),
            });
        }
        self.run_configuration_until_ready(port, max_steps - used_steps, &mut advance_ns)
    }

    /// Execute one bounded pre-configuration wire step before the PREOP barrier.
    pub fn step_pre_configuration_with_poll<P: EthercatPort>(
        &mut self,
        port: &mut P,
        mut poll_wait: impl FnMut(&mut P, u64) -> Result<(), P::Error>,
    ) -> Result<MasterStartupStep, MasterStartupError<P::Error, DOMAINS>> {
        if self.faulted {
            return Err(MasterStartupError::NotReady(StartupPhase::Faulted));
        }
        if self.startup.phase() == StartupPhase::Ready {
            return Ok(MasterStartupStep::Ready);
        }
        self.step_pre_configuration(port, &mut poll_wait)
    }

    fn step_pre_configuration<P: EthercatPort>(
        &mut self,
        port: &mut P,
        poll_wait: &mut impl FnMut(&mut P, u64) -> Result<(), P::Error>,
    ) -> Result<MasterStartupStep, MasterStartupError<P::Error, DOMAINS>> {
        let now = port.now_ns();
        let action = match self.startup.next_action(now) {
            Ok(Some(action)) => action,
            Ok(None) => {
                if self.startup.phase() == StartupPhase::Ready {
                    return Ok(MasterStartupStep::Ready);
                }
                return Ok(MasterStartupStep::Idle);
            }
            Err(err) => {
                self.faulted = true;
                return Err(MasterStartupError::Startup(err));
            }
        };
        let request = self
            .startup
            .enqueue_pending(&mut self.controls)
            .map_err(|e| {
                self.faulted = true;
                MasterStartupError::Control(e)
            })?;
        let frame = self
            .master
            .acquire_frame(action.generation(), action.deadline_ns())
            .map_err(|e| {
                self.faulted = true;
                MasterStartupError::FramePool(e)
            })?;
        if let Err(err) = self
            .master
            .build_control_request(&mut self.controls, request, frame)
        {
            let _ = self.master.release_unarmed_frame(frame);
            self.faulted = true;
            return Err(MasterStartupError::BuildControl(err));
        }
        self.master.submit_frame(port, frame).map_err(|err| {
            self.faulted = true;
            MasterStartupError::Engine(err)
        })?;
        let mut scratch = [0u8; MAX_ETHERNET_FRAME_LEN];
        for _ in 0..self.config.rx_poll_limit {
            let report = self
                .master
                .cycle_receive_with_consumer(
                    port,
                    &mut scratch,
                    action.generation(),
                    &mut ControlRxConsumer::new(&mut self.controls),
                )
                .map_err(|err| {
                    self.faulted = true;
                    MasterStartupError::Engine(err)
                })?;
            if report.corrupt_frames != 0
                || report.wkc_mismatches != 0
                || report.consumer_rejections != 0
            {
                self.faulted = true;
                return Err(MasterStartupError::RxValidation(report));
            }
            if matches!(
                self.controls.get(request).map(|r| r.state),
                Some(RequestState::Complete | RequestState::Failed)
            ) {
                break;
            }
            poll_wait(port, 1_000).map_err(|err| {
                self.faulted = true;
                MasterStartupError::Port(err)
            })?;
            self.controls.expire_in_flight(port.now_ns());
        }
        self.startup
            .accept_completed(&mut self.controls, request, port.now_ns())
            .map_err(|err| {
                self.faulted = true;
                MasterStartupError::Startup(err)
            })?;
        self.wire_actions += 1;
        Ok(if self.startup.phase() == StartupPhase::Ready {
            MasterStartupStep::Ready
        } else {
            MasterStartupStep::ActionCompleted
        })
    }
}

impl<
    'p,
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const IMAGE: usize,
    const PDO_OPS: usize,
    const SLOTS: usize,
    const FRAMES: usize,
    const PLAN: usize,
    const SEGMENTS: usize,
    const SMS: usize,
    const FMMUS: usize,
>
    MasterStartup<
        'p,
        SLAVES,
        DOMAINS,
        AXES,
        IMAGE,
        PDO_OPS,
        SLOTS,
        FRAMES,
        PLAN,
        SEGMENTS,
        SMS,
        FMMUS,
    >
{
    fn init_configuration<E>(
        &mut self,
        now_ns: u64,
        step_budget_ns: u64,
    ) -> Result<(), MasterStartupError<E, DOMAINS>> {
        if self.controls.in_use() != 0 {
            self.faulted = true;
            return Err(MasterStartupError::LeftControlInFlight(
                self.controls.in_use(),
            ));
        }
        let mut engine = self.config.engine_config();
        if self.config.configuration_rx_empty_retries != 0 {
            engine.rx_empty_retries = self.config.configuration_rx_empty_retries;
            engine.rx_budget_ns = step_budget_ns;
        }
        self.master = EthercatMaster::<8, MAX_ETHERNET_FRAME_LEN>::new_with_bus_transit_count(
            engine,
            SLAVES as u16,
        );
        if self.has_pdo_service {
            let batch_plan = self
                .product
                .build_generated_pdo_configuration_batch::<SLAVES, PDO_OPS>()
                .map_err(MasterStartupError::PdoBatchPlan)?;
            self.pdo
                .start(
                    batch_plan,
                    10,
                    now_ns,
                    self.config.configuration_timeout_ns,
                    self.config.request_timeout_ns,
                )
                .map_err(MasterStartupError::PdoBatch)?;
        }
        if self.has_watchdog_service {
            let watchdog_plan = self
                .product
                .watchdog_plan()
                .map_err(MasterStartupError::ProductStartup)?;
            self.watchdog
                .start(WatchdogControllerConfig::new(), &watchdog_plan, 20, now_ns)
                .map_err(MasterStartupError::Watchdog)?;
        }
        if self.dc_enabled {
            let topology = *self
                .startup
                .dc_topology()
                .ok_or(MasterStartupError::MissingDcTopology)?;
            if self.config.dc_sync_window.is_some() {
                for slave in &self.product.slaves {
                    if !topology
                        .slave(slave.position)
                        .is_some_and(|observed| observed.system_time_capable == slave.dc_required)
                    {
                        self.faulted = true;
                        return Err(MasterStartupError::DcWindowTopologyMismatch {
                            position: slave.position,
                        });
                    }
                }
            }
            self.clocks
                .start(DcClockConfig::new(), &topology, 30, now_ns, now_ns)
                .map_err(MasterStartupError::DcClock)?;
            let sync_plan = self
                .product
                .dc_sync_plan()
                .map_err(MasterStartupError::ProductStartup)?;
            self.sync
                .start(DcSyncConfig::new(), &sync_plan, &topology, 40, now_ns)
                .map_err(MasterStartupError::DcSync)?;
        }
        self.mapping_index = 0;
        let first_pos = self.product.slaves[0].position;
        let table = self
            .product
            .build_mapping_for_slave::<SMS, FMMUS>(first_pos, &self.startup)
            .map_err(MasterStartupError::Mapping)?;
        self.startup
            .start_mapping_for_position(
                first_pos,
                &mut self.mapping_controller,
                50,
                now_ns,
                self.config.configuration_timeout_ns,
                self.config.request_timeout_ns,
                &table,
            )
            .map_err(MasterStartupError::Startup)?;
        self.next_generation = 1;
        self.configuration_initialized = true;
        Ok(())
    }

    fn run_configuration_until_ready<P: EthercatPort>(
        &mut self,
        port: &mut P,
        remaining_steps: u32,
        advance_ns: &mut impl FnMut(&mut P, u64) -> Result<(), P::Error>,
    ) -> Result<u64, MasterStartupError<P::Error, DOMAINS>> {
        let budget = self.product.metadata.deadline_ns.max(900_000);
        if !self.configuration_initialized {
            self.init_configuration(port.now_ns(), budget)?;
        }
        let configured_schedule = self.product.domains.map(|d| ScheduleDomain {
            id: d.config.id,
            period_ticks: d.config.period_ticks,
            phase_ticks: d.config.phase_ticks,
        });
        let schedule = ScheduleTable::<DOMAINS, SLOTS>::build(
            self.product.metadata.base_period_ns,
            &configured_schedule,
        )
        .map_err(MasterStartupError::Schedule)?;
        let mut domain_storage: [Domain<IMAGE, SEGMENTS>; DOMAINS] =
            core::array::from_fn(|i| Domain::new(self.product.domains[i].config.logical_address));
        let mut plans: [FramePlanSet<FRAMES, PLAN>; DOMAINS] =
            core::array::from_fn(|_| FramePlanSet::new());
        for entry in self.product.datagrams {
            let slot = self
                .product
                .domains
                .iter()
                .position(|d| d.config.id == entry.domain_id)
                .ok_or(MasterStartupError::InvalidProductShape)?;
            let spec = entry.spec;
            domain_storage[slot]
                .add_segment(DomainSegment {
                    datagram_index: spec.index,
                    input_offset: spec.payload_offset,
                    len: spec.payload_len,
                    expected_wkc: spec.expected_wkc,
                })
                .map_err(MasterStartupError::Domain)?;
            plans[slot]
                .push(DatagramPlan {
                    command: spec.command,
                    index: spec.index,
                    address: spec.address,
                    payload_offset: self.product.domains[slot].config.process_image_offset
                        + spec.payload_offset,
                    payload_len: spec.payload_len,
                    expected_wkc: spec.expected_wkc,
                })
                .map_err(MasterStartupError::FramePlanSet)?;
        }
        let mut idx = 0usize;
        let entries = domain_storage.each_mut().map(|domain| {
            let cfg = self.product.domains[idx].config;
            idx += 1;
            ScheduledProcessImageDomainEntry {
                id: cfg.id,
                process_image_offset: cfg.process_image_offset,
                domain,
            }
        });
        let mut domains = ScheduledDomainBank::new_with_process_image_offsets(&schedule, entries)
            .map_err(MasterStartupError::ScheduledDomain)?;

        let inhibited = [0u8; IMAGE];
        let mut scratch = [0u8; MAX_ETHERNET_FRAME_LEN];
        let mut dc_image = [0u8; DC_IMAGE_LEN];
        let step_delta = (self.product.metadata.base_period_ns / 10).max(10_000);
        for _ in 0..remaining_steps {
            if self.startup.phase() == StartupPhase::Ready {
                return Ok(self.wire_actions);
            }
            if self.mapping_controller.phase() == MappingConfigPhase::Complete
                && self.mapping_index + 1 < SLAVES
            {
                self.mapping_index += 1;
                let slave_pos = self.product.slaves[self.mapping_index].position;
                let table = self
                    .product
                    .build_mapping_for_slave::<SMS, FMMUS>(slave_pos, &self.startup)
                    .map_err(|e| {
                        self.faulted = true;
                        MasterStartupError::Mapping(e)
                    })?;
                self.startup
                    .start_mapping_for_position(
                        slave_pos,
                        &mut self.mapping_controller,
                        50u16.wrapping_add(self.mapping_index as u16),
                        port.now_ns(),
                        self.config.configuration_timeout_ns,
                        self.config.request_timeout_ns,
                        &table,
                    )
                    .map_err(|e| {
                        self.faulted = true;
                        MasterStartupError::Startup(e)
                    })?;
            }

            advance_ns(port, step_delta).map_err(MasterStartupError::Port)?;
            let now = port.now_ns();
            let deadline_ns = now.saturating_add(budget);
            let generation = self.next_generation;
            self.next_generation = if self.next_generation == u16::MAX {
                1
            } else {
                self.next_generation + 1
            };

            if self.mapping_index + 1 == SLAVES
                && self.mapping_controller.phase() == MappingConfigPhase::Complete
            {
                let inputs = ScheduledProcessInputs::new(
                    &domains,
                    &schedule,
                    core::array::from_fn(|i| ScheduledProcessInputEntry {
                        id: self.product.domains[i].config.id,
                        image: &inhibited,
                        plans: &plans[i],
                    }),
                )
                .map_err(MasterStartupError::ProcessInputPlan)?;
                let process = domains
                    .submit_due_process_inputs(
                        &inputs,
                        &mut self.master,
                        port,
                        generation,
                        deadline_ns,
                        deadline_ns,
                    )
                    .map_err(MasterStartupError::ProcessTx)?;
                if process.failure.is_some() {
                    self.faulted = true;
                    return Err(MasterStartupError::ConfigurationInhibitedTx);
                }
            }

            let mut services =
                ScheduledProductionServices::<SLAVES, SMS, FMMUS, PDO_OPS, SLAVES>::new(
                    Some(&mut self.startup),
                    Some(&mut self.mapping_controller),
                    None,
                    None,
                );
            if self.has_pdo_service {
                services = services
                    .with_pdo_configuration(ScheduledPdoConfiguration::batch(&mut self.pdo));
            }
            if self.has_watchdog_service {
                services = services.with_watchdog_configuration(&mut self.watchdog);
            }
            if self.dc_enabled {
                services = services
                    .with_dc_clock_configuration(&mut self.clocks)
                    .with_dc_sync_configuration(&mut self.sync);
            }

            if self.config.configuration_rx_empty_retries != 0 {
                self.master.limit_next_polled_rx(deadline_ns);
            }
            let report = self
                .scheduler
                .run_cycle(
                    &mut domains,
                    &mut self.master,
                    port,
                    &mut scratch,
                    &mut self.dc,
                    if self.dc_enabled {
                        &mut dc_image
                    } else {
                        &mut []
                    },
                    now,
                    &mut self.controls,
                    &mut services,
                    generation,
                    deadline_ns,
                    deadline_ns,
                )
                .map_err(|e| {
                    self.faulted = true;
                    MasterStartupError::ConfigurationService(e)
                })?;
            if let Some(fault) = report.fault() {
                self.faulted = true;
                return Err(MasterStartupError::ConfigurationFault(fault));
            }
            if self.config.configuration_rx_empty_retries != 0 {
                // PDO outputs may legitimately have zero WKC before OP.
                // Distinguish that response from a missing frame. Only the
                // service FSM may settle an independent mailbox/control lease.
                let pending_index = self
                    .product
                    .datagrams
                    .iter()
                    .map(|d| d.spec.index)
                    .chain(self.dc_enabled.then_some(self.config.dc_datagram_index))
                    .chain(
                        self.config
                            .dc_sync_window
                            .map(|window| window.datagram_index),
                    )
                    .find(|&index| {
                        let entry = self.master.rx_entry(index);
                        entry.state == RxSlotState::Armed && entry.generation == generation
                    });
                let rx = report.received();
                let finished_ns = port.now_ns();
                if pending_index.is_some()
                    || rx.dc_result.is_err()
                    || rx.transport_error.is_some()
                    || rx.report.link_down
                    || !report.post_receive_deadline_met()
                    || finished_ns >= deadline_ns
                {
                    self.faulted = true;
                    return Err(MasterStartupError::ConfigurationRx {
                        generation,
                        pending_index,
                        deadline_ns,
                        finished_ns,
                        report: rx.report,
                        dc_error: rx.dc_result.err(),
                    });
                }
            }
            self.wire_actions += 1;
        }

        if self.startup.phase() == StartupPhase::Ready {
            Ok(self.wire_actions)
        } else {
            Err(MasterStartupError::Stalled {
                startup_phase: self.startup.phase(),
                mapping_phase: self.mapping_controller.phase(),
            })
        }
    }

    pub fn finish<
        const SDO_REQUESTS: usize,
        const SDO_BYTES: usize,
        const IO: usize,
        const EVENTS: usize,
        const PDOS: usize,
        const DATAGRAMS: usize,
    >(
        mut self,
        procbuf: &ProcBuf<AXES, IO, DOMAINS, EVENTS>,
    ) -> Result<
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
        >,
        MasterStartupError<(), DOMAINS>,
    > {
        if self.faulted {
            return Err(MasterStartupError::NotReady(StartupPhase::Faulted));
        }
        if self.startup.phase() != StartupPhase::Ready {
            return Err(MasterStartupError::NotReady(self.startup.phase()));
        }
        if self.controls.in_use() != 0 {
            return Err(MasterStartupError::LeftControlInFlight(
                self.controls.in_use(),
            ));
        }
        let active = self
            .product
            .activate::<IO, EVENTS, PDOS, DATAGRAMS, SLOTS, FRAMES, PLAN>(
                self.product.metadata.config_sha256,
                self.startup.records(),
                procbuf,
                self.boot_id,
            )
            .map_err(MasterStartupError::Activation)?
            // build_domain_storage installs all product datagrams as segments.
            .with_full_domain_copy_wkc();

        let mut sdo_bank = SdoRequestBank::<SLAVES, SDO_REQUESTS, SDO_BYTES>::new();
        for (slot, slave) in self.product.slaves.iter().enumerate() {
            let Some(mailbox_config) = slave.coe_mailbox() else {
                continue;
            };
            match self.pdo.take_transport_state(slave.station_address) {
                Ok(state) => sdo_bank
                    .bind_verified_slave_with_transport(
                        slot,
                        slave.station_address,
                        mailbox_config,
                        state,
                    )
                    .map_err(MasterStartupError::SdoBinding)?,
                Err(_) => sdo_bank
                    .bind_verified_slave(slot, slave.station_address, mailbox_config)
                    .map_err(MasterStartupError::SdoBinding)?,
            }
            if let Some(mapping) = slave.mapped_mailbox_status {
                sdo_bank
                    .bind_verified_mapped_status(slave.station_address, mapping)
                    .map_err(MasterStartupError::SdoBinding)?;
            }
        }

        let primary_domain_id = active
            .schedule()
            .domains()
            .iter()
            .find(|d| d.id == 0 && d.period_ticks == 1 && d.phase_ticks == 0)
            .or_else(|| {
                active
                    .schedule()
                    .domains()
                    .iter()
                    .find(|d| d.period_ticks == 1 && d.phase_ticks == 0)
            })
            .map(|d| d.id)
            .ok_or(MasterStartupError::MissingPrimaryDomain)?;

        let mut motion_plan = FramePlan::<PLAN>::new();
        active
            .registry()
            .append_frame_plan(primary_domain_id, &mut motion_plan)
            .map_err(MasterStartupError::DomainRegistry)?;

        Ok(MasterReady {
            product: self.product,
            boot_id: self.boot_id,
            startup_config: self.config,
            startup: self.startup,
            active,
            sdo_bank,
            motion_plan,
            primary_domain_id,
            dc_enabled: self.dc_enabled,
            startup_wire_actions: self.wire_actions,
        })
    }
}

/// Caller-owned process-image storage for every Domain in an activated product.
pub struct MasterDomainStorage<const DOMAINS: usize, const IMAGE: usize, const SEGMENTS: usize = 4>
{
    pub(crate) domains: [Domain<IMAGE, SEGMENTS>; DOMAINS],
    pub(crate) initial_image: [u8; IMAGE],
}

impl<const DOMAINS: usize, const IMAGE: usize, const SEGMENTS: usize>
    MasterDomainStorage<DOMAINS, IMAGE, SEGMENTS>
{
    pub const fn initial_image(&self) -> &[u8; IMAGE] {
        &self.initial_image
    }
}

/// Frozen post-startup master state ready to bind into [`MasterRuntime`](crate::MasterRuntime).
pub struct MasterReady<
    'p,
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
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
    pub(crate) product: &'p StaticProductConfig<'p, SLAVES, DOMAINS, AXES>,
    pub(crate) boot_id: u64,
    pub(crate) startup_config: MasterStartupConfig,
    pub(crate) startup: StartupController<SLAVES>,
    pub(crate) active: ActivatedProduct<DOMAINS, PDOS, DATAGRAMS, SLOTS, FRAMES, PLAN, AXES>,
    pub(crate) sdo_bank: SdoRequestBank<SLAVES, SDO_REQUESTS, SDO_BYTES>,
    pub(crate) motion_plan: FramePlan<PLAN>,
    pub(crate) primary_domain_id: u8,
    pub(crate) dc_enabled: bool,
    pub(crate) startup_wire_actions: u64,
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
    pub const fn product(&self) -> &'p StaticProductConfig<'p, SLAVES, DOMAINS, AXES> {
        self.product
    }

    pub const fn boot_id(&self) -> u64 {
        self.boot_id
    }

    pub const fn active(
        &self,
    ) -> &ActivatedProduct<DOMAINS, PDOS, DATAGRAMS, SLOTS, FRAMES, PLAN, AXES> {
        &self.active
    }

    pub const fn startup(&self) -> &StartupController<SLAVES> {
        &self.startup
    }

    pub const fn startup_wire_actions(&self) -> u64 {
        self.startup_wire_actions
    }

    pub const fn primary_domain_id(&self) -> u8 {
        self.primary_domain_id
    }

    pub const fn dc_enabled(&self) -> bool {
        self.dc_enabled
    }

    pub fn build_domain_storage<const IMAGE: usize, const SEGMENTS: usize>(
        &self,
    ) -> Result<MasterDomainStorage<DOMAINS, IMAGE, SEGMENTS>, DomainError> {
        let mut domains: [Domain<IMAGE, SEGMENTS>; DOMAINS] =
            core::array::from_fn(|i| Domain::new(self.product.domains[i].config.logical_address));
        for entry in self.product.datagrams {
            let Some(slot) = self
                .product
                .domains
                .iter()
                .position(|d| d.config.id == entry.domain_id)
            else {
                return Err(DomainError::SegmentOutOfBounds);
            };
            let spec = entry.spec;
            domains[slot].add_segment(DomainSegment {
                datagram_index: spec.index,
                input_offset: spec.payload_offset,
                len: spec.payload_len,
                expected_wkc: spec.expected_wkc,
            })?;
        }
        let _ = SlaveCopyProcessImage::<IMAGE>::new([0u8; IMAGE]);
        Ok(MasterDomainStorage {
            domains,
            initial_image: [0u8; IMAGE],
        })
    }
}
