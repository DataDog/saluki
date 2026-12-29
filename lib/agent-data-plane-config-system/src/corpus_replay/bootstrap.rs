//! Replays each corpus case's recorded inputs through ADP's own bootstrap reader and compares the
//! result with what the Agent's getters returned after the first snapshot.
//!
//! Before the Agent's configuration stream arrives, ADP reads `datadog.yaml` and the environment
//! itself; standalone mode uses those inputs instead of the stream. This bootstrap comparison gives
//! ADP the exact YAML and environment recorded for each case, applying the environment after the
//! file. It compares each setting of the recorded surface in isolation against the Agent's getter
//! result, as the streamed-value comparison does. A difference may come from how ADP reads YAML or
//! the environment, or from a value the Agent changed during loading that ADP's bootstrap reader
//! cannot see.
//!
//! Only cases that started without a fleet policy or CLI override qualify: their first Agent
//! snapshot comes from YAML, environment variables, and defaults alone. Later updates are not compared.

use std::collections::BTreeSet;
use std::path::Path;

use datadog_agent_config::datadog_renamed_keys;
use datadog_agent_config_corpus::{Corpus, Inputs, Outcome};

use super::guard;
use super::leaf_replay::{checkpoint_rows, reads_at, Checkpoint, Fault, Isolator, Row};
use crate::loaded::{read_local, EnvPrecedence};

/// The path a YAML parse error names: the file the Agent would have read.
const YAML_ORIGIN: &str = "datadog.yaml";

/// What the bootstrap tier found across the corpus.
pub(crate) struct BootstrapResults {
    /// One row per recorded getter of every key line of every case in scope whose base built, at the
    /// snapshot checkpoint. A row's `streamed` value is the one the base holds at the key's path.
    pub(crate) rows: Vec<Row>,
    /// Every case in scope whose base did not build, with the error ADP aborts its boot on.
    pub(crate) aborts: Vec<(String, Fault)>,
    /// How many started cases are in scope.
    pub(crate) in_scope: usize,
    /// How many started cases are out of scope because of a fleet policy or a CLI override.
    pub(crate) out_of_scope: usize,
}

/// Returns whether a started case's first snapshot depends only on its YAML, its environment, and
/// defaults.
fn in_scope(inputs: &Inputs) -> bool {
    inputs.fleet_policy.is_none() && inputs.cli.is_empty()
}

/// Builds the bootstrap base from a case's YAML and environment, applying the environment after the file.
///
/// The base is the key reading `LoadedConfiguration::load` selects; its translation is not checked
/// here. Missing YAML becomes an empty object; missing environment variables contribute nothing.
fn case_base(inputs: &Inputs) -> Result<serde_json::Value, Fault> {
    let yaml = inputs.yaml.as_deref().unwrap_or("{}");
    let vars: Vec<(String, String)> = inputs
        .env
        .iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    match guard("build bootstrap base", || {
        read_local(
            yaml,
            Path::new(YAML_ORIGIN),
            &vars,
            EnvPrecedence::AfterFile,
            datadog_renamed_keys(),
        )
    }) {
        Ok(result) => result
            .map(|reading| reading.base.to_value())
            .map_err(|e| Fault::Error(e.to_string())),
        Err(panicked) => Err(Fault::Panic(panicked)),
    }
}

/// Replays every started case in scope through the bootstrap reader. Only keys in `surface` get
/// verdicts (see [`checkpoint_rows`]).
///
/// Rows are sorted by case, key and getter; aborts by case.
pub(crate) fn corpus_bootstrap(corpus: &Corpus, surface: &BTreeSet<&str>) -> BootstrapResults {
    let mut results = BootstrapResults {
        rows: Vec::new(),
        aborts: Vec::new(),
        in_scope: 0,
        out_of_scope: 0,
    };
    for case in &corpus.cases {
        let Outcome::Started(started) = &case.outcome else {
            continue;
        };
        if !in_scope(&case.inputs) {
            results.out_of_scope += 1;
            continue;
        }
        results.in_scope += 1;
        let base = match case_base(&case.inputs) {
            Ok(base) => base,
            Err(error) => {
                results.aborts.push((case.name.clone(), error));
                continue;
            }
        };
        // The snapshot checkpoint never needs the case's updates, so `has_updates` does not matter.
        let reads = reads_at(&case.name, &started.keys, Checkpoint::Snapshot, false)
            .expect("the snapshot checkpoint pairs every key line with its snapshot read");
        results.rows.extend(checkpoint_rows(
            &mut Isolator::new(),
            surface,
            &case.name,
            Checkpoint::Snapshot,
            &base,
            &reads,
        ));
    }
    results.rows.sort_by(|a, b| {
        (&a.case, &a.key, a.getter.map(|g| g.as_str())).cmp(&(&b.case, &b.key, b.getter.map(|g| g.as_str())))
    });
    results.aborts.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::corpus_replay::compare::Verdict;
    use crate::corpus_replay::corpus;
    use crate::corpus_replay::leaf_replay::RowResult;

    /// A case's base is the key reading `LoadedConfiguration::load` selects: the Agent-style
    /// reading, or every key as written when only that translates.
    #[test]
    fn a_case_base_follows_the_loaders_key_reading() {
        let mut inputs = corpus().cases[0].inputs.clone();
        inputs.env = None;

        inputs.yaml = Some("Log_Level: debug\n".to_string());
        assert_eq!(case_base(&inputs).expect("base builds"), json!({"log_level": "debug"}));

        // A scalar collection now coerces successfully, so the canonical key reading wins.
        inputs.yaml = Some("Log_Level: [a]\n".to_string());
        assert_eq!(case_base(&inputs).expect("base builds"), json!({"log_level": ["a"]}));

        inputs.yaml = Some("Dogstatsd_Tags: {invalid: shape}\n".to_string());
        assert_eq!(
            case_base(&inputs).expect("base builds"),
            json!({"Dogstatsd_Tags": {"invalid": "shape"}})
        );
    }

    /// A key removed from the surface gets one not-modeled row in each case that records it, and every
    /// other row, abort and count stays as it was.
    #[test]
    fn bootstrap_compares_only_the_keys_of_the_given_surface() {
        let corpus = corpus();
        let mut surface = corpus.surface().expect("the baseline case started");
        let full = corpus_bootstrap(corpus, &surface);
        let target = full
            .rows
            .iter()
            .find(|row| row.result == RowResult::Leaf(Verdict::Match))
            .map(|row| row.key.clone())
            .expect("a bootstrap row matches");
        let cases: Vec<&str> = full
            .rows
            .iter()
            .filter(|row| row.key == target)
            .map(|row| row.case.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        surface.remove(target.as_str());
        let reduced = corpus_bootstrap(corpus, &surface);

        let (of_target, others): (Vec<&Row>, Vec<&Row>) = reduced.rows.iter().partition(|row| row.key == target);
        assert_eq!(of_target.iter().map(|row| row.case.as_str()).collect::<Vec<_>>(), cases);
        for row in &of_target {
            assert_eq!(row.result, RowResult::NotModeled, "{row}");
            assert_eq!((row.leaf, row.getter, row.kind), (None, None, None), "{row}");
        }
        let full_others: Vec<&Row> = full.rows.iter().filter(|row| row.key != target).collect();
        assert_eq!(others, full_others, "only {target} changes");
        assert_eq!(
            (reduced.in_scope, reduced.out_of_scope),
            (full.in_scope, full.out_of_scope)
        );
        assert_eq!(format!("{:?}", reduced.aborts), format!("{:?}", full.aborts));
    }
}
