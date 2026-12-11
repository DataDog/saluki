# go-regex architecture

This page explains how `lib/go-regex` compiles and runs a Go 1.26.11 Perl-mode regular expression. It names the code
that does each step. Paths are relative to `lib/go-regex/`.

## Pipeline

```
 pattern: &str
     │
     ▼
 RegexBuilder::build (src/lib.rs)
     │
     ├── syntax::simple_literal ── literal only? ──► compile::literal ─────────────────────┐
     │                                                (Prog with complete prefix, 0 insts)  │
     ▼                                                                                      │
 syntax::parse_perl          iterative Go Perl-mode parser, arena AST, Limits + Go limits   │
     │                       capture names recorded in pre-order → subexp_names             │
     ▼                                                                                      │
 syntax::simplify            counted repeats lowered; x{0} → EmptyMatch (captures kept)     │
     │                                                                                      │
     ▼                                                                                      │
 compile::compile            16-byte Inst + flat rune pool, charged against compiled_bytes  │
     │   ├─ compact_classes  dedupe/relocate class ranges into one pool                     │
     │   ├─ prefix           literal prefix, leading assertions (cond), prefix_end          │
     │   └─ compile_one_pass dispatch/transition tables when the program is one-pass        │
     ▼                                                                                      │
 Prog { insts, runes, start, slots, prefix, one_pass, prefix_end, min_input_len, linear, cond }
     │                                                                                      │
     ▼  Arc<SharedRegex { prog, subexp_names }>  ◄──────────────────────────────────────────┘
 Regex::{is_match, find, find_iter, captures, captures_iter, replace_all, ...}
     │
     ▼
 exec ── tier selection ──► literal/prefix scan │ prefilter/lazy DFA │ straight-line/OnePass │ BitState │ PikeVM
```

## Parser (`src/syntax.rs`)

The crate has no separate lexer. `Parser` scans the pattern bytes once and builds the AST directly, following Go's
`regexp/syntax/parse.go` (`parse`, `push`, `maybeConcat`, `collapse`, `factor`, `parsePerlFlags`).

- **Iterative.** Group nesting uses an explicit `parents: Vec<Frame>` stack, not recursion. `simplify` also walks the
  tree with an explicit stack, one frame per ancestor. Deep patterns do not overflow the thread stack.
- **Arena AST.** `Regexp` stores `nodes: Vec<Node>`, a `child_pool: Vec<NodeId>`, and a `rune_pool: Vec<u32>`.
  `Op::Literal`, `Op::CharClass`, `Op::Concat`, and `Op::Alternate` refer to these pools through a `PoolSpan`.
  `NodeId` is a `u32`.
- **Go limits.** `check_cost` enforces Go's static size estimate (`MAX_SIZE`) and height (`MAX_HEIGHT = 1000`). A
  repeat count above `MAX_REPEAT = 1000` or a nested repeat product above 1,000 is invalid syntax. `charge_runes`
  enforces `MAX_RUNES`.
- **`Limits` budgets.** `input_bytes` is checked first. `emit` charges `emitted_bytes` for prepared and normalized
  text. `charge_ast` charges `ast_nodes`. `check_wrapper_height` checks `nesting`.
- **Classes.** Classes are sorted, coalesced `(u32, u32)` ranges. `\d`, `\s`, `\w` and the POSIX classes use fixed
  ASCII tables (`DIGIT`, `SPACE`, `WORD`, `posix`). `\p{..}` resolves through `unicode_tables`.
- **Literal fast path.** `simple_literal` detects a pattern with no special syntax characters (plus one optional trailing escaped
  ASCII punctuation byte). `compile::literal` then builds a `Prog` with no instructions and a complete prefix. It
  applies the same budget checks as the instruction sequence it replaces. If a limit may fail, the full parser runs
  so that the error has the same span.

### Exact-zero repeats and `{0}` capture preservation

Go counts capture groups in the original AST before simplification, and `Simplify` then removes `x{0}`. So `(a)(b){0}(c)` has
`NumSubexp() == 3`, and group 2 never participates. The crate reproduces this:

1. The parser appends every group name to `names` in pre-order when it opens the group. This list becomes
   `subexp_names`, and `compile::compile` sizes the slot array from it (`subexp_names.len().max(1) * 2`).
2. `simplify` does not descend into `Op::Repeat { max: Some(0), .. }`. `lower_repeat` replaces the node with
   `Op::EmptyMatch`.
3. The compiler emits no `Capture` instruction for the removed body, so the slots for those groups stay `UNMATCHED`.

