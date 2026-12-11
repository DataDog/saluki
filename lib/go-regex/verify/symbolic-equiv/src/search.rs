use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

use crate::alphabet::{Context, Symbol};
use crate::oracle::Spans;
use crate::program::{assertions, Inst, Pc, Program};
use crate::{agree, ByEngine};

type Slots = Vec<i32>;

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Thread {
    pc: Pc,
    slots: Slots,
}

struct Walker<'a> {
    program: &'a Program,
    seen: Vec<bool>,
    pending: Vec<Thread>,
}

impl<'a> Walker<'a> {
    fn new(program: &'a Program) -> Self {
        Self {
            program,
            seen: vec![false; program.inst.len()],
            pending: Vec::new(),
        }
    }

    fn step(
        &mut self, roots: impl IntoIterator<Item = Thread>, mask: u32, symbol: Option<usize>, offset: i32,
    ) -> (Vec<Thread>, Option<Slots>) {
        self.seen.fill(false);
        self.pending.clear();
        let mut next = Vec::<Thread>::new();
        for root in roots {
            self.pending.push(root);
            while let Some(mut t) = self.pending.pop() {
                loop {
                    if std::mem::replace(&mut self.seen[t.pc], true) {
                        break;
                    }
                    match &self.program.inst[t.pc] {
                        Inst::Split([first, second]) => {
                            self.pending.push(Thread {
                                pc: *second,
                                slots: t.slots.clone(),
                            });
                            t.pc = *first;
                        }
                        Inst::Jump(pc) => t.pc = *pc,
                        Inst::Capture { slot, next } => {
                            if let Some(value) = t.slots.get_mut(*slot) {
                                *value = offset;
                            }
                            t.pc = *next;
                        }
                        Inst::Assert { mask: need, next } if mask & need == *need => t.pc = *next,
                        Inst::Assert { .. } | Inst::Fail => break,
                        Inst::Rune { set, next: pc } => {
                            if symbol.is_some_and(|s| set[s]) && !next.iter().any(|t| t.pc == *pc) {
                                t.pc = *pc;
                                next.push(t);
                            }
                            break;
                        }
                        Inst::Match => {
                            // Consuming threads already queued have higher priority than this fallback.
                            if let Some(end) = t.slots.get_mut(1) {
                                *end = offset;
                            }
                            return (next, Some(t.slots));
                        }
                    }
                }
            }
        }
        (next, None)
    }

