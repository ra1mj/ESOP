use esop_ethercat_core::{
    ControlError, DcCyclicError, DcLockState, EthercatPort, EthercatState, ExplicitRecoveryKind,
    ExplicitRecoveryPhase, ReconfigureSlavePhase, RescanPhase, SdoAccess, SdoError,
    SdoRequestError, SdoRequestPhase, StartupPhase, StateRequestPhase,
};
use esop_ethercat_sim::{Fault, SimError, SlaveConfig, SlaveKind, VirtualBus, fixtures};
use esop_lifecycle_guard::{LifecycleState, MotionPermit};
use esop_master_runtime::{
    CycleInputs, DEFAULT_REGISTER_DATAGRAM_INDEX, MasterDcSyncWindow, MasterRuntime,
    MasterRuntimeConfig, MasterShutdownError, MasterShutdownStatus, MasterStartup,
    MasterStartupConfig, MasterStartupError, MasterStartupPhase,
};
use esop_procbuf::{ProcBuf, ProcBufDimensions, describe_layout};
use esop_product_config::{
    AlTransitionTimeouts, Command, DomainConfig, DomainDatagramSpec, MailboxConfig,
    MailboxReceiveSyncManager, OpOnlySyncManagerProfile, PdoDirection, PdoRegistrationRequest,
    ProductDatagramConfig, ProductDomainConfig, ProductMailboxCapability, ProductMetadata,
    ProductPdoConfig, ProductPdoConfiguration, ProductSlaveConfig, ProductSlaveKind, SiiFmmuUsage,
    SlaveIdentity, StaticProductConfig,
};
use esop_profile_cia402::{Cia402Target, DriveState};

mod r0_r2_csp {
    include!("../../../config/examples/sim-r0-r2/expected/csp/esop_product_config.rs");
}

mod q1_load {
    include!("../../../config/examples/sim-r0-r2-load/q1/expected/esop_product_config.rs");
}

const UNUSED_FMMUS: [SiiFmmuUsage; 16] = [SiiFmmuUsage::Unused; 16];

fn fmmu_usages(outputs_inputs_status: &[SiiFmmuUsage]) -> [SiiFmmuUsage; 16] {
    let mut usages = UNUSED_FMMUS;
    for (dst, src) in usages.iter_mut().zip(outputs_inputs_status.iter().copied()) {
        *dst = src;
    }
    usages
}

/// Device-owned SII ROM for a pure static IO slave without CoE/mailbox or DC:
/// - Vendor 0xe500, Product 0x7020, Rev 1
/// - Words 0x1c..=0x20 are zero (no mailbox)
/// - FMMU0 = Outputs, FMMU1 = Inputs
/// - SM0 (0x1000, len 1, ctrl 0x24, enable 1) = RxPDO 0x1600:
///   0x7000:01 (1 bit), 0x7000:02 (3 bits), 0x7000:03 (4 bits) -> 8 bits
/// - SM1 (0x1100, len 1, ctrl 0x20, enable 1) = TxPDO 0x1a00:
///   0x6000:01 (1 bit), 0x6000:02 (3 bits), 0x6000:03 (4 bits) -> 8 bits
static PURE_BIT_IO_SII: [u16; 160] = {
    let mut rom = [0u16; 160];
    rom[0x08] = 0xe500;
    rom[0x0a] = 0x7020;
    rom[0x0c] = 0x0001;
    let stream: &[u16] = &[
        // Category 0x0028 FMMU: 2 bytes (Outputs=1, Inputs=2) -> 1 word
        0x0028, 0x0001, 0x0201, // Category 0x0029 SyncM: 2 entries * 4 words = 8 words
        0x0029, 0x0008, 0x1000, 0x0001, 0x0024, 0x0001, // SM0 RxPDO 1 byte
        0x1100, 0x0001, 0x0020, 0x0001, // SM1 TxPDO 1 byte
        // Category 0x0033 RxPDO (51): header(4 words) + 3 entries(12 words) = 16 words
        0x0033, 0x0010, 0x1600, 0x0003, 0x0000, 0x0000, // PDO 0x1600, SM=0, 3 entries
        0x7000, 0x0001, 0x0001, 0x0000, // 1 bit
        0x7000, 0x0002, 0x0003, 0x0000, // 3 bits
        0x7000, 0x0003, 0x0004, 0x0000, // 4 bits
        // Category 0x0032 TxPDO (50): header(4 words) + 3 entries(12 words) = 16 words
        0x0032, 0x0010, 0x1a00, 0x0103, 0x0000, 0x0000, // PDO 0x1a00, SM=1, 3 entries
        0x6000, 0x0001, 0x0001, 0x0000, // 1 bit
        0x6000, 0x0002, 0x0003, 0x0000, // 3 bits
        0x6000, 0x0003, 0x0004, 0x0000, // 4 bits
        0xffff,
    ];
    let mut i = 0;
    while i < stream.len() {
        rom[0x40 + i] = stream[i];
        i += 1;
    }
    rom
};

/// Device-owned SII ROM for an Assignment-only CoE IO slave:
/// - Vendor 0xe500, Product 0x7011, Rev 1
/// - CoE mailbox on SM0 (0x1200/32) & SM1 (0x1300/32)
/// - Default SII RxPDO 0x1600 (SM=2, 16-bit 0x7000:01) AND selectable Fixed RxPDO 0x1601 (SM=0xff, 16-bit 0x7000:01)
/// - TxPDO 0x1a01 (SM=3, 16-bit 0x6000:01)
static ASSIGNMENT_IO_SII: [u16; 160] = {
    let mut rom = [0u16; 160];
    rom[0x08] = 0xe500;
    rom[0x0a] = 0x7011;
    rom[0x0c] = 0x0001;
    rom[0x1c] = 0x1200;
    rom[0x1d] = 0x0020;
    rom[0x1e] = 0x1300;
    rom[0x1f] = 0x0020;
    rom[0x20] = 0x0004;
    let stream: &[u16] = &[
        0x0028, 0x0001, 0x0201, 0x0029, 0x0010, 0x1200, 0x0020, 0x0026, 0x0001, 0x1300, 0x0020,
        0x0022, 0x0001, 0x1400, 0x0002, 0x0024, 0x0001, 0x1500, 0x0002, 0x0020, 0x0001,
        // Fixed RxPDO 0x1601 on SM2
        0x0033, 0x0008, 0x1601, 0x0201, 0x0000, 0x0000, 0x7000, 0x0001, 0x0010, 0x0000,
        // Fixed TxPDO 0x1a01 on SM3
        0x0032, 0x0008, 0x1a01, 0x0301, 0x0000, 0x0000, 0x6000, 0x0001, 0x0010, 0x0000, 0xffff,
    ];
    let mut i = 0;
    while i < stream.len() {
        rom[0x40 + i] = stream[i];
        i += 1;
    }
    rom
};

