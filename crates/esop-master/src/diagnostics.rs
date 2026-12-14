//! Collect fixed-size records on the cyclic thread. Only format them after the
//! activated scope ends. A busy monitor must not evict faults with healthy samples.
use crate::realtime::Distribution;
use esop_ethercat_core::{
    CoeEmergencyEvent, EventCode, EventRecord, EventSeverity, ExplicitRecoveryDiagnosticEvent,
    SlaveMonitorEvent, SlaveMonitorEventKind,
};
use esop_master_runtime::{MasterCycleOutcome, MasterRuntime};
use esop_procbuf::ProcBufEvent;
use esop_product_config::ProductDomainConfig;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

const EVENT_LIMIT: usize = 64;
type Runtime<'a, const S: usize, const D: usize, const A: usize, const I: usize, const E: usize> =
    MasterRuntime<'a, S, D, A, 2048, 4, I, E>;

#[derive(Default, Serialize)]
struct ReceiveStats {
    frames: u64,
    bytes: u64,
    datagrams: u64,
    unmatched_datagrams: u64,
    corrupt_frames: u64,
    wkc_mismatches: u64,
    timed_out_datagrams: u64,
    consumer_rejections: u64,
    budget_exhausted_cycles: u64,
    link_down_cycles: u64,
    transport_errors: u64,
    service_faults: u64,
    post_receive_deadline_misses: u64,
}

#[derive(Default, Serialize)]
struct OutputStats {
    active_failures: u64,
    controlled_stop_failures: u64,
    auxiliary_failures: u64,
    transmission_failures: u64,
    state_publish_failures: u64,
    event_publish_failures: u64,
    post_tx_deadline_misses: u64,
    post_publication_deadline_misses: u64,
}

#[derive(Default, Serialize)]
struct DomainStats {
    id: u8,
    name: &'static str,
    due_cycles: u64,
    committed_cycles: u64,
    wkc_mismatch_cycles: u64,
    expected_wkc: u16,
    last_actual_wkc: Option<u16>,
    first_invalid_cycle: Option<u64>,
    max_input_age_cycles: u64,
}

#[derive(Default, Serialize)]
struct Timing {
    deadline_ns: u64,
    max_wakeup_lateness_ns: u64,
    max_completion_from_target_ns: u64,
    deadline_misses: u64,
    first_missed_cycle: Option<u64>,
}

impl Timing {
    fn observe(&mut self, cycle: u64, target: u64, start: u64, end: u64) {
        self.max_wakeup_lateness_ns = self
            .max_wakeup_lateness_ns
            .max(start.saturating_sub(target));
        let elapsed = end.saturating_sub(target);
        self.max_completion_from_target_ns = self.max_completion_from_target_ns.max(elapsed);
        if elapsed >= self.deadline_ns {
            self.deadline_misses += 1;
            self.first_missed_cycle.get_or_insert(cycle);
        }
    }
}

#[derive(Clone, Copy)]
enum Event {
    Wire(EventRecord),
    ProcBuf(ProcBufEvent),
    Emergency(CoeEmergencyEvent),
    Monitor(SlaveMonitorEvent),
    Recovery(ExplicitRecoveryDiagnosticEvent),
}

impl Event {
    fn json(&self) -> Value {
        match self {
            Self::Wire(e) => {
                let mut value = json!({
                    "source": "wire", "cycle": e.cycle, "timestamp_ns": e.timestamp_ns,
                    "code": format!("{:?}", e.code), "severity": e.severity as u8,
                    "index": e.index, "value": e.value, "aux": e.aux,
                });
                if e.code == EventCode::WorkingCounterMismatch {
                    value["expected_wkc"] = e.value.into();
                    value["actual_wkc"] = e.aux.into();
                }
                value
            }
            Self::ProcBuf(e) => json!({
                "source": "procbuf", "timestamp_ns": e.timestamp_ns, "sequence": e.sequence,
                "producer": e.source, "severity": e.severity as u8, "code": e.code,
                "axis_or_device": e.axis_or_device, "value": e.value, "aux": e.aux,
            }),
            Self::Monitor(e) => json!({
                "source": "monitor", "timestamp_ns": e.timestamp_ns, "position": e.position,
                "station_address": e.station_address, "kind": format!("{:?}", e.kind),
            }),
            Self::Emergency(e) => json!({
                "source": "emergency", "timestamp_ns": e.timestamp_ns, "generation": e.generation,
                "station_address": e.station_address, "error_code": e.error_code,
                "counter": e.counter, "error_register": e.error_register,
                "manufacturer_data": e.manufacturer_data,
            }),
            Self::Recovery(e) => json!({
                "source": "recovery", "timestamp_ns": e.timestamp_ns, "cycle": e.cycle,
                "code": e.code as u8, "sequence": e.status.sequence(),
                "station_address": e.status.station_address(), "position": e.status.position(),
                "status": format!("{:?}", e.status),
            }),
        }
    }
}

