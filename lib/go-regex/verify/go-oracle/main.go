package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"maps"
	"os"
	"regexp"
	"regexp/syntax"
	"runtime"
	"slices"
	"time"
	"unicode"
)

type Request struct {
	Op      string   `json:"op"`
	Pattern string   `json:"pattern,omitempty"`
	Inputs  []string `json:"inputs,omitempty"`
	Repl    string   `json:"repl,omitempty"`
	Iters   int      `json:"iters,omitempty"`
}

type CharClassResp struct {
	Ok     bool       `json:"ok"`
	Err    string     `json:"err,omitempty"`
	Ranges [][2]int32 `json:"ranges,omitempty"`
}

type EvalMatch struct {
	IsMatch  bool    `json:"is_match"`
	FindAll  [][]int `json:"find_all"`
	Matches  [][]int `json:"matches"`
	Replaced string  `json:"replaced"`
}

type EvalResp struct {
	Ok          bool        `json:"ok"`
	Err         string      `json:"err,omitempty"`
	NumSubexp   int         `json:"num_subexp,omitempty"`
	SubexpNames []string    `json:"subexp_names,omitempty"`
	Results     []EvalMatch `json:"results,omitempty"`
}

type UnicodeAssignedResp struct {
	Assigned [][2]int32 `json:"assigned"`
}

type UnicodeProperty struct {
	Name    string `json:"name"`
	Samples []rune `json:"samples"`
}

type UnicodeTablesResp struct {
	GoVersion       string            `json:"go_version"`
	UnicodeVersion  string            `json:"unicode_version"`
	Categories      []UnicodeProperty `json:"categories"`
	Scripts         []UnicodeProperty `json:"scripts"`
	CategoryAliases []UnicodeProperty `json:"category_aliases"`
	FoldOrbits      [][]rune          `json:"fold_orbits"`
}

type BenchResp struct {
	Ok             bool    `json:"ok"`
	Err            string  `json:"err,omitempty"`
	CompileNsPerOp float64 `json:"compile_ns_per_op"`
	CompileAllocB  uint64  `json:"compile_alloc_bytes"`
	CompileLiveB   int64   `json:"compile_live_bytes"`
	MatchNsPerOp   float64 `json:"match_ns_per_op"`
	MatchAllocB    uint64  `json:"match_alloc_bytes"`
	ReplaceNsPerOp float64 `json:"replace_ns_per_op"`
	ReplaceAllocB  uint64  `json:"replace_alloc_bytes"`
	MatchCount     int     `json:"match_count"`
}

func handleCharClass(pat string) CharClassResp {
	re, err := syntax.Parse(pat, syntax.Perl)
	if err != nil {
		return CharClassResp{Ok: false, Err: err.Error()}
	}
	re = re.Simplify()
	// Collect rune ranges from single-rune / char-class / any-char expressions.
	// If it's a literal or char class, extract directly; otherwise fallback to matching every scalar.
	var ranges [][2]int32
	switch re.Op {
	case syntax.OpNoMatch:
		// empty
	case syntax.OpAnyCharNotNL:
		ranges = [][2]int32{{0, '\n' - 1}, {'\n' + 1, unicode.MaxRune}}
	case syntax.OpAnyChar:
		ranges = [][2]int32{{0, unicode.MaxRune}}
	case syntax.OpCharClass:
		for i := 0; i < len(re.Rune); i += 2 {
			ranges = append(ranges, [2]int32{re.Rune[i], re.Rune[i+1]})
		}
	case syntax.OpLiteral:
		if len(re.Rune) == 1 {
			r := re.Rune[0]
			if re.Flags&syntax.FoldCase != 0 {
				// Collect full SimpleFold cycle
				cur := r
				for {
					ranges = append(ranges, [2]int32{cur, cur})
					cur = unicode.SimpleFold(cur)
					if cur == r {
						break
					}
				}
			} else {
				ranges = [][2]int32{{r, r}}
			}
		} else {
			return evalCharClassByMatch(pat)
		}
	default:
		return evalCharClassByMatch(pat)
	}
	return CharClassResp{Ok: true, Ranges: ranges}
}

func evalCharClassByMatch(pat string) CharClassResp {
	compiled, err := regexp.Compile("^(?:" + pat + ")$")
	if err != nil {
		return CharClassResp{Ok: false, Err: err.Error()}
	}
	var ranges [][2]int32
	inRange := false
	var start int32
	var buf [4]byte
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			if inRange {
				ranges = append(ranges, [2]int32{start, r - 1})
				inRange = false
			}
			continue
		}
		n := encodeRune(buf[:], r)
		m := compiled.Match(buf[:n])
		if m && !inRange {
			start = r
			inRange = true
		} else if !m && inRange {
			ranges = append(ranges, [2]int32{start, r - 1})
			inRange = false
		}
	}
	if inRange {
		ranges = append(ranges, [2]int32{start, unicode.MaxRune})
	}
	return CharClassResp{Ok: true, Ranges: ranges}
}

