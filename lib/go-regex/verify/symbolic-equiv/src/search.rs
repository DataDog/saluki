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
struct Anchored {
    threads: Vec<Thread>,
    best: Option<Slots>,
}

impl Anchored {
    fn new(program: &Program, offset: i32) -> Self {
        let mut slots = vec![-1; program.slots];
        slots[0] = offset;
        Self {
            threads: vec![Thread {
                pc: program.start,
                slots,
            }],
            best: None,
        }
    }

    fn step(&self, walker: &mut Walker<'_>, mask: u32, symbol: Option<usize>, offset: i32) -> Self {
        let (threads, found) = walker.step(self.threads.iter().cloned(), mask, symbol, offset);
        Self {
            threads,
            best: found.or_else(|| self.best.clone()),
        }
    }
}

#[derive(Default, Eq, Hash, PartialEq)]
struct PikeState {
    prev: Context,
    offsets: Vec<i32>,
    // Keep an anchored VM for each possible earlier restart of FindAll.
    sides: ByEngine<Vec<Anchored>>,
}

impl PikeState {
    fn offset(&self) -> i32 {
        *self.offsets.last().unwrap()
    }

    fn side(&self, i: usize, walker: &mut Walker<'_>, next: Context, symbol: Option<usize>) -> Vec<Anchored> {
        let mask = assertions(self.prev, next);
        let start = Anchored::new(walker.program, self.offset());
        self.sides[i]
            .iter()
            .chain([&start])
            .map(|m| m.step(walker, mask, symbol, self.offset()))
            .collect()
    }

    fn append(&self, walker: &mut ByEngine<Walker<'_>>, letter: usize, symbol: Symbol) -> Self {
        let mut offsets = self.offsets.clone();
        offsets.push(self.offset() + symbol.ch.len_utf8() as i32);
        Self {
            prev: symbol.context,
            offsets,
            sides: std::array::from_fn(|i| self.side(i, &mut walker[i], symbol.context, Some(letter))),
        }
    }

    fn finish(&self, walker: &mut ByEngine<Walker<'_>>) -> ByEngine<Spans> {
        std::array::from_fn(|i| {
            let matches = self.side(i, &mut walker[i], Context::Edge, None);
            let mut results = Vec::new();
            let mut resume = 0;
            let mut previous_end = -1;
            for (offset, matched) in self.offsets.iter().copied().zip(matches) {
                if offset < resume {
                    continue;
                }
                if let Some(slots) = matched.best {
                    let [start, end] = [slots[0], slots[1]];
                    if start != end || end != previous_end {
                        previous_end = end;
                        results.push(slots);
                    }
                    // Empty matches restart at the next scalar even when suppressed.
                    resume = if start == end { end + 1 } else { end };
                }
            }
            results
        })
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
}

pub fn bounded_pike<E>(
    programs: &ByEngine<Program>, alphabet: &[Symbol], k: usize, mut verify: impl FnMut(Vec<PikeCase>) -> Result<(), E>,
) -> Result<PikeSearch, E> {
    let mut walker = programs.each_ref().map(Walker::new);
    let start = PikeState {
        offsets: vec![0],
        ..PikeState::default()
    };
    let mut frontier = vec![(Rc::new(start), String::new())];
    let mut stats = PikeSearch::default();
    let mut batch = Vec::new();
    for depth in 0..=k {
        let mut next = Vec::new();
        let mut unique = HashSet::new();
        for (state, mut input) in frontier {
            if depth < k {
                for (letter, &symbol) in alphabet.iter().enumerate() {
                    let dest = Rc::new(state.append(&mut walker, letter, symbol));
                    if unique.insert(dest.clone()) {
                        input.push(symbol.ch);
                        next.push((dest, input.clone()));
                        input.pop();
                    } else {
                        stats.pruned += 1;
                    }
                }
            }
            let modeled = state.finish(&mut walker);
            stats.checked += 1;
            batch.push(PikeCase { input, modeled });
            if batch.len() == 256 {
                verify(std::mem::take(&mut batch))?;
            }
        }
        frontier = next;
    }
    if !batch.is_empty() {
        verify(batch)?;
    }
    Ok(stats)
}
