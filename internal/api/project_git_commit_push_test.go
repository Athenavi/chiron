package api

import "testing"

func TestParseInternalTenantID(t *testing.T) {
	cases := []struct {
		name string
		in   interface{}
		want int16
		ok   bool
	}{
		{"nil defaults to zero", nil, 0, true},
		{"integral json number", float64(7), 7, true},
		{"zero", float64(0), 0, true},
		{"numeric string", " 12 ", 12, true},
		{"empty string", "", 0, true},
		{"fraction rejected", 1.5, 0, false},
		{"negative rejected", float64(-1), 0, false},
		{"out of int16 range rejected", float64(40000), 0, false},
		{"bad string rejected", "abc", 0, false},
		{"bool rejected", true, 0, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, ok := parseInternalTenantID(tc.in)
			if ok != tc.ok || got != tc.want {
				t.Fatalf("parseInternalTenantID(%#v) = (%d, %v), want (%d, %v)", tc.in, got, ok, tc.want, tc.ok)
			}
		})
	}
}
