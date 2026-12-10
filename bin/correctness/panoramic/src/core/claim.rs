//! Claims: the facts about a case that a passing step shows, and that a step of a later procedure entry may rely on.
//!
//! A claim names a participant and a set of items. The core does not know what the items are: the steps that share a
//! kind of item name it, and build its claims. The plan matches a presumed claim against the established claims by the
//! containment of their sets of items, see [`Claim::shows`].

use std::fmt::Write as _;

use serde::Serialize;

/// A fact about the case that a step shows when it passes, and that a step of a later entry may rely on.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Claim {
    /// An item of `items` arrived at `at`. This is an event, so it holds for the rest of the procedure.
    Reached { at: Where, items: Items },
    /// `at` holds its final set of `items`: none of them still arrives or changes. This is a state, so an action ends
    /// it.
    Settled { at: String, items: Items },
}

/// Where a claim holds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Where {
    /// Some participant. Only a presumption uses it.
    Anywhere,
    Participant(String),
}

/// A set of items of one kind.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Items {
    /// The kind, such as `metrics` or `spans`. The steps that share a kind name it, and a case never does.
    pub(crate) kind: &'static str,
    /// What the names of the items name, such as `service` when spans are named by their service. `None` if the names
    /// are the names of the items.
    #[serde(skip)]
    pub(crate) named_by: Option<&'static str>,
    pub(crate) name: Names,
    /// A narrowing of the items by class, from wide to narrow, such as `["non_finite", "nan"]`. Empty is every class.
    pub(crate) class: &'static [&'static str],
}

/// The names of the items of a set.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Names {
    #[cfg_attr(not(test), expect(dead_code, reason = "no step claims every item of a kind yet"))]
    All,
    Prefix(String),
    Exact(String),
}

impl Names {
    /// Returns `true` if every name of `other` is a name of `self`.
    fn contains(&self, other: &Names) -> bool {
        match (self, other) {
            (Self::All, _) => true,
            (Self::Prefix(prefix), Self::Prefix(name) | Self::Exact(name)) => name.starts_with(prefix.as_str()),
            (Self::Exact(name), Self::Exact(other)) => name == other,
            (Self::Prefix(_) | Self::Exact(_), Self::All) | (Self::Exact(_), Self::Prefix(_)) => false,
        }
    }
}

impl Items {
    /// Returns `true` if every item of `other` is an item of `self`.
    pub(crate) fn contains(&self, other: &Items) -> bool {
        self.kind == other.kind && self.name.contains(&other.name) && other.class.starts_with(self.class)
    }

    /// The items in words, such as `metrics 'app.*' of class 'nan'` or `spans of service 'app'`.
    fn describe(&self) -> String {
        let mut text = self.kind.to_string();
        if let (Some(named_by), Names::Prefix(_) | Names::Exact(_)) = (self.named_by, &self.name) {
            let _ = write!(text, " of {}", named_by);
        }
        match &self.name {
            Names::All => {}
            Names::Prefix(prefix) => {
                let _ = write!(text, " '{}*'", prefix);
            }
            Names::Exact(name) => {
                let _ = write!(text, " '{}'", name);
            }
        }
        if let Some(class) = self.class.last() {
            let _ = write!(text, " of class '{}'", class);
        }
        text
    }
}

impl Claim {
    /// Returns `true` if this established claim shows `presumed`.
    ///
    /// A reached claim shows a reached presumption at the same place, or at `Anywhere`, if the presumed items contain
    /// its items: an item of a narrow set is an item of every wider set. A settled claim shows a settled presumption at
    /// the same participant if its items contain the presumed items: when a wide set is final, so is every narrower
    /// set.
    pub(crate) fn shows(&self, presumed: &Claim) -> bool {
        match (self, presumed) {
            (
                Self::Reached { at, items },
                Self::Reached {
                    at: wanted,
                    items: presumed,
                },
            ) => (*wanted == Where::Anywhere || wanted == at) && presumed.contains(items),
            (
                Self::Settled { at, items },
                Self::Settled {
                    at: wanted,
                    items: presumed,
                },
            ) => at == wanted && items.contains(presumed),
            (Self::Reached { .. }, Self::Settled { .. }) | (Self::Settled { .. }, Self::Reached { .. }) => false,
        }
    }