#[test]
fn pure_io_without_coe_or_dc_transfers_non_byte_aligned_bit_pdos() {
    static PDOS: [ProductPdoConfig; 6] = [
        ProductPdoConfig {
            domain_id: 0,
            assignment_index: 0x1600,
            sync_manager: 0,
            fixed: true,
            bit_offset: 0,
            request: PdoRegistrationRequest::new(0, 0x7000, 1, PdoDirection::Rx, 1, false),
        },
        ProductPdoConfig {
            domain_id: 0,
            assignment_index: 0x1600,
            sync_manager: 0,
            fixed: true,
            bit_offset: 1,
            request: PdoRegistrationRequest::new(0, 0x7000, 2, PdoDirection::Rx, 3, false),
        },
        ProductPdoConfig {
            domain_id: 0,
            assignment_index: 0x1600,
            sync_manager: 0,
            fixed: true,
            bit_offset: 4,
            request: PdoRegistrationRequest::new(0, 0x7000, 3, PdoDirection::Rx, 4, false),
        },
        ProductPdoConfig {
            domain_id: 0,
            assignment_index: 0x1a00,
            sync_manager: 1,
            fixed: true,
            bit_offset: 8,
            request: PdoRegistrationRequest::new(0, 0x6000, 1, PdoDirection::Tx, 1, false),
        },
        ProductPdoConfig {
            domain_id: 0,
            assignment_index: 0x1a00,
            sync_manager: 1,
            fixed: true,
            bit_offset: 9,
            request: PdoRegistrationRequest::new(0, 0x6000, 2, PdoDirection::Tx, 3, false),
        },
        ProductPdoConfig {
            domain_id: 0,
            assignment_index: 0x1a00,
            sync_manager: 1,
            fixed: true,
            bit_offset: 12,
            request: PdoRegistrationRequest::new(0, 0x6000, 3, PdoDirection::Tx, 4, false),
        },
    ];
    static DATAGRAMS: [ProductDatagramConfig; 2] = [
        ProductDatagramConfig {
            domain_id: 0,
            spec: DomainDatagramSpec::new(Command::Lwr, 0, 0x1000, 0, 1, 1, false),
        },
        ProductDatagramConfig {
            domain_id: 0,
            spec: DomainDatagramSpec::new(Command::Lrd, 1, 0x1001, 1, 1, 1, true),
        },
    ];

    let layout = describe_layout(ProcBufDimensions {
        axes: 0,
        io_channels: 8,
        domains: 1,
        event_capacity: 16,
    })
    .expect("valid pure-IO ProcBuf layout");

    let product: StaticProductConfig<'_, 1, 1, 0> = StaticProductConfig {
        metadata: ProductMetadata {
            schema_version: "esop.product-runtime.v2",
            product_name: "ESOP pure bit-IO",
            config_sha256: [0x5au8; 32],
            robot_id: 0xe590,
            policy_version: 1,
            base_period_ns: 1_000_000,
            deadline_ns: 800_000,
        },
        procbuf_layout: layout,
        slaves: [ProductSlaveConfig {
            name: "bit_io",
            position: 0,
            station_address: 0x1001,
            domain_id: 0,
            kind: ProductSlaveKind::EthercatIo,
            identity: SlaveIdentity {
                vendor_id: 0xe500,
                product_code: 0x7020,
                revision: 1,
                serial: 0,
            },
            dc_required: false,
            dc_reference_clock: false,
            sii_dc_mode: None,
            dc_sync_timing: None,
            watchdog: None,
            transition_timeouts: AlTransitionTimeouts::new(
                3_000_000_000,
                10_000_000_000,
                5_000_000_000,
                200_000_000,
            ),
            requesting_id_supported: false,
            requesting_id: None,
            coe_complete_access_supported: false,
            coe_complete_access_enabled: false,
            coe_sdo_information_supported: false,
            coe_sdo_information_enabled: false,
            sdo_information_expectations: &[],
            mailbox_capability: ProductMailboxCapability::None,
            pdo_configuration: ProductPdoConfiguration::Fixed,
            pdo_upload_supported: false,
            mailbox_config: MailboxConfig::new(0, 0, 0, 0),
            mailbox_send_sync_manager: 0,
            mailbox_send_control_byte: 0,
            mailbox_receive_sync_manager: MailboxReceiveSyncManager::new(0, 0, 0, 0),
            mapped_mailbox_status: None,
            op_only_outputs: OpOnlySyncManagerProfile::from_raw(0, [0; 16]),
            sii_sync_manager_count: 2,
            sii_enabled_sync_managers: 0x0003,
            sii_fmmu_count: 2,
            sii_fmmu_usages: fmmu_usages(&[SiiFmmuUsage::Outputs, SiiFmmuUsage::Inputs]),
        }],
        domains: [ProductDomainConfig {
            name: "io",
            config: DomainConfig::new(0, 0x1000, 0, 2, 1, 0),
            expected_pdo_count: 6,
            expected_datagram_count: 2,
            expected_wkc: 2,
            input_expected_wkc: 1,
        }],
        pdos: &PDOS,
        datagrams: &DATAGRAMS,
        slave_copies: &[],
        axes: [],
    };

    let mut bus = VirtualBus::<1>::new([SlaveConfig {
        kind: SlaveKind::Io,
        sii: &PURE_BIT_IO_SII,
        serial: 0,
        requesting_id: 0,
        dc: false,
    }])
    .expect("pure-IO virtual bus");

    let boot_id = 0x1001;
    let procbuf = ProcBuf::<0, 8, 1, 16>::new(product.metadata.robot_id, boot_id);
    let invalid = MasterStartupConfig {
        dc_sync_window: Some(MasterDcSyncWindow::new(100)),
        ..MasterStartupConfig::new()
    };
    assert!(matches!(
        MasterStartup::<1, 1, 0, 64, 8>::start::<SimError>(&product, boot_id, 1_000, invalid),
        Err(MasterStartupError::DcCyclic(
            DcCyclicError::InvalidConfiguration
        ))
    ));
    let mut startup = MasterStartup::<1, 1, 0, 64, 8>::start::<esop_ethercat_sim::SimError>(
        &product,
        boot_id,
        1_000,
        MasterStartupConfig::new(),
    )
    .expect("start pure-IO master");

    startup
        .run_until_ready(&mut bus, 4_096, |port, dt| port.advance_by(dt))
        .expect("pure-IO startup reaches OP without CoE or DC");
    assert_eq!(startup.phase(), MasterStartupPhase::Ready);

    let mut ready = startup
        .finish::<4, 64, 8, 16, 16, 4>(&procbuf)
        .expect("activate pure-IO product");
    assert!(!ready.dc_enabled());
    let mut storage = ready
        .build_domain_storage::<64, 4>()
        .expect("domain storage");

    bus.advance_by(1_000_000).expect("advance clock");
    let origin = bus.now_ns();
    let mut runtime = ready
        .bind(
            &mut storage,
            &procbuf,
            &mut bus,
            origin,
            MasterRuntimeConfig::standard(),
        )
        .expect("bind pure-IO runtime");

    runtime
        .write_io_output_pdo_unsigned(0, 1)
        .expect("write 1-bit output");
    runtime
        .write_io_output_pdo_unsigned(1, 0b101)
        .expect("write 3-bit output");
    runtime
        .write_io_output_pdo_unsigned(2, 0b1001)
        .expect("write 4-bit output");

    for cycle in 1..=12u64 {
        let now = origin + cycle * 1_000_000;
        bus.advance_to(now).expect("advance cycle");
        runtime
            .run_cycle(&mut bus, now, CycleInputs::nominal([], true))
            .expect("pure-IO cycle");
    }

    let snap = runtime.snapshot();
    assert!(snap.all_slaves_configured);
    assert!(!snap.dc_enabled);
    assert!(snap.gates_ready);
    assert_eq!(snap.lifecycle_state, LifecycleState::Qualifying);
    assert_eq!(runtime.read_input_pdo_unsigned(3), Ok(1));
    assert_eq!(runtime.read_input_pdo_unsigned(4), Ok(0b101));
    assert_eq!(runtime.read_input_pdo_unsigned(5), Ok(0b1001));
}

