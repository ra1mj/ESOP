//! Inventory an unknown EtherCAT bus before creating its product configuration.
#[path = "support/probe.rs"]
mod discovery;

use std::io::Write;

const HELP: &str = "ESOP device discovery (development/HIL)\n\
Usage: probe --list-adapters\n\
       probe --backend sim [--timeout-ms 10000]\n\
       probe --backend raw --iface IFACE --assign-stations [--timeout-ms 10000]\n\n\
Prints esop.hardware-probe.v1 JSON to stdout; redirect it to retain the inventory.\n\
Raw mode needs CAP_NET_RAW/root and exclusive ownership of an isolated bus.\n\
It assigns station addresses from 0x1001 and issues EEPROM read setup writes.\n\
It does not change AL/PDO/DC configuration or send motion commands.\n\
No physical qualification is implied. Timeout range: 1..60000 ms.\n";

#[derive(Debug, Eq, PartialEq)]
enum Options {
    Help,
    Adapters,
    Probe {
        raw: bool,
        interface: Option<String>,
        timeout_ns: u64,
    },
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let args: Vec<_> = args.collect();
    if args == ["--help"] || args == ["-h"] {
        return Ok(Options::Help);
    }
    if args == ["--list-adapters"] {
        return Ok(Options::Adapters);
    }
    let mut backend = None;
    let mut interface = None;
    let mut timeout_ms = None;
    let mut assign = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--backend" if backend.is_none() => {
                backend = Some(args.next().ok_or("missing backend")?)
            }
            "--iface" if interface.is_none() => {
                interface = Some(args.next().ok_or("missing interface")?)
            }
            "--timeout-ms" if timeout_ms.is_none() => {
                let value = args
                    .next()
                    .ok_or("missing timeout")?
                    .parse::<u64>()
                    .map_err(|_| "timeout must be an integer")?;
                if !(1..=60_000).contains(&value) {
                    return Err("timeout must be 1..60000 ms".into());
                }
                timeout_ms = Some(value);
            }
            "--assign-stations" if !assign => assign = true,
            _ => return Err(format!("unknown or duplicate argument: {arg}")),
        }
    }
    let raw = match backend.as_deref() {
        Some("raw") => true,
        Some("sim") => false,
        _ => return Err("specify --backend sim or --backend raw".into()),
    };
    if raw
        && (!assign
            || interface
                .as_deref()
                .is_none_or(|name| name.is_empty() || name.starts_with('-')))
    {
        return Err("raw requires --iface IFACE and --assign-stations".into());
    }
    if !raw && (assign || interface.is_some()) {
        return Err("--iface and --assign-stations apply only to raw mode".into());
    }
    Ok(Options::Probe {
        raw,
        interface,
        timeout_ns: timeout_ms.unwrap_or(10_000) * 1_000_000,
    })
}

#[cfg(target_os = "linux")]
fn adapters() -> Result<serde_json::Value, String> {
    let mut entries = std::fs::read_dir("/sys/class/net")
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    entries.sort_by_key(|entry| entry.file_name());
    let adapters = entries
        .into_iter()
        .map(|entry| {
            let read = |name| {
                std::fs::read_to_string(entry.path().join(name))
                    .ok()
                    .map(|value| value.trim().to_owned())
            };
            serde_json::json!({
                "name": entry.file_name().to_string_lossy(),
                "ifindex": read("ifindex"),
                "mac": read("address"),
                "operstate": read("operstate"),
                "type": read("type"),
            })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({ "schema_version": "esop.adapters.v1", "adapters": adapters }))
}

#[cfg(not(target_os = "linux"))]
fn adapters() -> Result<serde_json::Value, String> {
    Err("adapter enumeration requires Linux".into())
}

fn run(options: Options) -> Result<(), String> {
    let value = match options {
        Options::Help => {
            return std::io::stdout()
                .lock()
                .write_all(HELP.as_bytes())
                .map_err(|error| error.to_string());
        }
        Options::Adapters => adapters()?,
        Options::Probe {
            raw,
            interface,
            timeout_ns,
        } => {
            let mut report = if raw {
                #[cfg(target_os = "linux")]
                {
                    let mut port = esop_ethercat_linux_port::LinuxRawPort::open(
                        interface.as_deref().ok_or("missing raw interface")?,
                    )
                    .map_err(|error| format!("raw port: {error}"))?;
                    discovery::probe(
                        &mut port,
                        |_| {
                            std::thread::sleep(std::time::Duration::from_micros(50));
                            Ok(())
                        },
                        timeout_ns,
                    )?
                }
                #[cfg(not(target_os = "linux"))]
                {
                    return Err("raw mode requires Linux".into());
                }
            } else {
                let mut bus = esop_ethercat_sim::VirtualBus::<3>::new(
                    esop_ethercat_sim::fixtures::dual_axis_io(),
                )
                .map_err(|error| format!("{error:?}"))?;
                discovery::probe(
                    &mut bus,
                    |bus| bus.advance_by(50_000).map_err(|error| format!("{error:?}")),
                    timeout_ns,
                )?
            };
            report.backend = if raw { "linux_raw" } else { "sim" }.into();
            report.interface = interface;
            serde_json::to_value(report).map_err(|error| error.to_string())?
        }
    };
    let mut output = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &value).map_err(|error| error.to_string())?;
    writeln!(output).map_err(|error| error.to_string())
}

fn main() {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{HELP}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(options) {
        eprintln!("probe failed: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_preflight_requires_explicit_station_assignment_and_interface() {
        for args in [
            "",
            "--backend raw",
            "--backend raw --iface lo",
            "--backend raw --assign-stations",
            "--backend sim --iface lo",
            "--backend sim --timeout-ms 0",
            "--backend sim --timeout-ms 60001",
            "--backend sim --backend raw",
            "--help --iface lo",
        ] {
            assert!(
                parse(args.split_whitespace().map(String::from)).is_err(),
                "{args}"
            );
        }
        assert!(matches!(
            parse(
                "--backend raw --iface eno1 --assign-stations"
                    .split_whitespace()
                    .map(String::from)
            ),
            Ok(Options::Probe { raw: true, .. })
        ));
    }
}
