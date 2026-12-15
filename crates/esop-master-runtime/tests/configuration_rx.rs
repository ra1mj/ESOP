//! Exercise asynchronous AF_PACKET-like completion without a socket or host timers.
use esop_ethercat_core::{
    EthercatPort, LinkState, RxPoll, StartupPhase,
    wire::{Command, MAX_ETHERNET_FRAME_LEN},
};
use esop_ethercat_sim::{Fault, SimError, VirtualBus, fixtures};
use esop_master_runtime::{
    CycleInputs, MasterDcSyncWindow, MasterRuntimeConfig, MasterStartup, MasterStartupConfig,
    MasterStartupError, MasterStartupPhase,
};
use esop_procbuf::ProcBuf;

mod product {
    include!("../../../config/examples/sim-mixed-vendor/expected/esop_product_config.rs");
}

type Startup = MasterStartup<'static, 3, 2, 2, 512, 64>;

struct Deferred {
    bus: VirtualBus<3>,
    selected: Command,
    fault: Option<Fault>,
    poll_ns: u64,
    tx_ns: u64,
    delayed_at: Option<u64>,
    empty_polls: usize,
    motion_submissions: usize,
}

impl Deferred {
    fn new(selected: Command, fault: Fault) -> Self {
        Self {
            bus: VirtualBus::new(fixtures::mixed_vendor_dual_axis_io()).unwrap(),
            selected,
            fault: Some(fault),
            poll_ns: 1_000,
            tx_ns: 0,
            delayed_at: None,
            empty_polls: 0,
            motion_submissions: 0,
        }
    }
}

impl EthercatPort for Deferred {
    type Error = SimError;
    fn link_state(&self) -> LinkState {
        self.bus.link_state()
    }
    fn now_ns(&self) -> u64 {
        self.bus.now_ns()
    }
    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        let command = Command::from_u8(frame[16]).unwrap();
        if command == Command::Lwr && frame[17] == 0 {
            self.motion_submissions += 1;
        }
        let trigger = self.fault.is_some() && command == self.selected;
        if trigger {
            self.delayed_at = Some(self.now_ns());
            self.bus.inject(self.fault.take().unwrap())?;
        }
        self.bus.tx_submit(frame)?;
        if trigger && self.tx_ns != 0 {
            self.bus.advance_by(self.tx_ns)?;
        }
        Ok(())
    }
    fn rx_poll(&mut self, dst: &mut [u8; MAX_ETHERNET_FRAME_LEN]) -> Result<RxPoll, Self::Error> {
        let result = self.bus.rx_poll(dst)?;
        if self.delayed_at.is_some() && result == RxPoll::Empty {
            self.empty_polls += 1;
            if self.poll_ns != 0 {
                self.bus.advance_by(self.poll_ns)?;
            }
        }
        Ok(result)
    }
}

fn config() -> MasterStartupConfig {
    MasterStartupConfig {
        dc_sync_window: Some(MasterDcSyncWindow::new(1000)),
        ..MasterStartupConfig::linux_raw()
    }
}

fn start(config: MasterStartupConfig) -> Startup {
    Startup::start::<SimError>(&product::PRODUCT_CONFIG, 1, 1_000, config).unwrap()
}

fn rejected(master: &mut Startup, port: &mut Deferred) -> MasterStartupError<SimError, 2> {
    master
        .run_until_ready(port, 12_000, |p, dt| p.bus.advance_by(dt))
        .unwrap_err()
}

