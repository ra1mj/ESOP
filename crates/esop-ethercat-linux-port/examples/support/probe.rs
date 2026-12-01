//! Hosted discovery only. No product configuration or motion owner is created.
use esop_ethercat_core::{
    ControlRequest, ControlRequestPool, ControlRxConsumer, EthercatMaster, EthercatPort, LinkState,
    MasterConfig, RequestHandle, RequestState, ScanController, ScanPhase, SiiBlockReader,
    SiiBlockRequest, SiiIdentityReader, SiiPhase, SiiStandardMailbox, wire::MAX_ETHERNET_FRAME_LEN,
};
use serde::Serialize;

pub const MAX_SLAVES: usize = 32;
pub const STATION_BASE: u16 = 0x1001;
const GENERATION: u16 = 1;
const REQUEST_TIMEOUT_NS: u64 = 100_000_000;
const MAX_POLLS: usize = 100_000;

#[derive(Debug, Serialize)]
pub struct ProbeReport {
    pub schema_version: &'static str,
    pub backend: String,
    pub interface: Option<String>,
    pub hardware_qualified: bool,
    pub station_address_base: u16,
    pub elapsed_port_ns: u64,
    pub slaves: Vec<SlaveReport>,
}

#[derive(Debug, Serialize)]
pub struct SlaveReport {
    pub position: u16,
    pub station_address: u16,
    pub vendor_id: u32,
    pub product_code: u32,
    pub revision: u32,
    pub serial: u32,
    pub esc_type: u8,
    pub esc_revision: u8,
    pub esc_build: u16,
    pub fmmu_count: u8,
    pub sync_manager_count: u8,
    pub ram_size_kib: u16,
    pub al_status: u16,
    pub al_status_code: u16,
    pub dl_status: u16,
    pub dc_supported: bool,
    pub dc_system_time: Option<u64>,
    pub dc_receive_times: Option<[u32; 4]>,
    pub mailbox_receive_address: u16,
    pub mailbox_receive_bytes: u16,
    pub mailbox_send_address: u16,
    pub mailbox_send_bytes: u16,
    pub mailbox_protocols: u16,
}

fn checked<T, E: std::fmt::Debug>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|error| format!("{error:?}"))
}

struct ProbeSession<'a, P, W> {
    port: &'a mut P,
    wait: W,
    master: EthercatMaster<1, MAX_ETHERNET_FRAME_LEN>,
    controls: ControlRequestPool<1>,
    deadline_ns: u64,
    actions_remaining: usize,
}

impl<P: EthercatPort, W: FnMut(&mut P) -> Result<(), String>> ProbeSession<'_, P, W>
where
    P::Error: std::fmt::Debug,
{
    fn remaining(&self) -> Result<u64, String> {
        self.deadline_ns
            .checked_sub(self.port.now_ns())
            .filter(|remaining| *remaining > 0)
            .ok_or_else(|| "probe total deadline exceeded".into())
    }

    fn exchange(&mut self, handle: RequestHandle) -> Result<ControlRequest, String> {
        self.remaining()?;
        self.actions_remaining = self
            .actions_remaining
            .checked_sub(1)
            .ok_or("probe action capacity exceeded")?;
        (self.wait)(self.port)?;
        self.remaining()?;
        let pending = *self.controls.get(handle).ok_or("missing probe request")?;
        if self.port.now_ns() >= pending.deadline_ns {
            return Err("probe request deadline exceeded before TX".into());
        }
        let frame = checked(self.master.acquire_frame(GENERATION, pending.deadline_ns))?;
        if let Err(error) = self
            .master
            .build_control_request(&mut self.controls, handle, frame)
        {
            let _ = self.master.release_unarmed_frame(frame);
            return Err(format!("probe build: {error:?}"));
        }
        checked(self.master.submit_frame(self.port, frame))?;
        let mut bytes = [0; MAX_ETHERNET_FRAME_LEN];
        for _ in 0..MAX_POLLS {
            self.remaining()?;
            if self.port.now_ns() >= pending.deadline_ns {
                return Err("probe request deadline exceeded".into());
            }
            if self.port.link_state() != LinkState::Up {
                return Err("probe link down".into());
            }
            let report = checked(self.master.cycle_receive_with_consumer(
                self.port,
                &mut bytes,
                GENERATION,
                &mut ControlRxConsumer::new(&mut self.controls),
            ))?;
            if report.link_down
                || report.corrupt_frames != 0
                || report.unmatched_datagrams != 0
                || report.wkc_mismatches != 0
                || report.consumer_rejections != 0
                || report.timed_out_datagrams != 0
            {
                return Err(format!("probe RX rejected: {report:?}"));
            }
            self.remaining()?;
            let completed = *self
                .controls
                .get(handle)
                .ok_or("missing probe completion")?;
            if completed.state == RequestState::Complete {
                // Completion is from the one armed pool slot, including its
                // immutable lease, generation, address, shape and WKC policy.
                checked(self.controls.release(handle))?;
                return Ok(completed);
            }
            if completed.state == RequestState::Failed {
                return Err(format!(
                    "probe request failed: {:?}",
                    completed.last_error()
                ));
            }
            (self.wait)(self.port)?;
        }
        Err("probe poll capacity exceeded (clock may not be advancing)".into())
    }
}

