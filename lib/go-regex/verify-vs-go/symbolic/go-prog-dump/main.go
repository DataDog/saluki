package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"
	"regexp"
	"regexp/syntax"
	"runtime"
	"unicode"
)

type instruction struct {
	Op   string `json:"op"`
	Out  uint32 `json:"out"`
	Arg  uint32 `json:"arg"`
	Rune []rune `json:"rune"`
	Fold []rune `json:"fold,omitempty"`
}

type program struct {
	Start     int           `json:"start"`
	NumCap    int           `json:"num_cap"`
	NumSubexp int           `json:"num_subexp"`
	Inst      []instruction `json:"inst"`
}

// dump admits a pattern exactly as regexp.Compile does, then exports the simplified syntax.Compile program.
func dump(pattern string) (*regexp.Regexp, program, error) {
	re, err := regexp.Compile(pattern)
	if err != nil {
		return nil, program{}, err
	}
	parsed, err := syntax.Parse(pattern, syntax.Perl)
	if err != nil {
		return nil, program{}, err
	}
	subexp := parsed.MaxCap()
	compiled, err := syntax.Compile(parsed.Simplify())
	if err != nil {
		return nil, program{}, err
	}
	result := program{compiled.Start, compiled.NumCap, subexp, make([]instruction, len(compiled.Inst))}
	for i, inst := range compiled.Inst {
		exported := instruction{Op: inst.Op.String(), Out: inst.Out, Arg: inst.Arg, Rune: inst.Rune}
		// Supplement the unmodified instruction with its Go-version-specific SimpleFold cycle.
		if inst.Op == syntax.InstRune && len(inst.Rune) == 1 && inst.Arg&uint32(syntax.FoldCase) != 0 {
			first := inst.Rune[0]
			for next := unicode.SimpleFold(first); next != first; next = unicode.SimpleFold(next) {
				exported.Fold = append(exported.Fold, next)
			}
		}
		result.Inst[i] = exported
	}
	return re, result, nil
}

type unicodeInfo struct {
	Go      string `json:"go"`
	Unicode string `json:"unicode"`
}

type request struct {
	Op      string   `json:"op"`
	Pattern string   `json:"pattern"`
	Inputs  []string `json:"inputs"`
}

type matchResult struct {
	IsMatch  bool    `json:"is_match"`
	Captures [][]int `json:"captures"`
}

// rejection answers a prog request for a pattern Go refuses, keeping the process alive for later requests.
type rejection struct {
	Message string `json:"error"`
}

func serve() error {
	decoder := json.NewDecoder(os.Stdin)
	encoder := json.NewEncoder(os.Stdout)
	var re *regexp.Regexp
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
			re = nil
			var compiled *regexp.Regexp
			var prog program
			compiled, prog, err = dump(req.Pattern)
			if err != nil {
				response, err = rejection{err.Error()}, nil
			} else {
				re, response = compiled, prog
			}
		case "unicode":
			response = unicodeInfo{Go: runtime.Version(), Unicode: unicode.Version}
		case "matches":
			if re == nil {
				return fmt.Errorf("matches requires a preceding accepted prog request")
			}
			matches := make([]matchResult, len(req.Inputs))
			for i, s := range req.Inputs {
				matches[i] = matchResult{re.MatchString(s), re.FindAllStringSubmatchIndex(s, -1)}
			}
			response = matches
		default:
			return fmt.Errorf("unknown operation %q", req.Op)
		}
		if err != nil {
			return err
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
		_, prog, err := dump(os.Args[1])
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
