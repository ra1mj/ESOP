use esop_cfggen::generate;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(1);
const ARTIFACTS: [&str; 6] = [
    "device_inventory.json",
    "esop_product_config.h",
    "esop_product_config.rs",
    "procbuf_layout.json",
    "product_config.json",
    "robot_build_input.json",
];

struct Fixture {
    root: PathBuf,
    product: PathBuf,
    esi: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("esop-cfggen-{}-{sequence}", std::process::id()));
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        fs::create_dir_all(root.join("esi")).unwrap();
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/examples/sim-dual-axis");
        let product = root.join("product.json");
        let esi = root.join("esi/esop-sim.xml");
        fs::copy(source.join("product.json"), &product).unwrap();
        fs::copy(source.join("esi/esop-sim.xml"), &esi).unwrap();
        Self { root, product, esi }
    }

    fn output(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn edit_product(&self, edit: impl FnOnce(&mut Value)) {
        let mut value: Value = serde_json::from_slice(&fs::read(&self.product).unwrap()).unwrap();
        edit(&mut value);
        fs::write(&self.product, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    }

    fn edit_esi(&self, edit: impl FnOnce(String) -> String) {
        let source = fs::read_to_string(&self.esi).unwrap();
        fs::write(&self.esi, edit(source)).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn artifact_bytes(output: &Path) -> Vec<Vec<u8>> {
    ARTIFACTS
        .iter()
        .map(|name| fs::read(output.join(name)).unwrap())
        .collect()
}

#[test]
fn executable_help_generation_and_failures() {
    use std::process::Command;

    for flag in ["-h", "--help"] {
        let output = Command::new(env!("CARGO_BIN_EXE_esop-cfggen"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success(), "help must succeed: {output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("usage:"));
        assert!(output.stderr.is_empty());
    }
    let fixture = Fixture::new();
    let directory = fixture.output("cli");
    let output = Command::new(env!("CARGO_BIN_EXE_esop-cfggen"))
        .arg("--input")
        .arg(&fixture.product)
        .arg("--output")
        .arg(&directory)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let golden =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/examples/sim-dual-axis/expected");
    assert_eq!(artifact_bytes(&directory), artifact_bytes(&golden));

    for args in [vec![], vec!["--unknown"], vec!["--input"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_esop-cfggen"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
    fixture.edit_product(|product| product["unknown"] = Value::Bool(true));
    let failed = fixture.output("invalid");
    let output = Command::new(env!("CARGO_BIN_EXE_esop-cfggen"))
        .arg("--input")
        .arg(&fixture.product)
        .arg("--output")
        .arg(&failed)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!failed.exists());
}

#[test]
fn runtime_sdo_capacities_are_defaulted_hashed_and_reported_independently_of_mailboxes() {
    let fixture = Fixture::new();
    let first = fixture.output("defaults");
    let summary = generate(&fixture.product, &first).unwrap();
    let product: Value =
        serde_json::from_slice(&fs::read(first.join("product_config.json")).unwrap()).unwrap();
    assert_eq!(product["capacities"]["runtime_sdo_requests"], 8);
    assert_eq!(product["capacities"]["max_sdo_object_bytes"], 1024);
    let resources: Value =
        serde_json::from_slice(&fs::read(first.join("robot_build_input.json")).unwrap()).unwrap();
    assert_eq!(resources["resources"]["runtime_sdo_requests"], 8);
    assert_eq!(resources["resources"]["max_sdo_object_bytes"], 1024);
    assert_eq!(resources["resources"]["sdo_object_storage_bytes"], 8192);
    assert!(
        fs::read_to_string(first.join("esop_product_config.rs"))
            .unwrap()
            .contains("pub const PRODUCT_RUNTIME_SDO_REQUESTS: usize = 8;")
    );
    assert!(
        fs::read_to_string(first.join("esop_product_config.rs"))
            .unwrap()
            .contains("pub const PRODUCT_MAX_SDO_OBJECT_BYTES: usize = 1024;")
    );
    assert!(
        fs::read_to_string(first.join("esop_product_config.h"))
            .unwrap()
            .contains("#define ESOP_RUNTIME_SDO_REQUESTS 8u")
    );
    assert!(
        fs::read_to_string(first.join("esop_product_config.h"))
            .unwrap()
            .contains("#define ESOP_MAX_SDO_OBJECT_BYTES 1024u")
    );

    fixture.edit_product(|product| {
        product["capacities"]["runtime_sdo_requests"] = 8.into();
        product["capacities"]["max_sdo_object_bytes"] = 1024.into();
    });
    let explicit = fixture.output("explicit-defaults");
    assert_eq!(
        generate(&fixture.product, &explicit).unwrap().config_sha256,
        summary.config_sha256
    );
    assert_eq!(artifact_bytes(&explicit), artifact_bytes(&first));

    fixture.edit_product(|product| {
        product["capacities"]["runtime_sdo_requests"] = 16.into();
        product["capacities"]["max_sdo_object_bytes"] = 2048.into();
    });
    let expanded = fixture.output("expanded");
    assert_ne!(
        generate(&fixture.product, &expanded).unwrap().config_sha256,
        summary.config_sha256
    );
    let expanded_product: Value =
        serde_json::from_slice(&fs::read(expanded.join("product_config.json")).unwrap()).unwrap();
    let expanded: Value =
        serde_json::from_slice(&fs::read(expanded.join("robot_build_input.json")).unwrap())
            .unwrap();
    assert_eq!(expanded["resources"]["sdo_object_storage_bytes"], 32768);
    // Declaring a larger object buffer never inflates the physical mailbox.
    assert_eq!(
        expanded_product["slaves"][0]["mailbox"]["send_capacity"],
        64
    );
}

#[test]
fn runtime_sdo_capacities_reject_zero_excess_and_unknown_fields_before_publication() {
    for (field, value) in [
        ("runtime_sdo_requests", 0),
        ("runtime_sdo_requests", 65),
        ("max_sdo_object_bytes", 0),
        ("max_sdo_object_bytes", 65537),
    ] {
        let fixture = Fixture::new();
        fixture.edit_product(|product| product["capacities"][field] = value.into());
        let output = fixture.output("invalid");
        assert!(
            generate(&fixture.product, &output)
                .unwrap_err()
                .to_string()
                .contains("runtime_sdo_requests must be")
        );
        assert!(!output.exists());
    }
    let fixture = Fixture::new();
    fixture.edit_product(|product| product["capacities"]["runtime_sdo_request"] = 8.into());
    assert!(
        generate(&fixture.product, &fixture.output("unknown"))
            .unwrap_err()
            .to_string()
            .contains("unknown field")
    );

    for (requests, bytes) in [(1, 1), (64, 65536)] {
        let fixture = Fixture::new();
        fixture.edit_product(|product| {
            product["capacities"]["runtime_sdo_requests"] = requests.into();
            product["capacities"]["max_sdo_object_bytes"] = bytes.into();
        });
        generate(&fixture.product, &fixture.output("bounded")).unwrap();
    }
}

#[test]
fn generated_nonstandard_mailbox_sm_indices_bind_the_transport_and_repeat_registers() {
    let fixture = Fixture::new();
    fixture.edit_esi(|xml| {
        let outgoing = "<Sm Enable=\"1\" StartAddress=\"#x1000\" DefaultSize=\"64\" ControlByte=\"#x26\">MBoxOut</Sm>";
        let incoming = "<Sm Enable=\"1\" StartAddress=\"#x1100\" DefaultSize=\"64\" ControlByte=\"#x22\">MBoxIn</Sm>";
        xml.replace(&format!("{outgoing}\n        {incoming}"), &format!("{incoming}\n        {outgoing}"))
    });
    let output = fixture.output("nonstandard");
    generate(&fixture.product, &output).unwrap();
    let rust = fs::read_to_string(output.join("esop_product_config.rs")).unwrap();
    assert!(rust.contains("MailboxConfig::new(0x1000, 64, 0x1100, 64).with_sync_managers(1, 0).with_status_bit(MailboxStatusBit::sync_manager_mailbox_full(0))"));
    let product: Value =
        serde_json::from_slice(&fs::read(output.join("product_config.json")).unwrap()).unwrap();
    assert_eq!(product["slaves"][0]["mailbox"]["send_sync_manager"], 1);
    assert_eq!(product["slaves"][0]["mailbox"]["receive_sync_manager"], 0);
    assert_eq!(
        product["slaves"][0]["mailbox"]["status_bit"]["address"],
        "0x0805"
    );
}

#[test]
fn checked_in_load_products_cover_the_actual_prd_q1_q2_q4_topologies() {
    let fixture = Fixture::new();
    for (name, axes, slaves, domains, period, payload_limit, payload_bytes) in [
        ("q1", 32, 32, 1, 1_000_000, 1024, 904),
        ("q2", 16, 17, 2, 500_000, 512, 459),
        ("q4", 16, 17, 2, 1_000_000, 768, 459),
    ] {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/examples/sim-r0-r2-load")
            .join(name);
        let output = fixture.output(name);
        generate(&root.join("product.json"), &output).unwrap();
        assert!(
            artifact_bytes(&output) == artifact_bytes(&root.join("expected")),
            "{name} generated artifacts drifted"
        );
        let product: Value =
            serde_json::from_slice(&fs::read(output.join("product_config.json")).unwrap()).unwrap();
        let input: Value =
            serde_json::from_slice(&fs::read(output.join("robot_build_input.json")).unwrap())
                .unwrap();
        assert_eq!(product["axes"].as_array().unwrap().len(), axes);
        assert_eq!(product["slaves"].as_array().unwrap().len(), slaves);
        assert_eq!(product["domains"].as_array().unwrap().len(), domains);
        assert_eq!(product["cycle"]["base_period_ns"], period);
        assert_eq!(input["process_data"]["pdo_bytes_per_cycle"], payload_bytes);
        assert!(
            input["process_data"]["pdo_bytes_per_cycle"]
                .as_u64()
                .unwrap()
                <= payload_limit
        );
        assert_eq!(input["resources"]["runtime_sdo_requests"], 8);
        assert_eq!(input["resources"]["max_sdo_object_bytes"], 1024);
        assert_eq!(input["resources"]["sdo_object_storage_bytes"], 8192);
        assert_eq!(input["qualification"]["passed"], false);
        assert!(product["slave_copies"].as_array().unwrap().is_empty());
        assert_eq!(
            product["slaves"][0]["dc_sync_timing"]["cycle_time0_ns"],
            period
        );
        assert_eq!(product["slaves"][0]["sii_dc_mode"]["cycle_time0_ns"], 0);
        assert_eq!(product["slaves"][0]["sii_dc_mode"]["sync0_cycle_factor"], 1);
        if name == "q1" {
            assert_eq!(product["slaves"][0]["product_code"], "0x00004023");
            assert!(product["pdo_entries"].as_array().unwrap().iter().any(
                |entry| entry["slave_position"] == 0
                    && entry["object_index"] == "0x7000"
                    && entry["subindex"] == 1
                    && entry["bit_length"] == 16
            ));
        } else {
            assert_eq!(product["slaves"][16]["product_code"], "0x00007010");
            assert_eq!(product["slaves"][16]["serial"], "0x00000011");
            assert_eq!(product["slaves"][16]["requesting_id"], "0x0051");
            assert_eq!(product["domains"][1]["process_image_offset"], 1024);
        }
    }
}

#[test]
fn example_generation_is_deterministic_across_json_and_xml_formatting() {
    let fixture = Fixture::new();
    let first = fixture.output("first");
    let second = fixture.output("second");
    let first_summary = generate(&fixture.product, &first).unwrap();
    assert_eq!(first_summary.artifact_count, ARTIFACTS.len());

    let build_input: Value =
        serde_json::from_slice(&fs::read(first.join("robot_build_input.json")).unwrap()).unwrap();
    assert_eq!(build_input["process_data"]["pdo_bytes_per_cycle"], 42);
    assert_eq!(build_input["process_data"]["frame_count"], 2);
    assert_eq!(build_input["process_data"]["expected_wkc"], 6);
    assert_eq!(build_input["process_data"]["copy_bytes_per_cycle"], 4);
    assert_eq!(build_input["process_data"]["wire_bytes_per_cycle"], 181);
    assert_eq!(
        build_input["devices"]["coe_complete_access"][0],
        serde_json::json!({
            "name": "drive_left",
            "position": 0,
            "supported": true,
            "enabled": true,
        })
    );
    assert_eq!(
        build_input["devices"]["coe_complete_access"][1]["supported"],
        true
    );
    assert_eq!(
        build_input["devices"]["coe_complete_access"][1]["enabled"],
        false
    );
    assert_eq!(
        build_input["devices"]["coe_sdo_information"][0],
        serde_json::json!({
            "name": "drive_left",
            "position": 0,
            "supported": true,
            "enabled": true,
            "expectations": [
                {"slave_position": 0, "index": "0x603f", "subindex": 0, "data_type": "0x0006", "bit_length": 16, "required_access": 9},
                {"slave_position": 0, "index": "0x6040", "subindex": 0, "data_type": "0x0006", "bit_length": 16, "required_access": 6},
                {"slave_position": 0, "index": "0x6041", "subindex": 0, "data_type": "0x0006", "bit_length": 16, "required_access": 9},
                {"slave_position": 0, "index": "0x6060", "subindex": 0, "data_type": "0x0002", "bit_length": 8, "required_access": 6},
                {"slave_position": 0, "index": "0x6061", "subindex": 0, "data_type": "0x0002", "bit_length": 8, "required_access": 9},
                {"slave_position": 0, "index": "0x6064", "subindex": 0, "data_type": "0x0004", "bit_length": 32, "required_access": 9},
                {"slave_position": 0, "index": "0x607a", "subindex": 0, "data_type": "0x0004", "bit_length": 32, "required_access": 6},
            ],
        })
    );
    assert_eq!(
        build_input["devices"]["coe_sdo_information"][1],
        serde_json::json!({
            "name": "drive_right",
            "position": 1,
            "supported": true,
            "enabled": false,
            "expectations": [],
        })
    );
    assert_eq!(
        build_input["devices"]["coe_sdo_information"][2]["supported"],
        false
    );
    assert_eq!(
        build_input["devices"]["requesting_id"][0],
        serde_json::json!({
            "name": "drive_left",
            "position": 0,
            "supported": true,
            "expected": "0x0041",
        })
    );
    assert_eq!(
        build_input["devices"]["requesting_id"][1]["expected"],
        "0x0042"
    );
    assert_eq!(
        build_input["devices"]["requesting_id"][2],
        serde_json::json!({
            "name": "io_block",
            "position": 2,
            "supported": false,
            "expected": null,
        })
    );

    let inventory: Value =
        serde_json::from_slice(&fs::read(first.join("device_inventory.json")).unwrap()).unwrap();
    assert_eq!(inventory["devices"][0]["mailbox"]["send_address"], 0x1000);
    assert_eq!(inventory["devices"][0]["mailbox"]["send_capacity"], 64);
    assert_eq!(inventory["devices"][0]["watchdog"]["divider"], 2500);
    assert_eq!(
        inventory["devices"][0]["coe_complete_access_supported"],
        true
    );
    assert_eq!(inventory["devices"][0]["coe_complete_access_enabled"], true);
    assert_eq!(
        inventory["devices"][1]["coe_complete_access_supported"],
        true
    );
    assert_eq!(
        inventory["devices"][1]["coe_complete_access_enabled"],
        false
    );
    assert_eq!(
        inventory["devices"][2]["coe_complete_access_supported"],
        false
    );
    assert_eq!(
        inventory["devices"][0]["coe_sdo_information_supported"],
        true
    );
    assert_eq!(inventory["devices"][0]["coe_sdo_information_enabled"], true);
    assert_eq!(
        inventory["devices"][0]["sdo_information_expectations"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    assert_eq!(
        inventory["devices"][1]["coe_sdo_information_supported"],
        true
    );
    assert_eq!(
        inventory["devices"][1]["coe_sdo_information_enabled"],
        false
    );
    assert_eq!(
        inventory["devices"][2]["coe_sdo_information_supported"],
        false
    );
    assert_eq!(inventory["devices"][0]["requesting_id_supported"], true);
    assert_eq!(inventory["devices"][0]["requesting_id"], "0x0041");
    assert_eq!(inventory["devices"][1]["requesting_id"], "0x0042");
    assert_eq!(inventory["devices"][2]["requesting_id_supported"], false);
    assert!(inventory["devices"][2]["requesting_id"].is_null());
    assert_eq!(
        inventory["devices"][0]["watchdog"]["process_data_intervals"],
        100
    );
    assert!(inventory["devices"][2].get("watchdog").is_none());
    assert_eq!(
        inventory["devices"][0]["mailbox"]["send_control_byte"],
        0x26
    );
    assert_eq!(inventory["devices"][0]["mailbox"]["send_sync_manager"], 0);
    assert_eq!(
        inventory["devices"][0]["mailbox"]["receive_sync_manager"],
        1
    );
    assert_eq!(
        inventory["devices"][0]["mailbox"]["status_bit"]["address"],
        "0x080d"
    );
    assert_eq!(
        inventory["devices"][0]["mailbox"]["status_bit"]["mask"],
        0x08
    );
    assert!(
        inventory["devices"][2]["mailbox"]
            .get("status_bit")
            .is_none()
    );
    assert_eq!(
        inventory["devices"][2]["mailbox"]["receive_address"],
        0x1300
    );

    let product: Value =
        serde_json::from_slice(&fs::read(first.join("product_config.json")).unwrap()).unwrap();
    assert_eq!(product["slaves"][0]["mailbox"]["receive_capacity"], 64);
    assert_eq!(product["slaves"][0]["coe_complete_access_enabled"], true);
    assert_eq!(product["slaves"][1]["coe_complete_access_enabled"], false);
    assert_eq!(product["slaves"][0]["coe_sdo_information_enabled"], true);
    assert_eq!(product["slaves"][1]["coe_sdo_information_enabled"], false);
    assert_eq!(product["slaves"][0]["requesting_id_supported"], true);
    assert_eq!(product["slaves"][0]["requesting_id"], "0x0041");
    assert_eq!(product["slaves"][1]["requesting_id"], "0x0042");
    assert_eq!(
        product["slaves"][0]["sdo_information_expectations"][0]["index"],
        "0x603f"
    );
    assert_eq!(
        product["slaves"][0]["sdo_information_expectations"][6]["index"],
        "0x607a"
    );
    assert_eq!(product["slaves"][2]["mailbox"]["send_capacity"], 32);
    assert_eq!(product["slaves"][0]["sii_sync_manager_count"], 4);
    assert_eq!(product["slaves"][0]["sii_enabled_sync_managers"], 15);
    assert_eq!(product["slaves"][0]["sii_fmmu_count"], 3);
    assert_eq!(product["slaves"][2]["sii_fmmu_count"], 2);
    assert_eq!(product["domains"][0]["process_image_bytes"], 33);
    assert_eq!(product["domains"][0]["input_bytes"], 19);
    assert_eq!(product["domains"][0]["expected_wkc"], 4);
    assert_eq!(product["domains"][0]["input_expected_wkc"], 2);
    assert_eq!(product["datagrams"][1]["payload_len"], 19);
    assert_eq!(product["datagrams"][1]["expected_wkc"], 2);
    assert_eq!(
        product["slaves"][0]["mapped_mailbox_status"]["domain_bit_offset"],
        256
    );
    assert_eq!(
        product["slaves"][1]["mapped_mailbox_status"]["domain_bit_offset"],
        257
    );
    assert_eq!(
        product["slaves"][0]["mapped_mailbox_status"]["fmmu_index"],
        2
    );
    assert_eq!(
        product["slaves"][0]["mapped_mailbox_status"]["logical_start"],
        "0x00001020"
    );
    assert_eq!(
        product["slaves"][1]["mapped_mailbox_status"]["logical_start_bit"],
        1
    );
    assert_eq!(
        product["slaves"][0]["mapped_mailbox_status"]["physical_start"],
        "0x080d"
    );
    assert!(product["slaves"][2].get("mapped_mailbox_status").is_none());
    assert_eq!(product["slaves"][0]["sii_fmmu_usages"][0], "outputs");
    assert_eq!(product["slaves"][0]["sii_fmmu_usages"][1], "inputs");
    assert_eq!(
        product["slaves"][0]["sii_fmmu_usages"][2],
        "sync_manager_status"
    );
    assert_eq!(product["slaves"][2]["sii_fmmu_usages"][2], "unused");
    assert_eq!(
        product["slaves"][0]["sii_fmmu_usages"]
            .as_array()
            .unwrap()
            .len(),
        16
    );
    assert_eq!(product["slaves"][0]["dc"]["required"], true);
    assert_eq!(product["slaves"][0]["watchdog"]["divider"], 2500);
    assert_eq!(
        product["slaves"][0]["watchdog"]["process_data_intervals"],
        100
    );
    assert!(product["slaves"][2].get("watchdog").is_none());
    assert_eq!(product["slaves"][0]["dc"]["reference_clock"], true);
    assert_eq!(product["slaves"][0]["dc"]["op_mode"], "DcSync");
    assert_eq!(product["slaves"][0]["sii_dc_mode"]["name"], "DcSync");
    assert_eq!(
        product["slaves"][0]["sii_dc_mode"]["assign_activate"],
        0x0300
    );
    assert_eq!(
        product["slaves"][0]["dc_sync_timing"]["cycle_time0_ns"],
        1_000_000
    );
    assert_eq!(product["slaves"][0]["dc_sync_timing"]["cycle_time1_ns"], 0);
    assert_eq!(
        product["slaves"][0]["dc_sync_timing"]["assign_activate"],
        0x0300
    );
    assert_eq!(product["slaves"][1]["dc"]["required"], true);
    assert_eq!(product["slaves"][1]["dc"]["reference_clock"], false);
    assert_eq!(product["slaves"][2]["dc"]["required"], false);
    assert_eq!(product["slave_copies"][0]["name"], "left_position_to_io");
    assert_eq!(product["slave_copies"][0]["source_pdo_index"], 9);
    assert_eq!(product["slave_copies"][0]["target_pdo_index"], 15);
    assert_eq!(product["slave_copies"][0]["target_quality_pdo_index"], 16);
    assert_eq!(product["slave_copies"][0]["payload_bytes"], 4);

    let header = fs::read_to_string(first.join("esop_product_config.h")).unwrap();
    assert!(header.contains("uint16_t mailbox_send_address"));
    assert!(header.contains("uint8_t mailbox_send_sync_manager"));
    assert!(header.contains("uint8_t mailbox_receive_sync_manager"));
    assert!(header.contains("uint8_t has_mailbox_status_bit"));
    assert!(header.contains("uint16_t mailbox_status_bit_address"));
    assert!(header.contains("uint8_t mailbox_status_bit_mask"));
    assert!(header.contains("esop_mailbox_status_mapping_t"));
    assert!(
        header.contains("static const esop_mailbox_status_mapping_t esop_mailbox_status_mappings")
    );
    assert!(header.contains(
        "0u, 1u, 0u, 256u, 1u, 2u, UINT32_C(0x00001020), 0u, 0u, UINT16_C(0x080d), 3u, 1u, 1u"
    ));
    assert!(header.contains("uint8_t sii_sync_manager_count"));
    assert!(header.contains("uint16_t sii_enabled_sync_managers"));
    assert!(header.contains("#define ESOP_SII_FMMU_CAPACITY 16u"));
    assert!(header.contains("uint8_t sii_fmmu_count"));
    assert!(header.contains("uint8_t sii_fmmu_usages[ESOP_SII_FMMU_CAPACITY]"));
    assert!(header.contains("uint8_t dc_required"));
    assert!(header.contains("uint8_t dc_reference_clock"));
    assert!(header.contains("const char *dc_op_mode"));
    assert!(header.contains("uint16_t dc_assign_activate"));
    assert!(header.contains("uint8_t has_dc_sync_timing"));
    assert!(header.contains("uint32_t dc_sync_cycle_time1_ns"));
    assert!(header.contains("uint8_t has_watchdog"));
    assert!(header.contains("uint8_t has_watchdog_divider"));
    assert!(header.contains("uint16_t watchdog_divider"));
    assert!(header.contains("uint8_t has_process_data_watchdog"));
    assert!(header.contains("uint16_t process_data_watchdog_intervals"));
    assert!(header.contains("uint8_t requesting_id_supported"));
    assert!(header.contains("uint8_t has_requesting_id"));
    assert!(header.contains("uint16_t requesting_id"));
    assert!(header.contains("uint8_t coe_complete_access_supported"));
    assert!(header.contains("uint8_t coe_complete_access_enabled"));
    assert!(header.contains("uint8_t coe_sdo_information_supported"));
    assert!(header.contains("uint8_t coe_sdo_information_enabled"));
    assert!(header.contains("esop_sdo_information_expectation_t"));
    assert!(header.contains("#define ESOP_SDO_INFORMATION_COUNT 7u"));
    assert!(header.contains("UINT16_C(0x603f), 0u, UINT16_C(0x0006), 16u, UINT8_C(0x09)"));
    assert!(header.contains("esop_slave_copy_config_t"));
    assert!(header.contains("#define ESOP_SLAVE_COPY_COUNT 1u"));
    assert!(header.contains("\"left_position_to_io\", 9u, 15u, 16u"));
    assert!(header.contains("UINT16_C(0x1000), UINT16_C(64), UINT16_C(0x1100), UINT16_C(64)"));
    assert!(header.contains("4u, UINT16_C(0x000f)"));
    assert!(header.contains("1u, UINT16_C(0x080d), UINT8_C(0x08), 1u"));
    assert!(header.contains("3u, {1u, 2u, 3u, 0u"));

    let rust = fs::read_to_string(first.join("esop_product_config.rs")).unwrap();
    assert!(rust.contains(
        "MailboxConfig::new(0x1000, 64, 0x1100, 64).with_status_bit(MailboxStatusBit::sync_manager_mailbox_full(1))"
    ));
    assert!(rust.contains("MailboxConfig::new(0x1200, 32, 0x1300, 32)"));
    assert!(rust.contains("mailbox_send_sync_manager: 0"));
    assert!(rust.contains("mailbox_send_control_byte: 0x26"));
    assert!(rust.contains("MailboxReceiveSyncManager::new(1, 0x1100, 64, 0x22)"));
    assert!(rust.contains("MailboxReceiveSyncManager::new(1, 0x1300, 32, 0x22)"));
    assert!(rust.contains("sii_sync_manager_count: 4"));
    assert!(rust.contains("sii_enabled_sync_managers: 0x000f"));
    assert!(rust.contains("sii_fmmu_count: 3"));
    assert!(rust.contains("SiiFmmuUsage::SyncManagerStatus"));
    assert!(rust.contains("SiiFmmuUsage::Outputs"));
    assert!(rust.contains("SiiFmmuUsage::Inputs"));
    assert!(rust.contains("mapped_mailbox_status: Some(MailboxMappedStatusBit::new(0, 256, 1, FmmuConfig { index: 2, logical_start: 0x00001020"));
    assert!(rust.contains("mapped_mailbox_status: Some(MailboxMappedStatusBit::new(0, 257, 1, FmmuConfig { index: 2, logical_start: 0x00001020"));
    assert!(rust.contains("mapped_mailbox_status: None"));
    assert!(rust.contains("dc_required: true, dc_reference_clock: true"));
    assert!(rust.contains("dc_required: false, dc_reference_clock: false"));
    assert!(rust.contains("name: \"DcSync\", mode: SiiDcMode"));
    assert!(rust.contains("assign_activate: 0x0300"));
    assert!(rust.contains("dc_sync_timing: Some(DcSyncTiming"));
    assert!(rust.contains("cycle_time1_ns: 0"));
    assert!(rust.contains("watchdog: Some(EscWatchdogConfig::new(Some(2500), Some(100)))"));
    assert!(rust.contains("watchdog: None"));
    assert!(rust.contains("requesting_id_supported: true, requesting_id: Some(65)"));
    assert!(rust.contains("requesting_id_supported: true, requesting_id: Some(66)"));
    assert!(rust.contains("requesting_id_supported: false, requesting_id: None"));
    assert!(
        rust.contains("coe_complete_access_supported: true, coe_complete_access_enabled: true")
    );
    assert!(
        rust.contains("coe_complete_access_supported: true, coe_complete_access_enabled: false")
    );
    assert!(rust.contains("static PRODUCT_SDO_INFORMATION_0: [SdoInformationExpectation; 7]"));
    assert!(rust.contains("index: 0x603f, subindex: 0, data_type: CanopenDataType::Unsigned16"));
    assert!(rust.contains("required_access: SdoInformationRequiredAccess::from_raw(0x09)"));
    assert!(rust.contains("coe_sdo_information_supported: true, coe_sdo_information_enabled: true, sdo_information_expectations: &PRODUCT_SDO_INFORMATION_0"));
    assert!(rust.contains("coe_sdo_information_supported: true, coe_sdo_information_enabled: false, sdo_information_expectations: &PRODUCT_SDO_INFORMATION_1"));
    assert!(rust.contains("ProductSlaveCopyConfig"));
    assert!(rust.contains("name: \"left_position_to_io\", source_pdo_index: 9"));

    fixture.edit_product(|_| {});
    let xml = fs::read_to_string(&fixture.esi).unwrap();
    let compact = xml
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<String>();
    fs::write(&fixture.esi, compact).unwrap();
    let second_summary = generate(&fixture.product, &second).unwrap();

    assert_eq!(first_summary.config_sha256, second_summary.config_sha256);
    assert_eq!(artifact_bytes(&first), artifact_bytes(&second));
}

#[test]
fn requesting_id_capability_policy_and_hashes_are_strict() {
    let fixture = Fixture::new();
    let enabled = generate(&fixture.product, &fixture.output("id-enabled")).unwrap();
    fixture.edit_product(|product| {
        product["slaves"][0]
            .as_object_mut()
            .unwrap()
            .remove("identification");
    });
    let disabled_output = fixture.output("id-disabled");
    let disabled = generate(&fixture.product, &disabled_output).unwrap();
    assert_ne!(enabled.config_sha256, disabled.config_sha256);
    let disabled_product: Value =
        serde_json::from_slice(&fs::read(disabled_output.join("product_config.json")).unwrap())
            .unwrap();
    assert_eq!(
        disabled_product["slaves"][0]["requesting_id_supported"],
        true
    );
    assert!(disabled_product["slaves"][0]["requesting_id"].is_null());

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| {
        xml.replace(
            "        <Info><IdentificationReg134>true</IdentificationReg134></Info>\n",
            "",
        )
    });
    let error = generate(&fixture.product, &fixture.output("id-unsupported"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(
            "configures a Requesting ID but its ESI does not advertise IdentificationReg134 support"
        ),
        "{error}"
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        for index in [0usize, 1] {
            product["slaves"][index]
                .as_object_mut()
                .unwrap()
                .remove("identification");
        }
    });
    let supported_output = fixture.output("id-supported-hash");
    let supported = generate(&fixture.product, &supported_output).unwrap();
    let supported_inventory: Value =
        serde_json::from_slice(&fs::read(supported_output.join("device_inventory.json")).unwrap())
            .unwrap();
    fixture.edit_esi(|xml| {
        xml.replace(
            "        <Info><IdentificationReg134>true</IdentificationReg134></Info>\n",
            "",
        )
    });
    let unsupported_output = fixture.output("id-unsupported-hash");
    let unsupported = generate(&fixture.product, &unsupported_output).unwrap();
    let unsupported_inventory: Value = serde_json::from_slice(
        &fs::read(unsupported_output.join("device_inventory.json")).unwrap(),
    )
    .unwrap();
    assert_ne!(supported.config_sha256, unsupported.config_sha256);
    assert_ne!(
        supported_inventory["devices"][0]["esi_semantic_sha256"],
        unsupported_inventory["devices"][0]["esi_semantic_sha256"]
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["identification"]["unexpected"] = Value::Bool(true);
    });
    assert!(
        generate(&fixture.product, &fixture.output("id-unknown-field"))
            .unwrap_err()
            .to_string()
            .contains("unknown field `unexpected`")
    );
}

#[test]
fn complete_access_capability_policy_and_hashes_are_strict() {
    let fixture = Fixture::new();
    let enabled = generate(&fixture.product, &fixture.output("ca-enabled")).unwrap();
    fixture.edit_product(|product| {
        product["slaves"][0].as_object_mut().unwrap().remove("coe");
    });
    let disabled_output = fixture.output("ca-disabled");
    let disabled = generate(&fixture.product, &disabled_output).unwrap();
    assert_ne!(enabled.config_sha256, disabled.config_sha256);
    let product: Value =
        serde_json::from_slice(&fs::read(disabled_output.join("product_config.json")).unwrap())
            .unwrap();
    assert_eq!(product["slaves"][0]["coe_complete_access_supported"], true);
    assert_eq!(product["slaves"][0]["coe_complete_access_enabled"], false);

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| xml.replace(" CompleteAccess=\"true\"", ""));
    let error = generate(&fixture.product, &fixture.output("ca-unsupported"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("enables CoE Complete Access but its ESI does not advertise support"),
        "{error}"
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["coe"]["unexpected"] = Value::Bool(true);
    });
    assert!(
        generate(&fixture.product, &fixture.output("ca-unknown-field"))
            .unwrap_err()
            .to_string()
            .contains("unknown field `unexpected`")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0].as_object_mut().unwrap().remove("coe");
    });
    let supported_output = fixture.output("ca-supported-hash");
    let supported = generate(&fixture.product, &supported_output).unwrap();
    let supported_inventory: Value =
        serde_json::from_slice(&fs::read(supported_output.join("device_inventory.json")).unwrap())
            .unwrap();
    fixture.edit_esi(|xml| xml.replace(" CompleteAccess=\"true\"", ""));
    let unsupported_output = fixture.output("ca-unsupported-hash");
    let unsupported = generate(&fixture.product, &unsupported_output).unwrap();
    let unsupported_inventory: Value = serde_json::from_slice(
        &fs::read(unsupported_output.join("device_inventory.json")).unwrap(),
    )
    .unwrap();
    assert_ne!(supported.config_sha256, unsupported.config_sha256);
    assert_ne!(
        supported_inventory["devices"][0]["esi_semantic_sha256"],
        unsupported_inventory["devices"][0]["esi_semantic_sha256"]
    );
}

#[test]
fn sdo_information_capability_policy_expectations_and_hashes_are_strict() {
    let fixture = Fixture::new();
    let enabled = generate(&fixture.product, &fixture.output("sdoi-enabled")).unwrap();
    fixture.edit_product(|product| {
        product["slaves"][0]["coe"]["sdo_information"] = Value::Bool(false);
    });
    let disabled_output = fixture.output("sdoi-disabled");
    let disabled = generate(&fixture.product, &disabled_output).unwrap();
    assert_ne!(enabled.config_sha256, disabled.config_sha256);
    let product: Value =
        serde_json::from_slice(&fs::read(disabled_output.join("product_config.json")).unwrap())
            .unwrap();
    assert_eq!(product["slaves"][0]["coe_sdo_information_supported"], true);
    assert_eq!(product["slaves"][0]["coe_sdo_information_enabled"], false);
    assert_eq!(
        product["slaves"][0]["sdo_information_expectations"],
        serde_json::json!([])
    );

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| xml.replace(" SdoInfo=\"true\"", ""));
    let error = generate(&fixture.product, &fixture.output("sdoi-unsupported"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("enables CoE SDO Information but its ESI does not advertise support"),
        "{error}"
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["coe"]["sdo_information"] = Value::Bool(false);
    });
    let supported_output = fixture.output("sdoi-supported-hash");
    let supported = generate(&fixture.product, &supported_output).unwrap();
    let supported_inventory: Value =
        serde_json::from_slice(&fs::read(supported_output.join("device_inventory.json")).unwrap())
            .unwrap();
    fixture.edit_esi(|xml| xml.replace(" SdoInfo=\"true\"", ""));
    let unsupported_output = fixture.output("sdoi-unsupported-hash");
    let unsupported = generate(&fixture.product, &unsupported_output).unwrap();
    let unsupported_inventory: Value = serde_json::from_slice(
        &fs::read(unsupported_output.join("device_inventory.json")).unwrap(),
    )
    .unwrap();
    assert_ne!(supported.config_sha256, unsupported.config_sha256);
    assert_ne!(
        supported_inventory["devices"][0]["esi_semantic_sha256"],
        unsupported_inventory["devices"][0]["esi_semantic_sha256"]
    );

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| {
        xml.replace(
            "<Mailbox><CoE PdoAssign=\"1\" PdoConfig=\"1\" PdoUpload=\"1\"/></Mailbox>",
            "<Mailbox><CoE SdoInfo=\"true\"/></Mailbox>",
        )
    });
    fixture.edit_product(|product| {
        product["slaves"][2]["coe"] = serde_json::json!({"sdo_information": true});
    });
    let baseline_output = fixture.output("sdoi-type-baseline");
    let baseline = generate(&fixture.product, &baseline_output).unwrap();
    fixture.edit_esi(|xml| {
        xml.replacen(
            "<Name>Outputs</Name><DataType>UINT</DataType>",
            "<Name>Outputs</Name><DataType>INT</DataType>",
            1,
        )
    });
    let changed_output = fixture.output("sdoi-type-changed");
    let changed = generate(&fixture.product, &changed_output).unwrap();
    assert_ne!(baseline.config_sha256, changed.config_sha256);
    let baseline_product: Value =
        serde_json::from_slice(&fs::read(baseline_output.join("product_config.json")).unwrap())
            .unwrap();
    let changed_product: Value =
        serde_json::from_slice(&fs::read(changed_output.join("product_config.json")).unwrap())
            .unwrap();
    assert_eq!(
        baseline_product["slaves"][2]["sdo_information_expectations"][1]["data_type"],
        "0x0006"
    );
    assert_eq!(
        changed_product["slaves"][2]["sdo_information_expectations"][1]["data_type"],
        "0x0003"
    );
}

#[test]
fn slave_copy_references_and_target_ownership_fail_closed() {
    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slave_copies"][0]["source"]["index"] = Value::String("0x6fff".to_owned());
    });
    assert!(
        generate(&fixture.product, &fixture.output("copy-unknown-source"))
            .unwrap_err()
            .to_string()
            .contains("matched 0 selected Tx PDO entries")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slave_copies"][0]["source"] = product["slave_copies"][0]["target"].clone();
    });
    assert!(
        generate(&fixture.product, &fixture.output("copy-wrong-direction"))
            .unwrap_err()
            .to_string()
            .contains("has direction Rx, expected Tx")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slave_copies"][0]["source"] = serde_json::json!({
            "slave": "io_block",
            "index": "0x6000",
            "subindex": 1
        });
        product["slave_copies"][0]["target"] = serde_json::json!({
            "slave": "io_block",
            "index": "0x7000",
            "subindex": 1
        });
    });
    assert!(
        generate(&fixture.product, &fixture.output("copy-same-slave"))
            .unwrap_err()
            .to_string()
            .contains("SameSlave")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slave_copies"][0]["target"]["index"] = Value::String("0x7000".to_owned());
    });
    assert!(
        generate(&fixture.product, &fixture.output("copy-width"))
            .unwrap_err()
            .to_string()
            .contains("InvalidWidth")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        let mut duplicate = product["slave_copies"][0].clone();
        duplicate["name"] = Value::String("duplicate_target".to_owned());
        product["slave_copies"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
    });
    assert!(
        generate(&fixture.product, &fixture.output("copy-overlap"))
            .unwrap_err()
            .to_string()
            .contains("TargetOverlap")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slave_copies"][0]["source"]["unexpected"] = Value::Bool(true);
    });
    assert!(
        generate(&fixture.product, &fixture.output("copy-unknown-field"))
            .unwrap_err()
            .to_string()
            .contains("unknown field `unexpected`")
    );
}

