//! Software interoperability fixture. Neither identity represents a tested vendor.
use esop_ethercat_core::{EthercatPort, EthercatState, SdoAccess, StartupError};
use esop_ethercat_sim::{SimError, VirtualBus, fixtures};
use esop_lifecycle_guard::{LifecycleState, MotionPermit};
use esop_master_runtime::{
    CycleInputs, MasterDcSyncWindow, MasterRuntimeConfig, MasterShutdownStatus, MasterStartup,
    MasterStartupConfig, MasterStartupError, MasterStartupPhase,
};
use esop_procbuf::{JointStateQuality, ProcBuf};
use esop_profile_cia402::{Cia402Target, DriveState};
use std::path::Path;

mod mixed {
    include!("../../../config/examples/sim-mixed-vendor/expected/esop_product_config.rs");
}
type Startup = MasterStartup<'static, 3, 2, 2, 512, 64>;
const BOOT: u64 = 0x5510;

fn startup() -> Startup {
    Startup::start::<SimError>(
        &mixed::PRODUCT_CONFIG,
        BOOT,
        1000,
        MasterStartupConfig {
            dc_sync_window: Some(MasterDcSyncWindow::new(100)),
            ..MasterStartupConfig::new()
        },
    )
    .unwrap()
}

#[test]
fn mixed_vendor_product_is_generated_from_both_esi_catalogs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/examples/sim-mixed-vendor");
    let temp = std::env::temp_dir().join(format!("esop-mixed-vendor-{}", std::process::id()));
    std::fs::create_dir(&temp).unwrap();
    let out = temp.join("out");
    let generated = esop_cfggen::generate(&root.join("product.json"), &out).unwrap();
    let artifact = std::fs::read(out.join("esop_product_config.rs")).unwrap();
    std::fs::remove_dir_all(&temp).unwrap();
    assert_eq!(generated.artifact_count, 6);
    assert_eq!(
        artifact,
        include_bytes!("../../../config/examples/sim-mixed-vendor/expected/esop_product_config.rs")
    );
}

#[test]
fn wrong_vendor_high_word_and_reversed_drive_positions_are_rejected_before_op() {
    let mut swapped = fixtures::mixed_vendor_dual_axis_io();
    swapped.swap(0, 1);
    for (devices, verified_before_failure) in [
        // All serial numbers, product codes and low vendor words match.
        (fixtures::extended_dual_axis_io(), 1),
        (swapped, 0),
    ] {
        let mut bus = VirtualBus::<3>::new(devices).unwrap();
        let mut master = startup();
        let result = master.run_until_ready(&mut bus, 12_000, |p, dt| p.advance_by(dt));
        assert!(
            matches!(
                result,
                Err(MasterStartupError::Startup(StartupError::IdentityMismatch))
            ),
            "{result:?}"
        );
        assert_eq!(master.phase(), MasterStartupPhase::Faulted);
        assert_eq!(
            master.startup_controller().records().len(),
            verified_before_failure
        );
        for i in 0..3 {
            assert_ne!(bus.slave(i).unwrap().al_state, EthercatState::Op as u8);
        }
    }
}

