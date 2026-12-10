package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"regexp"
)

type Req struct {
	Pattern        string   `json:"pattern"`
	Input          string   `json:"input"`
	Replacement    string   `json:"replacement"`
	CheckMultiline bool     `json:"check_multiline,omitempty"`
	LookupNames    []string `json:"lookup_names,omitempty"`
	CompileOnly    bool     `json:"compile_only,omitempty"`
}

type Span [2]int

type AdmissionResp struct {
	Ok  bool    `json:"ok"`
	Err *string `json:"err"`
}

type Resp struct {
	Ok                     bool           `json:"ok"`
	Err                    *string        `json:"err"`
	IsMatch                *bool          `json:"is_match"`
	Find                   *Span          `json:"find"`
	FindAll                []Span         `json:"find_all"`
	Captures               *[]*Span       `json:"captures"`
	SubexpNames            []string       `json:"subexp_names"`
	NumSubexp              *int           `json:"num_subexp"`
	CapturesAll            [][]*Span      `json:"captures_all"`
	ReplaceAll             *string        `json:"replace_all"`
	MultilineOk            *bool          `json:"multiline_ok,omitempty"`
	MultilineErr           *string        `json:"multiline_err,omitempty"`
	MultilineAnchoredMatch *bool          `json:"multiline_anchored_match,omitempty"`
	SubexpIndices          map[string]int `json:"subexp_indices,omitempty"`
}

func main() {
	sc := bufio.NewScanner(os.Stdin)
	sc.Buffer(make([]byte, 1024*1024), 10*1024*1024)
	for sc.Scan() {
		line := sc.Text()
		if line == "" {
			continue
		}
		var req Req
		if err := json.Unmarshal([]byte(line), &req); err != nil {
			panic(err)
		}

		if req.CompileOnly {
			_, err := regexp.Compile(req.Pattern)
			var out AdmissionResp
			if err != nil {
				es := err.Error()
				out = AdmissionResp{Ok: false, Err: &es}
			} else {
				out = AdmissionResp{Ok: true}
			}
			encoded, _ := json.Marshal(out)
			fmt.Println(string(encoded))
			continue
		}

		var mlOk *bool
		var mlErr *string
		var mlAnchoredMatch *bool
		if req.CheckMultiline {
			if _, err := regexp.Compile(req.Pattern); err != nil {
				f := false
				es := err.Error()
				mlOk = &f
				mlErr = &es
			} else if reA, err := regexp.Compile("^" + req.Pattern); err != nil {
				f := false
				es := err.Error()
				mlOk = &f
				mlErr = &es
			} else {
				t := true
				am := reA.MatchString(req.Input)
				mlOk = &t
				mlAnchoredMatch = &am
			}
		}

		re, err := regexp.Compile(req.Pattern)
		if err != nil {
			es := err.Error()
			out, _ := json.Marshal(Resp{
				Ok:                     false,
				Err:                    &es,
				MultilineOk:            mlOk,
				MultilineErr:           mlErr,
				MultilineAnchoredMatch: mlAnchoredMatch,
			})
			fmt.Println(string(out))
			continue
		}

		isMatch := re.MatchString(req.Input)
		var find *Span
		if loc := re.FindStringIndex(req.Input); loc != nil {
			s := Span{loc[0], loc[1]}
			find = &s
		}
		all := re.FindAllStringIndex(req.Input, -1)
		findAll := make([]Span, 0, len(all))
		for _, loc := range all {
			findAll = append(findAll, Span{loc[0], loc[1]})
		}

		var capsPtr *[]*Span
		if sub := re.FindStringSubmatchIndex(req.Input); sub != nil {
			caps := make([]*Span, len(sub)/2)
			for i := 0; i < len(sub); i += 2 {
				if sub[i] >= 0 {
					s := Span{sub[i], sub[i+1]}
					caps[i/2] = &s
				}
			}
			capsPtr = &caps
		}

		allSubmatches := re.FindAllStringSubmatchIndex(req.Input, -1)
		capturesAll := make([][]*Span, 0, len(allSubmatches))
		for _, sub := range allSubmatches {
			caps := make([]*Span, len(sub)/2)
			for i := 0; i < len(sub); i += 2 {
				if sub[i] >= 0 {
					s := Span{sub[i], sub[i+1]}
					caps[i/2] = &s
				}
			}
			capturesAll = append(capturesAll, caps)
		}

		var subexpIdx map[string]int
		if len(req.LookupNames) > 0 {
			subexpIdx = make(map[string]int, len(req.LookupNames))
			for _, n := range req.LookupNames {
				subexpIdx[n] = re.SubexpIndex(n)
			}
		}
		rep := re.ReplaceAllString(req.Input, req.Replacement)
		numSubexp := re.NumSubexp()
		out, _ := json.Marshal(Resp{
			Ok:                     true,
			IsMatch:                &isMatch,
			Find:                   find,
			FindAll:                findAll,
			Captures:               capsPtr,
			SubexpNames:            re.SubexpNames(),
			NumSubexp:              &numSubexp,
			CapturesAll:            capturesAll,
			ReplaceAll:             &rep,
			MultilineOk:            mlOk,
			MultilineErr:           mlErr,
			MultilineAnchoredMatch: mlAnchoredMatch,
			SubexpIndices:          subexpIdx,
		})
		fmt.Println(string(out))
	}
}
