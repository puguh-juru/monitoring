.PHONY: check test fmt map host firmware up down logs build smoke reset config

PIO ?= $(shell command -v pio 2>/dev/null || echo /tmp/opencode/pioenv/bin/pio)

check: fmt test map host
	@echo "ALL FAST CHECKS PASSED"

fmt:
	cargo fmt --all -- --check

test:
	cargo test --workspace

map:
	python3 scripts/check_agent_map.py

host:
	bash scripts/host_tests.sh

firmware:
	cd firmware && $(PIO) run

up:
	docker compose -f deploy/compose.test.yaml up -d --build

down:
	docker compose -f deploy/compose.test.yaml down

reset:
	docker compose -f deploy/compose.test.yaml down -v

logs:
	docker compose -f deploy/compose.test.yaml logs -f powerd sim-gateway

build:
	docker compose -f deploy/compose.test.yaml build powerd

smoke:
	bash scripts/stack_smoke.sh

config:
	docker compose config