#[test]
fn eight_slave_mixed_fixed_assignment_and_configurable_network_runs_motion_and_io() {
    // Debug builds move the full simulator and request pools by value.
    // Use the same stack budget as the 32-slave fixture.
    std::thread::Builder::new()
        .name("mixed-8-slaves".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run_eight_slave_mixed)
        .unwrap()
        .join()
        .unwrap();
}

fn run_eight_slave_mixed() {
    // 8 slaves:
    // - 0, 1: Configurable CiA 402 drives (DC enabled, 0 = ref clock)
    // - 2, 3: Assignment-only CoE IO slaves selecting Fixed PDO 0x1601 + 0x1a01
    // - 4, 5: Fixed CoE IO slaves (no PDO SDO writes)
    // - 6, 7: Pure non-CoE Fixed bit-IO slaves
    let layout = describe_layout(ProcBufDimensions {
        axes: 2,
        io_channels: 16,
        domains: 2,
        event_capacity: 64,
    })
    .expect("mixed 8-slave ProcBuf layout");

    let base_ref = &r0_r2_csp::PRODUCT_CONFIG;
    let drive_0 = base_ref.slaves[0];
    let drive_1 = base_ref.slaves[1];

    let make_assign_io = |name: &'static str, pos: u16| ProductSlaveConfig {
        name,
        position: pos,
        station_address: 0x1001 + pos,
        domain_id: 1,
        kind: ProductSlaveKind::EthercatIo,
        identity: SlaveIdentity {
            vendor_id: 0xe500,
            product_code: 0x7011,
            revision: 1,
            serial: 0,
        },
        dc_required: false,
        dc_reference_clock: false,
        sii_dc_mode: None,
        dc_sync_timing: None,
        watchdog: None,
        transition_timeouts: AlTransitionTimeouts::new(
            3_000_000_000,
            10_000_000_000,
            5_000_000_000,
            200_000_000,
        ),
        requesting_id_supported: false,
        requesting_id: None,
        coe_complete_access_supported: false,
        coe_complete_access_enabled: false,
        coe_sdo_information_supported: false,
        coe_sdo_information_enabled: false,
        sdo_information_expectations: &[],
        mailbox_capability: ProductMailboxCapability::Coe,
        pdo_configuration: ProductPdoConfiguration::Assignment,
        pdo_upload_supported: true,
        mailbox_config: MailboxConfig::new(0x1200, 32, 0x1300, 32),
        mailbox_send_sync_manager: 0,
        mailbox_send_control_byte: 0x26,
        mailbox_receive_sync_manager: MailboxReceiveSyncManager::new(1, 0x1300, 32, 0x22),
        mapped_mailbox_status: None,
        op_only_outputs: OpOnlySyncManagerProfile::from_raw(0, [0; 16]),
        sii_sync_manager_count: 4,
        sii_enabled_sync_managers: 0x000f,
        sii_fmmu_count: 2,
        sii_fmmu_usages: fmmu_usages(&[SiiFmmuUsage::Outputs, SiiFmmuUsage::Inputs]),
    };

    let make_fixed_coe_io = |name: &'static str, pos: u16| ProductSlaveConfig {
        pdo_configuration: ProductPdoConfiguration::Fixed,
        pdo_upload_supported: false,
        ..make_assign_io(name, pos)
    };

    let make_pure_io = |name: &'static str, pos: u16| ProductSlaveConfig {
        name,
        position: pos,
        station_address: 0x1001 + pos,
        domain_id: 1,
        kind: ProductSlaveKind::EthercatIo,
        identity: SlaveIdentity {
            vendor_id: 0xe500,
            product_code: 0x7020,
            revision: 1,
            serial: 0,
        },
        dc_required: false,
        dc_reference_clock: false,
        sii_dc_mode: None,
        dc_sync_timing: None,
        watchdog: None,
        transition_timeouts: AlTransitionTimeouts::new(
            3_000_000_000,
            10_000_000_000,
            5_000_000_000,
            200_000_000,
        ),
        requesting_id_supported: false,
        requesting_id: None,
        coe_complete_access_supported: false,
        coe_complete_access_enabled: false,
        coe_sdo_information_supported: false,
        coe_sdo_information_enabled: false,
        sdo_information_expectations: &[],
        mailbox_capability: ProductMailboxCapability::None,
        pdo_configuration: ProductPdoConfiguration::Fixed,
        pdo_upload_supported: false,
        mailbox_config: MailboxConfig::new(0, 0, 0, 0),
        mailbox_send_sync_manager: 0,
        mailbox_send_control_byte: 0,
        mailbox_receive_sync_manager: MailboxReceiveSyncManager::new(0, 0, 0, 0),
        mapped_mailbox_status: None,
        op_only_outputs: OpOnlySyncManagerProfile::from_raw(0, [0; 16]),
        sii_sync_manager_count: 2,
        sii_enabled_sync_managers: 0x0003,
        sii_fmmu_count: 2,
        sii_fmmu_usages: fmmu_usages(&[SiiFmmuUsage::Outputs, SiiFmmuUsage::Inputs]),
    };

    // Reuse domain 0 PDOs (first 22 PDOs of r0_r2_csp are for slaves 0 & 1),
    // and define domain 1 PDOs for slaves 2..=7:
    // - Slaves 2..=5: 16-bit Rx (0x7000:01) + 16-bit Tx (0x6000:01)
    // - Slaves 6..=7: 1+3+4 bit Rx (0x7000:01..=03) + 1+3+4 bit Tx (0x6000:01..=03)
    // Domain 1 Rx total = 4 * 16 + 2 * 8 = 80 bits = 10 bytes
    // Domain 1 Tx total = 4 * 16 + 2 * 8 = 80 bits = 10 bytes
    let mut pdos = Vec::with_capacity(42);
    pdos.extend_from_slice(&base_ref.pdos[..22]);
    let mut rx_bit = 0usize;
    for (pos, idx) in [(2u16, 0x1601u16), (3, 0x1601), (4, 0x1601), (5, 0x1601)] {
        pdos.push(ProductPdoConfig {
            domain_id: 1,
            assignment_index: idx,
            sync_manager: 2,
            fixed: true,
            bit_offset: rx_bit,
            request: PdoRegistrationRequest::new(pos, 0x7000, 1, PdoDirection::Rx, 16, false),
        });
        rx_bit += 16;
    }
    for pos in [6u16, 7] {
        for (sub, bits) in [(1u8, 1u8), (2, 3), (3, 4)] {
            pdos.push(ProductPdoConfig {
                domain_id: 1,
                assignment_index: 0x1600,
                sync_manager: 0,
                fixed: true,
                bit_offset: rx_bit,
                request: PdoRegistrationRequest::new(
                    pos,
                    0x7000,
                    sub,
                    PdoDirection::Rx,
                    bits,
                    false,
                ),
            });
            rx_bit += usize::from(bits);
        }
    }
    assert_eq!(rx_bit, 80);
    let mut tx_bit = rx_bit;
    for pos in 2..=5u16 {
        pdos.push(ProductPdoConfig {
            domain_id: 1,
            assignment_index: 0x1a01,
            sync_manager: 3,
            fixed: true,
            bit_offset: tx_bit,
            request: PdoRegistrationRequest::new(pos, 0x6000, 1, PdoDirection::Tx, 16, false),
        });
        tx_bit += 16;
    }
    for pos in [6u16, 7] {
        for (sub, bits) in [(1u8, 1u8), (2, 3), (3, 4)] {
            pdos.push(ProductPdoConfig {
                domain_id: 1,
                assignment_index: 0x1a00,
                sync_manager: 1,
                fixed: true,
                bit_offset: tx_bit,
                request: PdoRegistrationRequest::new(
                    pos,
                    0x6000,
                    sub,
                    PdoDirection::Tx,
                    bits,
                    false,
                ),
            });
            tx_bit += usize::from(bits);
        }
    }
    assert_eq!(tx_bit, 160);

    let datagrams = [
        base_ref.datagrams[0],
        base_ref.datagrams[1],
        ProductDatagramConfig {
            domain_id: 1,
            spec: DomainDatagramSpec::new(Command::Lwr, 2, 0x1100, 0, 10, 6, false),
        },
        ProductDatagramConfig {
            domain_id: 1,
            spec: DomainDatagramSpec::new(Command::Lrd, 3, 0x110a, 10, 10, 6, true),
        },
    ];

    let product: StaticProductConfig<'_, 8, 2, 2> = StaticProductConfig {
        metadata: ProductMetadata {
            schema_version: "esop.product-runtime.v2",
            product_name: "ESOP 8-slave mixed PDO network",
            config_sha256: [0x88u8; 32],
            robot_id: 0xe588,
            policy_version: 1,
            base_period_ns: 1_000_000,
            deadline_ns: 800_000,
        },
        procbuf_layout: layout,
        slaves: [
            drive_0,
            drive_1,
            make_assign_io("io_assign_0", 2),
            make_assign_io("io_assign_1", 3),
            make_fixed_coe_io("io_fixed_0", 4),
            make_fixed_coe_io("io_fixed_1", 5),
            make_pure_io("io_pure_0", 6),
            make_pure_io("io_pure_1", 7),
        ],
        domains: [
            base_ref.domains[0],
            ProductDomainConfig {
                name: "io",
                config: DomainConfig::new(1, 0x1100, 64, 20, 2, 0),
                expected_pdo_count: 20,
                expected_datagram_count: 2,
                expected_wkc: 12,
                input_expected_wkc: 6,
            },
        ],
        pdos: &pdos,
        datagrams: &datagrams,
        slave_copies: &[],
        axes: base_ref.axes,
    };

    let assign_sim = SlaveConfig {
        kind: SlaveKind::Io,
        sii: &ASSIGNMENT_IO_SII,
        serial: 0,
        requesting_id: 0,
        dc: false,
    };
    let pure_sim = SlaveConfig {
        kind: SlaveKind::Io,
        sii: &PURE_BIT_IO_SII,
        serial: 0,
        requesting_id: 0,
        dc: false,
    };
    let mut bus = VirtualBus::<8>::new([
        fixtures::extended_drive(1, 0x41),
        fixtures::extended_drive(2, 0x42),
        assign_sim,
        assign_sim,
        assign_sim,
        assign_sim,
        pure_sim,
        pure_sim,
    ])
    .expect("8-slave virtual bus");

    let boot_id = 0x8801;
    let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, boot_id);
    let mut startup = MasterStartup::<8, 2, 2, 256, 64>::start::<esop_ethercat_sim::SimError>(
        &product,
        boot_id,
        1_000,
        MasterStartupConfig::new(),
    )
    .expect("start 8-slave master");

    startup
        .run_until_ready(&mut bus, 24_000, |port, dt| port.advance_by(dt))
        .expect("8-slave mixed startup reaches OP");
    let mut ready = startup
        .finish::<8, 1024, 16, 64, 64, 8>(&procbuf)
        .expect("activate 8-slave product");
    let mut storage = ready
        .build_domain_storage::<256, 4>()
        .expect("domain storage");

    bus.advance_by(1_000_000).expect("advance clock");
    let origin = bus.now_ns();
    let mut runtime = ready
        .bind(
            &mut storage,
            &procbuf,
            &mut bus,
            origin,
            MasterRuntimeConfig {
                monitor_interval_ticks: 1,
                ..MasterRuntimeConfig::standard()
            },
        )
        .expect("bind 8-slave runtime");

    let mut permit_issued = false;
    for cycle in 1..=60u64 {
        let now = origin + cycle * 1_000_000;
        bus.advance_to(now).expect("advance cycle");
        if !permit_issued && runtime.snapshot().gates_ready {
            runtime
                .request_motion_permit(
                    MotionPermit {
                        boot_id,
                        source_id: 1,
                        permit_epoch: 1,
                        sequence: 1,
                        expires_at_ns: now + 100_000_000,
                        axis_mask: 0b11,
                        authority: 1,
                        reserved: [0; 3],
                        policy_version: 1,
                    },
                    now,
                )
                .expect("issue motion permit");
            permit_issued = true;
        }
        let target = (cycle as i32) * 10;
        runtime
            .run_cycle(
                &mut bus,
                now,
                CycleInputs::nominal(
                    [
                        Some(Cia402Target::Position(target)),
                        Some(Cia402Target::Position(-target)),
                    ],
                    true,
                ),
            )
            .expect("8-slave cyclic step");
    }

    let snap = runtime.snapshot();
    assert!(permit_issued);
    assert_eq!(snap.lifecycle_state, LifecycleState::Active);
    assert!(snap.dc_locked);
    assert!(snap.domains[0].valid);
    assert!(snap.domains[1].valid);
    assert_eq!(
        DriveState::from_statusword(bus.slave(0).unwrap().statusword),
        DriveState::OperationEnabled
    );
    assert_eq!(bus.slave(0).unwrap().position, 590);
    assert_eq!(bus.slave(1).unwrap().position, -590);
    let published = runtime
        .read_procbuf_state()
        .expect("published ProcBuf state");
    assert_eq!(published.state.sequence, snap.cycle);
}