#[test]
fn watchdog_policy_hashes_and_invalid_declarations_are_strict() {
    let fixture = Fixture::new();
    let baseline = generate(&fixture.product, &fixture.output("watchdog-baseline")).unwrap();
    fixture.edit_product(|product| {
        product["slaves"][0]
            .as_object_mut()
            .unwrap()
            .remove("watchdog");
        product["slaves"][1]
            .as_object_mut()
            .unwrap()
            .remove("watchdog");
    });
    let changed = generate(&fixture.product, &fixture.output("watchdog-absent")).unwrap();
    assert_ne!(baseline.config_sha256, changed.config_sha256);

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["watchdog"] = serde_json::json!({});
    });
    assert!(
        generate(&fixture.product, &fixture.output("watchdog-empty"))
            .unwrap_err()
            .to_string()
            .contains("invalid watchdog configuration: Empty")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["watchdog"] = serde_json::json!({ "divider": 0 });
    });
    assert!(
        generate(&fixture.product, &fixture.output("watchdog-zero-divider"))
            .unwrap_err()
            .to_string()
            .contains("ZeroDivider")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["watchdog"] = serde_json::json!({ "process_data_intervals": 0 });
    });
    assert!(
        generate(&fixture.product, &fixture.output("watchdog-zero-intervals"))
            .unwrap_err()
            .to_string()
            .contains("ZeroProcessDataIntervals")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["watchdog"]["unexpected"] = Value::Bool(true);
    });
    assert!(
        generate(&fixture.product, &fixture.output("watchdog-unknown-field"))
            .unwrap_err()
            .to_string()
            .contains("unknown field")
    );
}

