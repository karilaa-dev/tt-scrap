# Migrating to the Rust service

## From Go 2.3.2

The HTTP routes, OpenAPI schema, environment names, PostgreSQL tables, schema ownership lock and `tt-scrap healthcheck` command are retained. The same build target installs `bin/tt-scrap`. There is no separate data conversion step.

1. Keep the previous executable or image and configuration available for rollback. Run `make check` and [`make test-db` with a disposable local database](../CONTRIBUTING.md#test-with-postgresql), then build the Rust image or use the executable from `make build`.
2. Keep the configured `DB_URL`, schema, API token, platform settings and media budgets. The Rust service accepts both `SCRAP_DB_SCHEMA` (formerly `DB_SCHEMA`) and `BOT_TOKEN` (formerly `TELEGRAM_BOT_TOKEN`). Keep the older names available for rollback to Go. The Rust executable uses the configured media and image limits. `GOMEMLIMIT` has no effect. HEIC and AVIF decoding no longer requires system plugins.
3. Allow 60 seconds for shutdown. Stop the old instance and let it finish saving identity and account state. Start exactly one replacement per schema. For Dokploy, see the [existing stop-first settings](dokploy.md).
4. Check `/health/live`, `/health/ready` and the identity preparation result in the startup logs. Verify an extraction and download for each configured platform using test content. The Instagram app transport now uses rustls. Validate private-session connectivity with a test account before relying on it.
5. Fetch fresh metadata after a restart. Asset and extraction tokens are process-local. Check Telegram delivery outcomes before retrying an interrupted send.

For rollback, stop the Rust service cleanly before starting the saved Go executable on the same configuration. Use a previous version that understands the stored account formats and cooldown fields.

## From Python

The final Python release was tagged `v1.3.5`. Review the [environment template](../.env.example), preserve the API and Telegram settings, and remove the retired `TIKTOK_METHOD` selector. For deployments that used `YTDLP_COOKIES`, see [session configuration](../README.md#identity-lifecycle).

Create the configured PostgreSQL schema (default `public`) and grant the service role permission to create and update its tables. For a new database, configure a proxy file or explicitly enable direct access. The [Compose override](../compose.proxies.yml) mounts the proxy file. Allow time for the first registration of ten identities per route before the listener opens.

Use the [Docker image](../Dockerfile) or the executable from `make build`. Save the Python image and settings for rollback. Give each independent service its own schema and proxy assignments. Follow the same shutdown and verification sequence as for the Go service above. To roll back, stop the Rust process before restarting the Python image with its saved settings.
