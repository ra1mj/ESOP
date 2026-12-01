//! Build-bound Linux EtherCAT software master executable (`esop-master`).
mod activation;
mod capture;

#[global_allocator]
static ALLOCATOR: activation::CountingAllocator = activation::CountingAllocator;

use capture::{CaptureBinding, CaptureTrace, RecordingPort, ReplayPort, hex};
use esop_ethercat_core::{EthercatPort, LinkState, RxPoll, wire::MAX_ETHERNET_FRAME_LEN};
use esop_ethercat_sim::{SlaveConfig, SlaveKind, VirtualBus, fixtures};
use esop_lifecycle_guard::{LifecycleState, MotionPermit};
use esop_master_runtime::{
    CycleInputs, MasterRuntimeConfig, MasterShutdownStatus, MasterStartup, MasterStartupConfig,
};
use esop_procbuf::ProcBuf;
use esop_product_config::{ProductSlaveKind, StaticProductConfig};
use esop_profile_cia402::Cia402Target;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
fn install_signal_handlers() {
    // SAFETY: handle_stop_signal performs a single async-signal-safe atomic store.
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

mod single_axis_product {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-single-axis/expected/esop_product_config.rs"
    ));
}

mod dual_axis_product {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-r0-r2/expected/csp/esop_product_config.rs"
    ));
}

mod bound_product {
    include!(concat!(env!("OUT_DIR"), "/bound_product_config.rs"));
}

