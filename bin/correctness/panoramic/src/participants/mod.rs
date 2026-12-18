//! Participant types: what each piece of software runs and how, as data the core plans.

use crate::core::registry::Registry;

mod agent;
mod agent_adp;
mod datadog_agent;
mod datadog_intake;
mod millstone;
#[cfg(test)]
pub(crate) use self::millstone::Release;
mod millstone_sender;
mod tools;
mod workload;

/// Registers every participant type.
pub(crate) fn register(registry: &mut Registry) {
    registry.add_participant_type(Box::new(agent::Agent));
    registry.add_participant_type(Box::new(agent_adp::AgentAdp));
    registry.add_participant_type(Box::new(datadog_intake::DatadogIntake));
    registry.add_participant_type(Box::new(millstone::Millstone));
    registry.add_participant_type(Box::new(millstone_sender::MillstoneSender));
}
