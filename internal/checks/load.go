package checks

import (
	"context"
	"fmt"
	"os"
	"strconv"
	"strings"

	"autoops-sentinel/internal/config"
)

type Load struct {
	cfg config.LoadCheck
}

func NewLoad(cfg config.LoadCheck) Load {
	return Load{cfg: cfg}
}

func (l Load) Run(context.Context) Result {
	data, err := os.ReadFile("/proc/loadavg")
	if err != nil {
		return Result{Name: l.cfg.Name, Healthy: false, Detail: err.Error()}
	}
	fields := strings.Fields(string(data))
	if len(fields) == 0 {
		return Result{Name: l.cfg.Name, Healthy: false, Detail: "empty /proc/loadavg"}
	}
	load1, err := strconv.ParseFloat(fields[0], 64)
	if err != nil {
		return Result{Name: l.cfg.Name, Healthy: false, Detail: err.Error()}
	}
	return Result{
		Name:    l.cfg.Name,
		Healthy: load1 <= l.cfg.MaxLoad1,
		Detail:  fmt.Sprintf("1m load %.2f, threshold %.2f", load1, l.cfg.MaxLoad1),
		Metric:  load1,
	}
}

func (l Load) Remediation() []string {
	return l.cfg.Remediation
}

func (l Load) AlertOnRemediate() bool {
	return l.cfg.AlertOnRemediate
}
