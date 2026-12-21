//! `docket-producer`: fixture-fed findings producer binary.
//!
//! Dry run by default: one JSON [`docket_core::NewItem`] per line on stdout,
//! refusals and a summary on stderr, nothing written. `--write-cursor`
//! persists the idempotency cursor for emitted items only.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};

use docket_producer::{process, Cursor};

const USAGE: &str = "usage: docket-producer --findings <path> --cursor <path> [--write-cursor]";

/// Parsed command line.
#[derive(Debug)]
struct Args {
    findings: PathBuf,
    cursor: PathBuf,
    write_cursor: bool,
}

fn parse_args() -> Result<Args> {
    let mut findings = None;
    let mut cursor = None;
    let mut write_cursor = false;
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--findings" => {
                findings = Some(PathBuf::from(
                    arguments.next().context("--findings requires a path")?,
                ));
            }
            "--cursor" => {
                cursor = Some(PathBuf::from(
                    arguments.next().context("--cursor requires a path")?,
                ));
            }
            "--write-cursor" => write_cursor = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}\n{USAGE}"),
        }
    }
    Ok(Args {
        findings: findings.context("--findings <path> is required")?,
        cursor: cursor.context("--cursor <path> is required")?,
        write_cursor,
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("docket-producer: {error:#}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<ExitCode> {
    let args = parse_args()?;
    let raw = fs::read_to_string(&args.findings)
        .with_context(|| format!("read findings {}", args.findings.display()))?;
    let records: Vec<serde_json::Value> = serde_json::from_str(&raw).with_context(|| {
        format!(
            "findings {} must be a JSON array of finding records",
            args.findings.display()
        )
    })?;
    let mut cursor = Cursor::load(&args.cursor)
        .with_context(|| format!("load cursor {}", args.cursor.display()))?;

    let report = process(&records, &mut cursor);
    for (index, refusal) in &report.refusals {
        eprintln!("refused record {index}: {refusal}");
    }
    for item in &report.items {
        println!(
            "{}",
            serde_json::to_string(item).context("serialize mapped item")?
        );
    }

    let mapped = report.items.len();
    let refused = report.refusals.len();
    if args.write_cursor && mapped > 0 {
        cursor
            .save(&args.cursor)
            .with_context(|| format!("save cursor {}", args.cursor.display()))?;
    }
    eprintln!(
        "summary: mapped={mapped} skipped={} refused={refused}",
        report.skipped
    );
    Ok(if refused > 0 {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}
