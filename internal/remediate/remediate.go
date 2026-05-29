package remediate

import (
	"context"
	"fmt"
	"log/slog"
	"os/exec"
	"time"
)

type Runner struct {
	Timeout time.Duration
	DryRun  bool
	Logger  *slog.Logger
}

func (r Runner) Run(ctx context.Context, commands []string) error {
	for _, command := range commands {
		if r.DryRun {
			r.Logger.Info("dry-run remediation", "command", command)
			continue
		}

		runCtx, cancel := context.WithTimeout(ctx, r.Timeout)
		out, err := exec.CommandContext(runCtx, "sh", "-c", command).CombinedOutput()
		cancel()
		if err != nil {
			return fmt.Errorf("command %q failed: %w: %s", command, err, string(out))
		}
		r.Logger.Info("remediation completed", "command", command, "output", string(out))
	}
	return nil
}
