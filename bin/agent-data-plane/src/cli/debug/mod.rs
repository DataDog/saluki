use agent_data_plane_config_system::LoadedConfiguration;
use argh::FromArgs;
use tracing::{error, info};

use crate::cli::utils::{get_api_client_or_exit, DataPlaneAPIClient};
#[cfg(feature = "programmable-metrics")]
use crate::{cli::utils::exit_with_error, metric_plan::render_plan_explanation};

mod runtime;
use self::runtime::{handle_runtime_command, RuntimeCommand};

mod runtime_render;

mod workload;
use self::workload::{handle_workload_command, WorkloadCommand};

/// General debugging commands.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "debug")]
pub struct DebugCommand {
    #[argh(subcommand)]
    subcommand: DebugSubcommand,
}

impl DebugCommand {
    /// Returns `true` when this debug subcommand writes structured output to stdout and must suppress bootstrap
    /// console logs.
    pub fn suppresses_console_logs(&self) -> bool {
        match &self.subcommand {
            #[cfg(feature = "programmable-metrics")]
            DebugSubcommand::ExplainMetricPlan(cmd) => cmd.json,
            DebugSubcommand::Workload(cmd) => cmd.suppresses_console_logs(),
            DebugSubcommand::Runtime(cmd) => cmd.suppresses_console_logs(),
            DebugSubcommand::ResetLogLevel(_)
            | DebugSubcommand::SetLogLevel(_)
            | DebugSubcommand::ResetMetricLevel(_)
            | DebugSubcommand::SetMetricLevel(_) => false,
        }
    }
}

#[derive(FromArgs, Debug)]
#[argh(subcommand)]
enum DebugSubcommand {
    #[cfg(feature = "programmable-metrics")]
    ExplainMetricPlan(ExplainMetricPlanCommand),
    ResetLogLevel(ResetLogLevelCommand),
    SetLogLevel(SetLogLevelCommand),
    ResetMetricLevel(ResetMetricLevelCommand),
    SetMetricLevel(SetMetricLevelCommand),
    Runtime(RuntimeCommand),
    Workload(WorkloadCommand),
}

/// Lowers the local configuration into a metric pipeline plan and prints its structure, effect contracts, and
/// telemetry-contract checks.
#[cfg(feature = "programmable-metrics")]
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "explain-metric-plan")]
pub struct ExplainMetricPlanCommand {
    /// emit the metric plan as pretty-printed JSON instead of human-readable text
    #[argh(switch)]
    pub json: bool,

    /// show the pre-optimization lowered plan instead of the optimized plan
    #[argh(switch)]
    pub raw: bool,
}

/// Resets the log level.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "reset-log-level")]
pub struct ResetLogLevelCommand {}

/// Overrides the current log level.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "set-log-level")]
pub struct SetLogLevelCommand {
    /// filter directives to apply (for example, `INFO`, `DEBUG`, `TRACE`, `WARN`, `ERROR`)
    #[argh(option)]
    pub filter_directives: String,

    /// amount of time to apply the log level override, in seconds
    #[argh(option)]
    pub duration_secs: u64,
}

/// Resets the metric level.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "reset-metric-level")]
pub struct ResetMetricLevelCommand {}

/// Overrides the current metric level.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "set-metric-level")]
pub struct SetMetricLevelCommand {
    /// metric level filter to apply (for example, `INFO`, `DEBUG`, `TRACE`, `WARN`, `ERROR`)
    #[argh(option)]
    pub level: String,

    /// amount of time to apply the metric level override, in seconds
    #[argh(option)]
    pub duration_secs: u64,
}

