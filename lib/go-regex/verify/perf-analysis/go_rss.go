package main

import (
	"encoding/json"
	"fmt"
	"os"
	"regexp"
	"runtime"
	"runtime/debug"
	"strconv"
	"strings"
	"sync"
)

type rssRule struct {
	Pattern     string
	Replacement *string
}

type rssWorkload struct {
	Rules                  []rssRule
	Logs                   []string
	Workers, Rounds, Loops int
}

type rssSample struct {
	Phase    string `json:"phase"`
	VmRSS    int    `json:"vmrss"`
	VmHWM    int    `json:"vmhwm"`
	SmapsRSS int    `json:"smaps_rss"`
}

type rssOutput struct {
	Samples []rssSample `json:"samples"`
	Digest  uint64      `json:"digest"`
}

func readProc(path string) string {
	data, err := os.ReadFile(path)
	if err != nil {
		panic(err)
	}
	return string(data)
}

func readKiB(procText, field string) int {
	for line := range strings.SplitSeq(procText, "\n") {
		if rest, yes := strings.CutPrefix(line, field); yes {
			value, err := strconv.Atoi(strings.Fields(rest)[0])
			if err != nil {
				panic(err)
			}
			return value
		}
	}
	panic("missing proc field " + field)
}

func sampleRSS(phase string) rssSample {
	status := readProc("/proc/self/status")
	smaps := readProc("/proc/self/smaps_rollup")
	return rssSample{phase, readKiB(status, "VmRSS:"), readKiB(status, "VmHWM:"), readKiB(smaps, "Rss:")}
}

func rssMain() {
	var work rssWorkload
	if err := json.NewDecoder(os.Stdin).Decode(&work); err != nil {
		panic(err)
	}
	runtime.GOMAXPROCS(work.Workers)
	debug.SetGCPercent(100)
	debug.SetMemoryLimit(1<<63 - 1)
	runtime.GC()
	out := rssOutput{Samples: make([]rssSample, 0, 3+work.Rounds)}
	out.Samples = append(out.Samples, sampleRSS("baseline"))
	rules := make([]*regexp.Regexp, len(work.Rules))
	for i, rule := range work.Rules {
		rules[i] = regexp.MustCompile(rule.Pattern)
	}
	out.Samples = append(out.Samples, sampleRSS("compiled"))
	starts := make([]chan struct{}, work.Rounds)
	for i := range starts {
		starts[i] = make(chan struct{})
	}
	ready := make(chan struct{}, work.Workers)
	finished := make(chan uint64, work.Workers)
	release := make(chan struct{})
	var joined sync.WaitGroup
	for range work.Workers {
		joined.Go(func() {
			runtime.LockOSThread()
			defer runtime.UnlockOSThread()
			ready <- struct{}{}
			for _, start := range starts {
				<-start
				var digest uint64
				for range work.Loops {
					for _, hay := range work.Logs {
						for i, rule := range work.Rules {
							if rule.Replacement != nil {
								digest += uint64(len(rules[i].ReplaceAllString(hay, *rule.Replacement)))
							} else if rules[i].MatchString(hay) {
								digest++
							}
						}
					}
				}
				finished <- digest
			}
			<-release
		})
	}
	for range work.Workers {
		<-ready
	}
	out.Samples = append(out.Samples, sampleRSS("workers_ready"))
	for i, start := range starts {
		close(start)
		for range work.Workers {
			out.Digest += <-finished
		}
		out.Samples = append(out.Samples, sampleRSS(fmt.Sprintf("warm_%d", i+1)))
	}
	close(release)
	joined.Wait()
	if err := json.NewEncoder(os.Stdout).Encode(out); err != nil {
		panic(err)
	}
}
