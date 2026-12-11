// Generate Rust Unicode tables from the Go standard library.
// From lib/go-regex: GOWORK=off GOTOOLCHAIN="go${GO_REGEX_GO_VERSION:-1.26.11}" go run tools/gen_unicode_tables.go > src/unicode_tables.rs
// Pass --check instead of redirecting stdout to compare with the checked-in table.
package main

import (
	"bufio"
	"fmt"
	"io"
	"log"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"unicode"
)

type runeRange struct{ lo, hi rune }
type span struct{ start, end int }
type property struct{ base, fold span }

type pool struct {
	ranges  []runeRange
	byTable map[*unicode.RangeTable]span
}

func appendRange(out []runeRange, lo, hi rune) []runeRange {
	if n := len(out); n != 0 && out[n-1].hi+1 == lo {
		out[n-1].hi = hi
		return out
	}
	return append(out, runeRange{lo, hi})
}

func (p *pool) add(ranges []runeRange) span {
	start := len(p.ranges)
	p.ranges = append(p.ranges, ranges...)
	return span{start, len(p.ranges)}
}

func (p *pool) table(t *unicode.RangeTable) span {
	if t == nil {
		return span{}
	}
	if s, ok := p.byTable[t]; ok {
		return s
	}
	var ranges []runeRange
	add := func(lo, hi, stride rune) {
		if stride == 1 {
			ranges = appendRange(ranges, lo, hi)
			return
		}
		for r := lo; r <= hi; r += stride {
			ranges = appendRange(ranges, r, r)
		}
	}
	for _, r := range t.R16 {
		add(rune(r.Lo), rune(r.Hi), rune(r.Stride))
	}
	for _, r := range t.R32 {
		add(rune(r.Lo), rune(r.Hi), rune(r.Stride))
	}
	s := p.add(ranges)
	p.byTable[t] = s
	return s
}

func (p *pool) properties() map[string]property {
	tables := make(map[string]property)
	add := func(key string, table, fold *unicode.RangeTable) {
		tables[key] = property{p.table(table), p.table(fold)}
	}
	// Store canonical keys once. Insert in reverse Go regexp/syntax lookup order
	// so a key shared by multiple maps keeps the highest-priority definition.
	for _, alias := range slices.Sorted(maps.Keys(unicode.CategoryAliases)) {
		name := unicode.CategoryAliases[alias]
		add(canonicalName(alias), unicode.Categories[name], unicode.FoldCategory[name])
	}
	for _, name := range slices.Sorted(maps.Keys(unicode.Scripts)) {
		if name == canonicalName(name) {
			add(name, unicode.Scripts[name], unicode.FoldScript[name])
		}
	}
	for _, name := range slices.Sorted(maps.Keys(unicode.Categories)) {
		if name == canonicalName(name) || name == "LC" {
			add(canonicalName(name), unicode.Categories[name], unicode.FoldCategory[name])
		} else {
			log.Fatalf("unexpected noncanonical category %q", name)
		}
	}

	any := p.add([]runeRange{{0, unicode.MaxRune}})
	tables["Any"] = property{any, any}
	tables["Ascii"] = property{
		p.add([]runeRange{{0, 0x7f}}),
		p.add([]runeRange{{0, 0x7f}, {0x017f, 0x017f}, {0x212a, 0x212a}}),
	}
	// Go's Assigned negates Cn both with and without case folding.
	unassigned := p.table(unicode.Cn)
	var assigned []runeRange
	var next rune
	for _, r := range p.ranges[unassigned.start:unassigned.end] {
		if next < r.lo {
			assigned = append(assigned, runeRange{next, r.lo - 1})
		}
		next = r.hi + 1
	}
	if next <= unicode.MaxRune {
		assigned = append(assigned, runeRange{next, unicode.MaxRune})
	}
	s := p.add(assigned)
	tables["Assigned"] = property{s, s}
	return tables
}

func canonicalName(name string) string {
	var out []byte
	for i := range len(name) {
		c := name[i]
		switch {
		case c == '_' || c == '-' || c == ' ':
			continue
		case len(out) == 0 && 'a' <= c && c <= 'z':
			c -= 'a' - 'A'
		case len(out) != 0 && 'A' <= c && c <= 'Z':
			c += 'a' - 'A'
		}
		out = append(out, c)
	}
	return string(out)
}

func main() {
	version := os.Getenv("GO_REGEX_GO_VERSION")
	if version == "" {
		version = "1.26.11"
	}
	if runtime.Version() != "go"+version {
		log.Fatalf("need go%s, got %s; run with GOWORK=off GOTOOLCHAIN=go%s", version, runtime.Version(), version)
	}
	if version == "1.26.11" && unicode.Version != "15.0.0" {
		log.Fatalf("need Unicode 15.0.0, got %s", unicode.Version)
	}
	if err := run(os.Args[1:]); err != nil {
		log.Fatal(err)
	}
}

