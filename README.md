# tt-scrap

tt-scrap extracts TikTok and Instagram media, serves authenticated downloads, and delivers media to Telegram.

## Run

Install the Go toolchain specified in [go.mod](go.mod), a C compiler, pkg-config, and libheif with HEIC and AVIF decoder plugins. On Debian 13:

```sh
sudo apt-get install build-essential pkg-config libheif-dev libheif-plugin-libde265 libheif-plugin-dav1d
cp .env.example .env
```

Set `TT_SCRAP_API_KEY` to a secret of at least 16 characters and `DB_URL` to a reachable PostgreSQL database. For a fresh TikTok pool, supply a `PROXY_FILE` or enable direct connections with `PROXY_INCLUDE_HOST=true`. Subsequent starts can use saved database proxies. Process environment values take precedence over the file. See the [configuration example](.env.example).

```sh
make build
./bin/tt-scrap
```

Instagram uses the app backend by default. Import accounts through the API or mount a private session manifest or directory. The legacy method and optional fallback require `RAPIDAPI_KEY`. See [Instagram setup](docs/instagram-app.md) and the [account-import guide](docs/instagram-account-imports.md).

## API

Open `/docs` or `/redoc` on the running service for interactive documentation. Send `Authorization: Bearer <TT_SCRAP_API_KEY>` on versioned API requests, including downloads from `media[].asset.download_url`. The complete route and response reference is also available at `/openapi.json`. [OpenAPI schema](openapi.json)

Telegram albums can return HTTP 207 after partial delivery. A lost response after an upload commits can leave its outcome unknown. Check before resending. Clients that need a shared deadline and NDJSON progress can use the [TikTok operation protocol](docs/tiktok-operation.md).

## Identity lifecycle

Startup prepares the TikTok identity pool before opening the HTTP listener. Allow extra time when starting with new proxies. Hardware and release sources are in the [device catalog](docs/device-catalog.md). To start preparation again or inspect its progress:

```sh
curl -X POST http://localhost:8000/v1/tiktok/identities/preparations \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY"
curl http://localhost:8000/v1/tiktok/identities/preparations \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY"
```

If a TikTok account is needed for content it can access, set `TIKTOK_SESSION_ID` to the raw cookie value and restart. Keep it private. Leaving it empty disables account fallback.

One service process owns each database schema. If identity requests return 503 while readiness remains healthy, check the database connection, schema privileges and service logs. Restoring database access allows the process to flush pending updates from RAM. Restarting before the flush can discard them.

## Throughput and memory

Allow room for both `MEDIA_MEMORY_BUDGET_MB` and `IMAGE_MEMORY_BUDGET_MB` when setting `GOMEMLIMIT`. Native decoder working memory and runtime overhead also consume RAM. Set `TEMP_DIR` on a filesystem with room for downloads that exceed the media budget. Tune concurrency for the available bandwidth and CPU using the [configuration example](.env.example).

## Verify

Run `make check`. Set `TIKTOK_APP_TEST_DB_URL` to include PostgreSQL integration tests. See [Contributing](CONTRIBUTING.md) for local test database setup and benchmarks.

## Docker and deployment

```sh
docker build -t tt-scrap:go .
docker compose up --build -d
```

Inside the container, use a reachable database hostname. A host's loopback address resolves to the container itself. Mount any file-based Instagram sessions read-only at their configured container path. To bootstrap database proxies from `proxies.txt`, run `docker compose -f docker-compose.yml -f compose.proxies.yml up --build -d`.

Stop the old service before starting a replacement on the same schema. Use `tt-scrap healthcheck` to check readiness. For Railpack deployments on Dokploy, apply the [deployment settings](docs/dokploy.md). When upgrading from Python, follow the [migration and rollback procedure](docs/migration.md).
