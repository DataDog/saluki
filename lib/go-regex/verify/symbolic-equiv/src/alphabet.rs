use std::collections::{BTreeSet, HashSet};

pub type Ranges = Vec<(u32, u32)>;

const LIMIT: u32 = 0x110000;
const SURROGATES: std::ops::Range<u32> = 0xd800..0xe000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Default)]
pub enum Context {
    #[default]
    Edge,
    Word,
    Newline,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Symbol {
    pub ch: char,
    pub context: Context,
}

pub fn contains(ranges: &Ranges, c: char) -> bool {
    let cp = c as u32;
    let i = ranges.partition_point(|&(_, hi)| hi < cp);
    ranges.get(i).is_some_and(|&(lo, _)| lo <= cp)
}

pub fn minterms(mut predicates: Vec<Ranges>) -> Vec<Symbol> {
    // Width distinguishes byte offsets and makes each shortest-path edge weight exact.
    predicates.extend([
        vec![
            (b'0' as u32, b'9' as u32),
            (b'A' as u32, b'Z' as u32),
            (b'_' as u32, b'_' as u32),
            (b'a' as u32, b'z' as u32),
        ],
        vec![(10, 10)],
        vec![(0, 0x7f)],
        vec![(0x80, 0x7ff)],
        vec![(0x800, 0xffff)],
    ]);
    predicates.sort_unstable();
    predicates.dedup();

    let mut events = vec![
        (0, 0, false),
        (SURROGATES.start, 0, false),
        (SURROGATES.end, 0, false),
        (LIMIT, 0, false),
    ];
    events.extend(predicates.iter().enumerate().flat_map(|(id, ranges)| {
        ranges
            .iter()
            .flat_map(move |&(lo, hi)| [(lo, id + 1, true), (hi + 1, id + 1, false)])
    }));
    events.sort_unstable();
    let mut active = BTreeSet::new();
    let mut seen = HashSet::new();
    let mut symbols = Vec::new();
    let mut events = events.into_iter().peekable();
    while let Some((lo, id, enters)) = events.next() {
        if enters {
            active.insert(id);
        } else {
            active.remove(&id);
        }
        if lo == LIMIT || SURROGATES.contains(&lo) || events.peek().is_some_and(|e| e.0 == lo) {
            continue;
        }
        // Equal predicate signatures can occupy disconnected intervals.
        if seen.insert(active.iter().copied().collect::<Vec<_>>()) {
            let ch = char::from_u32(lo).unwrap();
            let context = match ch {
                '\n' => Context::Newline,
                '_' | '0'..='9' | 'A'..='Z' | 'a'..='z' => Context::Word,
                _ => Context::Other,
            };
            symbols.push(Symbol { ch, context });
        }
    }
    symbols.sort_unstable_by_key(|s| (s.ch.len_utf8(), s.ch));
    symbols
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_disconnected_intervals_without_merging_widths() {
        let class = vec![(0x80, 0x81), (0x90, 0x91), (0x800, 0x800)];
        let got = minterms(vec![class.clone()]);
        let inside: Vec<_> = got.iter().filter(|s| contains(&class, s.ch)).map(|s| s.ch).collect();
        assert_eq!(inside, ['\u{80}', '\u{800}']);
        assert!(got.iter().any(|s| s.ch == '\u{10000}'));
    }
}
