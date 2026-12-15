//! Offline comparison against the same validated product and ESI used by generate().
use super::{GeneratedSlave, build_artifacts, sha256_bytes};
use crate::{GeneratorError, Result};
use esop_ethercat_core::{MAX_ESC_FMMUS, MAX_ESC_SYNC_MANAGERS, SiiMailboxProtocols};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs::File, io::Read, path::Path};

// Frozen by the esop.hardware-probe.v1 producer in the Linux port's probe example.
const STATION_BASE: u16 = 0x1001;
const MAX_SLAVES: usize = 32;
const MAX_PROBE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Copy, Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeBackend {
    Sim,
    LinuxRaw,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    schema_version: String,
    backend: ProbeBackend,
    // Required even when null. An incomplete probe must not count as a match.
    #[serde(deserialize_with = "Option::deserialize")]
    interface: Option<String>,
    hardware_qualified: bool,
    station_address_base: u16,
    elapsed_port_ns: u64,
    slaves: Vec<Observed>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observed {
    position: u16,
    station_address: u16,
    vendor_id: u32,
    product_code: u32,
    revision: u32,
    serial: u32,
    esc_type: u8,
    esc_revision: u8,
    esc_build: u16,
    fmmu_count: u8,
    sync_manager_count: u8,
    ram_size_kib: u16,
    al_status: u16,
    al_status_code: u16,
    dl_status: u16,
    dc_supported: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    dc_system_time: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    dc_receive_times: Option<[u32; 4]>,
    mailbox_receive_address: u16,
    mailbox_receive_bytes: u16,
    mailbox_send_address: u16,
    mailbox_send_bytes: u16,
    mailbox_protocols: u16,
}

impl Probe {
    fn validate(&self, expected_backend: ProbeBackend) -> Result<()> {
        if self.schema_version != "esop.hardware-probe.v1" || self.hardware_qualified {
            return Err(GeneratorError::Invalid(
                "expected esop.hardware-probe.v1 with hardware_qualified=false".into(),
            ));
        }
        let valid_interface = match self.backend {
            ProbeBackend::Sim => self.interface.is_none(),
            ProbeBackend::LinuxRaw => self.interface.as_deref().is_some_and(|name| {
                !name.trim().is_empty() && !name.starts_with('-') && !name.contains('\0')
            }),
        };
        if self.backend != expected_backend || !valid_interface {
            return Err(GeneratorError::Invalid(
                "probe backend or interface does not match requested source".into(),
            ));
        }
        if self.station_address_base != STATION_BASE
            || self.slaves.len() > MAX_SLAVES
            || !(1..=60_000_000_000).contains(&self.elapsed_port_ns)
        {
            return Err(GeneratorError::Invalid(
                "invalid probe station base, slave count or elapsed time".into(),
            ));
        }
        for (index, slave) in self.slaves.iter().enumerate() {
            if usize::from(slave.position) != index
                || slave.station_address != STATION_BASE + slave.position
            {
                return Err(GeneratorError::Invalid(format!(
                    "probe row {index} has inconsistent scan position or station address"
                )));
            }
            // System Time may return WKC=0 even when DC is advertised.
            if slave.dc_supported != slave.dc_receive_times.is_some()
                || (!slave.dc_supported && slave.dc_system_time.is_some())
            {
                return Err(GeneratorError::Invalid(format!(
                    "inconsistent probe DC measurements at position {index}"
                )));
            }
        }
        Ok(())
    }
}

/// Only fields observable by probe v1 are compared. Never a qualification or permit.
#[derive(Debug, Serialize)]
pub struct ProbeComparison {
    pub schema_version: &'static str,
    pub config_sha256: String,
    pub probe_sha256: String,
    pub backend: ProbeBackend,
    pub interface: Option<String>,
    pub hardware_qualified: bool,
    pub expected_slaves: usize,
    pub observed_slaves: usize,
    pub unbound_serial_positions: Vec<u16>,
    pub matched: bool,
    pub differences: Vec<ProbeDifference>,
}

#[derive(Debug, Serialize)]
pub struct ProbeDifference {
    pub position: Option<u16>,
    pub name: Option<String>,
    pub field: &'static str,
    pub rule: &'static str,
    pub expected: Value,
    pub observed: Value,
}

/// Rebuild a product in memory, then compare each physical position independently.
/// No artifacts are published, and no port or runtime is opened.
pub fn compare_probe(input: &Path, probe: &Path, backend: ProbeBackend) -> Result<ProbeComparison> {
    let mut bytes = Vec::new();
    File::open(probe)
        .and_then(|file| file.take(MAX_PROBE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|source| GeneratorError::io("read probe", probe, source))?;
    if bytes.len() as u64 > MAX_PROBE_BYTES {
        return Err(GeneratorError::Invalid("probe exceeds 256 KiB".into()));
    }
    let observed: Probe = serde_json::from_slice(&bytes).map_err(|error| {
        GeneratorError::Invalid(format!("invalid probe JSON {}: {error}", probe.display()))
    })?;
    observed.validate(backend)?;
    // Serde also accepts positional arrays for named structs and objects for
    // enum variants. Check the JSON shape without losing duplicate-key errors
    // from the typed parse above.
    if !serde_json::from_slice::<Value>(&bytes).is_ok_and(|value| {
        value["backend"].is_string()
            && value["slaves"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(Value::is_object))
    }) {
        return Err(GeneratorError::Invalid(
            "invalid probe JSON object shape".into(),
        ));
    }
    let product = build_artifacts(input)?;
    let expected = &product.slaves;
    let mut differences = Vec::new();
    if expected.len() != observed.slaves.len() {
        differences.push(ProbeDifference {
            position: None,
            name: None,
            field: "slave_count",
            rule: "equal",
            expected: expected.len().into(),
            observed: observed.slaves.len().into(),
        });
    }
    for slave in expected {
        match observed.slaves.get(usize::from(slave.position)) {
            Some(actual) => compare_slave(slave, actual, &mut differences),
            None => differences.push(ProbeDifference {
                position: Some(slave.position),
                name: Some(slave.name.clone()),
                field: "present",
                rule: "equal",
                expected: true.into(),
                observed: false.into(),
            }),
        }
    }
    for slave in &observed.slaves {
        if !expected.iter().any(|s| s.position == slave.position) {
            differences.push(ProbeDifference {
                position: Some(slave.position),
                name: None,
                field: "present",
                rule: "equal",
                expected: false.into(),
                observed: true.into(),
            });
        }
    }
    Ok(ProbeComparison {
        schema_version: "esop.probe-comparison.v1",
        config_sha256: product.summary.config_sha256,
        probe_sha256: sha256_bytes(&bytes),
        backend,
        interface: observed.interface,
        hardware_qualified: false,
        expected_slaves: expected.len(),
        observed_slaves: observed.slaves.len(),
        unbound_serial_positions: expected
            .iter()
            .filter(|s| s.serial.is_none_or(|value| value.0 == 0))
            .map(|s| s.position)
            .collect(),
        matched: differences.is_empty(),
        differences,
    })
}

fn compare_slave(
    slave: &GeneratedSlave,
    actual: &Observed,
    differences: &mut Vec<ProbeDifference>,
) {
    let mut report = |field, rule, expected, observed| {
        differences.push(ProbeDifference {
            position: Some(slave.position),
            name: Some(slave.name.clone()),
            field,
            rule,
            expected,
            observed,
        });
    };
    // The scanner reads *slave* receive/send, while the generated mailbox is
    // named from the master's perspective. An absent mailbox requires all zeros.
    let mailbox = slave.mailbox.unwrap_or_default();
    for (field, expected, observed) in [
        (
            "station_address",
            slave.station_address.0,
            actual.station_address,
        ),
        (
            "mailbox_receive_address",
            mailbox.send_address,
            actual.mailbox_receive_address,
        ),
        (
            "mailbox_receive_bytes",
            mailbox.send_capacity,
            actual.mailbox_receive_bytes,
        ),
        (
            "mailbox_send_address",
            mailbox.receive_address,
            actual.mailbox_send_address,
        ),
        (
            "mailbox_send_bytes",
            mailbox.receive_capacity,
            actual.mailbox_send_bytes,
        ),
    ] {
        if expected != observed {
            report(field, "equal", expected.into(), observed.into());
        }
    }
    if slave.mailbox.is_none() && actual.mailbox_protocols != 0 {
        report(
            "mailbox_protocols",
            "equal",
            0.into(),
            actual.mailbox_protocols.into(),
        );
    }
    if slave.mailbox_capability == "coe"
        && !SiiMailboxProtocols::from_bits(actual.mailbox_protocols).supports_coe()
    {
        report("coe_supported", "equal", true.into(), false.into());
    }
    for (field, expected, observed) in [
        ("vendor_id", slave.vendor_id.0, actual.vendor_id),
        ("product_code", slave.product_code.0, actual.product_code),
        ("revision", slave.revision.0, actual.revision),
    ] {
        if expected != observed {
            report(field, "equal", expected.into(), observed.into());
        }
    }
    // Match SlaveIdentity::matches: omitted and zero serial numbers are wildcards.
    if let Some(serial) = slave.serial
        && serial.0 != 0
        && serial.0 != actual.serial
    {
        report("serial", "equal", serial.0.into(), actual.serial.into());
    }
    for (field, minimum, maximum, observed) in [
        (
            "fmmu_count",
            slave.sii_fmmu_count,
            MAX_ESC_FMMUS,
            actual.fmmu_count,
        ),
        (
            "sync_manager_count",
            slave.sii_sync_manager_count,
            MAX_ESC_SYNC_MANAGERS,
            actual.sync_manager_count,
        ),
    ] {
        if observed < minimum {
            report(field, "at_least", minimum.into(), observed.into());
        } else if usize::from(observed) > maximum {
            report(field, "at_most", maximum.into(), observed.into());
        }
    }
    if slave.dc.required {
        if !actual.dc_supported {
            report("dc_supported", "equal", true.into(), false.into());
        } else if actual.dc_system_time.is_none() {
            report("dc_system_time", "present", true.into(), false.into());
        }
    }
}
