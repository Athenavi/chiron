package main

import (
	"errors"
	"testing"
)

func TestForcedDegradedStartEnv(t *testing.T) {
	t.Setenv("CHIRON_FORCE_DEGRADED", "")
	t.Setenv("CHIRON_DEGRADED_REASON", "")
	if forced, _ := forcedDegradedStart(); forced {
		t.Fatal("empty CHIRON_FORCE_DEGRADED must not force degraded startup")
	}

	t.Setenv("CHIRON_FORCE_DEGRADED", "1")
	t.Setenv("CHIRON_DEGRADED_REASON", "PostgreSQL init failed: 数据目录被占用")
	forced, reason := forcedDegradedStart()
	if !forced {
		t.Fatal("CHIRON_FORCE_DEGRADED=1 must force degraded startup")
	}
	if reason != "PostgreSQL init failed: 数据目录被占用" {
		t.Fatalf("reason = %q, want the injected reason", reason)
	}

	t.Setenv("CHIRON_DEGRADED_REASON", "")
	forced, reason = forcedDegradedStart()
	if !forced || reason == "" {
		t.Fatalf("forced degraded startup must always carry a fallback reason, got %q", reason)
	}

	t.Setenv("CHIRON_FORCE_DEGRADED", "TRUE")
	if forced, _ := forcedDegradedStart(); !forced {
		t.Fatal("CHIRON_FORCE_DEGRADED is case-insensitive")
	}
	t.Setenv("CHIRON_FORCE_DEGRADED", "0")
	if forced, _ := forcedDegradedStart(); forced {
		t.Fatal("CHIRON_FORCE_DEGRADED=0 must not force degraded startup")
	}
}

func TestDegradedPostgresReasonPrefersEnv(t *testing.T) {
	t.Setenv("CHIRON_DEGRADED_REASON", "local stack failed")
	if got := degradedPostgresReason(errors.New("driver error")); got != "local stack failed" {
		t.Fatalf("reason = %q, want CHIRON_DEGRADED_REASON to win", got)
	}
	t.Setenv("CHIRON_DEGRADED_REASON", "")
	if got := degradedPostgresReason(errors.New("driver error")); got != "driver error" {
		t.Fatalf("reason = %q, want driver error fallback", got)
	}
	if got := degradedPostgresReason(nil); got != "" {
		t.Fatalf("reason = %q, want empty for nil error", got)
	}
}