    // None is the absorbing state: a match has already been observed.
    fn subset(&mut self, state: &Option<Vec<Pc>>, mask: u32, symbol: Option<usize>) -> Option<Vec<Pc>> {
        let start = self.program.start;
        let roots = state
            .as_ref()?
            .iter()
            .copied()
            .chain([start])
            .map(|pc| Thread { pc, slots: Vec::new() });
        let (next, found) = self.step(roots, mask, symbol, 0);
        if found.is_some() {
            return None;
        }
        let mut pcs: Vec<_> = next.into_iter().map(|t| t.pc).collect();
        pcs.sort_unstable();
        Some(pcs)
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct Product {
    prev: Context,
    sides: ByEngine<Option<Vec<Pc>>>,
}

struct ProductNode {
    state: Product,
    distance: usize,
    parent: Option<(usize, char)>,
}

pub struct LanguageSearch {
    pub states: usize,
    pub witness: Option<(String, ByEngine<bool>)>,
}

pub fn symmetric_difference(programs: &ByEngine<Program>, alphabet: &[Symbol]) -> LanguageSearch {
    let mut walker = programs.each_ref().map(Walker::new);
    let initial = Product {
        prev: Context::Edge,
        sides: std::array::from_fn(|_| Some(vec![])),
    };
    let mut nodes = vec![ProductNode {
        state: initial.clone(),
        distance: 0,
        parent: None,
    }];
    let mut states = HashMap::from([(initial, 0)]);
    // Weighted BFS: consuming a scalar costs its length in UTF-8 bytes.
    let mut pending = BinaryHeap::from([Reverse((0, 0))]);
    let mut visited = 0;
    while let Some(Reverse((distance, id))) = pending.pop() {
        if distance != nodes[id].distance {
            continue;
        }
        let state = nodes[id].state.clone();
        visited += 1;
        let eof = assertions(state.prev, Context::Edge);
        let accepts = std::array::from_fn(|i| walker[i].subset(&state.sides[i], eof, None).is_none());
        if !agree(&accepts) {
            let mut cursor = id;
            let mut rev = Vec::new();
            while let Some((parent, ch)) = nodes[cursor].parent {
                rev.push(ch);
                cursor = parent;
            }
            return LanguageSearch {
                states: visited,
                witness: Some((rev.into_iter().rev().collect(), accepts)),
            };
        }
        if state.sides.iter().all(Option::is_none) {
            continue;
        }
        for (letter, symbol) in alphabet.iter().enumerate() {
            let mask = assertions(state.prev, symbol.context);
            let next = Product {
                prev: symbol.context,
                sides: std::array::from_fn(|i| walker[i].subset(&state.sides[i], mask, Some(letter))),
            };
            let cost = distance + symbol.ch.len_utf8();
            let parent = Some((id, symbol.ch));
            match states.entry(next) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    let next_id = *entry.get();
                    let node = &mut nodes[next_id];
                    if cost < node.distance {
                        node.distance = cost;
                        node.parent = parent;
                        pending.push(Reverse((cost, next_id)));
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let next_id = nodes.len();
                    nodes.push(ProductNode {
                        state: entry.key().clone(),
                        distance: cost,
                        parent,
                    });
                    entry.insert(next_id);
                    pending.push(Reverse((cost, next_id)));
                }
            }
        }
    }
    LanguageSearch {
        states: visited,
        witness: None,
    }
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct SearchSide {
    threads: Vec<Thread>,
    best: Option<Slots>,
}

impl SearchSide {
    fn step(&self, walker: &mut Walker<'_>, mask: u32, symbol: Option<usize>, offset: i32) -> Self {
        let start = self.best.is_none().then(|| {
            let mut slots = vec![-1; walker.program.slots];
            slots[0] = offset;
            Thread { pc: walker.program.start, slots }
        });
        // Older start positions outrank a new start; a found match suppresses lower-priority starts.
        let (threads, found) = walker.step(self.threads.iter().cloned().chain(start), mask, symbol, offset);
        Self { threads, best: found.or_else(|| self.best.clone()) }
    }
}

#[derive(Clone, Default, Eq, Hash, PartialEq)]
struct PikeState {
    prev: Context,
    current: i32,
    sides: ByEngine<SearchSide>,
}

impl PikeState {
    fn advance(&self, walkers: &mut ByEngine<Walker<'_>>, letter: usize, symbol: Symbol, next_boundary: i32) -> Self {
        let mask = assertions(self.prev, symbol.context);
        Self {
            prev: symbol.context,
            current: next_boundary,
            sides: std::array::from_fn(|i| self.sides[i].step(&mut walkers[i], mask, Some(letter), self.current)),
        }
    }

    fn tags_mut(&mut self) -> impl Iterator<Item = &mut i32> {
        self.sides.iter_mut().flat_map(|side| {
            side.best.iter_mut().chain(side.threads.iter_mut().map(|t| &mut t.slots)).flatten()
        }).filter(|tag| **tag >= 0)
    }

    fn canonicalize(&mut self, ranks: &mut Vec<i32>) {
        // Every step's boundary is newer than every saved tag. Compact the live
        // tags together across all engines, preserving both equality and order.
        let current = self.current as usize;
        ranks.clear();
        ranks.resize(current + 1, -1);
        for tag in self.tags_mut() {
            ranks[*tag as usize] = 0;
        }
        ranks[current] = 0;
        for (rank, tag) in ranks.iter_mut().filter(|tag| **tag == 0).enumerate() {
            *tag = rank as i32;
        }
        for tag in self.tags_mut() {
            *tag = ranks[*tag as usize];
        }
        self.current = ranks[current];
    }

    fn finish(&self, walkers: &mut ByEngine<Walker<'_>>) -> ByEngine<Option<Slots>> {
        let eof = assertions(self.prev, Context::Edge);
        std::array::from_fn(|i| self.sides[i].step(&mut walkers[i], eof, None, self.current).best)
    }
}

pub struct PikeCase {
    pub input: String,
    pub modeled: ByEngine<Spans>,
}

#[derive(Default)]
pub struct PikeSearch {
    pub checked: usize,
    pub pruned: usize,
    pub budget_exhausted: bool,
}

pub const PIKE_STATE_LIMIT: usize = 250_000;

struct PikeNode {
    state: Rc<PikeState>,
    parent: Option<(usize, usize)>,
}

fn concrete_case(nodes: &[PikeNode], mut id: usize, alphabet: &[Symbol], walkers: &mut ByEngine<Walker<'_>>) -> PikeCase {
    let mut path = Vec::new();
    while let Some((parent, letter)) = nodes[id].parent {
        path.push(letter);
        id = parent;
    }
    let mut state = PikeState::default();
    let mut input = String::new();
    for letter in path.into_iter().rev() {
        let symbol = alphabet[letter];
        input.push(symbol.ch);
        state = state.advance(walkers, letter, symbol, input.len().try_into().expect("witness offset fits i32"));
    }
    PikeCase { input, modeled: state.finish(walkers).map(|slots| slots.into_iter().collect()) }
}

pub fn capture_equivalence<E>(
    programs: &ByEngine<Program>, alphabet: &[Symbol], state_limit: usize, mut verify: impl FnMut(PikeCase) -> Result<(), E>,
) -> Result<PikeSearch, E> {
    assert!(state_limit > 0);
    let mut walkers = programs.each_ref().map(Walker::new);
    let start = Rc::new(PikeState::default());
    let mut seen = HashSet::from([Rc::clone(&start)]);
    let mut nodes = vec![PikeNode { state: start, parent: None }];
    let mut stats = PikeSearch::default();
    let mut representative = None;
    let mut ranks = Vec::new();
    let mut id = 0;
    // Each side has finitely many ordered PCs, capture slots and one saved match.
    // Reusing a canonical state is therefore valid regardless of the prefix length.
    while id < nodes.len() {
        let state = Rc::clone(&nodes[id].state);
        stats.checked += 1;
        let output = state.finish(&mut walkers);
        if !agree(&output) {
            verify(concrete_case(&nodes, id, alphabet, &mut walkers))?;
            return Ok(stats);
        }
        if representative.is_none() && output[0].is_some() {
            representative = Some(id);
        }
        if state.sides.iter().all(|side| side.best.is_some() && side.threads.is_empty()) {
            id += 1;
            continue;
        }
        for (letter, symbol) in alphabet.iter().copied().enumerate() {
            let mut next = state.advance(&mut walkers, letter, symbol, state.current + 1);
            next.canonicalize(&mut ranks);
            if seen.contains(&next) {
                stats.pruned += 1;
                continue;
            }
            if nodes.len() == state_limit {
                stats.budget_exhausted = true;
                return Ok(stats);
            }
            let next = Rc::new(next);
            seen.insert(Rc::clone(&next));
            nodes.push(PikeNode { state: next, parent: Some((id, letter)) });
        }
        id += 1;
    }
    verify(concrete_case(&nodes, representative.unwrap_or(0), alphabet, &mut walkers))?;
    Ok(stats)
}
