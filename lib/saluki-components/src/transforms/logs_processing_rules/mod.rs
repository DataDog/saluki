//! Logs processing rules transform.
//!
//! Applies an ordered list of processing rules to the message of each log, which can drop the log or mask parts of
//! its message. Only the message changes; the status, hostname, service, source, tags, and additional properties are
//! left as they are.
//!
//! The rules run in order, and each one sees the message as the rules before it left it:
//!
//! - `exclude_at_match` drops the log if its pattern matches.
//! - `include_at_match` drops the log if its pattern doesn't match.
//! - `mask_sequences` replaces every match of its pattern with its placeholder.
//!
//! The first rule that drops a log stops the processing of that log.
//!
//! Patterns and placeholders use Go's regular expression syntax (`go_regex`), where `$1` and `${name}` refer to
//! capture groups. The rules are expected to have been validated already: building the transform only fails when a
//! pattern doesn't compile.

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use go_regex::Regex;
use metrics::Counter;
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::{
    components::{transforms::*, BuildContext},
    data_model::event::log::Log,
    observability::ComponentMetricsExt as _,
    topology::EventsBuffer,
};
use saluki_error::GenericError;
use saluki_metrics::MetricsBuilder;

/// A log processing rule.
#[derive(Clone, Debug, PartialEq)]
pub enum LogsProcessingRule {
    /// Drops logs whose content matches `pattern`.
    ExcludeAtMatch {
        /// Name of the rule.
        name: String,
        /// Regular expression matched against the content.
        pattern: String,
    },

    /// Drops logs whose content doesn't match `pattern`.
    IncludeAtMatch {
        /// Name of the rule.
        name: String,
        /// Regular expression matched against the content.
        pattern: String,
    },

    /// Replaces every match of `pattern` in the content with `replace_placeholder`.
    MaskSequences {
        /// Name of the rule.
        name: String,
        /// Regular expression matched against the content.
        pattern: String,
        /// Replacement for each match, where `$1` and `${name}` refer to capture groups.
        replace_placeholder: String,
    },
}

/// Logs processing rules transform configuration.
pub struct LogsProcessingRulesConfiguration {
    rules: Vec<LogsProcessingRule>,
    compiled_rules: OnceLock<Result<Arc<[CompiledRule]>, RuleCompileError>>,
}

impl LogsProcessingRulesConfiguration {
    /// Creates a new `LogsProcessingRulesConfiguration` that applies the given rules, in order.
    pub fn new(rules: Vec<LogsProcessingRule>) -> Self {
        Self {
            rules,
            compiled_rules: OnceLock::new(),
        }
    }
}

#[async_trait]
impl SynchronousTransformBuilder for LogsProcessingRulesConfiguration {
    async fn build(&self, context: BuildContext) -> Result<Box<dyn SynchronousTransform + Send>, GenericError> {
        let rules = self
            .compiled_rules
            .get_or_init(|| compile_rules(&self.rules))
            .as_ref()
            .map_err(|(context, cause)| GenericError::new(cause.clone()).context(context.clone()))?;
        let builder = MetricsBuilder::from_component_context(context.component_context());
        Ok(Box::new(LogsProcessingRules {
            rules: Arc::clone(rules),
            events_dropped: builder.register_counter_with_tags(
                "component_events_dropped_total",
                ["intentional:true", "drop_reason:processing_rule"],
            ),
        }))
    }
}

impl MemoryBounds for LogsProcessingRulesConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        let compiled = self.compiled_rules.get_or_init(|| {
            let token = builder.resource_group_token();
            let _tracking = token.enter();
            compile_rules(&self.rules)
        });
        // Invalid rules do not produce a transform.
        let Ok(rules) = compiled else { return };

        let mut regex_bytes = 0;
        let mut placeholder_bytes = 0;
        for rule in &**rules {
            let regex = match rule {
                CompiledRule::Exclude(regex) | CompiledRule::Include(regex) => regex,
                CompiledRule::Mask { regex, placeholder } => {
                    placeholder_bytes += placeholder.capacity();
                    regex
                }
            };
            regex_bytes += regex.memory_usage();
        }
        builder
            .minimum()
            .with_single_value::<LogsProcessingRules>("component struct")
            .with_array::<CompiledRule>("compiled rules", rules.len())
            .with_fixed_amount("compiled regex heap", regex_bytes)
            .with_fixed_amount("placeholders", placeholder_bytes);
    }
}

/// A rule with its pattern compiled.
#[derive(Debug)]
enum CompiledRule {
    Exclude(Regex),
    Include(Regex),
    Mask { regex: Regex, placeholder: String },
}

type RuleCompileError = (String, go_regex::Error);

/// Compiles the rules, in order.
///
/// # Errors
///
/// Returns an error naming the rule if a pattern doesn't compile.
fn compile_rules(rules: &[LogsProcessingRule]) -> Result<Arc<[CompiledRule]>, RuleCompileError> {
    let compile = |name: &str, pattern: &str| {
        Regex::new(pattern).map_err(|cause| {
            (
                format!("Invalid pattern '{pattern}' for logs processing rule '{name}'."),
                cause,
            )
        })
    };

    rules
        .iter()
        .map(|rule| match rule {
            LogsProcessingRule::ExcludeAtMatch { name, pattern } => Ok(CompiledRule::Exclude(compile(name, pattern)?)),
            LogsProcessingRule::IncludeAtMatch { name, pattern } => Ok(CompiledRule::Include(compile(name, pattern)?)),
            LogsProcessingRule::MaskSequences {
                name,
                pattern,
                replace_placeholder,
            } => Ok(CompiledRule::Mask {
                regex: compile(name, pattern)?,
                placeholder: replace_placeholder.clone(),
            }),
        })
        .collect()
}

/// Logs processing rules transform.
struct LogsProcessingRules {
    rules: Arc<[CompiledRule]>,
    events_dropped: Counter,
}

impl LogsProcessingRules {
    /// Applies the rules to `log`, returning `false` if a rule drops it.
    fn process(&self, log: &mut Log) -> bool {
        let mut content = Cow::Borrowed(log.message());
        for rule in &*self.rules {
            match rule {
                CompiledRule::Exclude(regex) => {
                    if regex.is_match(&content) {
                        return false;
                    }
                }
                CompiledRule::Include(regex) => {
                    if !regex.is_match(&content) {
                        return false;
                    }
                }
                CompiledRule::Mask { regex, placeholder } => {
                    let masked = match regex.replace_all(&content, placeholder.as_str()) {
                        Cow::Borrowed(_) => None,
                        Cow::Owned(masked) => Some(masked),
                    };
                    if let Some(masked) = masked {
                        content = Cow::Owned(masked);
                    }
                }
            }
        }

        // A mask can replace a match with the same text, so an owned result isn't necessarily a changed one.
        let changed = match content {
            Cow::Owned(content) if content != log.message() => Some(content),
            _ => None,
        };
        if let Some(content) = changed {
            log.set_message(content);
        }
        true
    }
}

impl SynchronousTransform for LogsProcessingRules {
    fn transform_buffer(&mut self, buffer: &mut EventsBuffer) {
        if self.rules.is_empty() {
            return;
        }

        let mut dropped = 0;
        buffer.retain_events::<Log, _>(|log| {
            let keep = self.process(log);
            if !keep {
                dropped += 1;
            }
            keep
        });
        if dropped > 0 {
            self.events_dropped.increment(dropped);
        }
    }
}

#[cfg(test)]
mod tests;
