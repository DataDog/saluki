//! The error types recorded by the configuration translator and surfaced by the witness driver.

use std::fmt;

use crate::Leaf;

/// An error produced while translating a witnessed Datadog configuration value into the
/// ADP-native model.
///
/// A misplaced credential can end up in any setting, so the error keeps what is safe to log apart from what isn't.
/// The [`Leaf`], the entry index, and the reason never contain the value, and [`Display`][fmt::Display] prints only
/// these. The cause can contain the value. Only [`source`][std::error::Error::source] and the [`Debug`] form expose
/// it, so don't log either.
#[derive(Debug)]
pub struct TranslateError {
    leaf: &'static Leaf,
    entry: Option<usize>,
    reason: &'static str,
    cause: Option<BoxError>,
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

    /// Returns the index of the list entry that failed to translate, counting from 0, if the error is about one entry.
    pub fn entry(&self) -> Option<usize> {
        self.entry
    }

    /// Returns why the value failed to translate. The text never contains the value.
    pub fn reason(&self) -> &'static str {
        self.reason
    }

    /// Creates a translation error with the underlying error as its cause.
    ///
    /// `reason` is `&'static str` so that a caller can't format the value into it. Say what the setting accepts,
    /// because [`Display`][fmt::Display] doesn't print the cause.
    pub fn new_with_context<E>(leaf: &'static Leaf, reason: &'static str, cause: E) -> Self
    where
        E: Into<BoxError>,
    {
        Self {
            leaf,
            entry: None,
            reason,
            cause: Some(cause.into()),
        }
    }

    /// Creates a translation error when no underlying error exists.
    ///
    /// `reason` follows the same rule as in [`new_with_context`][Self::new_with_context].
    pub fn new_with_message(leaf: &'static Leaf, reason: &'static str) -> Self {
        Self {
            leaf,
            entry: None,
            reason,
            cause: None,
        }
    }

    /// Sets the index of the list entry that failed to translate, counting from 0.
    pub fn with_entry(mut self, index: usize) -> Self {
        self.entry = Some(index);
        self
    }
}

impl fmt::Display for TranslateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error translating config key `{}`", self.leaf.key)?;
        if let Some(entry) = self.entry {
            write!(f, ", entry {entry}")?;
        }
        write!(f, ", {}", self.reason)
    }
}

impl std::error::Error for TranslateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.as_deref().map(|s| s as &(dyn std::error::Error + 'static))
    }
}

/// Every error [`drive`][crate::drive] recorded, non-empty by construction.
///
/// A collection of failures has no single `source`. A startup failure is printed with its source chain, so a source
/// here would also print a cause, which can contain the setting's value. Only [`drive`][crate::drive] records errors,
/// and only when at least one key failed.
#[derive(Debug)]
pub struct TranslateErrors(Vec<TranslateError>);

impl TranslateErrors {
    /// Wraps the recorded errors. Callers must pass a non-empty vec.
    pub(crate) fn new(errors: Vec<TranslateError>) -> Self {
        debug_assert!(!errors.is_empty(), "TranslateErrors must be non-empty");
        Self(errors)
    }

    /// Appends each error of `other` that prints differently from every error already here.
    ///
    /// Use this to report two translations of nearly the same sources without repeating an error.
    pub fn append_new(&mut self, other: Self) {
        for error in other.0 {
            let repeated = self
                .0
                .iter()
                .any(|known| (known.key(), known.entry, known.reason) == (error.key(), error.entry, error.reason));
            if !repeated {
                self.0.push(error);
            }
        }
    }

    /// Keeps only the errors for which `keep` returns `true`.
    ///
    /// Returns `None` if no error is left.
    pub fn filter(mut self, keep: impl FnMut(&TranslateError) -> bool) -> Option<Self> {
        self.0.retain(keep);
        (!self.0.is_empty()).then_some(self)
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
    use std::error::Error as _;

    use super::{TranslateError, TranslateErrors};
    use crate::leaves;

    #[test]
    fn an_error_prints_its_setting_entry_and_reason_but_not_its_cause() {
        const KEY: &str = "apm_config.obfuscation.credit_cards.enabled";
        let leaf = &leaves::APM_CONFIG_OBFUSCATION_CREDIT_CARDS_ENABLED;
        for (error, entry, cause, text) in [
            (
                TranslateError::new_with_context(leaf, "reason", "raw value"),
                None,
                Some("raw value"),
                ", reason",
            ),
            (
                TranslateError::new_with_context(leaf, "reason", "raw value").with_entry(3),
                Some(3),
                Some("raw value"),
                ", entry 3, reason",
            ),
            (TranslateError::new_with_message(leaf, "reason"), None, None, ", reason"),
        ] {
            assert_eq!(error.key(), KEY);
            assert_eq!(error.leaf().key, KEY);
            assert_eq!(error.entry(), entry);
            assert_eq!(error.reason(), "reason");
            assert_eq!(error.source().map(ToString::to_string).as_deref(), cause);
            assert_eq!(error.to_string(), format!("error translating config key `{KEY}`{text}"));

            // A startup failure prints the source chain, so the collection must not lead to the cause.
            let errors = TranslateErrors::new(vec![error]);
            assert!(errors.source().is_none());
            assert!(!errors.to_string().contains("raw value"));
        }
    }

    #[test]
    fn append_new_skips_an_error_that_is_already_there() {
        let error = |leaf, reason, cause: &str| TranslateError::new_with_context(leaf, reason, cause);
        let mut errors = TranslateErrors::new(vec![error(&leaves::DOGSTATSD_PORT, "a", "first")]);

        errors.append_new(TranslateErrors::new(vec![
            error(&leaves::DOGSTATSD_PORT, "a", "second"),
            error(&leaves::DOGSTATSD_PORT, "b", "second"),
            error(&leaves::DOGSTATSD_PORT, "a", "second").with_entry(1),
            error(&leaves::LOG_LEVEL, "a", "second"),
        ]));

        let kept: Vec<_> = errors
            .into_iter()
            .map(|error| (error.key(), error.entry(), error.reason()))
            .collect();
        assert_eq!(
            kept,
            [
                ("dogstatsd_port", None, "a"),
                ("dogstatsd_port", None, "b"),
                ("dogstatsd_port", Some(1), "a"),
                ("log_level", None, "a"),
            ]
        );
    }

    #[test]
    fn filter_keeps_the_matching_errors_and_is_none_without_one() {
        let errors = || {
            TranslateErrors::new(vec![
                TranslateError::new_with_message(&leaves::DOGSTATSD_PORT, "a"),
                TranslateError::new_with_message(&leaves::LOG_LEVEL, "b"),
            ])
        };

        let kept = errors()
            .filter(|error| error.reason() == "b")
            .expect("one error is left");
        assert_eq!(
            kept.into_iter().map(TranslateError::key).collect::<Vec<_>>(),
            ["log_level"]
        );
        assert!(errors().filter(|_| false).is_none());
    }
}