#[derive(Serialize)]
pub struct RunDiagnostics {
    cycles: u64,
    receive: ReceiveStats,
    output: OutputStats,
    domains: Vec<DomainStats>,
    timing: Timing,
    #[serde(skip)]
    wakeup: Distribution,
    #[serde(skip)]
    completion: Distribution,
    #[serde(skip)]
    execution: Distribution,
    #[serde(skip)]
    frmw_application: Sha256,
    dc_locked_cycles: u64,
    dc_receive_errors: u64,
    peak_abs_reference_offset_ns: u64,
    peak_reference_jitter_ns: u64,
    peak_sync_window_ns: Option<u32>,
    #[serde(skip)]
    monitor_samples: u64,
    #[serde(skip)]
    monitor_faults: u64,
    #[serde(skip)]
    emergencies: u64,
    #[serde(skip)]
    overwritten_events: u64,
    #[serde(skip)]
    recent: VecDeque<Event>,
    #[serde(skip)]
    first_wire_error: Option<Event>,
}

impl RunDiagnostics {
    pub fn new(domains: &[ProductDomainConfig], deadline_ns: u64) -> Self {
        Self {
            cycles: 0,
            receive: ReceiveStats::default(),
            output: OutputStats::default(),
            domains: domains
                .iter()
                .map(|domain| DomainStats {
                    id: domain.config.id,
                    name: domain.name,
                    expected_wkc: domain.expected_wkc,
                    ..DomainStats::default()
                })
                .collect(),
            timing: Timing {
                deadline_ns,
                ..Timing::default()
            },
            wakeup: Distribution::new(),
            completion: Distribution::new(),
            execution: Distribution::new(),
            frmw_application: Sha256::new(),
            dc_locked_cycles: 0,
            dc_receive_errors: 0,
            peak_abs_reference_offset_ns: 0,
            peak_reference_jitter_ns: 0,
            peak_sync_window_ns: None,
            monitor_samples: 0,
            monitor_faults: 0,
            emergencies: 0,
            overwritten_events: 0,
            recent: VecDeque::with_capacity(EVENT_LIMIT),
            first_wire_error: None,
        }
    }

    fn record(&mut self, event: Event) {
        if self.recent.len() == EVENT_LIMIT {
            self.recent.pop_front();
            self.overwritten_events = self.overwritten_events.saturating_add(1);
        }
        self.recent.push_back(event);
    }

    pub fn drain<const S: usize, const D: usize, const A: usize, const I: usize, const E: usize>(
        &mut self,
        runtime: &mut Runtime<'_, S, D, A, I, E>,
    ) {
        while let Some(event) = runtime.pop_wire_event() {
            if matches!(event.severity, EventSeverity::Error | EventSeverity::Fault) {
                self.first_wire_error.get_or_insert(Event::Wire(event));
            }
            self.record(Event::Wire(event));
        }
        // ProcBuf may be shared externally. Bound the work even if refilled.
        for _ in 0..E {
            let Some(event) = runtime.pop_procbuf_event() else {
                break;
            };
            self.record(Event::ProcBuf(event));
        }
        while let Some(event) = runtime.pop_emergency() {
            self.emergencies = self.emergencies.saturating_add(1);
            self.record(Event::Emergency(event));
        }
        while let Some(event) = runtime.pop_monitor_event() {
            if event.kind == SlaveMonitorEventKind::SamplePublished {
                self.monitor_samples = self.monitor_samples.saturating_add(1);
            } else {
                self.monitor_faults = self.monitor_faults.saturating_add(1);
                self.record(Event::Monitor(event));
            }
        }
        while let Some(event) = runtime.pop_recovery_event() {
            self.record(Event::Recovery(event));
        }
    }

