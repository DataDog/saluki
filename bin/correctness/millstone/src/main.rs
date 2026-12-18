//! A deterministic load generator, in the spirit of Lading, that also adds determinism around how many payloads are
//! sent to a target.

#![deny(warnings)]
#![deny(missing_docs)]

use std::{fs::File, path::PathBuf, thread, time::Duration};

use saluki_common::logging::filter_from_env;
use saluki_error::{ErrorContext as _, GenericError};
use tracing::{error, info};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    layer::SubscriberExt as _,
    util::SubscriberInitExt as _,
};

const COMPLETION_FILE_ARG: &str = "--completion-file";
const TRAFFIC_CAPTURE_DIR_ARG: &str = "--traffic-capture-dir";
const START_FILE_ARG: &str = "--start-file";

mod capture;

mod config;
use self::config::Config;

mod corpus;

mod driver;
use self::driver::Driver;

mod target;

fn main() {
    tracing_subscriber::fmt()
        .compact()
        .with_ansi(true)
        .with_target(true)
        .finish()
        .with(filter_from_env(Targets::new().with_default(LevelFilter::INFO)))
        .init();

    match run() {
        Ok(()) => info!("millstone stopped."),
        Err(e) => {
            error!("{:?}", e);
            std::process::exit(1);
        }
    }
}

fn run() -> Result<(), GenericError> {
    info!("millstone starting...");

    let args: Vec<String> = std::env::args().collect();

    // The first argument is always the path to the configuration file.
    let config_path = match args.get(1) {
        Some(path) => path,
        None => {
            error!(
                "Usage: millstone <config-path> [--output-file <path>] [{} <path>] [{} <dir>] [{} <path>]",
                COMPLETION_FILE_ARG, TRAFFIC_CAPTURE_DIR_ARG, START_FILE_ARG
            );
            std::process::exit(1);
        }
    };

    // Check for an optional `--output-file` flag that redirects output to a file.
    let output_file = args
        .iter()
        .position(|a| a == "--output-file")
        .map(|i| {
            args.get(i + 1).unwrap_or_else(|| {
                error!("--output-file requires a file path argument.");
                std::process::exit(1);
            })
        })
        .map(PathBuf::from);

    // When a completion file is requested, the process stays alive after sending so callers can preserve the sender's
    // process identity until they finish collecting results.
    let completion_file = args
        .iter()
        .position(|a| a == COMPLETION_FILE_ARG)
        .map(|i| {
            args.get(i + 1).unwrap_or_else(|| {
                error!("{} requires a file path argument.", COMPLETION_FILE_ARG);
                std::process::exit(1);
            })
        })
        .map(PathBuf::from);

    // Optional directory for the input traffic capture, written after the run is measured.
    let traffic_capture_dir = args
        .iter()
        .position(|a| a == TRAFFIC_CAPTURE_DIR_ARG)
        .map(|i| {
            args.get(i + 1).unwrap_or_else(|| {
                error!("{} requires a directory path argument.", TRAFFIC_CAPTURE_DIR_ARG);
                std::process::exit(1);
            })
        })
        .map(PathBuf::from);

    // When a start file is requested, the sender waits until it exists before it sends anything.
    let start_file = args
        .iter()
        .position(|a| a == START_FILE_ARG)
        .map(|i| {
            args.get(i + 1)
                .filter(|path| !path.starts_with("--"))
                .unwrap_or_else(|| {
                    error!("{} requires a file path argument.", START_FILE_ARG);
                    std::process::exit(1);
                })
        })
        .map(PathBuf::from);

    let config = Config::try_from_file(config_path)?;
    let mut driver = Driver::new(config, output_file)?;
    if let Some(dir) = traffic_capture_dir {
        driver = driver.with_traffic_capture_dir(dir);
    }
    if let Some(path) = start_file {
        driver = driver.with_start_file(path);
    }
    driver.run()?;

    if let Some(completion_file) = completion_file {
        File::create(&completion_file).with_error_context(|| {
            format!(
                "Failed to create Millstone completion file '{}'.",
                completion_file.display()
            )
        })?;
        info!(
            completion_file = %completion_file.display(),
            "Millstone finished sending. Waiting for shutdown."
        );

        thread::sleep(Duration::MAX);
    }

    Ok(())
}