const USAGE: &str = "Usage: esop-master [OPTIONS]
  --product single-axis|dual-axis|bound  Generated product (default: single-axis at 1 ms)
  --backend sim|replay|raw               Transport backend (default: sim)
  --iface NAME                           Network interface (required for raw; forbidden otherwise)
  --cycles N|continuous                  Cyclic run length (default: 200)
  --continuous                           Run continuously until SIGINT/SIGTERM (or --max-cycles)
  --max-cycles N                         Optional safety bound for --continuous runs
  --inhibit-motion                       Keep motion unpermitted (raw is always inhibited)
  --shutdown-timeout-ms MS               Verified-stop shutdown timeout in ms (default: 50)
  --pcap PATH --sidecar PATH             PCAP + JSON sidecar (required for replay; optional record)
  --output-dir PATH                      Write summary.json, allocations.json, and optional capture
  --help, -h                             Show this help";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProductChoice {
    SingleAxis,
    DualAxis,
    Bound,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BackendChoice {
    Sim,
    Replay,
    Raw,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RunLength {
    Finite(u64),
    Continuous { max_cycles: Option<u64> },
}

struct CliArgs {
    product: ProductChoice,
    backend: BackendChoice,
    iface: Option<String>,
    run_length: RunLength,
    inhibit_motion: bool,
    shutdown_timeout_ms: u64,
    pcap: Option<PathBuf>,
    sidecar: Option<PathBuf>,
    output_dir: Option<PathBuf>,
}

enum ParseOutcome {
    Help,
    Run(CliArgs),
}

fn parse_args<I: Iterator<Item = String>>(mut iter: I) -> Result<ParseOutcome, String> {
    let default_product = if cfg!(esop_has_custom_bound_product) {
        ProductChoice::Bound
    } else {
        ProductChoice::SingleAxis
    };
    let mut product = default_product;
    let mut backend = BackendChoice::Sim;
    let mut iface = None;
    let mut continuous = false;
    let mut cycles_arg: Option<String> = None;
    let mut max_cycles = None;
    let mut inhibit_motion = false;
    let mut shutdown_timeout_ms = 50u64;
    let mut pcap = None;
    let mut sidecar = None;
    let mut output_dir = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(ParseOutcome::Help),
            "--continuous" => continuous = true,
            "--inhibit-motion" => inhibit_motion = true,
            "--product" => {
                let v = iter.next().ok_or("missing value for --product")?;
                product = match v.as_str() {
                    "single-axis" | "single" => ProductChoice::SingleAxis,
                    "dual-axis" | "dual" => ProductChoice::DualAxis,
                    "bound" => ProductChoice::Bound,
                    _ => return Err(format!("unknown --product {v}")),
                };
            }
            "--backend" => {
                let v = iter.next().ok_or("missing value for --backend")?;
                backend = match v.as_str() {
                    "sim" => BackendChoice::Sim,
                    "replay" => BackendChoice::Replay,
                    "raw" => BackendChoice::Raw,
                    _ => return Err(format!("unknown --backend {v}")),
                };
            }
            "--iface" => {
                let v = iter.next().ok_or("missing value for --iface")?;
                if v.trim().is_empty() {
                    return Err("--iface must be non-empty".into());
                }
                iface = Some(v);
            }
            "--cycles" => {
                cycles_arg = Some(iter.next().ok_or("missing value for --cycles")?);
            }
            "--max-cycles" => {
                let v = iter.next().ok_or("missing value for --max-cycles")?;
                let n: u64 = v.parse().map_err(|_| "invalid --max-cycles")?;
                if n == 0 {
                    return Err("--max-cycles must be nonzero".into());
                }
                max_cycles = Some(n);
            }
            "--shutdown-timeout-ms" => {
                let v = iter
                    .next()
                    .ok_or("missing value for --shutdown-timeout-ms")?;
                shutdown_timeout_ms = v.parse().map_err(|_| "invalid --shutdown-timeout-ms")?;
                if shutdown_timeout_ms == 0 || shutdown_timeout_ms > 60_000 {
                    return Err("--shutdown-timeout-ms must be in 1..=60000".into());
                }
            }
            "--pcap" => {
                pcap = Some(PathBuf::from(
                    iter.next().ok_or("missing value for --pcap")?,
                ));
            }
            "--sidecar" => {
                sidecar = Some(PathBuf::from(
                    iter.next().ok_or("missing value for --sidecar")?,
                ));
            }
            "--output-dir" => {
                output_dir = Some(PathBuf::from(
                    iter.next().ok_or("missing value for --output-dir")?,
                ));
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }

    let run_length = match (continuous, cycles_arg.as_deref()) {
        (true, None) | (_, Some("continuous")) => RunLength::Continuous { max_cycles },
        (false, None) => {
            if max_cycles.is_some() {
                return Err("--max-cycles requires --continuous".into());
            }
            RunLength::Finite(200)
        }
        (false, Some(raw)) => {
            if max_cycles.is_some() {
                return Err("--max-cycles requires --continuous".into());
            }
            let n: u64 = raw.parse().map_err(|_| "invalid --cycles")?;
            if n == 0 {
                return Err("--cycles must be nonzero (or use --continuous)".into());
            }
            RunLength::Finite(n)
        }
        (true, Some(_)) => {
            return Err("cannot combine --continuous with numeric --cycles".into());
        }
    };

    match backend {
        BackendChoice::Raw => {
            #[cfg(not(target_os = "linux"))]
            {
                return Err("--backend raw requires Linux".into());
            }
            if iface.is_none() {
                return Err("--backend raw requires --iface NAME".into());
            }
        }
        BackendChoice::Sim | BackendChoice::Replay => {
            if iface.is_some() {
                return Err("--iface is only valid with --backend raw".into());
            }
        }
    }

    if backend == BackendChoice::Replay {
        if pcap.is_none() || sidecar.is_none() {
            return Err("--backend replay requires both --pcap and --sidecar".into());
        }
        if matches!(run_length, RunLength::Continuous { .. }) {
            return Err("--backend replay requires a finite --cycles N".into());
        }
    } else if pcap.is_some() ^ sidecar.is_some() {
        return Err("--pcap and --sidecar must be supplied together".into());
    }

    Ok(ParseOutcome::Run(CliArgs {
        product,
        backend,
        iface,
        run_length,
        inhibit_motion,
        shutdown_timeout_ms,
        pcap,
        sidecar,
        output_dir,
    }))
}

#[derive(Debug)]
enum PortBackendError {
    Sim(esop_ethercat_sim::SimError),
    Replay(capture::ReplayError),
    #[cfg(target_os = "linux")]
    Raw(std::io::Error),
}

impl std::fmt::Display for PortBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sim(e) => write!(f, "sim: {e:?}"),
            Self::Replay(e) => write!(f, "replay: {e:?}"),
            #[cfg(target_os = "linux")]
            Self::Raw(e) => write!(f, "raw: {e}"),
        }
    }
}

trait SimBusModel: EthercatPort<Error = esop_ethercat_sim::SimError> {
    fn advance_to_ns(&mut self, now_ns: u64) -> Result<(), esop_ethercat_sim::SimError>;
    fn into_trace(self: Box<Self>) -> Option<CaptureTrace>;
}

