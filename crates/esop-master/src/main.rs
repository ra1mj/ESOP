//! Build-bound Linux EtherCAT software master executable (`esop-master`).
mod activation;
mod diagnostics;
#[cfg(target_os = "linux")]
mod raw;
mod realtime;
#[cfg(unix)]
mod ros;
use esop_capture as capture;

#[global_allocator]
static ALLOCATOR: activation::CountingAllocator = activation::CountingAllocator;

use capture::{CaptureBinding, CaptureTrace, RecordingPort, ReplayPort, hex};
use esop_ethercat_core::{EthercatPort, LinkState, RxPoll, wire::MAX_ETHERNET_FRAME_LEN};
use esop_ethercat_sim::{SlaveConfig, SlaveKind, VirtualBus, fixtures};
use esop_lifecycle_guard::{LifecycleState, MotionPermit};
use esop_master_runtime::{
    CycleInputs, MasterDcSyncWindow, MasterRuntimeConfig, MasterShutdownStatus, MasterStartup,
    MasterStartupConfig,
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

mod mixed_vendor_product {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/examples/sim-mixed-vendor/expected/esop_product_config.rs"
    ));
}

mod bound_product {
    include!(concat!(env!("OUT_DIR"), "/bound_product_config.rs"));
}

const USAGE: &str = "Usage: esop-master [OPTIONS]
  --product single-axis|dual-axis|mixed-vendor|bound  Generated product (default: single-axis at 1 ms)
  --backend sim|replay|raw               Transport backend (default: sim)
  --iface NAME                           Network interface (required for raw; forbidden otherwise)
  --backup-iface NAME                    Single-active second path (raw only, same station order)
  --paced                                Pace finite or continuous simulation on the host clock
  --rt-cpu N --rt-priority N             Strict Linux PREEMPT_RT, pin CPU, mlockall and SCHED_FIFO
  --ros-local PATH --ros-peer PATH       Publish IPC states to ROS 2 (paced sim only)
  --ros-commands                         Accept expiring CSP targets from the bridge (opt in)
  --cycles N|continuous                  Cyclic run length (default: 200)
  --continuous                           Run continuously until SIGINT/SIGTERM (or --max-cycles)
  --max-cycles N                         Optional safety bound for --continuous runs
  --inhibit-motion                       Keep motion unpermitted (raw is always inhibited)
  --check-drive-identity                 Read CoE 0x1018 and compare with SII (inhibited finite runs only)
  --shutdown-timeout-ms MS               Verified-stop shutdown timeout in ms (default: 50)
  --dc-window-ns N                       Require BRD 0x092c within 1..=2147483647 ns
  --sim-wkc-fault-at N                   Zero first process WKC sent in cycle N (finite sim)
  --capture-limit N                      Limit finite capture to N frames (0 disables, max 500000)
  --pcap PATH --sidecar PATH             PCAP + JSON sidecar (required for replay; optional record)
  --output-dir PATH                      Write summary, diagnostics, allocations and optional capture
  --help, -h                             Show this help";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProductChoice {
    SingleAxis,
    DualAxis,
    MixedVendor,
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
    backup_iface: Option<String>,
    paced: bool,
    #[cfg(unix)]
    ros: Option<(PathBuf, PathBuf)>,
    #[cfg(unix)]
    ros_commands: bool,
    rt: Option<realtime::Settings>,
    run_length: RunLength,
    inhibit_motion: bool,
    check_drive_identity: bool,
    shutdown_timeout_ms: u64,
    dc_window_ns: Option<u32>,
    sim_wkc_fault_at: Option<u64>,
    capture_limit: Option<usize>,
    pcap: Option<PathBuf>,
    sidecar: Option<PathBuf>,
    output_dir: Option<PathBuf>,
}

enum ParseOutcome {
    Help,
    Run(Box<CliArgs>),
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
    let mut backup_iface = None;
    let mut paced = false;
    let mut ros_local = None;
    let mut ros_peer = None;
    let mut ros_commands = false;
    let mut cpu = None;
    let mut priority = None;
    let mut continuous = false;
    let mut cycles_arg: Option<String> = None;
    let mut max_cycles = None;
    let mut inhibit_motion = false;
    let mut check_drive_identity = false;
    let mut shutdown_timeout_ms = 50u64;
    let mut dc_window_ns = None;
    let mut sim_wkc_fault_at = None;
    let mut capture_limit = None;
    let mut pcap = None;
    let mut sidecar = None;
    let mut output_dir = None;

