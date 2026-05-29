package alert

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"sync"
	"time"
)

type Event struct {
	Check   string    `json:"check"`
	Status  string    `json:"status"`
	Detail  string    `json:"detail"`
	Time    time.Time `json:"time"`
	Message string    `json:"message"`
}

type Sender struct {
	LogFile  string
	Webhook  string
	Cooldown time.Duration
	Logger   *slog.Logger

	mu       sync.Mutex
	lastSent map[string]time.Time
}

func NewSender(logFile, webhook string, cooldown time.Duration, logger *slog.Logger) *Sender {
	return &Sender{
		LogFile:  logFile,
		Webhook:  webhook,
		Cooldown: cooldown,
		Logger:   logger,
		lastSent: map[string]time.Time{},
	}
}

func (s *Sender) Send(ctx context.Context, event Event) error {
	if !s.shouldSend(event.Check) {
		s.Logger.Info("alert suppressed by cooldown", "check", event.Check)
		return nil
	}
	if event.Time.IsZero() {
		event.Time = time.Now().UTC()
	}

	payload, err := json.Marshal(event)
	if err != nil {
		return err
	}

	if s.LogFile != "" {
		if err := appendLine(s.LogFile, payload); err != nil {
			return err
		}
	}
	if s.Webhook != "" {
		req, err := http.NewRequestWithContext(ctx, http.MethodPost, s.Webhook, bytes.NewReader(payload))
		if err != nil {
			return err
		}
		req.Header.Set("Content-Type", "application/json")
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			return err
		}
		defer resp.Body.Close()
		if resp.StatusCode < 200 || resp.StatusCode >= 300 {
			return fmt.Errorf("webhook returned %s", resp.Status)
		}
	}

	s.markSent(event.Check)
	s.Logger.Warn("alert sent", "check", event.Check, "status", event.Status, "detail", event.Detail)
	return nil
}

func (s *Sender) shouldSend(key string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	last, ok := s.lastSent[key]
	return !ok || time.Since(last) >= s.Cooldown
}

func (s *Sender) markSent(key string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.lastSent[key] = time.Now()
}

func appendLine(path string, payload []byte) error {
	file, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o640)
	if err != nil {
		return err
	}
	defer file.Close()
	if _, err := file.Write(append(payload, '\n')); err != nil {
		return err
	}
	return nil
}
