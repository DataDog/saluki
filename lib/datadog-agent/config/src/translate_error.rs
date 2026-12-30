//! The error types recorded by the configuration translator and surfaced by the witness driver.

use std::fmt;

use crate::Leaf;

/// An error produced while translating a witnessed Datadog configuration value into the
/// ADP-native model. Names the offending setting by its [`Leaf`], and optionally a human-readable note
/// and/or the underlying error object.
#[derive(Debug)]
pub struct TranslateError {
    leaf: &'static Leaf,
    context: Option<String>,
    error: Option<Box<dyn std::error::Error + Send + Sync + 'static>>,
}

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

impl TranslateError {
    /// Returns the Datadog key whose value failed to translate.
    pub fn key(&self) -> &'static str {
        self.leaf.key
    }

    /// Returns the leaf of the setting whose value failed to translate.
    pub fn leaf(&self) -> &'static Leaf {
        self.leaf
    }

    /// Create a translation error wrapping an underlying error.
    ///
    /// Produces `error translating config key `{key}`: {error}`.
    pub fn new<E>(leaf: &'static Leaf, error: E) -> Self
    where
        E: Into<BoxError>,
    {
        Self {
            leaf,
            context: None,
            error: Some(error.into()),
        }
    }

    /// Create a translation error wrapping an underlying error and adding a contextual message.
    ///
    /// Produces `error translating config key `{key}`, {context}: {error}`.
    pub fn new_with_context<S, E>(leaf: &'static Leaf, context: S, error: E) -> Self
    where
        S: Into<String>,
        E: Into<BoxError>,
    {
        Self {
            leaf,
            context: Some(context.into()),
            error: Some(error.into()),
        }
    }

    /// Create a translation error when no underlying error object exists.
    ///
    /// Produces `error translating config key `{key}`, {message}`.
    pub fn new_with_message<S>(leaf: &'static Leaf, message: S) -> Self
    where
        S: Into<String>,
    {
        Self {
            leaf,
            context: Some(message.into()),
            error: None,
        }
    }
}

impl fmt::Display for TranslateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error translating config key `{}`", self.leaf.key)?;
        if let Some(context) = &self.context {
            write!(f, ", {context}")?;
        }
        if let Some(error) = &self.error {
            write!(f, ": {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for TranslateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.as_deref().map(|s| s as &(dyn std::error::Error + 'static))
    }
}

/// Every error [`drive`][crate::drive] recorded, non-empty by construction.
///
/// A collection of failures has no single `source`. Only [`drive`][crate::drive] constructs it,
/// and only when at least one key failed.
#[derive(Debug)]
pub struct TranslateErrors(Vec<TranslateError>);

impl TranslateErrors {
    /// Wraps the recorded errors. Callers must pass a non-empty vec.
    pub(crate) fn new(errors: Vec<TranslateError>) -> Self {
        debug_assert!(!errors.is_empty(), "TranslateErrors must be non-empty");
        Self(errors)
    }
}

impl<'a> IntoIterator for &'a TranslateErrors {
    type Item = &'a TranslateError;
    type IntoIter = std::slice::Iter<'a, TranslateError>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl fmt::Display for TranslateErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} config translation error(s):", self.0.len())?;
        for error in &self.0 {
            write!(f, "\n  - {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for TranslateErrors {}

#[cfg(test)]
mod tests {
    use super::TranslateError;
    use crate::leaves;

    #[test]
    fn an_error_names_the_setting_of_its_leaf() {
        const KEY: &str = "apm_config.obfuscation.credit_cards.enabled";
        let leaf = &leaves::APM_CONFIG_OBFUSCATION_CREDIT_CARDS_ENABLED;
        for (error, text) in [
            (TranslateError::new(leaf, "cause"), ": cause"),
            (
                TranslateError::new_with_context(leaf, "context", "cause"),
                ", context: cause",
            ),
            (TranslateError::new_with_message(leaf, "message"), ", message"),
        ] {
            assert_eq!(error.key(), KEY);
            assert_eq!(error.leaf().key, KEY);
            assert_eq!(error.to_string(), format!("error translating config key `{KEY}`{text}"));
        }
    }
}
