package checks

import (
	"bufio"
	"context"
	"fmt"
	"os"
	"strconv"
	"strings"

	"autoops-sentinel/internal/config"
)

type Memory struct {
	cfg config.MemoryCheck
}

func NewMemory(cfg config.MemoryCheck) Memory {
	return Memory{cfg: cfg}
}

func (m Memory) Run(context.Context) Result {
	availableKB, err := memAvailableKB()
	if err != nil {
		return Result{Name: m.cfg.Name, Healthy: false, Detail: err.Error()}
	}
	availableMB := availableKB / 1024
	return Result{
		Name:    m.cfg.Name,
		Healthy: availableMB >= m.cfg.MinAvailableMB,
		Detail:  fmt.Sprintf("available memory %dMB, minimum %dMB", availableMB, m.cfg.MinAvailableMB),
		Metric:  float64(availableMB),
	}
}

func (m Memory) Remediation() []string {
	return m.cfg.Remediation
}

func (m Memory) AlertOnRemediate() bool {
	return m.cfg.AlertOnRemediate
}

func memAvailableKB() (uint64, error) {
	file, err := os.Open("/proc/meminfo")
	if err != nil {
		return 0, err
	}
	defer file.Close()

	scanner := bufio.NewScanner(file)
	for scanner.Scan() {
		fields := strings.Fields(scanner.Text())
		if len(fields) >= 2 && fields[0] == "MemAvailable:" {
			return strconv.ParseUint(fields[1], 10, 64)
		}
	}
	if err := scanner.Err(); err != nil {
		return 0, err
	}
	return 0, fmt.Errorf("MemAvailable not found in /proc/meminfo")
}
