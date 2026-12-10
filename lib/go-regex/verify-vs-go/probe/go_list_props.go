package main

import (
	"encoding/json"
	"fmt"
	"runtime"
	"sort"
	"unicode"
)

func main() {
	cats := make([]string, 0, len(unicode.Categories))
	for k := range unicode.Categories {
		cats = append(cats, k)
	}
	sort.Strings(cats)
	scripts := make([]string, 0, len(unicode.Scripts))
	for k := range unicode.Scripts {
		scripts = append(scripts, k)
	}
	sort.Strings(scripts)

	// Export exact Go regexp.extract isNameChar ranges: r == '_' || unicode.IsLetter(r) || unicode.IsDigit(r)
	var nameRanges [][2]uint32
	inRange := false
	var start uint32
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			if inRange {
				nameRanges = append(nameRanges, [2]uint32{start, uint32(r - 1)})
				inRange = false
			}
			continue
		}
		ok := r == '_' || unicode.IsLetter(r) || unicode.IsDigit(r)
		if ok && !inRange {
			start = uint32(r)
			inRange = true
		} else if !ok && inRange {
			nameRanges = append(nameRanges, [2]uint32{start, uint32(r - 1)})
			inRange = false
		}
	}
	if inRange {
		nameRanges = append(nameRanges, [2]uint32{start, uint32(unicode.MaxRune)})
	}

	// Export one canonical representative per non-trivial unicode.SimpleFold orbit
	seen := make(map[rune]bool)
	var foldOrbits []uint32
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if (r >= 0xD800 && r <= 0xDFFF) || seen[r] {
			continue
		}
		next := unicode.SimpleFold(r)
		if next == r {
			continue
		}
		foldOrbits = append(foldOrbits, uint32(r))
		seen[r] = true
		for cur := next; cur != r; cur = unicode.SimpleFold(cur) {
			seen[cur] = true
		}
	}

	out, _ := json.Marshal(map[string]any{
		"go_version":      runtime.Version(),
		"unicode_version": unicode.Version,
		"cats":            cats,
		"scripts":         scripts,
		"name_ranges":     nameRanges,
		"fold_orbits":     foldOrbits,
	})
	fmt.Println(string(out))
}
