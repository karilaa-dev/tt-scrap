# Contributing

Install the [native build dependencies](README.md) and use the Go version in [go.mod](go.mod). Run `make check lint` before submitting changes. Use `make fmt` to fix formatting.

## Test with PostgreSQL

Use a disposable database whose role can create schemas. From a shell with Docker available, run the following commands and wait for `pg_isready` to succeed before testing.

```sh
docker run --detach --name tt-scrap-test-db \
    -p 127.0.0.1:15432:5432 \
    -e POSTGRES_USER=scrap_test \
    -e POSTGRES_PASSWORD=scrap_test \
    -e POSTGRES_DB=scrap_test postgres:18
docker exec tt-scrap-test-db pg_isready -U scrap_test -d scrap_test
export TIKTOK_APP_TEST_DB_URL=postgresql://scrap_test:scrap_test@127.0.0.1:15432/scrap_test
make check
docker rm --force tt-scrap-test-db
```

The opt-in live TikTok checks use the configured service database and can register an identity. Run them explicitly with `TT_SCRAP_LIVE_APP=1 go test -run TestLive -v ./internal/platform`.

## Measure performance

`make bench` runs local benchmarks. To measure the throttled CDN-to-Telegram delivery path without a database, use the fixture benchmark.

```sh
go test ./internal/httpapi -run '^$' -bench ThrottledVideoDelivery -benchtime 10x
```

Compare repeated trials under the same fixture delays and concurrency. Measure live upstream capacity separately.
