package config

import (
	"encoding/json"
	"fmt"
	"os"
	"time"
)

type Config struct {
	Interval         Duration      `json:"interval"`
	CommandTimeout   Duration      `json:"command_timeout"`
	AlertCooldown    Duration      `json:"alert_cooldown"`
	LogFile          string        `json:"log_file"`
	WebhookURL       string        `json:"webhook_url"`
	DiskChecks       []DiskCheck   `json:"disk_checks"`
	MemoryChecks     []MemoryCheck `json:"memory_checks"`
	LoadChecks       []LoadCheck   `json:"load_checks"`
	SystemdChecks    []SystemdCheck `json:"systemd_checks"`
}

type DiskCheck struct {
	Name             string   `json:"name"`
	Path             string   `json:"path"`
	MaxUsedPercent   float64  `json:"max_used_percent"`
	Remediation      []string `json:"remediation"`
	AlertOnRemediate bool     `json:"alert_on_remediate"`
}

type MemoryCheck struct {
	Name             string   `json:"name"`
	MinAvailableMB   uint64   `json:"min_available_mb"`
	Remediation      []string `json:"remediation"`
	AlertOnRemediate bool     `json:"alert_on_remediate"`
}

type LoadCheck struct {
	Name             string   `json:"name"`
	MaxLoad1         float64  `json:"max_load_1"`
	Remediation      []string `json:"remediation"`
	AlertOnRemediate bool     `json:"alert_on_remediate"`
}

type SystemdCheck struct {
	Name             string   `json:"name"`
	Service          string   `json:"service"`
	Remediation      []string `json:"remediation"`
	AlertOnRemediate bool     `json:"alert_on_remediate"`
}

type Duration struct {
	time.Duration
}

func (d *Duration) UnmarshalJSON(data []byte) error {
	var raw string
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	parsed, err := time.ParseDuration(raw)
	if err != nil {
		return err
	}
	d.Duration = parsed
	return nil
}

func Load(path string) (Config, error) {
	var cfg Config
	data, err := os.ReadFile(path)
	if err != nil {
		return cfg, err
	}
	if err := json.Unmarshal(data, &cfg); err != nil {
		return cfg, err
	}
	setDefaults(&cfg)
	if err := validate(cfg); err != nil {
		return cfg, err
	}
	return cfg, nil
}

func setDefaults(cfg *Config) {
	if cfg.Interval.Duration == 0 {
		cfg.Interval.Duration = 30 * time.Second
	}
	if cfg.CommandTimeout.Duration == 0 {
		cfg.CommandTimeout.Duration = 30 * time.Second
	}
	if cfg.AlertCooldown.Duration == 0 {
		cfg.AlertCooldown.Duration = 10 * time.Minute
	}
}

func validate(cfg Config) error {
	if cfg.Interval.Duration < time.Second {
		return fmt.Errorf("interval must be at least 1s")
	}
	for _, check := range cfg.DiskChecks {
		if check.Name == "" || check.Path == "" || check.MaxUsedPercent <= 0 {
			return fmt.Errorf("disk checks require name, path, and max_used_percent")
		}
	}
	for _, check := range cfg.MemoryChecks {
		if check.Name == "" || check.MinAvailableMB == 0 {
			return fmt.Errorf("memory checks require name and min_available_mb")
		}
	}
	for _, check := range cfg.LoadChecks {
		if check.Name == "" || check.MaxLoad1 <= 0 {
			return fmt.Errorf("load checks require name and max_load_1")
		}
	}
	for _, check := range cfg.SystemdChecks {
		if check.Name == "" || check.Service == "" {
			return fmt.Errorf("systemd checks require name and service")
		}
	}
	return nil
}