#[test]
fn delayed_configuration_frames_complete_inside_the_original_step_and_runtime_keeps_50_us() {
    for command in [Command::Lwr, Command::Frmw] {
        let mut port = Deferred::new(command, Fault::DelayNextResponse(75_000));
        let mut master = start(config());
        master
            .run_until_ready(&mut port, 12_000, |p, dt| p.bus.advance_by(dt))
            .unwrap();
        assert_eq!(master.phase(), MasterStartupPhase::Ready);
        assert!(port.delayed_at.is_some());
        assert!(port.empty_polls >= 75);
        let product = &product::PRODUCT_CONFIG;
        let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, 1);
        let mut ready = master.finish::<8, 1024, 16, 64, 64, 8>(&procbuf).unwrap();
        let mut storage = ready.build_domain_storage::<512, 4>().unwrap();
        let period = product.metadata.base_period_ns;
        port.bus.advance_by(period).unwrap();
        let origin = port.now_ns();
        let mut runtime = ready
            .bind(
                &mut storage,
                &procbuf,
                &mut port,
                origin,
                MasterRuntimeConfig::standard(),
            )
            .unwrap();
        // Delaying a production FRMW by the same amount still fails closed.
        port.selected = Command::Frmw;
        port.fault = Some(Fault::DelayNextResponse(75_000));
        port.bus.advance_by(period).unwrap();
        let now = port.now_ns();
        let cycle = runtime
            .run_cycle(&mut port, now, CycleInputs::inhibited())
            .unwrap();
        let rx = cycle.service_report.received();
        assert!(rx.report.budget_exhausted);
        assert!(rx.dc_result.is_err());
        assert!(!runtime.snapshot().dc_locked);
    }
}

#[test]
fn configuration_deadline_includes_time_already_spent_on_tx() {
    let mut port = Deferred::new(Command::Lwr, Fault::DelayNextResponse(950_000));
    port.tx_ns = 100_000;
    let mut master = start(config());
    let error = rejected(&mut master, &mut port);
    let MasterStartupError::ConfigurationRx {
        pending_index,
        deadline_ns,
        finished_ns,
        report,
        ..
    } = error
    else {
        panic!("{error:?}")
    };
    assert_eq!(pending_index, Some(0));
    assert_eq!(deadline_ns - port.delayed_at.unwrap(), 900_000);
    assert_eq!(finished_ns, deadline_ns);
    assert!(report.budget_exhausted);
    assert_eq!(master.phase(), MasterStartupPhase::Faulted);
    let sent = port.bus.statistics().transmitted;
    assert!(matches!(
        rejected(&mut master, &mut port),
        MasterStartupError::NotReady(StartupPhase::Faulted)
    ));
    assert_eq!(port.bus.statistics().transmitted, sent);
}

#[test]
fn missing_process_response_on_a_frozen_clock_preserves_the_index_failure_evidence() {
    let mut port = Deferred::new(Command::Lwr, Fault::DropNextResponse);
    port.poll_ns = 0;
    let mut cfg = config();
    cfg.configuration_rx_empty_retries = 3;
    let mut master = start(cfg);
    let error = rejected(&mut master, &mut port);
    let MasterStartupError::ConfigurationRx {
        generation,
        pending_index,
        deadline_ns,
        finished_ns,
        report,
        ..
    } = error
    else {
        panic!("{error:?}")
    };
    assert_ne!(generation, 0);
    assert_eq!(pending_index, Some(0));
    assert!(finished_ns < deadline_ns);
    assert_eq!(port.empty_polls, 4);
    assert_eq!(port.motion_submissions, 1);
    assert!(!report.budget_exhausted);
    assert_eq!(master.phase(), MasterStartupPhase::Faulted);
}

#[test]
fn bad_dc_working_counter_fails_at_the_first_configuration_step() {
    let mut port = Deferred::new(
        Command::Frmw,
        Fault::WorkingCounterNextResponse {
            datagram: 0,
            value: 0,
        },
    );
    let mut master = start(config());
    let error = rejected(&mut master, &mut port);
    let MasterStartupError::ConfigurationRx {
        report, dc_error, ..
    } = error
    else {
        panic!("{error:?}")
    };
    assert_eq!(report.wkc_mismatches, 1);
    assert!(dc_error.is_some());
    assert_eq!(master.phase(), MasterStartupPhase::Faulted);
}
