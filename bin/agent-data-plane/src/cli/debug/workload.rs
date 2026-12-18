use std::sync::LazyLock;

use argh::FromArgs;
use colored::{ColoredString, Colorize};
use saluki_error::{ErrorContext as _, GenericError};
use serde::Deserialize;

use crate::cli::utils::{exit_with_error, DataPlaneAPIClient};

/// Query and interact with the workload provider.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "workload")]
pub struct WorkloadCommand {
    #[argh(subcommand)]
    subcommand: WorkloadSubcommand,
}

impl WorkloadCommand {
    /// Returns `true` when this subcommand writes structured output to stdout and must suppress bootstrap console logs.
    pub fn suppresses_console_logs(&self) -> bool {
        match &self.subcommand {
            WorkloadSubcommand::Tags(cmd) => cmd.json,
            WorkloadSubcommand::ExternalData(cmd) => cmd.json,
        }
    }
}

#[derive(FromArgs, Debug)]
#[argh(subcommand)]
enum WorkloadSubcommand {
    Tags(TagsCommand),
    ExternalData(ExternalDataCommand),
}

/// Dump all entity tags.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "tags")]
struct TagsCommand {
    /// output in JSON format
    #[argh(switch, short = 'j', long = "json")]
    json: bool,
}

/// Dump all External Data entries.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "external-data")]
struct ExternalDataCommand {
    /// output in JSON format
    #[argh(switch, short = 'j', long = "json")]
    json: bool,
}

#[derive(Deserialize)]
struct TagsWithCardinality<'a> {
    #[serde(borrow)]
    low_cardinality: Vec<&'a str>,
    #[serde(borrow)]
    orchestrator_cardinality: Vec<&'a str>,
    #[serde(borrow)]
    high_cardinality: Vec<&'a str>,
}

impl TagsWithCardinality<'_> {
    fn is_empty(&self) -> bool {
        self.low_cardinality.is_empty() && self.orchestrator_cardinality.is_empty() && self.high_cardinality.is_empty()
    }
}

#[derive(Deserialize)]
struct EntityTagsEntry<'a> {
    entity_id: &'a str,
    alias: Option<&'a str>,
    tags: TagsWithCardinality<'a>,
}

#[derive(Deserialize)]
struct ExternalDataEntry<'a> {
    pod_uid: &'a str,
    container_name: &'a str,
    container_id: &'a str,
}

/// Entrypoint for all `workload` subcommands.
pub async fn handle_workload_command(
    api_client: &mut DataPlaneAPIClient, cmd: WorkloadCommand, console_logs_off: bool,
) {
    let result = match cmd.subcommand {
        WorkloadSubcommand::Tags(cmd) => dump_tags(api_client, cmd)
            .await
            .error_context("Failed to dump workload tags"),
        WorkloadSubcommand::ExternalData(cmd) => dump_external_data(api_client, cmd)
            .await
            .error_context("Failed to dump workload external data"),
    };
    if let Err(e) = result {
        exit_with_error(console_logs_off, format_args!("{:#}", e));
    }
}

/// Dumps all tags from the workload provider.
async fn dump_tags(api_client: &mut DataPlaneAPIClient, cmd: TagsCommand) -> Result<(), GenericError> {
    static ENTITY: LazyLock<ColoredString> = LazyLock::new(|| "Entity".bold());
    static ALIAS: LazyLock<ColoredString> = LazyLock::new(|| "Alias".bold());
    static TAGS: LazyLock<ColoredString> = LazyLock::new(|| "Tags".bold());
    static LOW_CARD: LazyLock<ColoredString> = LazyLock::new(|| "Low".bold());
    static ORCH_CARD: LazyLock<ColoredString> = LazyLock::new(|| "Orchestrator".bold());
    static HIGH_CARD: LazyLock<ColoredString> = LazyLock::new(|| "High".bold());

    let raw_entity_tags = api_client.workload_tags().await?;

    let entity_tags_entries = serde_json::from_str::<Vec<EntityTagsEntry>>(&raw_entity_tags)
        .error_context("Failed to decode workload tags dump response as valid JSON.")?;

    // If JSON output has been requested, print it now.
    //
    // We do this here, after deserializing, to ensure we're returning valid JSON to the caller.
    if cmd.json {
        println!("{}", raw_entity_tags);
        return Ok(());
    }

    for entity_tags_entry in entity_tags_entries {
        println!("{}: {}", *ENTITY, entity_tags_entry.entity_id.italic().green());
        if let Some(alias) = entity_tags_entry.alias {
            println!("  {}: {}", *ALIAS, alias.italic().green());
        }

        if entity_tags_entry.tags.is_empty() {
            println!("  {}: None", *TAGS);
        } else {
            println!("  {}:", *TAGS);
            print_tags(&*LOW_CARD, entity_tags_entry.tags.low_cardinality);
            print_tags(&*ORCH_CARD, entity_tags_entry.tags.orchestrator_cardinality);
            print_tags(&*HIGH_CARD, entity_tags_entry.tags.high_cardinality);
        }

        println!();
    }

    Ok(())
}

fn print_tags<T: std::fmt::Display>(tag_set_name: &T, tags: Vec<&str>) {
    static OPEN_BRACKET: LazyLock<ColoredString> = LazyLock::new(|| "[".bold());
    static CLOSE_BRACKET: LazyLock<ColoredString> = LazyLock::new(|| "]".bold());

    if !tags.is_empty() {
        let joined = tags
            .iter()
            .map(|tag| match tag.split_once(':') {
                Some((key, value)) => format!("{}:{}", key, value.cyan()).italic().to_string(),
                None => tag.italic().to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!("    {}: {}{}{}", tag_set_name, *OPEN_BRACKET, joined, *CLOSE_BRACKET);
    }
}

/// Dumps all External Data entries from the workload provider.
async fn dump_external_data(api_client: &mut DataPlaneAPIClient, cmd: ExternalDataCommand) -> Result<(), GenericError> {
    static CONTAINER_ID: LazyLock<ColoredString> = LazyLock::new(|| "Container ID".bold());
    static POD_UID: LazyLock<ColoredString> = LazyLock::new(|| "Pod UID".bold());
    static CONTAINER_NAME: LazyLock<ColoredString> = LazyLock::new(|| "Container Name".bold());

    let raw_external_data = api_client.workload_external_data().await?;

    let external_data_entries = serde_json::from_str::<Vec<ExternalDataEntry>>(&raw_external_data)
        .error_context("Failed to decode workload external data dump response as valid JSON.")?;

    // If JSON output has been requested, print it now.
    //
    // We do this here, after deserializing, to ensure we're returning valid JSON to the caller.
    if cmd.json {
        println!("{}", raw_external_data);
        return Ok(());
    }

    for external_data_entry in external_data_entries {
        println!(
            "{}: {}",
            *CONTAINER_ID,
            external_data_entry.container_id.italic().green()
        );
        println!("  {}: {}", *POD_UID, external_data_entry.pod_uid.italic().green());
        println!("  {}: {}", *CONTAINER_NAME, external_data_entry.container_name.italic());

        println!();
    }

    Ok(())
}