#[test]
fn thirty_two_slave_q1_product_runs_eight_concurrent_one_kib_sdos_and_register_requests() {
    std::thread::Builder::new()
        .name("q1-32-slaves".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run_thirty_two_slave_q1)
        .expect("spawn 32-slave test thread")
        .join()
        .expect("32-slave test thread panicked");
}

fn run_thirty_two_slave_q1() {
    let product = &q1_load::PRODUCT_CONFIG;
    let slaves: [SlaveConfig; 32] = core::array::from_fn(|i| {
        if i == 0 {
            fixtures::load_drive_with_io(1, 0x41)
        } else {
            fixtures::load_drive((i + 1) as u32, 0x41 + i as u16)
        }
    });
    let mut bus = VirtualBus::<32>::new(slaves).expect("32-slave Q1 virtual bus");
    let boot_id = 0x3201;
    let procbuf = ProcBuf::<32, 16, 1, 64>::new(product.metadata.robot_id, boot_id);

    let mut startup = MasterStartup::<32, 1, 32, 2048, 64>::start::<esop_ethercat_sim::SimError>(
        product,
        boot_id,
        1_000,
        MasterStartupConfig::new(),
    )
    .expect("start 32-slave Q1 master");

    startup
        .run_until_ready(&mut bus, 120_000, |port, dt| port.advance_by(dt))
        .expect("32-slave Q1 startup reaches OP");
    let mut ready = startup
        .finish::<8, 1024, 16, 64, 512, 8>(&procbuf)
        .expect("activate 32-slave Q1 product");
    let mut storage = ready
        .build_domain_storage::<2048, 4>()
        .expect("domain storage");

    bus.advance_by(1_000_000).expect("advance clock");
    let origin = bus.now_ns();
    let mut runtime = ready
        .bind(
            &mut storage,
            &procbuf,
            &mut bus,
            origin,
            MasterRuntimeConfig::standard(),
        )
        .expect("bind 32-slave runtime");

    // Submit 8 concurrent 1 KiB SDO downloads across slaves 0..8, plus verify 9th returns QueueFull.
    let mut handles = [None; 8];
    let mut payloads = [[0u8; 1024]; 8];
    for (slot, item) in payloads.iter_mut().enumerate() {
        for (idx, b) in item.iter_mut().enumerate() {
            *b = (slot as u8).wrapping_mul(31).wrapping_add(idx as u8);
        }
        let h = runtime
            .submit_sdo_download(
                slot as u16,
                0x2000 + slot as u16,
                0,
                item,
                SdoAccess::Single,
                origin,
                origin + 2_000_000_000,
            )
            .expect("queue 1 KiB download");
        handles[slot] = Some(h);
    }
    assert_eq!(runtime.snapshot().sdo_outstanding, 8);
    assert_eq!(
        runtime.submit_sdo_upload(
            8,
            0x1000,
            0,
            SdoAccess::Single,
            origin,
            origin + 500_000_000
        ),
        Err(esop_master_runtime::MasterSdoError::Request(
            SdoRequestError::QueueFull
        ))
    );

    // Also submit an ESC register read (0x0130 AL status on station 0x1001).
    let reg_handle = runtime
        .submit_register_read(0x1001, 0x0130, 2, origin, 100_000_000)
        .expect("submit ESC register read");

    let mut cycle = 0u64;
    while runtime.count_outstanding_sdo(&handles) != 0 {
        cycle += 1;
        assert!(
            cycle <= 4_000,
            "8x 1 KiB SDO downloads did not finish in budget"
        );
        let now = origin + cycle * 1_000_000;
        bus.advance_to(now).expect("advance bus");
        runtime
            .run_cycle(&mut bus, now, CycleInputs::inhibited())
            .expect("Q1 cycle under SDO load");
    }

    let reg_status = runtime
        .register_request_status(reg_handle)
        .expect("register request status");
    assert_eq!(reg_status.actual_wkc, 1);
    assert_eq!(
        runtime.register_request_data(reg_handle),
        Ok([0x08u8, 0x00].as_slice())
    );
    runtime
        .release_register_request(reg_handle)
        .expect("release register request");

    // Release all 8 download handles, verify stale-handle rejection, then upload & verify all 8x 1 KiB payloads!
    let stale = handles[0].unwrap();
    for h in handles.iter_mut() {
        let handle = h.take().unwrap();
        assert_eq!(
            runtime.sdo_status(handle).unwrap().phase,
            SdoRequestPhase::Complete
        );
        runtime
            .release_sdo(handle)
            .expect("release download handle");
    }
    assert_eq!(
        runtime.sdo_status(stale),
        Err(SdoRequestError::InvalidHandle)
    );
    assert_eq!(runtime.snapshot().sdo_outstanding, 0);

    let now_base = bus.now_ns();
    for (slot, handle) in handles.iter_mut().enumerate() {
        *handle = Some(
            runtime
                .submit_sdo_upload(
                    slot as u16,
                    0x2000 + slot as u16,
                    0,
                    SdoAccess::Single,
                    now_base,
                    now_base + 2_000_000_000,
                )
                .expect("queue 1 KiB upload"),
        );
    }
    while runtime.count_outstanding_sdo(&handles) != 0 {
        cycle += 1;
        assert!(
            cycle <= 8_000,
            "8x 1 KiB SDO uploads did not finish in budget"
        );
        let now = origin + cycle * 1_000_000;
        bus.advance_to(now).expect("advance bus");
        runtime
            .run_cycle(&mut bus, now, CycleInputs::inhibited())
            .expect("Q1 cycle under SDO upload load");
    }
    for (slot, item) in payloads.iter().enumerate() {
        let handle = handles[slot].take().unwrap();
        assert_eq!(
            runtime.sdo_result(handle).expect("1 KiB upload bytes"),
            item
        );
        runtime.release_sdo(handle).expect("release upload handle");
    }

    // Request-local abort on missing object 0xdead does not fault cyclic domains or DC.
    let abort_now = bus.now_ns();
    let abort_handle = runtime
        .submit_sdo_upload(
            0,
            0xdead,
            0,
            SdoAccess::Single,
            abort_now,
            abort_now + 200_000_000,
        )
        .expect("submit aborting SDO");
    for _ in 0..20 {
        cycle += 1;
        let now = origin + cycle * 1_000_000;
        bus.advance_to(now).expect("advance bus");
        runtime
            .run_cycle(&mut bus, now, CycleInputs::inhibited())
            .expect("cycle during SDO abort");
        if runtime.sdo_status(abort_handle).unwrap().phase == SdoRequestPhase::Failed {
            break;
        }
    }
    assert_eq!(
        runtime.sdo_result(abort_handle),
        Err(SdoRequestError::Sdo(SdoError::Abort(0x0602_0000)))
    );
    runtime
        .release_sdo(abort_handle)
        .expect("release aborted SDO");
    assert!(runtime.snapshot().dc_locked);
    assert!(runtime.snapshot().domains[0].valid);
}

