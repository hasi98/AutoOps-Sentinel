package checks

import (
	"context"
	"fmt"
	"syscall"

	"autoops-sentinel/internal/config"
)

type Disk struct {
	cfg config.DiskCheck
}

func NewDisk(cfg config.DiskCheck) Disk {
	return Disk{cfg: cfg}
}

func (d Disk) Run(context.Context) Result {
	var stat syscall.Statfs_t
	if err := syscall.Statfs(d.cfg.Path, &stat); err != nil {
		return Result{Name: d.cfg.Name, Healthy: false, Detail: err.Error()}
	}
	total := float64(stat.Blocks) * float64(stat.Bsize)
	free := float64(stat.Bavail) * float64(stat.Bsize)
	if total == 0 {
		return Result{Name: d.cfg.Name, Healthy: false, Detail: "filesystem reports zero size"}
	}
	usedPercent := ((total - free) / total) * 100
	return Result{
		Name:    d.cfg.Name,
		Healthy: usedPercent <= d.cfg.MaxUsedPercent,
		Detail:  fmt.Sprintf("%s used %.1f%%, threshold %.1f%%", d.cfg.Path, usedPercent, d.cfg.MaxUsedPercent),
		Metric:  usedPercent,
	}
}

func (d Disk) Remediation() []string {
	return d.cfg.Remediation
}

func (d Disk) AlertOnRemediate() bool {
	return d.cfg.AlertOnRemediate
}