#[test]
fn dc_policy_defaults_hashes_and_invalid_references_are_strict() {
    let fixture = Fixture::new();
    let baseline = generate(&fixture.product, &fixture.output("dc-baseline")).unwrap();
    fixture.edit_product(|product| {
        product["slaves"][1]["dc"]["required"] = Value::Bool(false);
        product["slaves"][1]["dc"]
            .as_object_mut()
            .unwrap()
            .remove("op_mode");
    });
    let changed = generate(&fixture.product, &fixture.output("dc-changed")).unwrap();
    assert_ne!(baseline.config_sha256, changed.config_sha256);

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][2].as_object_mut().unwrap().remove("dc");
    });
    let output = fixture.output("dc-default");
    generate(&fixture.product, &output).unwrap();
    let product: Value =
        serde_json::from_slice(&fs::read(output.join("product_config.json")).unwrap()).unwrap();
    assert_eq!(product["slaves"][2]["dc"]["required"], false);
    assert_eq!(product["slaves"][2]["dc"]["reference_clock"], false);

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["dc"]["required"] = Value::Bool(false);
    });
    assert!(
        generate(
            &fixture.product,
            &fixture.output("dc-reference-without-required")
        )
        .unwrap_err()
        .to_string()
        .contains("without requiring DC System Time")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][1]["dc"]["reference_clock"] = Value::Bool(true);
    });
    assert!(
        generate(&fixture.product, &fixture.output("dc-duplicate-reference"))
            .unwrap_err()
            .to_string()
            .contains("both select the DC reference clock")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["dc"]
            .as_object_mut()
            .unwrap()
            .remove("op_mode");
    });
    assert!(
        generate(
            &fixture.product,
            &fixture.output("dc-required-without-mode")
        )
        .unwrap_err()
        .to_string()
        .contains("does not select dc.op_mode")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][2]["dc"]["op_mode"] = Value::String("DcSync".to_owned());
    });
    assert!(
        generate(
            &fixture.product,
            &fixture.output("dc-mode-without-required")
        )
        .unwrap_err()
        .to_string()
        .contains("without requiring DC System Time")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["dc"]["op_mode"] = Value::String("Missing".to_owned());
    });
    assert!(
        generate(&fixture.product, &fixture.output("dc-unknown-mode"))
            .unwrap_err()
            .to_string()
            .contains("unknown DC OpMode")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["dc"]["unexpected"] = Value::Bool(true);
    });
    assert!(
        generate(&fixture.product, &fixture.output("dc-unknown-field"))
            .unwrap_err()
            .to_string()
            .contains("unknown field")
    );

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| xml.replacen("#x0300", "#x0100", 1));
    assert!(
        generate(&fixture.product, &fixture.output("dc-invalid-activation"))
            .unwrap_err()
            .to_string()
            .contains("InvalidActivation(1)")
    );
}

