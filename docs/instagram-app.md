# Operating Instagram sessions

Use the [account-import guide](instagram-account-imports.md) to provision accounts through the API. Private session manifests can also seed existing Android sessions at startup.

## Private session files

Keep account manifests and session files outside source control, readable only by the service user. Point `INSTAGRAM_ACCOUNTS_FILE` at a JSON manifest:

```json
{
  "accounts": [
    {
      "id": "account-a",
      "session_file": "sessions/account-a.json",
      "proxy_url": "http://proxy-a.example:8080"
    },
    {
      "id": "account-b",
      "session_file": "sessions/account-b.json",
      "proxy_url": "socks5h://proxy-b.example:1080"
    }
  ]
}
```

`session_file` resolves relative to the manifest. Each referenced file uses the reference package's format:

```json
{"authorization": "Bearer IGT:2:REPLACE_WITH_SAVED_ANDROID_SESSION"}
```

A manifest can supply `authorization` directly. To discover profiles from a directory, set `INSTAGRAM_ACCOUNTS_DIR`. Filenames supply default IDs. A manifest can override a referenced profile’s proxy. Mount seed files read-only. Editing a seed file leaves previously stored database accounts intact.

Restrict database and backup access to trusted operators. These contain session cookies, credentials, and proxy data. Older releases cannot load cookie-only accounts. Older binaries also ignore stored cooldown deadlines during rollback.

## Measuring legacy-provider use

Run this query in the service schema. It counts upstream attempts. Cached responses and callers sharing a lookup add no rows. A fallback contributes one app attempt and one legacy attempt. A null outcome indicates an interrupted or unrecorded completion.

```sql
SELECT legacy_used, count(*) AS attempts,
       count(*) FILTER (WHERE succeeded) AS succeeded,
       count(*) FILTER (WHERE succeeded = false) AS failed,
       count(*) FILTER (WHERE succeeded IS NULL) AS unfinished,
       avg(extract(epoch FROM finished_at-created_at)*1000) AS average_ms
FROM scrap_instagram_attempts
GROUP BY legacy_used;
```

Set a retention policy for this table. Old attempt rows accumulate until archived or deleted. If the database is unavailable, restore access before retrying a fresh extraction.

## Extracting and downloading media

```sh
curl -X POST http://localhost:8000/v1/instagram/extractions \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://www.instagram.com/reel/SHORTCODE/"}'
```

Fetch `media[].asset.download_url` from the same API origin using the service token before `expires_at`. Use `refresh=true` to renew expired media links. See the [OpenAPI document](../openapi.json) for response fields.

## Legacy provider

To use the previous provider directly:

```dotenv
INSTAGRAM_METHOD=legacy
RAPIDAPI_KEY=REPLACE_WITH_PROVIDER_KEY
```

To try the new method first and use the previous provider after an app extraction failure:

```dotenv
INSTAGRAM_METHOD=app
INSTAGRAM_LEGACY_FALLBACK=true
RAPIDAPI_KEY=REPLACE_WITH_PROVIDER_KEY
```

The response’s `method` field identifies the successful provider. Fallback applies during extraction. The app backend supports canonical post and Reel URLs. Stories require legacy-provider support.

## Verification

Live checks consume real account sessions. Use private test accounts.

```sh
TT_SCRAP_LIVE_INSTAGRAM=1 \
INSTAGRAM_ACCOUNTS_DIR=/path/to/private/accounts \
go test ./internal/platform -run '^TestLiveInstagramExtractionDownload$/(video|image)$' -count=1 -v
```

The October 2026 live checks covered a Reel and a photo. The historical carousel was unavailable. Set `TT_SCRAP_INSTAGRAM_CAROUSEL_CODE` to an available carousel to run that subtest.

## Historical measurements

Measurements on the development machine (Go 1.27.2, Intel i5-1240P):

| Check | Before | After |
| --- | ---: | ---: |
| Live alternate-URL lookup, median of three follow-ups | 258.8 ms | 0.9 ms |
| Upstream extractions for four URL aliases of one Reel | 4 | 1 |
| Metadata admission during a simulated 10 ms CDN batch | 10.208 ms | 0.716 µs |
| Pinned account admission with 1,000 loaded accounts | 3.176 µs | 0.113 µs |
| Photo normalization CPU | 9.93 µs | 6.18 µs |
| Video normalization CPU | 14.25 µs | 6.74 µs |
| Five-item mixed-carousel normalization CPU | 44.29 µs | 20.34 µs |
| Mixed-carousel normalization allocations | 23.7 KB | 9.0 KB |

Live checks used the same Reel and two saved accounts, with the first URL refreshed and subsequent aliases requested normally. Fresh upstream metadata medians were 252.3 ms before and 256.7 ms after; a single 12,782,105-byte download took 266.7 ms before and 280.1 ms after. These small live samples show no improvement in upstream network speed. The downloaded bytes had the same SHA-256 hash, and likes/views remained available. The gains are from avoiding duplicate upstream requests, removing transfer-induced queue waits, and reducing local CPU/allocation work.

Scheduler figures are medians of three controlled runs and exclude upstream requests. Normalization figures are medians of four synthetic benchmark runs using 12 image candidates, six video candidates, and a five-child mixed carousel. Reproduce the local benchmarks with:

```sh
go test ./internal/instagramapp -run '^$' -bench 'BenchmarkInstagramMetadataDuringDownload' -benchtime=100x -count=3
go test ./internal/instagramapp -run '^$' -bench 'BenchmarkInstagram(PinnedAdmission|MetadataAdmission)$' -benchmem -benchtime=300ms -count=3
go test ./internal/platform -run '^$' -bench 'BenchmarkInstagram(Prepare|Normalize)$' -benchmem -benchtime=300ms -count=4
```