/// Discover arbitrary slaves using the same RX/control authority as the master.
/// The caller owns the exclusive port and advances virtual time or waits on host.
/// Station addresses are assigned; EEPROM commands only request reads.
pub fn probe<P: EthercatPort>(
    port: &mut P,
    wait: impl FnMut(&mut P) -> Result<(), String>,
    timeout_ns: u64,
) -> Result<ProbeReport, String>
where
    P::Error: std::fmt::Debug,
{
    if port.link_state() != LinkState::Up {
        return Err("probe link down".into());
    }
    let started = port.now_ns();
    let deadline_ns = started
        .checked_add(timeout_ns)
        .filter(|deadline| *deadline > started)
        .ok_or("invalid probe timeout")?;
    let mut session = ProbeSession {
        port,
        wait,
        master: EthercatMaster::new(MasterConfig::new([255; 6], [2, 0, 0, 0, 0, 1])),
        controls: checked(ControlRequestPool::new_with_datagram_indices(&[220]))?,
        deadline_ns,
        actions_remaining: 32_768,
    };
    let mut scan = ScanController::<MAX_SLAVES>::new(STATION_BASE);
    checked(scan.start(GENERATION, started, timeout_ns, REQUEST_TIMEOUT_NS))?;
    while scan.phase() != ScanPhase::Complete {
        session.remaining()?;
        let action = checked(scan.next_action(session.port.now_ns()))?
            .ok_or("scan stopped without completion")?;
        let handle = checked(scan.enqueue_pending(&mut session.controls))?;
        let result = session.exchange(handle)?;
        checked(scan.accept(
            action.token,
            result.generation,
            &result.payload()[..action.read_len as usize],
            result.actual_wkc,
            session.port.now_ns(),
        ))?;
    }
    let mut slaves = Vec::with_capacity(scan.len());
    for record in scan.records() {
        let mut identity = SiiIdentityReader::new();
        checked(identity.start(
            record.station_address,
            GENERATION,
            session.port.now_ns(),
            session.remaining()?,
            REQUEST_TIMEOUT_NS,
        ))?;
        while identity.phase() != SiiPhase::Complete {
            session.remaining()?;
            let action = checked(identity.next_action(session.port.now_ns()))?
                .ok_or("identity stopped without completion")?;
            let handle = checked(identity.enqueue_pending(&mut session.controls))?;
            let result = session.exchange(handle)?;
            checked(identity.accept(
                action.token,
                result.generation,
                &result.payload()[..action.read_len as usize],
                result.actual_wkc,
                session.port.now_ns(),
            ))?;
        }
        let identity = identity.identity().ok_or("missing complete identity")?;
        let mut mailbox = SiiBlockReader::<5>::new();
        checked(mailbox.start(SiiBlockRequest {
            station_address: record.station_address,
            start_word: esop_ethercat_core::SII_STANDARD_RECEIVE_MAILBOX_OFFSET_WORD,
            word_count: esop_ethercat_core::SII_STANDARD_MAILBOX_WORD_COUNT,
            generation: GENERATION,
            now_ns: session.port.now_ns(),
            timeout_ns: session.remaining()?,
            request_timeout_ns: REQUEST_TIMEOUT_NS,
        }))?;
        while mailbox.phase() != SiiPhase::Complete {
            session.remaining()?;
            let action = checked(mailbox.next_action(session.port.now_ns()))?
                .ok_or("mailbox descriptor stopped without completion")?;
            let handle = checked(mailbox.enqueue_pending(&mut session.controls))?;
            let result = session.exchange(handle)?;
            checked(mailbox.accept(
                action.token,
                result.generation,
                &result.payload()[..action.read_len as usize],
                result.actual_wkc,
                session.port.now_ns(),
            ))?;
        }
        let mailbox = checked(SiiStandardMailbox::from_completed_block(&mailbox))?;
        slaves.push(SlaveReport {
            position: record.position,
            station_address: record.station_address,
            vendor_id: identity.vendor_id,
            product_code: identity.product_code,
            revision: identity.revision,
            serial: identity.serial,
            esc_type: record.esc_type,
            esc_revision: record.revision,
            esc_build: record.build,
            fmmu_count: record.fmmu_count,
            sync_manager_count: record.sync_manager_count,
            ram_size_kib: record.ram_size,
            al_status: record.al_status.raw,
            al_status_code: record.al_status.code,
            dl_status: record.dl_status,
            dc_supported: record.dc.supported,
            dc_system_time: record.dc.system_time,
            dc_receive_times: record.dc.receive_times,
            mailbox_receive_address: mailbox.slave_receive_address,
            mailbox_receive_bytes: mailbox.slave_receive_capacity,
            mailbox_send_address: mailbox.slave_send_address,
            mailbox_send_bytes: mailbox.slave_send_capacity,
            mailbox_protocols: mailbox.protocols.bits(),
        });
    }
    Ok(ProbeReport {
        schema_version: "esop.hardware-probe.v1",
        backend: String::new(),
        interface: None,
        hardware_qualified: false,
        station_address_base: STATION_BASE,
        elapsed_port_ns: session.port.now_ns() - started,
        slaves,
    })
}