func run(args []string) error {
	if len(args) != 0 && (len(args) != 1 || args[0] != "--check") {
		return fmt.Errorf("usage: go run tools/gen_unicode_tables.go [--check]")
	}
	if len(args) == 0 {
		return generate(os.Stdout)
	}
	_, source, _, _ := runtime.Caller(0)
	want := filepath.Join(filepath.Dir(source), "..", "src", "unicode_tables.rs")
	tmp, err := os.CreateTemp("", "go-regex-unicode-*.rs")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	writeErr := generate(tmp)
	closeErr := tmp.Close()
	if writeErr != nil {
		return writeErr
	}
	if closeErr != nil {
		return closeErr
	}
	cmd := exec.Command("cmp", want, tmp.Name())
	cmd.Stdout, cmd.Stderr = os.Stderr, os.Stderr
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("check %s: %w", want, err)
	}
	return nil
}

func generate(out io.Writer) error {
	p := pool{byTable: make(map[*unicode.RangeTable]span)}
	properties := p.properties()
	keys := slices.Sorted(maps.Keys(properties))
	var maxNameLen int
	for _, name := range keys {
		maxNameLen = max(maxNameLen, len(name))
	}
	var alnum, foldPairs []runeRange
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if unicode.IsLetter(r) || unicode.IsDigit(r) {
			alnum = appendRange(alnum, r, r)
		}
		// RuneFold packs the first three values and visits at most one more.
		a := unicode.SimpleFold(r)
		b := unicode.SimpleFold(a)
		c := unicode.SimpleFold(b)
		if a != r && b != r && c != r && unicode.SimpleFold(c) != r {
			log.Fatalf("simple-fold orbit exceeds four members at U+%04X", r)
		}
		if f := unicode.SimpleFold(r); f != r {
			foldPairs = append(foldPairs, runeRange{r, f})
		}
	}
	if len(p.ranges) > 1<<16-1 {
		log.Fatal("range pool does not fit Rust's u16 indices")
	}

	w := bufio.NewWriter(out)
	fmt.Fprintf(w, "// Generated by tools/gen_unicode_tables.go using %s, Unicode %s. DO NOT EDIT.\n", runtime.Version(), unicode.Version)
	fmt.Fprint(w, rustHelpers)
	fmt.Fprintf(w, "\nconst MAX_PROPERTY_NAME_LEN: usize = %d;\n", maxNameLen)
	fmt.Fprint(w, "\n#[rustfmt::skip]\nstatic PROPERTIES: &[PropertyIndex] = &[\n")
	for _, name := range keys {
		t := properties[name]
		fmt.Fprintf(w, "    (b%s, (%d, %d), (%d, %d)),\n", strconv.Quote(name), t.base.start, t.base.end, t.fold.start, t.fold.end)
	}
	fmt.Fprintln(w, "];")
	writePairs(w, "RANGES", p.ranges)
	writePairs(w, "LETTER_OR_DIGIT", alnum)
	writePairs(w, "SIMPLE_FOLD", foldPairs)
	fmt.Fprint(w, "\n#[rustfmt::skip]\nstatic ASCII_FOLD: [u16; 128] = [\n")
	for r := rune(0); r < 128; r++ {
		if r%12 == 0 {
			fmt.Fprint(w, "    ")
		}
		fmt.Fprintf(w, "0x%04X,", unicode.SimpleFold(r))
		if r%12 == 11 || r == 127 {
			fmt.Fprintln(w)
		} else {
			fmt.Fprint(w, " ")
		}
	}
	fmt.Fprintln(w, "];")
	return w.Flush()
}

func writePairs(w *bufio.Writer, name string, ranges []runeRange) {
	fmt.Fprintf(w, "\n#[rustfmt::skip]\nstatic %s: &[(u32, u32)] = &[\n", name)
	for i, r := range ranges {
		if i%5 == 0 {
			fmt.Fprint(w, "    ")
		}
		fmt.Fprintf(w, "(0x%X, 0x%X),", r.lo, r.hi)
		if i%5 == 4 || i+1 == len(ranges) {
			fmt.Fprintln(w)
		} else {
			fmt.Fprint(w, " ")
		}
	}
	fmt.Fprintln(w, "];")
}

