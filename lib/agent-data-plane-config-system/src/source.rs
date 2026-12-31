//! [`SourceTree`]: configuration values kept together with the reason each one is present.
//!
//! A configuration layer is a tree of sections ending in leaves, where a leaf is one schema setting's
//! entire value. Each leaf records the [`Provenance`] of its value, so a layer can say not just what
//! a setting is but whether it has been set by a user or by default. This allows us to determine
//! whether an Agent value should overwrite a locally set value. There are also cases where it is
//! important for to know whether a held value is a default or was provided explicitly by
//! configuration (`dd_url` over `site`, for example).
//!
//! Provenance crosses the crate boundary here: [`saluki_config::dynamic::Provenance`] describes a
//! setting in transit on a configuration stream, and [`Provenance`] describes a value in the ADP
//! model. [`SourceTree::set`] is where the two meet.

use agent_data_plane_config::Provenance;
use saluki_config::dynamic::{ConfigSetting, Provenance as StreamProvenance};
use serde_json::Value;

use crate::saluki_env_overlay;

/// One configuration layer: every value it supplies, with the provenance of each.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SourceTree {
    root: Node,
}

/// A node in a [`SourceTree`].
///
/// The section/leaf split follows the source models' own leaf paths (see [`is_section_path`]), so a
/// map- or array-valued setting such as `additional_endpoints` is one leaf holding its whole value
/// rather than a section of entries. A key the models do not know is a leaf for the same reason: with
/// no schema to say otherwise, its value is indivisible.
#[derive(Clone, Debug, PartialEq)]
enum Node {
    /// An intermediate path segment that a modeled leaf lives under.
    Section(Children),

    /// One setting's entire value, and whether an input set it explicitly.
    Leaf { value: Value, provenance: Provenance },
}

/// The children of a section, sorted by key.
///
/// Most sections are small. A `BTreeMap` allocates room for 11 entries at a time, so a retained tree
/// would use more than twice the memory of these vectors.
#[derive(Clone, Debug, Default, PartialEq)]
struct Children(Vec<(Box<str>, Node)>);

impl Children {
    fn position(&self, key: &str) -> Result<usize, usize> {
        self.0.binary_search_by(|(child_key, _)| child_key.as_ref().cmp(key))
    }

    fn get(&self, key: &str) -> Option<&Node> {
        self.position(key).ok().map(|index| &self.0[index].1)
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Node> {
        self.position(key).ok().map(|index| &mut self.0[index].1)
    }

    /// Returns the child at `key`, inserting an empty section if there is none.
    fn get_or_insert_section(&mut self, key: &str) -> &mut Node {
        let index = self
            .position(key)
            .unwrap_or_else(|index| self.insert_at(index, key, Node::Section(Children::default())));
        &mut self.0[index].1
    }

    /// Sets the child at `key` to `node`, replacing any existing child.
    fn insert(&mut self, key: &str, node: Node) {
        match self.position(key) {
            Ok(index) => self.0[index].1 = node,
            Err(index) => {
                self.insert_at(index, key, node);
            }
        }
    }

    fn insert_at(&mut self, index: usize, key: &str, node: Node) -> usize {
        // The Agent layer is retained, so don't keep spare capacity.
        self.0.reserve_exact(1);
        self.0.insert(index, (key.into(), node));
        index
    }

    fn remove(&mut self, key: &str) -> Option<Node> {
        self.position(key).ok().map(|index| self.0.remove(index).1)
    }
}

impl SourceTree {
    /// Creates a layer that supplies nothing.
    pub(crate) fn empty() -> Self {
        Self {
            root: Node::Section(Children::default()),
        }
    }

    /// Creates a layer in which every value present was set explicitly.
    ///
    /// This is the local file and environment. A value is in `value` only because the file set it or
    /// an environment variable supplied it: absent keys are absent and null-valued keys were dropped
    /// while the base was built. So presence here *is* the record that an input set the value, and no
    /// provenance is being inferred after the fact.
    pub(crate) fn all_explicit(value: Value) -> Self {
        Self {
            root: Node::from_value(value, &mut Vec::new(), Provenance::Explicit),
        }
    }

    /// Creates a layer from a configuration producer's complete set of settings.
    pub(crate) fn from_settings(settings: &[ConfigSetting]) -> Self {
        let mut tree = Self::empty();
        for setting in settings {
            tree.set(setting);
        }

        tree
    }

