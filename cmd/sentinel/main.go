package main

import (
	"context"
	"flag"
	"fmt"
	"log/slog"
	"os"
	"os/signal"
	"syscall"

	"autoops-sentinel/internal/agent"
	"autoops-sentinel/internal/config"
)

const version = "0.1.0"

func main() {
	var (
		configPath = flag.String("config", "/etc/autoops-sentinel/config.json", "path to config file")
		once       = flag.Bool("once", false, "run one evaluation cycle and exit")
		dryRun     = flag.Bool("dry-run", false, "log remediation commands without executing them")
		showVer    = flag.Bool("version", false, "print version and exit")
	)
	flag.Parse()

	if *showVer {
		fmt.Println(version)
		return
	}

	logger := slog.New(slog.NewTextHandler(os.Stdout, &slog.HandlerOptions{Level: slog.LevelInfo}))

	cfg, err := config.Load(*configPath)
	if err != nil {
		logger.Error("load config", "path", *configPath, "error", err)
		os.Exit(1)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	runner := agent.New(cfg, logger, agent.Options{DryRun: *dryRun})
	if *once {
		if err := runner.RunOnce(ctx); err != nil {
			logger.Error("run once", "error", err)
			os.Exit(1)
		}
		return
	}

	if err := runner.Run(ctx); err != nil {
		logger.Error("agent stopped", "error", err)
		os.Exit(1)
	}
}