    /// The claim in words, as plan errors and `panoramic plan --text` show it.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Reached {
                at: Where::Anywhere,
                items,
            } => format!("{} reached some participant", items.describe()),
            Self::Reached {
                at: Where::Participant(at),
                items,
            } => format!("{} reached '{}'", items.describe(), at),
            Self::Settled { at, items } => format!("{} settled at '{}'", items.describe(), at),
        }
    }
}

/// The claims that hold when a procedure entry starts, each with the label of the step that established it, such as
/// `3.1`.
///
/// The claims of an entry hold for the entries after it. An entry that holds an action ends every settled claim of the
/// entries before it.
#[derive(Debug, Default)]
pub(crate) struct Established {
    claims: Vec<(String, Claim)>,
}

impl Established {
    /// The label of the first step that established a claim that shows `presumed`, or `None` if no claim shows it.
    pub(crate) fn shown_by(&self, presumed: &Claim) -> Option<&str> {
        self.claims
            .iter()
            .find(|(_, claim)| claim.shows(presumed))
            .map(|(at, _)| at.as_str())
    }

    /// Adds the claims that an entry establishes, each with the label of its step. If the entry holds an action, it
    /// first ends every settled claim of the earlier entries.
    pub(crate) fn add_entry(&mut self, holds_action: bool, claims: impl IntoIterator<Item = (String, Claim)>) {
        if holds_action {
            self.claims.retain(|(_, claim)| !matches!(claim, Claim::Settled { .. }));
        }
        self.claims.extend(claims);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(kind: &'static str, name: Names, class: &'static [&'static str]) -> Items {
        Items {
            kind,
            named_by: None,
            name,
            class,
        }
    }

    fn metrics(name: Names, class: &'static [&'static str]) -> Items {
        items("metrics", name, class)
    }

    fn prefix(prefix: &str) -> Names {
        Names::Prefix(prefix.to_string())
    }

    fn exact(name: &str) -> Names {
        Names::Exact(name.to_string())
    }

    fn reached(at: &str, items: Items) -> Claim {
        Claim::Reached {
            at: Where::Participant(at.to_string()),
            items,
        }
    }

    fn settled(at: &str, items: Items) -> Claim {
        Claim::Settled {
            at: at.to_string(),
            items,
        }
    }

    #[test]
    fn a_set_contains_the_sets_of_narrower_names_of_its_kind() {
        let all = metrics(Names::All, &[]);
        let wide = metrics(prefix("fx."), &[]);
        let narrow = metrics(prefix("fx.a"), &[]);
        let one = metrics(exact("fx.a.b"), &[]);
        for (outer, inner, contained) in [
            (&all, &wide, true),
            (&all, &one, true),
            (&wide, &narrow, true),
            (&wide, &one, true),
            (&one, &one, true),
            (&wide, &wide, true),
            (&narrow, &wide, false),
            (&wide, &all, false),
            (&one, &narrow, false),
            (&one, &all, false),
        ] {
            assert_eq!(outer.contains(inner), contained, "{:?} contains {:?}", outer, inner);
        }
        assert!(!metrics(prefix("fz."), &[]).contains(&narrow));
        assert!(!metrics(exact("fx.a.c"), &[]).contains(&one));
        assert!(!items("spans", Names::All, &[]).contains(&metrics(exact("fx"), &[])));
    }

    #[test]
    fn a_set_contains_the_sets_of_its_class_and_of_narrower_classes() {
        let any = metrics(prefix("fx."), &[]);
        let non_finite = metrics(prefix("fx."), &["non_finite"]);
        let nan = metrics(prefix("fx."), &["non_finite", "nan"]);
        let finite = metrics(prefix("fx."), &["finite"]);
        for (outer, inner, contained) in [
            (&any, &non_finite, true),
            (&any, &nan, true),
            (&non_finite, &nan, true),
            (&nan, &nan, true),
            (&nan, &non_finite, false),
            (&non_finite, &any, false),
            (&finite, &nan, false),
            (&non_finite, &finite, false),
        ] {
            assert_eq!(outer.contains(inner), contained, "{:?} contains {:?}", outer, inner);
        }
    }

    #[test]
    fn a_reached_claim_shows_a_presumption_of_a_wider_set_at_its_place_or_anywhere() {
        let delivered = reached("here", metrics(prefix("fx.a"), &["non_finite", "nan"]));
        let anywhere = |items| Claim::Reached {
            at: Where::Anywhere,
            items,
        };
        for (presumed, shown) in [
            (anywhere(metrics(prefix("fx.a"), &["non_finite", "nan"])), true),
            (anywhere(metrics(prefix("fx."), &["non_finite"])), true),
            (anywhere(metrics(Names::All, &[])), true),
            (reached("here", metrics(prefix("fx."), &[])), true),
            (reached("there", metrics(prefix("fx."), &[])), false),
            (anywhere(metrics(prefix("fx.a.b"), &[])), false),
            (anywhere(metrics(exact("fx.a"), &[])), false),
            (anywhere(metrics(prefix("fx."), &["finite"])), false),
            (anywhere(items("spans", Names::All, &[])), false),
            (settled("here", metrics(prefix("fx.a"), &["non_finite", "nan"])), false),
        ] {
            assert_eq!(delivered.shows(&presumed), shown, "{}", presumed.describe());
        }
    }

    #[test]
    fn a_settled_claim_shows_a_presumption_of_a_narrower_set_at_its_participant() {
        let counted = settled("here", metrics(prefix("fx."), &["non_finite"]));
        for (presumed, shown) in [
            (settled("here", metrics(prefix("fx."), &["non_finite"])), true),
            (settled("here", metrics(exact("fx.a"), &["non_finite", "nan"])), true),
            (settled("there", metrics(exact("fx.a"), &["non_finite"])), false),
            (settled("here", metrics(Names::All, &["non_finite"])), false),
            (settled("here", metrics(prefix("fx."), &[])), false),
            (reached("here", metrics(prefix("fx."), &["non_finite"])), false),
        ] {
            assert_eq!(counted.shows(&presumed), shown, "{}", presumed.describe());
        }
    }

    #[test]
    fn an_action_ends_the_settled_claims_of_earlier_entries_and_keeps_its_own() {
        let mut established = Established::default();
        let (was_reached, was_settled) = (
            reached("here", metrics(Names::All, &[])),
            settled("here", metrics(Names::All, &[])),
        );
        established.add_entry(
            false,
            [
                ("1".to_string(), was_reached.clone()),
                ("1".to_string(), was_settled.clone()),
            ],
        );
        assert_eq!(established.shown_by(&was_settled), Some("1"));
        let now_settled = settled("there", metrics(Names::All, &[]));
        established.add_entry(true, [("2".to_string(), now_settled.clone())]);
        assert_eq!(established.shown_by(&was_reached), Some("1"));
        assert_eq!(established.shown_by(&was_settled), None);
        assert_eq!(established.shown_by(&now_settled), Some("2"));
    }

    #[test]
    fn a_set_names_what_its_names_name() {
        let spans = Items {
            kind: "spans",
            named_by: Some("service"),
            name: exact("fx"),
            class: &[],
        };
        assert_eq!(spans.describe(), "spans of service 'fx'");
        assert_eq!(
            metrics(prefix("fx."), &["non_finite", "nan"]).describe(),
            "metrics 'fx.*' of class 'nan'"
        );
    }
}
