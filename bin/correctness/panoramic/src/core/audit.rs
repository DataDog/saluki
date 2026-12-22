//! The audit that a plan appends to the procedure of a case, whatever the case checks.

use std::path::Path;

use super::step::StepFields;

/// An audit of the names of the telemetry that a participant type sends. The binary registers it in the
/// [`Registry`](super::registry::Registry), and planning appends one step for each target that the audit reads.
pub(crate) trait NameAudit: Send + Sync {
    /// The participant type whose telemetry the audit checks.
    fn participant_type(&self) -> &'static str;

    /// The connection over which the participant sends its telemetry.
    fn connection(&self) -> &'static str;

    /// The participant type of the targets that the audit reads.
    fn target_type(&self) -> &'static str;

    /// The registered name of the step that the audit runs.
    fn step(&self) -> &'static str;

    /// The fields of the step that audits the target `on`. `allow` holds the names that the case allows, and `dir` is
    /// the case directory.
    fn fields(&self, on: &str, allow: &[String], dir: &Path) -> StepFields;

    /// Checks that a case may allow `name`.
    ///
    /// # Errors
    ///
    /// Returns the end of a sentence that starts with the name, if the audit does not select `name` or if no case may
    /// allow it.
    fn check_allowed(&self, name: &str) -> Result<(), String>;
}