`tests/dialect.rs::supports_advanced_go_dialect_constructs` and the `(a)(b){0}(c)` replacement cases in
`tests/go_regexp.rs` exercise the native behavior. The Lean theorem `zero_count_rewrite_sound` proves preservation
for the model's different implementation of the rewrite; see [source departures](../lean/source-departures.md).

## Unicode tables (`src/unicode_tables.rs`)

`tools/gen_unicode_tables.go` generates this file from Go 1.26.11's Unicode 15.0.0 tables. Do not edit it by hand.
All tables are `static`, so they live in `.rodata`. There is no heap use and no lazy initialization for these tables.

| Table | Contents |
| --- | --- |
| `PROPERTIES` | Sorted `(name, Span, Span)` index: category, script, and alias names → base ranges and fold ranges |
| `RANGES` | Every property's inclusive `(u32, u32)` ranges, addressed by `u16` spans |
| `SIMPLE_FOLD` | `(from, to)` pairs of Go's `unicode.SimpleFold` cycles above ASCII |
| `ASCII_FOLD` | `[u16; 128]` fold table for ASCII |

`lookup_unicode_property_tables` normalizes the name (removes `_`, `-`, and spaces; folds ASCII case) and
binary-searches `PROPERTIES`. `simple_fold`, `min_fold_rune`, and `fold_range` implement case folding.
`is_unicode_letter_or_digit` serves the `$name` scanner in `replace.rs`. The Lean model uses a separate generated
table, `lean/GoRegexSpec/UnicodeData.lean`, from `lean/tools/unicode-data.go`. Both generators have a `--check`
mode. From the repository root, `make verify-go-regex-go-artifacts` checks both tables and the Go extraction
with the same toolchain.

## Program representation (`src/prog.rs`)

```
 Inst (#[repr(C)], 16 bytes; const _: () = assert!(size_of::<Inst>() == 16))
 ┌──────────┬──────────┬────────────┬────┬───────────┐
 │ out: u32 │ arg: u32 │ rune_start │ op │ inline[3] │
 │          │          │    : u32   │ u8 │  24 bits  │
 └──────────┴──────────┴────────────┴────┴───────────┘
   0          4          8            12   13..16
```

Go's `syntax.Inst` is 40 bytes on 64-bit targets, because it holds a `[]rune` slice header. Here, a class
instruction stores an offset (`rune_start`) and a 24-bit length (`inline`) into one shared `Prog::runes: Box<[u32]>`
pool. The pool holds flattened `lo, hi` pairs. `compact_classes` removes duplicate spans and relocates them.
The 16-byte size is a Rust layout assertion, not a whole-program memory comparison. Lean's
`Proofs/CostBounds.lean` bounds model counters, not native layout, allocation, or CPU time.

| `InstOp` | Fields used |
| --- | --- |
| `Fail`, `Match`, `Nop` | `out` |
| `Alt` | `out` = preferred branch, `arg` = other branch |
| `Capture` | `arg` = slot index |
| `EmptyWidth` | `arg` = `EmptyOp` mask (`BEGIN_LINE`, `END_LINE`, `BEGIN_TEXT`, `END_TEXT`, `WORD_BOUNDARY`, `NO_WORD_BOUNDARY`) |
| `Rune1` | `arg` = the rune |
| `RuneFold` | `arg` = rune, `rune_start` = its fold, `inline` = third fold plus the `LONG_FOLD` bit (bit 21) for longer orbits |
| `Rune` | `rune_start` + `inline` = span in the rune pool |
| `RuneAny`, `RuneAnyNotNL` | none |

PC 0 is always `Fail`. A link value of 0 therefore means "no target," and `Frag::FAIL` represents a fragment that
can never match.

`matches_class` uses three strategies: a linear scan for classes of at most four ranges, a check of the first two
ranges when the rune is below `ranges[3]` (large Unicode classes usually start with ASCII ranges), and a binary search
otherwise. `END_OF_INPUT = u32::MAX` is the rune value at the end of the haystack.

`Prog` also carries search metadata:

- `prefix: Prefix { literal, complete }`: the literal that every match starts with. If `complete` is set, the
  literal is the whole match.
- `prefix_end`: the first PC after the prefix.
- `cond`: the empty-width assertions before the prefix.
- `min_input_len`: the shortest possible match in bytes. A shorter haystack cannot match.
- `linear`: the program has no `Alt`.
- `one_pass: Option<OnePassProg>`: `Dispatch` and `Transition` tables. `OnePassProg::next` picks the only viable
  branch of an `Alt` from the next rune.

## Compiler (`src/compile.rs`)

The compiler is a Thompson construction over forward fragments with intrusive patch lists, like Go's
`regexp/syntax/compile.go`.

