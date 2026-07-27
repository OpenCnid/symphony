CARGO ?= cargo

.PHONY: all build release test fmt lint check demo clean

## Build, format-check, lint and test. Run this before pushing.
all: check

build:
	$(CARGO) build

release:
	$(CARGO) build --release

test:
	$(CARGO) test

fmt:
	$(CARGO) fmt

lint:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets -- -D warnings

check: lint test

## Run the credential-free demo against examples/demo/WORKFLOW.md.
## Dashboard: http://127.0.0.1:8420
demo: build
	SYMPHONY_MOCK_CODEX="$(CURDIR)/target/debug/symphony-mock-codex" \
	SYMPHONY_LOG=info \
	./target/debug/symphony examples/demo/WORKFLOW.md --port 8420

clean:
	$(CARGO) clean
	rm -rf examples/demo/workspaces
