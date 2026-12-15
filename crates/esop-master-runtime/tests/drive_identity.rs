//! Exercise the optional controller over actual VirtualBus mailbox frames.
use esop_ethercat_core::{
    EthercatPort, LinkState, RescanError, RxPoll, SdoAccess, SdoRequestError,
    wire::{Command, FrameView, MAX_ETHERNET_FRAME_LEN as MTU},
};
use esop_ethercat_sim::{Fault, SimError, VirtualBus, fixtures};
use esop_lifecycle_guard::{LifecycleError, MotionPermit};
use esop_master_runtime::{
    CycleInputs, DriveIdentityError, DriveIdentityStartError, MasterRuntime, MasterRuntimeConfig,
    MasterSdoError, MasterStartup, MasterStartupConfig,
};
use esop_procbuf::ProcBuf;

mod mixed {
    include!("../../../config/examples/sim-mixed-vendor/expected/esop_product_config.rs");
}

type Runtime<'a, const N: usize> =
    MasterRuntime<'a, 3, 2, 2, 512, 4, 16, 64, N, 1024, 64, 8, 8, 4, 16, 64>;
const PERIOD: u64 = 1_000_000;
const TIMEOUT: u64 = 500 * PERIOD;

struct Port {
    bus: VirtualBus<3>,
    missing: Option<u8>,
    identity_reads: Vec<(u16, u8)>,
}

impl EthercatPort for Port {
    type Error = SimError;
    fn link_state(&self) -> LinkState {
        self.bus.link_state()
    }
    fn now_ns(&self) -> u64 {
        self.bus.now_ns()
    }
    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), SimError> {
        let view = FrameView::parse(frame).unwrap();
        for d in view.datagrams() {
            let d = d.unwrap();
            if d.header.command == Command::Fpwr
                && d.header.address >> 16 == 0x1000
                && d.payload.get(8..11) == Some(&[0x40, 0x18, 0x10])
            {
                self.identity_reads
                    .push((d.header.address as u16, d.payload[11]));
            }
        }
        self.bus.tx_submit(frame)
    }
    fn rx_poll(&mut self, dst: &mut [u8; MTU]) -> Result<RxPoll, SimError> {
        let result = self.bus.rx_poll(dst)?;
        // Replace a single expedited upload response with the CoE abort
        // returned by a device lacking that identity subindex.
        if let RxPoll::Frame(n) = result
            && n >= 44
            && dst[16] == Command::Fprd as u8
            && dst[20..22] == 0x1100u16.to_le_bytes()
            && dst[34..37] == [0x43, 0x18, 0x10]
            && self.missing == Some(dst[37])
        {
            dst[34] = 0x80;
            dst[38..42].copy_from_slice(&0x0609_0011u32.to_le_bytes());
            self.missing = None;
        }
        Ok(result)
    }
}

fn with_runtime<const N: usize>(test: impl FnOnce(&mut Runtime<'_, N>, &mut Port)) {
    let mut port = Port {
        bus: VirtualBus::new(fixtures::mixed_vendor_dual_axis_io()).unwrap(),
        missing: None,
        identity_reads: Vec::new(),
    };
    let product = &mixed::PRODUCT_CONFIG;
    let mut master = MasterStartup::<3, 2, 2, 512, 64>::start::<SimError>(
        product,
        1,
        1_000,
        MasterStartupConfig::new(),
    )
    .unwrap();
    master
        .run_until_ready(&mut port, 12_000, |p, dt| p.bus.advance_by(dt))
        .unwrap();
    let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, 1);
    let mut ready = master.finish::<N, 1024, 16, 64, 64, 8>(&procbuf).unwrap();
    let mut storage = ready.build_domain_storage::<512, 4>().unwrap();
    port.bus.advance_by(PERIOD).unwrap();
    let origin = port.now_ns();
    let mut runtime = ready
        .bind(
            &mut storage,
            &procbuf,
            &mut port,
            origin,
            MasterRuntimeConfig::standard(),
        )
        .unwrap();
    assert!(runtime.drive_identity_check().is_none());
    assert!(port.identity_reads.is_empty());
    test(&mut runtime, &mut port);
}

fn run<const N: usize>(runtime: &mut Runtime<'_, N>, port: &mut Port) {
    for _ in 0..200 {
        port.bus.advance_by(PERIOD).unwrap();
        let now = port.now_ns();
        runtime
            .run_cycle(port, now, CycleInputs::inhibited())
            .unwrap();
        assert!(!runtime.snapshot().motion_permit_active);
        if runtime.drive_identity_check().unwrap().is_complete() {
            return;
        }
    }
    panic!(
        "incomplete identity pass: {:?}",
        runtime.drive_identity_check()
    );
}

