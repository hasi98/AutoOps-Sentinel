BINARY := autoops-sentinel

.PHONY: build test fmt

build:
	go build -o $(BINARY) ./cmd/sentinel

test:
	go test ./...

fmt:
	gofmt -w ./cmd ./internal