const rustHelpers = `// Unicode data from the Go standard library. See ../NOTICE for the Go license.
//!
//! Unicode properties and simple case folding for Go-compatible regular expressions.

/// An inclusive range of Go rune values.
pub type RuneRange = (u32, u32);

/// A property table paired with its optional simple-case-fold table.
pub type PropertyTables = (&'static [RuneRange], Option<&'static [RuneRange]>);

type Span = (u16, u16);
type PropertyIndex = (&'static [u8], Span, Span);

#[inline]
fn ranges((start, end): Span) -> &'static [RuneRange] {
    &RANGES[usize::from(start)..usize::from(end)]
}

fn property(name: &[u8]) -> Option<&'static PropertyIndex> {
    let mut key = [0; MAX_PROPERTY_NAME_LEN];
    let key = &mut key[..];
    let mut len = 0;
    let mut i = 0;
    while i < name.len() {
        let b = name[i];
        i += 1;
        if !matches!(b, b'_' | b'-' | b' ') {
            if len == key.len() {
                return None;
            }
            key[len] = if len == 0 { b.to_ascii_uppercase() } else { b.to_ascii_lowercase() };
            len += 1;
        }
    }
    property_search(&key[..len], 0, PROPERTIES.len())
}

fn property_search(key: &[u8], lo: usize, hi: usize) -> Option<&'static PropertyIndex> {
    if lo >= hi {
        return None;
    }
    let mid = lo + (hi - lo) / 2;
    let entry = &PROPERTIES[mid];
    match compare_property_keys(key, entry.0) {
        -1 => property_search(key, lo, mid),
        0 => Some(entry),
        _ => property_search(key, mid + 1, hi),
    }
}

fn compare_property_keys(left: &[u8], right: &[u8]) -> i8 {
    let end = left.len().min(right.len());
    let mut i = 0;
    while i < end && left[i] == right[i] {
        i += 1;
    }
    if i < end {
        if left[i] < right[i] { -1 } else { 1 }
    } else if left.len() < right.len() {
        -1
    } else if left.len() > right.len() {
        1
    } else {
        0
    }
}

/// Resolves a Go regexp Unicode property to sorted inclusive ranges.
pub fn lookup_unicode_property(name: &[u8]) -> Option<&'static [RuneRange]> {
    match property(name) {
        Some(&(_, base, _)) => Some(ranges(base)),
        None => None,
    }
}

/// Resolves a property and its optional Go case-fold table. Union the tables before negating a class.
pub fn lookup_unicode_property_tables(name: &[u8]) -> Option<PropertyTables> {
    let &(_, base, fold) = property(name)?;
    Some((ranges(base), if fold.0 != fold.1 { Some(ranges(fold)) } else { None }))
}

/// Returns the next rune in a Go Unicode simple-case-fold cycle, or the input if there is no fold.
#[inline]
pub fn simple_fold(r: u32) -> u32 {
    if r < 128 {
        return u32::from(*core::ops::Index::index(&ASCII_FOLD, r as usize));
    }
    simple_fold_search(r, 0, SIMPLE_FOLD.len())
}

fn simple_fold_search(r: u32, lo: usize, hi: usize) -> u32 {
    if lo >= hi {
        r
    } else {
        let mid = lo + (hi - lo) / 2;
        let (from, to) = SIMPLE_FOLD[mid];
        if r == from {
            to
        } else if r < from {
            simple_fold_search(r, lo, mid)
        } else {
            simple_fold_search(r, mid + 1, hi)
        }
    }
}

/// Returns the least rune in the input's Go Unicode simple-case-fold cycle.
pub fn min_fold_rune(r: u32) -> u32 {
    let mut min = r;
    let mut next = simple_fold(r);
    while next != r {
        min = min.min(next);
        next = simple_fold(next);
    }
    min
}

/// Appends the range and any simple-fold equivalents outside it. The added ranges may be unsorted or overlap.
pub fn fold_range(out: &mut Vec<RuneRange>, lo: u32, hi: u32) {
    out.push((lo, hi));
    if lo <= SIMPLE_FOLD[0].0 && hi >= SIMPLE_FOLD[SIMPLE_FOLD.len() - 1].0 {
        return;
    }
    let mut i = fold_range_start(lo, 0, SIMPLE_FOLD.len());
    while i < SIMPLE_FOLD.len() {
        let (from, to) = SIMPLE_FOLD[i];
        if from > hi {
            break;
        }
        let mut next = to;
        while next != from {
            if next < lo || next > hi {
                out.push((next, next));
            }
            next = simple_fold(next);
        }
        i += 1;
    }
}

fn fold_range_start(r: u32, lo: usize, hi: usize) -> usize {
    if lo >= hi {
        return lo;
    }
    let mid = lo + (hi - lo) / 2;
    if SIMPLE_FOLD[mid].0 < r {
        fold_range_start(r, mid + 1, hi)
    } else {
        fold_range_start(r, lo, mid)
    }
}

/// Returns whether the rune is a Go Unicode letter (L) or decimal digit (Nd).
#[inline]
pub fn is_unicode_letter_or_digit(rune: u32) -> bool {
    if rune < 128 {
        return (65 <= rune && rune <= 90) || (97 <= rune && rune <= 122) || (48 <= rune && rune <= 57);
    }
    letter_or_digit_search(rune, 0, LETTER_OR_DIGIT.len())
}

fn letter_or_digit_search(rune: u32, lo: usize, hi: usize) -> bool {
    if lo >= hi {
        false
    } else {
        let mid = lo + (hi - lo) / 2;
        let (first, last) = LETTER_OR_DIGIT[mid];
        if rune < first {
            letter_or_digit_search(rune, lo, mid)
        } else if rune > last {
            letter_or_digit_search(rune, mid + 1, hi)
        } else {
            true
        }
    }
}
`