#[test]
fn physical_mailbox_layout_respects_the_compiled_transport_limit() {
    for size in [128, 129, 256, 1024, 1025] {
        let fixture = Fixture::new();
        fixture.edit_esi(|xml| {
            xml.replacen(
                r##"StartAddress="#x1000" DefaultSize="64""##,
                &format!(r##"StartAddress="#x1800" DefaultSize="{size}""##),
                1,
            )
            .replacen(
                r##"StartAddress="#x1100" DefaultSize="64""##,
                &format!(r##"StartAddress="#x1c00" DefaultSize="{size}""##),
                1,
            )
        });
        let output = fixture.output("mailbox-width");
        let result = generate(&fixture.product, &output);
        if size > esop_ethercat_core::MAX_MAILBOX_BYTES {
            assert!(result.unwrap_err().to_string().contains("CapacityExceeded"));
            assert!(!output.exists());
        } else {
            result.unwrap();
            let rust = fs::read_to_string(output.join("esop_product_config.rs")).unwrap();
            assert!(rust.contains(&format!(
                "MailboxConfig::new(0x1800, {size}, 0x1c00, {size})"
            )));
        }
    }
}

#[test]
fn mailbox_metadata_changes_esi_semantic_and_configuration_hashes() {
    fn hashes(fixture: &Fixture, name: &str) -> (String, String) {
        let output = fixture.output(name);
        let summary = generate(&fixture.product, &output).unwrap();
        let inventory: Value =
            serde_json::from_slice(&fs::read(output.join("device_inventory.json")).unwrap())
                .unwrap();
        (
            summary.config_sha256,
            inventory["devices"][0]["esi_semantic_sha256"]
                .as_str()
                .unwrap()
                .to_owned(),
        )
    }

    let fixture = Fixture::new();
    let baseline = hashes(&fixture, "baseline-address");
    fixture.edit_esi(|xml| xml.replacen("StartAddress=\"#x1000\"", "StartAddress=\"#x1010\"", 1));
    let changed = hashes(&fixture, "changed-address");
    assert_ne!(baseline.0, changed.0);
    assert_ne!(baseline.1, changed.1);

    let fixture = Fixture::new();
    let baseline = hashes(&fixture, "baseline-capacity");
    fixture.edit_esi(|xml| xml.replacen("DefaultSize=\"64\"", "DefaultSize=\"48\"", 1));
    let changed = hashes(&fixture, "changed-capacity");
    assert_ne!(baseline.0, changed.0);
    assert_ne!(baseline.1, changed.1);
}

#[test]
fn dc_descriptor_changes_esi_semantic_and_configuration_hashes() {
    fn hashes(fixture: &Fixture, name: &str) -> (String, String) {
        let output = fixture.output(name);
        let summary = generate(&fixture.product, &output).unwrap();
        let inventory: Value =
            serde_json::from_slice(&fs::read(output.join("device_inventory.json")).unwrap())
                .unwrap();
        (
            summary.config_sha256,
            inventory["devices"][0]["esi_semantic_sha256"]
                .as_str()
                .unwrap()
                .to_owned(),
        )
    }

    let fixture = Fixture::new();
    let baseline = hashes(&fixture, "baseline-dc");
    fixture.edit_esi(|xml| xml.replacen("<ShiftTimeSync0>0", "<ShiftTimeSync0>125", 1));
    let changed = hashes(&fixture, "changed-dc");
    assert_ne!(baseline.0, changed.0);
    assert_ne!(baseline.1, changed.1);
}

#[test]
fn pure_bit_io_without_mailbox_preserves_offsets_and_byte_cover_wkc() {
    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"] = serde_json::json!([product["slaves"][2].clone()]);
        product["slaves"][0]["position"] = 0.into();
        product["slaves"][0]["domain_id"] = 0.into();
        product["domains"] = serde_json::json!([product["domains"][1].clone()]);
        product["domains"][0]["id"] = 0.into();
        product["domains"][0]["process_image_offset"] = 0.into();
        product["axes"] = serde_json::json!([]);
        product["slave_copies"] = serde_json::json!([]);
        product["procbuf"]["axes"] = 0.into();
        product["procbuf"]["domains"] = 1.into();
    });
    fixture.edit_esi(|_| r##"<EtherCATInfo><Vendor><Id>#xe500</Id></Vendor><Descriptions><Devices><Device>
<Type ProductCode="#x7010" RevisionNo="1">BitIO</Type><Name>Bit IO</Name>
<Fmmu>Outputs</Fmmu><Fmmu>Inputs</Fmmu>
<Sm StartAddress="#x1400" DefaultSize="2" ControlByte="#x24">Outputs</Sm>
<Sm StartAddress="#x1500" DefaultSize="1" ControlByte="#x20">Inputs</Sm>
<RxPdo Sm="0" Fixed="true"><Index>#x1601</Index>
<Entry><Index>#x7000</Index><SubIndex>1</SubIndex><BitLen>3</BitLen><DataType>BIT3</DataType></Entry>
<Entry><Index>#x7001</Index><SubIndex>1</SubIndex><BitLen>8</BitLen><DataType>USINT</DataType></Entry></RxPdo>
<TxPdo Sm="1" Fixed="true"><Index>#x1a01</Index>
<Entry><Index>#x6000</Index><SubIndex>1</SubIndex><BitLen>7</BitLen><DataType>BIT7</DataType></Entry></TxPdo>
</Device></Devices></Descriptions></EtherCATInfo>"##.to_owned());
    let output = fixture.output("bit-io");
    generate(&fixture.product, &output).unwrap();
    let product: Value =
        serde_json::from_slice(&fs::read(output.join("product_config.json")).unwrap()).unwrap();
    assert_eq!(product["slaves"][0]["mailbox_capability"], "none");
    assert!(product["slaves"][0]["mailbox"].is_null());
    assert_eq!(product["slaves"][0]["pdo_configuration"], "fixed");
    assert_eq!(product["pdo_entries"][0]["bit_offset"], 0);
    assert_eq!(product["pdo_entries"][1]["bit_offset"], 3);
    assert_eq!(product["pdo_entries"][2]["bit_offset"], 16);
    assert_eq!(product["pdo_entries"][2]["bit_length"], 7);
    assert_eq!(product["pdo_entries"][0]["fixed"], true);
    assert_eq!(product["datagrams"][0]["payload_len"], 2);
    assert_eq!(product["datagrams"][1]["payload_len"], 1);
    assert_eq!(product["datagrams"][0]["expected_wkc"], 1);
    assert_eq!(product["datagrams"][1]["expected_wkc"], 1);
    fixture.edit_product(|product| product["slaves"][0]["rx_pdos"] = serde_json::json!([]));
    assert!(
        generate(&fixture.product, &fixture.output("wrong-assignment"))
            .unwrap_err()
            .to_string()
            .contains("fixed PDO assignment")
    );
}

#[test]
fn non_coe_mailbox_is_supported_but_incomplete_mailbox_fails() {
    let fixture = Fixture::new();
    fixture.edit_esi(|xml| {
        xml.replacen(
            "<Mailbox><CoE PdoAssign=\"1\" PdoConfig=\"1\" PdoUpload=\"1\"/></Mailbox>",
            "",
            1,
        )
    });
    let output = fixture.output("non-coe");
    generate(&fixture.product, &output).unwrap();
    let product: Value =
        serde_json::from_slice(&fs::read(output.join("product_config.json")).unwrap()).unwrap();
    assert_eq!(product["slaves"][2]["mailbox_capability"], "mailbox_only");
    assert_eq!(product["slaves"][2]["pdo_configuration"], "fixed");

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| xml.replacen(" StartAddress=\"#x1000\"", "", 1));
    assert!(
        generate(&fixture.product, &fixture.output("incomplete-mailbox"))
            .unwrap_err()
            .to_string()
            .contains("MBoxOut SyncManager is missing StartAddress")
    );
}