func encodeRune(p []byte, r rune) int {
	// utf8.EncodeRune inline for speed
	i := uint32(r)
	switch {
	case i <= 0x7F:
		p[0] = byte(r)
		return 1
	case i <= 0x7FF:
		p[0] = 0xC0 | byte(r>>6)
		p[1] = 0x80 | byte(r)&0x3F
		return 2
	case i <= 0xFFFF:
		p[0] = 0xE0 | byte(r>>12)
		p[1] = 0x80 | byte(r>>6)&0x3F
		p[2] = 0x80 | byte(r)&0x3F
		return 3
	default:
		p[0] = 0xF0 | byte(r>>18)
		p[1] = 0x80 | byte(r>>12)&0x3F
		p[2] = 0x80 | byte(r>>6)&0x3F
		p[3] = 0x80 | byte(r)&0x3F
		return 4
	}
}

func handleEval(pat string, inputs []string, repl string) EvalResp {
	re, err := regexp.Compile(pat)
	if err != nil {
		return EvalResp{Ok: false, Err: err.Error()}
	}
	res := make([]EvalMatch, len(inputs))
	for i, inp := range inputs {
		m := re.FindAllStringSubmatchIndex(inp, -1)
		if m == nil {
			m = [][]int{}
		}
		spans := re.FindAllStringIndex(inp, -1)
		if spans == nil {
			spans = [][]int{}
		}
		res[i] = EvalMatch{
			IsMatch: re.MatchString(inp), FindAll: spans, Matches: m, Replaced: re.ReplaceAllString(inp, repl),
		}
	}
	return EvalResp{
		Ok:          true,
		NumSubexp:   re.NumSubexp(),
		SubexpNames: re.SubexpNames(),
		Results:     res,
	}
}

func handleUnicodeAssigned() UnicodeAssignedResp {
	// Return all code points in Go's unicode.Assigned (= not Cn and not Cs)
	var ranges [][2]int32
	inRange := false
	var start int32
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			if inRange {
				ranges = append(ranges, [2]int32{start, r - 1})
				inRange = false
			}
			continue
		}
		assigned := unicode.IsOneOf([]*unicode.RangeTable{
			unicode.L, unicode.M, unicode.N, unicode.P, unicode.S, unicode.Z, unicode.Cc, unicode.Cf, unicode.Co,
		}, r)
		if assigned && !inRange {
			start = r
			inRange = true
		} else if !assigned && inRange {
			ranges = append(ranges, [2]int32{start, r - 1})
			inRange = false
		}
	}
	if inRange {
		ranges = append(ranges, [2]int32{start, unicode.MaxRune})
	}
	return UnicodeAssignedResp{Assigned: ranges}
}

// unicodePropertySamples bounds how many ranges per table contribute their endpoints to a property's samples.
const unicodePropertySamples = 8

// unicodeProperty names a property and samples members of its tables: the endpoints of up to
// unicodePropertySamples evenly spaced ranges, always including the first and the last range.
func unicodeProperty(name string, tables ...*unicode.RangeTable) UnicodeProperty {
	prop := UnicodeProperty{Name: name, Samples: []rune{}}
	for _, table := range tables {
		if table == nil {
			continue
		}
		var ranges [][2]rune
		for _, r := range table.R16 {
			ranges = append(ranges, [2]rune{rune(r.Lo), rune(r.Hi)})
		}
		for _, r := range table.R32 {
			ranges = append(ranges, [2]rune{rune(r.Lo), rune(r.Hi)})
		}
		n := len(ranges)
		picks := min(n, unicodePropertySamples)
		for i := range picks {
			idx := 0
			if picks > 1 {
				idx = i * (n - 1) / (picks - 1)
			}
			prop.Samples = append(prop.Samples, ranges[idx][0], ranges[idx][1])
		}
	}
	return prop
}

func unicodeProperties(tables, folds map[string]*unicode.RangeTable) []UnicodeProperty {
	props := make([]UnicodeProperty, 0, len(tables))
	for _, name := range slices.Sorted(maps.Keys(tables)) {
		props = append(props, unicodeProperty(name, tables[name], folds[name]))
	}
	return props
}