    /// Applies one setting to this layer, replacing whatever it held for that key.
    ///
    /// The key is in the producer's own flat, possibly dotted form and expands into sections, while
    /// the value is inserted whole: an object-valued setting keeps entry keys that themselves contain
    /// dots (intake URLs, for example) intact.
    pub(crate) fn set(&mut self, setting: &ConfigSetting) {
        let provenance = match setting.provenance {
            StreamProvenance::Explicit => Provenance::Explicit,
            StreamProvenance::Default => Provenance::Default,
        };
        self.insert(&setting.key, setting.value.clone(), provenance);
    }

    /// Sets the dotted `key` to `value` with `provenance`, replacing whatever this layer held for it.
    pub(crate) fn insert(&mut self, key: &str, value: Value, provenance: Provenance) {
        let mut node = &mut self.root;
        let mut segments = key.split('.').peekable();
        while let Some(segment) = segments.next() {
            // A leaf standing where a section is needed is replaced, so a later, more specific key
            // wins over an earlier, shallower one.
            if matches!(node, Node::Leaf { .. }) {
                *node = Node::Section(Children::default());
            }
            let Node::Section(children) = node else {
                unreachable!("a leaf was just replaced with a section")
            };

            if segments.peek().is_none() {
                children.insert(segment, Node::Leaf { value, provenance });
                return;
            }

            node = children.get_or_insert_section(segment);
        }
    }

    /// Removes the leaf at the dotted `key`, returning its value and provenance.
    ///
    /// Returns `None`, and changes nothing, when `key` is absent or names a section.
    pub(crate) fn remove(&mut self, key: &str) -> Option<(Value, Provenance)> {
        let (parents, last) = key
            .rsplit_once('.')
            .map_or((None, key), |(parents, last)| (Some(parents), last));
        let mut node = &mut self.root;
        for segment in parents.into_iter().flat_map(|parents| parents.split('.')) {
            node = match node {
                Node::Section(children) => children.get_mut(segment)?,
                Node::Leaf { .. } => return None,
            };
        }
        let Node::Section(children) = node else {
            return None;
        };
        match children.remove(last)? {
            Node::Leaf { value, provenance } => Some((value, provenance)),
            section => {
                children.insert(last, section);
                None
            }
        }
    }

    /// Returns the value of the leaf at the dotted `key`, if this layer has one.
    pub(crate) fn value(&self, key: &str) -> Option<&Value> {
        match self.root.get(key.split('.')) {
            Some(Node::Leaf { value, .. }) => Some(value),
            Some(Node::Section(_)) | None => None,
        }
    }

    /// Layers `overlay` over this layer and returns the result.
    ///
    /// A value `overlay` set explicitly wins. A value `overlay` merely defaulted does not: it carries
    /// no intent, so it must not shadow a value this layer set explicitly. When neither layer set a
    /// value explicitly, `overlay` still wins, because a later default is a better answer than an
    /// earlier one.
    ///
    /// This is what makes the Agent's configuration stream safe to treat as authoritative. The Agent
    /// publishes every setting it knows about, including the ones nobody configured, so an
    /// unqualified overlay would let its schema defaults erase the local file.
    pub(crate) fn overlay(&self, overlay: &SourceTree) -> SourceTree {
        SourceTree {
            root: Node::merge(&self.root, &overlay.root),
        }
    }

    /// Returns the values in this layer, discarding provenance.
    ///
    /// This is the shape the source models deserialize from.
    pub(crate) fn to_value(&self) -> Value {
        self.root.to_value()
    }

    /// Returns every value in this layer under its dotted key, with the provenance of the input that
    /// supplied it.
    ///
    /// This is the by-key view of the layer, for consumers that work a key at a time rather than
    /// deserializing a model: they need every key present, including the ones no model describes.
    ///
    /// An object-valued leaf is descended into, so a key nested inside a value the models do not
    /// describe is still reported under its full path. An object that is a setting in its own right is
    /// also reported under its own key, so it can still be looked up as the setting it is: a setting a
    /// model describes, such as the map `otlp_config.traces.span_name_remappings`, or one the
    /// compatibility classifier has an entry for, such as an unsupported
    /// `use_v3_api.distributions.endpoints`. Every key that comes out of one leaf carries that leaf's
    /// provenance, because one input supplied the whole value. A leaf holding an array or a scalar is
    /// reported as it stands.
    pub(crate) fn flattened_keys(&self) -> Vec<(String, &Value, Provenance)> {
        let mut keys = Vec::new();
        self.root.flatten(&mut String::new(), &mut keys);
        keys
    }