#[test]
fn dc_window_preflights_indices_limits_and_counters_before_bus_access() {
    let product = &r0_r2_csp::PRODUCT_CONFIG;
    let base = MasterStartupConfig::new();
    let window = MasterDcSyncWindow::new(100);
    let startup_error = |window| {
        MasterStartup::<3, 2, 2, 512, 64>::start::<SimError>(
            product,
            1,
            1_000,
            MasterStartupConfig {
                dc_sync_window: Some(window),
                ..base
            },
        )
        .err()
    };
    assert!(base.dc_sync_window.is_none());
    for invalid in [
        MasterDcSyncWindow::new(0),
        MasterDcSyncWindow::new(0x8000_0000),
        MasterDcSyncWindow {
            lock_good_cycles: 0,
            ..window
        },
        MasterDcSyncWindow {
            unlock_bad_cycles: 0,
            ..window
        },
    ] {
        assert!(matches!(
            startup_error(invalid),
            Some(MasterStartupError::DcCyclic(
                DcCyclicError::InvalidConfiguration
            ))
        ));
    }
    assert!(matches!(
        startup_error(MasterDcSyncWindow {
            datagram_index: base.dc_datagram_index,
            ..window
        }),
        Some(MasterStartupError::DcCyclic(
            DcCyclicError::DuplicateDatagramIndex
        ))
    ));
    for datagram_index in [
        product.datagrams[0].spec.index,
        base.monitor_datagram_index,
        DEFAULT_REGISTER_DATAGRAM_INDEX,
    ] {
        assert!(matches!(
            startup_error(MasterDcSyncWindow {
                datagram_index,
                ..window
            }),
            Some(MasterStartupError::Control(
                ControlError::ReservedDatagramIndex
            ))
        ));
    }
}

