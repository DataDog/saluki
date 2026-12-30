//! Bounded YAML input before Datadog key resolution and Go YAML v2 merge expansion.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    rc::Rc,
};

use granit_parser::{Event, Parser, ScalarStyle};
use serde::{
    de::{self, IntoDeserializer as _, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::Value;

use super::{Key, ScalarKind};

/// A YAML value before key resolution, with every mapping entry retained.
pub(super) enum RawNode {
    Scalar(Value),
    Seq(Vec<RawNode>),
    Map(Vec<(Option<Key>, WrittenKey, RawNode)>),
}

impl From<Value> for RawNode {
    fn from(value: Value) -> Self {
        Self::Scalar(value)
    }
}

/// A mapping key's string spelling and merge marker.
#[derive(Clone, Default)]
pub(super) struct WrittenKey {
    text: String,
    merge: bool,
}

/// The key spellings and merge markers from parser events. An alias shares its anchor's layout.
enum Layout {
    Scalar(WrittenKey),
    Seq(Vec<Rc<Layout>>),
    Map(Vec<(WrittenKey, Rc<Layout>)>),
}

type Entry<'a> = (Option<Key>, &'a str, &'a RawNode);

/// A bounded YAML tree with key presentation and validated merge values.
pub(super) struct Document {
    pub(super) root: RawNode,
}

impl Document {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut options = saluki_config::yaml::options();
        let merge_limit = options
            .budget
            .as_ref()
            .map_or(usize::MAX, |budget| budget.max_merge_keys);
        // The Agent applies merges where they occur, including merges after explicit entries.
        options.merge_keys = serde_saphyr::MergeKeyPolicy::AsOrdinary;
        options.duplicate_keys = serde_saphyr::DuplicateKeyPolicy::PassThrough;
        // Parse before inspecting presentation. This retains the shared depth, alias, and scalar limits.
        let mut root: RawNode =
            serde_saphyr::from_str_with_options(text, options).map_err(|error| error.to_string())?;
        let mut parser_options = granit_parser::Options::default();
        parser_options.emit_comments = false;
        let layout = read_layout(
            &mut Parser::new_from_str_with_options(text, parser_options),
            &mut HashMap::new(),
        )?
        .0;
        root.apply_layout(&layout)?;
        let document = Self { root };
        Self::validate(&document.root, &mut 0, merge_limit)?;
        Ok(document)
    }

    pub(super) fn entries<'a>(&self, node: &'a RawNode, typed: bool) -> Result<Vec<Entry<'a>>, String> {
        let mut entries = Vec::new();
        Self::append_entries(node, &mut entries)?;
        let mut seen = HashSet::new();
        entries.reverse();
        entries.retain(|(key, text, _)| {
            seen.insert(if typed {
                // Go equates signed float zeros. Keep the winning key's own text for rendering.
                match key {
                    Some(Key::Typed(text, ScalarKind::Float)) if text == "-0" => {
                        Some(Key::Typed("0".to_owned(), ScalarKind::Float))
                    }
                    _ => key.clone(),
                }
            } else {
                Some(Key::Written((*text).to_owned()))
            })
        });
        entries.reverse();
        Ok(entries)
    }

    fn append_entries<'a>(node: &'a RawNode, result: &mut Vec<Entry<'a>>) -> Result<(), String> {
        let RawNode::Map(entries) = node else {
            return Err(merge_error());
        };
        for (key, written, value) in entries {
            if written.merge {
                match value {
                    RawNode::Map(..) => Self::append_entries(value, result)?,
                    RawNode::Seq(items) => {
                        // Go YAML v2 applies later merge sources first, so the first source wins.
                        for item in items.iter().rev() {
                            Self::append_entries(item, result)?;
                        }
                    }
                    RawNode::Scalar(_) => return Err(merge_error()),
                }
            } else {
                result.push((key.clone(), written.text.as_str(), value));
            }
        }
        Ok(())
    }

    fn validate(node: &RawNode, merge_count: &mut usize, limit: usize) -> Result<(), String> {
        match node {
            RawNode::Scalar(_) => {}
            RawNode::Seq(items) => {
                for item in items {
                    Self::validate(item, merge_count, limit)?;
                }
            }
            RawNode::Map(entries) => {
                for (_, written, value) in entries {
                    if written.merge {
                        *merge_count += 1;
                        if *merge_count > limit {
                            return Err("YAML merge key limit exceeded".to_owned());
                        }
                        match value {
                            RawNode::Map(..) => {}
                            RawNode::Seq(items) if items.iter().all(|item| matches!(item, RawNode::Map(..))) => {}
                            _ => return Err(merge_error()),
                        }
                    }
                    Self::validate(value, merge_count, limit)?;
                }
            }
        }
        Ok(())
    }
}