    /// Returns whether an input set `key`'s value explicitly.
    ///
    /// A key this layer does not supply reports [`Provenance::Default`]: a setting nobody supplied
    /// takes the schema default, which is the same thing nothing set.
    pub(crate) fn provenance(&self, key: &str) -> Provenance {
        match self.root.get(key.split('.')) {
            Some(Node::Leaf { provenance, .. }) => *provenance,
            // A section is not a setting, so nothing set a value here.
            Some(Node::Section(_)) | None => Provenance::Default,
        }
    }

    /// Returns `true` if an input explicitly set any value at or beneath the dotted `prefix`.
    ///
    /// The value can be a key no model describes, or an entry inside an explicit object-valued leaf that
    /// sits above `prefix`. An absent `prefix`, and a section that holds only defaulted values, report
    /// `false`. So does a `prefix` that is only a null or an object of nulls inside such a leaf.
    pub(crate) fn has_explicit_under(&self, prefix: &str) -> bool {
        self.root.has_explicit_under(prefix.split('.'))
    }
}

impl Node {
    /// Splits `value` into sections and leaves according to the source models' leaf paths.
    ///
    /// Every value that survives becomes a leaf with `provenance`.
    fn from_value(value: Value, path: &mut Vec<String>, provenance: Provenance) -> Self {
        // Recurse only through a section that is actually shaped like one; anywhere else the value is
        // one setting, whole.
        let Value::Object(fields) = value else {
            return Node::Leaf { value, provenance };
        };
        if !path.is_empty() && !is_section_path(path) {
            return Node::Leaf {
                value: Value::Object(fields),
                provenance,
            };
        }

        let mut children = Children::default();
        for (key, field) in fields {
            path.push(key.clone());
            children.insert(&key, Node::from_value(field, path, provenance));
            path.pop();
        }

        Node::Section(children)
    }

    /// Layers `overlay` over `base`. See [`SourceTree::overlay`].
    fn merge(base: &Node, overlay: &Node) -> Node {
        match (base, overlay) {
            (Node::Section(base_children), Node::Section(overlay_children)) => {
                let mut children = base_children.clone();
                for (key, overlay_child) in &overlay_children.0 {
                    let merged = match base_children.get(key) {
                        Some(base_child) => Node::merge(base_child, overlay_child),
                        None => overlay_child.clone(),
                    };
                    children.insert(key, merged);
                }

                Node::Section(children)
            }
            (
                _,
                Node::Leaf {
                    provenance: Provenance::Default,
                    ..
                },
            ) if base.has_explicit() => base.clone(),
            // An explicit leaf, or a default with nothing explicit beneath it, replaces the base.
            // A shape mismatch between the layers lands here too, and the overlay wins: the models
            // agree on which paths are sections, so a mismatch means one layer holds a value the
            // models do not describe, and there is no meaningful way to merge it.
            _ => overlay.clone(),
        }
    }

    /// Returns whether any input explicitly set a value at or beneath this node.
    fn has_explicit(&self) -> bool {
        match self {
            Node::Leaf { provenance, .. } => *provenance == Provenance::Explicit,
            Node::Section(children) => children.0.iter().any(|(_, child)| child.has_explicit()),
        }
    }

    /// Returns whether any input explicitly set a value at or beneath `path`, taken from this node.
    ///
    /// [`Node::get`] stops at a leaf with segments left, so it cannot see inside an object-valued leaf
    /// that sits above `path`. This looks the rest of `path` up in that leaf's value instead, the way
    /// [`SourceTree::flattened_keys`] descends into one.
    fn has_explicit_under<'a>(&self, mut path: impl Iterator<Item = &'a str>) -> bool {
        let Some(segment) = path.next() else {
            return self.has_explicit();
        };
        match self {
            Node::Section(children) => children
                .get(segment)
                .is_some_and(|child| child.has_explicit_under(path)),
            Node::Leaf { value, provenance } => {
                *provenance == Provenance::Explicit
                    && std::iter::once(segment)
                        .chain(path)
                        .try_fold(value, |value, segment| value.get(segment))
                        .is_some_and(holds_a_value)
            }
        }
    }