#[test]
fn dc_window_rejects_unplanned_dc_responder_at_configuration_barrier() {
    let mut configs = fixtures::extended_dual_axis_io();
    configs[2].dc = true;
    let mut bus = VirtualBus::<3>::new(configs).unwrap();
    let mut startup = MasterStartup::<3, 2, 2, 512, 64>::start::<SimError>(
        &r0_r2_csp::PRODUCT_CONFIG,
        1,
        1_000,
        MasterStartupConfig {
            dc_sync_window: Some(MasterDcSyncWindow::new(100)),
            ..MasterStartupConfig::new()
        },
    )
    .unwrap();
    let outcome = startup.run_until_ready(&mut bus, 12_000, |port, dt| port.advance_by(dt));
    assert!(
        matches!(
            outcome,
            Err(MasterStartupError::DcWindowTopologyMismatch { position: 2 })
        ),
        "{outcome:?}"
    );
    assert_eq!(startup.phase(), MasterStartupPhase::Faulted);
}

#[test]
fn dc_window_tracks_follower_drift_and_gates_motion_on_mixed_bus() {
    let product = &r0_r2_csp::PRODUCT_CONFIG;
    let mut bus = VirtualBus::<3>::new(fixtures::extended_dual_axis_io()).unwrap();
    let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, 1);
    let mut startup = MasterStartup::<3, 2, 2, 512, 64>::start::<SimError>(
        product,
        1,
        1_000,
        MasterStartupConfig {
            dc_sync_window: Some(MasterDcSyncWindow {
                // The control pool would normally lease index 220 first.
                datagram_index: 220,
                ..MasterDcSyncWindow::new(100)
            }),
            ..MasterStartupConfig::new()
        },
    )
    .unwrap();
    startup
        .run_until_ready(&mut bus, 12_000, |port, dt| port.advance_by(dt))
        .unwrap();
    let mut ready = startup.finish::<8, 1024, 16, 64, 64, 8>(&procbuf).unwrap();
    let mut storage = ready.build_domain_storage::<512, 4>().unwrap();
    bus.advance_by(1_000_000).unwrap();
    let origin = bus.now_ns();
    let mut runtime = ready
        .bind(
            &mut storage,
            &procbuf,
            &mut bus,
            origin,
            MasterRuntimeConfig::standard(),
        )
        .unwrap();
    let plan = runtime.dc().sync_window_datagram_plan().unwrap();
    assert_eq!(plan.index, 220);
    assert_eq!(plan.expected_wkc, 2);
    assert_eq!(plan.payload_offset, 8);
    assert_eq!(
        runtime.dc().sync_window_monitor().unwrap().sample_count(),
        0
    );
    let step =
        |runtime: &mut MasterRuntime<3, 2, 2, 512, 4, 16, 64, 8, 1024, 64, 8, 8, 4, 16, 64>,
         bus: &mut VirtualBus<3>| {
            bus.advance_by(1_000_000).unwrap();
            let now = bus.now_ns();
            runtime.run_cycle(bus, now, CycleInputs::standby()).unwrap()
        };
    // The third station does not support DC. It still advances the BRD ADP.
    bus.inject(Fault::DcOffset {
        slave: 1,
        nanoseconds: -100,
    })
    .unwrap();
    for _ in 0..48 {
        step(&mut runtime, &mut bus);
    }
    let monitor = runtime.dc().sync_window_monitor().unwrap();
    assert_eq!(monitor.raw_difference(), 0x8000_0064);
    assert_eq!(monitor.sample_count(), 48);
    assert!(runtime.snapshot().gates_ready);
    assert!(runtime.snapshot().dc_locked);
    let now = bus.now_ns();
    runtime
        .request_motion_permit(
            MotionPermit {
                boot_id: 1,
                source_id: 1,
                permit_epoch: 1,
                sequence: 1,
                expires_at_ns: now + 100_000_000,
                axis_mask: 0b11,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            now,
        )
        .unwrap();
    assert_eq!(runtime.snapshot().lifecycle_state, LifecycleState::Active);
    bus.inject(Fault::DcOffset {
        slave: 1,
        nanoseconds: 101,
    })
    .unwrap();
    step(&mut runtime, &mut bus);
    assert!(runtime.dc().monitor().is_locked());
    assert_eq!(
        runtime.dc().sync_window_monitor().unwrap().state(),
        DcLockState::Degraded
    );
    assert!(!runtime.snapshot().dc_locked);
    assert!(!runtime.snapshot().gates_ready);
    assert_eq!(runtime.snapshot().lifecycle_state, LifecycleState::Stopping);
    assert!(!runtime.snapshot().motion_permit_active);
    step(&mut runtime, &mut bus);
    let monitor = runtime.dc().sync_window_monitor().unwrap();
    assert_eq!(monitor.state(), DcLockState::Unlocked);
    assert_eq!(monitor.loss_count(), 1);
    bus.inject(Fault::DcOffset {
        slave: 1,
        nanoseconds: 0,
    })
    .unwrap();
    for _ in 0..2 {
        step(&mut runtime, &mut bus);
        assert!(!runtime.snapshot().dc_locked);
    }
    step(&mut runtime, &mut bus);
    assert!(runtime.snapshot().dc_locked);
    assert_ne!(runtime.snapshot().lifecycle_state, LifecycleState::Active);
    assert!(!runtime.snapshot().motion_permit_active);
    assert_eq!(
        runtime.dc().sync_window_monitor().unwrap().recovery_count(),
        1
    );

    // A BRD with bad WKC must discard the matching FRMW sample too.
    let before = runtime.dc().sync_count();
    bus.inject(Fault::WorkingCounterNextResponse {
        datagram: 1,
        value: 3,
    })
    .unwrap();
    let result = step(&mut runtime, &mut bus);
    assert_eq!(result.service_report.received().report.wkc_mismatches, 1);
    assert_eq!(runtime.dc().sync_count(), before);
    assert_eq!(
        runtime.dc().sync_window_monitor().unwrap().missing_count(),
        1
    );
    assert!(!runtime.snapshot().dc_locked);
    assert!(!runtime.snapshot().gates_ready);
}

