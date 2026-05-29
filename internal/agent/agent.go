package agent

import (
	"context"
	"fmt"
	"log/slog"
	"time"

	"autoops-sentinel/internal/alert"
	"autoops-sentinel/internal/checks"
	"autoops-sentinel/internal/config"
	"autoops-sentinel/internal/remediate"
)

type Options struct {
	DryRun bool
}

type Agent struct {
	cfg    config.Config
	logger *slog.Logger
	checks []checks.Check
	fixer  remediate.Runner
	alerts *alert.Sender
}

func New(cfg config.Config, logger *slog.Logger, opts Options) *Agent {
	allChecks := make([]checks.Check, 0, len(cfg.DiskChecks)+len(cfg.MemoryChecks)+len(cfg.LoadChecks)+len(cfg.SystemdChecks))
	for _, check := range cfg.DiskChecks {
		allChecks = append(allChecks, checks.NewDisk(check))
	}
	for _, check := range cfg.MemoryChecks {
		allChecks = append(allChecks, checks.NewMemory(check))
	}
	for _, check := range cfg.LoadChecks {
		allChecks = append(allChecks, checks.NewLoad(check))
	}
	for _, check := range cfg.SystemdChecks {
		allChecks = append(allChecks, checks.NewSystemd(check))
	}

	return &Agent{
		cfg:    cfg,
		logger: logger,
		checks: allChecks,
		fixer: remediate.Runner{
			Timeout: cfg.CommandTimeout.Duration,
			DryRun:  opts.DryRun,
			Logger:  logger,
		},
		alerts: alert.NewSender(cfg.LogFile, cfg.WebhookURL, cfg.AlertCooldown.Duration, logger),
	}
}

func (a *Agent) Run(ctx context.Context) error {
	a.logger.Info("autoops sentinel started", "interval", a.cfg.Interval.Duration)
	if err := a.RunOnce(ctx); err != nil {
		a.logger.Error("evaluation cycle failed", "error", err)
	}

	ticker := time.NewTicker(a.cfg.Interval.Duration)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			a.logger.Info("autoops sentinel stopped")
			return nil
		case <-ticker.C:
			if err := a.RunOnce(ctx); err != nil {
				a.logger.Error("evaluation cycle failed", "error", err)
			}
		}
	}
}

func (a *Agent) RunOnce(ctx context.Context) error {
	var cycleErr error
	for _, check := range a.checks {
		result := check.Run(ctx)
		if result.Healthy {
			a.logger.Info("check healthy", "check", result.Name, "detail", result.Detail)
			continue
		}

		a.logger.Warn("check unhealthy", "check", result.Name, "detail", result.Detail)
		if err := a.handleUnhealthy(ctx, check, result); err != nil {
			a.logger.Error("unhealthy check handling failed", "check", result.Name, "error", err)
			cycleErr = err
		}
	}
	return cycleErr
}

func (a *Agent) handleUnhealthy(ctx context.Context, check checks.Check, result checks.Result) error {
	commands := check.Remediation()
	if len(commands) == 0 {
		return a.alerts.Send(ctx, alert.Event{
			Check:   result.Name,
			Status:  "unhealthy",
			Detail:  result.Detail,
			Message: "check is unhealthy and has no remediation configured",
		})
	}

	if err := a.fixer.Run(ctx, commands); err != nil {
		sendErr := a.alerts.Send(ctx, alert.Event{
			Check:   result.Name,
			Status:  "remediation_failed",
			Detail:  result.Detail,
			Message: err.Error(),
		})
		if sendErr != nil {
			return fmt.Errorf("%w; alert failed: %v", err, sendErr)
		}
		return err
	}
	if a.fixer.DryRun {
		a.logger.Info("dry-run skipped post-remediation check", "check", result.Name)
		return nil
	}

	after := check.Run(ctx)
	if !after.Healthy {
		return a.alerts.Send(ctx, alert.Event{
			Check:   after.Name,
			Status:  "remediation_ineffective",
			Detail:  after.Detail,
			Message: "remediation commands completed but the check is still unhealthy",
		})
	}
	a.logger.Info("remediation restored check", "check", after.Name, "detail", after.Detail)

	if check.AlertOnRemediate() {
		return a.alerts.Send(ctx, alert.Event{
			Check:   after.Name,
			Status:  "remediated",
			Detail:  after.Detail,
			Message: "remediation commands completed",
		})
	}
	return nil
}