    let mut seen = std::collections::BTreeSet::new();
    while let Some(arg) = iter.next() {
        if !seen.insert(arg.clone()) {
            return Err(format!("duplicate option {arg}"));
        }
        match arg.as_str() {
            "--help" | "-h" => return Ok(ParseOutcome::Help),
            "--continuous" => continuous = true,
            "--inhibit-motion" => inhibit_motion = true,
            "--check-drive-identity" => check_drive_identity = true,
            "--product" => {
                let v = iter.next().ok_or("missing value for --product")?;
                product = match v.as_str() {
                    "single-axis" | "single" => ProductChoice::SingleAxis,
                    "dual-axis" | "dual" => ProductChoice::DualAxis,
                    "mixed-vendor" => ProductChoice::MixedVendor,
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
            "--ros-local" => {
                ros_local = Some(PathBuf::from(iter.next().ok_or("missing --ros-local")?))
            }
            "--ros-peer" => {
                ros_peer = Some(PathBuf::from(iter.next().ok_or("missing --ros-peer")?))
            }
            "--ros-commands" => ros_commands = true,
            "--paced" => paced = true,
            "--rt-cpu" => {
                cpu = Some(
                    iter.next()
                        .ok_or("missing --rt-cpu")?
                        .parse::<usize>()
                        .map_err(|_| "invalid --rt-cpu")?,
                )
            }
            "--rt-priority" => {
                priority = Some(
                    iter.next()
                        .ok_or("missing --rt-priority")?
                        .parse::<i32>()
                        .map_err(|_| "invalid --rt-priority")?,
                )
            }
            "--backup-iface" => backup_iface = Some(iter.next().ok_or("missing --backup-iface")?),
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
            "--dc-window-ns" => {
                let n = iter
                    .next()
                    .ok_or("missing --dc-window-ns")?
                    .parse::<u32>()
                    .map_err(|_| "invalid --dc-window-ns")?;
                if !(1..=0x7fff_ffff).contains(&n) {
                    return Err("--dc-window-ns must be in 1..=2147483647".into());
                }
                dc_window_ns = Some(n);
            }
            "--sim-wkc-fault-at" => {
                sim_wkc_fault_at = Some(
                    iter.next()
                        .ok_or("missing --sim-wkc-fault-at")?
                        .parse()
                        .map_err(|_| "invalid --sim-wkc-fault-at")?,
                );
            }
            "--capture-limit" => {
                let n = iter
                    .next()
                    .ok_or("missing --capture-limit")?
                    .parse::<usize>()
                    .map_err(|_| "invalid --capture-limit")?;
                if n > capture::MAX_CAPTURE_RECORDS {
                    return Err("--capture-limit must be in 0..=500000".into());
                }
                capture_limit = Some(n);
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

    if check_drive_identity
        && (!inhibit_motion || output_dir.is_none() || !matches!(run_length, RunLength::Finite(_)))
    {
        return Err(
            "--check-drive-identity requires --inhibit-motion, finite cycles and --output-dir"
                .into(),
        );
    }
    if product == ProductChoice::MixedVendor && backend == BackendChoice::Raw {
        return Err("mixed-vendor is a synthetic simulation fixture".into());
    }
    if let Some(backup) = &backup_iface
        && (backend != BackendChoice::Raw
            || backup.trim().is_empty()
            || Some(backup) == iface.as_ref())
    {
        return Err("--backup-iface needs raw and a distinct second interface".into());
    }
    if paced
        && (backend != BackendChoice::Sim
            || pcap.is_some()
            || capture_limit.is_some_and(|limit| limit != 0))
    {
        return Err("--paced requires sim without capture".into());
    }
    let rt = match (cpu, priority) {
        (None, None) => None,
        (Some(cpu), Some(fifo_priority @ 1..=99))
            if cfg!(target_os = "linux") && (paced || backend == BackendChoice::Raw) =>
        {
            Some(realtime::Settings { cpu, fifo_priority })
        }
        _ => return Err(
            "real-time settings require Linux raw or paced sim, --rt-cpu and --rt-priority 1..99"
                .into(),
        ),
    };
    match backend {
        BackendChoice::Raw => {
            #[cfg(not(target_os = "linux"))]
            {
                return Err("--backend raw requires Linux".into());
            }
            #[cfg(target_os = "linux")]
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

    if pcap.is_some() && pcap == sidecar {
        return Err("--pcap and --sidecar require different paths".into());
    }
    if let Some(at) = sim_wkc_fault_at
        && (backend != BackendChoice::Sim
            || !matches!(run_length, RunLength::Finite(n) if at > 0 && at < n))
    {
        return Err("--sim-wkc-fault-at requires finite sim and 1 <= N < cycles".into());
    }
    if capture_limit.is_some()
        && (backend == BackendChoice::Replay
            || (output_dir.is_none() && pcap.is_none())
            || (capture_limit == Some(0) && pcap.is_some()))
    {
        return Err(
            "--capture-limit requires a recording destination, 0 requires --output-dir only".into(),
        );
    }
    if matches!(run_length, RunLength::Continuous { .. })
        && (pcap.is_some() || capture_limit.is_some())
    {
        return Err("capture requires a finite --cycles N".into());
    }
    if (ros_local.is_some() || ros_peer.is_some() || ros_commands)
        && (!cfg!(unix)
            || !paced
            || rt.is_some()
            || product == ProductChoice::Bound
            || (ros_commands && inhibit_motion)
            || !ros_local.as_ref().is_some_and(|p| p.is_absolute())
            || !ros_peer.as_ref().is_some_and(|p| p.is_absolute()))
    {
        return Err("ROS requires --paced, a built-in simulated product, absolute --ros-local and --ros-peer, no RT policy, and no inhibition for commands".into());
    }
    let mut paths: Vec<_> = pcap.iter().chain(&sidecar).cloned().collect();
    if let Some(dir) = &output_dir {
        for name in ["summary.json", "diagnostics.json", "allocations.json"] {
            paths.push(dir.join(name));
        }
        if pcap.is_none() && capture_limit != Some(0) && matches!(run_length, RunLength::Finite(_))
        {
            paths.extend([dir.join("trace.pcap"), dir.join("trace.json")]);
        }
    }
    paths.extend(ros_local.iter().chain(&ros_peer).cloned());
    for (i, path) in paths.iter().enumerate() {
        for other in &paths[..i] {
            if capture::same_path(path, other).map_err(|e| format!("check file paths: {e}"))? {
                return Err(format!(
                    "conflicting capture/report paths: {} and {}",
                    path.display(),
                    other.display()
                ));
            }
        }
    }
    Ok(ParseOutcome::Run(Box::new(CliArgs {
        #[cfg(unix)]
        ros: ros_local.zip(ros_peer),
        #[cfg(unix)]
        ros_commands,
        product,
        backend,
        iface,
        backup_iface,
        paced,
        rt,
        run_length,
        inhibit_motion,
        check_drive_identity,
        shutdown_timeout_ms,
        dc_window_ns,
        sim_wkc_fault_at,
        capture_limit,
        pcap,
        sidecar,
        output_dir,
    })))
}

#[derive(Debug)]
enum PortBackendError {
    Sim(esop_ethercat_sim::SimError),
    Replay(capture::ReplayError),
    #[cfg(target_os = "linux")]
    Raw(std::io::Error),
    #[cfg(target_os = "linux")]
    Redundant(esop_ethercat_core::RedundancyError<std::io::Error>),
}

impl std::fmt::Display for PortBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sim(e) => write!(f, "sim: {e:?}"),
            Self::Replay(e) => write!(f, "replay: {e:?}"),
            #[cfg(target_os = "linux")]
            Self::Raw(e) => write!(f, "raw: {e}"),
            #[cfg(target_os = "linux")]
            Self::Redundant(e) => write!(f, "dual port: {e:?}"),
        }
    }
}

trait SimBusModel: EthercatPort<Error = esop_ethercat_sim::SimError> {
    fn advance_to_ns(&mut self, now_ns: u64) -> Result<(), esop_ethercat_sim::SimError>;
    fn rebase_idle(&mut self, now_ns: u64) -> Result<(), esop_ethercat_sim::SimError>;
    fn inject_wkc(&mut self) -> Result<(), esop_ethercat_sim::SimError>;
    fn into_trace(self: Box<Self>) -> Option<CaptureTrace>;
}

impl<const SLAVES: usize> SimBusModel for RecordingPort<VirtualBus<SLAVES>> {
    fn advance_to_ns(&mut self, now_ns: u64) -> Result<(), esop_ethercat_sim::SimError> {
        self.port.advance_to(now_ns)
    }

    fn rebase_idle(&mut self, now_ns: u64) -> Result<(), esop_ethercat_sim::SimError> {
        self.port.rebase_idle(now_ns)
    }
    fn inject_wkc(&mut self) -> Result<(), esop_ethercat_sim::SimError> {
        self.port
            .inject(esop_ethercat_sim::Fault::WorkingCounterNextResponse {
                datagram: 0,
                value: 0,
            })
    }

    fn into_trace(self: Box<Self>) -> Option<CaptureTrace> {
        self.trace
    }
}

enum RuntimePort {
    Sim {
        bus: Box<dyn SimBusModel>,
        pending_wkc_fault: bool,
    },
    Replay(Box<ReplayPort>),
    #[cfg(target_os = "linux")]
    Raw(Box<RecordingPort<raw::Raw>>),
}

impl RuntimePort {
    fn advance_to(&mut self, now_ns: u64) -> Result<(), PortBackendError> {
        match self {
            Self::Sim { bus: p, .. } => p.advance_to_ns(now_ns).map_err(PortBackendError::Sim),
            Self::Replay(p) => p.advance_to(now_ns).map_err(PortBackendError::Replay),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.port.advance_to(now_ns),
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
            Self::Sim { .. } | Self::Replay(_) => true,
        }
    }

    fn verify(&self) -> Result<(), String> {
        if let Self::Replay(p) = self {
            if let Some(error) = p.first_error() {
                return Err(format!("replay mismatch: {error:?}"));
            }
            p.finish()
                .map_err(|e| format!("replay incomplete: {e:?}"))?;
        }
        Ok(())
    }

    fn into_trace(self) -> Option<CaptureTrace> {
        match self {
            Self::Sim { bus, .. } => bus.into_trace(),
            Self::Replay(_) => None,
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.trace,
        }
    }
}

impl EthercatPort for RuntimePort {
    type Error = PortBackendError;

    fn link_state(&self) -> LinkState {
        match self {
            Self::Sim { bus: p, .. } => p.link_state(),
            Self::Replay(p) => p.link_state(),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.link_state(),
        }
    }

    fn now_ns(&self) -> u64 {
        match self {
            Self::Sim { bus: p, .. } => p.now_ns(),
            Self::Replay(p) => p.now_ns(),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.now_ns(),
        }
    }

    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        match self {
            Self::Sim {
                bus,
                pending_wkc_fault,
            } => {
                // Target only a process datagram, never the DC/control frame.
                if *pending_wkc_fault && matches!(frame.get(16), Some(10..=12)) {
                    bus.inject_wkc().map_err(PortBackendError::Sim)?;
                    *pending_wkc_fault = false;
                }
                bus.tx_submit(frame).map_err(PortBackendError::Sim)
            }
            Self::Replay(p) => p.tx_submit(frame).map_err(PortBackendError::Replay),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.tx_submit(frame),
        }
    }

    fn rx_poll(
        &mut self,
        destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
    ) -> Result<RxPoll, Self::Error> {
        match self {
            Self::Sim { bus: p, .. } => p.rx_poll(destination).map_err(PortBackendError::Sim),
            Self::Replay(p) => p.rx_poll(destination).map_err(PortBackendError::Replay),
            #[cfg(target_os = "linux")]
            Self::Raw(p) => p.rx_poll(destination),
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
    capture_records: usize,
    capture_lost_records: u64,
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
            (ProductSlaveKind::Cia402Drive, 0x4020) if slave.identity.vendor_id == 0x5a17_e500 => {
                fixtures::alternate_drive(serial, req_id)
            }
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
    let record_requested = (cli.pcap.is_some() || cli.output_dir.is_some())
        && cli.capture_limit != Some(0)
        && !cli.paced;
    let binding_cycles = match cli.run_length {
        RunLength::Finite(n) => n,
        RunLength::Continuous { max_cycles } => max_cycles.unwrap_or(1),
    };
    let cap = cli.capture_limit.unwrap_or_else(|| {
        usize::try_from(binding_cycles)
            .unwrap_or(usize::MAX)
            .saturating_mul(8)
            .saturating_add(SLAVES * 4096 + 8_192)
            .min(capture::MAX_CAPTURE_RECORDS)
    });
    // Retain v1 binding for default captures. The window changes wire traffic
    // and its threshold changes lifecycle decisions even on identical bytes.
    let mut scenario = match cli.dc_window_ns {
        Some(ns) => format!("esop-master:dc-window-ns={ns}"),
        None => "esop-master".into(),
    };
    if cli.check_drive_identity {
        scenario.push_str(":identity-1018");
    }
    let binding = CaptureBinding::new(
        hex(&product.metadata.config_sha256),
        scenario,
        product.metadata.base_period_ns,
        binding_cycles,
    );
    match cli.backend {
        BackendChoice::Sim => {
            let trace = if record_requested && matches!(cli.run_length, RunLength::Finite(_)) {
                Some(CaptureTrace::new(binding, cap).map_err(|e| format!("capture init: {e}"))?)
            } else {
                None
            };
            Ok(RuntimePort::Sim {
                bus: build_sim_bus_for_product(product, trace)?,
                pending_wkc_fault: false,
            })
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
                let raw = raw::Raw::open(
                    iface,
                    cli.backup_iface.as_deref(),
                    product.metadata.base_period_ns,
                )?;
                let mut recording = RecordingPort {
                    port: raw,
                    trace: None,
                };
                if record_requested && matches!(cli.run_length, RunLength::Finite(_)) {
                    let mut raw_binding = binding;
                    raw_binding.clock_origin_ns = recording.now_ns();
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

fn cycle_target(origin: u64, period: u64, tick: u64) -> Result<u64, String> {
    tick.checked_mul(period)
        .and_then(|elapsed| origin.checked_add(elapsed))
        .ok_or_else(|| "cycle target exceeds the nanosecond time range".into())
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
    let boot_id = if cli.paced {
        realtime::now_ns().map_err(|e| e.to_string())?.max(1)
    } else {
        0xe501_2026
    };
    if let RunLength::Finite(n)
    | RunLength::Continuous {
        max_cycles: Some(n),
    } = cli.run_length
        && n.checked_add(2)
            .and_then(|ticks| ticks.checked_mul(product.metadata.base_period_ns))
            .and_then(|duration| duration.checked_add(cli.shutdown_timeout_ms * 1_000_000))
            .is_none()
    {
        return Err("requested run exceeds the nanosecond time range".into());
    }
    let mut port = open_port(product, cli)?;
    let mut diagnostics =
        diagnostics::RunDiagnostics::new(&product.domains, product.metadata.deadline_ns);
    let preempt_rt = realtime::preempt_rt();
    let rt_guard = cli
        .rt
        .map(realtime::Guard::enter)
        .transpose()
        .map_err(|e| format!("real-time setup failed: {e}"))?;
    let host_time = || realtime::now_ns().map_err(|e| format!("read host clock: {e}"));
    if cli.paced {
        port.advance_to(host_time()?)
            .map_err(|e| format!("paced clock origin: {e}"))?;
    }
    let procbuf = ProcBuf::<AXES, IO, DOMAINS, EVENTS>::new(product.metadata.robot_id, boot_id);

    #[cfg(unix)]
    let mut supervisor = cli
        .ros
        .as_ref()
        .map(|(local, peer)| {
            esop_ros2_supervisor::Supervisor::bind(
                local,
                peer,
                "esop",
                17,
                &procbuf,
                cli.ros_commands
                    .then(|| ros::policy(&product.axes, product.metadata.policy_version)),
            )
        })
        .transpose()
        .map_err(|e| format!("bind ROS supervisor: {e}"))?;
    #[cfg(unix)]
    let mut ros_targets = ros::Targets::<AXES>::new();
    #[cfg(unix)]
    let mut last_sequence = 0;
    let start_now = if port.now_ns() == 0 {
        port.advance_by(1_000)
            .map_err(|e| format!("initial clock advance: {e}"))?;
        port.now_ns()
    } else {
        port.now_ns()
    };

    let mut startup = MasterStartup::<SLAVES, DOMAINS, AXES, 2048, 64>::start::<PortBackendError>(
        product,
        boot_id,
        start_now,
        MasterStartupConfig {
            dc_sync_window: cli.dc_window_ns.map(MasterDcSyncWindow::new),
            ..if cli.backend == BackendChoice::Raw {
                MasterStartupConfig::linux_raw()
            } else {
                MasterStartupConfig::new()
            }
        },
    )
    .map_err(|e| format!("master startup init: {e:?}"))?;

    let startup_wire_actions = startup
        .run_until_ready(&mut port, 120_000, |p, dt| p.advance_by(dt))
        .map_err(|e| {
            #[cfg(target_os = "linux")]
            if let RuntimePort::Raw(p) = &port
                && cli.backup_iface.is_some()
            {
                return format!(
                    "master startup failed: {e:?}, path diagnostics: {}",
                    p.port.diagnostics()
                );
            }
            format!("master startup failed: {e:?}")
        })?;

    let mut ready = startup
        .finish::<8, 1024, IO, EVENTS, 512, 16>(&procbuf)
        .map_err(|e| format!("product activation failed: {e:?}"))?;
    let mut storage = ready
        .build_domain_storage::<2048, 4>()
        .map_err(|e| format!("domain storage build failed: {e:?}"))?;

    let period = product.metadata.base_period_ns;
    // Startup is simulated, not wall-clock paced. A slow debug build can
    // spend many watchdog periods configuring devices. Only align epochs
    // once, before priming, without inventing a gap in PDO service.
    if cli.paced
        && let RuntimePort::Sim { bus, .. } = &mut port
    {
        bus.rebase_idle(bus.now_ns().max(host_time()?))
            .map_err(|e| format!("align simulated clock: {e:?}"))?;
    }
    let origin = cycle_target(port.now_ns(), period, 1)?;
    if cli.paced {
        realtime::sleep_until(origin).map_err(|e| e.to_string())?;
    }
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

    let backend = match cli.backend {
        BackendChoice::Sim => "sim",
        BackendChoice::Replay => "replay",
        BackendChoice::Raw => "raw",
    };
    activation::reset();
    let mut armed = false;
    let mut executed_cycles = 0u64;
    let mut active_cycles = 0u64;
    let mut shutdown_cycles = 0u64;

    let cyclic = (|| -> Result<(), String> {
        if cli.check_drive_identity {
            runtime
                .start_drive_identity_check(500_000_000)
                .map_err(|e| format!("drive identity check unavailable: {e:?}"))?;
        }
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
            let target_now = cycle_target(origin, period, executed_cycles)?;
            if cli.paced {
                realtime::sleep_until(target_now).map_err(|e| format!("host pacing: {e}"))?;
            }
            port.advance_to(target_now)
                .map_err(|e| format!("cycle {executed_cycles} clock advance: {e:?}"))?;
            let now = port.now_ns();
            let wakeup = if cli.paced { host_time()? } else { now };
            if cli.sim_wkc_fault_at == Some(executed_cycles)
                && let RuntimePort::Sim {
                    pending_wkc_fault, ..
                } = &mut port
            {
                *pending_wkc_fault = true;
            }

            // Serialization and Unix datagram I/O are hosted work, confined
            // to paced simulation. The control step rechecks the permit.
            #[cfg(unix)]
            if cli.ros_commands
                && let Some(supervisor) = &mut supervisor
                && supervisor
                    .poll_command(&procbuf, wakeup)
                    .map_err(|e| format!("ROS command rejected: {e}"))?
                    .is_some()
            {
                let now = host_time()?;
                let command = procbuf
                    .read_command(now, &mut last_sequence)
                    .map_err(|e| format!("ROS command page rejected: {e:?}"))?;
                ros_targets.accept(
                    &command.command,
                    runtime.guard(),
                    &product.axes,
                    now,
                    period,
                )?;
            }
            {
                let _activated = activation::enter();
                if motion_allowed && !armed && runtime.snapshot().gates_ready {
                    runtime
                        .request_motion_permit(
                            MotionPermit {
                                boot_id,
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

                let mut inputs = if motion_allowed {
                    let step_pos = ((executed_cycles % 100) as i32) * 5;
                    let targets = core::array::from_fn(|axis| {
                        let sign = if axis % 2 == 0 { 1 } else { -1 };
                        Some(Cia402Target::Position(sign * step_pos))
                    });
                    CycleInputs::nominal(targets, true)
                } else {
                    CycleInputs::inhibited()
                };

                #[cfg(unix)]
                if cli.ros_commands {
                    inputs = ros_targets.next(runtime.guard(), host_time()?);
                }
                inputs.deadline_met = now.saturating_sub(target_now) < product.metadata.deadline_ns;
                let outcome = runtime.run_cycle_at(&mut port, target_now, now, inputs);
                diagnostics.drain(&mut runtime);
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        drop(_activated);
                        return Err(format!("cycle {executed_cycles} failed: {e:?}"));
                    }
                };
                diagnostics.observe(&runtime, &outcome);
                if runtime.guard().state() == LifecycleState::Active {
                    active_cycles += 1;
                }
                diagnostics.finish_cycle(
                    target_now,
                    wakeup,
                    if cli.paced {
                        host_time()?
                    } else {
                        port.now_ns()
                    },
                );
            }
            #[cfg(unix)]
            if let Some(supervisor) = &mut supervisor {
                supervisor
                    .send_state(&procbuf)
                    .map_err(|e| format!("ROS state: {e}"))?;
            }
            if matches!(
                port,
                RuntimePort::Sim {
                    pending_wkc_fault: true,
                    ..
                }
            ) {
                return Err(format!(
                    "no process frame in requested fault cycle {executed_cycles}"
                ));
            }
        }

        Ok(())
    })();

    // Once bound, attempt a bounded stop even on a failed cycle. Keep the
    // original error and never equate a failed transport with a verified stop.
    let shutdown = (|| -> Result<(), String> {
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
            let target_now = cycle_target(origin, period, next_tick)?;
            if cli.paced {
                realtime::sleep_until(target_now).map_err(|e| format!("host pacing: {e}"))?;
            }
            port.advance_to(target_now)
                .map_err(|e| format!("shutdown clock advance: {e:?}"))?;
            let now = port.now_ns();
            let status = {
                let _activated = activation::enter();
                let result = runtime.step_shutdown(&mut port, now);
                diagnostics.drain(&mut runtime);
                result
            }
            .map_err(|e| format!("bounded shutdown failed: {e:?}"))?;
            #[cfg(unix)]
            if let Some(supervisor) = &mut supervisor {
                // Observers cannot block the stop loop.
                let _ = supervisor.send_state(&procbuf);
            }
            if status == MasterShutdownStatus::Settled {
                settled = true;
                break;
            }
        }
        if !settled {
            return Err("bounded shutdown did not settle within step budget".into());
        }

        Ok(())
    })();
    if let Some(guard) = rt_guard {
        guard
            .finish()
            .map_err(|e| format!("restore scheduling policy: {e}"))?;
    }
    let result = match (cyclic, shutdown) {
        (Ok(()), Ok(())) => port.verify(),
        (Err(first), Err(stop)) => Err(format!("{first}; shutdown: {stop}")),
        (Err(error), _) | (_, Err(error)) => Err(error),
    };

    let result = result.and_then(|()| {
        if cli.check_drive_identity
            && !runtime
                .drive_identity_check()
                .is_some_and(|check| check.passed())
        {
            return Err(
                "CoE 0x1018 identity check incomplete or failed; see diagnostics.json".into(),
            );
        }
        Ok(())
    });
    if let Some(dir) = &cli.output_dir {
        let mut report = diagnostics.export(
            &runtime,
            port.now_ns(),
            backend,
            result.as_ref().err().map(String::as_str),
        );
        #[cfg(unix)]
        if cli.ros.is_some() {
            report["ros2"] = serde_json::json!({"commands_enabled":cli.ros_commands,
                "last_command_sequence": last_sequence});
        }
        report["scheduling"] = serde_json::json!({
            "paced": cli.paced, "preempt_rt": preempt_rt, "verified_policy": cli.rt,
            "timing_clock": if cli.paced || cli.backend == BackendChoice::Raw { "host_monotonic" } else { "virtual" },
            "primary_interface": cli.iface, "backup_interface": cli.backup_iface,
        });
        #[cfg(target_os = "linux")]
        if let RuntimePort::Raw(p) = &port {
            report["redundancy"] = p.port.diagnostics();
        }
        if let Err(err) = fs::create_dir_all(dir).and_then(|_| {
            fs::write(
                dir.join("diagnostics.json"),
                serde_json::to_vec_pretty(&report)?,
            )
        }) {
            return Err(match result {
                Ok(()) => format!("write diagnostics.json: {err}"),
                Err(original) => format!("{original}; write diagnostics.json: {err}"),
            });
        }
    }
    result?;
    let allocs = activation::counts();
    if !allocs.is_zero() {
        return Err(format!(
            "post-activation heap allocation detected: {allocs:?}"
        ));
    }

    let final_snap = runtime.snapshot();
    let mut trace = port.into_trace().filter(|_| executed_cycles > 0);
    if let Some(captured) = trace.as_mut() {
        captured
            .set_cycles(executed_cycles)
            .map_err(|e| format!("capture cycle binding: {e}"))?;
        if captured.lost_records() != 0 {
            eprintln!(
                "esop-master: capture incomplete: {} records lost, exact replay unavailable",
                captured.lost_records()
            );
        }
    }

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
        backend,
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
        shutdown_settled: true,
        capture_records: trace.as_ref().map_or(0, |t| t.frames().len()),
        capture_lost_records: trace.as_ref().map_or(0, CaptureTrace::lost_records),
        post_activation_zero_allocations: true,
        hardware_qualified: false,
    };

    if let Some(dir) = cli.output_dir.as_deref() {
        fs::create_dir_all(dir).map_err(|e| format!("create output dir: {e}"))?;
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
        fs::write(
            dir.join("summary.json"),
            serde_json::to_vec_pretty(&summary).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("write summary.json: {e}"))?;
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

    // The debug compiler materializes several copies of the statically
    // sized mailbox bank for large products. Reserve the worker's stack
    // before opening any device. Release and default builds are unchanged.
    let result = if cfg!(debug_assertions)
        && esop_ethercat_core::MAX_MAILBOX_BYTES > 128
        && cli.product == ProductChoice::Bound
    {
        std::thread::Builder::new()
            .name("esop-bound".into())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || run_selected(&cli))
            .map_err(|err| format!("create control worker: {err}"))
            .and_then(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e))
            })
    } else {
        run_selected(&cli)
    };
    if let Err(err) = result {
        eprintln!("esop-master: {err}");
        std::process::exit(1);
    }
}

fn run_selected(cli: &CliArgs) -> Result<(), String> {
    match cli.product {
        ProductChoice::SingleAxis => {
            run_product::<1, 1, 1, 0, 64>(&single_axis_product::PRODUCT_CONFIG, cli)
        }
        ProductChoice::DualAxis => {
            run_product::<3, 2, 2, 16, 64>(&dual_axis_product::PRODUCT_CONFIG, cli)
        }
        ProductChoice::MixedVendor => {
            run_product::<3, 2, 2, 16, 64>(&mixed_vendor_product::PRODUCT_CONFIG, cli)
        }
        ProductChoice::Bound => run_product::<
            _,
            _,
            _,
            { bound_product::BOUND_IO_CHANNELS },
            { bound_product::BOUND_EVENT_CAPACITY },
        >(&bound_product::PRODUCT_CONFIG, cli),
    }
}
