#![no_std]

//! Runtime attachment for product configurations emitted by `esop-cfggen`.
//!
//! The generated module is static data only. Activation rebuilds every
//! Domain, schedule, frame-plan and CiA 402 map through the owning runtime
//! crates, then returns the complete frozen result as one value.

mod mapping;

pub use esop_ethercat_core::wire::Command;
pub use esop_ethercat_core::{
    AlTransitionTimeouts, CanopenDataType, DcSyncPlan, DcSyncPlanEntry, DcSyncPlanError,
    DcSyncTiming, DcSyncTimingError, DomainConfig, DomainDatagramSpec, DomainInfo, DomainRegistry,
    DomainRegistryError, ETG1020_DEFAULT_TRANSITION_TIMEOUTS_V1, EscWatchdogConfig,
    EscWatchdogConfigError, ExpectedSlave, FmmuConfig, FramePlanSet, FramePlanSetError,
    MAX_SII_FMMU_USAGES, MailboxConfig, MailboxConfigError, MailboxDirection,
    MailboxMappedStatusBit, MailboxMappedStatusError, MailboxReceiveSyncManager,
    MailboxReceiveSyncManagerError, MailboxStatusBit, MappingTable, OpOnlyProfileError,
    OpOnlySyncManagerProfile, PdoConfigBatch, PdoConfigBatchError, PdoConfigBatchPhase,
    PdoConfigBatchPlan, PdoConfigBatchPlanError, PdoConfigBatchStatus, PdoConfigJob, PdoConfigPlan,
    PdoConfigPlanError, PdoDirection, PdoEntry, PdoEntrySpec, PdoRegistrationRequest, PdoSdoWrite,
    ReconfigureSlavePlan, ScheduleTable, SdoAccessPolicy, SdoInformationExpectation,
    SdoInformationPolicy, SdoInformationRequiredAccess, SiiConfigurationSignature,
    SiiConfigurationSignatureBuilder, SiiConfigurationSignatureError, SiiDcMode,
    SiiDcModeExpectation, SiiFmmuUsage, SlaveCopyError, SlaveCopyPlan, SlaveCopyPlanSet,
    SlaveCopyPlanSetError, SlaveIdentity, SlaveRecord, StartupConfig, StartupController,
    StartupDcRequirement, StartupError, StartupSlaveProfile, WatchdogPlan, WatchdogPlanEntry,
    WatchdogPlanError,
};
pub use esop_lifecycle_guard::procbuf::{Cia402AxisCommandPolicy, Cia402AxisCommandPolicyError};
pub use esop_procbuf::{
    HeaderError as ProcBufHeaderError, ProcBuf, ProcBufDimensions, ProcBufLayoutDescriptor,
    ProcBufLayoutError, describe_layout,
};
pub use esop_profile_cia402::{Cia402PdoError, Cia402PdoMap, OperatingMode};

