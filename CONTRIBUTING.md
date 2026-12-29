# Contributing

Use Rust 1.100.1 to match CI. Install the [build dependencies](README.md#run) and the rustfmt and Clippy components. Keep [Cargo.lock](Cargo.lock) in version control.

```sh
rustup toolchain install 1.100.1 --profile minimal --component rustfmt,clippy
make fmt
make check
```

`make check` checks formatting, the manifest, Clippy warnings and tests, then installs the optimized executable in `bin/`. For a quick development loop, run `cargo test --locked --lib` or select one module with a filter such as `cargo test --locked --lib telegram::`. The suite uses local fixtures and loopback servers. No platform accounts, Telegram tokens, PostgreSQL instance or service configuration are needed.

Pull requests run [CI](.github/workflows/ci.yml). You can also run CI manually to verify a branch without publishing. The workflow runs `deploy/dokploy/swarm-settings-test.sh` separately from `make check`. The [publish workflow](.github/workflows/publish.yml) calls those same Rust, Docker and Railpack checks for the release commit on main, version tags and manual runs. Only the publish job can write packages, and it runs after verification succeeds. Keep GitHub Actions database-free.

After packaging, run the [image check](.github/check-image.sh) from the repository root. It checks the actual entrypoint without network access and compares the embedded schema to the checkout.

```sh
docker build -t tt-scrap:test .
.github/check-image.sh tt-scrap:test /usr/local/bin/tt-scrap
```

## Test with PostgreSQL

The default suite lists PostgreSQL tests and the separate HTTP benchmark as ignored. Run `make test-db` explicitly for schema ownership, checkpointing, account persistence, attempt records and process restarts. It requires `TIKTOK_APP_TEST_DB_URL` and refuses to run in GitHub Actions. Each case creates and drops a random schema. Use a disposable database whose role can create schemas.

```sh
docker run --detach --rm --name tt-scrap-test-db \
    -p 127.0.0.1:15432:5432 \
    -e POSTGRES_USER=scrap_test \
    -e POSTGRES_PASSWORD=scrap_test \
    -e POSTGRES_DB=scrap_test postgres:19
until docker exec tt-scrap-test-db pg_isready -U scrap_test -d scrap_test; do sleep 1; done
TIKTOK_APP_TEST_DB_URL=postgresql://scrap_test:scrap_test@127.0.0.1:15432/scrap_test make test-db
docker stop tt-scrap-test-db
```

The [extraction fixtures](tests/fixtures/extractions.json) record synthetic responses from the Go service. The [comparison tests](tests/extractions.rs) check asset ownership, expiry and every public field.

The HTTP, media and delivery tests bind temporary loopback ports. They use the regular schedulers with synthetic identities and an in-memory Instagram attempt journal. The local [CLI integration test](tests/cli.rs) starts the compiled service in an empty directory with ten synthetic, registered identities. It checks readiness, duplicate ownership, redaction, graceful shutdown and restart.

## Code map

Start with [architecture and state machines](docs/state-machines.md) to locate the owner, permitted transitions, cleanup behavior and focused tests for a change.

| Area | Entry points |
| --- | --- |
| Startup, signals and shutdown | [main](src/main.rs), [configuration](src/config.rs) |
| HTTP and operation progress | [routes](src/api/mod.rs), [response streaming](src/api/response.rs), [retry state](src/operation.rs) |
| Resolution and extraction | [service](src/platform/service.rs), [normalization](src/platform/normalize.rs), [caches](src/cache.rs) |
| Upstream sessions | [TikTok](src/tiktok/client.rs), [identity pool](src/identity/mod.rs), [Instagram](src/instagram/pool.rs), [X guests](src/x/mod.rs) |
| Transfers and processing | [downloads](src/download/mod.rs), [buffers](src/spool.rs), [images](src/media/images.rs), [Telegram](src/telegram/mod.rs) |

Keep the public [OpenAPI document](openapi.json), [operation protocol](docs/tiktok-operation.md) and its [sample traces](docs/fixtures) in sync. Public asset records omit upstream addresses and account routes. Do not add raw upstream error text, request bodies or authentication data to logs or API errors.

## Measure performance

`make bench` runs the [offline benchmarks](benches/pipeline.rs) in optimized mode. Each workload warms up and reports the median of five samples lasting at least 700 ms each. Instagram photo, video and mixed carousel cases start with parsed JSON. They exercise rendition selection, normalization, asset registration and eviction. The buffer case writes, seals and reads 4 MiB in 128 KiB chunks.

`make bench-http` runs the [HTTP benchmark](benches/support/http.rs) in an optimized test build. It starts two loopback listeners, one for the API and one for synthetic upstream responses. It checks 4 MiB deliveries with fresh and reused covers, eight concurrent 16 MiB uploads and NDJSON resolution. Fresh extraction can prefetch the cover before delivery begins. Both benchmark commands run without PostgreSQL, including when a test database URL is set.

Run repeated trials on an idle machine with consistent CPU settings. Measure live service latency separately because network, upstream queueing and account limits can dominate these local costs.

### Initial performance measurements

The comparison used Go 1.27.5 at `d096ce2` and the Rust 1.100.1 release profile on Linux x86-64. Both ran on the same logical CPU of an Intel Core i5-1240P. The table gives median time per operation over two sets of five samples, reversing the order of the builds for the second set.

| Local workload | Go | Rust |
| --- | ---: | ---: |
| Instagram photo | 5.94 µs | 3.15 µs |
| Instagram video | 7.05 µs | 4.85 µs |
| Five-item carousel | 23.28 µs | 13.81 µs |
| 4 MiB memory buffer | 418.9 µs | 147.8 µs |

The first three cases use the same inputs as `BenchmarkInstagramNormalize` in the previous service. The buffer comparison used a local Go benchmark that allocated a fixed-size spool, wrote 32 chunks of 128 KiB, completed the buffer and streamed its reader to `io.Discard`. The Rust workload uses the same sizes and consumes each ready chunk with `black_box`. Neither measurement includes network transfers, image decoding, database calls or Telegram delivery.
