#![expect(
    clippy::print_stdout,
    reason = "the CLI commands write their output to standard output"
)]

use std::path::PathBuf;

use argh::FromArgs;

mod config;
pub use self::config::handle_config_command;
use self::config::ConfigCommand;

mod debug;
pub use self::debug::handle_debug_command;
use self::debug::DebugCommand;

pub(crate) mod dogstatsd;
pub use self::dogstatsd::handle_dogstatsd_command;
use self::dogstatsd::DogstatsdCommand;

pub(crate) mod remote;

mod run;
pub use self::run::handle_run_command;
use self::run::RunCommand;

pub(super) mod utils;

mod version;
pub use self::version::handle_version_command;
use self::version::VersionCommand;

#[derive(FromArgs)]
#[argh(
    description = "Data plane for the Datadog Agent.",
    help_triggers("-h", "--help", "help")
)]
pub struct Cli {
    /// path to the configuration file
    #[argh(option, short = 'c', long = "config")]
    pub config_file: Option<PathBuf>,

    /// subcommand to run
    #[argh(subcommand)]
    pub action: Action,
}

#[derive(FromArgs)]
#[argh(subcommand)]
pub enum Action {
    Run(RunCommand),
    Debug(DebugCommand),
    Config(ConfigCommand),
    Dogstatsd(DogstatsdCommand),
    Version(VersionCommand),
}

impl Action {
    /// Returns `true` when this command writes structured output to stdout and must suppress bootstrap console logs.
    pub fn suppresses_console_logs(&self) -> bool {
        match self {
            Action::Config(command) => command.suppresses_console_logs(),
            Action::Debug(command) => command.suppresses_console_logs(),
            Action::Run(_) | Action::Dogstatsd(_) | Action::Version(_) => false,
        }
    }
}
