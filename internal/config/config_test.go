package config

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestLoadAppliesDefaults(t *testing.T) {
	path := writeConfig(t, `{"disk_checks":[{"name":"root","path":"/","max_used_percent":90}]}`)

	cfg, err := Load(path)
	if err != nil {
		t.Fatalf("Load() error = %v", err)
	}
	if cfg.Interval.Duration != 30*time.Second {
		t.Fatalf("Interval = %v, want 30s", cfg.Interval.Duration)
	}
	if cfg.CommandTimeout.Duration != 30*time.Second {
		t.Fatalf("CommandTimeout = %v, want 30s", cfg.CommandTimeout.Duration)
	}
	if cfg.AlertCooldown.Duration != 10*time.Minute {
		t.Fatalf("AlertCooldown = %v, want 10m", cfg.AlertCooldown.Duration)
	}
}

func TestLoadRejectsInvalidDiskCheck(t *testing.T) {
	path := writeConfig(t, `{"disk_checks":[{"name":"root","path":"/","max_used_percent":0}]}`)

	if _, err := Load(path); err == nil {
		t.Fatal("Load() error = nil, want validation error")
	}
}

func writeConfig(t *testing.T, body string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "config.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write config: %v", err)
	}
	return path
}