#[test]
fn mixed_vendor_dual_axis_io_verifies_online_sii_coe_feedback_and_shutdown() {
    let mut bus = VirtualBus::<3>::new(fixtures::mixed_vendor_dual_axis_io()).unwrap();
    let product = &mixed::PRODUCT_CONFIG;
    let mut master = startup();
    master
        .run_until_ready(&mut bus, 12_000, |p, dt| p.advance_by(dt))
        .unwrap();
    let controller = master.startup_controller();
    let vendors = [0x0000_e500u32, 0x5a17_e500, 0x0000_e500];
    assert_eq!(controller.scan_records().len(), 3);
    for (i, vendor) in vendors.iter().enumerate() {
        let observed = controller.records()[i];
        assert_eq!(observed.identity.vendor_id, *vendor);
        assert_eq!(observed.identity, product.slaves[i].identity);
        assert_eq!(observed.station_address, 0x1001 + i as u16);
        assert_eq!(observed.al_status.state, EthercatState::Op);
        assert_eq!(bus.slave(i).unwrap().al_state, 8);
        assert!(controller.verified_sii(i as u16).is_some());
    }
    let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, BOOT);
    let mut ready = master.finish::<8, 1024, 16, 64, 64, 8>(&procbuf).unwrap();
    let mut storage = ready.build_domain_storage::<512, 4>().unwrap();
    let period = product.metadata.base_period_ns;
    bus.advance_by(period).unwrap();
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
    let handles = [0u16, 1, 2].map(|pos| {
        runtime
            .submit_sdo_upload(
                pos,
                0x1018,
                1,
                SdoAccess::Single,
                origin,
                origin + 200 * period,
            )
            .unwrap()
    });
    let targets = [120, -90];
    for tick in 1..=128 {
        bus.advance_by(period).unwrap();
        let now = bus.now_ns();
        if tick == 65 {
            assert!(runtime.snapshot().gates_ready);
            runtime
                .request_motion_permit(
                    MotionPermit {
                        boot_id: BOOT,
                        source_id: 1,
                        permit_epoch: 1,
                        sequence: 1,
                        expires_at_ns: now + 100 * period,
                        axis_mask: 3,
                        authority: 1,
                        reserved: [0; 3],
                        policy_version: product.metadata.policy_version,
                    },
                    now,
                )
                .unwrap();
        }
        let inputs = if tick < 65 {
            CycleInputs::standby()
        } else {
            CycleInputs::nominal(targets.map(|p| Some(Cia402Target::Position(p))), true)
        };
        let cycle = runtime.run_cycle(&mut bus, now, inputs).unwrap();
        assert_eq!(cycle.service_report.received().report.wkc_mismatches, 0);
        assert!(cycle.service_report.fault().is_none());
    }
    for (handle, vendor) in handles.into_iter().zip(vendors) {
        assert_eq!(runtime.sdo_result(handle).unwrap(), vendor.to_le_bytes());
        runtime.release_sdo(handle).unwrap();
    }
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.lifecycle_state, LifecycleState::Active);
    assert!(snapshot.dc_locked);
    assert!(
        snapshot
            .domains
            .iter()
            .all(|d| d.valid && d.complete && d.actual_wkc == d.expected_wkc)
    );
    let state = runtime.read_procbuf_state().unwrap().state;
    let image = runtime.domain_input(0).unwrap();
    for (axis, target) in targets.into_iter().enumerate() {
        let feedback = runtime.active().axis_pdo_maps()[axis]
            .read_inputs_for(image, product.axes[axis].mode)
            .unwrap();
        assert_eq!(feedback.actual_position, Some(target));
        assert_eq!(
            DriveState::from_statusword(feedback.statusword),
            DriveState::OperationEnabled
        );
        assert_eq!(bus.slave(axis).unwrap().position, target);
        let valid = JointStateQuality::CURRENT_INPUT
            | JointStateQuality::POSITION_VALID
            | JointStateQuality::OPERATION_ENABLED;
        assert_eq!(state.axes[axis].quality & valid, valid);
    }
    // The IO Domain runs at one quarter of the drive rate. Its LWR echo
    // must contain the alternate drive's signed position and valid bit.
    let io = runtime.domain_input(1).unwrap();
    assert_eq!(&io[2..6], &targets[1].to_le_bytes());
    assert_eq!(io[6], 1);

    let now = bus.now_ns();
    runtime.begin_shutdown(now, now + 20 * period).unwrap();
    for _ in 0..20 {
        bus.advance_by(period).unwrap();
        let now = bus.now_ns();
        if runtime.step_shutdown(&mut bus, now).unwrap() == MasterShutdownStatus::Settled {
            assert!(!runtime.snapshot().motion_permit_active);
            for axis in 0..2 {
                let slave = bus.slave(axis).unwrap();
                assert_ne!(
                    DriveState::from_statusword(slave.statusword),
                    DriveState::OperationEnabled
                );
                assert_eq!(slave.velocity, 0);
            }
            return;
        }
    }
    panic!("shutdown did not settle within the configured budget");
}

#[test]
fn late_release_cannot_extend_the_current_cycle_budget() {
    let mut bus = VirtualBus::<3>::new(fixtures::mixed_vendor_dual_axis_io()).unwrap();
    let product = &mixed::PRODUCT_CONFIG;
    let mut master = startup();
    master
        .run_until_ready(&mut bus, 12_000, |p, dt| p.advance_by(dt))
        .unwrap();
    let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, BOOT);
    let mut ready = master.finish::<8, 1024, 16, 64, 64, 8>(&procbuf).unwrap();
    let mut storage = ready.build_domain_storage::<512, 4>().unwrap();
    let period = product.metadata.base_period_ns;
    bus.advance_by(period).unwrap();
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
    for _ in 0..48 {
        bus.advance_by(period).unwrap();
        let now = bus.now_ns();
        runtime
            .run_cycle_at(&mut bus, now, now, CycleInputs::standby())
            .unwrap();
    }
    assert!(runtime.snapshot().gates_ready);
    runtime
        .request_motion_permit(
            MotionPermit {
                boot_id: BOOT,
                source_id: 1,
                permit_epoch: 1,
                sequence: 1,
                expires_at_ns: bus.now_ns() + 100 * period,
                axis_mask: 3,
                authority: 1,
                reserved: [0; 3],
                policy_version: product.metadata.policy_version,
            },
            bus.now_ns(),
        )
        .unwrap();
    assert!(runtime.snapshot().motion_permit_active);
    // The driver wakes exactly at the deadline. A relative budget starting
    // at this point would erroneously grant the entire period once more.
    let release = bus.now_ns() + period;
    let now = release + product.metadata.deadline_ns;
    bus.advance_to(now).unwrap();
    let before = bus.statistics();
    let error = runtime
        .run_cycle_at(&mut bus, release, now, CycleInputs::standby())
        .unwrap_err();
    assert!(
        matches!(error, esop_master_runtime::MasterCycleError::InvalidRelease {
        deadline_ns, observed_ns, ..
    } if deadline_ns == now && observed_ns == now)
    );
    assert_eq!(bus.statistics(), before);
    assert!(!runtime.snapshot().gates_ready);
    assert!(!runtime.snapshot().motion_permit_active);
    assert_eq!(runtime.snapshot().lifecycle_state, LifecycleState::Stopping);
    runtime.begin_shutdown(now, now + 20 * period).unwrap();
    // The previous process generation is still armed for this stop attempt.
    let _ = runtime.step_shutdown(&mut bus, now).unwrap();
    assert_eq!(runtime.snapshot().cycle, 49);
}