pub const PRODUCT_RUNTIME_SCHEMA: &str = "esop.product-runtime.v2";
pub const CONFIG_SHA256_BYTES: usize = 32;
pub const MAX_PRODUCT_AXIS_PDOS: usize = 32;
pub const MAX_PRODUCT_PDO_ENTRIES_PER_DOMAIN: usize = 512;
pub const MAX_PRODUCT_SLAVE_COPIES: usize = 32;
pub const MAX_PRODUCT_MAILBOX_STATUS_MAPPINGS: usize = 32;
pub const MAX_PRODUCT_SDO_INFORMATION_ENTRIES: usize = 256;
const MAX_PRODUCT_SYNC_MANAGERS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductMetadata {
    pub schema_version: &'static str,
    pub product_name: &'static str,
    pub config_sha256: [u8; CONFIG_SHA256_BYTES],
    pub robot_id: u64,
    pub policy_version: u32,
    pub base_period_ns: u64,
    pub deadline_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductSlaveKind {
    Cia402Drive,
    EthercatIo,
}

/// Protocol support is independent of whether the slave exposes process data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductMailboxCapability {
    None,
    MailboxOnly,
    Coe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductPdoConfiguration {
    Fixed,
    Assignment,
    Configurable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductSlaveConfig {
    pub name: &'static str,
    pub position: u16,
    pub station_address: u16,
    pub domain_id: u8,
    pub kind: ProductSlaveKind,
    pub identity: SlaveIdentity,
    pub dc_required: bool,
    pub dc_reference_clock: bool,
    pub sii_dc_mode: Option<SiiDcModeExpectation>,
    pub dc_sync_timing: Option<DcSyncTiming>,
    pub watchdog: Option<EscWatchdogConfig>,
    pub transition_timeouts: AlTransitionTimeouts,
    pub requesting_id_supported: bool,
    pub requesting_id: Option<u16>,
    pub coe_complete_access_supported: bool,
    pub coe_complete_access_enabled: bool,
    pub coe_sdo_information_supported: bool,
    pub coe_sdo_information_enabled: bool,
    pub sdo_information_expectations: &'static [SdoInformationExpectation],
    pub mailbox_capability: ProductMailboxCapability,
    pub pdo_configuration: ProductPdoConfiguration,
    pub pdo_upload_supported: bool,
    /// Inactive when `mailbox_capability` is None; must be the canonical empty value.
    pub mailbox_config: MailboxConfig,
    pub mailbox_send_sync_manager: u8,
    pub mailbox_send_control_byte: u8,
    pub mailbox_receive_sync_manager: MailboxReceiveSyncManager,
    pub mapped_mailbox_status: Option<MailboxMappedStatusBit>,
    pub op_only_outputs: OpOnlySyncManagerProfile,
    pub sii_sync_manager_count: u8,
    pub sii_enabled_sync_managers: u16,
    pub sii_fmmu_count: u8,
    pub sii_fmmu_usages: [SiiFmmuUsage; MAX_SII_FMMU_USAGES],
}

impl ProductSlaveConfig {
    pub const fn mailbox(&self) -> Option<MailboxConfig> {
        match self.mailbox_capability {
            ProductMailboxCapability::None => None,
            ProductMailboxCapability::MailboxOnly | ProductMailboxCapability::Coe => {
                Some(self.mailbox_config)
            }
        }
    }

    pub const fn coe_mailbox(&self) -> Option<MailboxConfig> {
        match self.mailbox_capability {
            ProductMailboxCapability::Coe => Some(self.mailbox_config),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductRequestingIdError {
    EnabledWithoutSupport { position: u16 },
}

fn validate_requesting_id(slave: ProductSlaveConfig) -> Result<(), ProductRequestingIdError> {
    if slave.requesting_id.is_some() && !slave.requesting_id_supported {
        return Err(ProductRequestingIdError::EnabledWithoutSupport {
            position: slave.position,
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductSdoAccessPolicyError {
    UnknownSlave { position: u16 },
    CoeUnavailable { position: u16 },
    CompleteAccessEnabledWithoutSupport { position: u16 },
}

fn validated_sdo_access_policy(
    slave: ProductSlaveConfig,
) -> Result<SdoAccessPolicy, ProductSdoAccessPolicyError> {
    if slave.coe_complete_access_enabled && !slave.coe_complete_access_supported {
        return Err(
            ProductSdoAccessPolicyError::CompleteAccessEnabledWithoutSupport {
                position: slave.position,
            },
        );
    }
    Ok(SdoAccessPolicy::new(slave.coe_complete_access_enabled))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductSdoInformationPlan {
    pub policy: SdoInformationPolicy,
    pub expectations: &'static [SdoInformationExpectation],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductSdoInformationError {
    UnknownSlave {
        position: u16,
    },
    EnabledWithoutSupport {
        position: u16,
    },
    DisabledPlanNotEmpty {
        position: u16,
    },
    EnabledPlanEmpty {
        position: u16,
    },
    CapacityExceeded {
        position: u16,
        count: usize,
    },
    WrongOwner {
        position: u16,
        entry: usize,
        actual: u16,
    },
    InvalidExpectation {
        position: u16,
        entry: usize,
    },
    DuplicateOrUnorderedExpectation {
        position: u16,
        entry: usize,
    },
}

fn validated_sdo_information_plan(
    slave: ProductSlaveConfig,
) -> Result<ProductSdoInformationPlan, ProductSdoInformationError> {
    if slave.coe_sdo_information_enabled && !slave.coe_sdo_information_supported {
        return Err(ProductSdoInformationError::EnabledWithoutSupport {
            position: slave.position,
        });
    }
    let expectations = slave.sdo_information_expectations;
    if expectations.len() > MAX_PRODUCT_SDO_INFORMATION_ENTRIES {
        return Err(ProductSdoInformationError::CapacityExceeded {
            position: slave.position,
            count: expectations.len(),
        });
    }
    if !slave.coe_sdo_information_enabled {
        if !expectations.is_empty() {
            return Err(ProductSdoInformationError::DisabledPlanNotEmpty {
                position: slave.position,
            });
        }
        return Ok(ProductSdoInformationPlan {
            policy: SdoInformationPolicy::new(false),
            expectations,
        });
    }
    if expectations.is_empty() {
        return Err(ProductSdoInformationError::EnabledPlanEmpty {
            position: slave.position,
        });
    }
    for (entry, expectation) in expectations.iter().copied().enumerate() {
        if expectation.slave_position != slave.position {
            return Err(ProductSdoInformationError::WrongOwner {
                position: slave.position,
                entry,
                actual: expectation.slave_position,
            });
        }
        if expectation.index == 0
            || expectation.bit_length == 0
            || !expectation.required_access.valid()
        {
            return Err(ProductSdoInformationError::InvalidExpectation {
                position: slave.position,
                entry,
            });
        }
        if entry > 0 {
            let previous = expectations[entry - 1];
            if (expectation.index, expectation.subindex) <= (previous.index, previous.subindex) {
                return Err(
                    ProductSdoInformationError::DuplicateOrUnorderedExpectation {
                        position: slave.position,
                        entry,
                    },
                );
            }
        }
    }
    Ok(ProductSdoInformationPlan {
        policy: SdoInformationPolicy::new(true),
        expectations,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductMappedMailboxStatusBinding {
    pub slave_position: u16,
    pub status: MailboxMappedStatusBit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductMailboxStatusMappingError {
    InvalidFmmuCount(u8),
    DeclarationCount(u8),
    Missing,
    Unexpected,
    UnknownDomain(u8),
    DomainMismatch {
        expected: u8,
        actual: u8,
    },
    BitOffsetMismatch {
        expected: u32,
        actual: u32,
    },
    MaximumAgeMismatch {
        expected: u32,
        actual: u32,
    },
    FmmuIndexMismatch {
        expected: u8,
        actual: u8,
    },
    StatusBitMismatch {
        expected: Option<MailboxStatusBit>,
        actual: Option<MailboxStatusBit>,
    },
    Descriptor(MailboxMappedStatusError),
    InputOutOfBounds,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductMailboxPolicyError {
    CapabilityMismatch,
    ReceiveSyncManager(MailboxReceiveSyncManagerError),
    InvalidFmmuCount(u8),
    InvalidSyncManagerCount(u8),
    DuplicateMailboxSyncManager(u8),
    SendSyncManagerNotDeclared {
        index: u8,
        count: u8,
    },
    SendSyncManagerDisabled(u8),
    ReceiveSyncManagerNotDeclared {
        index: u8,
        count: u8,
    },
    ReceiveSyncManagerDisabled(u8),
    SyncManagerBindingMismatch {
        direction: MailboxDirection,
        expected: u8,
        actual: u8,
    },
    StatusBitMismatch {
        expected: Option<MailboxStatusBit>,
        actual: Option<MailboxStatusBit>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductStartupError {
    RequestingId(ProductRequestingIdError),
    DcReferenceRequiresRequired {
        position: u16,
    },
    MultipleDcReferenceClocks {
        first_position: u16,
        second_position: u16,
    },
    DcModeRequired {
        position: u16,
    },
    UnexpectedDcMode {
        position: u16,
    },
    DcSyncTimingRequired {
        position: u16,
    },
    UnexpectedDcSyncTiming {
        position: u16,
    },
    InvalidDcSyncTiming {
        position: u16,
        error: DcSyncTimingError,
    },
    DcSyncTimingMismatch {
        position: u16,
    },
    DcSyncReferenceRequired,
    DcSyncPlan(DcSyncPlanError),
    InvalidWatchdogConfig {
        position: u16,
        error: EscWatchdogConfigError,
    },
    WatchdogPlan(WatchdogPlanError),
    InvalidTransitionTimeoutProfile {
        position: u16,
    },
    InvalidMailboxConfig {
        position: u16,
        error: MailboxConfigError,
    },
    MailboxPolicy {
        position: u16,
        error: ProductMailboxPolicyError,
    },
    OpOnlyProfile {
        position: u16,
        error: OpOnlyProfileError,
    },
    OpOnlyOutputMissingRxPdo {
        position: u16,
        sync_manager: u8,
    },
    OpOnlyOutputHasTxPdo {
        position: u16,
        sync_manager: u8,
    },
    NonContiguousPdoGroup {
        position: u16,
        direction: PdoDirection,
        assignment_index: u16,
        sync_manager: u8,
    },
    EmptyPdoMapping {
        position: u16,
    },
    InvalidFmmuCount {
        position: u16,
        count: u8,
    },
    FmmuUsageMismatch {
        position: u16,
        index: u8,
        expected: SiiFmmuUsage,
        actual: Option<SiiFmmuUsage>,
    },
    SiiConfiguration {
        position: u16,
        error: SiiConfigurationSignatureError,
    },
    Startup(StartupError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductDomainConfig {
    pub name: &'static str,
    pub config: DomainConfig,
    pub expected_pdo_count: usize,
    pub expected_datagram_count: usize,
    pub expected_wkc: u16,
    pub input_expected_wkc: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductPdoConfig {
    pub domain_id: u8,
    pub assignment_index: u16,
    pub sync_manager: u8,
    /// ESI Fixed metadata overrides a slave's configurable mapping capability.
    pub fixed: bool,
    pub bit_offset: usize,
    pub request: PdoRegistrationRequest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductSlaveCopyConfig {
    pub name: &'static str,
    pub source_pdo_index: usize,
    pub target_pdo_index: usize,
    pub target_quality_pdo_index: usize,
    pub invalid_fill: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductMailboxBinding {
    slave_position: u16,
    mailbox_config: MailboxConfig,
}

impl ProductMailboxBinding {
    pub const fn new(slave_position: u16, mailbox_config: MailboxConfig) -> Self {
        Self {
            slave_position,
            mailbox_config,
        }
    }

    pub const fn slave_position(&self) -> u16 {
        self.slave_position
    }

    pub const fn mailbox_config(&self) -> MailboxConfig {
        self.mailbox_config
    }
}

pub struct ProductPdoStartupPlan<const OPS: usize> {
    station_address: u16,
    plan: PdoConfigPlan<OPS>,
}

impl<const OPS: usize> ProductPdoStartupPlan<OPS> {
    pub const fn station_address(&self) -> u16 {
        self.station_address
    }

    pub const fn plan(&self) -> &PdoConfigPlan<OPS> {
        &self.plan
    }

    pub fn into_plan(self) -> PdoConfigPlan<OPS> {
        self.plan
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductPdoPlanError {
    MailboxPolicy(ProductMailboxPolicyError),
    UnknownSlave {
        position: u16,
    },
    PdoDomainMismatch {
        pdo_index: usize,
    },
    InvalidSyncManager {
        pdo_index: usize,
        sync_manager: u8,
    },
    MappingSyncManagerMismatch {
        mapping_index: u16,
        expected: u8,
        actual: u8,
    },
    MappingDirectionMismatch {
        mapping_index: u16,
        expected: PdoDirection,
        actual: PdoDirection,
    },
    MappingFixedMismatch {
        mapping_index: u16,
    },
    PdoCapacityExceeded {
        position: u16,
    },
    Plan(PdoConfigPlanError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductMappingError {
    UnknownSlave(u16),
    UnverifiedSii(u16),
    IdentityMismatch(u16),
    UnknownDomain(u8),
    InvalidPdoLayout(u16),
    SyncManagerTooSmall(u8),
    MailboxMismatch(u8),
    Mapping(esop_ethercat_core::MappingError),
    Startup(ProductStartupError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductReconfigurePlanError {
    UnknownSlave {
        position: u16,
    },
    IdentityMismatch {
        position: u16,
    },
    OpOnlyProfileMismatch {
        position: u16,
    },
    Mailbox {
        position: u16,
        error: MailboxConfigError,
    },
    Pdo(ProductPdoPlanError),
    Startup(ProductStartupError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductPdoBatchError {
    InvalidMailboxConfig {
        position: u16,
        error: MailboxConfigError,
    },
    MailboxPolicy {
        position: u16,
        error: ProductMailboxPolicyError,
    },
    MissingMailboxBinding {
        position: u16,
    },
    DuplicateMailboxBinding {
        position: u16,
    },
    UnknownMailboxBinding {
        position: u16,
    },
    SlavePlan {
        position: u16,
        error: ProductPdoPlanError,
    },
    Batch(PdoConfigBatchPlanError),
}

#[derive(Clone, Copy)]
struct ProductPdoMappingGroup {
    mapping_index: u16,
    sync_manager: u8,
    direction: PdoDirection,
    fixed: bool,
}

impl ProductPdoMappingGroup {
    const EMPTY: Self = Self {
        mapping_index: 0,
        sync_manager: 0,
        direction: PdoDirection::Rx,
        fixed: false,
    };
}

fn validate_generated_mailbox_policy(
    slave: ProductSlaveConfig,
) -> Result<(), ProductMailboxPolicyError> {
    if slave.mailbox_capability != ProductMailboxCapability::Coe
        && (slave.coe_complete_access_supported
            || slave.coe_complete_access_enabled
            || slave.coe_sdo_information_supported
            || slave.coe_sdo_information_enabled
            || !slave.sdo_information_expectations.is_empty()
            || slave.pdo_configuration != ProductPdoConfiguration::Fixed
            || slave.pdo_upload_supported)
    {
        return Err(ProductMailboxPolicyError::CapabilityMismatch);
    }
    if slave.mailbox_capability == ProductMailboxCapability::None {
        if slave.mailbox_config != MailboxConfig::new(0, 0, 0, 0)
            || slave.mailbox_send_sync_manager != 0
            || slave.mailbox_send_control_byte != 0
            || slave.mailbox_receive_sync_manager != MailboxReceiveSyncManager::new(0, 0, 0, 0)
            || slave.mapped_mailbox_status.is_some()
            || slave
                .sii_fmmu_usages
                .contains(&SiiFmmuUsage::SyncManagerStatus)
        {
            return Err(ProductMailboxPolicyError::CapabilityMismatch);
        }
        return Ok(());
    }
    slave
        .mailbox_receive_sync_manager
        .validate_for(slave.mailbox_config)
        .map_err(ProductMailboxPolicyError::ReceiveSyncManager)?;

    let fmmu_count = usize::from(slave.sii_fmmu_count);
    if fmmu_count > MAX_SII_FMMU_USAGES {
        return Err(ProductMailboxPolicyError::InvalidFmmuCount(
            slave.sii_fmmu_count,
        ));
    }
    let sync_manager_count = usize::from(slave.sii_sync_manager_count);
    if sync_manager_count > MAX_PRODUCT_SYNC_MANAGERS {
        return Err(ProductMailboxPolicyError::InvalidSyncManagerCount(
            slave.sii_sync_manager_count,
        ));
    }
    let send_index = slave.mailbox_send_sync_manager;
    let receive_index = slave.mailbox_receive_sync_manager.index;
    if send_index == receive_index {
        return Err(ProductMailboxPolicyError::DuplicateMailboxSyncManager(
            send_index,
        ));
    }
    if send_index >= slave.sii_sync_manager_count {
        return Err(ProductMailboxPolicyError::SendSyncManagerNotDeclared {
            index: send_index,
            count: slave.sii_sync_manager_count,
        });
    }
    if slave.sii_enabled_sync_managers & (1u16 << send_index) == 0 {
        return Err(ProductMailboxPolicyError::SendSyncManagerDisabled(
            send_index,
        ));
    }
    if receive_index >= slave.sii_sync_manager_count {
        return Err(ProductMailboxPolicyError::ReceiveSyncManagerNotDeclared {
            index: receive_index,
            count: slave.sii_sync_manager_count,
        });
    }
    if slave.sii_enabled_sync_managers & (1u16 << receive_index) == 0 {
        return Err(ProductMailboxPolicyError::ReceiveSyncManagerDisabled(
            receive_index,
        ));
    }
    validate_mailbox_transport_binding(slave)?;

    let status_declared =
        slave.sii_fmmu_usages[..fmmu_count].contains(&SiiFmmuUsage::SyncManagerStatus);
    let expected = status_declared.then(|| slave.mailbox_receive_sync_manager.status_bit());
    let actual = slave.mailbox_config.status_bit;
    if actual != expected {
        return Err(ProductMailboxPolicyError::StatusBitMismatch { expected, actual });
    }
    Ok(())
}

fn validate_mailbox_transport_binding(
    slave: ProductSlaveConfig,
) -> Result<(), ProductMailboxPolicyError> {
    if slave.mailbox().is_none() {
        return Ok(());
    }
    for (direction, expected, actual) in [
        (
            MailboxDirection::Send,
            slave.mailbox_send_sync_manager,
            slave.mailbox_config.send_sync_manager,
        ),
        (
            MailboxDirection::Receive,
            slave.mailbox_receive_sync_manager.index,
            slave.mailbox_config.receive_sync_manager,
        ),
    ] {
        if expected != actual {
            return Err(ProductMailboxPolicyError::SyncManagerBindingMismatch {
                direction,
                expected,
                actual,
            });
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProductDatagramConfig {
    pub domain_id: u8,
    pub spec: DomainDatagramSpec,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProductAxisConfig {
    pub name: &'static str,
    pub index: usize,
    pub slave_position: u16,
    pub mode: OperatingMode,
    pub policy: Cia402AxisCommandPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticProductConfig<'a, const SLAVES: usize, const DOMAINS: usize, const AXES: usize> {
    pub metadata: ProductMetadata,
    pub procbuf_layout: ProcBufLayoutDescriptor,
    pub slaves: [ProductSlaveConfig; SLAVES],
    pub domains: [ProductDomainConfig; DOMAINS],
    pub pdos: &'a [ProductPdoConfig],
    pub datagrams: &'a [ProductDatagramConfig],
    pub slave_copies: &'a [ProductSlaveCopyConfig],
    pub axes: [ProductAxisConfig; AXES],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProductActivationError {
    SchemaMismatch,
    ConfigHashMismatch,
    EmptyProductName,
    InvalidRobotId,
    InvalidPolicyVersion,
    InvalidCycleTiming,
    RequestingId(ProductRequestingIdError),
    ProcBufDimensionsMismatch,
    ProcBufLayout(ProcBufLayoutError),
    ProcBufLayoutMismatch,
    ProcBufHeader(ProcBufHeaderError),
    SlaveCountMismatch {
        expected: usize,
        actual: usize,
    },
    DuplicateConfiguredSlavePosition {
        position: u16,
    },
    DuplicateObservedSlavePosition {
        position: u16,
    },
    MissingSlave {
        position: u16,
    },
    SlaveOffline {
        position: u16,
    },
    SlaveNotConfigured {
        position: u16,
    },
    SlaveStationAddressMismatch {
        position: u16,
    },
    SlaveIdentityMismatch {
        position: u16,
    },
    Registry(DomainRegistryError),
    PdoUnknownSlave {
        pdo_index: usize,
    },
    PdoDomainMismatch {
        pdo_index: usize,
    },
    DomainEvidenceMismatch {
        domain_id: u8,
    },
    MailboxStatusMapping {
        position: u16,
        error: ProductMailboxStatusMappingError,
    },
    MailboxPolicy {
        position: u16,
        error: ProductMailboxPolicyError,
    },
    MailboxStatusDomainMismatch {
        domain_id: u8,
    },
    MailboxStatusCapacityExceeded,
    SdoAccessPolicy(ProductSdoAccessPolicyError),
    SdoInformation(ProductSdoInformationError),
    SlaveCopyPdoIndexOutOfRange {
        copy_index: usize,
        pdo_index: usize,
    },
    SlaveCopy {
        copy_index: usize,
        error: SlaveCopyError,
    },
    SlaveCopySet {
        copy_index: usize,
        error: SlaveCopyPlanSetError,
    },
    AxisIndexOutOfRange {
        axis: usize,
        index: usize,
    },
    DuplicateAxisIndex {
        index: usize,
    },
    AxisUnknownSlave {
        axis: usize,
    },
    AxisRequiresDrive {
        axis: usize,
    },
    DuplicateAxisDrive {
        axis: usize,
        slave_position: u16,
    },
    AxisPolicy {
        axis: usize,
        error: Cia402AxisCommandPolicyError,
    },
    AxisPdoCapacity {
        axis: usize,
    },
    AxisPdo {
        axis: usize,
        error: Cia402PdoError,
    },
}

pub struct ActivatedProduct<
    const DOMAINS: usize,
    const PDOS: usize,
    const DATAGRAMS: usize,
    const SLOTS: usize,
    const FRAMES: usize,
    const PLAN: usize,
    const AXES: usize,
> {
    metadata: ProductMetadata,
    registry: DomainRegistry<DOMAINS, PDOS, DATAGRAMS>,
    schedule: ScheduleTable<DOMAINS, SLOTS>,
    frame_plans: [FramePlanSet<FRAMES, PLAN>; DOMAINS],
    slave_copy_plans: SlaveCopyPlanSet<MAX_PRODUCT_SLAVE_COPIES>,
    axis_modes: [OperatingMode; AXES],
    axis_policies: [Cia402AxisCommandPolicy; AXES],
    axis_pdo_maps: [Cia402PdoMap; AXES],
    mapped_mailbox_status:
        [Option<ProductMappedMailboxStatusBinding>; MAX_PRODUCT_MAILBOX_STATUS_MAPPINGS],
    mapped_mailbox_status_count: usize,
}

impl<
    const DOMAINS: usize,
    const PDOS: usize,
    const DATAGRAMS: usize,
    const SLOTS: usize,
    const FRAMES: usize,
    const PLAN: usize,
    const AXES: usize,
> ActivatedProduct<DOMAINS, PDOS, DATAGRAMS, SLOTS, FRAMES, PLAN, AXES>
{
    pub const fn metadata(&self) -> ProductMetadata {
        self.metadata
    }

    pub const fn registry(&self) -> &DomainRegistry<DOMAINS, PDOS, DATAGRAMS> {
        &self.registry
    }

    pub const fn schedule(&self) -> &ScheduleTable<DOMAINS, SLOTS> {
        &self.schedule
    }

    pub const fn frame_plans(&self) -> &[FramePlanSet<FRAMES, PLAN>; DOMAINS] {
        &self.frame_plans
    }

    pub const fn slave_copy_plans(&self) -> &SlaveCopyPlanSet<MAX_PRODUCT_SLAVE_COPIES> {
        &self.slave_copy_plans
    }

    /// Bind copies to Domains whose receive quality includes both input and
    /// output datagrams. Input-only consumers keep the original activation.
    #[must_use]
    pub fn with_full_domain_copy_wkc(mut self) -> Self {
        self.slave_copy_plans.require_full_domain_wkc();
        self
    }

    pub const fn axis_modes(&self) -> &[OperatingMode; AXES] {
        &self.axis_modes
    }

    pub const fn axis_policies(&self) -> &[Cia402AxisCommandPolicy; AXES] {
        &self.axis_policies
    }

    pub const fn axis_pdo_maps(&self) -> &[Cia402PdoMap; AXES] {
        &self.axis_pdo_maps
    }

    pub fn mapped_mailbox_status(&self, slave_position: u16) -> Option<MailboxMappedStatusBit> {
        self.mapped_mailbox_status[..self.mapped_mailbox_status_count]
            .iter()
            .flatten()
            .find(|binding| binding.slave_position == slave_position)
            .map(|binding| binding.status)
    }

    pub const fn mapped_mailbox_status_count(&self) -> usize {
        self.mapped_mailbox_status_count
    }
}

const EMPTY_AXIS_POLICY: Cia402AxisCommandPolicy = Cia402AxisCommandPolicy {
    position_units_per_radian: 0.0,
    velocity_units_per_radian_per_second: 0.0,
    torque_units_per_newton_metre: 0.0,
    position_offset: 0,
    min_position_radians: 0.0,
    max_position_radians: 0.0,
    max_velocity_radians_per_second: 0.0,
    max_torque_newton_metres: 0.0,
    max_position_step_radians: 0.0,
};

type ActivatedAxes<const AXES: usize> = (
    [OperatingMode; AXES],
    [Cia402AxisCommandPolicy; AXES],
    [Cia402PdoMap; AXES],
);

type ActivatedMailboxStatus = (
    [Option<ProductMappedMailboxStatusBinding>; MAX_PRODUCT_MAILBOX_STATUS_MAPPINGS],
    usize,
);

fn sync_manager_status_fmmu_index(
    slave: ProductSlaveConfig,
) -> Result<Option<u8>, ProductMailboxStatusMappingError> {
    let fmmu_count = usize::from(slave.sii_fmmu_count);
    if fmmu_count > MAX_SII_FMMU_USAGES {
        return Err(ProductMailboxStatusMappingError::InvalidFmmuCount(
            slave.sii_fmmu_count,
        ));
    }
    let mut indexes = slave.sii_fmmu_usages[..fmmu_count]
        .iter()
        .enumerate()
        .filter_map(|(index, usage)| (*usage == SiiFmmuUsage::SyncManagerStatus).then_some(index));
    let Some(index) = indexes.next() else {
        return Ok(None);
    };
    if indexes.next().is_some() {
        return Err(ProductMailboxStatusMappingError::DeclarationCount(2));
    }
    Ok(Some(index as u8))
}

impl<'a, const SLAVES: usize, const DOMAINS: usize, const AXES: usize>
    StaticProductConfig<'a, SLAVES, DOMAINS, AXES>
{
    pub fn sdo_access_policy(
        &self,
        slave_position: u16,
    ) -> Result<SdoAccessPolicy, ProductSdoAccessPolicyError> {
        let slave = self
            .slaves
            .iter()
            .copied()
            .find(|slave| slave.position == slave_position)
            .ok_or(ProductSdoAccessPolicyError::UnknownSlave {
                position: slave_position,
            })?;
        if slave.coe_mailbox().is_none() {
            return Err(ProductSdoAccessPolicyError::CoeUnavailable {
                position: slave_position,
            });
        }
        validated_sdo_access_policy(slave)
    }

    pub fn sdo_information_plan(
        &self,
        slave_position: u16,
    ) -> Result<ProductSdoInformationPlan, ProductSdoInformationError> {
        let slave = self
            .slaves
            .iter()
            .copied()
            .find(|slave| slave.position == slave_position)
            .ok_or(ProductSdoInformationError::UnknownSlave {
                position: slave_position,
            })?;
        validated_sdo_information_plan(slave)
    }

    pub fn watchdog_plan(&self) -> Result<WatchdogPlan<SLAVES>, ProductStartupError> {
        let mut plan = WatchdogPlan::new();
        for slave in self.slaves.iter().copied() {
            let Some(config) = slave.watchdog else {
                continue;
            };
            config
                .validate()
                .map_err(|error| ProductStartupError::InvalidWatchdogConfig {
                    position: slave.position,
                    error,
                })?;
            plan.push(WatchdogPlanEntry {
                position: slave.position,
                station_address: slave.station_address,
                config,
            })
            .map_err(ProductStartupError::WatchdogPlan)?;
        }
        Ok(plan)
    }

    pub fn dc_sync_plan(&self) -> Result<DcSyncPlan<SLAVES>, ProductStartupError> {
        let mut reference_position = None;
        for slave in self.slaves.iter().copied() {
            if slave.dc_reference_clock && !slave.dc_required {
                return Err(ProductStartupError::DcReferenceRequiresRequired {
                    position: slave.position,
                });
            }
            if slave.dc_reference_clock {
                if let Some(first_position) = reference_position {
                    return Err(ProductStartupError::MultipleDcReferenceClocks {
                        first_position,
                        second_position: slave.position,
                    });
                }
                reference_position = Some(slave.position);
            }
        }

        let mut plan = DcSyncPlan::new(reference_position);
        for slave in self.slaves.iter().copied() {
            let (expected_mode, generated_timing) =
                match (slave.dc_required, slave.sii_dc_mode, slave.dc_sync_timing) {
                    (true, None, _) => {
                        return Err(ProductStartupError::DcModeRequired {
                            position: slave.position,
                        });
                    }
                    (true, Some(_), None) => {
                        return Err(ProductStartupError::DcSyncTimingRequired {
                            position: slave.position,
                        });
                    }
                    (true, Some(mode), Some(timing)) => (mode, timing),
                    (false, Some(_), _) => {
                        return Err(ProductStartupError::UnexpectedDcMode {
                            position: slave.position,
                        });
                    }
                    (false, None, Some(_)) => {
                        return Err(ProductStartupError::UnexpectedDcSyncTiming {
                            position: slave.position,
                        });
                    }
                    (false, None, None) => continue,
                };
            let resolved = DcSyncTiming::resolve(self.metadata.base_period_ns, expected_mode.mode)
                .map_err(|error| ProductStartupError::InvalidDcSyncTiming {
                    position: slave.position,
                    error,
                })?;
            if resolved != generated_timing {
                return Err(ProductStartupError::DcSyncTimingMismatch {
                    position: slave.position,
                });
            }
            plan.push(DcSyncPlanEntry {
                position: slave.position,
                station_address: slave.station_address,
                timing: resolved,
            })
            .map_err(ProductStartupError::DcSyncPlan)?;
        }
        if !plan.is_empty() && plan.reference_position().is_none() {
            return Err(ProductStartupError::DcSyncReferenceRequired);
        }
        Ok(plan)
    }

    pub fn startup_profiles(&self) -> Result<[StartupSlaveProfile; SLAVES], ProductStartupError> {
        let _ = self.watchdog_plan()?;
        let _ = self.dc_sync_plan()?;
        let mut reference_position = None;
        for slave in self.slaves.iter().copied() {
            validate_requesting_id(slave).map_err(ProductStartupError::RequestingId)?;
            match (slave.dc_required, slave.sii_dc_mode.is_some()) {
                (true, false) => {
                    return Err(ProductStartupError::DcModeRequired {
                        position: slave.position,
                    });
                }
                (false, true) => {
                    return Err(ProductStartupError::UnexpectedDcMode {
                        position: slave.position,
                    });
                }
                _ => {}
            }
            if slave.dc_reference_clock && !slave.dc_required {
                return Err(ProductStartupError::DcReferenceRequiresRequired {
                    position: slave.position,
                });
            }
            if slave.dc_reference_clock {
                if let Some(first_position) = reference_position {
                    return Err(ProductStartupError::MultipleDcReferenceClocks {
                        first_position,
                        second_position: slave.position,
                    });
                }
                reference_position = Some(slave.position);
            }
        }

        let mut profiles = [StartupSlaveProfile::EMPTY; SLAVES];
        for (index, slave) in self.slaves.iter().copied().enumerate() {
            if !slave.transition_timeouts.is_valid() {
                return Err(ProductStartupError::InvalidTransitionTimeoutProfile {
                    position: slave.position,
                });
            }
            if let Err(error) = slave.op_only_outputs.validate() {
                return Err(ProductStartupError::OpOnlyProfile {
                    position: slave.position,
                    error,
                });
            }
            if let Some(config) = slave.mailbox()
                && let Err(error) = config.validate()
            {
                return Err(ProductStartupError::InvalidMailboxConfig {
                    position: slave.position,
                    error,
                });
            }
            for sync_manager in 0..MAX_PRODUCT_SYNC_MANAGERS as u8 {
                if !slave.op_only_outputs.contains(sync_manager) {
                    continue;
                }
                let mut has_rx = false;
                let mut has_tx = false;
                for pdo in self.pdos.iter().filter(|pdo| {
                    pdo.request.slave_position == slave.position && pdo.sync_manager == sync_manager
                }) {
                    match pdo.request.direction {
                        PdoDirection::Rx => has_rx = true,
                        PdoDirection::Tx => has_tx = true,
                    }
                }
                if !has_rx {
                    return Err(ProductStartupError::OpOnlyOutputMissingRxPdo {
                        position: slave.position,
                        sync_manager,
                    });
                }
                if has_tx {
                    return Err(ProductStartupError::OpOnlyOutputHasTxPdo {
                        position: slave.position,
                        sync_manager,
                    });
                }
            }
            let expected_sii = self.sii_configuration_signature(slave)?;
            validate_generated_mailbox_policy(slave).map_err(|error| {
                ProductStartupError::MailboxPolicy {
                    position: slave.position,
                    error,
                }
            })?;
            let dc_requirement = if slave.dc_reference_clock {
                StartupDcRequirement::ReferenceClock
            } else if slave.dc_required {
                StartupDcRequirement::SystemTime
            } else {
                StartupDcRequirement::None
            };
            let mut profile = StartupSlaveProfile::new(slave.position)
                .with_dc_requirement(dc_requirement)
                .with_transition_timeouts(slave.transition_timeouts)
                .with_op_only_outputs(slave.op_only_outputs)
                .with_expected_sii(expected_sii);
            if let Some(config) = slave.mailbox() {
                profile = if slave.mailbox_capability == ProductMailboxCapability::Coe {
                    profile.with_expected_mailbox(config)
                } else {
                    profile.with_non_coe_mailbox(config)
                }
                .with_expected_mailbox_receive_sync_manager(slave.mailbox_receive_sync_manager);
            } else {
                profile = profile.with_no_mailbox();
            }
            if let Some(requesting_id) = slave.requesting_id {
                profile = profile.with_expected_requesting_id(requesting_id);
            }
            if let Some(expected_dc_mode) = slave.sii_dc_mode {
                profile = profile.with_expected_dc_mode(expected_dc_mode);
            }
            profiles[index] = profile;
        }
        Ok(profiles)
    }

    fn sii_configuration_signature(
        &self,
        slave: ProductSlaveConfig,
    ) -> Result<SiiConfigurationSignature, ProductStartupError> {
        let mut builder = SiiConfigurationSignatureBuilder::new(
            slave.sii_sync_manager_count,
            slave.sii_enabled_sync_managers,
            slave.op_only_outputs.mask(),
        )
        .map_err(|error| ProductStartupError::SiiConfiguration {
            position: slave.position,
            error,
        })?;

        let fmmu_count = usize::from(slave.sii_fmmu_count);
        if fmmu_count > MAX_SII_FMMU_USAGES {
            return Err(ProductStartupError::InvalidFmmuCount {
                position: slave.position,
                count: slave.sii_fmmu_count,
            });
        }
        for usage in slave.sii_fmmu_usages[..fmmu_count].iter().copied() {
            builder
                .fmmu_usage(usage)
                .map_err(|error| ProductStartupError::SiiConfiguration {
                    position: slave.position,
                    error,
                })?;
        }

        let mut pdo_count = 0usize;
        let mut fmmu_index = 0usize;
        for direction in [PdoDirection::Rx, PdoDirection::Tx] {
            let mut current_group = None;
            for (pdo_index, pdo) in self.pdos.iter().copied().enumerate() {
                if pdo.request.slave_position != slave.position
                    || pdo.request.direction != direction
                {
                    continue;
                }
                let group = (pdo.assignment_index, pdo.sync_manager);
                if current_group != Some(group) {
                    if current_group.is_some() {
                        builder.end_pdo().map_err(|error| {
                            ProductStartupError::SiiConfiguration {
                                position: slave.position,
                                error,
                            }
                        })?;
                    }
                    if self.pdos[..pdo_index].iter().any(|previous| {
                        previous.request.slave_position == slave.position
                            && previous.request.direction == direction
                            && previous.assignment_index == group.0
                            && previous.sync_manager == group.1
                    }) {
                        return Err(ProductStartupError::NonContiguousPdoGroup {
                            position: slave.position,
                            direction,
                            assignment_index: group.0,
                            sync_manager: group.1,
                        });
                    }
                    if fmmu_count != 0 {
                        let expected = match direction {
                            PdoDirection::Rx => SiiFmmuUsage::Outputs,
                            PdoDirection::Tx => SiiFmmuUsage::Inputs,
                        };
                        let actual = slave.sii_fmmu_usages[..fmmu_count].get(fmmu_index).copied();
                        if actual != Some(expected) {
                            return Err(ProductStartupError::FmmuUsageMismatch {
                                position: slave.position,
                                index: fmmu_index as u8,
                                expected,
                                actual,
                            });
                        }
                    }
                    builder
                        .begin_pdo(direction, group.0, group.1)
                        .map_err(|error| ProductStartupError::SiiConfiguration {
                            position: slave.position,
                            error,
                        })?;
                    current_group = Some(group);
                    fmmu_index += 1;
                }
                builder
                    .entry(
                        pdo.request.index,
                        pdo.request.subindex,
                        pdo.request.bit_length,
                    )
                    .map_err(|error| ProductStartupError::SiiConfiguration {
                        position: slave.position,
                        error,
                    })?;
                pdo_count += 1;
            }
            if current_group.is_some() {
                builder
                    .end_pdo()
                    .map_err(|error| ProductStartupError::SiiConfiguration {
                        position: slave.position,
                        error,
                    })?;
            }
        }
        if pdo_count == 0 {
            return Err(ProductStartupError::EmptyPdoMapping {
                position: slave.position,
            });
        }

        builder
            .finish()
            .map_err(|error| ProductStartupError::SiiConfiguration {
                position: slave.position,
                error,
            })
    }

    pub fn expected_slaves(&self) -> [ExpectedSlave; SLAVES] {
        let mut expected = [ExpectedSlave::EMPTY; SLAVES];
        for (index, slave) in self.slaves.iter().copied().enumerate() {
            expected[index] = ExpectedSlave {
                position: slave.position,
                station_address: slave.station_address,
                identity: slave.identity,
            };
        }
        expected
    }

    pub fn start_startup(
        &self,
        startup: &mut StartupController<SLAVES>,
        generation: u16,
        now_ns: u64,
        config: StartupConfig,
    ) -> Result<(), ProductStartupError> {
        let profiles = self.startup_profiles()?;
        let expected = self.expected_slaves();
        startup
            .start_with_profiles(generation, now_ns, config, &expected, &profiles)
            .map_err(ProductStartupError::Startup)
    }

    pub fn build_pdo_configuration_batch<const JOBS: usize, const OPS: usize>(
        &self,
        mailbox_bindings: &[ProductMailboxBinding],
    ) -> Result<PdoConfigBatchPlan<JOBS, OPS>, ProductPdoBatchError> {
        for (binding_index, binding) in mailbox_bindings.iter().enumerate() {
            if !self
                .slaves
                .iter()
                .any(|slave| slave.position == binding.slave_position)
            {
                return Err(ProductPdoBatchError::UnknownMailboxBinding {
                    position: binding.slave_position,
                });
            }
            if mailbox_bindings[..binding_index]
                .iter()
                .any(|existing| existing.slave_position == binding.slave_position)
            {
                return Err(ProductPdoBatchError::DuplicateMailboxBinding {
                    position: binding.slave_position,
                });
            }
        }

        self.build_pdo_configuration_batch_with(|slave| {
            mailbox_bindings
                .iter()
                .find(|binding| binding.slave_position == slave.position)
                .map(|binding| binding.mailbox_config)
                .ok_or(ProductPdoBatchError::MissingMailboxBinding {
                    position: slave.position,
                })
        })
    }

    pub fn build_generated_pdo_configuration_batch<const JOBS: usize, const OPS: usize>(
        &self,
    ) -> Result<PdoConfigBatchPlan<JOBS, OPS>, ProductPdoBatchError> {
        for slave in self.slaves.iter().copied() {
            if let Some(config) = slave.mailbox() {
                config
                    .validate()
                    .map_err(|error| ProductPdoBatchError::InvalidMailboxConfig {
                        position: slave.position,
                        error,
                    })?;
            }
            validate_generated_mailbox_policy(slave).map_err(|error| {
                ProductPdoBatchError::MailboxPolicy {
                    position: slave.position,
                    error,
                }
            })?;
        }
        self.build_pdo_configuration_batch_with(|slave| Ok(slave.mailbox_config))
    }

    fn build_pdo_configuration_batch_with<const JOBS: usize, const OPS: usize>(
        &self,
        mut mailbox_for: impl FnMut(ProductSlaveConfig) -> Result<MailboxConfig, ProductPdoBatchError>,
    ) -> Result<PdoConfigBatchPlan<JOBS, OPS>, ProductPdoBatchError> {
        let mut batch = PdoConfigBatchPlan::new();
        for slave in self.slaves {
            validate_generated_mailbox_policy(slave).map_err(|error| {
                ProductPdoBatchError::MailboxPolicy {
                    position: slave.position,
                    error,
                }
            })?;
            if slave.coe_mailbox().is_none() {
                continue;
            }
            let mailbox_config = mailbox_for(slave)?;
            mailbox_config.validate().map_err(|error| {
                ProductPdoBatchError::InvalidMailboxConfig {
                    position: slave.position,
                    error,
                }
            })?;
            let mut bound_slave = slave;
            bound_slave.mailbox_config = mailbox_config;
            validate_mailbox_transport_binding(bound_slave).map_err(|error| {
                ProductPdoBatchError::MailboxPolicy {
                    position: slave.position,
                    error,
                }
            })?;
            let startup = self
                .build_pdo_startup_plan::<OPS>(slave.position)
                .map_err(|error| ProductPdoBatchError::SlavePlan {
                    position: slave.position,
                    error,
                })?;
            batch
                .push(PdoConfigJob::new(
                    startup.station_address(),
                    startup.into_plan(),
                    mailbox_config,
                ))
                .map_err(ProductPdoBatchError::Batch)?;
        }
        batch.validate().map_err(ProductPdoBatchError::Batch)?;
        Ok(batch)
    }

    pub fn build_pdo_startup_plan<const OPS: usize>(
        &self,
        slave_position: u16,
    ) -> Result<ProductPdoStartupPlan<OPS>, ProductPdoPlanError> {
        let slave = self
            .slaves
            .iter()
            .find(|slave| slave.position == slave_position)
            .ok_or(ProductPdoPlanError::UnknownSlave {
                position: slave_position,
            })?;

        validate_generated_mailbox_policy(*slave).map_err(ProductPdoPlanError::MailboxPolicy)?;
        let mut groups = [ProductPdoMappingGroup::EMPTY; MAX_PRODUCT_PDO_ENTRIES_PER_DOMAIN];
        let mut group_count = 0;
        for (pdo_index, pdo) in self.pdos.iter().copied().enumerate() {
            if pdo.request.slave_position != slave_position {
                continue;
            }
            if pdo.domain_id != slave.domain_id {
                return Err(ProductPdoPlanError::PdoDomainMismatch { pdo_index });
            }
            if usize::from(pdo.sync_manager) >= MAX_PRODUCT_SYNC_MANAGERS {
                return Err(ProductPdoPlanError::InvalidSyncManager {
                    pdo_index,
                    sync_manager: pdo.sync_manager,
                });
            }
            if let Some(group) = groups[..group_count]
                .iter()
                .find(|group| group.mapping_index == pdo.assignment_index)
            {
                if group.sync_manager != pdo.sync_manager {
                    return Err(ProductPdoPlanError::MappingSyncManagerMismatch {
                        mapping_index: pdo.assignment_index,
                        expected: group.sync_manager,
                        actual: pdo.sync_manager,
                    });
                }
                if group.direction != pdo.request.direction {
                    return Err(ProductPdoPlanError::MappingDirectionMismatch {
                        mapping_index: pdo.assignment_index,
                        expected: group.direction,
                        actual: pdo.request.direction,
                    });
                }
                if group.fixed != pdo.fixed {
                    return Err(ProductPdoPlanError::MappingFixedMismatch {
                        mapping_index: pdo.assignment_index,
                    });
                }
                continue;
            }
            if group_count == groups.len() {
                return Err(ProductPdoPlanError::PdoCapacityExceeded {
                    position: slave_position,
                });
            }
            groups[group_count] = ProductPdoMappingGroup {
                mapping_index: pdo.assignment_index,
                sync_manager: pdo.sync_manager,
                direction: pdo.request.direction,
                fixed: pdo.fixed,
            };
            group_count += 1;
        }

        // These slaves are verified against SII and the physical SM/FMMU readback.
        if slave.coe_mailbox().is_none()
            || (slave.pdo_configuration == ProductPdoConfiguration::Fixed
                && !slave.pdo_upload_supported)
        {
            return Ok(ProductPdoStartupPlan {
                station_address: slave.station_address,
                plan: PdoConfigPlan::new(),
            });
        }

        let mut plan = PdoConfigPlan::new();
        let mut processed_sync_managers = [false; MAX_PRODUCT_SYNC_MANAGERS];
        let mut entries = [PdoEntrySpec::new(0, 0, 1); MAX_PRODUCT_PDO_ENTRIES_PER_DOMAIN];
        let mut mapping_indexes = [0u16; MAX_PRODUCT_PDO_ENTRIES_PER_DOMAIN];

        for sync_manager in 0..MAX_PRODUCT_SYNC_MANAGERS {
            if groups[..group_count]
                .iter()
                .filter(|group| usize::from(group.sync_manager) == sync_manager)
                .count()
                > u8::MAX as usize
            {
                return Err(ProductPdoPlanError::Plan(
                    PdoConfigPlanError::CountOutOfBounds,
                ));
            }
        }

        for group in &groups[..group_count] {
            let sync_manager = usize::from(group.sync_manager);
            if processed_sync_managers[sync_manager] {
                continue;
            }
            processed_sync_managers[sync_manager] = true;
            let assignment_index = 0x1C10u16 + u16::from(group.sync_manager);
            let writable_assignment = slave.pdo_configuration != ProductPdoConfiguration::Fixed;
            if writable_assignment {
                plan.push(
                    PdoSdoWrite::new(assignment_index, 0, &[0])
                        .map_err(ProductPdoPlanError::Plan)?,
                )
                .map_err(ProductPdoPlanError::Plan)?;
            }

            let mut mapping_count = 0;
            for mapping in groups[..group_count]
                .iter()
                .filter(|mapping| mapping.sync_manager == group.sync_manager)
            {
                let mut entry_count = 0;
                for pdo in self.pdos.iter().copied().filter(|pdo| {
                    pdo.request.slave_position == slave_position
                        && pdo.assignment_index == mapping.mapping_index
                }) {
                    if entry_count == entries.len() {
                        return Err(ProductPdoPlanError::PdoCapacityExceeded {
                            position: slave_position,
                        });
                    }
                    entries[entry_count] = PdoEntrySpec::new(
                        pdo.request.index,
                        pdo.request.subindex,
                        pdo.request.bit_length,
                    );
                    entry_count += 1;
                }
                if slave.pdo_configuration == ProductPdoConfiguration::Configurable
                    && !mapping.fixed
                {
                    plan.append_mapping(mapping.mapping_index, &entries[..entry_count])
                } else {
                    plan.append_mapping_verification(mapping.mapping_index, &entries[..entry_count])
                }
                .map_err(ProductPdoPlanError::Plan)?;
                mapping_indexes[mapping_count] = mapping.mapping_index;
                mapping_count += 1;
            }

            if !writable_assignment {
                plan.append_assignment_verification(
                    assignment_index,
                    &mapping_indexes[..mapping_count],
                )
                .map_err(ProductPdoPlanError::Plan)?;
                continue;
            }
            for (offset, mapping_index) in mapping_indexes[..mapping_count].iter().enumerate() {
                let subindex = u8::try_from(offset + 1)
                    .map_err(|_| ProductPdoPlanError::Plan(PdoConfigPlanError::CountOutOfBounds))?;
                plan.push(
                    PdoSdoWrite::new(assignment_index, subindex, &mapping_index.to_le_bytes())
                        .map_err(ProductPdoPlanError::Plan)?,
                )
                .map_err(ProductPdoPlanError::Plan)?;
            }
            let assignment_count = u8::try_from(mapping_count)
                .map_err(|_| ProductPdoPlanError::Plan(PdoConfigPlanError::CountOutOfBounds))?;
            plan.push(
                PdoSdoWrite::new(assignment_index, 0, &[assignment_count])
                    .map_err(ProductPdoPlanError::Plan)?,
            )
            .map_err(ProductPdoPlanError::Plan)?;
        }

        Ok(ProductPdoStartupPlan {
            station_address: slave.station_address,
            plan,
        })
    }

    pub fn build_reconfigure_slave_plan<const SMS: usize, const FMMUS: usize, const OPS: usize>(
        &self,
        slave_position: u16,
        retained_identity: SlaveIdentity,
        mapping: MappingTable<SMS, FMMUS>,
    ) -> Result<ReconfigureSlavePlan<SLAVES, SMS, FMMUS, OPS>, ProductReconfigurePlanError> {
        let slave = self
            .slaves
            .iter()
            .copied()
            .find(|slave| slave.position == slave_position)
            .ok_or(ProductReconfigurePlanError::UnknownSlave {
                position: slave_position,
            })?;
        if !retained_identity.matches(slave.identity) {
            return Err(ProductReconfigurePlanError::IdentityMismatch {
                position: slave_position,
            });
        }
        if mapping.op_only_outputs() != slave.op_only_outputs {
            return Err(ProductReconfigurePlanError::OpOnlyProfileMismatch {
                position: slave_position,
            });
        }

        let pdo = self
            .build_pdo_startup_plan::<OPS>(slave_position)
            .map_err(ProductReconfigurePlanError::Pdo)?
            .into_plan();
        let dc_sync = self
            .dc_sync_plan()
            .map_err(ProductReconfigurePlanError::Startup)?;
        let mut plan = ReconfigureSlavePlan::new(
            slave.position,
            slave.station_address,
            retained_identity,
            mapping,
        );
        if !pdo.is_empty() {
            slave.mailbox_config.validate().map_err(|error| {
                ProductReconfigurePlanError::Mailbox {
                    position: slave_position,
                    error,
                }
            })?;
            validate_generated_mailbox_policy(slave).map_err(|error| {
                ProductReconfigurePlanError::Startup(ProductStartupError::MailboxPolicy {
                    position: slave_position,
                    error,
                })
            })?;
            plan = plan.with_pdo(slave.mailbox_config, pdo);
        }
        if let Some(watchdog) = slave.watchdog {
            watchdog.validate().map_err(|error| {
                ProductReconfigurePlanError::Startup(ProductStartupError::InvalidWatchdogConfig {
                    position: slave_position,
                    error,
                })
            })?;
            plan = plan.with_watchdog(watchdog);
        }
        if slave.dc_required || slave.dc_sync_timing.is_some() {
            plan = plan.with_dc(
                slave.dc_required,
                slave.dc_sync_timing.is_some(),
                dc_sync,
                esop_ethercat_core::DC_SYNC_DELAY_NS,
            );
        }
        Ok(plan)
    }

    fn validate_mapped_mailbox_status(
        &self,
    ) -> Result<ActivatedMailboxStatus, ProductActivationError> {
        for slave in self.slaves.iter().copied() {
            let declared = sync_manager_status_fmmu_index(slave).map_err(|error| {
                ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error,
                }
            })?;
            let expected_status = declared
                .is_some()
                .then(|| slave.mailbox_receive_sync_manager.status_bit());
            if slave.mailbox_config.status_bit != expected_status {
                return Err(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::StatusBitMismatch {
                        expected: expected_status,
                        actual: slave.mailbox_config.status_bit,
                    },
                });
            }
            match (declared, slave.mapped_mailbox_status) {
                (Some(_), None) => {
                    return Err(ProductActivationError::MailboxStatusMapping {
                        position: slave.position,
                        error: ProductMailboxStatusMappingError::Missing,
                    });
                }
                (None, Some(_)) => {
                    return Err(ProductActivationError::MailboxStatusMapping {
                        position: slave.position,
                        error: ProductMailboxStatusMappingError::Unexpected,
                    });
                }
                _ => {}
            }
        }

        for domain in self.domains.iter().copied() {
            let status_count = self
                .slaves
                .iter()
                .copied()
                .filter(|slave| slave.domain_id == domain.config.id)
                .filter(|slave| matches!(sync_manager_status_fmmu_index(*slave), Ok(Some(_))))
                .count();
            if status_count == 0 {
                continue;
            }
            let mut pdo_end_bits = 0usize;
            let mut output_end_bits = 0usize;
            let mut output_wkc = 0u16;
            let mut input_wkc = 0u16;
            for (pdo_index, pdo) in self.pdos.iter().copied().enumerate() {
                if pdo.domain_id != domain.config.id {
                    continue;
                }
                let end = pdo
                    .bit_offset
                    .checked_add(usize::from(pdo.request.bit_length))
                    .ok_or(ProductActivationError::MailboxStatusDomainMismatch {
                        domain_id: domain.config.id,
                    })?;
                pdo_end_bits = pdo_end_bits.max(end);
                if pdo.request.direction == PdoDirection::Rx {
                    output_end_bits = output_end_bits.max(end);
                }
                let first_for_slave_direction = !self.pdos[..pdo_index].iter().any(|previous| {
                    previous.domain_id == domain.config.id
                        && previous.request.slave_position == pdo.request.slave_position
                        && previous.request.direction == pdo.request.direction
                });
                if first_for_slave_direction {
                    match pdo.request.direction {
                        PdoDirection::Rx => {
                            output_wkc = output_wkc.checked_add(1).ok_or(
                                ProductActivationError::MailboxStatusDomainMismatch {
                                    domain_id: domain.config.id,
                                },
                            )?
                        }
                        PdoDirection::Tx => {
                            input_wkc = input_wkc.checked_add(1).ok_or(
                                ProductActivationError::MailboxStatusDomainMismatch {
                                    domain_id: domain.config.id,
                                },
                            )?
                        }
                    }
                }
            }
            // A status FMMU does not add another read contribution when this
            // same slave already supplies a TxPDO in the input datagram.
            for slave in self
                .slaves
                .iter()
                .filter(|slave| slave.domain_id == domain.config.id)
            {
                let has_input_pdo = self.pdos.iter().any(|pdo| {
                    pdo.domain_id == domain.config.id
                        && pdo.request.slave_position == slave.position
                        && pdo.request.direction == PdoDirection::Tx
                });
                if !has_input_pdo && matches!(sync_manager_status_fmmu_index(*slave), Ok(Some(_))) {
                    input_wkc = input_wkc.checked_add(1).ok_or(
                        ProductActivationError::MailboxStatusDomainMismatch {
                            domain_id: domain.config.id,
                        },
                    )?;
                }
            }
            let output_bytes = output_end_bits.div_ceil(8);
            let status_base_bits = pdo_end_bits.div_ceil(8) * 8;
            let image_bytes = status_base_bits
                .checked_add(status_count)
                .map(|bits| bits.div_ceil(8))
                .ok_or(ProductActivationError::MailboxStatusDomainMismatch {
                    domain_id: domain.config.id,
                })?;
            let input_bytes = image_bytes.checked_sub(output_bytes).ok_or(
                ProductActivationError::MailboxStatusDomainMismatch {
                    domain_id: domain.config.id,
                },
            )?;
            let expected_wkc = output_wkc.checked_add(input_wkc).ok_or(
                ProductActivationError::MailboxStatusDomainMismatch {
                    domain_id: domain.config.id,
                },
            )?;
            if domain.config.process_image_len != image_bytes
                || domain.expected_wkc != expected_wkc
                || domain.input_expected_wkc != input_wkc
            {
                return Err(ProductActivationError::MailboxStatusDomainMismatch {
                    domain_id: domain.config.id,
                });
            }
            let expected_address = domain
                .config
                .logical_address
                .checked_add(output_bytes as u32)
                .ok_or(ProductActivationError::MailboxStatusDomainMismatch {
                    domain_id: domain.config.id,
                })?;
            let mut input_datagrams = self
                .datagrams
                .iter()
                .filter(|datagram| datagram.domain_id == domain.config.id && datagram.spec.input);
            let input = input_datagrams.next().ok_or(
                ProductActivationError::MailboxStatusDomainMismatch {
                    domain_id: domain.config.id,
                },
            )?;
            if input_datagrams.next().is_some()
                || input.spec.command != Command::Lrd
                || input.spec.address != expected_address
                || input.spec.payload_offset != output_bytes
                || input.spec.payload_len != input_bytes
                || input.spec.expected_wkc != input_wkc
            {
                return Err(ProductActivationError::MailboxStatusDomainMismatch {
                    domain_id: domain.config.id,
                });
            }
        }

        let mut bindings = [None; MAX_PRODUCT_MAILBOX_STATUS_MAPPINGS];
        let mut binding_count = 0usize;
        for slave in self.slaves.iter().copied() {
            let Some(expected_fmmu_index) =
                sync_manager_status_fmmu_index(slave).map_err(|error| {
                    ProductActivationError::MailboxStatusMapping {
                        position: slave.position,
                        error,
                    }
                })?
            else {
                continue;
            };
            if binding_count == bindings.len() {
                return Err(ProductActivationError::MailboxStatusCapacityExceeded);
            }
            let domain = self
                .domains
                .iter()
                .find(|domain| domain.config.id == slave.domain_id)
                .ok_or(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::UnknownDomain(slave.domain_id),
                })?;
            let pdo_end_bits = self
                .pdos
                .iter()
                .filter(|pdo| pdo.domain_id == slave.domain_id)
                .filter_map(|pdo| {
                    pdo.bit_offset
                        .checked_add(usize::from(pdo.request.bit_length))
                })
                .max()
                .unwrap_or(0);
            let rank = self
                .slaves
                .iter()
                .copied()
                .filter(|candidate| {
                    candidate.domain_id == slave.domain_id
                        && candidate.position < slave.position
                        && matches!(sync_manager_status_fmmu_index(*candidate), Ok(Some(_)))
                })
                .count();
            let expected_bit_offset = pdo_end_bits
                .div_ceil(8)
                .checked_mul(8)
                .and_then(|base| base.checked_add(rank))
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::InputOutOfBounds,
                })?;
            let binding = slave.mapped_mailbox_status.ok_or(
                ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::Missing,
                },
            )?;
            if binding.domain_id != slave.domain_id {
                return Err(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::DomainMismatch {
                        expected: slave.domain_id,
                        actual: binding.domain_id,
                    },
                });
            }
            if binding.domain_bit_offset != expected_bit_offset {
                return Err(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::BitOffsetMismatch {
                        expected: expected_bit_offset,
                        actual: binding.domain_bit_offset,
                    },
                });
            }
            if binding.max_age_cycles != domain.config.period_ticks {
                return Err(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::MaximumAgeMismatch {
                        expected: domain.config.period_ticks,
                        actual: binding.max_age_cycles,
                    },
                });
            }
            if binding.fmmu.index != expected_fmmu_index {
                return Err(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::FmmuIndexMismatch {
                        expected: expected_fmmu_index,
                        actual: binding.fmmu.index,
                    },
                });
            }
            binding
                .validate(
                    domain.config.logical_address,
                    slave.mailbox_receive_sync_manager.status_bit(),
                )
                .map_err(|error| ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::Descriptor(error),
                })?;
            if usize::try_from(binding.domain_bit_offset)
                .ok()
                .is_none_or(|offset| offset >= domain.config.process_image_len * 8)
            {
                return Err(ProductActivationError::MailboxStatusMapping {
                    position: slave.position,
                    error: ProductMailboxStatusMappingError::InputOutOfBounds,
                });
            }
            bindings[binding_count] = Some(ProductMappedMailboxStatusBinding {
                slave_position: slave.position,
                status: binding,
            });
            binding_count += 1;
        }
        Ok((bindings, binding_count))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn activate<
        const IO: usize,
        const EVENTS: usize,
        const PDOS: usize,
        const DATAGRAMS: usize,
        const SLOTS: usize,
        const FRAMES: usize,
        const PLAN: usize,
    >(
        &self,
        expected_config_sha256: [u8; CONFIG_SHA256_BYTES],
        observed_slaves: &[SlaveRecord],
        procbuf: &ProcBuf<AXES, IO, DOMAINS, EVENTS>,
        boot_id: u64,
    ) -> Result<
        ActivatedProduct<DOMAINS, PDOS, DATAGRAMS, SLOTS, FRAMES, PLAN, AXES>,
        ProductActivationError,
    > {
        self.validate_identity(expected_config_sha256)?;
        self.validate_requesting_ids()?;
        self.validate_sdo_access_policies()?;
        self.validate_sdo_information_plans()?;
        for slave in self.slaves.iter().copied() {
            validate_mailbox_transport_binding(slave).map_err(|error| {
                ProductActivationError::MailboxPolicy {
                    position: slave.position,
                    error,
                }
            })?;
        }
        self.validate_procbuf::<IO, EVENTS>(procbuf, boot_id)?;
        self.validate_topology(observed_slaves)?;
        let (mapped_mailbox_status, mapped_mailbox_status_count) =
            self.validate_mapped_mailbox_status()?;

        let mut registry = DomainRegistry::<DOMAINS, PDOS, DATAGRAMS>::new();
        let mut slave_copy_handles = [[None; 3]; MAX_PRODUCT_SLAVE_COPIES];
        for domain in self.domains {
            registry
                .register_domain(domain.config)
                .map_err(ProductActivationError::Registry)?;
        }
        for (pdo_index, pdo) in self.pdos.iter().copied().enumerate() {
            self.validate_pdo_owner(pdo_index, pdo)?;
            let handle = registry
                .register_pdo_at(pdo.domain_id, pdo.bit_offset, pdo.request)
                .map_err(ProductActivationError::Registry)?;
            for (copy_index, copy) in self
                .slave_copies
                .iter()
                .take(MAX_PRODUCT_SLAVE_COPIES)
                .enumerate()
            {
                if copy.source_pdo_index == pdo_index {
                    slave_copy_handles[copy_index][0] = Some(handle);
                }
                if copy.target_pdo_index == pdo_index {
                    slave_copy_handles[copy_index][1] = Some(handle);
                }
                if copy.target_quality_pdo_index == pdo_index {
                    slave_copy_handles[copy_index][2] = Some(handle);
                }
            }
        }
        for datagram in self.datagrams.iter().copied() {
            registry
                .register_datagram(datagram.domain_id, datagram.spec)
                .map_err(ProductActivationError::Registry)?;
        }
        self.validate_domain_evidence(&registry)?;

        let mut frame_plans = [FramePlanSet::new(); DOMAINS];
        let schedule = registry
            .activate_with_frame_plans::<SLOTS, FRAMES, PLAN>(
                self.metadata.base_period_ns,
                &mut frame_plans,
            )
            .map_err(ProductActivationError::Registry)?;
        let slave_copy_plans = self.build_slave_copy_plans(&registry, &slave_copy_handles)?;
        let (axis_modes, axis_policies, axis_pdo_maps) = self.validate_axes(&registry)?;

        Ok(ActivatedProduct {
            metadata: self.metadata,
            registry,
            schedule,
            frame_plans,
            slave_copy_plans,
            axis_modes,
            axis_policies,
            axis_pdo_maps,
            mapped_mailbox_status,
            mapped_mailbox_status_count,
        })
    }

    fn build_slave_copy_plans<const PDOS: usize, const DATAGRAMS: usize>(
        &self,
        registry: &DomainRegistry<DOMAINS, PDOS, DATAGRAMS>,
        handles: &[[Option<esop_ethercat_core::PdoEntryHandle>; 3]; MAX_PRODUCT_SLAVE_COPIES],
    ) -> Result<SlaveCopyPlanSet<MAX_PRODUCT_SLAVE_COPIES>, ProductActivationError> {
        if self.slave_copies.len() > MAX_PRODUCT_SLAVE_COPIES {
            return Err(ProductActivationError::SlaveCopySet {
                copy_index: MAX_PRODUCT_SLAVE_COPIES,
                error: SlaveCopyPlanSetError::CapacityExceeded,
            });
        }
        let mut plans = SlaveCopyPlanSet::new();
        for (copy_index, copy) in self.slave_copies.iter().copied().enumerate() {
            let handle = |slot: usize, pdo_index: usize| {
                handles[copy_index][slot].ok_or(
                    ProductActivationError::SlaveCopyPdoIndexOutOfRange {
                        copy_index,
                        pdo_index,
                    },
                )
            };
            let plan = SlaveCopyPlan::build(
                registry,
                handle(0, copy.source_pdo_index)?,
                handle(1, copy.target_pdo_index)?,
                handle(2, copy.target_quality_pdo_index)?,
                copy.invalid_fill,
            )
            .map_err(|error| ProductActivationError::SlaveCopy { copy_index, error })?;
            plans
                .push(plan)
                .map_err(|error| ProductActivationError::SlaveCopySet { copy_index, error })?;
        }
        Ok(plans)
    }

    fn validate_identity(
        &self,
        expected_config_sha256: [u8; CONFIG_SHA256_BYTES],
    ) -> Result<(), ProductActivationError> {
        if self.metadata.schema_version != PRODUCT_RUNTIME_SCHEMA {
            return Err(ProductActivationError::SchemaMismatch);
        }
        if self.metadata.config_sha256 != expected_config_sha256 {
            return Err(ProductActivationError::ConfigHashMismatch);
        }
        if self.metadata.product_name.is_empty() {
            return Err(ProductActivationError::EmptyProductName);
        }
        if self.metadata.robot_id == 0 {
            return Err(ProductActivationError::InvalidRobotId);
        }
        if self.metadata.policy_version == 0 {
            return Err(ProductActivationError::InvalidPolicyVersion);
        }
        if self.metadata.base_period_ns == 0
            || self.metadata.deadline_ns == 0
            || self.metadata.deadline_ns > self.metadata.base_period_ns
        {
            return Err(ProductActivationError::InvalidCycleTiming);
        }
        Ok(())
    }

    fn validate_sdo_access_policies(&self) -> Result<(), ProductActivationError> {
        for slave in self.slaves.iter().copied() {
            validate_generated_mailbox_policy(slave).map_err(|error| {
                ProductActivationError::MailboxPolicy {
                    position: slave.position,
                    error,
                }
            })?;
            validated_sdo_access_policy(slave).map_err(ProductActivationError::SdoAccessPolicy)?;
        }
        Ok(())
    }

    fn validate_requesting_ids(&self) -> Result<(), ProductActivationError> {
        for slave in self.slaves.iter().copied() {
            validate_requesting_id(slave).map_err(ProductActivationError::RequestingId)?;
        }
        Ok(())
    }

    fn validate_sdo_information_plans(&self) -> Result<(), ProductActivationError> {
        for slave in self.slaves.iter().copied() {
            validated_sdo_information_plan(slave)
                .map_err(ProductActivationError::SdoInformation)?;
        }
        Ok(())
    }

    fn validate_procbuf<const IO: usize, const EVENTS: usize>(
        &self,
        procbuf: &ProcBuf<AXES, IO, DOMAINS, EVENTS>,
        boot_id: u64,
    ) -> Result<(), ProductActivationError> {
        let dimensions = self.procbuf_layout.dimensions;
        if usize::from(dimensions.axes) != AXES
            || usize::from(dimensions.io_channels) != IO
            || usize::from(dimensions.domains) != DOMAINS
            || usize::from(dimensions.event_capacity) != EVENTS
        {
            return Err(ProductActivationError::ProcBufDimensionsMismatch);
        }
        let actual = describe_layout(dimensions).map_err(ProductActivationError::ProcBufLayout)?;
        if actual != self.procbuf_layout {
            return Err(ProductActivationError::ProcBufLayoutMismatch);
        }
        procbuf
            .validate_header(self.metadata.robot_id, boot_id)
            .map_err(ProductActivationError::ProcBufHeader)
    }

    fn validate_topology(
        &self,
        observed_slaves: &[SlaveRecord],
    ) -> Result<(), ProductActivationError> {
        if observed_slaves.len() != SLAVES {
            return Err(ProductActivationError::SlaveCountMismatch {
                expected: SLAVES,
                actual: observed_slaves.len(),
            });
        }
        for (index, configured) in self.slaves.iter().enumerate() {
            if self.slaves[..index]
                .iter()
                .any(|previous| previous.position == configured.position)
            {
                return Err(ProductActivationError::DuplicateConfiguredSlavePosition {
                    position: configured.position,
                });
            }
        }
        for (index, observed) in observed_slaves.iter().enumerate() {
            if observed_slaves[..index]
                .iter()
                .any(|previous| previous.position == observed.position)
            {
                return Err(ProductActivationError::DuplicateObservedSlavePosition {
                    position: observed.position,
                });
            }
        }
        for configured in self.slaves {
            let observed = observed_slaves
                .iter()
                .find(|candidate| candidate.position == configured.position)
                .ok_or(ProductActivationError::MissingSlave {
                    position: configured.position,
                })?;
            if !observed.online {
                return Err(ProductActivationError::SlaveOffline {
                    position: configured.position,
                });
            }
            if !observed.configured {
                return Err(ProductActivationError::SlaveNotConfigured {
                    position: configured.position,
                });
            }
            if observed.station_address != configured.station_address {
                return Err(ProductActivationError::SlaveStationAddressMismatch {
                    position: configured.position,
                });
            }
            if !observed.identity.matches(configured.identity) {
                return Err(ProductActivationError::SlaveIdentityMismatch {
                    position: configured.position,
                });
            }
        }
        Ok(())
    }

    fn validate_pdo_owner(
        &self,
        pdo_index: usize,
        pdo: ProductPdoConfig,
    ) -> Result<(), ProductActivationError> {
        let slave = self
            .slaves
            .iter()
            .find(|slave| slave.position == pdo.request.slave_position)
            .ok_or(ProductActivationError::PdoUnknownSlave { pdo_index })?;
        if slave.domain_id != pdo.domain_id {
            return Err(ProductActivationError::PdoDomainMismatch { pdo_index });
        }
        Ok(())
    }

    fn validate_domain_evidence<const PDOS: usize, const DATAGRAMS: usize>(
        &self,
        registry: &DomainRegistry<DOMAINS, PDOS, DATAGRAMS>,
    ) -> Result<(), ProductActivationError> {
        for expected in self.domains {
            let actual = registry
                .domain(expected.config.id)
                .map_err(ProductActivationError::Registry)?;
            if actual.config != expected.config
                || actual.pdo_count != expected.expected_pdo_count
                || actual.datagram_count != expected.expected_datagram_count
                || actual.expected_wkc != expected.expected_wkc
                || actual.input_expected_wkc != expected.input_expected_wkc
            {
                return Err(ProductActivationError::DomainEvidenceMismatch {
                    domain_id: expected.config.id,
                });
            }
        }
        Ok(())
    }

    fn validate_axes<const PDOS: usize, const DATAGRAMS: usize>(
        &self,
        registry: &DomainRegistry<DOMAINS, PDOS, DATAGRAMS>,
    ) -> Result<ActivatedAxes<AXES>, ProductActivationError> {
        let mut modes = [OperatingMode::Unknown; AXES];
        let mut policies = [EMPTY_AXIS_POLICY; AXES];
        let mut maps = [Cia402PdoMap::new(); AXES];
        let mut used_indices = [false; AXES];

        for (axis_position, axis) in self.axes.iter().copied().enumerate() {
            if axis.index >= AXES {
                return Err(ProductActivationError::AxisIndexOutOfRange {
                    axis: axis_position,
                    index: axis.index,
                });
            }
            if used_indices[axis.index] {
                return Err(ProductActivationError::DuplicateAxisIndex { index: axis.index });
            }
            used_indices[axis.index] = true;

            let slave = self
                .slaves
                .iter()
                .find(|slave| slave.position == axis.slave_position)
                .ok_or(ProductActivationError::AxisUnknownSlave {
                    axis: axis_position,
                })?;
            if slave.kind != ProductSlaveKind::Cia402Drive {
                return Err(ProductActivationError::AxisRequiresDrive {
                    axis: axis_position,
                });
            }
            if self.axes[..axis_position]
                .iter()
                .any(|previous| previous.slave_position == axis.slave_position)
            {
                return Err(ProductActivationError::DuplicateAxisDrive {
                    axis: axis_position,
                    slave_position: axis.slave_position,
                });
            }
            axis.policy.validate_for_product().map_err(|error| {
                ProductActivationError::AxisPolicy {
                    axis: axis_position,
                    error,
                }
            })?;

            let mut entries = [PdoEntry::EMPTY; MAX_PRODUCT_AXIS_PDOS];
            let mut count = 0;
            for domain in self.domains {
                for registered in registry
                    .pdos(domain.config.id)
                    .map_err(ProductActivationError::Registry)?
                {
                    if registered.slave_position != axis.slave_position {
                        continue;
                    }
                    if count == entries.len() {
                        return Err(ProductActivationError::AxisPdoCapacity {
                            axis: axis_position,
                        });
                    }
                    entries[count] = registered.entry;
                    count += 1;
                }
            }
            let map = Cia402PdoMap::from_pdo_entries(&entries[..count])
                .and_then(|map| {
                    map.validate_for(axis.mode)?;
                    Ok(map)
                })
                .map_err(|error| ProductActivationError::AxisPdo {
                    axis: axis_position,
                    error,
                })?;
            modes[axis.index] = axis.mode;
            policies[axis.index] = axis.policy;
            maps[axis.index] = map;
        }
        Ok((modes, policies, maps))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use esop_ethercat_core::{AlStatus, EthercatState};

    const POLICY: Cia402AxisCommandPolicy = Cia402AxisCommandPolicy {
        position_units_per_radian: 1_000.0,
        velocity_units_per_radian_per_second: 100.0,
        torque_units_per_newton_metre: 10.0,
        position_offset: 0,
        min_position_radians: -10.0,
        max_position_radians: 10.0,
        max_velocity_radians_per_second: 5.0,
        max_torque_newton_metres: 2.0,
        max_position_step_radians: 0.1,
    };

    const IDENTITY: SlaveIdentity = SlaveIdentity {
        vendor_id: 1,
        product_code: 2,
        revision: 3,
        serial: 0,
    };

    static PDOS: [ProductPdoConfig; 8] = [
        pdo(0x6040, PdoDirection::Rx, 0, 16, false),
        pdo(0x6060, PdoDirection::Rx, 16, 8, true),
        pdo(0x607A, PdoDirection::Rx, 24, 32, true),
        pdo(0x6041, PdoDirection::Tx, 56, 16, false),
        pdo(0x6061, PdoDirection::Tx, 72, 8, true),
        pdo(0x603F, PdoDirection::Tx, 80, 16, false),
        pdo(0x6064, PdoDirection::Tx, 96, 32, true),
        pdo(0x606C, PdoDirection::Tx, 128, 32, true),
    ];

    static DATAGRAMS: [ProductDatagramConfig; 2] = [
        ProductDatagramConfig {
            domain_id: 0,
            spec: DomainDatagramSpec::output(Command::Lwr, 0, 0x1000, 0, 7, 1),
        },
        ProductDatagramConfig {
            domain_id: 0,
            spec: DomainDatagramSpec::input(Command::Lrd, 1, 0x1007, 7, 13, 1),
        },
    ];

    const fn pdo(
        index: u16,
        direction: PdoDirection,
        bit_offset: usize,
        bit_length: u8,
        signed: bool,
    ) -> ProductPdoConfig {
        ProductPdoConfig {
            domain_id: 0,
            fixed: false,
            assignment_index: if matches!(direction, PdoDirection::Rx) {
                0x1600
            } else {
                0x1A00
            },
            sync_manager: if matches!(direction, PdoDirection::Rx) {
                2
            } else {
                3
            },
            bit_offset,
            request: PdoRegistrationRequest::new(0, index, 0, direction, bit_length, signed),
        }
    }

    fn config() -> StaticProductConfig<'static, 1, 1, 1> {
        StaticProductConfig {
            metadata: ProductMetadata {
                schema_version: PRODUCT_RUNTIME_SCHEMA,
                product_name: "unit-test",
                config_sha256: [0xA5; CONFIG_SHA256_BYTES],
                robot_id: 7,
                policy_version: 1,
                base_period_ns: 1_000_000,
                deadline_ns: 800_000,
            },
            procbuf_layout: describe_layout(ProcBufDimensions {
                axes: 1,
                io_channels: 0,
                domains: 1,
                event_capacity: 8,
            })
            .unwrap(),
            slaves: [ProductSlaveConfig {
                name: "drive",
                position: 0,
                station_address: 0x1000,
                domain_id: 0,
                kind: ProductSlaveKind::Cia402Drive,
                identity: IDENTITY,
                dc_required: false,
                dc_reference_clock: false,
                sii_dc_mode: None,
                dc_sync_timing: None,
                watchdog: None,
                transition_timeouts: ETG1020_DEFAULT_TRANSITION_TIMEOUTS_V1,
                requesting_id_supported: false,
                requesting_id: None,
                coe_complete_access_supported: false,
                coe_complete_access_enabled: false,
                coe_sdo_information_supported: false,
                coe_sdo_information_enabled: false,
                sdo_information_expectations: &[],
                mailbox_capability: ProductMailboxCapability::Coe,
                pdo_configuration: ProductPdoConfiguration::Configurable,
                pdo_upload_supported: true,
                mailbox_config: MailboxConfig::new(0x1000, 32, 0x1100, 32),
                mailbox_send_sync_manager: 0,
                mailbox_send_control_byte: 0x26,
                mailbox_receive_sync_manager: MailboxReceiveSyncManager::new(1, 0x1100, 32, 0x22),
                mapped_mailbox_status: None,
                op_only_outputs: OpOnlySyncManagerProfile::EMPTY,
                sii_sync_manager_count: 4,
                sii_enabled_sync_managers: 0x000f,
                sii_fmmu_count: 2,
                sii_fmmu_usages: {
                    let mut usages = [SiiFmmuUsage::Unused; MAX_SII_FMMU_USAGES];
                    usages[0] = SiiFmmuUsage::Outputs;
                    usages[1] = SiiFmmuUsage::Inputs;
                    usages
                },
            }],
            domains: [ProductDomainConfig {
                name: "motion",
                config: DomainConfig::new(0, 0x1000, 0, 20, 1, 0),
                expected_pdo_count: 8,
                expected_datagram_count: 2,
                expected_wkc: 2,
                input_expected_wkc: 1,
            }],
            pdos: &PDOS,
            datagrams: &DATAGRAMS,
            slave_copies: &[],
            axes: [ProductAxisConfig {
                name: "axis",
                index: 0,
                slave_position: 0,
                mode: OperatingMode::Csp,
                policy: POLICY,
            }],
        }
    }

    fn observed() -> SlaveRecord {
        SlaveRecord {
            position: 0,
            station_address: 0x1000,
            identity: SlaveIdentity {
                serial: 99,
                ..IDENTITY
            },
            online: true,
            configured: true,
            al_status: AlStatus::new(EthercatState::Op as u16, 0),
            requested_state: EthercatState::Op,
            transition_deadline_ns: 0,
            last_seen_cycle: 1,
        }
    }

    type Active = ActivatedProduct<1, 8, 2, 4, 2, 2, 1>;

    fn activate(
        config: &StaticProductConfig<'_, 1, 1, 1>,
        observed: &[SlaveRecord],
        procbuf: &ProcBuf<1, 0, 1, 8>,
    ) -> Result<Active, ProductActivationError> {
        config.activate::<0, 8, 8, 2, 4, 2, 2>([0xA5; 32], observed, procbuf, 11)
    }

    #[test]
    fn valid_product_activates_all_runtime_evidence() {
        let procbuf = ProcBuf::<1, 0, 1, 8>::new(7, 11);
        let active = activate(&config(), &[observed()], &procbuf).unwrap();

        assert!(active.registry().is_active());
        assert_eq!(active.registry().domain_count(), 1);
        assert_eq!(active.schedule().hyperperiod_ticks(), 1);
        assert_eq!(active.frame_plans()[0].datagram_count(), 2);
        assert_eq!(active.axis_modes(), &[OperatingMode::Csp]);
        assert_eq!(active.axis_policies(), &[POLICY]);
        assert!(
            active.axis_pdo_maps()[0]
                .validate_for(OperatingMode::Csp)
                .is_ok()
        );
    }

    #[test]
    fn physical_mapping_uses_sii_addresses_and_real_bit_ends() {
        use esop_ethercat_core::SyncManagerConfig;
        let mut product = config();
        product.slaves[0].mailbox_capability = ProductMailboxCapability::None;
        let pdos = [
            ProductPdoConfig {
                sync_manager: 0,
                ..pdo(0x7000, PdoDirection::Rx, 0, 3, false)
            },
            ProductPdoConfig {
                sync_manager: 0,
                ..pdo(0x7001, PdoDirection::Rx, 3, 8, false)
            },
            ProductPdoConfig {
                sync_manager: 1,
                ..pdo(0x6000, PdoDirection::Tx, 16, 7, false)
            },
        ];
        product.pdos = &pdos;
        let mut physical = MappingTable::<16, 0>::new();
        physical
            .add_sync_manager(SyncManagerConfig {
                index: 0,
                physical_start: 0x2345,
                length: 2,
                control: 0x24,
                status: 0,
                enable: true,
            })
            .unwrap();
        physical
            .add_sync_manager(SyncManagerConfig {
                index: 1,
                physical_start: 0x3456,
                length: 1,
                control: 0x20,
                status: 0,
                enable: true,
            })
            .unwrap();
        let mapping = product
            .build_mapping_from_sii::<2, 2>(product.slaves[0], &physical)
            .unwrap();
        let mut bytes = [0; 16];
        mapping.fmmus()[0].encode(&mut bytes).unwrap();
        // Eleven bits at 0x1000, physically at 0x2345; the five tail bits are unmapped.
        assert_eq!(
            bytes,
            [0, 0x10, 0, 0, 2, 0, 0, 2, 0x45, 0x23, 0, 2, 1, 0, 0, 0]
        );
        mapping.fmmus()[1].encode(&mut bytes).unwrap();
        assert_eq!(
            bytes,
            [2, 0x10, 0, 0, 1, 0, 0, 6, 0x56, 0x34, 0, 1, 1, 0, 0, 0]
        );
        assert_eq!(mapping.sync_managers()[0].length, 2);
        assert!(matches!(
            product.build_mapping_for_slave::<2, 2>(0, &StartupController::new(0x1000)),
            Err(ProductMappingError::UnverifiedSii(0))
        ));
        let mut gap = pdos;
        gap[1].bit_offset = 4;
        product.pdos = &gap;
        assert_eq!(
            product.build_mapping_from_sii::<2, 2>(product.slaves[0], &physical),
            Err(ProductMappingError::InvalidPdoLayout(0))
        );
        let mut too_wide = pdos;
        too_wide[1].request.bit_length = 16;
        product.pdos = &too_wide;
        assert_eq!(
            product.build_mapping_from_sii::<2, 2>(product.slaves[0], &physical),
            Err(ProductMappingError::SyncManagerTooSmall(0))
        );
    }

    #[test]
    fn fixed_and_assignment_only_plans_never_write_immutable_objects() {
        use esop_ethercat_core::PdoConfigAccess;
        let mut product = config();
        product.slaves[0].pdo_configuration = ProductPdoConfiguration::Fixed;
        let plan = product.build_pdo_startup_plan::<64>(0).unwrap().into_plan();
        assert!(!plan.is_empty());
        assert!(
            plan.access()
                .iter()
                .all(|access| *access == PdoConfigAccess::VerifyOnly)
        );
        product.slaves[0].pdo_configuration = ProductPdoConfiguration::Assignment;
        let plan = product.build_pdo_startup_plan::<64>(0).unwrap().into_plan();
        assert!(
            plan.writes()
                .iter()
                .zip(plan.access())
                .all(|(value, access)| {
                    if value.index < 0x1c10 {
                        *access == PdoConfigAccess::VerifyOnly
                    } else {
                        *access == PdoConfigAccess::WriteAndVerify
                    }
                })
        );
        let mut pdos = PDOS;
        for pdo in &mut pdos {
            pdo.fixed = true;
        }
        product.pdos = &pdos;
        product.slaves[0].pdo_configuration = ProductPdoConfiguration::Configurable;
        let plan = product.build_pdo_startup_plan::<64>(0).unwrap().into_plan();
        assert!(
            plan.writes()
                .iter()
                .zip(plan.access())
                .filter(|(value, _)| value.index < 0x1c10)
                .all(|(_, access)| *access == PdoConfigAccess::VerifyOnly)
        );
        let mut inconsistent = pdos;
        inconsistent[0].fixed = false;
        product.pdos = &inconsistent;
        assert!(matches!(
            product.build_pdo_startup_plan::<64>(0),
            Err(ProductPdoPlanError::MappingFixedMismatch { .. })
        ));
    }

    #[test]
    fn non_coe_slaves_use_sii_verification_and_never_create_sdo_jobs() {
        let mut product = config();
        let slave = &mut product.slaves[0];
        slave.mailbox_capability = ProductMailboxCapability::MailboxOnly;
        slave.pdo_configuration = ProductPdoConfiguration::Fixed;
        slave.pdo_upload_supported = false;
        assert!(
            product
                .build_generated_pdo_configuration_batch::<0, 0>()
                .unwrap()
                .is_empty()
        );
        assert!(
            product
                .build_pdo_configuration_batch::<0, 0>(&[])
                .unwrap()
                .is_empty()
        );
        assert!(
            product
                .build_pdo_startup_plan::<0>(0)
                .unwrap()
                .plan()
                .is_empty()
        );
        assert_eq!(
            product.sdo_access_policy(0),
            Err(ProductSdoAccessPolicyError::CoeUnavailable { position: 0 })
        );
        assert_eq!(
            product.startup_profiles().unwrap()[0].mailbox_requirement,
            esop_ethercat_core::StartupMailboxRequirement::Mailbox
        );
        let slave = &mut product.slaves[0];
        slave.mailbox_capability = ProductMailboxCapability::None;
        slave.mailbox_config = MailboxConfig::new(0, 0, 0, 0);
        slave.mailbox_send_sync_manager = 0;
        slave.mailbox_send_control_byte = 0;
        slave.mailbox_receive_sync_manager = MailboxReceiveSyncManager::new(0, 0, 0, 0);
        let profiles = product.startup_profiles().unwrap();
        assert_eq!(
            profiles[0].mailbox_requirement,
            esop_ethercat_core::StartupMailboxRequirement::Absent
        );
        assert_eq!(profiles[0].expected_mailbox, None);
        assert!(
            product
                .build_generated_pdo_configuration_batch::<0, 0>()
                .unwrap()
                .is_empty()
        );
        let procbuf = ProcBuf::<1, 0, 1, 8>::new(7, 11);
        assert!(activate(&product, &[observed()], &procbuf).is_ok());
        product.slaves[0].pdo_configuration = ProductPdoConfiguration::Configurable;
        assert!(matches!(
            product.startup_profiles(),
            Err(ProductStartupError::MailboxPolicy {
                error: ProductMailboxPolicyError::CapabilityMismatch,
                ..
            })
        ));
    }

    #[test]
    fn product_sdo_policy_is_typed_and_activation_rejects_tampering() {
        let mut product = config();
        assert_eq!(
            product.sdo_access_policy(0),
            Ok(SdoAccessPolicy::new(false))
        );
        assert_eq!(
            product.sdo_access_policy(9),
            Err(ProductSdoAccessPolicyError::UnknownSlave { position: 9 })
        );

        product.slaves[0].coe_complete_access_supported = true;
        product.slaves[0].coe_complete_access_enabled = true;
        assert_eq!(product.sdo_access_policy(0), Ok(SdoAccessPolicy::new(true)));

        product.slaves[0].coe_complete_access_supported = false;
        assert_eq!(
            product.sdo_access_policy(0),
            Err(ProductSdoAccessPolicyError::CompleteAccessEnabledWithoutSupport { position: 0 })
        );
        let procbuf = ProcBuf::<1, 0, 1, 8>::new(7, 11);
        assert!(matches!(
            activate(&product, &[observed()], &procbuf),
            Err(ProductActivationError::SdoAccessPolicy(
                ProductSdoAccessPolicyError::CompleteAccessEnabledWithoutSupport { position: 0 }
            ))
        ));
    }

    #[test]
    fn requesting_id_policy_is_rebuilt_and_activation_rejects_tampering() {
        let mut product = config();
        let profiles = product.startup_profiles().unwrap();
        assert_eq!(profiles[0].expected_requesting_id, None);

        product.slaves[0].requesting_id_supported = true;
        product.slaves[0].requesting_id = Some(0x0041);
        let profiles = product.startup_profiles().unwrap();
        assert_eq!(profiles[0].expected_requesting_id, Some(0x0041));

        product.slaves[0].requesting_id_supported = false;
        assert_eq!(
            product.startup_profiles(),
            Err(ProductStartupError::RequestingId(
                ProductRequestingIdError::EnabledWithoutSupport { position: 0 }
            ))
        );
        let procbuf = ProcBuf::<1, 0, 1, 8>::new(7, 11);
        assert!(matches!(
            activate(&product, &[observed()], &procbuf),
            Err(ProductActivationError::RequestingId(
                ProductRequestingIdError::EnabledWithoutSupport { position: 0 }
            ))
        ));
    }

    #[test]
    fn product_sdo_information_plan_is_typed_and_fails_closed() {
        const VALID: SdoInformationExpectation = SdoInformationExpectation {
            slave_position: 0,
            index: 0x6040,
            subindex: 0,
            data_type: CanopenDataType::Unsigned16,
            bit_length: 16,
            required_access: SdoInformationRequiredAccess::RX_PDO_ENTRY,
        };
        static VALID_PLAN: [SdoInformationExpectation; 2] = [
            VALID,
            SdoInformationExpectation {
                index: 0x6041,
                required_access: SdoInformationRequiredAccess::TX_PDO_ENTRY,
                ..VALID
            },
        ];
        static WRONG_OWNER: [SdoInformationExpectation; 1] = [SdoInformationExpectation {
            slave_position: 1,
            ..VALID
        }];
        static INVALID: [SdoInformationExpectation; 1] = [SdoInformationExpectation {
            index: 0,
            bit_length: 0,
            required_access: SdoInformationRequiredAccess::from_raw(0),
            ..VALID
        }];
        static DUPLICATE: [SdoInformationExpectation; 2] = [VALID, VALID];
        static OVER_CAPACITY: [SdoInformationExpectation; MAX_PRODUCT_SDO_INFORMATION_ENTRIES + 1] =
            [VALID; MAX_PRODUCT_SDO_INFORMATION_ENTRIES + 1];

        let mut product = config();
        assert_eq!(
            product.sdo_information_plan(0),
            Ok(ProductSdoInformationPlan {
                policy: SdoInformationPolicy::new(false),
                expectations: &[],
            })
        );
        assert_eq!(
            product.sdo_information_plan(9),
            Err(ProductSdoInformationError::UnknownSlave { position: 9 })
        );

        product.slaves[0].coe_sdo_information_supported = true;
        product.slaves[0].coe_sdo_information_enabled = true;
        product.slaves[0].sdo_information_expectations = &VALID_PLAN;
        assert_eq!(
            product.sdo_information_plan(0),
            Ok(ProductSdoInformationPlan {
                policy: SdoInformationPolicy::new(true),
                expectations: &VALID_PLAN,
            })
        );

        product.slaves[0].coe_sdo_information_supported = false;
        assert_eq!(
            product.sdo_information_plan(0),
            Err(ProductSdoInformationError::EnabledWithoutSupport { position: 0 })
        );
        let procbuf = ProcBuf::<1, 0, 1, 8>::new(7, 11);
        assert!(matches!(
            activate(&product, &[observed()], &procbuf),
            Err(ProductActivationError::SdoInformation(
                ProductSdoInformationError::EnabledWithoutSupport { position: 0 }
            ))
        ));

        product.slaves[0].coe_sdo_information_supported = true;
        product.slaves[0].coe_sdo_information_enabled = false;
        assert_eq!(
            product.sdo_information_plan(0),
            Err(ProductSdoInformationError::DisabledPlanNotEmpty { position: 0 })
        );

        product.slaves[0].coe_sdo_information_enabled = true;
        product.slaves[0].sdo_information_expectations = &[];
        assert_eq!(
            product.sdo_information_plan(0),
            Err(ProductSdoInformationError::EnabledPlanEmpty { position: 0 })
        );

        product.slaves[0].sdo_information_expectations = &WRONG_OWNER;
        assert_eq!(
            product.sdo_information_plan(0),
            Err(ProductSdoInformationError::WrongOwner {
                position: 0,
                entry: 0,
                actual: 1,
            })
        );

        product.slaves[0].sdo_information_expectations = &INVALID;
        assert_eq!(
            product.sdo_information_plan(0),
            Err(ProductSdoInformationError::InvalidExpectation {
                position: 0,
                entry: 0,
            })
        );

        product.slaves[0].sdo_information_expectations = &DUPLICATE;
        assert_eq!(
            product.sdo_information_plan(0),
            Err(
                ProductSdoInformationError::DuplicateOrUnorderedExpectation {
                    position: 0,
                    entry: 1,
                }
            )
        );

        product.slaves[0].sdo_information_expectations = &OVER_CAPACITY;
        assert_eq!(
            product.sdo_information_plan(0),
            Err(ProductSdoInformationError::CapacityExceeded {
                position: 0,
                count: MAX_PRODUCT_SDO_INFORMATION_ENTRIES + 1,
            })
        );
    }

    #[test]
    fn product_profiles_drive_startup_without_heap_or_parallel_config() {
        let mut config = config();
        let timeouts = AlTransitionTimeouts::new(11, 22, 33, 44);
        let mut op_only = OpOnlySyncManagerProfile::new();
        op_only
            .add(
                2,
                esop_ethercat_core::SYNC_MANAGER_OP_ONLY_FLAG
                    | esop_ethercat_core::SYNC_MANAGER_ENABLE_FLAG,
            )
            .unwrap();
        config.slaves[0].transition_timeouts = timeouts;
        config.slaves[0].op_only_outputs = op_only;
        config.slaves[0].requesting_id_supported = true;
        config.slaves[0].requesting_id = Some(0x0041);
        config.slaves[0].dc_required = true;
        config.slaves[0].dc_reference_clock = true;
        config.slaves[0].sii_dc_mode = Some(SiiDcModeExpectation {
            name: "DcSync",
            mode: SiiDcMode {
                cycle_time0_ns: 1_000_000,
                shift_time0_ns: 0,
                shift_time1_ns: 0,
                sync1_cycle_factor: 0,
                assign_activate: 0x0300,
                sync0_cycle_factor: 1,
            },
        });
        config.slaves[0].dc_sync_timing = Some(DcSyncTiming {
            cycle_time0_ns: 1_000_000,
            cycle_time1_ns: 0,
            shift_time0_ns: 0,
            assign_activate: 0x0300,
        });

        let dc_sync_plan = config.dc_sync_plan().unwrap();
        assert_eq!(dc_sync_plan.reference_position(), Some(0));
        assert_eq!(dc_sync_plan.entries().len(), 1);
        assert_eq!(
            dc_sync_plan.entries()[0],
            DcSyncPlanEntry {
                position: 0,
                station_address: 0x1000,
                timing: config.slaves[0].dc_sync_timing.unwrap(),
            }
        );

        let profiles = config.startup_profiles().unwrap();
        assert_eq!(profiles[0].position, 0);
        assert_eq!(
            profiles[0].dc_requirement,
            StartupDcRequirement::ReferenceClock
        );
        assert_eq!(profiles[0].transition_timeouts, timeouts);
        assert_eq!(profiles[0].op_only_outputs, op_only);
        assert_eq!(profiles[0].expected_requesting_id, Some(0x0041));
        assert_eq!(profiles[0].expected_dc_mode, config.slaves[0].sii_dc_mode);
        assert_eq!(
            profiles[0].expected_mailbox,
            Some(config.slaves[0].mailbox_config)
        );
        let signature = profiles[0].expected_sii.unwrap();
        assert_eq!(signature.sync_manager_count(), 4);
        assert_eq!(signature.enabled_sync_managers(), 0x000f);
        assert_eq!(signature.op_only_sync_managers(), 1 << 2);
        assert_eq!(signature.fmmu_count(), 2);
        assert_eq!(signature.rx_pdo_count(), 1);
        assert_eq!(signature.tx_pdo_count(), 1);
        assert_eq!(signature.rx_entry_count(), 3);
        assert_eq!(signature.tx_entry_count(), 5);

        let mut startup = StartupController::<1>::new(0x1000);
        config
            .start_startup(
                &mut startup,
                7,
                0,
                StartupConfig::new(esop_ethercat_core::EthercatState::Op),
            )
            .unwrap();
        assert_eq!(startup.phase(), esop_ethercat_core::StartupPhase::Scanning);
        assert!(matches!(
            startup.next_action(1).unwrap(),
            Some(esop_ethercat_core::StartupAction::Scan(_))
        ));
    }

    #[test]
    fn product_builds_watchdog_plan_and_rejects_invalid_static_values() {
        let product = config();
        assert!(product.watchdog_plan().unwrap().is_empty());

        let mut configured = config();
        configured.slaves[0].watchdog = Some(EscWatchdogConfig::new(Some(2500), Some(100)));
        let plan = configured.watchdog_plan().unwrap();
        assert_eq!(plan.entries().len(), 1);
        assert_eq!(
            plan.entries()[0],
            WatchdogPlanEntry {
                position: 0,
                station_address: 0x1000,
                config: EscWatchdogConfig::new(Some(2500), Some(100)),
            }
        );

        configured.slaves[0].watchdog = Some(EscWatchdogConfig::new(Some(0), None));
        assert_eq!(
            configured.startup_profiles(),
            Err(ProductStartupError::InvalidWatchdogConfig {
                position: 0,
                error: EscWatchdogConfigError::ZeroDivider,
            })
        );
    }

    #[test]
    fn product_rejects_op_only_without_matching_rxpdo() {
        let mut config = config();
        let mut op_only = OpOnlySyncManagerProfile::new();
        op_only
            .add(4, esop_ethercat_core::SYNC_MANAGER_OP_ONLY_FLAG)
            .unwrap();
        config.slaves[0].op_only_outputs = op_only;
        assert_eq!(
            config.startup_profiles(),
            Err(ProductStartupError::OpOnlyOutputMissingRxPdo {
                position: 0,
                sync_manager: 4,
            })
        );
    }

    #[test]
    fn product_rejects_invalid_dc_reference_policy_before_profile_building() {
        let mut invalid = config();
        invalid.slaves[0].dc_reference_clock = true;
        assert_eq!(
            invalid.startup_profiles(),
            Err(ProductStartupError::DcReferenceRequiresRequired { position: 0 })
        );

        let base = config();
        let second = ProductSlaveConfig {
            position: 1,
            station_address: 0x1001,
            dc_required: true,
            dc_reference_clock: true,
            sii_dc_mode: Some(SiiDcModeExpectation {
                name: "DcSync",
                mode: SiiDcMode {
                    cycle_time0_ns: 1_000_000,
                    shift_time0_ns: 0,
                    shift_time1_ns: 0,
                    sync1_cycle_factor: 0,
                    assign_activate: 0x0300,
                    sync0_cycle_factor: 1,
                },
            }),
            dc_sync_timing: Some(DcSyncTiming {
                cycle_time0_ns: 1_000_000,
                cycle_time1_ns: 0,
                shift_time0_ns: 0,
                assign_activate: 0x0300,
            }),
            ..base.slaves[0]
        };
        let mut first = base.slaves[0];
        first.dc_required = true;
        first.dc_reference_clock = true;
        first.sii_dc_mode = second.sii_dc_mode;
        first.dc_sync_timing = second.dc_sync_timing;
        let duplicate = StaticProductConfig {
            metadata: base.metadata,
            procbuf_layout: base.procbuf_layout,
            slaves: [first, second],
            domains: base.domains,
            pdos: base.pdos,
            datagrams: base.datagrams,
            slave_copies: base.slave_copies,
            axes: base.axes,
        };
        assert_eq!(
            duplicate.startup_profiles(),
            Err(ProductStartupError::MultipleDcReferenceClocks {
                first_position: 0,
                second_position: 1,
            })
        );
    }

    #[test]
    fn product_requires_dc_mode_selection_to_match_dc_policy() {
        let mut missing = config();
        missing.slaves[0].dc_required = true;
        assert_eq!(
            missing.startup_profiles(),
            Err(ProductStartupError::DcModeRequired { position: 0 })
        );

        let mut unexpected = config();
        unexpected.slaves[0].sii_dc_mode = Some(SiiDcModeExpectation {
            name: "DcSync",
            mode: SiiDcMode {
                cycle_time0_ns: 1_000_000,
                shift_time0_ns: 0,
                shift_time1_ns: 0,
                sync1_cycle_factor: 0,
                assign_activate: 0x0300,
                sync0_cycle_factor: 1,
            },
        });
        assert_eq!(
            unexpected.startup_profiles(),
            Err(ProductStartupError::UnexpectedDcMode { position: 0 })
        );
    }

    #[test]
    fn product_dc_sync_plan_rebuilds_and_rejects_tampered_timing() {
        let mut config = config();
        config.slaves[0].dc_required = true;
        config.slaves[0].dc_reference_clock = true;
        config.slaves[0].sii_dc_mode = Some(SiiDcModeExpectation {
            name: "DcSync",
            mode: SiiDcMode {
                cycle_time0_ns: 0,
                shift_time0_ns: 25,
                shift_time1_ns: 0,
                sync1_cycle_factor: 0,
                assign_activate: 0x0300,
                sync0_cycle_factor: 2,
            },
        });
        assert_eq!(
            config.dc_sync_plan(),
            Err(ProductStartupError::DcSyncTimingRequired { position: 0 })
        );

        config.slaves[0].dc_sync_timing = Some(DcSyncTiming {
            cycle_time0_ns: 1_000_000,
            cycle_time1_ns: 0,
            shift_time0_ns: 25,
            assign_activate: 0x0300,
        });
        assert_eq!(
            config.startup_profiles(),
            Err(ProductStartupError::DcSyncTimingMismatch { position: 0 })
        );

        config.slaves[0].dc_sync_timing = Some(DcSyncTiming {
            cycle_time0_ns: 2_000_000,
            cycle_time1_ns: 0,
            shift_time0_ns: 25,
            assign_activate: 0x0300,
        });
        let plan = config.dc_sync_plan().unwrap();
        assert_eq!(plan.entries()[0].timing.cycle_time0_ns, 2_000_000);

        config.slaves[0].dc_reference_clock = false;
        assert_eq!(
            config.dc_sync_plan(),
            Err(ProductStartupError::DcSyncReferenceRequired)
        );
    }

    #[test]
    fn product_rejects_invalid_sii_masks_and_non_contiguous_pdo_groups() {
        let mut empty = config();
        empty.pdos = &[];
        assert_eq!(
            empty.startup_profiles(),
            Err(ProductStartupError::EmptyPdoMapping { position: 0 })
        );

        let mut invalid_mask = config();
        invalid_mask.slaves[0].sii_enabled_sync_managers = 1 << 4;
        assert_eq!(
            invalid_mask.startup_profiles(),
            Err(ProductStartupError::SiiConfiguration {
                position: 0,
                error: SiiConfigurationSignatureError::EnabledSyncManagerOutOfRange,
            })
        );

        let mut pdos = PDOS;
        pdos[2].assignment_index = 0x1601;
        pdos[3].assignment_index = 0x1600;
        pdos[3].sync_manager = 2;
        pdos[3].request.direction = PdoDirection::Rx;
        let mut non_contiguous = config();
        non_contiguous.slaves[0].sii_fmmu_count = 0;
        non_contiguous.pdos = &pdos;
        assert_eq!(
            non_contiguous.startup_profiles(),
            Err(ProductStartupError::NonContiguousPdoGroup {
                position: 0,
                direction: PdoDirection::Rx,
                assignment_index: 0x1600,
                sync_manager: 2,
            })
        );
    }

    #[test]
    fn product_rejects_invalid_or_incompatible_fmmu_profiles() {
        let mut invalid_count = config();
        invalid_count.slaves[0].sii_fmmu_count = (MAX_SII_FMMU_USAGES + 1) as u8;
        assert_eq!(
            invalid_count.startup_profiles(),
            Err(ProductStartupError::InvalidFmmuCount {
                position: 0,
                count: 17,
            })
        );

        let mut rx_mismatch = config();
        rx_mismatch.slaves[0].sii_fmmu_usages[0] = SiiFmmuUsage::Inputs;
        assert_eq!(
            rx_mismatch.startup_profiles(),
            Err(ProductStartupError::FmmuUsageMismatch {
                position: 0,
                index: 0,
                expected: SiiFmmuUsage::Outputs,
                actual: Some(SiiFmmuUsage::Inputs),
            })
        );

        let mut tx_mismatch = config();
        tx_mismatch.slaves[0].sii_fmmu_usages[1] = SiiFmmuUsage::SyncManagerStatus;
        assert_eq!(
            tx_mismatch.startup_profiles(),
            Err(ProductStartupError::FmmuUsageMismatch {
                position: 0,
                index: 1,
                expected: SiiFmmuUsage::Inputs,
                actual: Some(SiiFmmuUsage::SyncManagerStatus),
            })
        );

        let mut missing = config();
        missing.slaves[0].sii_fmmu_count = 1;
        assert_eq!(
            missing.startup_profiles(),
            Err(ProductStartupError::FmmuUsageMismatch {
                position: 0,
                index: 1,
                expected: SiiFmmuUsage::Inputs,
                actual: None,
            })
        );
    }

    #[test]
    fn product_rejects_invalid_startup_mailbox_before_startup_mutation() {
        let mut config = config();
        config.slaves[0].mailbox_config = MailboxConfig::new(0, 32, 0x1100, 32);
        assert_eq!(
            config.startup_profiles(),
            Err(ProductStartupError::InvalidMailboxConfig {
                position: 0,
                error: MailboxConfigError::AddressZero(MailboxDirection::Send),
            })
        );

        let mut startup = StartupController::<1>::new(0x1000);
        assert_eq!(
            config.start_startup(
                &mut startup,
                7,
                0,
                StartupConfig::new(esop_ethercat_core::EthercatState::Op),
            ),
            Err(ProductStartupError::InvalidMailboxConfig {
                position: 0,
                error: MailboxConfigError::AddressZero(MailboxDirection::Send),
            })
        );
        assert_eq!(startup.phase(), esop_ethercat_core::StartupPhase::Idle);
    }

    #[test]
    fn identity_procbuf_and_topology_mismatches_fail_before_activation() {
        let procbuf = ProcBuf::<1, 0, 1, 8>::new(7, 11);
        let product = config();
        assert!(matches!(
            product.activate::<0, 8, 8, 2, 4, 2, 2>([0; 32], &[observed()], &procbuf, 11),
            Err(ProductActivationError::ConfigHashMismatch)
        ));
        assert!(activate(&product, &[observed()], &procbuf).is_ok());
        assert!(matches!(
            product.activate::<0, 8, 8, 2, 4, 2, 2>([0xA5; 32], &[observed()], &procbuf, 12),
            Err(ProductActivationError::ProcBufHeader(
                ProcBufHeaderError::BootIdMismatch
            ))
        ));

        let mut wrong = observed();
        wrong.identity.product_code = 99;
        assert!(matches!(
            activate(&product, &[wrong], &procbuf),
            Err(ProductActivationError::SlaveIdentityMismatch { position: 0 })
        ));
        assert!(matches!(
            activate(&product, &[], &procbuf),
            Err(ProductActivationError::SlaveCountMismatch {
                expected: 1,
                actual: 0
            })
        ));
    }

    #[test]
    fn generated_domain_and_axis_contracts_fail_closed() {
        let procbuf = ProcBuf::<1, 0, 1, 8>::new(7, 11);

        let mut wrong_domain = config();
        wrong_domain.domains[0].expected_wkc = 3;
        assert!(matches!(
            activate(&wrong_domain, &[observed()], &procbuf),
            Err(ProductActivationError::DomainEvidenceMismatch { domain_id: 0 })
        ));

        let mut wrong_axis = config();
        wrong_axis.axes[0].mode = OperatingMode::Cst;
        assert!(matches!(
            activate(&wrong_axis, &[observed()], &procbuf),
            Err(ProductActivationError::AxisPdo { axis: 0, .. })
        ));

        let mut wrong_policy = config();
        wrong_policy.axes[0].policy.max_velocity_radians_per_second = 0.0;
        assert!(matches!(
            activate(&wrong_policy, &[observed()], &procbuf),
            Err(ProductActivationError::AxisPolicy { axis: 0, .. })
        ));
    }

    #[test]
    fn product_pdo_plan_disables_assignments_before_mapping_and_republishes_them() {
        let startup = config().build_pdo_startup_plan::<18>(0).unwrap();
        assert_eq!(startup.station_address(), 0x1000);
        let writes = startup.plan().writes();
        assert_eq!(writes.len(), 18);

        assert_eq!(writes[0], PdoSdoWrite::new(0x1C12, 0, &[0]).unwrap());
        assert_eq!(writes[1], PdoSdoWrite::new(0x1600, 0, &[0]).unwrap());
        assert_eq!(
            writes[2],
            PdoSdoWrite::new(0x1600, 1, &0x6040_0010u32.to_le_bytes()).unwrap()
        );
        assert_eq!(writes[5], PdoSdoWrite::new(0x1600, 0, &[3]).unwrap());
        assert_eq!(
            writes[6],
            PdoSdoWrite::new(0x1C12, 1, &0x1600u16.to_le_bytes()).unwrap()
        );
        assert_eq!(writes[7], PdoSdoWrite::new(0x1C12, 0, &[1]).unwrap());

        assert_eq!(writes[8], PdoSdoWrite::new(0x1C13, 0, &[0]).unwrap());
        assert_eq!(writes[9], PdoSdoWrite::new(0x1A00, 0, &[0]).unwrap());
        assert_eq!(
            writes[10],
            PdoSdoWrite::new(0x1A00, 1, &0x6041_0010u32.to_le_bytes()).unwrap()
        );
        assert_eq!(writes[15], PdoSdoWrite::new(0x1A00, 0, &[5]).unwrap());
        assert_eq!(
            writes[16],
            PdoSdoWrite::new(0x1C13, 1, &0x1A00u16.to_le_bytes()).unwrap()
        );
        assert_eq!(writes[17], PdoSdoWrite::new(0x1C13, 0, &[1]).unwrap());
    }

    #[test]
    fn product_builds_bounded_reconfigure_plan_from_retained_identity() {
        let retained_identity = SlaveIdentity {
            serial: 99,
            ..IDENTITY
        };
        let plan = config()
            .build_reconfigure_slave_plan::<0, 0, 18>(0, retained_identity, MappingTable::new())
            .unwrap();
        assert_eq!(plan.position, 0);
        assert_eq!(plan.station_address, 0x1000);
        assert_eq!(plan.identity, retained_identity);
        assert_eq!(plan.mailbox, Some(config().slaves[0].mailbox_config));
        assert_eq!(plan.pdo.writes().len(), 18);
        assert_eq!(plan.watchdog, None);
        assert!(!plan.dc_clock_required);
        assert!(!plan.dc_sync_required);

        let wrong_identity = SlaveIdentity {
            product_code: 99,
            ..retained_identity
        };
        assert_eq!(
            config().build_reconfigure_slave_plan::<0, 0, 18>(
                0,
                wrong_identity,
                MappingTable::new(),
            ),
            Err(ProductReconfigurePlanError::IdentityMismatch { position: 0 })
        );
        assert_eq!(
            config().build_reconfigure_slave_plan::<0, 0, 18>(
                99,
                retained_identity,
                MappingTable::new(),
            ),
            Err(ProductReconfigurePlanError::UnknownSlave { position: 99 })
        );
        assert!(matches!(
            config().build_reconfigure_slave_plan::<0, 0, 17>(
                0,
                retained_identity,
                MappingTable::new(),
            ),
            Err(ProductReconfigurePlanError::Pdo(ProductPdoPlanError::Plan(
                PdoConfigPlanError::CapacityExceeded
            )))
        ));
    }

    #[test]
    fn product_pdo_plan_rejects_invalid_generated_metadata() {
        assert!(matches!(
            config().build_pdo_startup_plan::<18>(99),
            Err(ProductPdoPlanError::UnknownSlave { position: 99 })
        ));
        assert!(matches!(
            config().build_pdo_startup_plan::<17>(0),
            Err(ProductPdoPlanError::Plan(
                PdoConfigPlanError::CapacityExceeded
            ))
        ));

        let mut wrong_domain_entries = PDOS;
        wrong_domain_entries[0].domain_id = 1;
        let mut wrong_domain = config();
        wrong_domain.pdos = &wrong_domain_entries;
        assert!(matches!(
            wrong_domain.build_pdo_startup_plan::<18>(0),
            Err(ProductPdoPlanError::PdoDomainMismatch { pdo_index: 0 })
        ));

        let mut wrong_sync_entries = PDOS;
        wrong_sync_entries[0].sync_manager = 16;
        let mut wrong_sync = config();
        wrong_sync.pdos = &wrong_sync_entries;
        assert!(matches!(
            wrong_sync.build_pdo_startup_plan::<18>(0),
            Err(ProductPdoPlanError::InvalidSyncManager {
                pdo_index: 0,
                sync_manager: 16,
            })
        ));

        let mut inconsistent_sync_entries = PDOS;
        inconsistent_sync_entries[1].sync_manager = 3;
        let mut inconsistent_sync = config();
        inconsistent_sync.pdos = &inconsistent_sync_entries;
        assert!(matches!(
            inconsistent_sync.build_pdo_startup_plan::<18>(0),
            Err(ProductPdoPlanError::MappingSyncManagerMismatch {
                mapping_index: 0x1600,
                expected: 2,
                actual: 3,
            })
        ));

        let mut inconsistent_direction_entries = PDOS;
        inconsistent_direction_entries[1].request.direction = PdoDirection::Tx;
        let mut inconsistent_direction = config();
        inconsistent_direction.pdos = &inconsistent_direction_entries;
        assert!(matches!(
            inconsistent_direction.build_pdo_startup_plan::<18>(0),
            Err(ProductPdoPlanError::MappingDirectionMismatch {
                mapping_index: 0x1600,
                expected: PdoDirection::Rx,
                actual: PdoDirection::Tx,
            })
        ));
    }

    #[test]
    fn product_pdo_plan_enforces_shared_fixed_scratch_capacity() {
        let mut entries =
            [pdo(0x6040, PdoDirection::Rx, 0, 16, false); MAX_PRODUCT_PDO_ENTRIES_PER_DOMAIN + 1];
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.assignment_index = 0x1600 + index as u16;
        }
        let mut product = config();
        product.pdos = &entries;

        assert!(matches!(
            product.build_pdo_startup_plan::<1024>(0),
            Err(ProductPdoPlanError::PdoCapacityExceeded { position: 0 })
        ));
    }

    #[test]
    fn product_pdo_plan_rejects_more_than_255_mappings_per_sync_manager() {
        let mut entries = [pdo(0x6040, PdoDirection::Rx, 0, 16, false); u8::MAX as usize + 1];
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.assignment_index = 0x1600 + index as u16;
        }
        let mut product = config();
        product.pdos = &entries;

        assert!(matches!(
            product.build_pdo_startup_plan::<2048>(0),
            Err(ProductPdoPlanError::Plan(
                PdoConfigPlanError::CountOutOfBounds
            ))
        ));
    }
}
