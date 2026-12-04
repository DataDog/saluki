package main

import (
	"encoding/json"
	"os"
	"regexp"
	"runtime"
	"runtime/debug"
	"slices"
	"syscall"
)

const trials = 7

type fixture struct {
	Name, Pattern, Repl string
	Inputs              []string
	CompileOps, Loops   int
}

type alloc struct {
	GrowthBytes  uint64 `json:"growth_bytes"`
	RequestBytes uint64 `json:"request_bytes"`
	AllocCalls   uint64 `json:"alloc_calls"`
	LiveBytes    int64  `json:"live_bytes"`
}

type row struct {
	Phase  string
	CPU    uint64
	Ops    int
	Allocs alloc
}

type result struct {
	Rows         []row
	Match        []bool
	Replacements []string
}

var sinkBool bool
var sinkString string

func cpuNS() uint64 {
	var cpu syscall.Rusage
	if err := syscall.Getrusage(syscall.RUSAGE_SELF, &cpu); err != nil {
		panic(err)
	}
	return uint64(cpu.Utime.Nano() + cpu.Stime.Nano())
}

func median(run func() uint64) uint64 {
	var times [trials]uint64
	for i := range times {
		times[i] = run()
	}
	slices.Sort(times[:])
	return times[trials/2]
}

func allocs(before, after runtime.MemStats, live int64) alloc {
	b := after.TotalAlloc - before.TotalAlloc
	return alloc{GrowthBytes: b, RequestBytes: b, AllocCalls: after.Mallocs - before.Mallocs, LiveBytes: live}
}

func compile(f fixture) row {
	kept := make([]*regexp.Regexp, f.CompileOps)
	fill := func() {
		for i := range kept {
			re, err := regexp.Compile(f.Pattern)
			if err != nil {
				panic(err)
			}
			kept[i] = re
		}
	}
	cpu := median(func() uint64 {
		clear(kept)
		runtime.GC()
		start := cpuNS()
		fill()
		return cpuNS() - start
	})
	clear(kept)
	runtime.GC()
	var before, after, live runtime.MemStats
	runtime.ReadMemStats(&before)
	fill()
	runtime.ReadMemStats(&after)
	runtime.GC()
	runtime.ReadMemStats(&live)
	runtime.KeepAlive(kept)
	return row{"compile", cpu, f.CompileOps, allocs(before, after, int64(live.HeapAlloc)-int64(before.HeapAlloc))}
}

func hot(phase string, loops int, inputs []string, run func(string)) row {
	loop := func() {
		for range loops {
			for _, input := range inputs {
				run(input)
			}
		}
	}
	for _, input := range inputs {
		run(input)
	}
	cpu := median(func() uint64 {
		start := cpuNS()
		loop()
		return cpuNS() - start
	})
	var before, after runtime.MemStats
	runtime.ReadMemStats(&before)
	loop()
	runtime.ReadMemStats(&after)
	return row{phase, cpu, loops * len(inputs), allocs(before, after, 0)}
}

func benchmark(f fixture) result {
	re := regexp.MustCompile(f.Pattern)
	r := result{Rows: []row{compile(f)}}
	match := func(input string) { sinkBool = re.MatchString(input) }
	replace := func(input string) { sinkString = re.ReplaceAllString(input, f.Repl) }
	for _, input := range f.Inputs {
		r.Match = append(r.Match, re.MatchString(input))
		r.Replacements = append(r.Replacements, re.ReplaceAllString(input, f.Repl))
	}
	r.Rows = append(r.Rows, hot("match", f.Loops, f.Inputs, match), hot("replace", f.Loops, f.Inputs, replace))
	if f.Name == "adv_deep_nesting_200" {
		literal := func(input string) { sinkString = re.ReplaceAllString(input, "abc") }
		r.Rows = append(r.Rows,
			hot("replace_hit", f.Loops, f.Inputs[:1], replace),
			hot("replace_miss", f.Loops, f.Inputs[1:], replace),
			hot("replace_literal_hit", f.Loops, f.Inputs[:1], literal),
			hot("replace_literal_miss", f.Loops, f.Inputs[1:], literal),
		)
	}
	return r
}

func main() {
	if len(os.Args) > 1 && os.Args[1] == "rss" {
		rssMain()
		return
	}
	runtime.GOMAXPROCS(1)
	debug.SetGCPercent(-1)
	var fixtures []fixture
	if err := json.NewDecoder(os.Stdin).Decode(&fixtures); err != nil {
		panic(err)
	}
	results := make([]result, 0, len(fixtures))
	for _, f := range fixtures {
		results = append(results, benchmark(f))
	}
	if err := json.NewEncoder(os.Stdout).Encode(results); err != nil {
		panic(err)
	}
}