impl RawNode {
    fn apply_layout(&mut self, layout: &Layout) -> Result<(), String> {
        match (self, layout) {
            (Self::Scalar(_), Layout::Scalar(_)) => {}
            (Self::Seq(items), Layout::Seq(layouts)) if items.len() == layouts.len() => {
                for (item, layout) in items.iter_mut().zip(layouts) {
                    item.apply_layout(layout)?;
                }
            }
            (Self::Map(entries), Layout::Map(layouts)) if entries.len() == layouts.len() => {
                for ((key, written, value), (presentation, layout)) in entries.iter_mut().zip(layouts) {
                    *written = presentation.clone();
                    // String deserialization decodes !!binary keys; parser events retain base64 text.
                    if let Some(Key::Written(text)) = key {
                        written.text.clone_from(text);
                    }
                    value.apply_layout(layout)?;
                }
            }
            _ => return Err(metadata_error()),
        }
        Ok(())
    }
}

struct RawVisitor;

impl<'de> Deserialize<'de> for RawNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(RawVisitor)
    }
}

impl<'de> Visitor<'de> for RawVisitor {
    type Value = RawNode;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any valid YAML value")
    }
    visit_scalars!('de);
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<RawNode, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(RawNode::Seq(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawNode, A::Error> {
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<Option<Key>>()? {
            entries.push((key, WrittenKey::default(), map.next_value()?));
        }
        Ok(RawNode::Map(entries))
    }
}

fn metadata_error() -> String {
    "invalid YAML mapping metadata".to_owned()
}
fn merge_error() -> String {
    "YAML map merge requires a map or sequence of maps".to_owned()
}

/// Reads presentation after budget validation. Quoted/tagged strings and scalar alias keys are not merges.
fn read_layout<'a>(
    parser: &mut Parser<'a, granit_parser::StrInput<'a>>, anchors: &mut HashMap<usize, Rc<Layout>>,
) -> Result<(Rc<Layout>, bool), String> {
    loop {
        let (event, _) = parser
            .next_event()
            .ok_or_else(metadata_error)?
            .map_err(|_| metadata_error())?;
        let (layout, anchor) = match event {
            Event::StreamStart | Event::DocumentStart(..) => continue,
            Event::StreamEnd => (
                Layout::Scalar(WrittenKey {
                    text: String::new(),
                    merge: false,
                }),
                0,
            ),
            Event::Scalar(value, style, anchor, tag) => {
                let merge = value == "<<"
                    && match tag.as_deref() {
                        Some(tag) => tag.suffix_in_namespace("tag:yaml.org,2002:").as_deref() == Some("merge"),
                        None => style == ScalarStyle::Plain,
                    };
                (
                    Layout::Scalar(WrittenKey {
                        text: value.into_owned(),
                        merge,
                    }),
                    anchor,
                )
            }
            Event::Alias(anchor) => {
                return anchors
                    .get(&anchor)
                    .cloned()
                    .map(|layout| (layout, true))
                    .ok_or_else(metadata_error)
            }
            Event::SequenceStart(_, anchor, _) => {
                let mut items = Vec::new();
                while !matches!(
                    parser
                        .peek()
                        .ok_or_else(metadata_error)?
                        .map_err(|_| metadata_error())?
                        .0,
                    Event::SequenceEnd
                ) {
                    items.push(read_layout(parser, anchors)?.0);
                }
                parser.next_event();
                (Layout::Seq(items), anchor)
            }
            Event::MappingStart(_, anchor, _) => {
                let mut entries = Vec::new();
                while !matches!(
                    parser
                        .peek()
                        .ok_or_else(metadata_error)?
                        .map_err(|_| metadata_error())?
                        .0,
                    Event::MappingEnd
                ) {
                    let (key, alias) = read_layout(parser, anchors)?;
                    let Layout::Scalar(written) = key.as_ref() else {
                        return Err("a scalar mapping key is required".to_owned());
                    };
                    let mut written = written.clone();
                    if alias {
                        written.merge = false;
                    }
                    entries.push((written, read_layout(parser, anchors)?.0));
                }
                parser.next_event();
                (Layout::Map(entries), anchor)
            }
            _ => return Err(metadata_error()),
        };
        let layout = Rc::new(layout);
        if anchor != 0 {
            anchors.insert(anchor, Rc::clone(&layout));
        }
        return Ok((layout, false));
    }
}
