//! Static, quality-carrying PDO copy from one slave to another via the master.

use crate::domain::{Domain, DomainQuality};
use crate::domain_registry::{
    DomainRegistry, DomainRegistryError, DomainRegistryPhase, PdoEntryHandle,
};
use crate::pdo::PdoDirection;
use crate::wire::Command;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlaveCopyError {
    Registry(DomainRegistryError),
    RegistryNotActive,
    SameSlave,
    WrongDirection,
    InvalidWidth,
    UnalignedField,
    QualityFieldOverlap,
    MissingDatagram,
    DomainMismatch,
    ImageBounds,
    TargetNotDue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlaveCopyPlanSetError {
    CapacityExceeded,
    TargetOverlap { existing_index: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlaveCopyStatus {
    Valid,
    InvalidSource,
    StaleSource,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlaveCopyOutcome {
    pub status: SlaveCopyStatus,
    pub source_last_valid_cycle: u64,
    pub source_age_cycles: u64,
    pub target_cycle: u64,
}

impl SlaveCopyOutcome {
    pub(crate) const EMPTY: Self = Self {
        status: SlaveCopyStatus::InvalidSource,
        source_last_valid_cycle: 0,
        source_age_cycles: 0,
        target_cycle: 0,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlaveCopyApplication {
    pub plan_index: usize,
    pub outcome: SlaveCopyOutcome,
}

impl SlaveCopyApplication {
    pub(crate) const EMPTY: Self = Self {
        plan_index: 0,
        outcome: SlaveCopyOutcome::EMPTY,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlaveCopyPublication<const PLANS: usize> {
    target_cycle: u64,
    applications: [SlaveCopyApplication; PLANS],
    count: usize,
}

#[derive(Clone, Copy)]
pub struct SlaveCopyPublishedImage<'a> {
    bytes: &'a [u8],
    cycle: u64,
}

impl<'a> SlaveCopyPublishedImage<'a> {
    pub const fn cycle(self) -> u64 {
        self.cycle
    }

    pub const fn bytes(self) -> &'a [u8] {
        self.bytes
    }
}

impl<const PLANS: usize> SlaveCopyPublication<PLANS> {
    pub(crate) const fn new(
        target_cycle: u64,
        applications: [SlaveCopyApplication; PLANS],
        count: usize,
    ) -> Self {
        Self {
            target_cycle,
            applications,
            count,
        }
    }

    pub const fn target_cycle(&self) -> u64 {
        self.target_cycle
    }

    pub const fn len(&self) -> usize {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn applications(&self) -> &[SlaveCopyApplication] {
        &self.applications[..self.count]
    }
}

/// Caller-owned double-page product process image. Only the published page is
/// visible outside the core; scheduled copy publication stages into the other
/// page and swaps it after every due plan succeeds.
pub struct SlaveCopyProcessImage<const BYTES: usize> {
    pages: [[u8; BYTES]; 2],
    published_page: usize,
    published_cycle: u64,
}

impl<const BYTES: usize> SlaveCopyProcessImage<BYTES> {
    pub const fn new(initial: [u8; BYTES]) -> Self {
        Self {
            pages: [initial, initial],
            published_page: 0,
            published_cycle: 0,
        }
    }

    pub const fn published_cycle(&self) -> u64 {
        self.published_cycle
    }

    pub fn published(&self) -> &[u8; BYTES] {
        &self.pages[self.published_page]
    }

    pub fn published_image(&self) -> SlaveCopyPublishedImage<'_> {
        SlaveCopyPublishedImage {
            bytes: self.published(),
            cycle: self.published_cycle,
        }
    }

    pub(crate) fn stage_from_published(&mut self) -> &mut [u8; BYTES] {
        let staging_page = self.published_page ^ 1;
        let published = self.pages[self.published_page];
        self.pages[staging_page] = published;
        &mut self.pages[staging_page]
    }

    pub(crate) fn commit(&mut self, target_cycle: u64) {
        self.published_page ^= 1;
        self.published_cycle = target_cycle;
    }
}

/// One immutable link between a source TxPDO and a destination RxPDO.
///
/// The destination quality byte is 1 for fresh verified data, 0 otherwise.
/// A bad source replaces the destination field with the explicitly configured
/// fallback byte. This is ordinary process-data handling, not a safety channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlaveCopyPlan {
    source_domain_id: u8,
    target_domain_id: u8,
    source_address: u32,
    target_address: u32,
    target_process_image_offset: usize,
    source_offset: usize,
    target_offset: usize,
    quality_offset: usize,
    len: usize,
    source_len: usize,
    target_len: usize,
    source_expected_wkc: u16,
    source_full_wkc: u16,
    source_period_ticks: u32,
    source_phase_ticks: u32,
    target_period_ticks: u32,
    target_phase_ticks: u32,
    invalid_fill: u8,
}

struct SlaveCopySourceImage<'a> {
    address: u32,
    bytes: &'a [u8],
    quality: DomainQuality,
}

struct SlaveCopyTargetImage {
    address: u32,
    len: usize,
    base: usize,
}

impl SlaveCopyPlan {
    const EMPTY: Self = Self {
        source_domain_id: 0,
        target_domain_id: 0,
        source_address: 0,
        target_address: 0,
        target_process_image_offset: 0,
        source_offset: 0,
        target_offset: 0,
        quality_offset: 0,
        len: 0,
        source_len: 0,
        target_len: 0,
        source_expected_wkc: 0,
        source_full_wkc: 0,
        source_period_ticks: 1,
        source_phase_ticks: 0,
        target_period_ticks: 1,
        target_phase_ticks: 0,
        invalid_fill: 0,
    };

    /// Bind a plan only after all PDOs and datagrams are frozen by activation.
    /// Source and target fields must be whole bytes of identical width, and
    /// each must be covered by a matching process-data datagram.
    pub fn build<const DOMAINS: usize, const PDOS: usize, const DATAGRAMS: usize>(
        registry: &DomainRegistry<DOMAINS, PDOS, DATAGRAMS>,
        source: PdoEntryHandle,
        target: PdoEntryHandle,
        target_quality: PdoEntryHandle,
        invalid_fill: u8,
    ) -> Result<Self, SlaveCopyError> {
        if registry.phase() != DomainRegistryPhase::Active {
            return Err(SlaveCopyError::RegistryNotActive);
        }
        let source_pdo = registry.pdo(source).map_err(SlaveCopyError::Registry)?;
        let target_pdo = registry.pdo(target).map_err(SlaveCopyError::Registry)?;
        let quality_pdo = registry
            .pdo(target_quality)
            .map_err(SlaveCopyError::Registry)?;
        if source_pdo.slave_position == target_pdo.slave_position {
            return Err(SlaveCopyError::SameSlave);
        }
        if source_pdo.entry.direction != PdoDirection::Tx
            || target_pdo.entry.direction != PdoDirection::Rx
            || quality_pdo.entry.direction != PdoDirection::Rx
            || target.domain_id() != target_quality.domain_id()
            || target_pdo.slave_position != quality_pdo.slave_position
        {
            return Err(SlaveCopyError::WrongDirection);
        }
        let source_field = source_pdo.entry;
        let target_field = target_pdo.entry;
        let quality_field = quality_pdo.entry;
        if source_field.bit_length == 0
            || source_field.bit_length != target_field.bit_length
            || source_field.bit_length % 8 != 0
            || quality_field.bit_length != 8
            || quality_field.signed
        {
            return Err(SlaveCopyError::InvalidWidth);
        }
        if source_field.bit_offset % 8 != 0
            || target_field.bit_offset % 8 != 0
            || quality_field.bit_offset % 8 != 0
        {
            return Err(SlaveCopyError::UnalignedField);
        }
        let len = usize::from(source_field.bit_length / 8);
        let source_offset = source_field.bit_offset / 8;
        let target_offset = target_field.bit_offset / 8;
        let quality_offset = quality_field.bit_offset / 8;
        if (target_offset..target_offset + len).contains(&quality_offset) {
            return Err(SlaveCopyError::QualityFieldOverlap);
        }
        let source_info = registry
            .domain(source.domain_id())
            .map_err(SlaveCopyError::Registry)?;
        let target_info = registry
            .domain(target.domain_id())
            .map_err(SlaveCopyError::Registry)?;
        if source_info.input_expected_wkc == 0
            || !covered_by_datagram(registry, source.domain_id(), source_offset, len, true)?
            || !covered_by_datagram(registry, target.domain_id(), target_offset, len, false)?
            || !covered_by_datagram(registry, target.domain_id(), quality_offset, 1, false)?
        {
            return Err(SlaveCopyError::MissingDatagram);
        }
        Ok(Self {
            source_domain_id: source.domain_id(),
            target_domain_id: target.domain_id(),
            source_address: source_info.config.logical_address,
            target_address: target_info.config.logical_address,
            target_process_image_offset: target_info.config.process_image_offset,
            source_offset,
            target_offset,
            quality_offset,
            len,
            source_len: source_info.config.process_image_len,
            target_len: target_info.config.process_image_len,
            source_expected_wkc: source_info.input_expected_wkc,
            source_full_wkc: source_info.expected_wkc,
            source_period_ticks: source_info.config.period_ticks,
            source_phase_ticks: source_info.config.phase_ticks,
            target_period_ticks: target_info.config.period_ticks,
            target_phase_ticks: target_info.config.phase_ticks,
            invalid_fill,
        })
    }

    pub const fn source_domain_id(&self) -> u8 {
        self.source_domain_id
    }

    pub const fn target_domain_id(&self) -> u8 {
        self.target_domain_id
    }

    pub const fn target_process_image_offset(&self) -> usize {
        self.target_process_image_offset
    }

    pub const fn payload_len(&self) -> usize {
        self.len
    }

    pub const fn target_due(&self, target_cycle: u64) -> bool {
        target_cycle != 0
            && (target_cycle - 1) % self.target_period_ticks as u64
                == self.target_phase_ticks as u64
    }

    /// Call after finishing the source receive and immediately before building
    /// the target frame for `target_cycle`. Errors leave outputs unchanged;
    /// the caller must not transmit the target frame on error.
    pub fn apply_to_domains<
        const SOURCE_BYTES: usize,
        const SOURCE_SEGMENTS: usize,
        const TARGET_BYTES: usize,
        const TARGET_SEGMENTS: usize,
    >(
        &self,
        source: &Domain<SOURCE_BYTES, SOURCE_SEGMENTS>,
        target: &mut Domain<TARGET_BYTES, TARGET_SEGMENTS>,
        target_cycle: u64,
    ) -> Result<SlaveCopyOutcome, SlaveCopyError> {
        self.apply_images(
            source.logical_address(),
            source.input(),
            source.quality(),
            target.logical_address(),
            target.output_mut(),
            target_cycle,
        )
    }

    /// Copy between different slaves mapped into the same Domain.
    pub fn apply_within_domain<const BYTES: usize, const SEGMENTS: usize>(
        &self,
        domain: &mut Domain<BYTES, SEGMENTS>,
        target_cycle: u64,
    ) -> Result<SlaveCopyOutcome, SlaveCopyError> {
        let address = domain.logical_address();
        let quality = domain.quality();
        let (input, output) = domain.process_images_mut();
        self.apply_images(address, input, quality, address, output, target_cycle)
    }

    fn apply_images(
        &self,
        source_address: u32,
        source_image: &[u8],
        source_quality: DomainQuality,
        target_address: u32,
        target_image: &mut [u8],
        target_cycle: u64,
    ) -> Result<SlaveCopyOutcome, SlaveCopyError> {
        let outcome = self.preflight_images(
            SlaveCopySourceImage {
                address: source_address,
                bytes: source_image,
                quality: source_quality,
            },
            SlaveCopyTargetImage {
                address: target_address,
                len: target_image.len(),
                base: 0,
            },
            target_cycle,
        )?;
        self.write_images(source_image, target_image, 0, outcome)?;
        Ok(outcome)
    }

    pub(crate) fn preflight_process_image(
        &self,
        source_address: u32,
        source_image: &[u8],
        source_quality: DomainQuality,
        target_address: u32,
        target_image_len: usize,
        target_cycle: u64,
    ) -> Result<SlaveCopyOutcome, SlaveCopyError> {
        self.preflight_images(
            SlaveCopySourceImage {
                address: source_address,
                bytes: source_image,
                quality: source_quality,
            },
            SlaveCopyTargetImage {
                address: target_address,
                len: target_image_len,
                base: self.target_process_image_offset,
            },
            target_cycle,
        )
    }

    pub(crate) fn write_process_image(
        &self,
        source_image: &[u8],
        target_image: &mut [u8],
        outcome: SlaveCopyOutcome,
    ) -> Result<(), SlaveCopyError> {
        self.write_images(
            source_image,
            target_image,
            self.target_process_image_offset,
            outcome,
        )
    }

    fn preflight_images(
        &self,
        source: SlaveCopySourceImage<'_>,
        target: SlaveCopyTargetImage,
        target_cycle: u64,
    ) -> Result<SlaveCopyOutcome, SlaveCopyError> {
        if source.address != self.source_address || target.address != self.target_address {
            return Err(SlaveCopyError::DomainMismatch);
        }
        let target_end = target
            .base
            .checked_add(self.target_len)
            .ok_or(SlaveCopyError::ImageBounds)?;
        if source.bytes.len() < self.source_len || target_end > target.len {
            return Err(SlaveCopyError::ImageBounds);
        }
        if !self.target_due(target_cycle) {
            return Err(SlaveCopyError::TargetNotDue);
        }

        let age = target_cycle.saturating_sub(source.quality.last_valid_cycle);
        let status = if source.quality.valid
            && source.quality.complete
            && source.quality.expected_wkc == self.source_expected_wkc
            && source.quality.actual_wkc == self.source_expected_wkc
            && source.quality.input_age_cycles == 0
            && source.quality.last_valid_cycle != 0
            && source.quality.last_valid_cycle <= target_cycle
            && (source.quality.last_valid_cycle - 1) % u64::from(self.source_period_ticks)
                == u64::from(self.source_phase_ticks)
        {
            if age <= 1 {
                SlaveCopyStatus::Valid
            } else {
                SlaveCopyStatus::StaleSource
            }
        } else {
            SlaveCopyStatus::InvalidSource
        };
        Ok(SlaveCopyOutcome {
            status,
            source_last_valid_cycle: source.quality.last_valid_cycle,
            source_age_cycles: age,
            target_cycle,
        })
    }

    fn write_images(
        &self,
        source_image: &[u8],
        target_image: &mut [u8],
        target_base: usize,
        outcome: SlaveCopyOutcome,
    ) -> Result<(), SlaveCopyError> {
        let destination_start = target_base
            .checked_add(self.target_offset)
            .ok_or(SlaveCopyError::ImageBounds)?;
        let destination_end = destination_start
            .checked_add(self.len)
            .ok_or(SlaveCopyError::ImageBounds)?;
        let quality_offset = target_base
            .checked_add(self.quality_offset)
            .ok_or(SlaveCopyError::ImageBounds)?;
        if source_image.len() < self.source_offset.saturating_add(self.len)
            || destination_end > target_image.len()
            || quality_offset >= target_image.len()
        {
            return Err(SlaveCopyError::ImageBounds);
        }
        let destination = &mut target_image[destination_start..destination_end];
        if outcome.status == SlaveCopyStatus::Valid {
            destination
                .copy_from_slice(&source_image[self.source_offset..self.source_offset + self.len]);
        } else {
            destination.fill(self.invalid_fill);
        }
        target_image[quality_offset] = u8::from(outcome.status == SlaveCopyStatus::Valid);
        Ok(())
    }

    fn target_overlaps(&self, other: &Self) -> bool {
        self.target_domain_id == other.target_domain_id
            && (ranges_overlap(
                self.target_offset,
                self.target_offset + self.len,
                other.target_offset,
                other.target_offset + other.len,
            ) || ranges_overlap(
                self.target_offset,
                self.target_offset + self.len,
                other.quality_offset,
                other.quality_offset + 1,
            ) || ranges_overlap(
                self.quality_offset,
                self.quality_offset + 1,
                other.target_offset,
                other.target_offset + other.len,
            ) || self.quality_offset == other.quality_offset)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlaveCopyPlanSet<const PLANS: usize> {
    plans: [SlaveCopyPlan; PLANS],
    count: usize,
}

impl<const PLANS: usize> SlaveCopyPlanSet<PLANS> {
    pub const fn new() -> Self {
        Self {
            plans: [SlaveCopyPlan::EMPTY; PLANS],
            count: 0,
        }
    }

    pub const fn len(&self) -> usize {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn plans(&self) -> &[SlaveCopyPlan] {
        &self.plans[..self.count]
    }

    /// Select the registry's total WKC for receive owners that track every
    /// datagram, including LWR. The default matches input-only segments from
    /// [DomainRegistry::copy_domain_segments]. Each plan accepts one exact WKC.
    pub fn require_full_domain_wkc(&mut self) {
        for plan in &mut self.plans[..self.count] {
            plan.source_expected_wkc = plan.source_full_wkc;
        }
    }

    pub fn push(&mut self, plan: SlaveCopyPlan) -> Result<(), SlaveCopyPlanSetError> {
        if self.count == PLANS {
            return Err(SlaveCopyPlanSetError::CapacityExceeded);
        }
        if let Some(existing_index) = self.plans[..self.count]
            .iter()
            .position(|existing| existing.target_overlaps(&plan))
        {
            return Err(SlaveCopyPlanSetError::TargetOverlap { existing_index });
        }
        self.plans[self.count] = plan;
        self.count += 1;
        Ok(())
    }
}

impl<const PLANS: usize> Default for SlaveCopyPlanSet<PLANS> {
    fn default() -> Self {
        Self::new()
    }
}

fn covered_by_datagram<const DOMAINS: usize, const PDOS: usize, const DATAGRAMS: usize>(
    registry: &DomainRegistry<DOMAINS, PDOS, DATAGRAMS>,
    domain_id: u8,
    offset: usize,
    len: usize,
    input: bool,
) -> Result<bool, SlaveCopyError> {
    let info = registry
        .domain(domain_id)
        .map_err(SlaveCopyError::Registry)?;
    let start = info.config.process_image_offset + offset;
    let end = start + len;
    Ok(registry
        .datagrams(domain_id)
        .map_err(SlaveCopyError::Registry)?
        .iter()
        .any(|datagram| {
            let command_ok = if input {
                datagram.input && matches!(datagram.plan.command, Command::Lrd | Command::Lrw)
            } else {
                matches!(datagram.plan.command, Command::Lwr | Command::Lrw)
            };
            command_ok
                && datagram.plan.payload_offset <= start
                && end <= datagram.plan.payload_offset + datagram.plan.payload_len
        }))
}

const fn ranges_overlap(
    left_start: usize,
    left_end: usize,
    right_start: usize,
    right_end: usize,
) -> bool {
    left_start < right_end && right_start < left_end
}
