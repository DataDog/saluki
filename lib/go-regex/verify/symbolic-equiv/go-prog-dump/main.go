package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"
	"regexp"
	"regexp/syntax"
	"runtime"
	"strings"
	"unicode"
	"unicode/utf8"
)

type instruction struct {
	Op   string `json:"op"`
	Out  uint32 `json:"out"`
	Arg  uint32 `json:"arg"`
	Rune []rune `json:"rune"`
	Fold []rune `json:"fold,omitempty"`
}

type program struct {
	Start           int           `json:"start"`
	NumCap          int           `json:"num_cap"`
	NumSubexp       int           `json:"num_subexp"`
	Inst            []instruction `json:"inst"`
	SurrogatePrefix string        `json:"surrogate_prefix,omitempty"`
}

func dump(pattern string) (program, error) {
	parsed, err := syntax.Parse(pattern, syntax.Perl)
	if err != nil {
		return program{}, err
	}
	subexp := parsed.MaxCap()
	compiled, err := syntax.Compile(parsed.Simplify())
	if err != nil {
		return program{}, err
	}
	result := program{Start: compiled.Start, NumCap: compiled.NumCap, NumSubexp: subexp, Inst: make([]instruction, len(compiled.Inst))}
	var surrogate bool
	for i, inst := range compiled.Inst {
		exported := instruction{Op: inst.Op.String(), Out: inst.Out, Arg: inst.Arg, Rune: inst.Rune}
		if len(inst.Rune) == 1 && 0xd800 <= inst.Rune[0] && inst.Rune[0] <= 0xdfff {
			surrogate = true
		}
		// Supplement the unmodified instruction with its Go-version-specific SimpleFold cycle.
		if inst.Op == syntax.InstRune && len(inst.Rune) == 1 && inst.Arg&uint32(syntax.FoldCase) != 0 {
			first := inst.Rune[0]
			for next := unicode.SimpleFold(first); next != first; next = unicode.SimpleFold(next) {
				exported.Fold = append(exported.Fold, next)
			}
		}
		result.Inst[i] = exported
	}
	// The exposed OnePass prefix consumes encoded surrogates as RuneError.
	// Apply that substitution only to the instructions the runtime bypasses.
	first := compiled.Inst[compiled.Start]
	if surrogate && first.Op == syntax.InstEmptyWidth && syntax.EmptyOp(first.Arg)&syntax.EmptyBeginText != 0 {
		re, err := regexp.Compile(pattern)
		if err != nil {
			return program{}, err
		}
		prefix, _ := re.LiteralPrefix()
		if strings.ContainsRune(prefix, utf8.RuneError) {
			result.SurrogatePrefix = prefix
			pc := first.Out
			for compiled.Inst[pc].Op == syntax.InstNop {
				pc = compiled.Inst[pc].Out
			}
			for _, r := range prefix {
				inst := compiled.Inst[pc]
				if len(inst.Rune) != 1 || inst.Rune[0] != r && !(r == utf8.RuneError && 0xd800 <= inst.Rune[0] && inst.Rune[0] <= 0xdfff) {
					return program{}, fmt.Errorf("Go OnePass prefix %q does not match bytecode PC %d", prefix, pc)
				}
				result.Inst[pc].Rune = []rune{r}
				pc = inst.Out
			}
		}
	}
	return result, nil
}

type unicodeInfo struct {
	Go      string `json:"go"`
	Unicode string `json:"unicode"`
}

type request struct {
	Op      string `json:"op"`
	Pattern string `json:"pattern"`
}

func serve() error {
	decoder := json.NewDecoder(os.Stdin)
	encoder := json.NewEncoder(os.Stdout)
	for {
		var req request
		if err := decoder.Decode(&req); err != nil {
			if err == io.EOF {
				return nil
			}
			return err
		}
		var response any
		var err error
		switch req.Op {
		case "prog":
			response, err = dump(req.Pattern)
			if err != nil {
				response = map[string]string{"err": err.Error()}
			}
		case "unicode":
			response = unicodeInfo{Go: runtime.Version(), Unicode: unicode.Version}
		default:
			return fmt.Errorf("unknown operation %q", req.Op)
		}
		if err := encoder.Encode(response); err != nil {
			return err
		}
	}
}

func run() error {
	if len(os.Args) == 2 {
		if os.Args[1] == "--serve" {
			return serve()
		}
		prog, err := dump(os.Args[1])
		if err != nil {
			return err
		}
		return json.NewEncoder(os.Stdout).Encode(prog)
	}
	return fmt.Errorf("usage: go-prog-dump PATTERN | --serve")
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