    /// Returns the node at `path`, if this node has one.
    fn get<'a>(&self, mut path: impl Iterator<Item = &'a str>) -> Option<&Node> {
        match path.next() {
            None => Some(self),
            Some(segment) => match self {
                Node::Section(children) => children.get(segment)?.get(path),
                Node::Leaf { .. } => None,
            },
        }
    }

    /// Collects the dotted key of every value at and beneath this node. See
    /// [`SourceTree::flattened_keys`].
    fn flatten<'a>(&'a self, prefix: &mut String, keys: &mut Vec<(String, &'a Value, Provenance)>) {
        match self {
            Node::Section(children) => {
                for (key, child) in &children.0 {
                    let prefix_len = prefix.len();
                    if !prefix.is_empty() {
                        prefix.push('.');
                    }
                    prefix.push_str(key);
                    child.flatten(prefix, keys);
                    prefix.truncate(prefix_len);
                }
            }
            Node::Leaf { value, provenance } => flatten_value(value, *provenance, prefix, keys),
        }
    }

    /// Returns the values at and beneath this node, discarding provenance.
    fn to_value(&self) -> Value {
        match self {
            Node::Leaf { value, .. } => value.clone(),
            Node::Section(children) => Value::Object(
                children
                    .0
                    .iter()
                    .map(|(key, child)| (key.to_string(), child.to_value()))
                    .collect(),
            ),
        }
    }
}

/// Returns whether `value` is, or holds, anything but null.
///
/// A null is absent, and so is an object that holds only nulls or empty objects: the same shapes a
/// section in the tree would not carry.
fn holds_a_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(entries) => entries.values().any(holds_a_value),
        _ => true,
    }
}

/// Collects the dotted key of every value at and beneath one leaf's value, all under `provenance`.
///
/// Object entries are descended into; anything else is a value in its own right. A non-empty object
/// that is itself a setting is reported under its own key too.
fn flatten_value<'a>(
    value: &'a Value, provenance: Provenance, prefix: &mut String, keys: &mut Vec<(String, &'a Value, Provenance)>,
) {
    let Value::Object(entries) = value else {
        keys.push((prefix.clone(), value, provenance));
        return;
    };
    if !entries.is_empty() && is_object_setting(prefix) {
        keys.push((prefix.clone(), value, provenance));
    }

    for (key, entry) in entries {
        let prefix_len = prefix.len();
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(key);
        flatten_value(entry, provenance, prefix, keys);
        prefix.truncate(prefix_len);
    }
}

/// Returns whether the dotted `key` is a setting whose value can be an object: a leaf a model describes,
/// or a key the compatibility classifier has an entry for, which no model describes.
fn is_object_setting(key: &str) -> bool {
    is_modeled_leaf(key) || crate::compatibility::classifier().contains(key)
}

/// Returns whether the dotted `key` is a leaf path of either source model: a setting a model describes,
/// as opposed to a section or a key no model knows.
fn is_modeled_leaf(key: &str) -> bool {
    datadog_agent_config::datadog_leaf_paths().any(|leaf| leaf.iter().copied().eq(key.split('.')))
        || saluki_env_overlay::leaf_paths().any(|leaf| leaf.iter().map(String::as_str).eq(key.split('.')))
}

/// Returns whether `path` is a proper prefix of a modeled leaf path in either source model.
///
/// Such a path is a section that a tree descends through. A path that is a leaf, or that no model
/// describes, is not. This reads the schema's own leaf tables, so it cannot drift from the models.
fn is_section_path(path: &[String]) -> bool {
    datadog_agent_config::datadog_leaf_paths()
        .any(|leaf| leaf.len() > path.len() && leaf.iter().zip(path).all(|(leaf, path)| leaf == path))
        || saluki_env_overlay::leaf_paths().any(|leaf| leaf.len() > path.len() && leaf.starts_with(path))
}

#[cfg(test)]
mod tests {
    use agent_data_plane_config::Provenance;
    use saluki_config::dynamic::{ConfigSetting, Provenance as StreamProvenance};
    use serde_json::json;

    use super::SourceTree;

    /// Builds an Agent layer from `(key, value, provenance)` triples.
    fn agent_layer(settings: &[(&str, serde_json::Value, StreamProvenance)]) -> SourceTree {
        let settings: Vec<_> = settings
            .iter()
            .map(|(key, value, provenance)| ConfigSetting::new(*key, value.clone(), *provenance))
            .collect();

        SourceTree::from_settings(&settings)
    }