impl<const SLAVES: usize> SimBusModel for RecordingPort<VirtualBus<SLAVES>> {
    fn advance_to_ns(&mut self, now_ns: u64) -> Result<(), esop_ethercat_sim::SimError> {
        self.port.advance_to(now_ns)
    }

    fn into_trace(self: Box<Self>) -> Option<CaptureTrace> {
        self.trace
    }
}

enum RuntimePort {
    Sim(Box<dyn SimBusModel>),
    Replay(Box<ReplayPort>),
    #[cfg(target_os = "linux")]
    Raw(Box<RecordingPort<esop_ethercat_linux_port::LinuxRawPort>>),
}

impl RuntimePort {
    fn advance_to(&mut self, now_ns: u64) -> Result<(), PortBackendError> {
        match self {
            Self::Sim(p) => p.advance_to_ns(now_ns).map_err(PortBackendError::Sim),
            Self::Replay(p) => p.advance_to(now_ns).map_err(PortBackendError::Replay),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => {
                let current = p.now_ns();
                if current < now_ns {
                    std::thread::sleep(std::time::Duration::from_nanos(now_ns - current));
                }
                p.port.refresh_link_state().map_err(PortBackendError::Raw)?;
                Ok(())
            }
        }
    }

    fn advance_by(&mut self, dt_ns: u64) -> Result<(), PortBackendError> {
        let next = self.now_ns().saturating_add(dt_ns);
        self.advance_to(next)
    }

    fn motion_allowed(&self, cli_inhibit: bool) -> bool {
        if cli_inhibit {
            return false;
        }
        match self {
            #[cfg(target_os = "linux")]
            Self::Raw(_) => false,
            Self::Sim(_) | Self::Replay(_) => true,
        }
    }

    fn finish(self) -> Result<Option<CaptureTrace>, String> {
        match self {
            Self::Sim(p) => Ok(p.into_trace()),
            Self::Replay(p) => {
                p.finish()
                    .map_err(|e| format!("replay incomplete: {e:?}"))?;
                Ok(None)
            }
            #[cfg(target_os = "linux")]
            Self::Raw(p) => Ok(p.trace),
        }
    }
}

impl EthercatPort for RuntimePort {
    type Error = PortBackendError;

    fn link_state(&self) -> LinkState {
        match self {
            Self::Sim(p) => p.link_state(),
            Self::Replay(p) => p.link_state(),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.link_state(),
        }
    }

    fn now_ns(&self) -> u64 {
        match self {
            Self::Sim(p) => p.now_ns(),
            Self::Replay(p) => p.now_ns(),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.now_ns(),
        }
    }

    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        match self {
            Self::Sim(p) => p.tx_submit(frame).map_err(PortBackendError::Sim),
            Self::Replay(p) => p.tx_submit(frame).map_err(PortBackendError::Replay),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.tx_submit(frame).map_err(PortBackendError::Raw),
        }
    }

    fn rx_poll(
        &mut self,
        destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
    ) -> Result<RxPoll, Self::Error> {
        match self {
            Self::Sim(p) => p.rx_poll(destination).map_err(PortBackendError::Sim),
            Self::Replay(p) => p.rx_poll(destination).map_err(PortBackendError::Replay),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.rx_poll(destination).map_err(PortBackendError::Raw),
        }
    }
}

#[derive(Debug, Serialize)]
struct MasterRunSummary {
    schema_version: &'static str,
    product_name: &'static str,
    config_sha256: String,
    backend: &'static str,
    period_ns: u64,
    slave_count: usize,
    domain_count: usize,
    axis_count: usize,
    startup_wire_actions: u64,
    executed_cycles: u64,
    shutdown_cycles: u64,
    active_cycles: u64,
    motion_inhibited: bool,
    final_lifecycle_state: u8,
    shutdown_settled: bool,
    post_activation_zero_allocations: bool,
    hardware_qualified: bool,
}

