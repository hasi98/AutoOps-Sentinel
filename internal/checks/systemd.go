package checks

import (
	"context"
	"fmt"
	"os/exec"
	"strings"

	"autoops-sentinel/internal/config"
)

type Systemd struct {
	cfg config.SystemdCheck
}

func NewSystemd(cfg config.SystemdCheck) Systemd {
	return Systemd{cfg: cfg}
}

func (s Systemd) Run(ctx context.Context) Result {
	out, err := exec.CommandContext(ctx, "systemctl", "is-active", s.cfg.Service).CombinedOutput()
	state := strings.TrimSpace(string(out))
	healthy := err == nil && state == "active"
	if state == "" && err != nil {
		state = err.Error()
	}
	return Result{
		Name:    s.cfg.Name,
		Healthy: healthy,
		Detail:  fmt.Sprintf("%s state: %s", s.cfg.Service, state),
	}
}

func (s Systemd) Remediation() []string {
	return s.cfg.Remediation
}

func (s Systemd) AlertOnRemediate() bool {
	return s.cfg.AlertOnRemediate
}
