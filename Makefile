CARGO ?= cargo
CARGO_TARGET_DIR ?= target
HTTP_BENCH := test_support::benchmark::video_delivery

.PHONY: build run fmt fmt-check tidy-check vet lint test test-db check bench bench-http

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

test-db:
	@test -z "$$GITHUB_ACTIONS" || { echo "Database tests are local only" >&2; exit 1; }
	@test -n "$$TIKTOK_APP_TEST_DB_URL" || { echo "Set TIKTOK_APP_TEST_DB_URL to a disposable local database" >&2; exit 1; }
	$(CARGO) test --locked -- --ignored --skip $(HTTP_BENCH)

check: fmt-check tidy-check lint test build

bench:
	$(CARGO) bench --locked --bench pipeline

bench-http:
	$(CARGO) test --locked --release --lib -- --ignored --exact $(HTTP_BENCH) --nocapture
