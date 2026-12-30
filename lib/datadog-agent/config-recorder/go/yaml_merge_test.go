// Unless explicitly stated otherwise all files in this repository are licensed
// under the Apache License Version 2.0.
// This product includes software developed at Datadog (https://www.datadoghq.com/).
// Copyright 2026-present Datadog, Inc.

package main

import (
	"fmt"
	"reflect"
	"testing"

	yaml "go.yaml.in/yaml/v2"
)

// TestAgentYAMLMergePrecedence pins the Agent loader's strict-then-nonstrict YAML v2 read.
// Keep these cases outside the recorded corpus so the oracle checks the installed Agent dependency.
// Agent loader: https://github.com/DataDog/datadog-agent/blob/de2ef441d3bf5748ea01a25f08fbd5245f686bfd/pkg/config/nodetreemodel/read_config_file.go#L144-L145
func TestAgentYAMLMergePrecedence(t *testing.T) {
	for _, tc := range []struct {
		name string
		yaml string
		want map[interface{}]interface{}
	}{
		{"explicit_boolean_after_merge", "tags: {<<: {yes: ~}, true: enabled}", map[interface{}]interface{}{true: "enabled"}},
		{"merge_after_explicit_boolean", "tags: {true: enabled, <<: {yes: ~}}", map[interface{}]interface{}{true: nil}},
		{"first_merge_source_wins", "tags: {<<: [{yes: first}, {true: second}]}", map[interface{}]interface{}{true: "first"}},
		{"duplicates_inside_merge_source", "tags: {<<: [{yes: first, true: last}, {true: second}]}", map[interface{}]interface{}{true: "last"}},
		{"whole_map_alias", "base: &base {<<: {yes: ~}, true: enabled}\ntags: *base", map[interface{}]interface{}{true: "enabled"}},
		{"scalar_alias_in_merge", "value: &value inherited\ntags: {<<: {yes: *value}, true: enabled}", map[interface{}]interface{}{true: "enabled"}},
		{"sequence_alias", "base: &base [{<<: {yes: ~}, true: enabled}]\ntags: {values: *base}", map[interface{}]interface{}{"values": []interface{}{map[interface{}]interface{}{true: "enabled"}}}},
		{"quoted_key_is_not_merge", "tags: {'<<': literal}", map[interface{}]interface{}{"<<": "literal"}},
		{"string_tag_is_not_merge", "tags: {!!str <<: literal}", map[interface{}]interface{}{"<<": "literal"}},
		{"explicit_merge_tag", "tags: {!!merge '<<': {yes: enabled}}", map[interface{}]interface{}{true: "enabled"}},
		{"verbatim_merge_tag", "tags: {!<tag:yaml.org,2002:merge> '<<': {yes: enabled}}", map[interface{}]interface{}{true: "enabled"}},
		{"integer_identity", "tags: {<<: {010: inherited}, 8: explicit}", map[interface{}]interface{}{8: "explicit"}},
		{"repeated_merges", "tags: {<<: {yes: first}, <<: {true: last}}", map[interface{}]interface{}{true: "last"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var config map[string]interface{}
			if err := yaml.UnmarshalStrict([]byte(tc.yaml), &config); err != nil {
				if err := yaml.Unmarshal([]byte(tc.yaml), &config); err != nil {
					t.Fatal(err)
				}
			}
			if !reflect.DeepEqual(config["tags"], tc.want) {
				t.Fatalf("tags = %#v, want %#v", config["tags"], tc.want)
			}
		})
	}
}

func TestAgentYAMLSignedZeroKeys(t *testing.T) {
	for _, tc := range []struct {
		yaml string
		key  string
	}{
		{"tags: {-0.0: old, 0.0: new}", "0"},
		{"tags: {0.0: old, -0.0: new}", "-0"},
	} {
		var config map[string]interface{}
		if err := yaml.UnmarshalStrict([]byte(tc.yaml), &config); err != nil {
			if err := yaml.Unmarshal([]byte(tc.yaml), &config); err != nil {
				t.Fatal(err)
			}
		}
		tags := config["tags"].(map[interface{}]interface{})
		if len(tags) != 1 {
			t.Fatalf("tags = %#v, want one key for %s", tags, tc.yaml)
		}
		for key, value := range tags {
			if got := fmt.Sprint(key); got != tc.key || value != "new" {
				t.Errorf("tag = %s:%v, want %s:new for %s", got, value, tc.key, tc.yaml)
			}
		}
	}
}

func TestAgentYAMLMergeOrderInADPKeys(t *testing.T) {
	for _, tc := range []struct {
		yaml string
		want bool
	}{
		{"data_plane: {standalone_mode: true, <<: {standalone_mode: false}}", false},
		{"data_plane: {<<: {standalone_mode: false}, standalone_mode: true}", true},
	} {
		var config map[string]interface{}
		if err := yaml.UnmarshalStrict([]byte(tc.yaml), &config); err != nil {
			if err := yaml.Unmarshal([]byte(tc.yaml), &config); err != nil {
				t.Fatal(err)
			}
		}
		if got := config["data_plane"].(map[interface{}]interface{})["standalone_mode"]; got != tc.want {
			t.Errorf("standalone_mode = %#v, want %v for %s", got, tc.want, tc.yaml)
		}
	}
}

func TestAgentYAMLBinaryKeys(t *testing.T) {
	for _, tc := range []struct {
		yaml string
		want string
	}{
		{"!!binary bG9nX2xldmVs: debug", "debug"},
		{"!!binary bG9nX2xldmVs: debug\nlog_level: warn", "warn"},
		{"log_level: warn\n!!binary bG9nX2xldmVs: debug", "debug"},
	} {
		var config map[string]interface{}
		if err := yaml.UnmarshalStrict([]byte(tc.yaml), &config); err != nil {
			if err := yaml.Unmarshal([]byte(tc.yaml), &config); err != nil {
				t.Fatal(err)
			}
		}
		if got := config["log_level"]; got != tc.want {
			t.Errorf("log_level = %#v, want %q for %s", got, tc.want, tc.yaml)
		}
	}
}

func TestAgentYAMLDiscardsReplacedSections(t *testing.T) {
	var config map[string]interface{}
	input := []byte("additional_endpoints: {~: [invalid]}\nadditional_endpoints: {}\n")
	if err := yaml.UnmarshalStrict(input, &config); err == nil {
		t.Fatal("strict loading accepted duplicate sections")
	}
	if err := yaml.Unmarshal(input, &config); err != nil {
		t.Fatal(err)
	}
	if got := config["additional_endpoints"]; !reflect.DeepEqual(got, map[interface{}]interface{}{}) {
		t.Fatalf("additional_endpoints = %#v, want an empty map", got)
	}
}

func TestAgentYAMLRejectsInvalidMergeValues(t *testing.T) {
	for _, value := range []string{"null", "scalar", "[{} , scalar]", "[[{}]]"} {
		var config map[string]interface{}
		if err := yaml.Unmarshal([]byte("tags: {<<: "+value+"}"), &config); err == nil {
			t.Errorf("accepted merge value %s", value)
		}
	}
}
