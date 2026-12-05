# Migrate from the Python service

Keep the previous image and configuration until the new deployment passes verification. The final Python release is tagged `v1.3.5`.

1. Replace the Python entrypoint with the [Docker image](../Dockerfile) or the executable produced by `make build`. Native installations require libheif.
2. Review the [environment template](../.env.example). Keep the API key, Telegram settings and download limits. Remove the retired `TIKTOK_METHOD` selector. Deployments that used `YTDLP_COOKIES` should review the [session configuration](../README.md#identity-lifecycle).
3. Point `DB_URL` at a reachable database. Create `DB_SCHEMA` (default `public`) and grant the service role permission to create and update its tables. For a new database, configure a proxy file or explicitly enable the host connection. The optional [Compose override](../compose.proxies.yml) mounts the proxy file.
4. Allow 60 seconds for shutdown. Stop the previous service before starting another against the same schema. Independent instances need separate schemas and proxy assignments. Follow the [first-deployment procedure](dokploy.md) on Dokploy.
5. Allow for initial pool registration when setting startup deadlines. Verify `/health/live`, `/health/ready` and an authenticated request. Request fresh metadata for any pre-deployment asset token.

To roll back, stop the Go process before starting the previous image with its saved configuration. Preserve unrelated database tables.