#[test]
fn runtime_op_only_state_requests_reconfigure_rescan_and_bounded_shutdown() {
    let product = &r0_r2_csp::PRODUCT_CONFIG;
    let mut bus = VirtualBus::<3>::new(fixtures::extended_dual_axis_io()).expect("3-slave bus");
    let boot_id = 0x7701;
    let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, boot_id);

    let mut startup = MasterStartup::<3, 2, 2, 512, 64>::start::<esop_ethercat_sim::SimError>(
        product,
        boot_id,
        1_000,
        MasterStartupConfig::new(),
    )
    .expect("start 3-slave master");
    startup
        .run_until_ready(&mut bus, 12_000, |port, dt| port.advance_by(dt))
        .expect("3-slave startup reaches OP");
    let mut ready = startup
        .finish::<8, 1024, 16, 64, 64, 8>(&procbuf)
        .expect("activate 3-slave product");
    let mut storage = ready
        .build_domain_storage::<512, 4>()
        .expect("domain storage");

    bus.advance_by(1_000_000).expect("advance clock");
    let origin = bus.now_ns();
    let mut runtime = ready
        .bind(
            &mut storage,
            &procbuf,
            &mut bus,
            origin,
            MasterRuntimeConfig::standard(),
        )
        .expect("bind 3-slave runtime");
    assert!(runtime.dc().sync_window_monitor().is_none());

    let mut cycle = 0u64;
    let step =
        |cycle: &mut u64,
         runtime: &mut MasterRuntime<3, 2, 2, 512, 4, 16, 64, 8, 1024, 64, 8, 8, 4, 16, 64>,
         bus: &mut VirtualBus<3>,
         inputs: CycleInputs<2>| {
            *cycle += 1;
            let now = origin + *cycle * 1_000_000;
            bus.advance_to(now).expect("advance bus");
            runtime.run_cycle(bus, now, inputs).expect("runtime cycle");
            now
        };

    for _ in 0..48 {
        step(&mut cycle, &mut runtime, &mut bus, CycleInputs::standby());
    }
    assert!(runtime.snapshot().gates_ready);

    // 1. Composite OpOnly runtime state requests on slave 1: Op -> SafeOp -> PreOp -> SafeOp -> Op.
    for target in [
        EthercatState::SafeOp,
        EthercatState::PreOp,
        EthercatState::SafeOp,
        EthercatState::Op,
    ] {
        let now = bus.now_ns();
        let _handle = runtime
            .request_slave_state(1, target, now, now + 500_000_000)
            .expect("start runtime state request on OpOnly drive");
        for _ in 0..64 {
            step(&mut cycle, &mut runtime, &mut bus, CycleInputs::standby());
            if runtime
                .recovery_status(ExplicitRecoveryKind::StateRequest)
                .is_some_and(|s| s.phase() == ExplicitRecoveryPhase::Complete)
            {
                break;
            }
        }
        let status = runtime
            .recovery_status(ExplicitRecoveryKind::StateRequest)
            .expect("state request status");
        assert_eq!(status.phase(), ExplicitRecoveryPhase::Complete);
        assert_eq!(runtime.startup().records()[1].al_status.state, target);
    }
    assert!(runtime.pop_recovery_event().is_some());

    // 2. Single-slave reconfigure on slave 1: borrows mailbox token, reconfigures to PreOp, returns token, then steps back to Op.
    let now = bus.now_ns();
    runtime
        .request_reconfigure_slave(1, now, now + 2_000_000_000, now)
        .expect("start single-slave reconfigure");
    for _ in 0..512 {
        step(&mut cycle, &mut runtime, &mut bus, CycleInputs::standby());
        if runtime
            .recovery_status(ExplicitRecoveryKind::ReconfigureSlave)
            .is_some_and(|s| s.phase() == ExplicitRecoveryPhase::Complete)
        {
            break;
        }
    }
    assert_eq!(
        runtime
            .recovery_status(ExplicitRecoveryKind::ReconfigureSlave)
            .map(|s| s.phase()),
        Some(ExplicitRecoveryPhase::Complete),
        "reconfigure status: {:?}",
        runtime.recovery_status(ExplicitRecoveryKind::ReconfigureSlave)
    );
    assert_eq!(
        runtime.startup().records()[1].al_status.state,
        EthercatState::PreOp
    );
    assert!(runtime.startup().records()[1].configured);

    // Step slave 1 back to Op, then verify mailbox transport token was returned to SdoRequestBank!
    let now = bus.now_ns();
    runtime
        .request_slave_state(1, EthercatState::Op, now, now + 500_000_000)
        .expect("step slave 1 back to Op");
    for _ in 0..64 {
        step(&mut cycle, &mut runtime, &mut bus, CycleInputs::standby());
        if runtime.startup().records()[1].al_status.state == EthercatState::Op {
            break;
        }
    }
    assert_eq!(
        runtime.startup().records()[1].al_status.state,
        EthercatState::Op
    );

    let now = bus.now_ns();
    let sdo = runtime
        .submit_sdo_upload(1, 0x1000, 0, SdoAccess::Single, now, now + 500_000_000)
        .expect("SDO upload on reconfigured slave");
    for _ in 0..32 {
        step(&mut cycle, &mut runtime, &mut bus, CycleInputs::standby());
        if runtime.sdo_status(sdo).unwrap().phase == SdoRequestPhase::Complete {
            break;
        }
    }
    assert_eq!(
        runtime.sdo_result(sdo),
        Ok([0x92, 0x01, 0x02, 0x00].as_slice())
    );
    runtime.release_sdo(sdo).expect("release SDO");

    for _ in 0..48 {
        step(&mut cycle, &mut runtime, &mut bus, CycleInputs::standby());
    }
    assert!(runtime.snapshot().gates_ready);

    // Arm motion and drive to Active + OperationEnabled.
    let now = bus.now_ns();
    runtime
        .request_motion_permit(
            MotionPermit {
                boot_id,
                source_id: 1,
                permit_epoch: 1,
                sequence: 1,
                expires_at_ns: now + 100_000_000,
                axis_mask: 0b11,
                authority: 1,
                reserved: [0; 3],
                policy_version: 1,
            },
            now,
        )
        .expect("arm motion permit");
    for i in 1..=10 {
        let pos = i * 20;
        step(
            &mut cycle,
            &mut runtime,
            &mut bus,
            CycleInputs::nominal(
                [
                    Some(Cia402Target::Position(pos)),
                    Some(Cia402Target::Position(-pos)),
                ],
                true,
            ),
        );
    }
    assert_eq!(runtime.snapshot().lifecycle_state, LifecycleState::Active);

    // 3a. Tight shutdown deadline (1 cycle = 1 ms) elapses while still Stopping -> DeadlineElapsed.
    let now = bus.now_ns();
    runtime
        .begin_shutdown(now, now + 1_000_000)
        .expect("begin tight shutdown");
    cycle += 1;
    let t1 = origin + cycle * 1_000_000;
    bus.advance_to(t1).expect("advance t1");
    let tight = runtime.step_shutdown(&mut bus, t1);
    assert!(matches!(
        tight,
        Err(MasterShutdownError::DeadlineElapsed {
            state: LifecycleState::Stopping
        })
    ));

    // 3b. Extend shutdown deadline and settle verified stop cleanly -> Settled.
    runtime
        .begin_shutdown(t1, t1 + 20_000_000)
        .expect("extend shutdown deadline");
    let mut settled = false;
    for _ in 0..16 {
        cycle += 1;
        let tn = origin + cycle * 1_000_000;
        bus.advance_to(tn).expect("advance shutdown tick");
        if runtime.step_shutdown(&mut bus, tn).expect("step shutdown")
            == MasterShutdownStatus::Settled
        {
            settled = true;
            break;
        }
    }
    assert!(settled, "bounded shutdown must reach verified-stop Settled");

    // 4. Step slaves to Init (as after power-cycle / maintenance reset), then explicit rescan
    //    re-verifies Explicit Device ID + SII and brings network to verified PreOp without auto-resuming motion.
    for pos in 0..3u16 {
        let now = bus.now_ns();
        runtime
            .request_slave_state(pos, EthercatState::Init, now, now + 500_000_000)
            .expect("step slave to Init before rescan");
        for _ in 0..64 {
            step(&mut cycle, &mut runtime, &mut bus, CycleInputs::inhibited());
            if runtime.startup().records()[usize::from(pos)]
                .al_status
                .state
                == EthercatState::Init
            {
                break;
            }
        }
        assert_eq!(
            runtime.startup().records()[usize::from(pos)]
                .al_status
                .state,
            EthercatState::Init
        );
    }

    let now = bus.now_ns();
    let rescan = runtime
        .request_rescan(now, now + 5_000_000_000)
        .expect("start explicit rescan");
    for _ in 0..2_048 {
        step(&mut cycle, &mut runtime, &mut bus, CycleInputs::inhibited());
        if runtime
            .startup()
            .rescan_status(rescan)
            .is_ok_and(|s| matches!(s.phase, RescanPhase::Complete | RescanPhase::Faulted))
        {
            break;
        }
    }
    assert_eq!(
        runtime.startup().phase(),
        StartupPhase::Ready,
        "rescan status: {:?}",
        runtime.startup().rescan_status(rescan)
    );
    assert!(
        runtime
            .startup()
            .records()
            .iter()
            .all(|r| r.al_status.state == EthercatState::PreOp)
    );
    assert!(!runtime.snapshot().motion_permit_active);
    let _ = (ReconfigureSlavePhase::Complete, StateRequestPhase::Complete);
}
