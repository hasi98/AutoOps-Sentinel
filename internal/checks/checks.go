package checks

import "context"

type Result struct {
	Name    string
	Healthy bool
	Detail  string
	Metric  float64
}

type Check interface {
	Run(context.Context) Result
	Remediation() []string
	AlertOnRemediate() bool
}