    pub fn observe<
        const S: usize,
        const D: usize,
        const A: usize,
        const I: usize,
        const E: usize,
        T,
    >(
        &mut self,
        runtime: &Runtime<'_, S, D, A, I, E>,
        outcome: &MasterCycleOutcome<T, D>,
    ) {
        let report = &outcome.service_report;
        let tx = &outcome.stop_outcome;
        self.output.active_failures += u64::from(tx.active_failure.is_some());
        self.output.controlled_stop_failures += u64::from(tx.controlled_stop_failure.is_some());
        self.output.auxiliary_failures += u64::from(tx.auxiliary_failure.is_some());
        self.output.transmission_failures += u64::from(tx.transmission.is_err());
        self.output.state_publish_failures += u64::from(tx.state_publish.is_err())
            + u64::from(matches!(tx.deadline_correction_publish, Some(Err(_))));
        self.output.event_publish_failures += u64::from(matches!(tx.event_publish, Some(Err(_))))
            + u64::from(matches!(tx.deadline_correction_events, Some(Err(_))));
        self.output.post_tx_deadline_misses += u64::from(tx.post_tx_deadline_met == Some(false));
        self.output.post_publication_deadline_misses +=
            u64::from(tx.post_publication_deadline_met == Some(false));
        let received = report.received();
        let r = &received.report;
        self.cycles += 1;
        let rx = &mut self.receive;
        rx.frames += r.received_frames as u64;
        rx.bytes = rx.bytes.saturating_add(r.received_bytes as u64);
        rx.datagrams += r.parsed_datagrams as u64;
        rx.unmatched_datagrams += r.unmatched_datagrams as u64;
        rx.corrupt_frames += r.corrupt_frames as u64;
        rx.wkc_mismatches += r.wkc_mismatches as u64;
        rx.timed_out_datagrams += r.timed_out_datagrams as u64;
        rx.consumer_rejections += r.consumer_rejections as u64;
        rx.budget_exhausted_cycles += u64::from(r.budget_exhausted);
        rx.link_down_cycles += u64::from(r.link_down);
        rx.transport_errors += u64::from(received.transport_error.is_some());
        rx.service_faults += u64::from(report.fault().is_some());
        rx.post_receive_deadline_misses += u64::from(!report.post_receive_deadline_met());

        let schedule = runtime.active().schedule();
        let tick = (r.cycle - 1) % u64::from(schedule.hyperperiod_ticks());
        let slot = schedule.slot(tick as u32);
        for domain in &mut self.domains {
            if !slot.is_due(domain.id) {
                continue;
            }
            let Some(q) = runtime.domain_quality(domain.id) else {
                continue;
            };
            domain.due_cycles += 1;
            domain.last_actual_wkc = Some(q.actual_wkc);
            domain.max_input_age_cycles = domain.max_input_age_cycles.max(q.input_age_cycles);
            domain.wkc_mismatch_cycles += u64::from(q.consecutive_wkc_mismatches > 0);
            if q.valid && q.complete && q.last_valid_cycle == r.cycle {
                domain.committed_cycles += 1;
            } else {
                domain.first_invalid_cycle.get_or_insert(r.cycle);
            }
        }

        let dc = runtime.dc();
        if dc.is_enabled() {
            // Hash the eight application bytes from each regular cycle. The
            // external instrument can independently extract these on TX.
            self.frmw_application
                .update(dc.last_application_time_ns().to_le_bytes());
            self.dc_locked_cycles += u64::from(tx.quality.distributed_clock_locked);
            self.dc_receive_errors += u64::from(received.dc_result.is_err());
            let monitor = dc.monitor();
            self.peak_abs_reference_offset_ns = self
                .peak_abs_reference_offset_ns
                .max(monitor.offset_ns().unsigned_abs());
            self.peak_reference_jitter_ns = self.peak_reference_jitter_ns.max(monitor.jitter_ns());
            if let Some(window) = dc.sync_window_monitor()
                && window.sample_count() > 0
            {
                self.peak_sync_window_ns = Some(
                    self.peak_sync_window_ns
                        .unwrap_or(0)
                        .max(window.difference_ns()),
                );
            }
        }
    }

    pub fn finish_cycle(&mut self, target: u64, start: u64, end: u64) {
        self.timing.observe(self.cycles, target, start, end);
        self.wakeup.record(start.saturating_sub(target));
        self.completion.record(end.saturating_sub(target));
        self.execution.record(end.saturating_sub(start));
    }

