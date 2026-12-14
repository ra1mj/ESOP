//! Optional, inhibited comparison of scanned SII identities with CoE 0x1018.
//! The controller never edits the startup records or grants motion authority.

use crate::MasterSdoError;
use esop_ethercat_core::{
    ControlError, EthercatState, MailboxError, SdoError, SdoRequestError, SdoRequestHandle,
    SlaveIdentity, SlaveRecord,
};
use esop_product_config::{ProductSlaveConfig, ProductSlaveKind};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriveIdentityStartError {
    AlreadyStarted,
    InvalidState,
    InvalidTimeout,
    NoDrives,
    UnverifiedStation(u16),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriveIdentityError {
    Submit(MasterSdoError),
    Request(SdoRequestError),
    Release(SdoRequestError),
    MissingObject { abort_code: u32 },
    Timeout,
    DeadlineOverflow,
    InvalidLength { bytes: usize },
    Mismatch { expected: u32, actual: u32 },
}

impl From<SdoRequestError> for DriveIdentityError {
    fn from(error: SdoRequestError) -> Self {
        match error {
            SdoRequestError::Sdo(SdoError::Abort(abort_code @ (0x0602_0000 | 0x0609_0011))) => {
                Self::MissingObject { abort_code }
            }
            SdoRequestError::Timeout
            | SdoRequestError::Sdo(SdoError::Timeout)
            | SdoRequestError::Mailbox(
                MailboxError::Timeout | MailboxError::Control(ControlError::Timeout),
            ) => Self::Timeout,
            _ => Self::Request(error),
        }
    }
}

/// Entries are ordered by 0x1018 subindex 1..=4 (vendor, product, revision,
/// serial). A missing value without an error has not yet been collected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DriveIdentityRecord {
    pub position: u16,
    pub station_address: u16,
    /// Actual bus observation, including the serial even for a wildcard product.
    pub sii: SlaveIdentity,
    pub coe: [Option<u32>; 4],
    pub errors: [Option<DriveIdentityError>; 4],
    /// All bus WKC mismatches during this station's requests. They cannot be
    /// attributed to this particular mailbox without wire-level evidence.
    pub wkc_mismatches: u64,
}

impl DriveIdentityRecord {
    const EMPTY: Self = Self {
        position: 0,
        station_address: 0,
        sii: SlaveIdentity::EMPTY,
        coe: [None; 4],
        errors: [None; 4],
        wkc_mismatches: 0,
    };

    fn expected(&self) -> [u32; 4] {
        [
            self.sii.vendor_id,
            self.sii.product_code,
            self.sii.revision,
            self.sii.serial,
        ]
    }