#[test]
fn generation_failure_preserves_previous_output_directory() {
    let fixture = Fixture::new();
    let output = fixture.output("published");
    generate(&fixture.product, &output).unwrap();
    let before = artifact_bytes(&output);

    fixture.edit_product(|product| {
        product["unexpected"] = Value::Bool(true);
    });
    assert!(generate(&fixture.product, &output).is_err());
    assert_eq!(before, artifact_bytes(&output));
}

#[test]
fn successful_replacement_removes_stale_artifacts() {
    let fixture = Fixture::new();
    let output = fixture.output("published");
    generate(&fixture.product, &output).unwrap();
    fs::write(output.join("obsolete-v0.json"), b"stale").unwrap();

    generate(&fixture.product, &output).unwrap();

    assert!(!output.join("obsolete-v0.json").exists());
    assert_eq!(ARTIFACTS.len(), fs::read_dir(output).unwrap().count());
}

#[test]
fn identity_pdo_axis_policy_and_capacity_fail_closed() {
    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["revision"] = Value::String("0x00000002".to_owned());
    });
    assert!(
        generate(&fixture.product, &fixture.output("identity"))
            .unwrap_err()
            .to_string()
            .contains("matched 0 ESI devices")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["rx_pdos"][0] = Value::String("0x1602".to_owned());
    });
    assert!(
        generate(&fixture.product, &fixture.output("pdo"))
            .unwrap_err()
            .to_string()
            .contains("matched 0 entries")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["axes"][1]["index"] = Value::from(0);
    });
    assert!(
        generate(&fixture.product, &fixture.output("axis"))
            .unwrap_err()
            .to_string()
            .contains("contiguous")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["axes"][0]["policy"]["max_velocity_radians_per_second"] = Value::from(0.0);
    });
    assert!(
        generate(&fixture.product, &fixture.output("policy"))
            .unwrap_err()
            .to_string()
            .contains("NonPositiveProductLimit")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["domains"][0]["process_image_capacity_bytes"] = Value::from(8);
    });
    assert!(
        generate(&fixture.product, &fixture.output("capacity"))
            .unwrap_err()
            .to_string()
            .contains("exceeds declared capacity")
    );
}