    /// Non-realtime export. The aggregate covers regular cycles. Final state
    /// and queued diagnostics include any attempted shutdown steps as well.
    pub fn export<
        const S: usize,
        const D: usize,
        const A: usize,
        const I: usize,
        const E: usize,
    >(
        &self,
        runtime: &Runtime<'_, S, D, A, I, E>,
        now_ns: u64,
        backend: &str,
        error: Option<&str>,
    ) -> Value {
        let snap = runtime.snapshot();
        let dc = runtime.dc();
        let identity: Vec<_> = runtime
            .startup()
            .records()
            .iter()
            .map(|s| {
                json!({
                    "position": s.position, "station_address": s.station_address,
                    "vendor_id": s.identity.vendor_id, "product_code": s.identity.product_code,
                    "revision": s.identity.revision, "serial": s.identity.serial,
                    "online": s.online, "configured": s.configured,
                })
            })
            .collect();
        let drive_identity = runtime.drive_identity_check().map(|check| {
            let drives: Vec<_> = check.rows().iter().map(|row| json!({
                "position": row.position, "station_address": row.station_address,
                "sii": [row.sii.vendor_id, row.sii.product_code, row.sii.revision, row.sii.serial],
                "coe": row.coe,
                "errors": row.errors.iter().map(|e| e.as_ref().map(|error| format!("{error:?}"))).collect::<Vec<_>>(),
                "wkc_mismatches": row.wkc_mismatches, "passed": row.passed(),
            })).collect();
            json!({"complete": check.is_complete(), "passed": check.passed(), "drives": drives})
        });
        let age_limit = runtime
            .product()
            .metadata
            .base_period_ns
            .saturating_mul((S as u64 * 24 + 32).max(64));
        let segment = runtime.startup().dc_topology().and_then(|topology| {
            esop_ethercat_core::locate_link_fault(
                topology,
                runtime.monitor_snapshots(),
                now_ns,
                age_limit,
            )
        });
        let stations: Vec<_> = runtime.monitor_snapshots().iter().map(|s| json!({
            "position": s.position, "station_address": s.station_address,
            "known": s.known, "sample_sequence": s.sample_sequence, "age_ns": s.age_ns(now_ns),
            "al_status": s.al_status.raw, "al_code": s.al_status.code, "dl_status": s.dl_status,
            "error": s.error.map(|e| format!("{e:?}")),
        })).collect();
        json!({
            "schema_version": "esop.master-diagnostics.v1",
            "config_sha256": crate::hex(&runtime.product().metadata.config_sha256),
            "backend": backend, "clock": if backend == "raw" { "host_monotonic" } else { "virtual" },
            "hardware_qualified": false, "cycle_error": error,
            "cyclic": self,
            "frmw_application_sha256": dc.is_enabled().then(||crate::hex(&self.frmw_application.clone().finalize())),
            "startup_identity": identity,
            "drive_identity": drive_identity,
            "mailbox_limit_bytes": esop_ethercat_core::MAX_MAILBOX_BYTES,
            "host_or_virtual_latency": {
                "wakeup_lateness": self.wakeup.json(), "completion_from_target": self.completion.json(),
                "execution": self.execution.json(),
            },
            "suspected_link": segment.map(|edge| json!({
                "upstream_position":edge.upstream_position,"upstream_port":edge.upstream_port,
                "downstream_position":edge.downstream_position,"downstream_port":edge.downstream_port,
            })),
            "final_state": {
                "cycle": snap.cycle, "lifecycle": format!("{:?}", snap.lifecycle_state),
                "first_fault_code": runtime.guard().first_fault_code(),
                "latched_fault_code": snap.latched_fault_code,
                "dc_enabled": dc.is_enabled(), "dc_locked": snap.dc_locked,
                "sync_window": dc.sync_window_monitor().map(|w| json!({
                    "limit_ns": w.max_difference_ns(), "samples": w.sample_count(),
                    "missing": w.missing_count(), "losses": w.loss_count(),
                    "recoveries": w.recovery_count(), "state": format!("{:?}", w.state()),
                })),
                "stations": stations,
            },
            "event_counts": {
                "monitor_samples": self.monitor_samples, "monitor_faults": self.monitor_faults,
                "emergencies": self.emergencies, "overwritten_events": self.overwritten_events,
            },
            "queue_losses": {
                "wire": runtime.lost_wire_events(), "procbuf": runtime.procbuf().lost_events(),
                "monitor": runtime.lost_monitor_events(), "emergency_forwarding": runtime.emergency_overflows(),
                "recovery": snap.lost_recovery_events,
            },
            "first_wire_error": self.first_wire_error.as_ref().map(Event::json),
            "recent_events": self.recent.iter().map(Event::json).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_deadline_includes_late_wakeup() {
        let mut timing = Timing {
            deadline_ns: 100,
            ..Timing::default()
        };
        timing.observe(1, 1000, 1070, 1099);
        timing.observe(2, 2000, 2080, 2100);
        timing.observe(3, 3000, 3200, 3230);
        assert_eq!(timing.deadline_misses, 2);
        assert_eq!(timing.first_missed_cycle, Some(2));
        assert_eq!(timing.max_wakeup_lateness_ns, 200);
        assert_eq!(timing.max_completion_from_target_ns, 230);
    }

    #[test]
    fn event_history_keeps_latest_records_without_growing() {
        let mut stats = RunDiagnostics::new(&[], 1);
        let capacity = stats.recent.capacity();
        for sequence in 0..80 {
            stats.record(Event::ProcBuf(ProcBufEvent {
                sequence,
                ..ProcBufEvent::EMPTY
            }));
        }
        assert_eq!(stats.recent.capacity(), capacity);
        assert_eq!(stats.overwritten_events, 16);
        assert_eq!(stats.recent.front().unwrap().json()["sequence"], 16);
        assert_eq!(stats.recent.back().unwrap().json()["sequence"], 79);
    }
}
