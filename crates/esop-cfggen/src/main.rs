use esop_cfggen::{GeneratorError, ProbeBackend, compare_probe, generate};
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: esop-cfggen --input <product.json> --output <directory>
       esop-cfggen check-probe --input <product.json> --probe <probe.json> --backend <sim|raw>

check-probe compares saved inventory offline. No port is opened or artifact written.
Returns 0 for a match, 1 for differences, 2 for errors. No hardware qualification.";

enum Arguments {
    Help,
    Generate {
        input: PathBuf,
        output: PathBuf,
    },
    CheckProbe {
        input: PathBuf,
        probe: PathBuf,
        backend: ProbeBackend,
    },
}

fn parse_args() -> Result<Arguments, GeneratorError> {
    let mut args = env::args().skip(1).peekable();
    let check = args.next_if(|arg| arg == "check-probe").is_some();
    if args.len() == 1 && args.next_if(|arg| arg == "-h" || arg == "--help").is_some() {
        return Ok(Arguments::Help);
    }
    let mut input = None;
    let mut output = None;
    let mut probe = None;
    let mut backend = None;
    while let Some(option) = args.next() {
        let mut value = || {
            args.next()
                .filter(|value| !value.is_empty() && !value.starts_with('-'))
                .ok_or_else(|| GeneratorError::Usage(format!("missing value for {option}")))
        };
        match option.as_str() {
            "--input" if input.is_none() => input = Some(PathBuf::from(value()?)),
            "--output" if !check && output.is_none() => output = Some(PathBuf::from(value()?)),
            "--probe" if check && probe.is_none() => probe = Some(PathBuf::from(value()?)),
            "--backend" if check && backend.is_none() => {
                backend = Some(match value()?.as_str() {
                    "sim" => ProbeBackend::Sim,
                    "raw" => ProbeBackend::LinuxRaw,
                    _ => {
                        return Err(GeneratorError::Usage(
                            "expected --backend sim or raw".into(),
                        ));
                    }
                });
            }
            _ => {
                return Err(GeneratorError::Usage(format!(
                    "unknown or duplicate argument {option:?}; {USAGE}"
                )));
            }
        }
    }
    let input = input.ok_or_else(|| GeneratorError::Usage("missing --input".into()))?;
    if check {
        let probe = probe.ok_or_else(|| GeneratorError::Usage("missing --probe".into()))?;
        let backend = backend.ok_or_else(|| GeneratorError::Usage("missing --backend".into()))?;
        Ok(Arguments::CheckProbe {
            input,
            probe,
            backend,
        })
    } else {
        let output = output.ok_or_else(|| GeneratorError::Usage("missing --output".into()))?;
        Ok(Arguments::Generate { input, output })
    }
}

fn run() -> Result<ExitCode, GeneratorError> {
    match parse_args()? {
        Arguments::Help => println!("{USAGE}"),
        Arguments::Generate { input, output } => {
            let summary = generate(&input, &output)?;
            println!(
                "generated {} product artifacts at {} (config {})",
                summary.artifact_count,
                output.display(),
                summary.config_sha256
            );
        }
        Arguments::CheckProbe {
            input,
            probe,
            backend,
        } => {
            let report = compare_probe(&input, &probe, backend)?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer_pretty(&mut stdout, &report)
                .map_err(|error| GeneratorError::Invalid(format!("write comparison: {error}")))?;
            writeln!(stdout).map_err(|error| GeneratorError::io("write", "stdout", error))?;
            if !report.matched {
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    run().unwrap_or_else(|error| {
        eprintln!("esop-cfggen: {error}");
        ExitCode::from(2)
    })
}