    #[test]
    fn local_values_are_explicit() {
        let tree = SourceTree::all_explicit(json!({ "site": "datadoghq.eu", "apm_config": { "enabled": true } }));

        assert_eq!(tree.provenance("site"), Provenance::Explicit);
        assert_eq!(tree.provenance("apm_config.enabled"), Provenance::Explicit);
    }

    #[test]
    fn a_layer_does_not_depend_on_the_order_of_its_settings() {
        let settings = ["b", "a.y", "B", "a.x.z", "c", "a.X"].map(|key| (key, json!(key), StreamProvenance::Default));
        let mut reversed = settings.clone();
        reversed.reverse();
        let tree = agent_layer(&settings);

        assert_eq!(tree, agent_layer(&reversed));
        let keys: Vec<_> = tree.flattened_keys().into_iter().map(|(key, ..)| key).collect();
        assert_eq!(keys, ["B", "a.X", "a.x.z", "a.y", "b", "c"]);
        for (key, value, _) in &settings {
            assert_eq!(tree.value(key), Some(value));
        }
    }

    #[test]
    fn an_unsupplied_key_is_defaulted() {
        let tree = SourceTree::all_explicit(json!({ "site": "datadoghq.eu" }));

        assert_eq!(tree.provenance("dd_url"), Provenance::Default);
        // A section is not a setting, so querying one reports the same as querying a key nothing
        // supplied.
        assert_eq!(tree.provenance("apm_config"), Provenance::Default);
    }

    #[test]
    fn has_explicit_under_finds_an_explicit_value_at_or_beneath_a_prefix() {
        const TLS: &str = "otlp_config.receiver.protocols.grpc.tls";
        let tree = SourceTree::all_explicit(json!({
            "otlp_config": { "receiver": { "protocols": { "grpc": { "tls": { "cert_file": "/etc/cert.pem" } } } } }
        }));

        // An explicit leaf, directly beneath the prefix and at a level above it.
        assert!(tree.has_explicit_under(TLS));
        assert!(tree.has_explicit_under("otlp_config.receiver.protocols"));
        // The prefix is itself the leaf.
        assert!(tree.has_explicit_under("otlp_config.receiver.protocols.grpc.tls.cert_file"));
        // A sibling subtree holds nothing, and so does a prefix nothing supplied.
        assert!(!tree.has_explicit_under("otlp_config.receiver.protocols.http.tls"));
        assert!(!tree.has_explicit_under("otlp_config.receiver.protocols.grpc.tls.key_file"));
        assert!(!tree.has_explicit_under("not_a_datadog_key"));
    }

    #[test]
    fn has_explicit_under_looks_inside_an_explicit_leaf_above_the_prefix() {
        // The models describe `grpc.endpoint`, so `all_explicit` makes `grpc` a section. An Agent
        // setting keyed at `grpc` is still one leaf holding the whole object, and `tls` is inside it.
        const GRPC: &str = "otlp_config.receiver.protocols.grpc";
        let tls = |value| agent_layer(&[(GRPC, json!({ "tls": value }), StreamProvenance::Explicit)]);

        let configured = tls(json!({ "cert_file": "/etc/cert.pem" }));
        assert!(configured.has_explicit_under("otlp_config.receiver.protocols.grpc.tls"));
        assert!(configured.has_explicit_under("otlp_config.receiver.protocols.grpc.tls.cert_file"));
        assert!(!configured.has_explicit_under("otlp_config.receiver.protocols.grpc.tls.key_file"));
        assert!(!configured.has_explicit_under("otlp_config.receiver.protocols.http.tls"));

        // Null, an empty object, and an object of nulls carry no value, as a section would not.
        assert!(!tls(json!(null)).has_explicit_under("otlp_config.receiver.protocols.grpc.tls"));
        assert!(!tls(json!({})).has_explicit_under("otlp_config.receiver.protocols.grpc.tls"));
        assert!(!tls(json!({ "cert_file": null })).has_explicit_under("otlp_config.receiver.protocols.grpc.tls"));

        // A leaf the input only defaulted is not explicit.
        let defaulted = agent_layer(&[(
            GRPC,
            json!({ "tls": { "cert_file": "/etc/cert.pem" } }),
            StreamProvenance::Default,
        )]);
        assert!(!defaulted.has_explicit_under("otlp_config.receiver.protocols.grpc.tls"));
    }

