use std::env;
use std::fs;
use std::path::PathBuf;

fn extract_usize_after(src: &str, needle: &str) -> Option<usize> {
    let start = src.find(needle)? + needle.len();
    let digits: String = src[start..]
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(esop_has_custom_bound_product)");
    println!("cargo:rerun-if-env-changed=ESOP_MASTER_PRODUCT_RS");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let default_product =
        manifest_dir.join("../../config/examples/sim-single-axis/expected/esop_product_config.rs");

    let custom_env = env::var("ESOP_MASTER_PRODUCT_RS")
        .ok()
        .filter(|value| !value.trim().is_empty());

    let source_path = if let Some(custom) = custom_env {
        println!("cargo:rustc-cfg=esop_has_custom_bound_product");
        PathBuf::from(custom)
    } else {
        default_product
    };

    println!("cargo:rerun-if-changed={}", source_path.display());
    let contents = fs::read_to_string(&source_path).unwrap_or_else(|err| {
        panic!(
            "failed to read generated product module {}: {err}",
            source_path.display()
        )
    });

    let io_channels = extract_usize_after(&contents, "io_channels:")
        .expect("generated product must declare ProcBufDimensions.io_channels");
    let event_capacity = extract_usize_after(&contents, "event_capacity:")
        .expect("generated product must declare ProcBufDimensions.event_capacity");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let generated = format!(
        "{contents}\npub const BOUND_IO_CHANNELS: usize = {io_channels};\npub const BOUND_EVENT_CAPACITY: usize = {event_capacity};\n"
    );
    fs::write(out_dir.join("bound_product_config.rs"), generated)
        .expect("write bound_product_config.rs");
}
