# TikTok operation protocol for bot clients

Use one 15-second monotonic deadline starting before the bot's own queue. Before each call, subtract elapsed time and reserve one second for the final response. Send the remaining whole milliseconds, up to 14000. Stop when only the reserve remains. Enforce the local deadline while transmitting and while the server finishes cleanup.

Use the headers below with an authenticated POST to `/v1/tiktok/resolutions`, `/v1/tiktok/extractions` or `/v1/tiktok/telegram-deliveries`. The auto-detect routes `/v1/extractions` and `/v1/telegram-deliveries` also accept them for all platforms. Direct downloads and the platform-specific Instagram and X routes reject operation budgets. The [OpenAPI contract](../openapi.json) defines the limits and response headers.

```http
X-TT-Operation-Budget-Ms: 14000
X-TT-Operation-Attempt: 1
Accept: application/x-ndjson
```

Serialize calls and carry the last server attempt unchanged across stages. The server shares three preparation attempts across all assets and stages. Leave automatic retries to the server. An attempt event advances the displayed counter only when it exceeds the last number. A new admission can repeat that number. Keep the localized loading text and accept unfamiliar stage names.

## Read the outcome

Configure reverse proxies to stream promptly. Read one complete JSON line per event until `terminal`. The stream's HTTP status is 200. A complete stream ends with exactly one `terminal` event. Its `status` and `result` carry the ordinary HTTP status and JSON body (or null). Its `outcome` is `succeeded`, `failed`, `canceled`, `rejected` or `partial`. Use the stable `error_code` for diagnostics. Invalid operation headers and authentication failures return ordinary JSON before streaming begins.

The wire fixtures illustrate [success](fixtures/operation-success.ndjson), [timeout before commit](fixtures/operation-timeout.ndjson), [uncertain delivery](fixtures/operation-unknown.ndjson), [rejection](fixtures/operation-rejected.ndjson) and [partial album delivery](fixtures/operation-partial.ndjson). A `delivery_commit` event means the send may become irreversible. Multiple album batches may produce multiple commits.

The terminal boolean `safe_to_retry` describes duplicate safety. Success always sets it to false. Confirmation requires a committed send, a 2xx status and an unambiguous Telegram object with `ok` set to true and no error code. If the reply is missing, malformed or contradictory after commitment, treat the result as unknown or partial. See the [send transitions](state-machines.md#operation-and-delivery-safety).

| `delivery_state` | Meaning | `safe_to_retry` on failure |
| --- | --- | --- |
| `not_started` | No send invoked | true |
| `uncommitted` | Upload started with its final byte still withheld | true |
| `unknown` | Commit permitted, acknowledgement uncertain | false |
| `confirmed` | Telegram acknowledged delivery | false |
| `rejected` | Telegram explicitly rejected the request with a 4xx error code and a non-5xx HTTP status before any batch succeeded | true |
| `partial` | An earlier album batch succeeded | false |

For ordinary JSON, omit the NDJSON Accept header. Read the final cursor from `X-TT-Operation-Attempt`, the delivery state from `X-TT-Delivery-State`, and duplicate safety from `X-TT-Safe-To-Retry`.

Offer Try again only when the failed terminal result explicitly marks a retry duplicate-safe and the destination still exists. Treat an invoked delivery with a missing terminal or missing outcome headers as unknown, even if no commit event arrived. Replaying an unknown or partial delivery can duplicate messages, including cache-chat sends. The cursor carries no idempotency guarantee.

The bot owns the visible deadline, same-message failure UI, and serialization of message edits. When a destination is gone, stop edits and cancel the HTTP request. `MESSAGE_ID_INVALID` alone cannot identify who removed the message. Preserve media caches and account health on caller cancellation.
