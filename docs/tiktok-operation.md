# TikTok operation protocol for bot clients

Use one 15-second monotonic deadline starting before the bot's own queue. Before each call, subtract elapsed time and reserve one second for the final response. Send the remaining whole milliseconds, up to 14000. Stop when only the reserve remains. Enforce the local deadline while transmitting and while the server finishes cleanup.

Send the ordinary authenticated request with these headers on TikTok resolution, extraction, music or Telegram delivery. The [OpenAPI contract](../openapi.json) defines supported paths, limits and response headers.

```http
X-TT-Operation-Budget-Ms: 14000
X-TT-Operation-Attempt: 1
Accept: application/x-ndjson
```

Serialize calls and carry the last server attempt unchanged across stages. The server shares three preparation attempts across all assets and stages. Leave automatic retries to the server. An attempt event advances the displayed counter only when it exceeds the last number. A new admission can repeat that number. Keep the localized loading text and accept unfamiliar stage names.

## Read the outcome

Configure reverse proxies to stream promptly. Read one complete JSON line per event until `terminal`. The stream's HTTP status is 200. Use `terminal.status`, `result`, `outcome` and `error_code` for the operation result. Invalid operation headers and authentication failures return ordinary JSON before streaming begins.

The wire fixtures illustrate [success](fixtures/operation-success.ndjson), [timeout before commit](fixtures/operation-timeout.ndjson), [uncertain delivery](fixtures/operation-unknown.ndjson), [rejection](fixtures/operation-rejected.ndjson) and [partial album delivery](fixtures/operation-partial.ndjson). A `delivery_commit` event means the send may become irreversible. Multiple album batches may produce multiple commits.

For ordinary JSON, omit the NDJSON Accept header. Read the final cursor from `X-TT-Operation-Attempt`, the delivery state from `X-TT-Delivery-State`, and duplicate safety from `X-TT-Safe-To-Retry`.

Offer Try again only when the failed terminal result explicitly marks a retry duplicate-safe and the destination still exists. Treat an invoked delivery with a missing terminal or missing outcome headers as unknown, even if no commit event arrived. Replaying an unknown or partial delivery can duplicate messages, including cache-chat sends. The cursor carries no idempotency guarantee.

The bot owns the visible deadline, same-message failure UI, and serialization of message edits. When a destination is gone, stop edits and cancel the HTTP request. `MESSAGE_ID_INVALID` alone cannot identify who removed the message. Preserve media caches and account health on caller cancellation.