#[test]
fn invalid_esi_timeouts_and_op_only_directions_fail_closed() {
    let fixture = Fixture::new();
    fixture.edit_esi(|xml| xml.replace("<PreopTimeout>3500", "<PreopTimeout>0"));
    assert!(
        generate(&fixture.product, &fixture.output("zero-timeout"))
            .unwrap_err()
            .to_string()
            .contains("PreopTimeout must be greater than zero")
    );

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| {
        xml.replace(
            "<Sm Enable=\"1\" OpOnly=\"true\">Outputs</Sm>",
            "<Sm Enable=\"1\" OpOnly=\"true\">Inputs</Sm>",
        )
    });
    assert!(
        generate(&fixture.product, &fixture.output("invalid-op-only"))
            .unwrap_err()
            .to_string()
            .contains("declares OpOnly for non-output direction")
    );
}

#[test]
fn invalid_or_excess_fmmu_usage_descriptors_fail_closed() {
    let fixture = Fixture::new();
    fixture.edit_esi(|xml| xml.replacen("<Fmmu>Outputs</Fmmu>", "<Fmmu>VendorSpecific</Fmmu>", 1));
    assert!(
        generate(&fixture.product, &fixture.output("invalid-fmmu-usage"))
            .unwrap_err()
            .to_string()
            .contains("unsupported Device Fmmu usage")
    );

    let fixture = Fixture::new();
    fixture.edit_esi(|xml| {
        xml.replacen(
            "<Fmmu>Outputs</Fmmu>",
            &"<Fmmu>Outputs</Fmmu>".repeat(16),
            1,
        )
    });
    assert!(
        generate(&fixture.product, &fixture.output("excess-fmmu-usages"))
            .unwrap_err()
            .to_string()
            .contains("exceeding supported capacity 16")
    );
}