/// Entrypoint for the `debug` commands.
pub async fn handle_debug_command(local_config: LoadedConfiguration, cmd: DebugCommand) {
    let console_logs_off = cmd.suppresses_console_logs();
    #[cfg(feature = "programmable-metrics")]
    if let DebugSubcommand::ExplainMetricPlan(explain_cmd) = cmd.subcommand {
        let dp = crate::config::DataPlaneConfiguration::from_configuration(local_config.local());
        let otlp = crate::config::OtlpPlan::resolve(&dp).await;
        match render_plan_explanation(local_config.local(), &otlp, explain_cmd.json, explain_cmd.raw) {
            Ok(rendered) => println!("{rendered}"),
            Err(e) => exit_with_error(
                console_logs_off,
                format_args!("Failed to explain metrics plan: {:#}", e),
            ),
        }
        return;
    }

    let mut api_client = get_api_client_or_exit(&local_config, console_logs_off).await;

    match cmd.subcommand {
        #[cfg(feature = "programmable-metrics")]
        DebugSubcommand::ExplainMetricPlan(_) => unreachable!("handled above"),
        DebugSubcommand::ResetLogLevel(_) => reset_log_level(&mut api_client).await,
        DebugSubcommand::SetLogLevel(cmd) => set_log_level(&mut api_client, cmd).await,
        DebugSubcommand::ResetMetricLevel(_) => reset_metric_level(&mut api_client).await,
        DebugSubcommand::SetMetricLevel(cmd) => set_metric_level(&mut api_client, cmd).await,
        DebugSubcommand::Runtime(cmd) => handle_runtime_command(&mut api_client, cmd, console_logs_off).await,
        DebugSubcommand::Workload(cmd) => handle_workload_command(&mut api_client, cmd, console_logs_off).await,
    }
}

/// Resets the log level to the default configuration.
async fn reset_log_level(api_client: &mut DataPlaneAPIClient) {
    match api_client.reset_log_level().await {
        Ok(()) => info!("Log level reset successful."),
        Err(e) => {
            error!("Failed to reset log level: {:#}", e);
            std::process::exit(1);
        }
    }
}

/// Sets the log level filter directives for a specified duration in seconds.
async fn set_log_level(api_client: &mut DataPlaneAPIClient, cmd: SetLogLevelCommand) {
    match api_client.set_log_level(cmd.filter_directives, cmd.duration_secs).await {
        Ok(()) => info!("Log level override successful."),
        Err(e) => {
            error!("Failed to override log level: {:#}", e);
            std::process::exit(1);
        }
    }
}

/// Resets the metric level to the default configuration.
async fn reset_metric_level(api_client: &mut DataPlaneAPIClient) {
    match api_client.reset_metric_level().await {
        Ok(()) => info!("Metric level reset successful."),
        Err(e) => {
            error!("Failed to reset metric level: {:#}", e);
            std::process::exit(1);
        }
    }
}

/// Sets the metric level filter directive for a specified duration in seconds.
async fn set_metric_level(api_client: &mut DataPlaneAPIClient, cmd: SetMetricLevelCommand) {
    match api_client.set_metric_level(cmd.level, cmd.duration_secs).await {
        Ok(()) => info!("Metric level override successful."),
        Err(e) => {
            error!("Failed to override metric level: {:#}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use argh::FromArgs as _;

    use super::DebugCommand;

    fn suppresses(args: &[&str]) -> bool {
        DebugCommand::from_args(&["debug"], args)
            .unwrap()
            .suppresses_console_logs()
    }

    #[test]
    fn structured_output_suppresses_console_logs() {
        assert!(suppresses(&["workload", "tags", "--json"]));
        assert!(suppresses(&["workload", "external-data", "--json"]));
        assert!(suppresses(&["runtime", "show-processes", "--json"]));
        assert!(suppresses(&["runtime", "show-processes", "--format", "json"]));
        assert!(suppresses(&["runtime", "show-processes", "--format", "dot"]));
        assert!(!suppresses(&["workload", "tags"]));
        assert!(!suppresses(&["workload", "external-data"]));
        assert!(!suppresses(&["runtime", "show-processes"]));
        assert!(!suppresses(&["runtime", "show-processes", "--format", "tree"]));
    }

    #[cfg(feature = "programmable-metrics")]
    #[test]
    fn explain_metric_plan_json_suppresses_console_logs() {
        assert!(suppresses(&["explain-metric-plan", "--json"]));
    }
}