    #[test]
    fn has_explicit_under_counts_a_key_no_model_describes() {
        // `client_ca_file` has no model field, but it still sets TLS up. Both the nested form from a file and
        // the flat key from the Agent's stream must count.
        const TLS: &str = "otlp_config.receiver.protocols.grpc.tls";
        let file = SourceTree::all_explicit(json!({
            "otlp_config": { "receiver": { "protocols": { "grpc": { "tls": { "client_ca_file": "/etc/ca.pem" } } } } }
        }));
        let streamed = agent_layer(&[(
            "otlp_config.receiver.protocols.grpc.tls.client_ca_file",
            json!("/etc/ca.pem"),
            StreamProvenance::Explicit,
        )]);

        assert!(file.has_explicit_under(TLS));
        assert!(streamed.has_explicit_under(TLS));
    }

    #[test]
    fn has_explicit_under_ignores_a_subtree_that_holds_only_defaults() {
        const TLS: &str = "otlp_config.receiver.protocols.grpc.tls";
        let defaults = agent_layer(&[
            (
                "otlp_config.receiver.protocols.grpc.tls.cert_file",
                json!(""),
                StreamProvenance::Default,
            ),
            (
                "otlp_config.receiver.protocols.grpc.tls.key_file",
                json!(""),
                StreamProvenance::Default,
            ),
        ]);

        assert!(!defaults.has_explicit_under(TLS));
        assert!(!defaults.has_explicit_under("otlp_config.receiver.protocols.grpc.tls.cert_file"));

        // One explicit value among the defaults is enough, whichever layer supplies it.
        let local = SourceTree::all_explicit(json!({
            "otlp_config": { "receiver": { "protocols": { "grpc": { "tls": { "key_file": "/etc/key.pem" } } } } }
        }));
        assert!(local.overlay(&defaults).has_explicit_under(TLS));
        assert!(SourceTree::empty()
            .overlay(&defaults)
            .overlay(&local)
            .has_explicit_under(TLS));
    }

    #[test]
    fn settings_expand_dotted_keys_and_keep_values_whole() {
        let tree = agent_layer(&[
            ("dogstatsd_port", json!(8125), StreamProvenance::Explicit),
            ("otlp_config.traces.enabled", json!(true), StreamProvenance::Explicit),
            // An object-valued setting is one leaf: these entry keys contain dots and must survive.
            (
                "additional_endpoints",
                json!({ "https://app.datadoghq.eu": ["deadbeef"] }),
                StreamProvenance::Explicit,
            ),
        ]);

        assert_eq!(
            tree.to_value(),
            json!({
                "dogstatsd_port": 8125,
                "otlp_config": { "traces": { "enabled": true } },
                "additional_endpoints": { "https://app.datadoghq.eu": ["deadbeef"] },
            })
        );
        assert_eq!(tree.provenance("otlp_config.traces.enabled"), Provenance::Explicit);
        // The dotted entry key inside the object value is not a path.
        assert_eq!(
            tree.provenance("additional_endpoints.https://app.datadoghq.eu"),
            Provenance::Default
        );
    }

    #[test]
    fn a_setting_carries_its_own_provenance() {
        let tree = agent_layer(&[
            ("site", json!("datadoghq.eu"), StreamProvenance::Explicit),
            ("dd_url", json!("https://app.datadoghq.com"), StreamProvenance::Default),
        ]);

        assert_eq!(tree.provenance("site"), Provenance::Explicit);
        assert_eq!(tree.provenance("dd_url"), Provenance::Default);
    }

    #[test]
    fn a_later_setting_replaces_an_earlier_one() {
        let tree = agent_layer(&[
            ("dd_url", json!("https://app.datadoghq.com"), StreamProvenance::Default),
            ("dd_url", json!("https://app.datadoghq.eu"), StreamProvenance::Explicit),
        ]);

        assert_eq!(tree.to_value(), json!({ "dd_url": "https://app.datadoghq.eu" }));
        assert_eq!(tree.provenance("dd_url"), Provenance::Explicit);
    }

    #[test]
    fn remove_takes_a_leaf_but_not_a_section() {
        let mut tree = agent_layer(&[
            ("otlp_config.traces.enabled", json!(true), StreamProvenance::Explicit),
            ("site", json!("datadoghq.eu"), StreamProvenance::Default),
        ]);

        assert_eq!(tree.remove("otlp_config.traces"), None);
        assert_eq!(tree.value("otlp_config.traces.enabled"), Some(&json!(true)));
        assert_eq!(
            tree.remove("otlp_config.traces.enabled"),
            Some((json!(true), Provenance::Explicit))
        );
        assert_eq!(tree.remove("site"), Some((json!("datadoghq.eu"), Provenance::Default)));
        assert_eq!(tree.remove("site"), None);
        assert_eq!(tree.value("site"), None);
    }

