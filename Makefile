CARGO ?= cargo
CARGO_TARGET_DIR ?= target

.PHONY: build run fmt fmt-check tidy-check vet lint test check bench

build:
	$(CARGO) build --locked --release --bin tt-scrap
	mkdir -p bin
	install -m755 "$(CARGO_TARGET_DIR)/release/tt-scrap" bin/tt-scrap

run: build
	./bin/tt-scrap

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

tidy-check:
	$(CARGO) metadata --format-version 1 --locked --no-deps >/dev/null

vet:
	$(CARGO) check --locked --all-targets

lint:
	$(CARGO) clippy --locked --all-targets -- -D warnings

test:
	$(CARGO) test --locked

check: fmt-check tidy-check lint test build

bench:
	$(CARGO) bench --locked --bench pipeline