func handleUnicodeTables() UnicodeTablesResp {
	resp := UnicodeTablesResp{
		GoVersion:       runtime.Version(),
		UnicodeVersion:  unicode.Version,
		Categories:      unicodeProperties(unicode.Categories, unicode.FoldCategory),
		Scripts:         unicodeProperties(unicode.Scripts, unicode.FoldScript),
		CategoryAliases: categoryAliases(),
	}
	for r := rune(0); r <= unicode.MaxRune; r++ {
		next := unicode.SimpleFold(r)
		if next <= r {
			continue
		}
		orbit := []rune{r}
		for next > r {
			orbit = append(orbit, next)
			next = unicode.SimpleFold(next)
		}
		if next == r {
			resp.FoldOrbits = append(resp.FoldOrbits, orbit)
		}
	}
	return resp
}

var sinkBool bool
var sinkStr string
var sinkRe []*regexp.Regexp

func handleBench(pat string, inputs []string, repl string, iters int) BenchResp {
	if iters <= 0 {
		iters = 1000
	}
	// Warmup compile
	re, err := regexp.Compile(pat)
	if err != nil {
		return BenchResp{Ok: false, Err: err.Error()}
	}

	// Measure compile time & allocs (20 iters to keep fast)
	compileIters := 50
	runtime.GC()
	var m0, m1 runtime.MemStats
	runtime.ReadMemStats(&m0)
	t0 := time.Now()
	sinkRe = make([]*regexp.Regexp, compileIters)
	for i := 0; i < compileIters; i++ {
		r, _ := regexp.Compile(pat)
		sinkRe[i] = r
	}
	compileDur := time.Since(t0)
	runtime.ReadMemStats(&m1)
	compileAlloc := (m1.TotalAlloc - m0.TotalAlloc) / uint64(compileIters)

	// Measure live heap of compiled Regex
	runtime.GC()
	var mLive0, mLive1 runtime.MemStats
	runtime.ReadMemStats(&mLive0)
	sinkRe = nil
	runtime.GC()
	runtime.ReadMemStats(&mLive1)
	livePerRe := int64(mLive0.HeapAlloc-mLive1.HeapAlloc) / int64(compileIters)
	if livePerRe < 0 {
		livePerRe = 0
	}

	// Warmup match & replace
	for _, inp := range inputs {
		sinkBool = re.MatchString(inp)
		sinkStr = re.ReplaceAllString(inp, repl)
	}

	// Measure match
	runtime.GC()
	runtime.ReadMemStats(&m0)
	t0 = time.Now()
	matchCount := 0
	for i := 0; i < iters; i++ {
		for _, inp := range inputs {
			if re.MatchString(inp) {
				matchCount++
			}
		}
	}
	matchDur := time.Since(t0)
	runtime.ReadMemStats(&m1)
	totalOps := uint64(iters * len(inputs))
	matchAlloc := (m1.TotalAlloc - m0.TotalAlloc) / totalOps

	// Measure replace_all
	runtime.GC()
	runtime.ReadMemStats(&m0)
	t0 = time.Now()
	for i := 0; i < iters; i++ {
		for _, inp := range inputs {
			sinkStr = re.ReplaceAllString(inp, repl)
		}
	}
	replDur := time.Since(t0)
	runtime.ReadMemStats(&m1)
	replAlloc := (m1.TotalAlloc - m0.TotalAlloc) / totalOps

	return BenchResp{
		Ok:             true,
		CompileNsPerOp: float64(compileDur.Nanoseconds()) / float64(compileIters),
		CompileAllocB:  compileAlloc,
		CompileLiveB:   livePerRe,
		MatchNsPerOp:   float64(matchDur.Nanoseconds()) / float64(totalOps),
		MatchAllocB:    matchAlloc,
		ReplaceNsPerOp: float64(replDur.Nanoseconds()) / float64(totalOps),
		ReplaceAllocB:  replAlloc,
		MatchCount:     matchCount / iters,
	}
}

func main() {
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 1024*1024), 64*1024*1024)
	enc := json.NewEncoder(os.Stdout)
	for scanner.Scan() {
		var req Request
		if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
			fmt.Fprintf(os.Stderr, "bad json: %v\n", err)
			os.Exit(1)
		}
		switch req.Op {
		case "char_class":
			_ = enc.Encode(handleCharClass(req.Pattern))
		case "eval":
			_ = enc.Encode(handleEval(req.Pattern, req.Inputs, req.Repl))
		case "unicode":
			_ = enc.Encode(struct {
				Go      string `json:"go"`
				Unicode string `json:"unicode"`
			}{runtime.Version(), unicode.Version})
		case "unicode_assigned":
			_ = enc.Encode(handleUnicodeAssigned())
		case "unicode_tables":
			_ = enc.Encode(handleUnicodeTables())
		case "bench":
			_ = enc.Encode(handleBench(req.Pattern, req.Inputs, req.Repl, req.Iters))
		default:
			fmt.Fprintf(os.Stderr, "unknown op: %s\n", req.Op)
			os.Exit(1)
		}
	}
}