fn build_sim_bus_for_product<const SLAVES: usize, const DOMAINS: usize, const AXES: usize>(
    product: &StaticProductConfig<'static, SLAVES, DOMAINS, AXES>,
    trace: Option<CaptureTrace>,
) -> Result<Box<dyn SimBusModel>, String> {
    let configs: [SlaveConfig; SLAVES] = core::array::from_fn(|i| {
        let slave = product.slaves[i];
        let serial = if slave.identity.serial == 0 {
            (i + 1) as u32
        } else {
            slave.identity.serial
        };
        let req_id = slave.requesting_id.unwrap_or(0);
        match (slave.kind, slave.identity.product_code) {
            (ProductSlaveKind::Cia402Drive, 0x4023) => fixtures::load_drive_with_io(serial, req_id),
            (ProductSlaveKind::Cia402Drive, 0x4022) => fixtures::load_drive(serial, req_id),
            (ProductSlaveKind::Cia402Drive, _) => fixtures::extended_drive(serial, req_id),
            (ProductSlaveKind::EthercatIo, _) => {
                let mut io = fixtures::io();
                io.serial = serial;
                io.requesting_id = req_id;
                io.dc = slave.dc_required;
                io.kind = SlaveKind::Io;
                io
            }
        }
    });
    let bus = VirtualBus::<SLAVES>::new(configs).map_err(|e| format!("sim bus init: {e:?}"))?;
    Ok(Box::new(RecordingPort { port: bus, trace }))
}

fn open_port<const SLAVES: usize, const DOMAINS: usize, const AXES: usize>(
    product: &StaticProductConfig<'static, SLAVES, DOMAINS, AXES>,
    cli: &CliArgs,
) -> Result<RuntimePort, String> {
    let record_requested = cli.pcap.is_some() || cli.output_dir.is_some();
    let binding_cycles = match cli.run_length {
        RunLength::Finite(n) => n,
        RunLength::Continuous { max_cycles } => max_cycles.unwrap_or(1),
    };
    let binding = CaptureBinding::new(
        hex(&product.metadata.config_sha256),
        "esop-master".into(),
        product.metadata.base_period_ns,
        binding_cycles,
    );
    match cli.backend {
        BackendChoice::Sim => {
            let trace = if record_requested && matches!(cli.run_length, RunLength::Finite(_)) {
                let cap = (binding_cycles as usize * 8 + SLAVES * 4096 + 8_192).min(500_000);
                Some(CaptureTrace::new(binding, cap).map_err(|e| format!("capture init: {e}"))?)
            } else {
                None
            };
            Ok(RuntimePort::Sim(build_sim_bus_for_product(product, trace)?))
        }
        BackendChoice::Replay => {
            let pcap = cli.pcap.as_deref().ok_or("missing --pcap")?;
            let sidecar = cli.sidecar.as_deref().ok_or("missing --sidecar")?;
            let trace = CaptureTrace::load(pcap, sidecar, &binding)
                .map_err(|e| format!("capture load failed: {e}"))?;
            Ok(RuntimePort::Replay(Box::new(ReplayPort::new(trace))))
        }
        BackendChoice::Raw => {
            #[cfg(target_os = "linux")]
            {
                let iface = cli.iface.as_deref().ok_or("missing --iface")?;
                let raw = esop_ethercat_linux_port::LinuxRawPort::open(iface)
                    .map_err(|e| format!("open raw interface {iface}: {e}"))?;
                let mut recording = RecordingPort {
                    port: raw,
                    trace: None,
                };
                if record_requested && matches!(cli.run_length, RunLength::Finite(_)) {
                    let mut raw_binding = binding;
                    raw_binding.clock_origin_ns = recording.now_ns();
                    let cap = (binding_cycles as usize * 8 + SLAVES * 4096 + 8_192).min(500_000);
                    recording.trace = Some(
                        CaptureTrace::new(raw_binding, cap)
                            .map_err(|e| format!("capture init: {e:?}"))?,
                    );
                }
                Ok(RuntimePort::Raw(Box::new(recording)))
            }
            #[cfg(not(target_os = "linux"))]
            {
                Err("--backend raw requires Linux".into())
            }
        }
    }
}

fn run_product<
    const SLAVES: usize,
    const DOMAINS: usize,
    const AXES: usize,
    const IO: usize,
    const EVENTS: usize,
