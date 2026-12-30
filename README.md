# tt-scrap

tt-scrap is a Rust service that extracts TikTok, Instagram and X (Twitter) media, serves authenticated downloads, and delivers media to Telegram.

## Run

Install Rust and Cargo with rustup. CI uses Rust 1.100.1. Building the TLS library also needs a C toolchain and CMake. On Debian 13, install the build tools and create a local configuration file.

```sh
sudo apt-get install build-essential cmake pkg-config
rustup toolchain install 1.100.1 --profile minimal --component rustfmt,clippy
cp -n .env.example .env
```

Set `TT_SCRAP_API_KEY` to a secret of at least 16 characters and `DB_URL` to a reachable PostgreSQL database. The database role needs permission to create tables in the configured schema. For a fresh TikTok pool, supply a `PROXY_FILE` or enable direct connections with `PROXY_INCLUDE_HOST=true`. Subsequent starts can use saved database proxies. Process environment values take precedence over the file. See the [configuration example](.env.example).

```sh
make build
./bin/tt-scrap
```

For Telegram delivery, use the same `BOT_TOKEN` as tt-bot and tt-stats. Leave it empty to disable delivery. If using a custom Bot API server, set `TELEGRAM_API_BASE_URL` in all three apps. When tt-stats reads the scraper tables, point its `DB_URL` at the same database and match `SCRAP_DB_SCHEMA` (default `public`). Each service can use its own database role.

Existing configurations can keep `TELEGRAM_BOT_TOKEN` and `DB_SCHEMA` as aliases for `BOT_TOKEN` and `SCRAP_DB_SCHEMA`. Process settings override the file even when using an alias. Within each source, the new name wins.

Instagram uses the app backend by default. Mount a private session manifest or directory to seed accounts. The legacy method and optional fallback require `RAPIDAPI_KEY`. See [Instagram setup](docs/instagram-app.md).

## API

Open `/docs` or `/redoc` on the running service for interactive documentation. Send `Authorization: Bearer <TT_SCRAP_API_KEY>` on versioned API requests, including downloads. Use `media[].download_url` for TikTok and `media[].asset.download_url` for Instagram and X. The complete [OpenAPI schema](openapi.json) is also available at `/openapi.json`.

Instagram posts can include music metadata and cover art. When that metadata is present, `music.audio` is always `null`. Clients should offer an audio download only when the extraction includes an audio asset. TikTok can supply one.

For TikTok, Instagram and X, extraction and delivery include up to the first 50 photos and videos in source order. Telegram receives batches of up to 10 items.

Telegram albums can return HTTP 207 after partial delivery. A lost response after an upload commits can leave its outcome unknown. Check before resending. Clients that need a shared deadline and NDJSON progress can use the [TikTok operation protocol](docs/tiktok-operation.md).

### X (Twitter)

Use a public `https://x.com/<handle>/status/<id>` or `https://twitter.com/<handle>/status/<id>` URL. Links using `/i/status/<id>` and `/i/web/status/<id>` also work. The auto-detect routes accept X URLs and cached X extraction IDs.

| POST route | Request and result |
| --- | --- |
| `/v1/x/extractions` | Send `{"url":"https://x.com/example/status/123"}` with a real post URL. The response includes `platform: "x"`, the post ID as a string, and the ordered `media` array. Use `refresh: true` for fresh metadata. |
| `/v1/x/downloads` | Send the URL and an optional zero-based `index`. Without an index, `/photo/2` or `/video/2` selects the second attachment across the whole album. Other links default to the first item. |
| `/v1/x/telegram-deliveries` | Supply `source.url` or `source.extraction_id` and `telegram.chat_id`. Both `media` and `document` deliver the extracted items in order. |

The extractor selects original-size photos and progressive MP4 videos, including animated GIFs that X serves as MP4. The extraction marks these videos with `is_animated_gif: true`. Telegram receives a standalone GIF as an animation in media mode and the complete MP4 file in document mode. GIFs in albums stay videos to preserve grouping.

The extractor reads the post's own attachments, likes, views and reply count (`comments`). Missing counts are `null`. Views count the post, independently of video plays. Posts without attached media return `no_media`. Private or login-only posts are unavailable.

The [X client](src/x/graphql.rs) uses X's anonymous web query, based on [FxEmbed](THIRD_PARTY_NOTICES.md#fxembed). It needs no third-party API key or X account. X can change this undocumented query. Update its operation ID, feature flags and field toggles together.

X shares the saved proxy pool with TikTok. Each route has its own in-memory X guest session. Media and thumbnails stay on the route that fetched the post unless `PROXY_DATA_ONLY=true` sends CDN requests directly.

`X_REQUEST_TIMEOUT_SECONDS` limits each metadata attempt, including guest activation. The default is 15 seconds. `VIDEO_INFO_MAX_RETRIES` limits the number of attempts. For operations with a deadline, the scraper also accounts for the next eligible proxy. If it is untried, the current attempt uses at most three seconds or half the remaining time, whichever is shorter. If it failed earlier in the same lookup, the scraper reserves a quarter of the remaining time, up to two seconds, for that retry.

## Identity lifecycle

Startup prepares the TikTok identity pool before opening the HTTP listener. Allow extra time when starting with new proxies. Hardware and release sources are in the [device catalog](docs/device-catalog.md).

If a TikTok account is needed for content it can access, set `TIKTOK_SESSION_ID` to the raw cookie value and restart. Keep it private. Leaving it empty disables account fallback.

One service process owns each database schema. If identity requests return 503 while readiness remains healthy, check the database connection, schema privileges and service logs. Restoring database access allows the process to flush pending updates from RAM. Restarting before the flush can discard them.

## Throughput and memory

Tokio handles concurrent network I/O. Requests for the same metadata share one lookup. Downloads can borrow spare transfer slots for parallel ranges when the upstream provides a strong ETag. Single-file Telegram uploads can begin during download, with the last 4 KiB held until validation succeeds. Photo conversion and disk I/O run on blocking workers.

Set `MEDIA_MEMORY_BUDGET_MB` for buffered transfers and `IMAGE_MEMORY_BUDGET_MB` for image work. Leave additional RAM for the runtime, caches and in-flight network buffers. Large or growing transfers can spill to anonymous files under `TEMP_DIR`. The executable includes the HEIC and AVIF decoders. See the [configuration example](.env.example) for concurrency, size and timeout controls.

## Verify

The [architecture and state machines](docs/state-machines.md) map request handling, account health, downloads and delivery to their owners and tests.

Run `make check` for the database-free Rust checks used by GitHub Actions. Run `make test-db` separately against a disposable local PostgreSQL database to test persistence, ownership and restart. See [Contributing](CONTRIBUTING.md) for setup and benchmarks.

## Docker and deployment

```sh
docker build -t tt-scrap:local .
docker compose up --build -d
```

Inside the container, use a reachable database hostname. A host's loopback address resolves to the container itself. Mount any file-based Instagram sessions read-only at their configured container path. To bootstrap database proxies from `proxies.txt`, run `docker compose -f docker-compose.yml -f compose.proxies.yml up --build -d`.

Stop the old service before starting a replacement on the same schema. Use `tt-scrap healthcheck` to check readiness. For Railpack deployments on Dokploy, apply the [deployment settings](docs/dokploy.md). For upgrades from Go or Python, follow the [migration and rollback procedure](docs/migration.md).
