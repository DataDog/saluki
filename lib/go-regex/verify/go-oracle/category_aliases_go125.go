//go:build go1.25

package main

import (
	"maps"
	"slices"
	"unicode"
)

func categoryAliases() []UnicodeProperty {
	var out []UnicodeProperty
	for _, alias := range slices.Sorted(maps.Keys(unicode.CategoryAliases)) {
		name := unicode.CategoryAliases[alias]
		out = append(out, unicodeProperty(alias, unicode.Categories[name], unicode.FoldCategory[name]))
	}
	return out
}