- `Frag { pc, head, tail, min_bytes }`. `head` and `tail` encode a list of open links as `pc << 1 | is_arg`.
  `patch` walks the list through the `out` or `arg` fields themselves, so it allocates nothing.
- `emit` pushes an `Inst` and charges `INST_BYTES` with `charge`. `cat`, `alt`, and `append` combine fragments.
  `Compiler::lower` maps each `Op`.
- `x*` with an empty-matching body compiles as `(x+)?`, which keeps the captures of the first empty iteration, as Go does.
  Stationary bodies (only `Nop`/`EmptyWidth`) collapse to `Nop`.
- A `BeginText` after a fragment that consumes at least one byte becomes `Frag::FAIL`.
- Literals with case folding become `RuneFold`. A one-rune class becomes `Rune1`. Classes equal to `ANY` or
  `ANY_NOT_NL` become `RuneAny` or `RuneAnyNotNL`. A class that contains only surrogates fails.
- `compile_one_pass` follows Go's `onepass.go`. It accepts only programs that start with a `BEGIN_TEXT` assertion and
  have fewer than 1,000 instructions. The tables must fit the remaining `compiled_bytes` budget; otherwise the program
  has no one-pass form.

The functions `emit`, `patch`, `append`, `charge`, `cat`, and `alt` are extracted to Lean by Charon and Aeneas (see
[methodology](methodology.md#layer-b-symmetric-mechanized-extraction)). Do not move or reformat them without
regenerating `lean/GoRegexSpec/Aeneas/GoRegex.lean`.

## Execution (`src/exec.rs`)

Search rejects haystacks shorter than `min_input_len`. Eligible searches can then use the literal prefilter and
lazy DFA before falling back to `legacy_search`. The fallback chooses the first applicable path below:

```
 complete literal prefix ───────────────► memchr / memmem scan only (no VM)
        │ no
 prefix then Match, ≤ 2 slots ──────────► report prefix match
        │ no
 linear or one_pass ────────────────────► run_linear at each prefix candidate
        │ no
 insts ≤ 500 and (len+1)·insts ≤ 256 Ki ─► Scratch::bitstate  (bounded backtracking)
        │ no
                                          Scratch::pike      (PikeVM)
```

- **Prefilter and lazy DFA (`search_admitted`, `search_dfa`).** The prefilter can reject a haystack, return a complete
  literal match, or guide the DFA. A forward DFA search can use reverse search to narrow a match's start before
  replaying captures. If the DFA cannot decide within its cache budget, the legacy paths still handle the search.
- **Prefix scan (`next_prefix`).** A one-byte literal uses `memchr`. A haystack longer than `SHORT_HAYSTACK` (64
  bytes) uses a `memmem::Finder` that `find_all` builds once per iteration. A short haystack probes the rarer end of
  the literal with `memchr`. The scan bounds the last start position by `min_input_len`.
- **Straight-line (`run_linear_at`).** It steps through a program without `Alt`. For a one-pass program, it resolves
  each `Alt` with `OnePassProg::next`. It costs one pass and needs no scratch.
- **BitState (`Scratch::bitstate`).** A depth-first backtracking runner with a visited bitmap of `(pc, pos)` pairs
  (`MAX_BITSTATE_BITS = 256 * 1024` bits). It is used only when `MAX_BITSTATE_INSTS = 500` and the bitmap bound hold.
  Alternatives are pushed as `Job`s. Capture writes push a `RESTORE`-tagged job, so backtracking restores the
  previous slot value.
- **PikeVM (`Scratch::pike`, `add`).** A breadth-first simulation with two `Queue`s of threads in priority order. Each
  thread carries its capture slots. `visit_pc` deduplicates PCs per position with a generation stamp, so the stamp
  array is not cleared between positions. A match stops lower-priority threads, which gives leftmost-first results.
- **Empty-width assertions.** `match_empty_width` checks the `EmptyOp` mask against the bytes before and after a
  position. Word boundaries use ASCII `is_word`, as in Go.

All tiers must return the same rows. This is a native engine invariant, not a whole-engine Lean theorem. Live
tests and differential checks exercise tier behavior; the MIR proof for the DFA covers its context classifier only.

### FindAll iteration

`FindAll::advance` follows Go's `regexp.allMatches`. `next_match_cursor` accepts a non-empty match and continues at
its end. After an empty match, it advances by one UTF-8 scalar (or by one past the end of input) and rejects an empty
match that ends where the previous match ended.

### Scratch and memory

Search state is in a thread-local `SCRATCH: RefCell<Scratch>`. It is `const`-initialized, so it has no lazy
initialization or heap use on the first call. `Scratch` holds the BitState bitmap (32 KiB), the job stack, the PikeVM
stamp array, two queues, and the initial capture row. Each is a `Buffer<T, N>`: an inline array of `N` items that
spills to a `Vec` only if a search needs more. A spilled buffer keeps its capacity for later searches on that
thread.

Results do not allocate in the common case either:

- `Captures` stores up to `INLINE_SLOT_COUNT = 32` slots (16 groups) inline in `CaptureSlots::Inline`.
- `replace_all` uses a stack slot array for up to 32 slots and the thread-local `REPLACEMENT_SLOTS` for more.

`Regex::memory_usage` returns the retained heap of the compiled program: instructions, rune pool, prefix, one-pass
tables, and group names. ADP components add it to their `MemoryBounds`. For example,
`lib/saluki-components/src/transforms/logs_processing_rules/mod.rs` reports it as `"compiled regex heap"`. Scratch is
per thread. Lazy DFA caches and their fallback path are separate from the PikeVM scratch accounting.

## Replacement (`src/replace.rs`)

`GoReplacement` implements Go's `Regexp.expand` and `extract`:

- `$$` emits `$`.
- `$name` and `${name}` take the longest run of Unicode letters (`L`), decimal digits (`Nd`), and `_`.
- A name that is all digits, without a leading zero, is a group index. So `$1x` is the group named `1x`, `$01` is
  the group named `01`, and `${1}x` is group 1 followed by `x`.
- A digit prefix of at least `MAX_GROUP_INDEX_PREFIX` (100,000,000) makes the reference a name.
- A malformed reference (`${}`, `${ 1}`, `${1`) emits a literal `$`.
- A missing or non-participating group expands to an empty string. A name refers to the first participating group
  with that name.

`replace_all` selects the cheapest loop:

| Condition | Path |
| --- | --- |
| Haystack shorter than `min_input_len`, or no match | `Cow::Borrowed(haystack)` |
| The program can match only the empty string at every position | `replace_empty`: the template between every scalar |
| Template has no `$` | `replace_matches::<true>`: literal copy |
| Program has only group 0 | `replace_matches::<false>` |
| Otherwise | `replace_captures` with inline or thread-local slots |

`initial_capacity` and `empty_capacity` size the output buffer once, so a replacement that shrinks the text does
not over-allocate. The feedback corpus has `perf` entries for this case.

## Resource limits

[`Limits`](../src/lib.rs) bounds compilation:

| Field | Default | Bounds |
| --- | --- | --- |
| `input_bytes` | No additional limit | Pattern length |
| `emitted_bytes` | No additional limit | Prepared and normalized pattern text |
| `ast_nodes` | No additional limit | Input nodes before merging literals and alternatives |
| `nesting` | 1,000 | Expression height (non-capturing groups add zero) |
| `compiled_bytes` | No additional limit | 16 bytes per instruction + rune pool + prefix; one-pass tables use the remainder |

Go's fixed limits apply too. See `lean/source-departures.md` for the parser-limit boundary, where error precedence is
not specified to match Go.

## API summary

| Go | go-regex |
| --- | --- |
| `regexp.Compile` | `Regex::new`, `RegexBuilder::new(p).limits(l).build()` |
| `MatchString` | `Regex::is_match` |
| `FindStringIndex` / `FindAllStringIndex` | `Regex::find` / `Regex::find_iter` |
| `FindStringSubmatchIndex` / `FindAllStringSubmatchIndex` | `Regex::captures` / `Regex::captures_iter` |
| `NumSubexp`, `SubexpNames`, `SubexpIndex` | `num_subexp`, `subexp_names`, `subexp_index` |
| `ReplaceAllString` | `Regex::replace_all`, `Regex::replace_all_with` |
| `ExpandString` | `GoReplacement::replace_append` |

```rust
use go_regex::{GoReplacement, Regex};

let re = Regex::new(r"(?i)(?P<user>[a-z]+)@(?P<host>[a-z.]+)")?;
for caps in re.captures_iter("Ann@x.io bob@y.dev") {
    let mut out = String::new();
    GoReplacement::new("${host}/$user").replace_append(&caps, &mut out);
    println!("{} -> {out}", caps.get_match().as_str());
}

// Empty matches advance by one scalar, as in Go.
let re = Regex::new("x*")?;
assert_eq!(re.replace_all("aé", "-"), "-a-é-");

// Startup validation for Datadog Agent `multi_line` rules.
go_regex::validate_multiline_pattern(r"\d{4}-\d{2}-\d{2}")?;
```