#[test]
fn reads_each_drive_once_without_consuming_another_clients_request() {
    with_runtime::<2>(|runtime, port| {
        let now = port.now_ns();
        let other = runtime
            .submit_sdo_upload(0, 0x1000, 0, SdoAccess::Single, now, now + TIMEOUT)
            .unwrap();
        assert_eq!(
            runtime.start_drive_identity_check(0),
            Err(DriveIdentityStartError::InvalidTimeout)
        );
        runtime.start_drive_identity_check(TIMEOUT).unwrap();
        assert_eq!(
            runtime.start_drive_identity_check(TIMEOUT),
            Err(DriveIdentityStartError::AlreadyStarted)
        );
        assert_eq!(
            runtime.request_rescan(now, now + TIMEOUT),
            Err(RescanError::Busy)
        );
        assert!(!runtime.drive_identity_check().unwrap().passed());
        run(runtime, port);
        let check = runtime.drive_identity_check().unwrap();
        assert!(check.passed(), "{check:?}");
        assert_eq!(check.rows().len(), 2);
        for (station, row) in check.rows().iter().enumerate() {
            assert_eq!(row.sii, runtime.startup().records()[station].identity);
            assert_eq!(row.coe[0], Some([0xe500, 0x5a17_e500][station]));
            assert_eq!(row.errors, [None; 4]);
        }
        assert_eq!(
            port.identity_reads,
            [
                (0x1001, 1),
                (0x1001, 2),
                (0x1001, 3),
                (0x1001, 4),
                (0x1002, 1),
                (0x1002, 2),
                (0x1002, 3),
                (0x1002, 4)
            ]
        );
        assert_eq!(runtime.snapshot().sdo_outstanding, 1);
        assert_eq!(
            runtime.sdo_result(other).unwrap(),
            &0x0002_0192u32.to_le_bytes()
        );
        runtime.release_sdo(other).unwrap();
        assert_eq!(runtime.snapshot().sdo_outstanding, 0);
        let now = port.now_ns();
        assert_eq!(
            runtime.request_motion_permit(
                MotionPermit {
                    boot_id: 1,
                    source_id: 1,
                    permit_epoch: 1,
                    sequence: 1,
                    expires_at_ns: now + TIMEOUT,
                    axis_mask: 3,
                    authority: 1,
                    reserved: [0; 3],
                    policy_version: 1,
                },
                now
            ),
            Err(LifecycleError::InvalidState)
        );
    });
}

#[test]
fn missing_short_and_mismatched_fields_remain_distinct_and_never_replace_sii() {
    with_runtime::<1>(|runtime, port| {
        port.missing = Some(1);
        port.bus.set_object(0, 0x1018, 2, &[0xb2, 0]).unwrap();
        port.bus
            .set_object(0, 0x1018, 4, &0u32.to_le_bytes())
            .unwrap();
        port.bus
            .set_object(1, 0x1018, 1, &0xe500u32.to_le_bytes())
            .unwrap();
        runtime.start_drive_identity_check(TIMEOUT).unwrap();
        run(runtime, port);
        let check = runtime.drive_identity_check().unwrap();
        assert!(!check.passed());
        assert!(port.missing.is_none());
        let row = &check.rows()[0];
        assert_eq!(
            row.errors,
            [
                Some(DriveIdentityError::MissingObject {
                    abort_code: 0x0609_0011
                }),
                Some(DriveIdentityError::InvalidLength { bytes: 2 }),
                None,
                Some(DriveIdentityError::Mismatch {
                    expected: 1,
                    actual: 0
                })
            ]
        );
        assert_eq!(row.coe, [None, None, Some(1), Some(0)]);
        assert_eq!(
            check.rows()[1].errors[0],
            Some(DriveIdentityError::Mismatch {
                expected: 0x5a17_e500,
                actual: 0xe500
            })
        );
        assert_eq!(
            runtime.startup().records()[1].identity.vendor_id,
            0x5a17_e500
        );
        assert_eq!(runtime.snapshot().sdo_outstanding, 0);
    });
}

#[test]
fn full_bank_never_releases_foreign_handles() {
    with_runtime::<1>(|runtime, port| {
        let now = port.now_ns();
        let other = runtime
            .submit_sdo_upload(2, 0x1000, 0, SdoAccess::Single, now, now + TIMEOUT)
            .unwrap();
        runtime.start_drive_identity_check(TIMEOUT).unwrap();
        run(runtime, port);
        for row in runtime.drive_identity_check().unwrap().rows() {
            assert_eq!(
                row.errors,
                [Some(DriveIdentityError::Submit(MasterSdoError::Request(
                    SdoRequestError::QueueFull
                ))); 4]
            );
            assert!(!row.passed());
        }
        assert!(runtime.sdo_status(other).is_ok());
        assert_eq!(runtime.snapshot().sdo_outstanding, 1);
        assert!(port.identity_reads.is_empty());
    });
}

#[test]
fn timeout_and_wkc_failure_do_not_produce_a_match() {
    with_runtime::<1>(|runtime, port| {
        runtime.start_drive_identity_check(1).unwrap();
        run(runtime, port);
        let check = runtime.drive_identity_check().unwrap();
        assert!(!check.passed());
        assert_eq!(check.rows()[0].errors[0], Some(DriveIdentityError::Timeout));
        assert_eq!(runtime.snapshot().sdo_outstanding, 0);
    });
    with_runtime::<1>(|runtime, port| {
        runtime.start_drive_identity_check(TIMEOUT).unwrap();
        port.bus
            .inject(Fault::WorkingCounterNextResponse {
                datagram: 0,
                value: 0,
            })
            .unwrap();
        run(runtime, port);
        let check = runtime.drive_identity_check().unwrap();
        assert!(!check.passed());
        assert_eq!(check.rows()[0].wkc_mismatches, 1);
        assert_eq!(runtime.snapshot().sdo_outstanding, 0);
    });
}