>(
    product: &'static StaticProductConfig<'static, SLAVES, DOMAINS, AXES>,
    cli: &CliArgs,
) -> Result<(), String> {
    const BOOT_ID: u64 = 0xe501_2026;
    let mut port = open_port(product, cli)?;
    let procbuf = ProcBuf::<AXES, IO, DOMAINS, EVENTS>::new(product.metadata.robot_id, BOOT_ID);

    let start_now = if port.now_ns() == 0 {
        port.advance_by(1_000)
            .map_err(|e| format!("initial clock advance: {e}"))?;
        port.now_ns()
    } else {
        port.now_ns()
    };

    let mut startup = MasterStartup::<SLAVES, DOMAINS, AXES, 2048, 64>::start::<PortBackendError>(
        product,
        BOOT_ID,
        start_now,
        MasterStartupConfig::new(),
    )
    .map_err(|e| format!("master startup init: {e:?}"))?;

    let startup_wire_actions = startup
        .run_until_ready(&mut port, 120_000, |p, dt| p.advance_by(dt))
        .map_err(|e| format!("master startup failed: {e:?}"))?;

    let mut ready = startup
        .finish::<8, 1024, IO, EVENTS, 512, 16>(&procbuf)
        .map_err(|e| format!("product activation failed: {e:?}"))?;
    let mut storage = ready
        .build_domain_storage::<2048, 4>()
        .map_err(|e| format!("domain storage build failed: {e:?}"))?;

    let period = product.metadata.base_period_ns;
    let origin = port.now_ns() + period;
    port.advance_to(origin)
        .map_err(|e| format!("advance to origin: {e:?}"))?;

    let mut runtime = ready
        .bind(
            &mut storage,
            &procbuf,
            &mut port,
            origin,
            MasterRuntimeConfig::standard(),
        )
        .map_err(|e| format!("master runtime bind failed: {e:?}"))?;

    let motion_allowed = port.motion_allowed(cli.inhibit_motion) && AXES > 0;
    let axis_mask = if AXES == 0 {
        0
    } else if AXES >= 32 {
        u32::MAX
    } else {
        (1u32 << AXES) - 1
    };

    activation::reset();
    let mut armed = false;
    let mut executed_cycles = 0u64;
    let mut active_cycles = 0u64;
    let mut shutdown_cycles = 0u64;

    loop {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            break;
        }
        match cli.run_length {
            RunLength::Finite(limit) if executed_cycles >= limit => break,
            RunLength::Continuous {
                max_cycles: Some(limit),
            } if executed_cycles >= limit => break,
            _ => {}
        }

        executed_cycles += 1;
        let target_now = origin + executed_cycles * period;
        port.advance_to(target_now)
            .map_err(|e| format!("cycle {executed_cycles} clock advance: {e:?}"))?;
        let now = port.now_ns();

        {
            let _activated = activation::enter();
            if motion_allowed && !armed && runtime.snapshot().gates_ready {
                runtime
                    .request_motion_permit(
                        MotionPermit {
                            boot_id: BOOT_ID,
                            source_id: 1,
                            permit_epoch: 1,
                            sequence: 1,
                            expires_at_ns: now.saturating_add(3_600_000_000_000),
                            axis_mask,
                            authority: 1,
                            reserved: [0; 3],
                            policy_version: product.metadata.policy_version,
                        },
                        now,
                    )
                    .map_err(|e| format!("motion permit rejected: {e:?}"))?;
                armed = true;
            }

            let inputs = if motion_allowed {
                let step_pos = ((executed_cycles % 100) as i32) * 5;
                let targets = core::array::from_fn(|axis| {
                    let sign = if axis % 2 == 0 { 1 } else { -1 };
                    Some(Cia402Target::Position(sign * step_pos))
                });
                CycleInputs::nominal(targets, true)
            } else {
                CycleInputs::inhibited()
            };

            runtime
                .run_cycle(&mut port, now, inputs)
                .map_err(|e| format!("cycle {executed_cycles} failed: {e:?}"))?;

            if runtime.snapshot().lifecycle_state == LifecycleState::Active {
                active_cycles += 1;
            }
            while runtime.pop_procbuf_event().is_some() {}
            while runtime.pop_emergency().is_some() {}
            while runtime.pop_monitor_event().is_some() {}
        }
    }

    // Bounded verified-stop shutdown outside active motion command authority.
    let shutdown_budget_ns = cli.shutdown_timeout_ms * 1_000_000;
    let shutdown_start_ns = port.now_ns();
    {
        let _activated = activation::enter();
        runtime
            .begin_shutdown(
                shutdown_start_ns,
                shutdown_start_ns.saturating_add(shutdown_budget_ns),
            )
            .map_err(|e| format!("begin shutdown failed: {e:?}"))?;
    }

    let max_shutdown_steps = (shutdown_budget_ns / period.max(1)).max(4) + 4;
    let mut settled = false;
    for _ in 0..max_shutdown_steps {
        shutdown_cycles += 1;
        let next_tick = executed_cycles + shutdown_cycles;
        let target_now = origin + next_tick * period;
        port.advance_to(target_now)
            .map_err(|e| format!("shutdown clock advance: {e:?}"))?;
        let now = port.now_ns();
        let status = {
            let _activated = activation::enter();
            let s = runtime
                .step_shutdown(&mut port, now)
                .map_err(|e| format!("bounded shutdown failed: {e:?}"))?;
            while runtime.pop_procbuf_event().is_some() {}
            while runtime.pop_emergency().is_some() {}
            while runtime.pop_monitor_event().is_some() {}
            s
        };
        if status == MasterShutdownStatus::Settled {
            settled = true;
            break;
        }
    }
    if !settled {
        return Err("bounded shutdown did not settle within step budget".into());
    }

    let allocs = activation::counts();
    if !allocs.is_zero() {
        return Err(format!(
            "post-activation heap allocation detected: {allocs:?}"
        ));
    }

    let final_snap = runtime.snapshot();
    let trace = port.finish()?;

    if let (Some(pcap_path), Some(sidecar_path), Some(captured)) =
        (cli.pcap.as_deref(), cli.sidecar.as_deref(), trace.as_ref())
        && cli.backend != BackendChoice::Replay
    {
        if let Some(parent) = pcap_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("create pcap dir: {e}"))?;
        }
        if let Some(parent) = sidecar_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("create sidecar dir: {e}"))?;
        }
        captured
            .write(pcap_path, sidecar_path)
            .map_err(|e| format!("write capture failed: {e:?}"))?;
    }

    let summary = MasterRunSummary {
        schema_version: "esop.master-run.v1",
        product_name: product.metadata.product_name,
        config_sha256: hex(&product.metadata.config_sha256),
        backend: match cli.backend {
            BackendChoice::Sim => "sim",
            BackendChoice::Replay => "replay",
            BackendChoice::Raw => "raw",
        },
        period_ns: period,
        slave_count: SLAVES,
        domain_count: DOMAINS,
        axis_count: AXES,
        startup_wire_actions,
        executed_cycles,
        shutdown_cycles,
        active_cycles,
        motion_inhibited: !motion_allowed,
        final_lifecycle_state: final_snap.lifecycle_state as u8,
        shutdown_settled: settled,
        post_activation_zero_allocations: true,
        hardware_qualified: false,
    };

    if let Some(dir) = cli.output_dir.as_deref() {
        fs::create_dir_all(dir).map_err(|e| format!("create output dir: {e}"))?;
        fs::write(
            dir.join("summary.json"),
            serde_json::to_vec_pretty(&summary).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("write summary.json: {e}"))?;
        fs::write(
            dir.join("allocations.json"),
            serde_json::to_vec_pretty(&allocs).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("write allocations.json: {e}"))?;
        if let Some(captured) = trace.as_ref()
            && cli.pcap.is_none()
        {
            captured
                .write(&dir.join("trace.pcap"), &dir.join("trace.json"))
                .map_err(|e| format!("write output capture: {e:?}"))?;
        }
    }

    println!(
        "{}",
        serde_json::to_string(&summary).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn main() {
    STOP_REQUESTED.store(false, Ordering::Relaxed);
    install_signal_handlers();

    let parsed = match parse_args(std::env::args().skip(1)) {
        Ok(outcome) => outcome,
        Err(msg) => {
            eprintln!("esop-master: {msg}\n{USAGE}");
            std::process::exit(2);
        }
    };

    let cli = match parsed {
        ParseOutcome::Help => {
            println!("{USAGE}");
            return;
        }
        ParseOutcome::Run(cli) => cli,
    };

    let result = match cli.product {
        ProductChoice::SingleAxis => {
            run_product::<1, 1, 1, 0, 64>(&single_axis_product::PRODUCT_CONFIG, &cli)
        }
        ProductChoice::DualAxis => {
            run_product::<3, 2, 2, 16, 64>(&dual_axis_product::PRODUCT_CONFIG, &cli)
        }
        ProductChoice::Bound => run_product::<
            _,
            _,
            _,
            { bound_product::BOUND_IO_CHANNELS },
            { bound_product::BOUND_EVENT_CAPACITY },
        >(&bound_product::PRODUCT_CONFIG, &cli),
    };

    if let Err(err) = result {
        eprintln!("esop-master: {err}");
        std::process::exit(1);
    }
}
