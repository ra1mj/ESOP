//! Real AF_PACKET I/O on two isolated veth pairs. The ESCs and application
//! clock are simulated. This does not measure physical timing or enable axes.
#![cfg(target_os = "linux")]

#[path = "../examples/support/probe.rs"]
mod discovery;

use esop_ethercat_core::{
    EthercatPort, LinkState, RedundancyError, RedundantPath, RedundantPort, RxPoll, SdoAccess,
    wire::{FrameView, MAX_ETHERNET_FRAME_LEN as MTU},
};
use esop_ethercat_linux_port::LinuxRawPort;
use esop_ethercat_sim::{VirtualBus, fixtures};
use esop_master_runtime::{
    CycleInputs, MasterDcSyncWindow, MasterRuntimeConfig, MasterShutdownStatus, MasterStartup,
    MasterStartupConfig,
};
use esop_procbuf::ProcBuf;
use std::{
    io,
    process::Command,
    time::{Duration, Instant},
};

mod mixed {
    include!("../../../config/examples/sim-mixed-vendor/expected/esop_product_config.rs");
}

fn ip(args: &[&str]) {
    assert!(
        Command::new("ip").args(args).status().unwrap().success(),
        "ip {args:?}"
    );
}

fn wait_readable(port: &LinuxRawPort) {
    let mut fd = libc::pollfd {
        fd: port.raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: fd is a single initialized pollfd, valid for the call.
    assert_eq!(
        unsafe { libc::poll(&mut fd, 1, 2000) },
        1,
        "veth receive timeout"
    );
    assert_ne!(
        fd.revents & libc::POLLIN,
        0,
        "unexpected poll status {}",
        fd.revents
    );
}

fn check_carrier(port: &mut LinuxRawPort, expected: LinkState) {
    let stop = Instant::now() + Duration::from_secs(2);
    while port.refresh_link_state().unwrap() != expected {
        assert!(Instant::now() < stop, "veth carrier did not converge");
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Fixture {
    master: RedundantPort<LinuxRawPort>,
    peers: [LinuxRawPort; 2],
    chain: VirtualBus<3>,
    packets: [usize; 2],
    short_rx: usize,
}

impl Fixture {
    fn open() -> Self {
        // Never repurpose an existing interface, even when invoked by hand.
        let links = Command::new("ip")
            .args(["-j", "link", "show"])
            .output()
            .unwrap();
        let interfaces: Vec<serde_json::Value> = serde_json::from_slice(&links.stdout).unwrap();
        assert_eq!(
            interfaces.len(),
            1,
            "use scripts/test-raw-veth.sh in a fresh netns"
        );
        assert_eq!(interfaces[0]["ifname"], "lo");
        for (a, b) in [("esop_m0", "esop_s0"), ("esop_m1", "esop_s1")] {
            ip(&["link", "add", a, "type", "veth", "peer", "name", b]);
            for dev in [a, b] {
                ip(&["link", "set", "dev", dev, "mtu", "2048", "up"]);
            }
        }
        let open = |dev| {
            let mut p = LinuxRawPort::open(dev).unwrap();
            check_carrier(&mut p, LinkState::Up);
            p
        };
        Self {
            master: RedundantPort::new(open("esop_m0"), open("esop_m1"), 3_000_000_000).unwrap(),
            peers: [open("esop_s0"), open("esop_s1")],
            chain: VirtualBus::new(fixtures::mixed_vendor_dual_axis_io()).unwrap(),
            packets: [0; 2],
            short_rx: 0,
        }
    }

    fn change_primary(&mut self, up: bool) {
        ip(&[
            "link",
            "set",
            "dev",
            "esop_s0",
            if up { "up" } else { "down" },
        ]);
        let expected = if up { LinkState::Up } else { LinkState::Down };
        check_carrier(&mut self.peers[0], expected);
        check_carrier(self.master.ports_mut().0, expected);
        self.master.refresh_links();
    }

    fn advance(&mut self, delta: u64) -> Result<(), RedundancyError<io::Error>> {
        self.chain.advance_by(delta).unwrap();
        Ok(())
    }

    fn discover(&mut self) {
        let report = discovery::probe(
            self,
            |p| {
                p.advance(50_000).unwrap();
                Ok(())
            },
            5_000_000_000,
        )
        .expect("identity scan over AF_PACKET");
        assert_eq!(report.slaves.len(), 3);
        assert!(!report.hardware_qualified);
        for (observed, device) in report.slaves.iter().zip(mixed::PRODUCT_CONFIG.slaves) {
            assert_eq!(observed.vendor_id, device.identity.vendor_id);
            assert_eq!(observed.product_code, device.identity.product_code);
            assert_eq!(observed.revision, device.identity.revision);
            assert_eq!(observed.station_address, device.station_address);
        }
        assert_eq!(self.master.snapshot().pending, 0);
    }
}

impl EthercatPort for Fixture {
    type Error = RedundancyError<io::Error>;
    fn link_state(&self) -> LinkState {
        self.master.link_state()
    }
    fn now_ns(&self) -> u64 {
        self.chain.now_ns()
    }
    fn rx_poll(&mut self, dst: &mut [u8; MTU]) -> Result<RxPoll, Self::Error> {
        self.master.rx_poll(dst)
    }
    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        self.master.tx_submit(frame)?;
        let active = self.master.snapshot().active.unwrap();
        let index = usize::from(active == RedundantPath::Backup);
        let peer = &mut self.peers[index];
        // Synchronously drive only the fixture side. Each request and reply
        // crosses the kernel, without making the production rx_poll block.
        wait_readable(peer);
        let mut bytes = [0u8; MTU];
        let result = peer.rx_poll(&mut bytes).unwrap();
        let RxPoll::Frame(n) = result else {
            panic!(
                "missing request on {active:?}: {result:?}, counts {:?}",
                self.packets
            )
        };
        assert_eq!(n, frame.len());
        assert_eq!(&bytes[12..n], &frame[12..]);
        self.packets[index] += 1;
        self.chain.tx_submit(&bytes[..n]).unwrap();
        let RxPoll::Frame(mut n) = self.chain.rx_poll(&mut bytes).unwrap() else {
            panic!("missing reply")
        };
        if n == 64 && FrameView::parse(&bytes[..n]).unwrap().payload.len() <= 44 {
            n = 60;
            self.short_rx += 1;
        }
        peer.tx_submit(&bytes[..n]).unwrap();
        let (a, b) = self.master.ports_mut();
        wait_readable(if index == 0 { a } else { b });
        Ok(())
    }
}

#[test]
#[ignore = "requires isolated Linux network namespace, run make test-raw-veth"]
fn linux_veth_mixed_vendor_failover_and_inhibited_op() {
    let mut port = Fixture::open();
    let mut oversized = [0u8; MTU + 1];
    oversized[..6].fill(0xff);
    oversized[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
    oversized[12..14].copy_from_slice(&[0x88, 0xa4]);
    // Send directly from the test peer to exercise truncation at the receiving MAC boundary.
    // SAFETY: the socket remains open and the entire input slice is readable.
    let sent = unsafe {
        libc::send(
            port.peers[0].raw_fd(),
            oversized.as_ptr().cast(),
            oversized.len(),
            0,
        )
    };
    assert_eq!(sent, oversized.len() as isize);
    let primary = port.master.ports_mut().0;
    wait_readable(primary);
    assert_eq!(
        primary.rx_poll(&mut [0; MTU]).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    port.discover();
    assert_eq!(port.packets[1], 0);
    let count = port.packets[0];
    assert!(count > 0 && port.short_rx > 0);
    port.change_primary(false);
    assert_eq!(port.master.snapshot().active, Some(RedundantPath::Backup));
    port.discover();
    assert_eq!(port.packets, [count, count]);
    port.change_primary(true);
    assert_eq!(port.master.snapshot().active, Some(RedundantPath::Backup));
    port.master.recover(RedundantPath::Primary).unwrap();

    let product = &mixed::PRODUCT_CONFIG;
    let procbuf = ProcBuf::<2, 16, 2, 64>::new(product.metadata.robot_id, 71);
    let mut startup = MasterStartup::<3, 2, 2, 512, 64>::start::<RedundancyError<io::Error>>(
        product,
        71,
        port.now_ns(),
        MasterStartupConfig {
            dc_sync_window: Some(MasterDcSyncWindow::new(1000)),
            ..MasterStartupConfig::linux_raw()
        },
    )
    .unwrap();
    startup
        .run_until_ready(&mut port, 12_000, Fixture::advance)
        .unwrap();
    let mut ready = startup.finish::<8, 1024, 16, 64, 64, 8>(&procbuf).unwrap();
    let mut storage = ready.build_domain_storage::<512, 4>().unwrap();
    let period = product.metadata.base_period_ns;
    port.advance(period).unwrap();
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
    // The IO client retains its own handle while the runtime diagnoses
    // two drives through the same mailbox scheduler.
    let io_id = runtime
        .submit_sdo_upload(
            2,
            0x1018,
            1,
            SdoAccess::Single,
            origin,
            origin + 200 * period,
        )
        .unwrap();
    runtime.start_drive_identity_check(500_000_000).unwrap();
    for _ in 0..200 {
        port.advance(period).unwrap();
        let now = port.now_ns();
        let cycle = runtime
            .run_cycle(&mut port, now, CycleInputs::inhibited())
            .unwrap();
        let rx = &cycle.service_report.received().report;
        assert_eq!(
            (rx.wkc_mismatches, rx.corrupt_frames, rx.timed_out_datagrams),
            (0, 0, 0)
        );
        assert!(!runtime.snapshot().motion_permit_active);
        while runtime.pop_monitor_event().is_some() {}
        while runtime.pop_procbuf_event().is_some() {}
    }
    assert!(runtime.snapshot().dc_locked);
    assert!(
        runtime
            .snapshot()
            .domains
            .iter()
            .all(|q| q.valid && q.complete)
    );
    let check = runtime.drive_identity_check().unwrap();
    assert!(check.passed(), "{check:?}");
    assert_eq!(check.rows().len(), 2);
    for row in check.rows() {
        assert_eq!(row.sii, product.slaves[usize::from(row.position)].identity);
        assert_eq!(row.coe[0], Some(row.sii.vendor_id));
    }
    assert_eq!(
        runtime.sdo_result(io_id).unwrap(),
        product.slaves[2].identity.vendor_id.to_le_bytes()
    );
    runtime.release_sdo(io_id).unwrap();
    assert_eq!(runtime.snapshot().sdo_outstanding, 0);
    runtime
        .begin_shutdown(port.now_ns(), port.now_ns() + period * 20)
        .unwrap();
    port.advance(period).unwrap();
    let now = port.now_ns();
    assert_eq!(
        runtime.step_shutdown(&mut port, now).unwrap(),
        MasterShutdownStatus::Settled
    );
    let stats = port.master.snapshot();
    assert_eq!(
        (
            stats.failovers,
            stats.recoveries,
            stats.rejected,
            stats.expired
        ),
        (1, 1, 0, 0)
    );
    assert_eq!(port.packets[1], count);
    println!(
        "AF_PACKET primary/backup requests {:?}, {} short replies, 200 inhibited cycles, 8 drive identity fields and one IO vendor ID",
        port.packets, port.short_rx
    );
}