    // This is issue #1965: the Core Agent streams `dd_url` at its schema default even when the
    // operator configured only `site`, so an unqualified overlay would shadow the local file.
    #[test]
    fn a_defaulted_overlay_value_does_not_shadow_a_local_one() {
        let local = SourceTree::all_explicit(json!({ "dd_url": "https://vector.example.com" }));
        let agent = agent_layer(&[("dd_url", json!("https://app.datadoghq.com"), StreamProvenance::Default)]);

        let merged = local.overlay(&agent);

        assert_eq!(merged.to_value(), json!({ "dd_url": "https://vector.example.com" }));
        assert_eq!(merged.provenance("dd_url"), Provenance::Explicit);
    }

    #[test]
    fn an_explicit_overlay_value_wins() {
        let local = SourceTree::all_explicit(json!({ "dd_url": "https://vector.example.com" }));
        let agent = agent_layer(&[("dd_url", json!("https://app.datadoghq.eu"), StreamProvenance::Explicit)]);

        let merged = local.overlay(&agent);

        assert_eq!(merged.to_value(), json!({ "dd_url": "https://app.datadoghq.eu" }));
        assert_eq!(merged.provenance("dd_url"), Provenance::Explicit);
    }

    #[test]
    fn a_defaulted_overlay_value_supplies_a_key_nobody_configured() {
        let agent = agent_layer(&[("dd_url", json!("https://app.datadoghq.com"), StreamProvenance::Default)]);

        let merged = SourceTree::empty().overlay(&agent);

        // The effective value is still the default URL; what changes is that translation can now see
        // that nothing set it.
        assert_eq!(merged.to_value(), json!({ "dd_url": "https://app.datadoghq.com" }));
        assert_eq!(merged.provenance("dd_url"), Provenance::Default);
    }

    #[test]
    fn a_section_merges_per_leaf() {
        let local = SourceTree::all_explicit(json!({
            "apm_config": { "compute_stats_by_span_kind": true, "enable_rare_sampler": true }
        }));
        let agent = agent_layer(&[
            (
                "apm_config.enable_rare_sampler",
                json!(false),
                StreamProvenance::Explicit,
            ),
            // A default must not erase the local value in the same section.
            (
                "apm_config.compute_stats_by_span_kind",
                json!(false),
                StreamProvenance::Default,
            ),
        ]);

        let merged = local.overlay(&agent);

        assert_eq!(
            merged.to_value(),
            json!({ "apm_config": { "compute_stats_by_span_kind": true, "enable_rare_sampler": false } })
        );
    }

    #[test]
    fn a_map_valued_leaf_is_replaced_wholesale_not_key_unioned() {
        let local = SourceTree::all_explicit(json!({ "additional_endpoints": { "https://a.example.com": ["k1"] } }));
        let agent = agent_layer(&[(
            "additional_endpoints",
            json!({ "https://b.example.com": ["k2"] }),
            StreamProvenance::Explicit,
        )]);

        let merged = local.overlay(&agent);

        assert_eq!(
            merged.to_value(),
            json!({ "additional_endpoints": { "https://b.example.com": ["k2"] } })
        );
    }

    #[test]
    fn an_array_leaf_is_replaced_rather_than_adjoined() {
        let local = SourceTree::all_explicit(json!({ "dogstatsd_mapper_profiles": ["a"] }));
        let agent = agent_layer(&[("dogstatsd_mapper_profiles", json!(["b"]), StreamProvenance::Explicit)]);

        assert_eq!(
            local.overlay(&agent).to_value(),
            json!({ "dogstatsd_mapper_profiles": ["b"] })
        );
    }

    #[test]
    fn an_unmodeled_object_key_is_one_leaf() {
        // No model describes `not_a_datadog_key`, so there is no schema to split its value by and it
        // is replaced whole rather than merged entry by entry.
        let local = SourceTree::all_explicit(json!({ "not_a_datadog_key": { "a": 1, "b": 2 } }));
        let agent = agent_layer(&[("not_a_datadog_key", json!({ "a": 9 }), StreamProvenance::Explicit)]);

        assert_eq!(
            local.overlay(&agent).to_value(),
            json!({ "not_a_datadog_key": { "a": 9 } })
        );
    }