#[test]
fn overlapping_ranges_and_unknown_fields_are_rejected_before_publication() {
    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["domains"][1]["process_image_offset"] = Value::from(32);
    });
    assert!(
        generate(&fixture.product, &fixture.output("overlap"))
            .unwrap_err()
            .to_string()
            .contains("overlaps")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["cycle"]["extra"] = Value::from(1);
    });
    assert!(
        generate(&fixture.product, &fixture.output("unknown"))
            .unwrap_err()
            .to_string()
            .contains("unknown field")
    );
}

#[test]
fn duplicate_identities_and_unconfined_esi_paths_are_rejected() {
    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][1]["station_address"] = product["slaves"][0]["station_address"].clone();
    });
    assert!(
        generate(&fixture.product, &fixture.output("duplicate-slave"))
            .unwrap_err()
            .to_string()
            .contains("duplicate name, position, or station address")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["axes"][1]["name"] = product["axes"][0]["name"].clone();
    });
    assert!(
        generate(&fixture.product, &fixture.output("duplicate-axis"))
            .unwrap_err()
            .to_string()
            .contains("names must be unique")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["slaves"][0]["esi"]["path"] = Value::String("../outside.xml".to_owned());
    });
    assert!(
        generate(&fixture.product, &fixture.output("path-escape"))
            .unwrap_err()
            .to_string()
            .contains("confined relative path")
    );

    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["product"]["name"] = Value::String("x".repeat(129));
    });
    assert!(
        generate(&fixture.product, &fixture.output("long-name"))
            .unwrap_err()
            .to_string()
            .contains("fit within 128 UTF-8 bytes")
    );
}

#[cfg(unix)]
#[test]
fn esi_symlink_cannot_escape_the_product_directory() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let outside = fixture.root.with_extension("outside.xml");
    fs::copy(&fixture.esi, &outside).unwrap();
    fs::remove_file(&fixture.esi).unwrap();
    symlink(&outside, &fixture.esi).unwrap();

    let error = generate(&fixture.product, &fixture.output("symlink-escape"))
        .unwrap_err()
        .to_string();
    let _ = fs::remove_file(outside);
    assert!(error.contains("resolves outside the product directory"));
}

#[test]
fn generated_c_strings_escape_untrusted_product_text() {
    let fixture = Fixture::new();
    fixture.edit_product(|product| {
        product["product"]["name"] = Value::String("quoted \"name\"\n#error injected".to_owned());
    });
    let output = fixture.output("escaped-header");
    generate(&fixture.product, &output).unwrap();

    let header = fs::read_to_string(output.join("esop_product_config.h")).unwrap();
    assert!(header.contains("quoted \\\"name\\\"\\012#error injected"));
    assert!(!header.lines().any(|line| line.starts_with("#error")));

    let rust = fs::read_to_string(output.join("esop_product_config.rs")).unwrap();
    assert!(rust.contains("product_name: \"quoted \\\"name\\\"\\n#error injected\""));
    assert!(!rust.lines().any(|line| line.starts_with("#error")));
}

#[test]
fn esi_direction_width_duplicate_object_and_numeric_errors_fail_closed() {
    let fixture = Fixture::new();
    let xml = fs::read_to_string(&fixture.esi).unwrap();
    let xml = xml.replacen("<RxPdo Sm=\"2\">", "<TxPdo Sm=\"2\">", 1);
    let xml = xml.replacen("</RxPdo>", "</TxPdo>", 1);
    fs::write(&fixture.esi, xml).unwrap();
    assert!(
        generate(&fixture.product, &fixture.output("wrong-direction"))
            .unwrap_err()
            .to_string()
            .contains("selected RxPDO 0x1600, matched 0 entries")
    );

    let fixture = Fixture::new();
    let xml = fs::read_to_string(&fixture.esi).unwrap().replacen(
        "<Index>#x6040</Index><SubIndex>0</SubIndex><BitLen>16</BitLen>",
        "<Index>#x6040</Index><SubIndex>0</SubIndex><BitLen>32</BitLen>",
        1,
    );
    fs::write(&fixture.esi, xml).unwrap();
    assert!(
        generate(&fixture.product, &fixture.output("wrong-width"))
            .unwrap_err()
            .to_string()
            .contains("InvalidEntry(Controlword)")
    );

    let fixture = Fixture::new();
    let xml = fs::read_to_string(&fixture.esi).unwrap();
    let entry = "          <Entry>\n            <Index>#x6040</Index><SubIndex>0</SubIndex><BitLen>16</BitLen>\n            <Name>Controlword</Name><DataType>UINT</DataType>\n          </Entry>\n";
    let xml = xml.replacen(entry, &format!("{entry}{entry}"), 1);
    fs::write(&fixture.esi, xml).unwrap();
    assert!(
        generate(&fixture.product, &fixture.output("duplicate-object"))
            .unwrap_err()
            .to_string()
            .contains("duplicate Rx object 0x6040:0")
    );

    let fixture = Fixture::new();
    let xml = fs::read_to_string(&fixture.esi)
        .unwrap()
        .replacen("#x0000E500", "#xnot-a-number", 1);
    fs::write(&fixture.esi, xml).unwrap();
    assert!(
        generate(&fixture.product, &fixture.output("bad-number"))
            .unwrap_err()
            .to_string()
            .contains("invalid Vendor Id")
    );
}

// Captured using: cargo run -q -p esop-ethercat-linux-port --example probe -- --backend sim
const SIM_PROBE: &str = include_str!("fixtures/sim-probe.json");