    pub fn passed(&self) -> bool {
        self.wkc_mismatches == 0
            && self.errors == [None; 4]
            && self.coe == self.expected().map(Some)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Upload {
    pub position: u16,
    pub subindex: u8,
    pub deadline_ns: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingUpload {
    pub handle: SdoRequestHandle,
    pub station_address: u16,
    pub deadline_ns: u64,
}

/// A single pass over the configured drives. One generation-tagged SDO handle
/// may be outstanding at any time. Only the runtime owning the bank can step it.
#[derive(Debug)]
pub struct DriveIdentityCheck<const SLAVES: usize> {
    records: [DriveIdentityRecord; SLAVES],
    count: usize,
    station: usize,
    field: usize,
    timeout_ns: u64,
    pending: Option<PendingUpload>,
}

impl<const SLAVES: usize> DriveIdentityCheck<SLAVES> {
    pub(crate) fn new(
        slaves: &[ProductSlaveConfig; SLAVES],
        records: &[SlaveRecord],
        timeout_ns: u64,
    ) -> Result<Self, DriveIdentityStartError> {
        if timeout_ns == 0 {
            return Err(DriveIdentityStartError::InvalidTimeout);
        }
        let mut check = Self {
            records: [DriveIdentityRecord::EMPTY; SLAVES],
            count: 0,
            station: 0,
            field: 0,
            timeout_ns,
            pending: None,
        };
        for slave in slaves
            .iter()
            .filter(|s| s.kind == ProductSlaveKind::Cia402Drive)
        {
            let observed = records
                .get(usize::from(slave.position))
                .filter(|r| {
                    r.position == slave.position
                        && r.station_address == slave.station_address
                        && r.online
                        && r.configured
                        && !r.al_status.error
                        && r.al_status.state == EthercatState::Op
                        && r.identity.matches(slave.identity)
                })
                .ok_or(DriveIdentityStartError::UnverifiedStation(slave.position))?;
            check.records[check.count] = DriveIdentityRecord {
                position: observed.position,
                station_address: observed.station_address,
                sii: observed.identity,
                ..DriveIdentityRecord::EMPTY
            };
            check.count += 1;
        }
        if check.count == 0 {
            return Err(DriveIdentityStartError::NoDrives);
        }
        Ok(check)
    }

    pub fn rows(&self) -> &[DriveIdentityRecord] {
        &self.records[..self.count]
    }
    pub const fn is_complete(&self) -> bool {
        self.station == self.count
    }
    pub fn passed(&self) -> bool {
        self.is_complete() && self.rows().iter().all(DriveIdentityRecord::passed)
    }

    pub(crate) fn next(&mut self, now_ns: u64) -> Option<Upload> {
        if self.pending.is_some() || self.is_complete() {
            return None;
        }
        let Some(deadline_ns) = now_ns.checked_add(self.timeout_ns) else {
            self.finish_field(Err(DriveIdentityError::DeadlineOverflow));
            return None;
        };
        Some(Upload {
            position: self.records[self.station].position,
            subindex: (self.field + 1) as u8,
            deadline_ns,
        })
    }

    pub(crate) fn submitted(
        &mut self,
        upload: Upload,
        result: Result<SdoRequestHandle, MasterSdoError>,
    ) {
        match result {
            Ok(handle) => {
                self.pending = Some(PendingUpload {
                    handle,
                    station_address: self.records[self.station].station_address,
                    deadline_ns: upload.deadline_ns,
                })
            }
            Err(error) => self.finish_field(Err(DriveIdentityError::Submit(error))),
        }
    }

    pub(crate) fn poll(&mut self, now_ns: u64, wkc_mismatches: usize) -> Option<PendingUpload> {
        let pending = self.pending?;
        let row = &mut self.records[self.station];
        row.wkc_mismatches = row.wkc_mismatches.saturating_add(wkc_mismatches as u64);
        // Mark late evidence immediately. The bank still owns the in-flight
        // transaction until its normal terminal event, even after expiry.
        if now_ns >= pending.deadline_ns {
            row.errors[self.field] = Some(DriveIdentityError::Timeout);
        }
        Some(pending)
    }

    pub(crate) fn finish_field(&mut self, result: Result<u32, DriveIdentityError>) {
        let row = &mut self.records[self.station];
        if row.errors[self.field].is_none() {
            match result {
                Ok(actual) => {
                    row.coe[self.field] = Some(actual);
                    let expected = row.expected()[self.field];
                    if actual != expected {
                        row.errors[self.field] =
                            Some(DriveIdentityError::Mismatch { expected, actual });
                    }
                }
                Err(error) => row.errors[self.field] = Some(error),
            }
        }
        self.pending = None;
        self.field += 1;
        if self.field == 4 {
            self.field = 0;
            self.station += 1;
        }
    }
}

pub(crate) fn decode_upload(data: &[u8]) -> Result<u32, DriveIdentityError> {
    let bytes = data
        .try_into()
        .map_err(|_| DriveIdentityError::InvalidLength { bytes: data.len() })?;
    Ok(u32::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use esop_ethercat_core::{SiiIdentityReader, SiiPhase};

    // Independently encoded numeric observations only. No capture, device
    // description, executable, or manufacturer strings are embedded here.
    // https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/dumps/eeprom/akd.hex
    // https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/dumps/soem-sdinfo-akd.pcapng
    #[test]
    fn akd_sii_words_agree_with_the_three_observed_eeprom_reads_but_do_not_prove_coe() {
        // SII words 0x08..0x0f. Feed the existing asynchronous reader in
        // its own two-byte access pattern. This is not a SOEM trace replay.
        let words: [u16; 8] = [0x006a, 0, 0x4b44, 0x0041, 2, 0, 0x0093, 0x9983];
        let mut reader = SiiIdentityReader::new();
        reader.start(0x1001, 1, 0, 1_000_000, 1_000).unwrap();
        for tick in 1..=32 {
            let action = reader.next_action(tick).unwrap().unwrap();
            let value = if reader.phase() == SiiPhase::ReadingData {
                words[usize::from(action.word_address - 8)]
            } else {
                0
            };
            reader
                .accept(
                    action.token,
                    action.generation,
                    &value.to_le_bytes()[..action.read_len as usize],
                    1,
                    tick,
                )
                .unwrap();
        }
        let row = DriveIdentityRecord {
            sii: reader.identity().unwrap(),
            ..DriveIdentityRecord::EMPTY
        };
        // FPRD of 0x0508 in packets 54, 62, 70 (WKC 1). The serial is
        // present in the separate EEPROM snapshot only.
        assert_eq!(row.expected(), [0x6a, 0x0041_4b44, 2, 0x9983_0093]);
        assert!(!row.passed());
    }

    // https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/dumps/soem-sdinfo-el7-sdo.txt
    // Leadshine ELP-EC400S. Compare SOEM's scan summary (line 18) with
    // 0x1018:01..03 (lines 68..76). The scan summary omits the serial.
    #[test]
    fn elp_ec400s_coe_product_code_must_not_replace_the_scanned_product_code() {
        let scanned = SlaveIdentity {
            vendor_id: 0x4321,
            product_code: 0x10b2,
            revision: 1,
            serial: 0,
        };
        let mut check = DriveIdentityCheck {
            records: [DriveIdentityRecord {
                sii: scanned,
                ..DriveIdentityRecord::EMPTY
            }],
            count: 1,
            station: 0,
            field: 0,
            timeout_ns: 1,
            pending: None,
        };
        for observed in [0x4321u32, 0x00b2, 1] {
            check.finish_field(decode_upload(&observed.to_le_bytes()));
        }
        let row = &check.rows()[0];
        assert_eq!(row.sii, scanned);
        assert_eq!(row.coe, [Some(0x4321), Some(0x00b2), Some(1), None]);
        assert_eq!(
            row.errors,
            [
                None,
                Some(DriveIdentityError::Mismatch {
                    expected: 0x10b2,
                    actual: 0x00b2
                }),
                None,
                None
            ]
        );
        assert!(!check.passed());
    }
}