    #[test]
    fn flattened_keys_report_dotted_paths_and_provenance() {
        let local = SourceTree::all_explicit(json!({ "site": "datadoghq.eu" }));
        let agent = agent_layer(&[
            ("dogstatsd_port", json!(9125), StreamProvenance::Explicit),
            ("otlp_config.traces.enabled", json!(true), StreamProvenance::Default),
            // An array value is one key, not one key per element.
            (
                "dogstatsd_mapper_profiles",
                json!([{ "name": "a" }]),
                StreamProvenance::Default,
            ),
        ]);

        let merged = local.overlay(&agent);
        let keys = merged.flattened_keys();

        assert_eq!(
            keys,
            vec![
                (
                    "dogstatsd_mapper_profiles".to_string(),
                    &json!([{ "name": "a" }]),
                    Provenance::Default
                ),
                ("dogstatsd_port".to_string(), &json!(9125), Provenance::Explicit),
                (
                    "otlp_config.traces.enabled".to_string(),
                    &json!(true),
                    Provenance::Default
                ),
                ("site".to_string(), &json!("datadoghq.eu"), Provenance::Explicit),
            ]
        );
    }

    #[test]
    fn flattened_keys_descend_into_an_object_value() {
        // A key no model describes is one leaf holding a whole object, but a by-key consumer still has
        // to see the keys inside it: an unsupported key is exactly the kind of key no model declares.
        // They all report the provenance of the input that supplied the object.
        let tree = SourceTree::all_explicit(json!({ "not_a_datadog_key": { "a": 1, "b": { "c": 2 } } }));

        assert_eq!(
            tree.flattened_keys(),
            vec![
                ("not_a_datadog_key.a".to_string(), &json!(1), Provenance::Explicit),
                ("not_a_datadog_key.b.c".to_string(), &json!(2), Provenance::Explicit),
            ]
        );
    }

    #[test]
    fn flattened_keys_report_a_classified_object_setting_under_its_own_key() {
        // A setting no model describes can still have a classifier entry, and then the compatibility check
        // must find it under its own key, not only under the keys inside it. This holds whether the object
        // arrives inside an unmodeled section from a file, or as one streamed setting.
        let endpoints = json!({ "https://example.test": ["api-key"] });
        let file = SourceTree::all_explicit(json!({ "use_v3_api": { "distributions": { "endpoints": endpoints } } }));
        let streamed = SourceTree::from_settings(&[ConfigSetting::new(
            "use_v3_api.distributions.endpoints",
            endpoints.clone(),
            StreamProvenance::Explicit,
        )]);

        for tree in [file, streamed] {
            let keys = tree.flattened_keys();
            assert!(
                keys.contains(&(
                    "use_v3_api.distributions.endpoints".to_string(),
                    &endpoints,
                    Provenance::Explicit
                )),
                "{keys:?}"
            );
        }
    }

    #[test]
    fn flattened_keys_report_a_modeled_map_setting_under_its_own_key() {
        // A setting a model describes can hold a map. It stays reachable as the setting it is, and its
        // entries are still reported, so a by-key consumer finds it whichever way it looks.
        let remappings = json!({ "io.opentelemetry.javaagent.spring.client": "spring.client" });
        let tree = SourceTree::all_explicit(json!({
            "otlp_config": { "traces": { "span_name_remappings": remappings } }
        }));

        assert_eq!(
            tree.flattened_keys(),
            vec![
                (
                    "otlp_config.traces.span_name_remappings".to_string(),
                    &remappings,
                    Provenance::Explicit
                ),
                (
                    "otlp_config.traces.span_name_remappings.io.opentelemetry.javaagent.spring.client".to_string(),
                    &json!("spring.client"),
                    Provenance::Explicit
                ),
            ]
        );
    }

    #[test]
    fn keys_from_both_layers_coexist() {
        let local = SourceTree::all_explicit(json!({ "site": "datadoghq.eu" }));
        let agent = agent_layer(&[("dogstatsd_port", json!(9125), StreamProvenance::Explicit)]);

        assert_eq!(
            local.overlay(&agent).to_value(),
            json!({ "site": "datadoghq.eu", "dogstatsd_port": 9125 })
        );
    }
}