fn run_probe_check(fixture: &Fixture, backend: &str, extra: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_esop-cfggen"))
        .current_dir(&fixture.root)
        .args([
            "check-probe",
            "--input",
            "product.json",
            "--probe",
            "probe.json",
            "--backend",
            backend,
        ])
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn probe_check_is_read_only_and_binds_both_inputs() {
    let fixture = Fixture::new();
    let probe = fixture.output("probe.json");
    fs::write(&probe, SIM_PROBE).unwrap();
    let output = run_probe_check(&fixture, "sim", &[]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let golden: Value = serde_json::from_str(include_str!(
        "../../../config/examples/sim-dual-axis/expected/device_inventory.json"
    ))
    .unwrap();
    assert_eq!(report["schema_version"], "esop.probe-comparison.v1");
    assert_eq!(report["config_sha256"], golden["config_sha256"]);
    assert_eq!(
        report["probe_sha256"],
        "6ad69bd26b39c11c061df97d63f280fda8081e32c6acef5163b6b15c99fffefc"
    );
    assert_eq!(report["matched"], true);
    assert_eq!(report["hardware_qualified"], false);
    assert_eq!(report["differences"], serde_json::json!([]));
    assert_eq!(report["unbound_serial_positions"], serde_json::json!([2]));
    assert_eq!(fs::read_to_string(&probe).unwrap(), SIM_PROBE);
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 3);
    for (source, extra) in [
        ("raw", &[][..]),
        ("unknown", &[][..]),
        ("sim", &["--backend", "sim"][..]),
        ("sim", &["--output", "published"][..]),
        ("sim", &["--input", "product.json"][..]),
        ("sim", &["--help"][..]),
    ] {
        let failed = run_probe_check(&fixture, source, extra);
        assert_eq!(failed.status.code(), Some(2));
        assert!(failed.stdout.is_empty());
    }
    assert!(!fixture.output("published").exists());

    // Exercise raw-file parsing without opening an interface.
    let mut raw: Value = serde_json::from_str(SIM_PROBE).unwrap();
    raw["backend"] = "linux_raw".into();
    raw["interface"] = "fixture0".into();
    raw["slaves"][2]["serial"] = 123.into();
    raw["slaves"][0]["mailbox_protocols"] = 12.into();
    raw["slaves"][0]["fmmu_count"] = 3.into();
    raw["slaves"][0]["sync_manager_count"] = 4.into();
    fs::write(&probe, raw.to_string()).unwrap();
    let output = run_probe_check(&fixture, "raw", &[]);
    assert!(output.status.success(), "{output:?}");
    let raw_report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(raw_report["interface"], "fixture0");
    assert_eq!(raw_report["hardware_qualified"], false);
    assert_ne!(raw_report["probe_sha256"], report["probe_sha256"]);
    fixture.edit_esi(|text| text.replace("#x00004020", "#x00004021"));
    let rejected = run_probe_check(&fixture, "raw", &[]);
    assert_eq!(rejected.status.code(), Some(2));
    assert!(rejected.stdout.is_empty());
}

#[test]
fn probe_check_reports_all_differences_by_position() {
    let fixture = Fixture::new();
    fixture.edit_product(|p| p["slaves"][1]["station_address"] = "0x1234".into());
    let mut probe: Value = serde_json::from_str(SIM_PROBE).unwrap();
    let rows = probe["slaves"].as_array_mut().unwrap();
    rows.pop();
    rows[0]["vendor_id"] = 0.into();
    rows[0]["serial"] = 2.into();
    rows[0]["fmmu_count"] = 2.into();
    rows[0]["sync_manager_count"] = 17.into();
    rows[0]["dc_system_time"] = Value::Null;
    rows[0]["mailbox_protocols"] = 8.into();
    rows[0]["mailbox_receive_bytes"] = 32.into();
    rows[1]["product_code"] = 3.into();
    rows[1]["revision"] = 4.into();
    rows[1]["serial"] = 1.into();
    rows[1]["dc_supported"] = false.into();
    rows[1]["dc_system_time"] = Value::Null;
    rows[1]["dc_receive_times"] = Value::Null;
    rows[1]["mailbox_send_address"] = 0x1200.into();
    fs::write(fixture.output("probe.json"), probe.to_string()).unwrap();
    let output = run_probe_check(&fixture, "sim", &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["matched"], false);
    assert_eq!(report["hardware_qualified"], false);
    let differences = report["differences"].as_array().unwrap();
    let mut fields = differences
        .iter()
        .map(|row| (row["position"].as_u64(), row["field"].as_str().unwrap()))
        .collect::<Vec<_>>();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            (None, "slave_count"),
            (Some(0), "coe_supported"),
            (Some(0), "dc_system_time"),
            (Some(0), "fmmu_count"),
            (Some(0), "mailbox_receive_bytes"),
            (Some(0), "serial"),
            (Some(0), "sync_manager_count"),
            (Some(0), "vendor_id"),
            (Some(1), "dc_supported"),
            (Some(1), "mailbox_send_address"),
            (Some(1), "product_code"),
            (Some(1), "revision"),
            (Some(1), "serial"),
            (Some(1), "station_address"),
            (Some(2), "present"),
        ]
    );
    let fmmu = differences
        .iter()
        .find(|row| row["field"] == "fmmu_count")
        .unwrap();
    assert_eq!(fmmu["rule"], "at_least");
    assert_eq!(fmmu["name"], "drive_left");
    assert_eq!(fmmu["expected"], 3);
    assert_eq!(fmmu["observed"], 2);
}

#[test]
fn probe_check_rejects_ambiguous_and_incomplete_inventory() {
    use esop_cfggen::{ProbeBackend, compare_probe};
    let fixture = Fixture::new();
    let probe = fixture.output("probe.json");
    let reject = |bytes: &str| {
        fs::write(&probe, bytes).unwrap();
        assert!(compare_probe(&fixture.product, &probe, ProbeBackend::Sim).is_err());
    };
    reject(&SIM_PROBE.replacen('{', r#"{"backend":"sim","#, 1));
    reject(&SIM_PROBE.replace("\"revision\": 1,", ""));
    reject(&SIM_PROBE.replace("\"interface\": null,", ""));
    reject(&SIM_PROBE.replace("\"dc_system_time\": null,", ""));
    reject(&SIM_PROBE.replace("\"dc_receive_times\": null,", ""));
    reject(&" ".repeat(256 * 1024 + 1));
    for (pointer, value) in [
        ("/schema_version", "esop.adapters.v1".into()),
        ("/hardware_qualified", true.into()),
        ("/interface", "enp3s0".into()),
        ("/backend", serde_json::json!({"sim":null})),
        ("/station_address_base", 0.into()),
        ("/slaves/1/position", 0.into()),
        ("/slaves/1/station_address", 4097.into()),
        ("/slaves/2/dc_system_time", 32.into()),
        ("/slaves/1/dc_receive_times", Value::Null),
        ("/slaves/0/mailbox_receive_address", 65536.into()),
    ] {
        let mut input: Value = serde_json::from_str(SIM_PROBE).unwrap();
        *input.pointer_mut(pointer).unwrap() = value;
        reject(&input.to_string());
    }
}

#[test]
fn probe_check_distinguishes_no_mailbox_and_mailbox_without_coe() {
    use esop_cfggen::{ProbeBackend, compare_probe};
    let fixture = Fixture::new();
    let probe = fixture.output("probe.json");
    let check = |value: &Value| {
        fs::write(&probe, value.to_string()).unwrap();
        compare_probe(&fixture.product, &probe, ProbeBackend::Sim).unwrap()
    };
    fixture.edit_esi(|xml| {
        xml.replace(
            "<Mailbox><CoE PdoAssign=\"1\" PdoConfig=\"1\" PdoUpload=\"1\"/></Mailbox>",
            "",
        )
    });
    let mut report: Value = serde_json::from_str(SIM_PROBE).unwrap();
    report["slaves"][2]["mailbox_protocols"] = 8.into();
    assert!(check(&report).matched);
    fixture.edit_esi(|xml| {
        let (before, io) = xml.split_once("ESOP simulated digital IO").unwrap();
        let io = io
            .lines()
            .filter(|line| !line.contains("MBox"))
            .collect::<Vec<_>>()
            .join("\n")
            .replace("Sm=\"2\"", "Sm=\"0\"")
            .replace("Sm=\"3\"", "Sm=\"1\"");
        format!("{before}ESOP simulated digital IO{io}")
    });
    assert_eq!(check(&report).differences.len(), 5);
    for field in [
        "mailbox_receive_address",
        "mailbox_receive_bytes",
        "mailbox_send_address",
        "mailbox_send_bytes",
        "mailbox_protocols",
    ] {
        report["slaves"][2][field] = 0.into();
    }
    assert!(check(&report).matched);
    let mut extra = report["slaves"][2].clone();
    extra["position"] = 3.into();
    extra["station_address"] = 4100.into();
    report["slaves"].as_array_mut().unwrap().push(extra);
    let diff = check(&report).differences;
    assert_eq!(diff.len(), 2);
    assert_eq!(diff[1].position, Some(3));
    assert_eq!(diff[1].observed, true);
}
